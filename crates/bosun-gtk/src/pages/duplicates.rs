//! Yinelenen dosyalar: seçilen klasörde aynı içeriğe sahip dosyaları bulur.
//! Her grupta en az bir kopya korunur; silme yalnızca onaylanan planla çöp kutusuna taşır.

use crate::client;
use crate::i18n::{self, t, tv};
use crate::shell::shell;
use crate::ui;
use adw::prelude::*;
use bosun_core::duplicates::{DuplicateGroup, DuplicateScan};
use bosun_core::CleanupPlan;
use gtk::glib;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

const MIN_SIZES: [(u64, &str); 4] = [
    (1024 * 1024, "1 MB"),
    (10 * 1024 * 1024, "10 MB"),
    (100 * 1024 * 1024, "100 MB"),
    (100 * 1024, "100 KB"),
];

const STANDARD_SUBDIRS: &[&str] = &[
    "Downloads",
    "İndirilenler",
    "Documents",
    "Belgeler",
    "Pictures",
    "Resimler",
    "Videos",
    "Videolar",
    "Music",
    "Müzik",
    "Desktop",
    "Masaüstü",
];

struct CheckEntry {
    group_idx: usize,
    is_oldest: bool,
    path: PathBuf,
    button: gtk::CheckButton,
}

pub struct Duplicates {
    root: gtk::Box,
    controls: gtk::Box,
    folder_dd: gtk::DropDown,
    size_dd: gtk::DropDown,
    scan_btn: gtk::Button,
    spinner: gtk::Spinner,
    error: gtk::Label,
    action_bar: gtk::Box,
    summary_row: gtk::Box,
    summary: gtk::Label,
    truncated_note: gtk::Label,
    select_extras_btn: gtk::Button,
    clear_btn: gtk::Button,
    review_btn: gtk::Button,
    results: gtk::Box,
    folders: RefCell<Vec<PathBuf>>,
    last_scan: RefCell<Option<DuplicateScan>>,
    checks: RefCell<Vec<CheckEntry>>,
    selected: RefCell<HashSet<PathBuf>>,
    scanning: Cell<bool>,
    suppress_toggle: Cell<bool>,
    initialized: Cell<bool>,
    narrow: Cell<bool>,
}

impl Duplicates {
    pub fn new() -> Rc<Duplicates> {
        let (scroll, content) = ui::page(900);
        content.append(&ui::dim_label(&t("dup.intro")));

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let folder_dd = gtk::DropDown::from_strings(&[]);
        folder_dd.set_hexpand(true);
        folder_dd.set_tooltip_text(Some(&t("dup.folder")));

        let size_labels: Vec<&str> = MIN_SIZES.iter().map(|(_, s)| *s).collect();
        let size_dd = gtk::DropDown::from_strings(&size_labels);
        size_dd.set_selected(0);
        size_dd.set_tooltip_text(Some(&t("dup.minSize")));

        let scan_btn = ui::button(&t("dup.scan"));
        scan_btn.add_css_class("suggested-action");
        let spinner = gtk::Spinner::new();

        controls.append(&folder_dd);
        controls.append(&size_dd);
        controls.append(&scan_btn);
        controls.append(&spinner);
        content.append(&controls);

        let error = ui::label("");
        error.add_css_class("error");
        error.set_visible(false);
        content.append(&error);

        let action_bar = gtk::Box::new(gtk::Orientation::Vertical, 8);
        action_bar.set_visible(false);

        let summary_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let summary = ui::label("");
        summary.add_css_class("heading");
        summary.set_hexpand(true);
        let select_extras_btn = ui::button(&t("dup.selectExtras"));
        let clear_btn = ui::button(&t("dup.clear"));
        let review_btn = ui::button(&t("dup.review"));
        review_btn.add_css_class("suggested-action");
        review_btn.set_sensitive(false);

        summary_row.append(&summary);
        summary_row.append(&select_extras_btn);
        summary_row.append(&clear_btn);
        summary_row.append(&review_btn);

        let truncated_note = ui::dim_label(&t("dup.truncated"));
        truncated_note.add_css_class("caption");
        truncated_note.set_visible(false);

        action_bar.append(&summary_row);
        action_bar.append(&truncated_note);
        content.append(&action_bar);

        let results = gtk::Box::new(gtk::Orientation::Vertical, 16);
        content.append(&results);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&scroll);

        let page = Rc::new(Duplicates {
            root,
            controls,
            folder_dd,
            size_dd,
            scan_btn,
            spinner,
            error,
            action_bar,
            summary_row,
            summary,
            truncated_note,
            select_extras_btn,
            clear_btn,
            review_btn,
            results,
            folders: RefCell::new(Vec::new()),
            last_scan: RefCell::new(None),
            checks: RefCell::new(Vec::new()),
            selected: RefCell::new(HashSet::new()),
            scanning: Cell::new(false),
            suppress_toggle: Cell::new(false),
            initialized: Cell::new(false),
            narrow: Cell::new(false),
        });

