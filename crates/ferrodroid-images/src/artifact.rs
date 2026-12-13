//! Verified downloads: every artifact is checked against a trusted size and SHA-256 digest
//! before anything reads its contents.
//!
//! Downloads land in a cache file named after the expected digest. An interrupted transfer
//! leaves a shorter prefix that the next attempt for the same digest resumes; a file with
//! the wrong size or digest is deleted, so it can never be extracted or resumed.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Largest metadata document accepted from an OTA endpoint.
pub(crate) const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;

/// A SHA-256 digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Parses exactly 64 hexadecimal characters (either case).
    pub fn parse_hex(text: &str) -> Result<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 64 {
            bail!(
                "a SHA-256 digest has 64 hexadecimal characters, got {} bytes",
                bytes.len()
            );
        }
        let mut out = [0u8; 32];
        for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
            match (hex_value(pair[0]), hex_value(pair[1])) {
                (Some(high), Some(low)) => *slot = (high << 4) | low,
                _ => bail!("a SHA-256 digest may only contain hexadecimal characters"),
            }
        }
        Ok(Self(out))
    }

    /// Lowercase hexadecimal form.
    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = String::with_capacity(64);
        for byte in self.0 {
            text.push(char::from(HEX[usize::from(byte >> 4)]));
            text.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        text
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256Digest({})", self.to_hex())
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// An artifact together with the size and digest that a trusted source published for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpectedArtifact {
    /// HTTPS download URL.
    pub url: String,
    /// Human-readable file name for messages (validated by the caller).
    pub file_name: String,
    pub sha256: Sha256Digest,
    /// Exact size in bytes.
    pub size: u64,
}

impl ExpectedArtifact {
    /// Name of the cache file that holds (a prefix of) this artifact.
    pub(crate) fn cache_file_name(&self) -> String {
        format!("{}.download", self.sha256.to_hex())
    }
}

/// Transport used for downloads. Production code uses [`CurlFetcher`]; tests serve fixtures.
pub(crate) trait Fetcher {
    /// Fetches a small metadata document (at most [`MAX_METADATA_BYTES`]).
    fn fetch_metadata(&self, url: &str) -> Result<String>;

    /// Downloads `url` into `partial`, resuming after the bytes it already holds. It must
    /// not store more than `max_len` bytes in total. An error means the transfer stopped;
    /// whatever reached `partial` may be kept for a later resume.
    fn fetch_to_file(&self, url: &str, partial: &Path, max_len: u64) -> Result<()>;
}

/// Downloads with the system `curl`, restricted to HTTPS including redirects. `-q` is the
/// first argument, so a user `.curlrc` cannot weaken these options.
pub(crate) struct CurlFetcher;

impl Fetcher for CurlFetcher {
    fn fetch_metadata(&self, url: &str) -> Result<String> {
        require_https(url)?;
        let output = Command::new("curl")
            .args([
                "-q",
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--connect-timeout",
                "30",
                "--max-time",
                "120",
                "--max-filesize",
            ])
            .arg(MAX_METADATA_BYTES.to_string())
            .arg(url)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to run curl for {url}"))?;
        if !output.status.success() {
            bail!(
                "fetching {url} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        if output.stdout.len() as u64 > MAX_METADATA_BYTES {
            bail!("metadata from {url} is larger than {MAX_METADATA_BYTES} bytes");
        }
        String::from_utf8(output.stdout)
            .with_context(|| format!("metadata from {url} is not UTF-8"))
    }

    fn fetch_to_file(&self, url: &str, partial: &Path, max_len: u64) -> Result<()> {
        require_https(url)?;
        let status = Command::new("curl")
            .args([
                "-q",
                "--fail",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--retry",
                "3",
                "--connect-timeout",
                "30",
                "--progress-bar",
                "--continue-at",
                "-",
                "--max-filesize",
            ])
            .arg(max_len.to_string())
            .arg("--output")
            .arg(partial)
            .arg(url)
            .stdin(Stdio::null())
            .status()
            .with_context(|| format!("failed to run curl for {url}"))?;
        if !status.success() {
            bail!("downloading {url} failed ({status})");
        }
        Ok(())
    }
}

/// Accepts only absolute `https://` URLs without whitespace or control characters.
pub(crate) fn require_https(url: &str) -> Result<()> {
    let Some(rest) = url.strip_prefix("https://") else {
        bail!("refusing non-HTTPS download URL {url:?}");
    };
    if rest.is_empty()
        || rest.starts_with('/')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("refusing malformed download URL {url:?}");
    }
    Ok(())
}

