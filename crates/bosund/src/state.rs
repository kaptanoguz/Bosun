//! Daemon'un paylaşılan durumu ve arka plan döngüleri.

use crate::audit::AuditLog;
use crate::notify::Notifier;
use bosun_core::advice::{self, Advice};
use bosun_core::config::Config;
use bosun_core::containers;
use bosun_core::disk_health::{self, DriveHealth};
use bosun_core::duplicates::DuplicateScan;
use bosun_core::growth::{Growth, GrowthTracker};
use bosun_core::ipc::Event;
use bosun_core::metrics::{Collector, HostInfo, Snapshot};
use bosun_core::plan::CleanupPlan;
use bosun_core::report::{self, MaintenanceReport, ReportInput};
use bosun_core::rules::{self, Finding, RuleInput};
use bosun_core::scan::{self, ScanResult};
use bosun_core::Policy;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify, RwLock};
use uuid::Uuid;

/// Grafikler için tutulan geçmiş süresi.
const HISTORY_SECS: u64 = 3600;

/// Disk kullanımı önbelleği: nesil numarasıyla kilitsiz geçersiz kılma.
pub struct UsageCache {
    pub generation: u64,
    pub since: Instant,
    pub sizes: bosun_core::usage::SizeCache,
}

pub struct State {
    pub cfg: Config,
    pub policy: Policy,
    pub host: HostInfo,
    pub history: VecDeque<Snapshot>,
    pub scan: Option<Arc<ScanResult>>,
    pub findings: Vec<Finding>,
    pub advice: Vec<Advice>,
    pub failed_units: Vec<String>,
    pub mem_high_since: Option<Instant>,
    pub cpu_high_since: Option<Instant>,
    /// Uygulama başına bellek geçmişi (dakikada bir) ve düzenli büyüyenler.
    pub growth: GrowthTracker,
    pub growth_sampled: Option<Instant>,
    pub growing: Vec<Growth>,
    pub started: Instant,
    /// Docker/Podman özeti (yoksa None).
    pub containers: Option<containers::Summary>,
    pub drives: Vec<DriveHealth>,
    pub last_duplicates: Option<Arc<DuplicateScan>>,
    pub last_report: Option<MaintenanceReport>,
    pub plans: HashMap<Uuid, CleanupPlan>,
    /// Sohbet geçmişi, hangi sağlayıcının biçiminde tutulduğuyla birlikte.
    pub chats: HashMap<String, (bosun_core::config::Provider, Vec<Value>)>,
}

#[derive(Clone)]
pub struct Ctx {
    pub state: Arc<RwLock<State>>,
    pub events: broadcast::Sender<Event>,
    pub audit: AuditLog,
    pub rescan: Arc<Notify>,
    pub scan_done: Arc<Notify>,
    /// Başlayan ve biten son taramanın sıra numarası.
    pub scan_started: Arc<AtomicU64>,
    pub scan_finished: Arc<AtomicU64>,
    /// Süren taramayı iptal etmek için.
    pub scan_cancel: Arc<AtomicBool>,
    pub scanning: Arc<AtomicBool>,
    /// Yinelenen dosya taraması durumu ve iptal bayrağı.
    pub dup_cancel: Arc<AtomicBool>,
    pub dup_scanning: Arc<AtomicBool>,
    pub http: reqwest::Client,
    /// Disk kullanımı ekranı için klasör boyutları ve ne zaman hesaplandıkları.
    pub usage: Arc<std::sync::Mutex<UsageCache>>,
    /// Temizlik sonrası boyut önbelleğini kilitsiz geçersiz kılmak için nesil sayacı.
    pub usage_gen: Arc<AtomicU64>,
}

/// Sohbet geçmişinin diskteki yeri (yalnızca kullanıcı okuyabilir).
pub fn chats_path() -> std::path::PathBuf {
    crate::audit::dirs_state().join("bosun/chats.json")
}