        {
            let p = Rc::downgrade(&page);
            page.scan_btn.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    if p.scanning.get() {
                        p.cancel_scan();
                    } else {
                        p.start_scan();
                    }
                }
            });
        }
        {
            let p = Rc::downgrade(&page);
            page.select_extras_btn.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.select_extras();
                }
            });
        }
        {
            let p = Rc::downgrade(&page);
            page.clear_btn.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.clear_selection();
                }
            });
        }
        {
            let p = Rc::downgrade(&page);
            page.review_btn.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.review_plan();
                }
            });
        }

        page
    }

    pub fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    pub fn set_narrow(&self, on: bool) {
        if self.narrow.replace(on) != on {
            let orient = if on {
                gtk::Orientation::Vertical
            } else {
                gtk::Orientation::Horizontal
            };
            self.controls.set_orientation(orient);
            self.summary_row.set_orientation(orient);
        }
    }

    pub fn on_show(self: &Rc<Self>) {
        if !self.initialized.replace(true) {
            self.populate_folders();
        }
    }

    pub fn on_plan_executed(self: &Rc<Self>) {
        if self.last_scan.borrow().is_some() && !self.scanning.get() {
            self.clear_selection();
            self.start_scan();
        }
    }

    fn populate_folders(&self) {
        let Some(home) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .and_then(|h| h.canonicalize().ok().or(Some(h)))
        else {
            return;
        };
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        let mut labels = Vec::new();

        if seen.insert(home.clone()) {
            paths.push(home.clone());
            labels.push(t("dup.home"));
        }
        for sub in STANDARD_SUBDIRS {
            let p = home.join(sub);
            if p.is_dir() {
                if let Ok(real) = p.canonicalize() {
                    if seen.insert(real.clone()) {
                        paths.push(real);
                        labels.push(format!("~/{sub}"));
                    }
                }
            }
        }
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        self.folder_dd.set_model(Some(&gtk::StringList::new(&refs)));
        self.folder_dd.set_selected(0);
        *self.folders.borrow_mut() = paths;
    }

    fn current_folder(&self) -> Option<PathBuf> {
        let idx = self.folder_dd.selected() as usize;
        self.folders.borrow().get(idx).cloned()
    }

    fn current_min_bytes(&self) -> u64 {
        let idx = self.size_dd.selected() as usize;
        MIN_SIZES.get(idx).map_or(MIN_SIZES[0].0, |(b, _)| *b)
    }

    fn set_scanning(&self, on: bool) {
        self.scanning.set(on);
        self.folder_dd.set_sensitive(!on);
        self.size_dd.set_sensitive(!on);
        if on {
            self.spinner.start();
            self.scan_btn.set_label(&t("dup.stop"));
            self.scan_btn.remove_css_class("suggested-action");
            self.scan_btn.add_css_class("destructive-action");
        } else {
            self.spinner.stop();
            self.scan_btn.set_label(&t("dup.scan"));
            self.scan_btn.remove_css_class("destructive-action");
            self.scan_btn.add_css_class("suggested-action");
        }
    }

    fn start_scan(self: &Rc<Self>) {
        if self.scanning.get() {
            return;
        }
        let Some(folder) = self.current_folder() else {
            return;
        };
        let min_bytes = self.current_min_bytes();
        self.error.set_visible(false);
        self.set_scanning(true);

        let p = self.clone();
        glib::spawn_future_local(async move {
            let res = client::get::<DuplicateScan>(
                "duplicates.scan",
                json!({ "path": folder, "min_bytes": min_bytes }),
            )
            .await;
            p.set_scanning(false);
            match res {
                Ok(scan) => {
                    p.render_scan(scan);
                }
                Err(e) => {
                    p.error.set_label(&ui::error_text(&e));
                    p.error.set_visible(true);
                }
            }
        });
    }

    fn cancel_scan(self: &Rc<Self>) {
        glib::spawn_future_local(async move {
            let _ = client::call("duplicates.cancel", json!({})).await;
        });
    }

    fn render_scan(self: &Rc<Self>, scan: DuplicateScan) {
        ui::clear_box(&self.results);
        self.checks.borrow_mut().clear();
        self.selected.borrow_mut().clear();

        if scan.cancelled {
            *self.last_scan.borrow_mut() = None;
            self.action_bar.set_visible(false);
            let list = ui::boxed_list();
            list.append(&ui::row(&t("dup.cancelled"), ""));
            self.results.append(&list);
            return;
        }

        if scan.groups.is_empty() {
            let scanned = scan.scanned_files;
            *self.last_scan.borrow_mut() = Some(scan);
            self.action_bar.set_visible(false);
            let list = ui::boxed_list();
            list.append(&ui::row(
                &t("dup.none"),
                &tv("dup.scannedOnly", &[("n", scanned.into())]),
            ));
            self.results.append(&list);
            return;
        }

        self.summary.set_label(&tv(
            "dup.summary",
            &[
                ("groups", scan.groups.len().into()),
                ("size", i18n::bytes(scan.total_wasted_bytes).into()),
                ("files", scan.scanned_files.into()),
            ],
        ));
        self.truncated_note.set_visible(scan.truncated);
        self.action_bar.set_visible(true);

        for (group_idx, group) in scan.groups.iter().enumerate() {
            self.results.append(&self.build_group(group_idx, group));
        }
        *self.last_scan.borrow_mut() = Some(scan);
        self.update_review_button();
    }

    fn build_group(
        self: &Rc<Self>,
        group_idx: usize,
        group: &DuplicateGroup,
    ) -> adw::PreferencesGroup {
        let name = group
            .files
            .first()
            .and_then(|f| f.path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "—".into());
        let title = tv(
            "dup.groupTitle",
            &[
                ("name", name.into()),
                ("size", i18n::bytes(group.size).into()),
                ("n", group.files.len().into()),
                ("wasted", i18n::bytes(group.wasted_bytes).into()),
            ],
        );
        let pg = ui::group(&title, "");

        for (file_idx, f) in group.files.iter().enumerate() {
            let short = i18n::short_path(&f.path.to_string_lossy());
            let sub = f.modified.map(i18n::clock).unwrap_or_else(|| "—".into());
            let row = ui::row(&short, &sub);
            row.set_tooltip_text(Some(&f.path.to_string_lossy()));

            let cb = gtk::CheckButton::new();
            cb.set_valign(gtk::Align::Center);
            row.add_prefix(&cb);

            if file_idx == 0 {
                row.add_suffix(&ui::tag(&t("dup.oldest"), "accent"));
            }

            let path = f.path.clone();
            let p = Rc::downgrade(self);
            cb.connect_toggled(move |btn| {
                let Some(p) = p.upgrade() else { return };
                if p.suppress_toggle.get() {
                    return;
                }
                if btn.is_active() {
                    let group_len = p
                        .last_scan
                        .borrow()
                        .as_ref()
                        .and_then(|s| s.groups.get(group_idx))
                        .map(|g| g.files.len())
                        .unwrap_or(0);
                    let currently_selected_in_group = p
                        .checks
                        .borrow()
                        .iter()
                        .filter(|c| {
                            c.group_idx == group_idx && p.selected.borrow().contains(&c.path)
                        })
                        .count();
                    if group_len > 0 && currently_selected_in_group + 1 >= group_len {
                        p.suppress_toggle.set(true);
                        btn.set_active(false);
                        p.suppress_toggle.set(false);
                        shell().toast(&t("dup.keepOne"));
                        return;
                    }
                    p.selected.borrow_mut().insert(path.clone());
                } else {
                    p.selected.borrow_mut().remove(&path);
                }
                p.update_review_button();
            });

            self.checks.borrow_mut().push(CheckEntry {
                group_idx,
                is_oldest: file_idx == 0,
                path: f.path.clone(),
                button: cb,
            });
            pg.add(&row);
        }
        pg
    }

    fn select_extras(&self) {
        self.suppress_toggle.set(true);
        {
            let mut sel = self.selected.borrow_mut();
            sel.clear();
            for entry in self.checks.borrow().iter() {
                let keep = entry.is_oldest;
                entry.button.set_active(!keep);
                if !keep {
                    sel.insert(entry.path.clone());
                }
            }
        }
        self.suppress_toggle.set(false);
        self.update_review_button();
    }

    fn clear_selection(&self) {
        self.suppress_toggle.set(true);
        self.selected.borrow_mut().clear();
        for entry in self.checks.borrow().iter() {
            entry.button.set_active(false);
        }
        self.suppress_toggle.set(false);
        self.update_review_button();
    }

    fn update_review_button(&self) {
        let sel = self.selected.borrow();
        let count = sel.len();
        if count == 0 {
            self.review_btn.set_label(&t("dup.review"));
            self.review_btn.set_sensitive(false);
            return;
        }
        let mut total_bytes = 0u64;
        if let Some(scan) = self.last_scan.borrow().as_ref() {
            for g in &scan.groups {
                for f in &g.files {
                    if sel.contains(&f.path) {
                        total_bytes += g.size;
                    }
                }
            }
        }
        self.review_btn.set_label(&tv(
            "dup.reviewCount",
            &[
                ("n", count.into()),
                ("size", i18n::bytes(total_bytes).into()),
            ],
        ));
        self.review_btn.set_sensitive(true);
    }

    fn review_plan(self: &Rc<Self>) {
        let paths: Vec<PathBuf> = self.selected.borrow().iter().cloned().collect();
        if paths.is_empty() {
            return;
        }
        self.review_btn.set_sensitive(false);
        let p = self.clone();
        glib::spawn_future_local(async move {
            let res =
                client::get::<CleanupPlan>("duplicates.plan", json!({ "paths": paths })).await;
            p.update_review_button();
            match res {
                Ok(plan) => crate::dialogs::plan(plan),
                Err(e) => shell().toast(&ui::error_text(&e)),
            }
        });
    }
}
