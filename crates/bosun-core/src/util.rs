use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use walkdir::WalkDir;

static NEVER: AtomicBool = AtomicBool::new(false);

/// Bir dosya ya da dizinin diskteki toplam boyutu (sembolik bağlar takip edilmez).
pub fn path_size(path: &Path) -> u64 {
    path_size_with(path, &NEVER)
}

/// Aynı dosya sistemi içinde ve iptal bayrağına uyarak bir dosya ya da dizinin toplam boyutunu ölçer.
pub fn path_size_with(path: &Path, cancel: &AtomicBool) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    for (n, entry) in WalkDir::new(path)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_map(Result::ok)
        .enumerate()
    {
        if n % 2048 == 0 && cancel.load(Ordering::Relaxed) {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if let Ok(m) = entry.metadata() {
            total += m.len();
        }
    }
    total
}

/// Dile göre ondalık ayırıcıyla boyut: İngilizcede "1.4 GB", Türkçede "1,4 GB".
pub fn bytes_in(bytes: u64, lang: crate::Lang) -> String {
    let s = human_bytes(bytes);
    match lang {
        crate::Lang::En => s,
        crate::Lang::Tr => s.replace('.', ","),
    }
}

/// İnsan tarafından okunabilir boyut: 1.4 GB, 320 MB …
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_bytes_formats() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn path_size_counts_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("a/x"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.path().join("y"), vec![0u8; 50]).unwrap();
        assert_eq!(path_size(dir.path()), 150);
    }
}