pub fn load_chats() -> HashMap<String, (bosun_core::config::Provider, Vec<Value>)> {
    std::fs::read_to_string(chats_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_chats(chats: &HashMap<String, (bosun_core::config::Provider, Vec<Value>)>) {
    use std::os::unix::fs::PermissionsExt;
    let path = chats_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    let ok = serde_json::to_vec(chats)
        .ok()
        .and_then(|data| std::fs::write(&tmp, data).ok())
        .and_then(|_| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).ok())
        .and_then(|_| std::fs::rename(&tmp, &path).ok());
    if ok.is_none() {
        tracing::warn!("could not save chat history");
    }
}

impl Ctx {
    pub fn new(cfg: Config, host: HostInfo) -> Self {
        let (events, _) = broadcast::channel(256);
        let cfg_persist = cfg.persist_chat;
        let state = State {
            cfg,
            policy: Policy::for_current_user(),
            host,
            history: VecDeque::new(),
            scan: None,
            findings: vec![],
            advice: vec![],
            failed_units: vec![],
            mem_high_since: None,
            cpu_high_since: None,
            growth: GrowthTracker::default(),
            growth_sampled: None,
            growing: vec![],
            started: Instant::now(),
            containers: None,
            drives: Vec::new(),
            last_duplicates: None,
            last_report: crate::notify::load_report(),
            plans: HashMap::new(),
            chats: if cfg_persist {
                load_chats()
            } else {
                HashMap::new()
            },
        };
        Self {
            state: Arc::new(RwLock::new(state)),
            events,
            audit: AuditLog::new(),
            rescan: Arc::new(Notify::new()),
            scan_done: Arc::new(Notify::new()),
            scan_started: Default::default(),
            scan_finished: Default::default(),
            scan_cancel: Arc::new(AtomicBool::new(false)),
            scanning: Arc::new(AtomicBool::new(false)),
            dup_cancel: Arc::new(AtomicBool::new(false)),
            dup_scanning: Arc::new(AtomicBool::new(false)),
            usage: Arc::new(std::sync::Mutex::new(UsageCache {
                generation: 0,
                since: Instant::now(),
                sizes: Default::default(),
            })),
            usage_gen: Arc::new(AtomicU64::new(0)),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(90))
                .build()
                .expect("failed to build HTTP client"),
        }
    }

    pub fn emit(&self, event: &str, data: Value) {
        let _ = self.events.send(Event {
            event: event.into(),
            data,
        });
    }

    /// Bir tarama başlatır ve bitmesini bekler. İstekten *sonra* başlamış bir taramayı
    /// bekler: o an süren bir tarama (örneğin temizlikten önce başlamış olan) eski durumu
    /// gösterebilir.
    pub async fn scan_now(&self) -> anyhow::Result<Arc<ScanResult>> {
        // Bu istekten sonra başlayacak ilk taramanın numarası.
        let target = self.scan_started.load(Ordering::SeqCst) + 1;
        self.rescan.notify_one();
        loop {
            let done = self.scan_done.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            if self.scan_finished.load(Ordering::SeqCst) >= target {
                break;
            }
            done.await;
        }
        self.state
            .read()
            .await
            .scan
            .clone()
            .ok_or_else(|| anyhow::anyhow!("scan did not complete"))
    }

    /// Tarama sonucu yoksa mevcut taramayı bekler ya da yenisini başlatır.
    pub async fn ensure_scan(&self) -> anyhow::Result<Arc<ScanResult>> {
        if let Some(s) = self.state.read().await.scan.clone() {
            return Ok(s);
        }
        let started = self.scan_started.load(Ordering::SeqCst);
        let finished = self.scan_finished.load(Ordering::SeqCst);
        let target = if started > finished {
            started
        } else {
            if let Some(s) = self.state.read().await.scan.clone() {
                return Ok(s);
            }
            self.rescan.notify_one();
            started + 1
        };
        loop {
            let done = self.scan_done.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            if let Some(s) = self.state.read().await.scan.clone() {
                return Ok(s);
            }
            if self.scan_finished.load(Ordering::SeqCst) >= target {
                break;
            }
            done.await;
        }
        self.state
            .read()
            .await
            .scan
            .clone()
            .ok_or_else(|| anyhow::anyhow!("scan did not complete"))
    }

    /// Son `period_days` gün için bakım raporu oluşturur (salt okuma).
    pub async fn build_report(&self, period_days: u32) -> MaintenanceReport {
        let audit_entries = self.audit.tail(500);
        let st = self.state.read().await;
        report::build(&ReportInput {
            now: chrono::Utc::now(),
            period_days,
            audit_entries: &audit_entries,
            snapshot: st.history.back(),
            scan: st.scan.as_deref(),
            findings: &st.findings,
            advice_count: st.advice.len(),
            failed_units: &st.failed_units,
            growing: &st.growing,
        })
    }

    /// Kural motorunu güncel verilerle yeniden çalıştırır.
    pub async fn reevaluate(&self, notifier: &mut Notifier) {
        let mut st = self.state.write().await;
        let Some(snap) = st.history.back().cloned() else {
            return;
        };
        let mem_high_secs = st
            .mem_high_since
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let cpu_high_secs = st
            .cpu_high_since
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let scan = st.scan.clone();
        let findings = rules::evaluate(
            &RuleInput {
                snapshot: &snap,
                mem_high_secs,
                cpu_high_secs,
                growing: &st.growing,
                scan: scan.as_deref(),
                failed_units: &st.failed_units,
                drives: &st.drives,
                lang: st.cfg.language,
            },
            &st.cfg.thresholds,
        );
        let mut findings = findings;
        rules::apply_mutes(&mut findings, &st.cfg.muted_findings);
        notifier.consider(&findings, st.cfg.notifications);
        let changed =
            serde_json::to_value(&findings).ok() != serde_json::to_value(&st.findings).ok();
        st.findings = findings;
        if changed {
            let data = findings_payload(&st);
            drop(st);
            self.emit("findings", data);
        }
    }
}

