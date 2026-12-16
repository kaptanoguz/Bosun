//! bosun-helper — Bosun'un yönetici yetkisi gerektiren işleri yapan yardımcısı.
//!
//! `pkexec /usr/lib/bosun/bosun-helper <eylem>` ile çalıştırılır. Güvenlik ilkeleri:
//! - Tek bir argüman kabul eder ve bu argüman sabit bir eylem listesinden olmalıdır.
//!   Yol, sayı ya da komut gibi serbest girdi **hiçbir şekilde** alınmaz.
//! - Çalıştırdığı her program mutlak yolla çağrılır; ortam değişkenleri temizlenir.
//! - Yazdığı dosyalar sabit adlıdır ve yalnızca `/etc/systemd/journald.conf.d` ile
//!   `/etc/sysctl.d` altındadır; geri alma eylemleri yalnızca bu dosyaları siler.
//! - Sonucu stdout'a tek satır JSON olarak yazar.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, ExitCode};

const JOURNALD_DROPIN: &str = "/etc/systemd/journald.conf.d/60-bosun.conf";
const SYSCTL_DROPIN: &str = "/etc/sysctl.d/60-bosun-swappiness.conf";
const APT_ARCHIVES: &str = "/var/cache/apt/archives";
const COREDUMP_DIR: &str = "/var/lib/systemd/coredump";
/// journald hedef boyutu; bosun-core'daki `admin::JOURNAL_TARGET` ile aynı olmalı (testte denetlenir).
const JOURNAL_TARGET: &str = "500M";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    JournalVacuum,
    AptClean,
    JournaldLimit,
    JournaldLimitUndo,
    SnapRetain,
    SnapRetainUndo,
    Swappiness,
    SwappinessUndo,
    FlatpakUnused,
    AptAutoremove,
    PurgeResidual,
    RemoveOldKernels,
    CleanCoredumps,
}

impl Action {
    pub const ALL: [Action; 13] = [
        Action::JournalVacuum,
        Action::AptClean,
        Action::JournaldLimit,
        Action::JournaldLimitUndo,
        Action::SnapRetain,
        Action::SnapRetainUndo,
        Action::Swappiness,
        Action::SwappinessUndo,
        Action::FlatpakUnused,
        Action::AptAutoremove,
        Action::PurgeResidual,
        Action::RemoveOldKernels,
        Action::CleanCoredumps,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Action::JournalVacuum => "journal-vacuum",
            Action::AptClean => "apt-clean",
            Action::JournaldLimit => "journald-limit",
            Action::JournaldLimitUndo => "journald-limit-undo",
            Action::SnapRetain => "snap-retain",
            Action::SnapRetainUndo => "snap-retain-undo",
            Action::Swappiness => "swappiness",
            Action::SwappinessUndo => "swappiness-undo",
            Action::FlatpakUnused => "flatpak-unused",
            Action::AptAutoremove => "apt-autoremove",
            Action::PurgeResidual => "purge-residual",
            Action::RemoveOldKernels => "remove-old-kernels",
            Action::CleanCoredumps => "clean-coredumps",
        }
    }

    pub fn parse(s: &str) -> Option<Action> {
        Action::ALL.into_iter().find(|a| a.id() == s)
    }
}

struct Outcome {
    message: String,
    freed_bytes: u64,
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    run_env(program, args, &[])
}

fn run_env(program: &str, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .envs(extra_env.iter().copied())
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{program} {}: {}", args.join(" "), text.trim()))
    }
}

/// `journalctl --disk-usage` çıktısından bayt: "... take up 1.2G in the file system."
pub fn parse_journal_usage(text: &str) -> Option<u64> {
    let idx = text.find("take up ")? + "take up ".len();
    let token = text[idx..].split_whitespace().next()?;
    let split = token
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(token.len());
    let (num, unit) = token.split_at(split);
    let value: f64 = num.parse().ok()?;
    let mult = match unit.chars().next().map(|c| c.to_ascii_uppercase()) {
        None | Some('B') => 1.0,
        Some('K') => 1024.0,
        Some('M') => 1024.0 * 1024.0,
        Some('G') => 1024.0 * 1024.0 * 1024.0,
        Some('T') => 1024f64.powi(4),
        _ => return None,
    };
    Some((value * mult) as u64)
}

fn journal_usage() -> u64 {
    run("/usr/bin/journalctl", &["--disk-usage"])
        .ok()
        .and_then(|t| parse_journal_usage(&t))
        .unwrap_or(0)
}

fn deb_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|x| x == "deb"))
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

/// Bir dizinin toplam boyutu (sembolik bağlar takip edilmez).
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .map(|e| match e.path().symlink_metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) if m.is_file() => m.len(),
            _ => 0,
        })
        .sum()
}

