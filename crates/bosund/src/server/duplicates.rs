//! Yinelenen dosya taraması ve temizlik planı oluşturma.
//!
//! Her grupta en az bir kopyanın korunması sunucu tarafında da zorunlu tutulur.

use crate::state::Ctx;
use anyhow::{bail, Context, Result};
use bosun_core::duplicates::{self, DEFAULT_MIN_BYTES};
use bosun_core::plan::CleanupPlan;
use bosun_core::Lang;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct ScanGuard(Arc<AtomicBool>);

impl Drop for ScanGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub async fn handle(ctx: &Ctx, method: &str, p: &Value) -> Result<Value> {
    match method {
        "duplicates.scan" => scan(ctx, p).await,
        "duplicates.cancel" => {
            let running = ctx.dup_scanning.load(Ordering::SeqCst);
            ctx.dup_cancel.store(true, Ordering::SeqCst);
            Ok(json!({ "cancelled": running }))
        }
        "duplicates.plan" => plan(ctx, p).await,
        _ => unreachable!("duplicates does not handle {method}"),
    }
}

async fn scan(ctx: &Ctx, p: &Value) -> Result<Value> {
    if ctx
        .dup_scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        bail!("duplicate scan is already running");
    }
    let _guard = ScanGuard(ctx.dup_scanning.clone());
    ctx.dup_cancel.store(false, Ordering::SeqCst);

    let home = ctx.state.read().await.policy.home().to_path_buf();
    let wanted = p["path"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    let min_bytes = p["min_bytes"].as_u64().unwrap_or(DEFAULT_MIN_BYTES);
    let cancel = ctx.dup_cancel.clone();
    let home_for_scan = home.clone();

    let result = tokio::task::spawn_blocking(move || {
        duplicates::scan(&wanted, &home_for_scan, min_bytes, &cancel)
    })
    .await??;

    if !result.cancelled {
        ctx.state.write().await.last_duplicates = Some(Arc::new(result.clone()));
    }

    let mut v = serde_json::to_value(&result)?;
    v["home"] = json!(home);
    Ok(v)
}

async fn plan(ctx: &Ctx, p: &Value) -> Result<Value> {
    let raw_paths = p["paths"].as_array().context("missing parameter 'paths'")?;
    anyhow::ensure!(!raw_paths.is_empty(), "no duplicate files selected");

    let mut seen = HashSet::new();
    let mut requested = Vec::new();
    for item in raw_paths {
        let s = item.as_str().context("each path must be a string")?;
        let pb = PathBuf::from(s);
        let key = pb.canonicalize().unwrap_or_else(|_| pb.clone());
        if seen.insert(key.clone()) {
            requested.push((pb, key));
        }
    }

    let (last_scan, policy, lang) = {
        let st = ctx.state.read().await;
        (
            st.last_duplicates.clone(),
            st.policy.clone(),
            st.cfg.language,
        )
    };

    let scan = last_scan.ok_or_else(|| {
        anyhow::anyhow!(lang.s(
            "Run a duplicate scan first.",
            "Önce yinelenen dosya taraması çalıştırın."
        ))
    })?;

    // Taranmış tüm yolları grup indeksi ve boyutuyla eşle.
    let mut lookup: HashMap<PathBuf, (usize, u64)> = HashMap::new();
    for (idx, g) in scan.groups.iter().enumerate() {
        for f in &g.files {
            lookup.insert(f.path.clone(), (idx, g.size));
        }
    }

    let mut per_group_count: HashMap<usize, usize> = HashMap::new();
    let mut verified_items = Vec::with_capacity(requested.len());

    for (raw, canonical_key) in requested {
        let &(group_idx, expected_size) =
            lookup
                .get(&canonical_key)
                .or_else(|| lookup.get(&raw))
                .ok_or_else(|| anyhow::anyhow!("path is not part of the current duplicate scan"))?;

        *per_group_count.entry(group_idx).or_default() += 1;
        let group = &scan.groups[group_idx];
        if per_group_count[&group_idx] >= group.files.len() {
            bail!(match lang {
                Lang::En => "At least one copy in each duplicate group must be kept.",
                Lang::Tr => "Her yinelenen grupta en az bir kopya korunmalıdır.",
            });
        }

        let checked = policy
            .validate(&canonical_key, policy.home())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let meta = std::fs::metadata(&checked)?;
        anyhow::ensure!(meta.is_file(), "only regular files can be removed");
        anyhow::ensure!(
            meta.len() == expected_size,
            "file changed since the duplicate scan; please scan again"
        );
        verified_items.push((checked, meta.len()));
    }

    let plan = CleanupPlan::for_duplicates(verified_items, "user", lang);
    ctx.audit.append(
        "plan_created",
        json!({
            "plan_id": plan.id,
            "origin": "user",
            "total_bytes": plan.total_bytes,
            "summary": plan.summary
        }),
    );
    let preview = plan.preview(30);
    ctx.state.write().await.plans.insert(plan.id, plan);
    Ok(serde_json::to_value(preview)?)
}