pub fn findings_payload(st: &State) -> Value {
    json!({
        "findings": st.findings,
        "advice": st.advice,
        "overall": rules::overall(&st.findings),
        "failed_units": st.failed_units,
    })
}

/// Metrik örnekleme döngüsü.
pub async fn sampler(ctx: Ctx, mut collector: Collector) {
    let (interval, th) = {
        let st = ctx.state.read().await;
        (st.cfg.sample_interval_secs, st.cfg.thresholds.clone())
    };
    let mem_warn = th.mem_warn;
    let cap = (HISTORY_SECS / interval) as usize;
    let mut notifier = Notifier::default();
    let mut tick = tokio::time::interval(Duration::from_secs(interval));
    loop {
        tick.tick().await;
        let snap = collector.collect();
        {
            let mut st = ctx.state.write().await;
            if snap.mem_percent() >= mem_warn {
                st.mem_high_since.get_or_insert_with(Instant::now);
            } else {
                st.mem_high_since = None;
            }
            if snap.cpu_percent >= th.cpu_busy {
                st.cpu_high_since.get_or_insert_with(Instant::now);
            } else {
                st.cpu_high_since = None;
            }
            if st
                .growth_sampled
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
            {
                st.growth_sampled = Some(Instant::now());
                let t = st.started.elapsed().as_secs();
                // Küçük uygulamaların büyümesi önemsiz; yalnızca 200 MB üzerindekileri izle.
                let apps: Vec<(String, u64)> = snap
                    .top_apps
                    .iter()
                    .filter(|a| a.mem_bytes >= 200 * 1024 * 1024)
                    .map(|a| (a.name.clone(), a.mem_bytes))
                    .collect();
                st.growth.record(t, &apps);
                st.growing = st
                    .growth
                    .growing(th.leak_minutes, th.leak_mb_per_hour * 1024 * 1024);
            }
            // Uygulama listesi yalnızca son ölçümde gerekli; geçmişi şişirmesin.
            if let Some(prev) = st.history.back_mut() {
                prev.top_apps.clear();
            }
            st.history.push_back(snap.clone());
            while st.history.len() > cap {
                st.history.pop_front();
            }
        }
        ctx.emit("metrics", serde_json::to_value(&snap).unwrap_or_default());
        ctx.reevaluate(&mut notifier).await;
    }
}