fn write_file(path: &str, content: &str) -> Result<(), String> {
    let p = Path::new(path);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(p, content).map_err(|e| format!("{path}: {e}"))
}

fn remove_file(path: &str) -> Result<bool, String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{path}: {e}")),
    }
}

fn perform(action: Action) -> Result<Outcome, String> {
    match action {
        Action::JournalVacuum => {
            let before = journal_usage();
            run(
                "/usr/bin/journalctl",
                &[&format!("--vacuum-size={JOURNAL_TARGET}")],
            )?;
            let after = journal_usage();
            Ok(Outcome {
                message: format!("journal vacuumed to {JOURNAL_TARGET}"),
                freed_bytes: before.saturating_sub(after),
            })
        }
        Action::AptClean => {
            let before = deb_bytes(Path::new(APT_ARCHIVES));
            run("/usr/bin/apt-get", &["clean"])?;
            let after = deb_bytes(Path::new(APT_ARCHIVES));
            Ok(Outcome {
                message: "apt cache cleaned".into(),
                freed_bytes: before.saturating_sub(after),
            })
        }
        Action::JournaldLimit => {
            write_file(JOURNALD_DROPIN, &format!("# Bosun tarafından yazıldı; Bosun > Ayarlar'dan geri alınabilir.\n[Journal]\nSystemMaxUse={JOURNAL_TARGET}\n"))?;
            run("/usr/bin/systemctl", &["restart", "systemd-journald"])?;
            Ok(Outcome {
                message: "journald limited to 500M".into(),
                freed_bytes: 0,
            })
        }
        Action::JournaldLimitUndo => {
            remove_file(JOURNALD_DROPIN)?;
            run("/usr/bin/systemctl", &["restart", "systemd-journald"])?;
            Ok(Outcome {
                message: "journald limit removed".into(),
                freed_bytes: 0,
            })
        }
        Action::SnapRetain | Action::SnapRetainUndo => {
            if !Path::new("/usr/bin/snap").exists() {
                return Err("snap is not installed".into());
            }
            let value = if action == Action::SnapRetain {
                "refresh.retain=2"
            } else {
                "refresh.retain=3"
            };
            run("/usr/bin/snap", &["set", "system", value])?;
            Ok(Outcome {
                message: format!("snap {value}"),
                freed_bytes: 0,
            })
        }
        Action::Swappiness => {
            write_file(SYSCTL_DROPIN, "# Bosun tarafından yazıldı; Bosun > Ayarlar'dan geri alınabilir.\nvm.swappiness=20\n")?;
            run("/usr/sbin/sysctl", &["-q", "-w", "vm.swappiness=20"])?;
            Ok(Outcome {
                message: "vm.swappiness=20".into(),
                freed_bytes: 0,
            })
        }
        Action::FlatpakUnused => {
            if !Path::new("/usr/bin/flatpak").exists() {
                return Err("flatpak is not installed".into());
            }
            let before = dir_bytes(Path::new("/var/lib/flatpak/runtime"));
            let out = run(
                "/usr/bin/flatpak",
                &[
                    "uninstall",
                    "--system",
                    "--unused",
                    "--assumeyes",
                    "--noninteractive",
                ],
            )?;
            let after = dir_bytes(Path::new("/var/lib/flatpak/runtime"));
            // Flatpak'in kendi özetini ilet: neyi kaldırdığı ya da neden hiçbir şey yapmadığı.
            let summary: Vec<&str> = out
                .lines()
                .map(str::trim)
                .filter(|l| {
                    l.starts_with("Uninstalling")
                        || l.contains("Nothing unused")
                        || l.starts_with("Info:")
                })
                .take(20)
                .collect();
            let message = if summary.is_empty() {
                "flatpak finished".to_string()
            } else {
                summary.join("\n")
            };
            Ok(Outcome {
                message,
                freed_bytes: before.saturating_sub(after),
            })
        }
        Action::AptAutoremove => {
            let out = run_env(
                "/usr/bin/apt-get",
                &["autoremove", "--purge", "-y"],
                &[("DEBIAN_FRONTEND", "noninteractive")],
            )?;
            let removed = out
                .lines()
                .filter(|l| l.starts_with("Removing ") || l.starts_with("Purging "))
                .count();
            Ok(Outcome {
                message: format!("{removed} package steps completed"),
                freed_bytes: 0,
            })
        }
        Action::PurgeResidual => {
            let status = run(
                "/usr/bin/dpkg-query",
                &["-W", "-f=${db:Status-Abbrev} ${Package}\n"],
            )?;
            // Paket adları dpkg'nin kendisinden gelir; yine de yalnızca geçerli karakterleri kabul et.
            let names: Vec<&str> = status
                .lines()
                .filter_map(|l| l.strip_prefix("rc "))
                .map(str::trim)
                .filter(|n| {
                    !n.is_empty()
                        && n.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "+-.:".contains(c))
                })
                .collect();
            if names.is_empty() {
                return Ok(Outcome {
                    message: "nothing to purge".into(),
                    freed_bytes: 0,
                });
            }
            let mut args = vec!["--purge"];
            args.extend(names.iter().copied());
            run("/usr/bin/dpkg", &args)?;
            Ok(Outcome {
                message: format!("{} packages purged", names.len()),
                freed_bytes: 0,
            })
        }
        Action::SwappinessUndo => {
            remove_file(SYSCTL_DROPIN)?;
            // Dağıtım varsayılanına dön.
            run("/usr/sbin/sysctl", &["-q", "-w", "vm.swappiness=60"])?;
            Ok(Outcome {
                message: "vm.swappiness=60".into(),
                freed_bytes: 0,
            })
        }
        Action::RemoveOldKernels => {
            let uname = run("/usr/bin/uname", &["-r"])?;
            let dpkg = run(
                "/usr/bin/dpkg-query",
                &[
                    "-W",
                    "-f=${Status}\t${Package}\t${Installed-Size}\n",
                    "linux-image-*",
                    "linux-headers-*",
                    "linux-modules-*",
                    "linux-tools-*",
                    "linux-cloud-tools-*",
                ],
            )?;
            let (packages, freed_bytes) = removable_kernel_packages(Some(uname.trim()), &dpkg);
            if packages.is_empty() {
                return Ok(Outcome {
                    message: "no old kernels to remove".into(),
                    freed_bytes: 0,
                });
            }
            let mut args = vec!["purge", "-y"];
            args.extend(packages.iter().map(String::as_str));
            run_env(
                "/usr/bin/apt-get",
                &args,
                &[("DEBIAN_FRONTEND", "noninteractive")],
            )?;
            Ok(Outcome {
                message: format!("{} old kernel packages purged", packages.len()),
                freed_bytes,
            })
        }
        Action::CleanCoredumps => {
            let (removed, freed_bytes) = clean_regular_files_in(Path::new(COREDUMP_DIR))?;
            Ok(Outcome {
                message: format!("{removed} crash dump files deleted"),
                freed_bytes,
            })
        }
    }
}

