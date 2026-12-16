//! Zamanlanmış bakım raporu: son N günün temizlik özeti, temizlenebilir alan ve sistem sağlığı.
//!
//! Yalnızca okur ve özetler; hiçbir şeyi kendisi değiştirmez.

use crate::categories::{CategoryId, Safety};
use crate::growth::Growth;
use crate::i18n::Lang;
use crate::metrics::Snapshot;
use crate::rules::{Finding, Severity};
use crate::scan::ScanResult;
use crate::util::bytes_in;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReportCategory {
    pub id: CategoryId,
    pub title: String,
    pub bytes: u64,
    pub item_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MaintenanceReport {
    pub generated_at: DateTime<Utc>,
    pub period_days: u32,
    pub freed_in_period_bytes: u64,
    pub cleanups_in_period: u32,
    pub reclaimable_bytes: u64,
    pub top_categories: Vec<ReportCategory>,
    pub active_warnings: usize,
    pub warning_titles: Vec<String>,
    pub failed_units_count: usize,
    pub growing_apps: Vec<String>,
    pub root_disk_percent: Option<f32>,
    pub root_disk_free_bytes: Option<u64>,
    pub advice_count: usize,
}

pub struct ReportInput<'a> {
    pub now: DateTime<Utc>,
    pub period_days: u32,
    pub audit_entries: &'a [Value],
    pub snapshot: Option<&'a Snapshot>,
    pub scan: Option<&'a ScanResult>,
    pub findings: &'a [Finding],
    pub advice_count: usize,
    pub failed_units: &'a [String],
    pub growing: &'a [Growth],
}

pub fn build(input: &ReportInput<'_>) -> MaintenanceReport {
    let period_days = input.period_days.max(1);
    let cutoff = input.now - Duration::days(i64::from(period_days));
    let mut freed_in_period_bytes = 0u64;
    let mut cleanups_in_period = 0u32;

    for entry in input.audit_entries {
        let Some(ts) = entry["ts"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
        else {
            continue;
        };
        if ts < cutoff {
            continue;
        }
        match entry["kind"].as_str() {
            Some("plan_executed") => {
                if entry["data"]["dry_run"].as_bool().unwrap_or(false) {
                    continue;
                }
                freed_in_period_bytes += entry["data"]["freed_bytes"].as_u64().unwrap_or(0);
                cleanups_in_period += 1;
            }
            Some("admin_action") => {
                if !entry["data"]["ok"].as_bool().unwrap_or(false) {
                    continue;
                }
                freed_in_period_bytes += entry["data"]["freed_bytes"].as_u64().unwrap_or(0);
                cleanups_in_period += 1;
            }
            _ => {}
        }
    }

    let (reclaimable_bytes, top_categories) = match input.scan {
        Some(scan) => {
            let mut cats: Vec<ReportCategory> = scan
                .categories
                .iter()
                .filter(|c| c.bytes > 0 && c.safety != Safety::ReviewOnly)
                .map(|c| ReportCategory {
                    id: c.id,
                    title: c.title.clone(),
                    bytes: c.bytes,
                    item_count: c.item_count,
                })
                .collect();
            cats.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));
            cats.truncate(5);
            (scan.reclaimable_bytes(), cats)
        }
        None => (0, Vec::new()),
    };

    let warnings: Vec<&Finding> = input
        .findings
        .iter()
        .filter(|f| !f.muted && f.severity >= Severity::Warning)
        .collect();
    let active_warnings = warnings.len();
    let warning_titles = warnings
        .into_iter()
        .take(5)
        .map(|f| f.title.clone())
        .collect();

    let root_disk = input
        .snapshot
        .and_then(|s| s.disks.iter().find(|d| d.mount == "/"));

    MaintenanceReport {
        generated_at: input.now,
        period_days,
        freed_in_period_bytes,
        cleanups_in_period,
        reclaimable_bytes,
        top_categories,
        active_warnings,
        warning_titles,
        failed_units_count: input.failed_units.len(),
        growing_apps: input.growing.iter().map(|g| g.name.clone()).collect(),
        root_disk_percent: root_disk.map(|d| d.used_percent()),
        root_disk_free_bytes: root_disk.map(|d| d.available),
        advice_count: input.advice_count,
    }
}