/// Docker/Podman özeti döngüsü: `docker stats` birkaç saniye sürdüğü için ayrı ve seyrek.
pub async fn container_watch(ctx: Ctx) {
    loop {
        let summary = tokio::task::spawn_blocking(containers::summary)
            .await
            .ok()
            .flatten();
        let found = summary.is_some();
        let changed = {
            let mut st = ctx.state.write().await;
            let changed = st.containers != summary;
            st.containers = summary.clone();
            changed
        };
        if changed {
            ctx.emit("containers", json!({ "summary": summary }));
        }
        // Motor yoksa nadiren tekrar bak (sonradan kurulmuş olabilir).
        let wait = if found { 30 } else { 300 };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Periyodik (ve istek üzerine) tarama döngüsü.
pub async fn scanner(ctx: Ctx) {
    let interval = ctx.state.read().await.cfg.scan_interval_secs;
    loop {
        ctx.emit("scan_started", json!({}));
        let (home, opts) = {
            let st = ctx.state.read().await;
            (st.policy.home().to_path_buf(), st.cfg.scan_options())
        };
        let lang = opts.lang;
        ctx.scan_cancel.store(false, Ordering::SeqCst);
        let gen = ctx.scan_started.fetch_add(1, Ordering::SeqCst) + 1;
        ctx.scanning.store(true, Ordering::SeqCst);
        let (cancel, events) = (ctx.scan_cancel.clone(), ctx.events.clone());
        let result = tokio::task::spawn_blocking(move || {
            let current: std::cell::Cell<Option<(bosun_core::CategoryId, Instant)>> =
                std::cell::Cell::new(None);
            let res = scan::scan_all_with(&home, &opts, &cancel, |done, total, id| {
                if let Some((prev_id, started)) = current.take() {
                    let ms = started.elapsed().as_millis();
                    if ms >= 5_000 {
                        tracing::info!("slow scan category {}: {} ms", prev_id.as_str(), ms);
                    }
                }
                if done < total {
                    current.set(Some((id, Instant::now())));
                }
                let _ = events.send(bosun_core::ipc::Event {
                    event: "scan_progress".into(),
                    data: json!({ "done": done, "total": total, "category": id, "title": id.title(lang) }),
                });
            });
            if let Some((prev_id, started)) = current.take() {
                let ms = started.elapsed().as_millis();
                if ms >= 5_000 {
                    tracing::info!("slow scan category {}: {} ms", prev_id.as_str(), ms);
                }
            }
            res
        })
        .await;
        ctx.scanning.store(false, Ordering::SeqCst);
        let failed = failed_units().await;
        match result {
            Ok(None) => {
                tracing::info!("scan cancelled");
                ctx.emit("scan_cancelled", json!({}));
            }
            Ok(Some(scan)) => {
                let scan = Arc::new(scan);
                let (notify_on, weekly, latest) = {
                    let st = ctx.state.read().await;
                    (
                        st.cfg.notifications,
                        st.cfg.weekly_summary,
                        st.history.back().cloned(),
                    )
                };
                let sc = scan.clone();
                let advice = match latest {
                    Some(snap) => {
                        tokio::task::spawn_blocking(move || advice::collect(&snap, Some(&sc), lang))
                            .await
                            .unwrap_or_default()
                    }
                    None => Vec::new(),
                };
                {
                    let mut st = ctx.state.write().await;
                    st.advice = advice;
                    st.failed_units = failed;
                    st.scan = Some(scan.clone());
                }
                let drives = tokio::task::spawn_blocking(disk_health::collect)
                    .await
                    .unwrap_or_default();
                let drives_changed = {
                    let mut st = ctx.state.write().await;
                    let changed = st.drives != drives;
                    if changed {
                        st.drives = drives.clone();
                    }
                    changed
                };
                if drives_changed {
                    ctx.emit("disk_health", json!({ "drives": drives }));
                }
                let now = chrono::Utc::now();
                if crate::notify::check_weekly_clock(now) {
                    let report = ctx.build_report(7).await;
                    if report.reclaimable_bytes >= crate::notify::SUMMARY_MIN_BYTES
                        || report.active_warnings > 0
                        || report.failed_units_count > 0
                        || report.freed_in_period_bytes > 0
                    {
                        crate::notify::record_weekly_sent(now);
                        crate::notify::save_report(&report);
                        ctx.state.write().await.last_report = Some(report.clone());
                        ctx.audit.append(
                            "weekly_report",
                            json!({
                                "reclaimable_bytes": report.reclaimable_bytes,
                                "freed_in_period_bytes": report.freed_in_period_bytes,
                                "cleanups_in_period": report.cleanups_in_period,
                                "active_warnings": report.active_warnings,
                                "failed_units_count": report.failed_units_count,
                            }),
                        );
                        crate::notify::send_weekly_report(&report, notify_on && weekly, lang);
                        ctx.emit("report", serde_json::to_value(&report).unwrap_or_default());
                    }
                }
                tracing::info!(
                    "scan finished in {} ms, {} reclaimable",
                    scan.duration_ms,
                    bosun_core::util::human_bytes(scan.reclaimable_bytes())
                );
                ctx.emit(
                    "scan",
                    serde_json::to_value(scan.trimmed(25)).unwrap_or_default(),
                );
            }
            Err(e) => tracing::error!("scan failed: {e}"),
        }
        ctx.scan_finished.store(gen, Ordering::SeqCst);
        ctx.scan_done.notify_waiters();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            _ = ctx.rescan.notified() => {}
        }
    }
}

/// Hem sistem hem kullanıcı seviyesindeki başarısız systemd birimleri.
pub async fn failed_units() -> Vec<String> {
    let mut out = Vec::new();
    for scope in [None, Some("--user")] {
        let mut cmd = tokio::process::Command::new("systemctl");
        if let Some(s) = scope {
            cmd.arg(s);
        }
        cmd.args([
            "list-units",
            "--failed",
            "--plain",
            "--no-legend",
            "--no-pager",
        ]);
        if let Ok(o) = cmd.output().await {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if let Some(unit) = line.split_whitespace().next() {
                    out.push(unit.trim_start_matches('●').trim().to_string());
                }
            }
        }
    }
    out.retain(|u| !u.is_empty());
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> Ctx {
        let cfg = Config {
            persist_chat: false,
            ..Default::default()
        };
        let host = HostInfo {
            hostname: "test".into(),
            os: "Linux".into(),
            kernel: "6.0".into(),
            cpu_brand: "CPU".into(),
        };
        Ctx::new(cfg, host)
    }

    #[tokio::test]
    async fn ensure_scan_waits_for_in_flight_scan_without_retriggering() {
        let ctx = test_ctx();
        ctx.scan_started.store(1, Ordering::SeqCst);
        ctx.scan_finished.store(0, Ordering::SeqCst);

        let ctx2 = ctx.clone();
        let handle = tokio::spawn(async move { ctx2.ensure_scan().await });
        tokio::task::yield_now().await;

        {
            let mut st = ctx.state.write().await;
            st.scan = Some(Arc::new(ScanResult {
                ts: chrono::Utc::now(),
                duration_ms: 1,
                categories: vec![],
            }));
        }
        ctx.scan_finished.store(1, Ordering::SeqCst);
        ctx.scan_done.notify_waiters();

        let res = handle.await.unwrap();
        assert!(res.is_ok());
        // ensure_scan must not have queued a duplicate rescan permit.
        let extra = tokio::time::timeout(Duration::from_millis(20), ctx.rescan.notified()).await;
        assert!(extra.is_err());
    }

    #[tokio::test]
    async fn scan_now_and_ensure_scan_return_err_when_scan_has_no_result() {
        let ctx = test_ctx();
        let ctx2 = ctx.clone();
        let h1 = tokio::spawn(async move { ctx2.scan_now().await });
        tokio::task::yield_now().await;
        ctx.scan_finished.store(1, Ordering::SeqCst);
        ctx.scan_done.notify_waiters();
        assert!(h1.await.unwrap().is_err());

        let ctx3 = ctx.clone();
        let h2 = tokio::spawn(async move { ctx3.ensure_scan().await });
        tokio::task::yield_now().await;
        ctx.scan_finished.store(2, Ordering::SeqCst);
        ctx.scan_done.notify_waiters();
        assert!(h2.await.unwrap().is_err());
    }
}
