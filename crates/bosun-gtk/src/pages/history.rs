//! Geçmiş: temizlikler, yönetici eylemleri ve başlangıç değişiklikleri, en yenisi başta.
//! Aynı plana ait kayıtlar (hazırlandı, onaylandı, uygulandı…) tek satıra iner.

use crate::client;
use crate::i18n::{self, t, tv};
use crate::shell::shell;
use crate::ui;
use adw::prelude::*;
use bosun_core::report::MaintenanceReport;
use chrono::{DateTime, Utc};
use gtk::glib;
use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Debug, Clone, Deserialize)]
pub struct AuditEntry {
    pub ts: DateTime<Utc>,
    pub kind: String,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lamp {
    Ok,
    Warning,
    Info,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub ts: DateTime<Utc>,
    pub title: String,
    pub detail: String,
    pub lamp: Lamp,
    pub dim: bool,
}

const PLAN_KINDS: [&str; 5] = [
    "plan_created",
    "plan_proposed",
    "plan_approved",
    "plan_executed",
    "plan_cancelled",
];

fn bytes_of(v: &Value) -> String {
    i18n::bytes(v.as_u64().unwrap_or(0))
}

fn summary_titles(d: Option<&Value>) -> String {
    d.and_then(|d| d["summary"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s["title"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn count(v: &Value) -> usize {
    v.as_u64()
        .map(|n| n as usize)
        .or_else(|| v.as_array().map(Vec::len))
        .unwrap_or(0)
}

fn plan_row(events: &[&AuditEntry]) -> Row {
    let by = |k: &str| events.iter().find(|e| e.kind == k).map(|e| &e.data);
    let start = by("plan_created").or_else(|| by("plan_proposed"));
    let done = by("plan_executed");
    let from_chat = by("plan_proposed").is_some();
    let titles = summary_titles(done.or(start));
    let ts = events[0].ts;

    if let Some(d) = done {
        let failed = count(&d["failed"]);
        let mut detail = vec![titles];
        let (trashed, deleted) = (count(&d["trashed"]), count(&d["deleted"]));
        if trashed > 0 {
            detail.push(tv("history.inTrash", &[("n", trashed.into())]));
        }
        if deleted > 0 {
            detail.push(tv("history.deletedN", &[("n", deleted.into())]));
        }
        if failed > 0 {
            detail.push(tv("history.errors", &[("n", failed.into())]));
        }
        if from_chat {
            detail.push(t("history.fromChat"));
        }
        let key = if d["dry_run"].as_bool().unwrap_or(false) {
            "history.dryRun"
        } else {
            "history.freed"
        };
        return Row {
            ts,
            title: tv(key, &[("size", bytes_of(&d["freed_bytes"]).into())]),
            detail: detail
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
            lamp: if failed > 0 { Lamp::Warning } else { Lamp::Ok },
            dim: false,
        };
    }
    if let Some(a) = by("plan_approved") {
        return Row {
            ts,
            title: t("history.approved"),
            detail: tv(
                "history.approvedDetail",
                &[
                    ("n", count(&a["items"]).into()),
                    ("size", bytes_of(&a["total_bytes"]).into()),
                ],
            ),
            lamp: Lamp::Info,
            dim: false,
        };
    }
    let size = start
        .map(|s| bytes_of(&s["total_bytes"]))
        .unwrap_or_default();
    Row {
        ts,
        title: t(if from_chat {
            "history.proposed"
        } else {
            "history.notApplied"
        }),
        detail: [size, titles]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · "),
        lamp: Lamp::Info,
        dim: true,
    }
}

fn other_row(e: &AuditEntry) -> Row {
    let d = &e.data;
    let str_of = |v: &Value| {
        v.as_str().map(str::to_string).unwrap_or_else(|| {
            if v.is_null() {
                String::new()
            } else {
                v.to_string()
            }
        })
    };
    match e.kind.as_str() {
        "admin_action" => {
            let name = d["title"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| str_of(&d["action"]));
            if d["ok"].as_bool().unwrap_or(false) {
                let detail = if d["freed_bytes"].as_u64().unwrap_or(0) > 0 {
                    tv(
                        "history.freed",
                        &[("size", bytes_of(&d["freed_bytes"]).into())],
                    )
                } else {
                    t("history.adminOk")
                };
                Row {
                    ts: e.ts,
                    title: name,
                    detail,
                    lamp: Lamp::Ok,
                    dim: false,
                }
            } else {
                Row {
                    ts: e.ts,
                    title: tv("history.adminFail", &[("action", name.into())]),
                    detail: str_of(&d["error"]),
                    lamp: Lamp::Warning,
                    dim: false,
                }
            }
        }
        "startup_toggled" => {
            let key = if d["enabled"].as_bool().unwrap_or(false) {
                "history.startupOn"
            } else {
                "history.startupOff"
            };
            Row {
                ts: e.ts,
                title: tv(key, &[("name", str_of(&d["name"]).into())]),
                detail: d["file"].as_str().map(i18n::short_path).unwrap_or_default(),
                lamp: Lamp::Info,
                dim: false,
            }
        }
        "weekly_report" => {
            let warn = d["active_warnings"].as_u64().unwrap_or(0)
                + d["failed_units_count"].as_u64().unwrap_or(0);
            Row {
                ts: e.ts,
                title: t("history.weeklyReport"),
                detail: tv(
                    "history.weeklyDetail",
                    &[
                        ("reclaimable", bytes_of(&d["reclaimable_bytes"]).into()),
                        ("freed", bytes_of(&d["freed_in_period_bytes"]).into()),
                        ("warnings", warn.into()),
                    ],
                ),
                lamp: if warn > 0 { Lamp::Warning } else { Lamp::Info },
                dim: false,
            }
        }
        _ => Row {
            ts: e.ts,
            title: e.kind.clone(),
            detail: String::new(),
            lamp: Lamp::Info,
            dim: false,
        },
    }
}

/// Kayıtlar en yenisi başta gelir; aynı plana ait olanlar ilk göründükleri yerde birleşir.
pub fn to_rows(entries: &[AuditEntry]) -> Vec<Row> {
    let plan_id = |e: &AuditEntry| e.data["plan_id"].as_str().map(str::to_string);
    let mut plans: HashMap<String, Vec<&AuditEntry>> = HashMap::new();
    for e in entries {
        if let (true, Some(id)) = (PLAN_KINDS.contains(&e.kind.as_str()), plan_id(e)) {
            plans.entry(id).or_default().push(e);
        }
    }
    let mut seen = HashSet::new();
    let mut rows = vec![];
    for e in entries {
        if !PLAN_KINDS.contains(&e.kind.as_str()) {
            rows.push(other_row(e));
            continue;
        }
        match plan_id(e) {
            None => rows.push(plan_row(&[e])),
            Some(id) => {
                if seen.insert(id.clone()) {
                    rows.push(plan_row(&plans[&id]));
                }
            }
        }
    }
    rows
}

pub struct History {
    root: gtk::Box,
    report_box: gtk::Box,
    list: gtk::Box,
    last_markdown: RefCell<String>,
    generating: Cell<bool>,
    dirty: Cell<bool>,
    visible: Cell<bool>,
}

impl History {
    pub fn new() -> Rc<History> {
        let (scroll, content) = ui::page(760);
        content.append(&ui::dim_label(&t("history.intro")));
        let report_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&report_box);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&list);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&scroll);
        let page = Rc::new(History {
            root,
            report_box,
            list,
            last_markdown: RefCell::new(String::new()),
            generating: Cell::new(false),
            dirty: Cell::new(true),
            visible: Cell::new(false),
        });
        {
            let p = Rc::downgrade(&page);
            page.root.connect_unmap(move |_| {
                if let Some(p) = p.upgrade() {
                    p.visible.set(false);
                }
            });
        }
        page
    }

    pub fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    pub fn on_show(self: &Rc<Self>) {
        self.visible.set(true);
        if self.dirty.replace(false) {
            self.load();
        }
    }

    /// Yeni bir kayıt oluştu: ekran açıksa hemen, değilse bir dahaki açılışta yükle.
    pub fn mark_dirty(self: &Rc<Self>) {
        self.dirty.set(true);
        if self.visible.get() {
            self.on_show();
        }
    }

    fn load(self: &Rc<Self>) {
        if self.list.first_child().is_none() {
            self.list.append(&ui::dim_label(&t("history.loading")));
        }
        let p = self.clone();
        glib::spawn_future_local(async move {
            let (rep_res, hist_res) = (
                client::call("report.latest", Value::Null).await,
                client::call("history", json!({ "limit": 100 })).await,
            );
            if let Ok(v) = rep_res {
                let report: Option<MaintenanceReport> =
                    serde_json::from_value(v["report"].clone()).ok();
                let md = v["markdown"].as_str().unwrap_or("").to_string();
                p.render_report(report.as_ref(), md);
            } else {
                p.render_report(None, String::new());
            }

            let entries: Vec<AuditEntry> = match hist_res {
                Ok(v) => serde_json::from_value(v["entries"].clone()).unwrap_or_default(),
                Err(_) => {
                    p.dirty.set(true);
                    vec![]
                }
            };
            ui::clear_box(&p.list);
            let rows = to_rows(&entries);
            if rows.is_empty() {
                p.list.append(&ui::status_page(
                    "document-open-recent-symbolic",
                    &t("history.empty"),
                    "",
                ));
                return;
            }
            let list = ui::boxed_list();
            for r in rows {
                let row = ui::row(&r.title, &r.detail);
                row.set_subtitle_lines(2);
                let (icon, class) = match r.lamp {
                    Lamp::Ok => ("emblem-ok-symbolic", "success"),
                    Lamp::Warning => ("dialog-warning-symbolic", "warning"),
                    Lamp::Info => ("dialog-information-symbolic", "dim-label"),
                };
                let img = gtk::Image::from_icon_name(icon);
                img.add_css_class(class);
                row.add_prefix(&img);
                let time = ui::value(&i18n::clock(r.ts));
                time.add_css_class("dim-label");
                time.add_css_class("caption");
                row.add_suffix(&time);
                if r.dim {
                    row.add_css_class("dim-label");
                }
                list.append(&row);
            }
            p.list.append(&list);
        });
    }

    fn render_report(self: &Rc<Self>, report: Option<&MaintenanceReport>, markdown: String) {
        *self.last_markdown.borrow_mut() = markdown;
        ui::clear_box(&self.report_box);

        let desc = report
            .map(|r| {
                tv(
                    "report.generated",
                    &[
                        ("when", i18n::clock(r.generated_at).into()),
                        ("days", r.period_days.into()),
                    ],
                )
            })
            .unwrap_or_default();
        let pg = ui::group(&t("report.title"), &desc);

        let header_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let copy_btn = ui::button(&t("report.copy"));
        copy_btn.add_css_class("flat");
        copy_btn.set_sensitive(report.is_some() && !self.last_markdown.borrow().is_empty());
        {
            let p = Rc::downgrade(self);
            copy_btn.connect_clicked(move |btn| {
                if let Some(p) = p.upgrade() {
                    let md = p.last_markdown.borrow();
                    if !md.is_empty() {
                        btn.clipboard().set_text(&md);
                        shell().toast(&t("copied"));
                    }
                }
            });
        }
        let gen_btn = ui::button(&t(if self.generating.get() {
            "report.generating"
        } else {
            "report.generate"
        }));
        gen_btn.set_sensitive(!self.generating.get());
        {
            let p = Rc::downgrade(self);
            gen_btn.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.generate_report();
                }
            });
        }
        header_actions.append(&copy_btn);
        header_actions.append(&gen_btn);
        pg.set_header_suffix(Some(&header_actions));