impl MaintenanceReport {
    pub fn to_markdown(&self, lang: Lang) -> String {
        let mut out = String::new();
        let date = self.generated_at.format("%Y-%m-%d %H:%M UTC");
        let freed = bytes_in(self.freed_in_period_bytes, lang);
        let reclaimable = bytes_in(self.reclaimable_bytes, lang);

        match lang {
            Lang::En => {
                out.push_str(&format!(
                    "# Bosun Maintenance Report ({date}, last {} days)\n\n",
                    self.period_days
                ));
                out.push_str(&format!(
                    "- **Freed in last {} days:** {} ({} cleanup{})\n",
                    self.period_days,
                    freed,
                    self.cleanups_in_period,
                    if self.cleanups_in_period == 1 {
                        ""
                    } else {
                        "s"
                    }
                ));
                out.push_str(&format!("- **Reclaimable now:** {reclaimable}\n"));
                if let (Some(pct), Some(free)) = (self.root_disk_percent, self.root_disk_free_bytes)
                {
                    out.push_str(&format!(
                        "- **System disk (`/`):** {:.0}% used ({} free)\n",
                        pct,
                        bytes_in(free, lang)
                    ));
                }
                out.push_str(&format!(
                    "- **Active warnings:** {} · **Failed services:** {} · **Suggested settings:** {}\n",
                    self.active_warnings, self.failed_units_count, self.advice_count
                ));
                if !self.top_categories.is_empty() {
                    out.push_str("\n## Top cleanable areas\n");
                    for c in &self.top_categories {
                        out.push_str(&format!(
                            "- **{}:** {} ({} items)\n",
                            c.title,
                            bytes_in(c.bytes, lang),
                            c.item_count
                        ));
                    }
                }
                if !self.warning_titles.is_empty() {
                    out.push_str("\n## Active warnings\n");
                    for w in &self.warning_titles {
                        out.push_str(&format!("- {w}\n"));
                    }
                }
                if !self.growing_apps.is_empty() {
                    out.push_str(&format!(
                        "\n## Growing memory usage\n- {}\n",
                        self.growing_apps.join(", ")
                    ));
                }
            }
            Lang::Tr => {
                out.push_str(&format!(
                    "# Bosun Bakım Raporu ({date}, son {} gün)\n\n",
                    self.period_days
                ));
                out.push_str(&format!(
                    "- **Son {} günde boşaltılan:** {} ({} temizlik)\n",
                    self.period_days, freed, self.cleanups_in_period
                ));
                out.push_str(&format!("- **Şu an temizlenebilir:** {reclaimable}\n"));
                if let (Some(pct), Some(free)) = (self.root_disk_percent, self.root_disk_free_bytes)
                {
                    out.push_str(&format!(
                        "- **Sistem diski (`/`):** %{:.0} dolu ({} boş)\n",
                        pct,
                        bytes_in(free, lang)
                    ));
                }
                out.push_str(&format!(
                    "- **Etkin uyarılar:** {} · **Başarısız servisler:** {} · **Ayar önerileri:** {}\n",
                    self.active_warnings, self.failed_units_count, self.advice_count
                ));
                if !self.top_categories.is_empty() {
                    out.push_str("\n## En büyük temizlenebilir alanlar\n");
                    for c in &self.top_categories {
                        out.push_str(&format!(
                            "- **{}:** {} ({} öğe)\n",
                            c.title,
                            bytes_in(c.bytes, lang),
                            c.item_count
                        ));
                    }
                }
                if !self.warning_titles.is_empty() {
                    out.push_str("\n## Etkin uyarılar\n");
                    for w in &self.warning_titles {
                        out.push_str(&format!("- {w}\n"));
                    }
                }
                if !self.growing_apps.is_empty() {
                    out.push_str(&format!(
                        "\n## Bellek kullanımı büyüyen uygulamalar\n- {}\n",
                        self.growing_apps.join(", ")
                    ));
                }
            }
        }
        out
    }

