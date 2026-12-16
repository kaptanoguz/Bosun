//! Kurulu Linux çekirdekleri ve `/boot` kullanımı.
//!
//! Yalnızca okur: çalışan çekirdek ve en yeni yedek çekirdek (en az 2 çekirdek) her zaman
//! korumalı olarak işaretlenir. Kaldırma işlemi yalnızca kullanıcının şifresiyle
//! `bosun-helper remove-old-kernels` üzerinden yapılır.

use crate::scan::ScanItem;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const KERNEL_PREFIXES: &[&str] = &[
    "linux-image-unsigned-",
    "linux-image-",
    "linux-headers-",
    "linux-modules-extra-",
    "linux-modules-",
    "linux-tools-",
    "linux-cloud-tools-",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelStatus {
    Running,
    Protected,
    Removable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KernelInfo {
    pub version: String,
    pub status: KernelStatus,
    pub packages: Vec<String>,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootInfo {
    pub bytes: u64,
    pub file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KernelReport {
    pub running: Option<String>,
    pub boot: BootInfo,
    pub kernels: Vec<KernelInfo>,
    pub removable_bytes: u64,
    pub removable_packages: Vec<String>,
}

/// `MAJOR.MINOR.PATCH-ABI` ön ekini ayrıştırıp sayısal sıralama anahtarı döndürür.
pub fn parse_version_key(s: &str) -> Option<(u32, u32, u32, u32)> {
    let (stem, _) = split_release_stem(s)?;
    let (ver, abi) = stem.split_once('-')?;
    let mut nums = ver.split('.');
    let major = nums.next()?.parse::<u32>().ok()?;
    let minor = nums.next()?.parse::<u32>().ok()?;
    let patch = nums.next()?.parse::<u32>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    let abi = abi.parse::<u32>().ok()?;
    Some((major, minor, patch, abi))
}

fn split_release_stem(release: &str) -> Option<(&str, &str)> {
    let s = release.trim();
    let (ver, rest) = s.split_once('-')?;
    let mut parts = ver.split('.');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || a.is_empty()
        || b.is_empty()
        || c.is_empty()
        || !a.bytes().all(|x| x.is_ascii_digit())
        || !b.bytes().all(|x| x.is_ascii_digit())
        || !c.bytes().all(|x| x.is_ascii_digit())
    {
        return None;
    }
    let abi_len = rest.bytes().take_while(|x| x.is_ascii_digit()).count();
    if abi_len == 0 {
        return None;
    }
    let after_abi = &rest[abi_len..];
    if !after_abi.is_empty() && !after_abi.starts_with('-') {
        return None;
    }
    let stem_len = ver.len() + 1 + abi_len;
    Some((&s[..stem_len], after_abi))
}

/// `"6.8.0-155-generic"` -> `"6.8.0-155"`.
pub fn parse_release_version(release: &str) -> Option<String> {
    split_release_stem(release).map(|(stem, _)| stem.to_string())
}

/// `"linux-image-6.8.0-155-generic"` -> `Some("6.8.0-155")`;
/// `"linux-image-generic"` gibi meta-paketler `None` döner.
pub fn parse_package_version(pkg: &str) -> Option<String> {
    let rest = KERNEL_PREFIXES.iter().find_map(|p| pkg.strip_prefix(p))?;
    parse_release_version(rest)
}

pub fn analyze(running_release: Option<&str>, dpkg_output: &str, boot: BootInfo) -> KernelReport {
    analyze_with_sizes(running_release, dpkg_output, boot).0
}

fn analyze_with_sizes(
    running_release: Option<&str>,
    dpkg_output: &str,
    boot: BootInfo,
) -> (KernelReport, Vec<(String, u64)>) {
    let mut by_ver: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();

    for line in dpkg_output.lines() {
        let mut fields = line.split('\t');
        let Some(status) = fields.next() else {
            continue;
        };
        let Some(pkg) = fields.next() else {
            continue;
        };
        let Some(size_kb) = fields.next() else {
            continue;
        };
        if status != "install ok installed" {
            continue;
        }
        let Some(ver) = parse_package_version(pkg) else {
            continue;
        };
        let bytes = size_kb.trim().parse::<u64>().unwrap_or(0) * 1024;
        by_ver
            .entry(ver)
            .or_default()
            .push((pkg.to_string(), bytes));
    }

    let mut versions: Vec<(String, Vec<(String, u64)>)> = by_ver.into_iter().collect();
    versions.sort_by(|(a, _), (b, _)| {
        parse_version_key(b)
            .cmp(&parse_version_key(a))
            .then_with(|| b.cmp(a))
    });

    let running_stem = running_release.and_then(parse_release_version);
    let mut kernels = Vec::with_capacity(versions.len());
    let mut removable_packages = Vec::new();
    let mut removable_items = Vec::new();
    let mut removable_bytes = 0u64;

    for (idx, (ver, mut pkgs)) in versions.into_iter().enumerate() {
        pkgs.sort_by(|a, b| a.0.cmp(&b.0));
        let bytes: u64 = pkgs.iter().map(|(_, b)| *b).sum();
        let status = match &running_stem {
            // Çalışan çekirdek belirlenemezse güvenlik gereği hiçbirini kaldırma.
            None => KernelStatus::Protected,
            Some(run) if &ver == run => KernelStatus::Running,
            Some(_) if idx < 2 => KernelStatus::Protected,
            Some(_) => KernelStatus::Removable,
        };
        let pkg_names: Vec<String> = pkgs.iter().map(|(n, _)| n.clone()).collect();
        if status == KernelStatus::Removable {
            removable_bytes += bytes;
            for (n, b) in pkgs {
                removable_packages.push(n.clone());
                removable_items.push((n, b));
            }
        }
        kernels.push(KernelInfo {
            version: ver,
            status,
            packages: pkg_names,
            bytes,
        });
    }

    (
        KernelReport {
            running: running_stem,
            boot,
            kernels,
            removable_bytes,
            removable_packages,
        },
        removable_items,
    )
}

pub fn boot_info(dir: &Path) -> BootInfo {
    let Ok(root_meta) = dir.symlink_metadata() else {
        return BootInfo::default();
    };
    if !root_meta.is_dir() {
        return BootInfo::default();
    }
    let dev = root_meta.dev();
    let mut info = BootInfo::default();
    walk_boot(dir, dev, 2, &mut info);
    info
}

fn walk_boot(dir: &Path, dev: u64, depth: u32, info: &mut BootInfo) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.filter_map(Result::ok) {
        let p = e.path();
        let Ok(m) = p.symlink_metadata() else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        if m.is_dir() {
            if depth > 0 && m.dev() == dev {
                walk_boot(&p, dev, depth - 1, info);
            }
        } else if m.is_file() {
            info.bytes += m.len();
            info.file_count += 1;
        }
    }
}

fn read_running_and_dpkg() -> (Option<String>, String) {
    let uname = Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let dpkg = Command::new("dpkg-query")
        .args([
            "-W",
            "-f=${Status}\t${Package}\t${Installed-Size}\n",
            "linux-image-*",
            "linux-headers-*",
            "linux-modules-*",
            "linux-tools-*",
            "linux-cloud-tools-*",
        ])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    (uname, dpkg)
}

pub fn collect() -> KernelReport {
    let (uname, dpkg) = read_running_and_dpkg();
    let boot = boot_info(Path::new("/boot"));
    analyze(uname.as_deref(), &dpkg, boot)
}

pub fn scan_items() -> Vec<ScanItem> {
    let (uname, dpkg) = read_running_and_dpkg();
    let boot = boot_info(Path::new("/boot"));
    let (_, items) = analyze_with_sizes(uname.as_deref(), &dpkg, boot);
    items
        .into_iter()
        .map(|(pkg, bytes)| ScanItem {
            path: PathBuf::from(pkg),
            bytes,
            modified: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DPKG: &str = "\
install ok installed\tlinux-image-generic\t18
install ok installed\tlinux-headers-generic\t18
install ok installed\tlinux-image-hwe-24.04\t18
deinstall ok config-files\tlinux-image-6.8.0-40-generic\t14000
install ok installed\tlinux-image-6.8.0-45-generic\t14000
install ok installed\tlinux-headers-6.8.0-45\t80000
install ok installed\tlinux-image-6.8.0-99-generic\t14500
install ok installed\tlinux-image-6.8.0-151-generic\t14800
install ok installed\tlinux-image-6.8.0-155-generic\t14800
";

    #[test]
    fn ignores_meta_packages_and_sorts_numerically() {
        assert_eq!(parse_package_version("linux-image-generic"), None);
        assert_eq!(parse_package_version("linux-headers-generic"), None);
        assert_eq!(parse_package_version("linux-image-hwe-24.04"), None);
        assert_eq!(
            parse_package_version("linux-image-6.8.0-155-generic"),
            Some("6.8.0-155".into())
        );

        let rep = analyze(Some("6.8.0-155-generic"), SAMPLE_DPKG, BootInfo::default());
        let vers: Vec<&str> = rep.kernels.iter().map(|k| k.version.as_str()).collect();
        assert_eq!(vers, ["6.8.0-155", "6.8.0-151", "6.8.0-99", "6.8.0-45"]);
    }

    #[test]
    fn keeps_two_kernels_when_only_two_installed() {
        let dpkg = "\
install ok installed\tlinux-image-6.8.0-151-generic\t14800
install ok installed\tlinux-image-6.8.0-155-generic\t14800
";
        let rep = analyze(Some("6.8.0-155-generic"), dpkg, BootInfo::default());
        assert_eq!(rep.kernels.len(), 2);
        assert_eq!(rep.kernels[0].status, KernelStatus::Running);
        assert_eq!(rep.kernels[1].status, KernelStatus::Protected);
        assert!(rep.removable_packages.is_empty());
        assert_eq!(rep.removable_bytes, 0);
    }

    #[test]
    fn keeps_newest_two_and_running_kernel() {
        // Çalışan çekirdek en yeni sürümse ilk 2 çekirdek korunur, 3. ve 4. kaldırılabilir.
        let rep = analyze(Some("6.8.0-155-generic"), SAMPLE_DPKG, BootInfo::default());
        assert_eq!(rep.kernels[0].status, KernelStatus::Running);
        assert_eq!(rep.kernels[1].status, KernelStatus::Protected);
        assert_eq!(rep.kernels[2].status, KernelStatus::Removable);
        assert_eq!(rep.kernels[3].status, KernelStatus::Removable);
        assert_eq!(
            rep.removable_packages,
            vec![
                "linux-image-6.8.0-99-generic",
                "linux-headers-6.8.0-45",
                "linux-image-6.8.0-45-generic",
            ]
        );
        assert_eq!(rep.removable_bytes, (14500 + 80000 + 14000) * 1024);

        // Çalışan çekirdek 3. sıradaysa ilk 2 + çalışan (3 çekirdek) korunur.
        let rep2 = analyze(Some("6.8.0-99-generic"), SAMPLE_DPKG, BootInfo::default());
        assert_eq!(rep2.kernels[0].status, KernelStatus::Protected);
        assert_eq!(rep2.kernels[1].status, KernelStatus::Protected);
        assert_eq!(rep2.kernels[2].status, KernelStatus::Running);
        assert_eq!(rep2.kernels[3].status, KernelStatus::Removable);
        assert_eq!(
            rep2.removable_packages,
            vec!["linux-headers-6.8.0-45", "linux-image-6.8.0-45-generic"]
        );
    }

    #[test]
    fn protects_all_when_running_kernel_unknown() {
        let rep = analyze(None, SAMPLE_DPKG, BootInfo::default());
        assert!(rep
            .kernels
            .iter()
            .all(|k| k.status == KernelStatus::Protected));
        assert!(rep.removable_packages.is_empty());
    }
}
