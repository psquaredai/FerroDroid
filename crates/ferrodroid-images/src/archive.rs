//! Inspection and controlled extraction of verified ZIP archives.
//!
//! The central directory is parsed here, not by `unzip`, so the entry list is checked before
//! any byte is extracted: only printable ASCII names, no absolute paths, no `.`/`..`
//! components, no duplicates, no symlinks or special files and no encrypted entries. The
//! callers additionally require the exact layout they expect. Extraction itself uses the
//! system `unzip` with its option environment variables cleared, and the result is compared
//! with the checked entry list afterwards.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD_LEN: usize = 22;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_LOCATOR_LEN: u64 = 20;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP64_EOCD_LEN: u64 = 56;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const CENTRAL_HEADER_LEN: usize = 46;
const ZIP64_EXTRA_ID: u16 = 0x0001;
const MAX_ENTRIES: u64 = 100_000;
const MAX_CENTRAL_DIR_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ZipEntry {
    /// Name as stored (directories end with `/`).
    pub name: String,
    pub kind: EntryKind,
    pub uncompressed_size: u64,
}

impl ZipEntry {
    /// The entry path without the trailing `/` of a directory.
    fn path(&self) -> &str {
        self.name.strip_suffix('/').unwrap_or(&self.name)
    }

    /// Path components after checking that the path stays inside the extraction root.
    fn components(&self) -> Result<Vec<&str>> {
        let path = self.path();
        if path.is_empty() || path.starts_with('/') {
            bail!("ZIP entry {:?} has an absolute or empty path", self.name);
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
        {
            bail!(
                "ZIP entry {:?} contains an empty, `.` or `..` path component",
                self.name
            );
        }
        Ok(parts)
    }
}

/// Reads and checks the central directory of the ZIP archive at `path`.
pub(crate) fn read_entries(path: &Path) -> Result<Vec<ZipEntry>> {
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let len = file.metadata()?.len();
    parse_central_directory(&mut file, len)
        .with_context(|| format!("{} is not an acceptable ZIP archive", path.display()))
}

fn parse_central_directory(file: &mut fs::File, len: u64) -> Result<Vec<ZipEntry>> {
    let tail_len = len.min((EOCD_LEN + usize::from(u16::MAX)) as u64);
    let tail_start = len - tail_len;
    let tail = read_at(file, tail_start, tail_len)?;
    let eocd = find_eocd(&tail).context("no end-of-central-directory record")?;
    let eocd_abs = tail_start + eocd as u64;

    let disk = u16_at(&tail, eocd + 4)?;
    let cd_disk = u16_at(&tail, eocd + 6)?;
    let disk_entries = u16_at(&tail, eocd + 8)?;
    let entries16 = u16_at(&tail, eocd + 10)?;
    let cd_size32 = u32_at(&tail, eocd + 12)?;
    let cd_offset32 = u32_at(&tail, eocd + 16)?;
    if disk != 0 || cd_disk != 0 || disk_entries != entries16 {
        bail!("multi-disk archives are not supported");
    }

    let (count, cd_size, cd_offset, cd_end_expected) =
        if entries16 == u16::MAX || cd_size32 == u32::MAX || cd_offset32 == u32::MAX {
            let locator_abs = eocd_abs
                .checked_sub(ZIP64_LOCATOR_LEN)
                .context("truncated ZIP64 locator")?;
            let locator = read_at(file, locator_abs, ZIP64_LOCATOR_LEN)?;
            if u32_at(&locator, 0)? != ZIP64_LOCATOR_SIG {
                bail!("missing ZIP64 end-of-central-directory locator");
            }
            if u32_at(&locator, 4)? != 0 || u32_at(&locator, 16)? != 1 {
                bail!("multi-disk archives are not supported");
            }
            let record_abs = u64_at(&locator, 8)?;
            if record_abs
                .checked_add(ZIP64_EOCD_LEN)
                .is_none_or(|end| end > locator_abs)
            {
                bail!("ZIP64 end-of-central-directory record is out of bounds");
            }
            let record = read_at(file, record_abs, ZIP64_EOCD_LEN)?;
            if u32_at(&record, 0)? != ZIP64_EOCD_SIG {
                bail!("missing ZIP64 end-of-central-directory record");
            }
            if u32_at(&record, 16)? != 0 || u32_at(&record, 20)? != 0 {
                bail!("multi-disk archives are not supported");
            }
            let on_disk = u64_at(&record, 24)?;
            let total = u64_at(&record, 32)?;
            if on_disk != total {
                bail!("multi-disk archives are not supported");
            }
            (
                total,
                u64_at(&record, 40)?,
                u64_at(&record, 48)?,
                record_abs,
            )
        } else {
            (
                u64::from(entries16),
                u64::from(cd_size32),
                u64::from(cd_offset32),
                eocd_abs,
            )
        };

    if count > MAX_ENTRIES {
        bail!("{count} entries exceed the limit of {MAX_ENTRIES}");
    }
    if cd_size > MAX_CENTRAL_DIR_BYTES {
        bail!("central directory of {cd_size} bytes is too large");
    }
    // The central directory must end exactly where the end record starts. Anything else
    // means prepended, appended or overlapping data that other tools may read differently.
    if cd_offset.checked_add(cd_size) != Some(cd_end_expected) {
        bail!("central directory does not end at the end-of-central-directory record");
    }

    let cd = read_at(file, cd_offset, cd_size)?;
    let mut entries = Vec::with_capacity(count as usize);
    let mut pos = 0usize;
    for _ in 0..count {
        if u32_at(&cd, pos)? != CENTRAL_SIG {
            bail!("corrupt central directory entry at offset {pos}");
        }
        let made_by = u16_at(&cd, pos + 4)?;
        let flags = u16_at(&cd, pos + 8)?;
        let size32 = u32_at(&cd, pos + 24)?;
        let name_len = usize::from(u16_at(&cd, pos + 28)?);
        let extra_len = usize::from(u16_at(&cd, pos + 30)?);
        let comment_len = usize::from(u16_at(&cd, pos + 32)?);
        let external = u32_at(&cd, pos + 38)?;
        let name_start = pos + CENTRAL_HEADER_LEN;
        let extra_start = name_start + name_len;
        let next = extra_start + extra_len + comment_len;
        let name_bytes = cd
            .get(name_start..extra_start)
            .context("truncated central directory entry")?;
        let extra = cd
            .get(extra_start..extra_start + extra_len)
            .context("truncated central directory entry")?;
        if next > cd.len() {
            bail!("truncated central directory entry");
        }

        let name = entry_name(name_bytes)?;
        if flags & 0x0001 != 0 {
            bail!("entry {name:?} is encrypted");
        }
        let uncompressed_size = if size32 == u32::MAX {
            zip64_uncompressed_size(extra)
                .with_context(|| format!("entry {name:?} lacks its ZIP64 size"))?
        } else {
            u64::from(size32)
        };
        let kind = entry_kind(&name, made_by, external)?;
        entries.push(ZipEntry {
            name,
            kind,
            uncompressed_size,
        });
        pos = next;
    }
    if pos != cd.len() {
        bail!("unexpected data after the last central directory entry");
    }
    check_unique_paths(&entries)?;
    Ok(entries)
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    let last = tail.len().checked_sub(EOCD_LEN)?;
    (0..=last).rev().find(|&i| {
        u32_at(tail, i).ok() == Some(EOCD_SIG)
            && u16_at(tail, i + 20)
                .is_ok_and(|comment| i + EOCD_LEN + usize::from(comment) == tail.len())
    })
}

/// Only printable ASCII without backslashes, so names mean the same to every tool and
/// filesystem and cannot carry control sequences into messages.
fn entry_name(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty()
        || bytes
            .iter()
            .any(|b| !(0x20..=0x7e).contains(b) || *b == b'\\')
    {
        bail!(
            "entry name {:?} contains unsupported characters",
            String::from_utf8_lossy(bytes)
        );
    }
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

fn entry_kind(name: &str, made_by: u16, external: u32) -> Result<EntryKind> {
    const UNIX_HOST: u16 = 3;
    const DOS_DIRECTORY: u32 = 0x10;
    let named_dir = name.ends_with('/');
    let unix_mode = (made_by >> 8 == UNIX_HOST)
        .then_some(external >> 16)
        .filter(|mode| *mode != 0);
    let kind = match unix_mode.map(|mode| mode & 0o170_000) {
        Some(0o040_000) => EntryKind::Dir,
        Some(0o100_000) => EntryKind::File,
        Some(0o120_000) => bail!("entry {name:?} is a symbolic link"),
        Some(0) | None if named_dir || (unix_mode.is_none() && external & DOS_DIRECTORY != 0) => {
            EntryKind::Dir
        }
        Some(0) | None => EntryKind::File,
        Some(_) => bail!("entry {name:?} is a special file"),
    };
    if (kind == EntryKind::Dir) != named_dir {
        bail!("entry {name:?} has an ambiguous file type");
    }
    Ok(kind)
}

fn zip64_uncompressed_size(mut extra: &[u8]) -> Result<u64> {
    while extra.len() >= 4 {
        let id = u16_at(extra, 0)?;
        let len = usize::from(u16_at(extra, 2)?);
        let data = extra.get(4..4 + len).context("truncated extra field")?;
        if id == ZIP64_EXTRA_ID {
            return u64_at(data, 0);
        }
        extra = &extra[4 + len..];
    }
    bail!("missing ZIP64 extra field")
}

/// Rejects duplicate paths and entries nested below a file.
fn check_unique_paths(entries: &[ZipEntry]) -> Result<()> {
    let mut seen = HashSet::new();
    let mut files = HashSet::new();
    for entry in entries {
        entry.components()?;
        if !seen.insert(entry.path()) {
            bail!("entry {:?} appears more than once", entry.name);
        }
        if entry.kind == EntryKind::File {
            files.insert(entry.path());
        }
    }
    for entry in entries {
        let path = entry.path();
        for (idx, _) in path.match_indices('/') {
            if files.contains(&path[..idx]) {
                bail!("entry {:?} is nested below a file", entry.name);
            }
        }
    }
    Ok(())
}

/// Requires an archive with exactly one regular file named `member` (Waydroid OTA zips).
pub(crate) fn require_single_file<'a>(
    entries: &'a [ZipEntry],
    member: &str,
) -> Result<&'a ZipEntry> {
    match entries {
        [entry] if entry.kind == EntryKind::File && entry.name == member => Ok(entry),
        _ => {
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            bail!("expected exactly one regular file `{member}` in the archive, found {names:?}")
        }
    }
}