        let Some(r) = report else {
            pg.add(&ui::row(&t("report.empty"), &t("report.emptyHint")));
            self.report_box.append(&pg);
            return;
        };

        let freed_row = ui::row(
            &tv(
                "report.freedTitle",
                &[("size", i18n::bytes(r.freed_in_period_bytes).into())],
            ),
            &tv(
                "report.freedSub",
                &[
                    ("n", r.cleanups_in_period.into()),
                    ("days", r.period_days.into()),
                ],
            ),
        );
        let freed_icon = gtk::Image::from_icon_name("emblem-ok-symbolic");
        freed_icon.add_css_class("success");
        freed_row.add_prefix(&freed_icon);
        pg.add(&freed_row);

        let top_sub = if r.top_categories.is_empty() {
            t("report.allClean")
        } else {
            r.top_categories
                .iter()
                .map(|c| format!("{} ({})", c.title, i18n::bytes(c.bytes)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let reclaim_row = ui::row(
            &tv(
                "report.reclaimableTitle",
                &[("size", i18n::bytes(r.reclaimable_bytes).into())],
            ),
            &top_sub,
        );
        reclaim_row.set_subtitle_lines(2);
        let reclaim_icon = gtk::Image::from_icon_name("edit-clear-all-symbolic");
        reclaim_icon.add_css_class(if r.reclaimable_bytes > 0 {
            "accent"
        } else {
            "dim-label"
        });
        reclaim_row.add_prefix(&reclaim_icon);
        if r.reclaimable_bytes > 0 {
            let review = ui::button(&t("report.review"));
            review.add_css_class("flat");
            review.connect_clicked(|_| shell().select("cleanup"));
            reclaim_row.add_suffix(&review);
        }
        pg.add(&reclaim_row);

        let mut health_parts = Vec::new();
        if let (Some(pct), Some(free)) = (r.root_disk_percent, r.root_disk_free_bytes) {
            health_parts.push(tv(
                "report.disk",
                &[
                    ("pct", i18n::percent(f64::from(pct)).into()),
                    ("free", i18n::bytes(free).into()),
                ],
            ));
        }
        if r.active_warnings > 0 {
            health_parts.push(tv("report.warnings", &[("n", r.active_warnings.into())]));
        }
        if r.failed_units_count > 0 {
            health_parts.push(tv("report.failed", &[("n", r.failed_units_count.into())]));
        }
        if !r.growing_apps.is_empty() {
            health_parts.push(tv("report.growing", &[("n", r.growing_apps.len().into())]));
        }
        let health_sub = if health_parts.is_empty() {
            t("report.healthOk")
        } else {
            health_parts.join(" · ")
        };
        let warn_state = r.active_warnings > 0 || r.failed_units_count > 0;
        let health_row = ui::row(&t("report.healthTitle"), &health_sub);
        let health_icon = gtk::Image::from_icon_name(if warn_state {
            "dialog-warning-symbolic"
        } else {
            "computer-symbolic"
        });
        health_icon.add_css_class(if warn_state { "warning" } else { "success" });
        health_row.add_prefix(&health_icon);
        pg.add(&health_row);

        self.report_box.append(&pg);
    }

    fn generate_report(self: &Rc<Self>) {
        if self.generating.replace(true) {
            return;
        }
        let p = self.clone();
        glib::spawn_future_local(async move {
            let res = client::call("report.generate", json!({ "period_days": 7 })).await;
            p.generating.set(false);
            match res {
                Ok(v) => {
                    let report: Option<MaintenanceReport> =
                        serde_json::from_value(v["report"].clone()).ok();
                    let md = v["markdown"].as_str().unwrap_or("").to_string();
                    p.render_report(report.as_ref(), md);
                    shell().toast(&t("report.updated"));
                }
                Err(e) => shell().toast(&ui::error_text(&e)),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(kind: &str, data: Value) -> AuditEntry {
        AuditEntry {
            ts: Utc::now(),
            kind: kind.into(),
            data,
        }
    }

    #[test]
    fn plan_events_collapse_into_one_row() {
        crate::i18n::set_lang(bosun_core::Lang::En);
        let entries = vec![
            e(
                "plan_executed",
                json!({"plan_id": "a", "freed_bytes": 2048, "trashed": 3, "deleted": 0, "failed": [], "dry_run": false, "summary": [{"title": "Thumbnails"}]}),
            ),
            e(
                "plan_approved",
                json!({"plan_id": "a", "items": 3, "total_bytes": 2048}),
            ),
            e(
                "plan_created",
                json!({"plan_id": "a", "total_bytes": 2048, "summary": [{"title": "Thumbnails"}]}),
            ),
            e(
                "startup_toggled",
                json!({"name": "Dropbox", "enabled": false, "file": "/x/dropbox.desktop"}),
            ),
            e("plan_created", json!({"plan_id": "b", "total_bytes": 10})),
        ];
        let rows = to_rows(&entries);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "2.0 KB freed");
        assert_eq!(rows[0].detail, "Thumbnails · 3 items in the trash");
        assert_eq!(rows[0].lamp, Lamp::Ok);
        assert_eq!(rows[1].title, "Startup app turned off: Dropbox");
        assert!(rows[2].dim);
    }

    #[test]
    fn failed_admin_action_is_a_warning() {
        crate::i18n::set_lang(bosun_core::Lang::En);
        let rows = to_rows(&[e(
            "admin_action",
            json!({"action": "apt-clean", "ok": false, "error": "denied"}),
        )]);
        assert_eq!(rows[0].lamp, Lamp::Warning);
        assert_eq!(rows[0].detail, "denied");
    }

    #[test]
    fn weekly_report_entry_renders() {
        crate::i18n::set_lang(bosun_core::Lang::En);
        let rows = to_rows(&[e(
            "weekly_report",
            json!({
                "reclaimable_bytes": 2048,
                "freed_in_period_bytes": 1024,
                "active_warnings": 1,
                "failed_units_count": 0
            }),
        )]);
        assert_eq!(rows[0].title, "Weekly maintenance report");
        assert_eq!(rows[0].lamp, Lamp::Warning);
        assert!(rows[0].detail.contains("2.0 KB"));
    }
}
