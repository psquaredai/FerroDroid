//! Allocated space, like du -sx -B1. No merged views, file contents or runtime mounts.
use crate::{FerroPaths, protocol::DiskLayer};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags};
use std::collections::HashSet;
use std::io;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

pub struct Usage {
    pub bytes: u64,
    pub device: u64,
    pub inode: u64,
}

const DIR: OFlags = OFlags::DIRECTORY
    .union(OFlags::CLOEXEC)
    .union(OFlags::RDONLY);
const BELOW: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

/// Pin each directory relative to its parent, even if a guest changes the
/// tree while it is being counted. Never follow a symlink or cross a mount.
pub fn measure(paths: &FerroPaths, layer: &DiskLayer) -> io::Result<Usage> {
    layer.validate().map_err(io::Error::other)?;
    let root = fs::openat2(
        fs::CWD,
        &paths.data_root,
        DIR,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    let relative = match layer {
        DiskLayer::Instance(id) => format!("instances/{id}"),
        DiskLayer::Template(name) => format!("templates/{name}/data-base"),
    };
    let dir = fs::openat2(&root, relative, DIR, Mode::empty(), BELOW)?;
    let stat = fs::fstat(&dir)?;
    let mut walk = Walk {
        links: HashSet::new(),
        remaining: 1_000_000,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    let blocks = stat.st_blocks as u64 + walk.children(dir, 0)?;
    Ok(Usage {
        bytes: blocks.saturating_mul(512),
        device: stat.st_dev,
        inode: stat.st_ino,
    })
}

struct Walk {
    links: HashSet<u64>,
    remaining: usize,
    deadline: Instant,
}

impl Walk {
    fn children(&mut self, dir: OwnedFd, depth: usize) -> io::Result<u64> {
        if depth >= 96 {
            return Err(io::Error::other("disk scan too deep"));
        }
        let mut blocks = 0u64;
        for entry in Dir::read_from(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            if self.remaining == 0 || Instant::now() > self.deadline {
                return Err(io::Error::other("disk scan budget exhausted"));
            }
            self.remaining -= 1;
            let stat = match fs::statat(
                &dir,
                name,
                AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
            ) {
                Ok(s) => s,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(e) => return Err(e.into()),
            };
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let child = match fs::openat2(&dir, name, DIR, Mode::empty(), BELOW) {
                    Ok(fd) => fd,
                    Err(rustix::io::Errno::NOENT | rustix::io::Errno::XDEV) => continue,
                    Err(e) => return Err(e.into()),
                };
                blocks = blocks.saturating_add(self.children(child, depth + 1)?);
            } else if stat.st_nlink > 1 && !self.links.insert(stat.st_ino) {
                continue;
            }
            blocks = blocks.saturating_add(stat.st_blocks as u64);
        }
        Ok(blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };

    #[test]
    fn counts_blocks_once_and_never_follows_links() {
        let root = std::env::temp_dir().join(format!("fd-disk-{}", uuid::Uuid::new_v4()));
        let paths = FerroPaths::from_root(&root, root.join("run"));
        let upper = paths.instance_data_upper("a");
        let base = paths.template_data_base("game");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&base).unwrap();
        fs::write(upper.join("a"), vec![1u8; 65536]).unwrap();
        fs::hard_link(upper.join("a"), upper.join("b")).unwrap();
        fs::write(base.join("large"), vec![2u8; 131072]).unwrap();
        symlink(&base, upper.join("link")).unwrap();
        symlink(&base, paths.instance_dir("linked")).unwrap();
        let usage = measure(&paths, &DiskLayer::Instance("a".into())).unwrap();
        let expected = [
            paths.instance_dir("a"),
            upper.clone(),
            upper.join("a"),
            upper.join("link"),
        ]
        .iter()
        .map(|p| fs::symlink_metadata(p).unwrap().blocks() * 512)
        .sum::<u64>();
        assert_eq!(usage.bytes, expected);
        assert!(measure(&paths, &DiskLayer::Template("game".into())).is_ok());
        for id in ["linked", "missing", "../templates", "a/b"] {
            assert!(measure(&paths, &DiskLayer::Instance(id.into())).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