/// Requires every entry below `top_dir/` and at least one file below `top_dir/payload_dir/`
/// (GitHub source archives).
pub(crate) fn require_tree(entries: &[ZipEntry], top_dir: &str, payload_dir: &str) -> Result<()> {
    let mut has_payload = false;
    for entry in entries {
        let parts = entry.components()?;
        if parts[0] != top_dir {
            bail!(
                "entry {:?} is outside the expected top-level directory `{top_dir}/`",
                entry.name
            );
        }
        if entry.kind == EntryKind::File && parts.len() >= 3 && parts[1] == payload_dir {
            has_payload = true;
        }
    }
    if !has_payload {
        bail!("the archive contains no files below `{top_dir}/{payload_dir}/`");
    }
    Ok(())
}

/// `unzip` without user defaults from `UNZIP`/`UNZIPOPT` (which could, for example, allow
/// `..` paths or overwriting).
fn unzip_command() -> Command {
    let mut cmd = Command::new("unzip");
    for var in ["UNZIP", "UNZIPOPT", "ZIPINFO", "ZIPINFOOPT"] {
        cmd.env_remove(var);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// Writes the content of the single file `entry` to the new file `dest`. No path from the
/// archive is used on disk.
pub(crate) fn extract_member(zip: &Path, entry: &ZipEntry, dest: &Path) -> Result<()> {
    let out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("failed to create {}", dest.display()))?;
    let output = unzip_command()
        .args(["-p", "-qq"])
        .arg(zip)
        .arg(&entry.name)
        .stdout(out)
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to run unzip on {}", zip.display()))?;
    if !output.status.success() {
        bail!(
            "extracting {} from {} failed ({}): {}",
            entry.name,
            zip.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let written = fs::metadata(dest)?.len();
    if written != entry.uncompressed_size {
        bail!(
            "extracting {} produced {written} bytes instead of {}",
            entry.name,
            entry.uncompressed_size
        );
    }
    Ok(())
}

/// Extracts the checked `entries` of `zip` into the empty directory `dest` and verifies
/// that exactly these files and directories, with the listed sizes, were created.
pub(crate) fn extract_tree(zip: &Path, entries: &[ZipEntry], dest: &Path) -> Result<()> {
    if fs::read_dir(dest)?.next().is_some() {
        bail!("extraction directory {} is not empty", dest.display());
    }
    let output = unzip_command()
        .args(["-qq", "-n"])
        .arg(zip)
        .arg("-d")
        .arg(dest)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to run unzip on {}", zip.display()))?;
    if !output.status.success() {
        bail!(
            "extracting {} failed ({}): {}",
            zip.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    verify_extracted(dest, entries)
}

fn verify_extracted(root: &Path, entries: &[ZipEntry]) -> Result<()> {
    let mut files = HashMap::new();
    let mut dirs = HashSet::new();
    for entry in entries {
        let path = entry.path();
        match entry.kind {
            EntryKind::File => {
                files.insert(path.to_string(), entry.uncompressed_size);
            }
            EntryKind::Dir => {
                dirs.insert(path.to_string());
            }
        }
        for (idx, _) in path.match_indices('/') {
            dirs.insert(path[..idx].to_string());
        }
    }
    let mut seen_files = 0usize;
    walk_extracted(root, "", &files, &dirs, &mut seen_files)?;
    if seen_files != files.len() {
        bail!(
            "extraction is incomplete: {seen_files} of {} files were written",
            files.len()
        );
    }
    Ok(())
}

fn walk_extracted(
    dir: &Path,
    prefix: &str,
    files: &HashMap<String, u64>,
    dirs: &HashSet<String>,
    seen_files: &mut usize,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|name| anyhow!("unexpected extracted name {name:?}"))?;
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            if !dirs.contains(&rel) {
                bail!("extraction created the unexpected directory `{rel}`");
            }
            walk_extracted(&entry.path(), &rel, files, dirs, seen_files)?;
        } else if meta.is_file() {
            match files.get(&rel) {
                Some(&size) if size == meta.len() => *seen_files += 1,
                Some(&size) => bail!(
                    "extracted `{rel}` has {} bytes instead of {size}",
                    meta.len()
                ),
                None => bail!("extraction created the unexpected file `{rel}`"),
            }
        } else {
            bail!("extraction created `{rel}`, which is not a regular file or directory");
        }
    }
    Ok(())
}

/// Normalizes permissions below `root`: directories `0755`, files `0755` when any execute
/// bit is set and `0644` otherwise. Drops set-id, sticky and group/other write bits and
/// keeps everything readable for Android UIDs inside the guest.
pub(crate) fn normalize_modes(root: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(root)?;
    let mode = if meta.is_dir() {
        0o755
    } else if meta.is_file() {
        if meta.permissions().mode() & 0o111 != 0 {
            0o755
        } else {
            0o644
        }
    } else {
        bail!("{} is not a regular file or directory", root.display());
    };
    fs::set_permissions(root, fs::Permissions::from_mode(mode))
        .with_context(|| format!("failed to set permissions on {}", root.display()))?;
    if meta.is_dir() {
        for entry in fs::read_dir(root)? {
            normalize_modes(&entry?.path())?;
        }
    }
    Ok(())
}

fn read_at(file: &mut fs::File, offset: u64, len: u64) -> Result<Vec<u8>> {
    let len = usize::try_from(len).context("ZIP structure is too large")?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)
        .context("ZIP structure points beyond the end of the file")?;
    Ok(buf)
}

fn u16_at(buf: &[u8], at: usize) -> Result<u16> {
    let bytes = buf.get(at..at + 2).context("truncated ZIP structure")?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(buf: &[u8], at: usize) -> Result<u32> {
    let bytes = buf.get(at..at + 4).context("truncated ZIP structure")?;
    Ok(u32::from_le_bytes(bytes.try_into()?))
}

fn u64_at(buf: &[u8], at: usize) -> Result<u64> {
    let bytes = buf.get(at..at + 8).context("truncated ZIP structure")?;
    Ok(u64::from_le_bytes(bytes.try_into()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_zip::ZipBuilder;

    fn entries_of(zip: &[u8]) -> Result<Vec<ZipEntry>> {
        let dir = std::env::temp_dir().join(format!(
            "ferrodroid-zip-{}",
            crate::instance_store::unique_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.zip");
        fs::write(&path, zip).unwrap();
        let result = read_entries(&path);
        let _ = fs::remove_dir_all(&dir);
        result
    }

    #[test]
    fn lists_files_and_directories() {
        let zip = ZipBuilder::new()
            .dir("top/")
            .file("top/a.txt", b"hello")
            .dos_file("top/b.bin", b"xy")
            .dos_dir("top/sub/")
            .build();
        let entries = entries_of(&zip).unwrap();
        let summary: Vec<(&str, EntryKind, u64)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.kind, e.uncompressed_size))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("top/", EntryKind::Dir, 0),
                ("top/a.txt", EntryKind::File, 5),
                ("top/b.bin", EntryKind::File, 2),
                ("top/sub/", EntryKind::Dir, 0),
            ]
        );
        assert!(require_tree(&entries, "top", "sub").is_err());
        let with_payload = entries_of(
            &ZipBuilder::new()
                .dir("top/")
                .file("top/prebuilts/lib/libx.so", b"so")
                .build(),
        )
        .unwrap();
        assert!(require_tree(&with_payload, "top", "prebuilts").is_ok());
        assert!(require_tree(&with_payload, "other", "prebuilts").is_err());
    }

    #[test]
    fn rejects_unsafe_entries() {
        let cases = [
            ("parent", ZipBuilder::new().file("../evil", b"x").build()),
            (
                "nested parent",
                ZipBuilder::new().file("a/../../evil", b"x").build(),
            ),
            (
                "absolute",
                ZipBuilder::new().file("/etc/evil", b"x").build(),
            ),
            ("dot", ZipBuilder::new().file("./evil", b"x").build()),
            (
                "empty component",
                ZipBuilder::new().file("a//b", b"x").build(),
            ),
            (
                "backslash",
                ZipBuilder::new().file("a\\..\\b", b"x").build(),
            ),
            ("control", ZipBuilder::new().file("a\nb", b"x").build()),
            (
                "non-ascii",
                ZipBuilder::new().file("caf\u{e9}", b"x").build(),
            ),
            ("symlink", ZipBuilder::new().symlink("link", "/etc").build()),
            (
                "fifo",
                ZipBuilder::new()
                    .raw("fifo", b"", 0o010_644 << 16, 3)
                    .build(),
            ),
            (
                "duplicate",
                ZipBuilder::new().file("a", b"1").file("a", b"2").build(),
            ),
            (
                "below file",
                ZipBuilder::new().file("a", b"1").file("a/b", b"2").build(),
            ),
            (
                "dir without slash",
                ZipBuilder::new().raw("d", b"", 0o040_755 << 16, 3).build(),
            ),
            ("encrypted", ZipBuilder::new().encrypted("a", b"1").build()),
        ];
        for (label, zip) in cases {
            assert!(entries_of(&zip).is_err(), "{label} was accepted");
        }
    }

    #[test]
    fn rejects_damaged_archives() {
        let zip = ZipBuilder::new().file("system.img", b"payload").build();
        assert!(entries_of(&zip).is_ok());
        assert!(
            entries_of(&zip[..zip.len() - 1]).is_err(),
            "truncated end record"
        );
        assert!(
            entries_of(&zip[..zip.len() / 2]).is_err(),
            "truncated archive"
        );
        let mut appended = zip.clone();
        appended.extend_from_slice(b"trailing");
        assert!(entries_of(&appended).is_err(), "appended data");
        let mut prepended = b"prefix".to_vec();
        prepended.extend_from_slice(&zip);
        assert!(entries_of(&prepended).is_err(), "prepended data");
        assert!(entries_of(b"not a zip at all").is_err());
        assert!(entries_of(b"").is_err());
    }

    #[test]
    fn single_file_layout_is_exact() {
        let one = entries_of(&ZipBuilder::new().file("system.img", b"x").build()).unwrap();
        assert!(require_single_file(&one, "system.img").is_ok());
        assert!(require_single_file(&one, "vendor.img").is_err());
        let two = entries_of(
            &ZipBuilder::new()
                .file("system.img", b"x")
                .file("extra", b"y")
                .build(),
        )
        .unwrap();
        assert!(require_single_file(&two, "system.img").is_err());
        let dir = entries_of(&ZipBuilder::new().dir("system.img/").build()).unwrap();
        assert!(require_single_file(&dir, "system.img/").is_err());
    }
}