    pub fn notification_summary(&self, lang: Lang) -> (String, String) {
        let reclaimable = bytes_in(self.reclaimable_bytes, lang);
        let freed = bytes_in(self.freed_in_period_bytes, lang);
        let title = if self.reclaimable_bytes > 0 {
            lang.s(
                format!("Bosun · Weekly report ({reclaimable} reclaimable)"),
                format!("Bosun · Haftalık rapor ({reclaimable} yer açılabilir)"),
            )
        } else {
            lang.s(
                "Bosun · Weekly maintenance report",
                "Bosun · Haftalık bakım raporu",
            )
        };

        let mut parts = Vec::new();
        if self.freed_in_period_bytes > 0 {
            parts.push(lang.s(
                format!("{freed} freed in the last {} days.", self.period_days),
                format!("Son {} günde {freed} boşaltıldı.", self.period_days),
            ));
        }
        if self.active_warnings > 0 || self.failed_units_count > 0 {
            parts.push(lang.s(
                format!(
                    "{} warning(s), {} failed service(s).",
                    self.active_warnings, self.failed_units_count
                ),
                format!(
                    "{} uyarı, {} başarısız servis.",
                    self.active_warnings, self.failed_units_count
                ),
            ));
        }
        if self.reclaimable_bytes > 0 {
            parts.push(lang.s(
                "Open Bosun to review; nothing is removed until you approve.",
                "İncelemek için Bosun'u açın; siz onaylamadan hiçbir şey silinmez.",
            ));
        } else if parts.is_empty() {
            parts.push(lang.s("Everything looks healthy.", "Sistem sağlıklı görünüyor."));
        }

        (title, parts.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::categories::Method;
    use crate::metrics::DiskInfo;
    use crate::scan::CategoryScan;
    use serde_json::json;

    fn sample_snapshot() -> Snapshot {
        Snapshot {
            ts: Utc::now(),
            cpu_percent: 12.0,
            cpu_count: 8,
            mem_total: 16 * 1024 * 1024 * 1024,
            mem_used: 8 * 1024 * 1024 * 1024,
            swap_total: 0,
            swap_used: 0,
            load_avg: [0.5, 0.4, 0.3],
            uptime_secs: 3600,
            disks: vec![DiskInfo {
                mount: "/".into(),
                device: "/dev/nvme0n1p2".into(),
                fs: "ext4".into(),
                total: 100 * 1024 * 1024 * 1024,
                available: 25 * 1024 * 1024 * 1024,
            }],
            temps: vec![],
            net_rx_bps: 0,
            net_tx_bps: 0,
            battery: None,
            gpu: None,
            disk_read_bps: 0,
            disk_write_bps: 0,
            top_apps: vec![],
        }
    }

    fn cat(id: CategoryId, title: &str, bytes: u64, safety: Safety) -> CategoryScan {
        CategoryScan {
            id,
            title: title.into(),
            description: String::new(),
            safety,
            method: Method::Trash,
            bulk_selectable: safety != Safety::ReviewOnly,
            manual_command: None,
            admin_action: None,
            bytes,
            item_count: 3,
            truncated: false,
            locked: None,
            items: vec![],
        }
    }

    #[test]
    fn builds_period_totals_and_filters_findings_and_categories() {
        let now = Utc::now();
        let audit = vec![
            json!({
                "ts": (now - Duration::days(2)).to_rfc3339(),
                "kind": "plan_executed",
                "data": { "freed_bytes": 1_000_000, "dry_run": false }
            }),
            json!({
                "ts": (now - Duration::days(1)).to_rfc3339(),
                "kind": "plan_executed",
                "data": { "freed_bytes": 9_999_999, "dry_run": true }
            }),
            json!({
                "ts": (now - Duration::days(3)).to_rfc3339(),
                "kind": "admin_action",
                "data": { "ok": true, "freed_bytes": 500_000 }
            }),
            json!({
                "ts": (now - Duration::days(3)).to_rfc3339(),
                "kind": "admin_action",
                "data": { "ok": false, "freed_bytes": 777_777 }
            }),
            json!({
                "ts": (now - Duration::days(10)).to_rfc3339(),
                "kind": "plan_executed",
                "data": { "freed_bytes": 8_000_000, "dry_run": false }
            }),
        ];

        let scan = ScanResult {
            ts: now,
            duration_ms: 42,
            categories: vec![
                cat(CategoryId::Thumbnails, "Thumbnails", 200, Safety::Safe),
                cat(
                    CategoryId::LargeFiles,
                    "Large files",
                    9999,
                    Safety::ReviewOnly,
                ),
                cat(
                    CategoryId::BrowserCache,
                    "Browser cache",
                    5000,
                    Safety::Safe,
                ),
            ],
        };

        let findings = vec![
            Finding {
                id: "info".into(),
                severity: Severity::Info,
                title: "Info".into(),
                detail: String::new(),
                category: None,
                muted: false,
            },
            Finding {
                id: "muted".into(),
                severity: Severity::Critical,
                title: "Muted".into(),
                detail: String::new(),
                category: None,
                muted: true,
            },
            Finding {
                id: "warn".into(),
                severity: Severity::Warning,
                title: "Disk high".into(),
                detail: String::new(),
                category: None,
                muted: false,
            },
        ];

        let snap = sample_snapshot();
        let failed = vec!["foo.service".to_string()];
        let growing = vec![Growth {
            name: "firefox".into(),
            bytes_per_hour: 120 * 1024 * 1024,
            minutes: 60,
            now_bytes: 2 * 1024 * 1024 * 1024,
        }];

        let report = build(&ReportInput {
            now,
            period_days: 7,
            audit_entries: &audit,
            snapshot: Some(&snap),
            scan: Some(&scan),
            findings: &findings,
            advice_count: 2,
            failed_units: &failed,
            growing: &growing,
        });

        assert_eq!(report.freed_in_period_bytes, 1_500_000);
        assert_eq!(report.cleanups_in_period, 2);
        assert_eq!(report.reclaimable_bytes, 5200);
        assert_eq!(report.top_categories.len(), 2);
        assert_eq!(report.top_categories[0].id, CategoryId::BrowserCache);
        assert_eq!(report.top_categories[1].id, CategoryId::Thumbnails);
        assert_eq!(report.active_warnings, 1);
        assert_eq!(report.warning_titles, vec!["Disk high"]);
        assert_eq!(report.failed_units_count, 1);
        assert_eq!(report.growing_apps, vec!["firefox"]);
        assert_eq!(report.root_disk_percent, Some(75.0));
        assert_eq!(report.root_disk_free_bytes, Some(25 * 1024 * 1024 * 1024));
        assert_eq!(report.advice_count, 2);

        let md_en = report.to_markdown(Lang::En);
        assert!(md_en.contains("Bosun Maintenance Report"));
        assert!(md_en.contains("Browser cache"));
        let md_tr = report.to_markdown(Lang::Tr);
        assert!(md_tr.contains("Bosun Bakım Raporu"));
        assert!(md_tr.contains("Browser cache"));

        let (t_en, b_en) = report.notification_summary(Lang::En);
        assert!(t_en.contains("Weekly report"));
        assert!(b_en.contains("1 warning(s)"));
        let (t_tr, b_tr) = report.notification_summary(Lang::Tr);
        assert!(t_tr.contains("Haftalık rapor"));
        assert!(b_tr.contains("1 uyarı"));
    }
}