/// Yalnızca doğrudan `dir` içindeki normal dosyaları siler; sembolik bağları ve alt klasörleri atlar.
fn clean_regular_files_in(dir: &Path) -> Result<(usize, u64), String> {
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut removed = 0usize;
    let mut freed = 0u64;
    for entry in rd.filter_map(Result::ok) {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let len = meta.len();
        std::fs::remove_file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        removed += 1;
        freed += len;
    }
    Ok((removed, freed))
}

const KERNEL_PREFIXES: &[&str] = &[
    "linux-image-unsigned-",
    "linux-image-",
    "linux-headers-",
    "linux-modules-extra-",
    "linux-modules-",
    "linux-tools-",
    "linux-cloud-tools-",
];

fn parse_release_stem(release: &str) -> Option<&str> {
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
    let after = &rest[abi_len..];
    if !after.is_empty() && !after.starts_with('-') {
        return None;
    }
    Some(&s[..ver.len() + 1 + abi_len])
}

fn parse_kernel_ver_key(stem: &str) -> Option<(u32, u32, u32, u32)> {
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

fn parse_kernel_pkg_stem(pkg: &str) -> Option<&str> {
    let rest = KERNEL_PREFIXES.iter().find_map(|p| pkg.strip_prefix(p))?;
    parse_release_stem(rest)
}

fn valid_pkg_name(pkg: &str) -> bool {
    pkg.starts_with("linux-")
        && pkg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.:".contains(&b))
}

/// Çalışan çekirdeği ve en yeni 2 çekirdeği her zaman koruyarak kaldırılabilecek paketleri döndürür.
fn removable_kernel_packages(
    running_release: Option<&str>,
    dpkg_output: &str,
) -> (Vec<String>, u64) {
    let Some(running) = running_release.and_then(parse_release_stem) else {
        return (Vec::new(), 0);
    };
    let mut by_ver: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for line in dpkg_output.lines() {
        let mut fields = line.split('\t');
        let (Some(status), Some(pkg), Some(size_kb)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if status != "install ok installed" || !valid_pkg_name(pkg) {
            continue;
        }
        let Some(stem) = parse_kernel_pkg_stem(pkg) else {
            continue;
        };
        let bytes = size_kb.trim().parse::<u64>().unwrap_or(0) * 1024;
        by_ver
            .entry(stem.to_string())
            .or_default()
            .push((pkg.to_string(), bytes));
    }
    let mut versions: Vec<(String, Vec<(String, u64)>)> = by_ver.into_iter().collect();
    versions.sort_by(|(a, _), (b, _)| {
        parse_kernel_ver_key(b)
            .cmp(&parse_kernel_ver_key(a))
            .then_with(|| b.cmp(a))
    });

    let mut pkgs = Vec::new();
    let mut freed = 0u64;
    for (idx, (ver, mut list)) in versions.into_iter().enumerate() {
        if ver == running || idx < 2 {
            continue;
        }
        list.sort_by(|a, b| a.0.cmp(&b.0));
        for (p, b) in list {
            pkgs.push(p);
            freed += b;
        }
    }
    (pkgs, freed)
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn is_root() -> bool {
    // Etkin UID'yi /proc'tan oku (libc bağımlılığı olmadan).
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .map(|l| l.split_whitespace().nth(2) == Some("0"))
        })
        .unwrap_or(false)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && args[0] == "--version" {
        println!("bosun-helper {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let action = match args.as_slice() {
        [a] => Action::parse(a),
        _ => None,
    };
    let Some(action) = action else {
        let ids: Vec<&str> = Action::ALL.iter().map(|a| a.id()).collect();
        println!(
            "{{\"ok\":false,\"error\":{}}}",
            json_str(&format!("usage: bosun-helper <{}>", ids.join("|")))
        );
        return ExitCode::from(2);
    };
    if !is_root() {
        println!(
            "{{\"ok\":false,\"action\":{},\"error\":\"must run as root via pkexec\"}}",
            json_str(action.id())
        );
        return ExitCode::from(3);
    }
    match perform(action) {
        Ok(o) => {
            println!(
                "{{\"ok\":true,\"action\":{},\"message\":{},\"freed_bytes\":{}}}",
                json_str(action.id()),
                json_str(&o.message),
                o.freed_bytes
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            println!(
                "{{\"ok\":false,\"action\":{},\"error\":{}}}",
                json_str(action.id()),
                json_str(&e)
            );
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_actions_parse() {
        for a in Action::ALL {
            assert_eq!(Action::parse(a.id()), Some(a));
        }
        for bad in [
            "",
            "rm",
            "apt-clean; rm -rf /",
            "../journal-vacuum",
            "APT-CLEAN",
            "journal-vacuum ",
        ] {
            assert_eq!(Action::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn every_core_action_is_supported() {
        // Arayüzün/servisin bildiği her eylem yardımcıda da olmalı.
        for id in bosun_core::admin::ALL_IDS {
            assert!(
                Action::parse(id).is_some(),
                "yardımcı {id} eylemini bilmiyor"
            );
        }
    }

    #[test]
    fn journal_target_matches_core() {
        assert_eq!(JOURNAL_TARGET, bosun_core::admin::JOURNAL_TARGET);
    }

    #[test]
    fn json_escaping() {
        assert_eq!(json_str("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }

    #[test]
    fn journal_usage_parses() {
        assert_eq!(
            parse_journal_usage("Archived and active journals take up 2.0G in the file system."),
            Some(2 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn removable_kernels_keep_running_and_latest_two() {
        let dpkg = "\
install ok installed\tlinux-image-generic\t18
install ok installed\tlinux-headers-generic\t18
install ok installed\tlinux-image-6.8.0-45-generic\t14000
install ok installed\tlinux-image-6.8.0-99-generic\t14500
install ok installed\tlinux-image-6.8.0-151-generic\t14800
install ok installed\tlinux-image-6.8.0-155-generic\t14800
";
        let (pkgs, freed) = removable_kernel_packages(Some("6.8.0-155-generic"), dpkg);
        assert_eq!(
            pkgs,
            vec![
                "linux-image-6.8.0-99-generic",
                "linux-image-6.8.0-45-generic"
            ]
        );
        assert_eq!(freed, (14500 + 14000) * 1024);

        let (pkgs2, _) = removable_kernel_packages(Some("6.8.0-99-generic"), dpkg);
        assert_eq!(pkgs2, vec!["linux-image-6.8.0-45-generic"]);

        assert!(removable_kernel_packages(Some("invalid"), dpkg)
            .0
            .is_empty());
        assert!(removable_kernel_packages(None, dpkg).0.is_empty());
    }

    #[test]
    fn clean_regular_files_skips_symlinks_and_dirs() {
        let dir = std::env::temp_dir().join(format!("bosun-helper-cd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("core.1"), vec![1u8; 256]).unwrap();
        std::fs::write(dir.join("sub/keep"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("sub/keep"), dir.join("link")).unwrap();

        let (count, freed) = clean_regular_files_in(&dir).unwrap();
        assert_eq!(count, 1);
        assert_eq!(freed, 256);
        assert!(!dir.join("core.1").exists());
        assert!(dir.join("sub/keep").exists());
        assert!(dir.join("link").symlink_metadata().is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
