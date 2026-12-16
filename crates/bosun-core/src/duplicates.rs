//! Yinelenen dosya bulucu: boyut → kısmi hash (ilk/son 4 KB) → tam SHA-256.
//!
//! Yalnızca okur; hiçbir şeyi silmez. Sabit bağlantılar (hardlink) aynı veriyi
//! paylaştığından yinelenen olarak sayılmaz. Sembolik bağlantılar ve gizli klasörler atlanır.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use walkdir::WalkDir;

pub const DEFAULT_MIN_BYTES: u64 = 1024 * 1024;
const PARTIAL_BYTES: usize = 4096;
const FULL_BUF_BYTES: usize = 64 * 1024;
const MAX_SCANNED_FILES: u64 = 200_000;
const MAX_GROUPS: usize = 200;
const SKIP_DIRS: &[&str] = &["node_modules", "target", "__pycache__", ".venv", "venv"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateFile {
    pub path: PathBuf,
    pub modified: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub hash: String,
    pub size: u64,
    pub wasted_bytes: u64,
    pub files: Vec<DuplicateFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateScan {
    pub root: PathBuf,
    pub min_bytes: u64,
    pub scanned_files: u64,
    pub groups: Vec<DuplicateGroup>,
    pub total_wasted_bytes: u64,
    pub skipped_unreadable: u64,
    pub truncated: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
struct Candidate {
    path: PathBuf,
    modified: Option<DateTime<Utc>>,
}

/// `root` altında (ev klasörü içinde olmalı) en az `min_bytes` boyutundaki yinelenen
/// dosyaları tarar.
pub fn scan(
    root: &Path,
    home: &Path,
    min_bytes: u64,
    cancel: &AtomicBool,
) -> std::io::Result<DuplicateScan> {
    let started = Instant::now();
    let root = crate::usage::within_home(root, home).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "path is outside the home folder",
        )
    })?;
    let root_meta = std::fs::symlink_metadata(&root)?;
    if !root_meta.is_dir() {
        return Err(std::io::Error::other("not a folder"));
    }

    let min_bytes = min_bytes.max(1);
    let mut scanned_files: u64 = 0;
    let mut skipped_unreadable: u64 = 0;
    let mut truncated = false;
    let mut cancelled = false;
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut by_size: HashMap<u64, Vec<Candidate>> = HashMap::new();

    let walker = WalkDir::new(&root)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                if name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()) {
                    return false;
                }
            }
            true
        });

    for entry in walker {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                skipped_unreadable += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else {
            skipped_unreadable += 1;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if !seen_inodes.insert((meta.dev(), meta.ino())) {
            continue;
        }
        scanned_files += 1;
        if scanned_files >= MAX_SCANNED_FILES {
            truncated = true;
            break;
        }
        let size = meta.len();
        if size < min_bytes {
            continue;
        }
        let modified = meta.modified().ok().map(DateTime::<Utc>::from);
        by_size.entry(size).or_default().push(Candidate {
            path: entry.into_path(),
            modified,
        });
    }

    if cancelled {
        return Ok(DuplicateScan {
            root,
            min_bytes,
            scanned_files,
            groups: Vec::new(),
            total_wasted_bytes: 0,
            skipped_unreadable,
            truncated,
            cancelled: true,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    // Aşama 2: aynı boyuttaki dosyalar için ilk/son 4 KB kısmi özet.
    let mut by_partial: HashMap<(u64, [u8; 32]), Vec<Candidate>> = HashMap::new();
    for (size, candidates) in by_size.into_iter().filter(|(_, v)| v.len() >= 2) {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        for c in candidates {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            match partial_hash(&c.path, size) {
                Ok(h) => by_partial.entry((size, h)).or_default().push(c),
                Err(_) => skipped_unreadable += 1,
            }
        }
        if cancelled {
            break;
        }
    }

    if cancelled {
        return Ok(DuplicateScan {
            root,
            min_bytes,
            scanned_files,
            groups: Vec::new(),
            total_wasted_bytes: 0,
            skipped_unreadable,
            truncated,
            cancelled: true,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    // Aşama 3: kısmi özeti eşleşenler için tam SHA-256.
    let mut by_full: HashMap<(u64, [u8; 32]), Vec<Candidate>> = HashMap::new();
    let mut buf = vec![0u8; FULL_BUF_BYTES];
    for ((size, _), candidates) in by_partial.into_iter().filter(|(_, v)| v.len() >= 2) {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        for c in candidates {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            match full_hash(&c.path, &mut buf) {
                Ok(h) => by_full.entry((size, h)).or_default().push(c),
                Err(_) => skipped_unreadable += 1,
            }
        }
        if cancelled {
            break;
        }
    }

    if cancelled {
        return Ok(DuplicateScan {
            root,
            min_bytes,
            scanned_files,
            groups: Vec::new(),
            total_wasted_bytes: 0,
            skipped_unreadable,
            truncated,
            cancelled: true,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    let mut groups: Vec<DuplicateGroup> = by_full
        .into_iter()
        .filter(|(_, v)| v.len() >= 2)
        .map(|((size, digest), candidates)| {
            let mut files: Vec<DuplicateFile> = candidates
                .into_iter()
                .map(|c| DuplicateFile {
                    path: c.path,
                    modified: c.modified,
                })
                .collect();
            files.sort_by(|a, b| {
                a.modified
                    .unwrap_or(DateTime::<Utc>::MAX_UTC)
                    .cmp(&b.modified.unwrap_or(DateTime::<Utc>::MAX_UTC))
                    .then_with(|| a.path.cmp(&b.path))
            });
            let wasted_bytes = size.saturating_mul((files.len() - 1) as u64);
            DuplicateGroup {
                hash: hex::encode(digest),
                size,
                wasted_bytes,
                files,
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        b.wasted_bytes
            .cmp(&a.wasted_bytes)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    if groups.len() > MAX_GROUPS {
        groups.truncate(MAX_GROUPS);
        truncated = true;
    }

    let total_wasted_bytes = groups.iter().map(|g| g.wasted_bytes).sum();

    Ok(DuplicateScan {
        root,
        min_bytes,
        scanned_files,
        groups,
        total_wasted_bytes,
        skipped_unreadable,
        truncated,
        cancelled: false,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

fn partial_hash(path: &Path, size: u64) -> std::io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    if size <= (PARTIAL_BYTES * 2) as u64 {
        let mut buf = vec![0u8; size as usize];
        f.read_exact(&mut buf)?;
        hasher.update(&buf);
    } else {
        let mut head = [0u8; PARTIAL_BYTES];
        f.read_exact(&mut head)?;
        hasher.update(head);
        f.seek(SeekFrom::End(-(PARTIAL_BYTES as i64)))?;
        let mut tail = [0u8; PARTIAL_BYTES];
        f.read_exact(&mut tail)?;
        hasher.update(tail);
    }
    Ok(hasher.finalize().into())
}

fn full_hash(path: &Path, buf: &mut [u8]) -> std::io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    loop {
        let n = f.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn finds_exact_duplicates_and_sorts_oldest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dir = home.join("Downloads");
        fs::create_dir_all(dir.join("sub")).unwrap();

        let payload = vec![0x42u8; 32 * 1024];
        let oldest = dir.join("oldest.bin");
        fs::write(&oldest, &payload).unwrap();
        thread::sleep(Duration::from_millis(20));
        let newer = dir.join("sub/newer.bin");
        fs::write(&newer, &payload).unwrap();
        fs::write(dir.join("unique.bin"), vec![0x99u8; 32 * 1024]).unwrap();

        let cancel = AtomicBool::new(false);
        let res = scan(&dir, home, 1024, &cancel).unwrap();
        assert!(!res.cancelled);
        assert_eq!(res.groups.len(), 1);
        assert_eq!(res.groups[0].size, 32 * 1024);
        assert_eq!(res.groups[0].wasted_bytes, 32 * 1024);
        assert_eq!(res.total_wasted_bytes, 32 * 1024);
        assert_eq!(res.groups[0].files.len(), 2);
        assert_eq!(res.groups[0].files[0].path, oldest.canonicalize().unwrap());
        assert_eq!(res.groups[0].files[1].path, newer.canonicalize().unwrap());
    }

    #[test]
    fn distinguishes_middle_bytes_and_head_tail_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // Aynı boyut, aynı baş ve son 4 KB, ortası farklı -> kısmi hash'ten geçip tam hash'te elenmeli.
        let mut mid_a = vec![0x11u8; 20 * 1024];
        let mut mid_b = mid_a.clone();
        mid_a[10 * 1024] = 0xAA;
        mid_b[10 * 1024] = 0xBB;
        fs::write(home.join("mid_a.bin"), &mid_a).unwrap();
        fs::write(home.join("mid_b.bin"), &mid_b).unwrap();

        // Aynı boyut, başı farklı -> kısmi hash'te elenmeli.
        let mut edge_a = vec![0x22u8; 20 * 1024];
        let mut edge_b = edge_a.clone();
        edge_a[0] = 0x01;
        edge_b[0] = 0x02;
        fs::write(home.join("edge_a.bin"), &edge_a).unwrap();
        fs::write(home.join("edge_b.bin"), &edge_b).unwrap();

        let res = scan(home, home, 1024, &AtomicBool::new(false)).unwrap();
        assert!(res.groups.is_empty());
    }

    #[test]
    fn ignores_hardlinks_symlinks_hidden_and_skip_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(home.join(".git")).unwrap();
        fs::create_dir_all(home.join("project/node_modules")).unwrap();

        let data = vec![0x55u8; 4096];
        let orig = home.join("orig.dat");
        fs::write(&orig, &data).unwrap();
        fs::hard_link(&orig, home.join("hardlink.dat")).unwrap();
        std::os::unix::fs::symlink(&orig, home.join("symlink.dat")).unwrap();
        fs::write(home.join(".ssh/copy.dat"), &data).unwrap();
        fs::write(home.join(".git/copy.dat"), &data).unwrap();
        fs::write(home.join("project/node_modules/copy.dat"), &data).unwrap();
        fs::write(home.join("small_a.dat"), b"tiny").unwrap();
        fs::write(home.join("small_b.dat"), b"tiny").unwrap();

        let res = scan(home, home, 1024, &AtomicBool::new(false)).unwrap();
        assert!(res.groups.is_empty());
        assert_eq!(res.scanned_files, 3);
    }

    #[test]
    fn cancellation_stops_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let data = vec![0x33u8; 4096];
        fs::write(home.join("a.bin"), &data).unwrap();
        fs::write(home.join("b.bin"), &data).unwrap();

        let cancel = AtomicBool::new(true);
        let res = scan(home, home, 1024, &cancel).unwrap();
        assert!(res.cancelled);
        assert!(res.groups.is_empty());
    }

    #[test]
    fn rejects_paths_outside_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let err = scan(&outside, &home, 1024, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