/// Downloads `artifact` into `cache_dir` and verifies its size and SHA-256 digest. Returns the
/// verified file. A file that fails verification is deleted; a shorter prefix left by an
/// interrupted transfer is kept so the next attempt resumes it.
pub(crate) fn fetch_verified(
    fetcher: &dyn Fetcher,
    artifact: &ExpectedArtifact,
    cache_dir: &Path,
) -> Result<PathBuf> {
    let partial = cache_dir.join(artifact.cache_file_name());
    let mut current = regular_file_len(&partial)?;
    if current > artifact.size {
        remove_quietly(&partial);
        current = 0;
    }
    if current < artifact.size {
        if current > 0 {
            println!(
                "Resuming {} after {current} of {} bytes...",
                artifact.file_name, artifact.size
            );
        }
        if let Err(err) = fetcher.fetch_to_file(&artifact.url, &partial, artifact.size) {
            if !matches!(regular_file_len(&partial), Ok(len) if len < artifact.size) {
                remove_quietly(&partial);
            }
            return Err(err.context(format!(
                "download of {} was interrupted; nothing was installed and running it again \
                 resumes the download",
                artifact.file_name
            )));
        }
    }
    if let Err(err) = verify_file(&partial, artifact) {
        remove_quietly(&partial);
        return Err(err.context(format!(
            "rejected {}; nothing was installed and the file was deleted",
            artifact.file_name
        )));
    }
    Ok(partial)
}

/// Checks that `path` is a regular file with exactly the expected size and digest.
pub(crate) fn verify_file(path: &Path, artifact: &ExpectedArtifact) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("downloaded file {} is missing", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() != artifact.size {
        bail!(
            "size mismatch for {}: the trusted metadata lists {} bytes but {} bytes arrived \
             (truncated or corrupt download)",
            artifact.file_name,
            artifact.size,
            meta.len()
        );
    }
    let actual = sha256_file(path)?;
    if actual != artifact.sha256 {
        bail!(
            "SHA-256 mismatch for {}: expected {}, got {} (corrupt or tampered download)",
            artifact.file_name,
            artifact.sha256,
            actual
        );
    }
    Ok(())
}

/// Streams `path` through SHA-256.
pub(crate) fn sha256_file(path: &Path) -> Result<Sha256Digest> {
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    Ok(Sha256Digest(out))
}

/// Size of the regular file at `path`, `0` when it does not exist. Anything else at that
/// path (a directory or a symlink) is an error.
fn regular_file_len(path: &Path) -> Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.len()),
        Ok(_) => bail!(
            "{} is not a regular file; remove it and try again",
            path.display()
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

fn remove_quietly(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!("failed to remove {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_digests() {
        let hex = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        let digest = Sha256Digest::parse_hex(hex).unwrap();
        assert_eq!(digest.to_hex(), hex.to_ascii_lowercase());
        assert!(Sha256Digest::parse_hex("abc123").is_err());
        assert!(Sha256Digest::parse_hex(&"g".repeat(64)).is_err());
        assert!(Sha256Digest::parse_hex(&format!("{}0", &hex[..63])).is_ok());
        assert!(Sha256Digest::parse_hex(&format!("{hex}0")).is_err());
    }

    #[test]
    fn hashes_files_with_the_standard_test_vector() {
        let dir = std::env::temp_dir().join(format!(
            "ferrodroid-sha-{}",
            crate::instance_store::unique_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("abc");
        fs::write(&file, b"abc").unwrap();
        let digest = sha256_file(&file).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            digest.to_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn only_https_urls_are_accepted() {
        assert!(require_https("https://example.org/a.zip").is_ok());
        assert!(require_https("http://example.org/a.zip").is_err());
        assert!(require_https("file:///etc/passwd").is_err());
        assert!(require_https("https://").is_err());
        assert!(require_https("https://example.org/a b.zip").is_err());
        assert!(require_https("-ohttps://example.org").is_err());
    }
}
