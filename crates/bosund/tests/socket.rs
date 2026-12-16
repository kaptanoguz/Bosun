//! Uçtan uca test: gerçek `bosund` ikilisini geçici bir ev dizininde başlatır ve socket
//! üzerinden tarama → plan → onay akışını, güvenlik reddedişlerini ve kalıcı sohbeti dener.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Daemon {
    child: Child,
    sock: PathBuf,
    _dir: tempfile::TempDir,
    home: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(prepare: impl FnOnce(&Path)) -> Daemon {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let run = dir.path().join("run");
    std::fs::create_dir_all(home.join(".config/bosun")).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    // Testte masaüstü bildirimi gönderme.
    std::fs::write(
        home.join(".config/bosun/config.toml"),
        "notifications = false\n",
    )
    .unwrap();
    prepare(&home);
    let child = Command::new(env!("CARGO_BIN_EXE_bosund"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &run)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("BOSUN_LOG", "warn")
        .spawn()
        .expect("bosund başlatılamadı");
    let sock = run.join("bosun.sock");
    let start = Instant::now();
    while UnixStream::connect(&sock).is_err() {
        assert!(start.elapsed() < Duration::from_secs(20), "socket açılmadı");
        std::thread::sleep(Duration::from_millis(100));
    }
    Daemon {
        child,
        sock,
        _dir: dir,
        home,
    }
}

struct Client {
    w: UnixStream,
    r: BufReader<UnixStream>,
    id: u64,
}

impl Client {
    fn new(sock: &Path) -> Self {
        let w = UnixStream::connect(sock).unwrap();
        w.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let r = BufReader::new(w.try_clone().unwrap());
        Self { w, r, id: 0 }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let line = json!({"id": self.id, "method": method, "params": params}).to_string() + "\n";
        self.w.write_all(line.as_bytes()).unwrap();
        loop {
            let mut buf = String::new();
            self.r.read_line(&mut buf).unwrap();
            let v: Value = serde_json::from_str(&buf).unwrap();
            if v["id"] == self.id {
                return v;
            }
        }
    }
}

#[test]
fn scan_plan_approve_flow() {
    let d = start(|home| {
        let t = home.join(".cache/thumbnails/normal");
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join("a.png"), vec![0u8; 4096]).unwrap();
        std::fs::create_dir_all(home.join("Belgeler")).unwrap();
        std::fs::write(home.join("Belgeler/rapor.txt"), "önemli").unwrap();
        std::os::unix::fs::symlink(home.join("yok"), home.join("kirik")).unwrap();
    });
    let mut c = Client::new(&d.sock);

    let hello = c.call("hello", json!({}));
    assert_eq!(hello["ok"], true);

    let scan = c.call("scan", json!({"refresh": true}));
    let cats = scan["result"]["categories"].as_array().unwrap();
    let thumbs = cats.iter().find(|c| c["id"] == "thumbnails").unwrap();
    assert_eq!(thumbs["bytes"], 4096);
    assert_eq!(thumbs["truncated"], false);

    let plan = c.call(
        "plan.create",
        json!({"categories": ["thumbnails", "broken_links", "journal"]}),
    )["result"]
        .clone();
    assert_eq!(plan["blocked"][0]["category"], "journal");

    // Yanlış özet ve bilinmeyen yöntem reddedilir.
    let bad = c.call(
        "plan.approve",
        json!({"plan_id": plan["id"], "digest": "x"}),
    );
    assert_eq!(bad["ok"], false);
    assert_eq!(c.call("exec", json!({}))["ok"], false);
    assert_eq!(
        c.call("admin.report", json!({"action": "rm -rf /", "ok": true}))["ok"],
        false
    );
    assert_eq!(c.call("scan.inspect", json!({"path": "/etc"}))["ok"], false);

    let rep = c.call(
        "plan.approve",
        json!({"plan_id": plan["id"], "digest": plan["digest"]}),
    );
    assert_eq!(rep["ok"], true, "{rep}");
    assert_eq!(rep["result"]["trashed"], 1);
    assert_eq!(rep["result"]["deleted"], 1);

    assert!(!d.home.join(".cache/thumbnails/normal").exists());
    assert!(
        d.home.join(".local/share/Trash/files/normal").exists(),
        "çöp kutusuna taşınmalı"
    );
    assert!(
        d.home.join("kirik").symlink_metadata().is_err(),
        "kırık bağlantı silinmeli"
    );
    assert_eq!(
        std::fs::read_to_string(d.home.join("Belgeler/rapor.txt")).unwrap(),
        "önemli"
    );

    // Aynı plan ikinci kez uygulanamaz.
    assert_eq!(
        c.call(
            "plan.approve",
            json!({"plan_id": plan["id"], "digest": plan["digest"]})
        )["ok"],
        false
    );

    let hist = c.call("history", json!({}));
    let kinds: Vec<&str> = hist["result"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"plan_executed"));
}

#[test]
fn settings_never_return_api_keys() {
    let d = start(|_| {});
    let mut c = Client::new(&d.sock);
    let r = c.call(
        "settings.set",
        json!({"provider": "xai", "api_key": "xai-secret-123", "model": ""}),
    );
    assert_eq!(r["ok"], true, "{r}");
    assert!(!r.to_string().contains("xai-secret-123"));
    assert!(!c
        .call("settings.get", json!({}))
        .to_string()
        .contains("xai-secret-123"));
    let cfg = std::fs::read_to_string(d.home.join(".config/bosun/config.toml")).unwrap();
    assert!(cfg.contains("xai-secret-123"));
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(d.home.join(".config/bosun/config.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // Uzak sunucuda düz http reddedilir.
    let r = c.call(
        "settings.set",
        json!({"provider": "custom", "base_url": "http://example.com/v1"}),
    );
    assert_eq!(r["ok"], false);
}

/// Temizlikten hemen sonra istenen tarama, temizlikten önce başlamış bir taramanın eski
/// sonucunu döndürmemeli (0.4.1'de silinen önbellekler listede kalıyordu).
#[test]
fn rescan_after_cleanup_is_fresh() {
    let d = start(|home| {
        let dir = home.join(".cache/someapp/sub");
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(90 * 86_400);
        for i in 0..50 {
            let p = dir.join(format!("f{i}.bin"));
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    });
    let mut c = Client::new(&d.sock);
    let user_cache = |v: &Value| {
        v["result"]["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "user_cache")
            .unwrap()["bytes"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(user_cache(&c.call("scan", json!({"refresh": true}))), 5000);
    // Arka planda bir tarama daha başlasın; temizlik onun sürdüğü sırada yapılır.
    let plan = c.call("plan.create", json!({"categories": ["user_cache"]}))["result"].clone();
    let rep = c.call(
        "plan.approve",
        json!({"plan_id": plan["id"], "digest": plan["digest"]}),
    );
    assert_eq!(rep["result"]["trashed"], 50);
    assert_eq!(user_cache(&c.call("scan", json!({"refresh": true}))), 0);
    assert!(d.home.join(".local/share/Trash/files").exists());
}

#[test]
fn usage_cache_invalidates_after_cleanup() {
    let d = start(|home| {
        let t = home.join(".cache/thumbnails/normal");
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join("big.png"), vec![1u8; 64 * 1024]).unwrap();
    });
    let mut c = Client::new(&d.sock);

    let thumb_bytes = |v: &Value| -> u64 {
        v["result"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "thumbnails")
            .map_or(0, |e| e["bytes"].as_u64().unwrap_or(0))
    };

    // Önbelleği ~/.cache için ısıt.
    let cache_dir = d.home.join(".cache");
    let before = c.call("usage", json!({"path": cache_dir}));
    assert_eq!(before["ok"], true, "{before}");
    assert!(thumb_bytes(&before) >= 64 * 1024);

    let scan = c.call("scan", json!({"refresh": true}));
    assert_eq!(scan["ok"], true, "{scan}");
    let plan = c.call("plan.create", json!({"categories": ["thumbnails"]}))["result"].clone();
    let rep = c.call(
        "plan.approve",
        json!({"plan_id": plan["id"], "digest": plan["digest"]}),
    );
    assert_eq!(rep["ok"], true, "{rep}");
    assert_eq!(rep["result"]["trashed"], 1);

    // refresh: false olsa bile plan.approve sonrası önbellek geçersizlenmiş olmalı.
    let after = c.call("usage", json!({"path": cache_dir, "refresh": false}));
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(thumb_bytes(&after), 0);
}

#[test]
fn duplicates_scan_plan_and_keep_one_guard() {
    let d = start(|home| {
        let dl = home.join("Downloads");
        std::fs::create_dir_all(&dl).unwrap();
        let data = vec![0x77u8; 8192];
        let orig = dl.join("keep_me.bin");
        std::fs::write(&orig, &data).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(dl.join("extra_copy.bin"), &data).unwrap();
        std::fs::hard_link(&orig, dl.join("hardlink.bin")).unwrap();
        std::fs::write(dl.join("unique.bin"), vec![0x88u8; 8192]).unwrap();
    });
    let mut c = Client::new(&d.sock);

    let dl = d.home.join("Downloads");
    let scan = c.call("duplicates.scan", json!({"path": dl, "min_bytes": 1}));
    assert_eq!(scan["ok"], true, "{scan}");
    let groups = scan["result"]["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let files = groups[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "hardlink must be excluded");

    let oldest = files[0]["path"].as_str().unwrap();
    let newest = files[1]["path"].as_str().unwrap();

    // Her grupta en az bir kopya korunmalı: ikisini birden seçmek reddedilir.
    let both = c.call("duplicates.plan", json!({"paths": [oldest, newest]}));
    assert_eq!(both["ok"], false, "selecting all copies must be rejected");

    // Taramada yinelenen olmayan dosya reddedilir.
    let uniq = c.call("duplicates.plan", json!({"paths": [dl.join("unique.bin")]}));
    assert_eq!(uniq["ok"], false, "unique file must be rejected");

    // Yalnızca fazla kopyayı seçmek onaylanır ve çöp kutusuna taşınır.
    let plan = c.call("duplicates.plan", json!({"paths": [newest]}));
    assert_eq!(plan["ok"], true, "{plan}");
    let p = &plan["result"];
    let rep = c.call(
        "plan.approve",
        json!({"plan_id": p["id"], "digest": p["digest"]}),
    );
    assert_eq!(rep["ok"], true, "{rep}");
    assert_eq!(rep["result"]["trashed"], 1);
    assert!(dl.join("keep_me.bin").exists(), "original must remain");
    assert!(
        !dl.join("extra_copy.bin").exists(),
        "duplicate must be trashed"
    );

    // Temizlik sonrası yeniden taramadan eski tarama üzerinden plan oluşturulamaz.
    let stale = c.call("duplicates.plan", json!({"paths": [oldest]}));
    assert_eq!(stale["ok"], false, "stale duplicate scan must be cleared");
}

#[test]
fn report_generate_and_latest() {
    let d = start(|home| {
        let t = home.join(".cache/thumbnails/normal");
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join("a.png"), vec![0u8; 4096]).unwrap();
    });
    let mut c = Client::new(&d.sock);

    let scan = c.call("scan", json!({"refresh": true}));
    assert_eq!(scan["ok"], true, "{scan}");
    let plan = c.call("plan.create", json!({"categories": ["thumbnails"]}))["result"].clone();
    let rep = c.call(
        "plan.approve",
        json!({"plan_id": plan["id"], "digest": plan["digest"]}),
    );
    assert_eq!(rep["ok"], true, "{rep}");

    let gen = c.call("report.generate", json!({"period_days": 7}));
    assert_eq!(gen["ok"], true, "{gen}");
    let r = &gen["result"]["report"];
    assert!(r["freed_in_period_bytes"].as_u64().unwrap() >= 4096);
    assert!(r["cleanups_in_period"].as_u64().unwrap() >= 1);
    assert!(!gen["result"]["markdown"].as_str().unwrap().is_empty());

    let latest = c.call("report.latest", json!({}));
    assert_eq!(latest["ok"], true, "{latest}");
    assert_eq!(
        latest["result"]["report"]["generated_at"],
        r["generated_at"]
    );
}

#[test]
fn kernels_list_returns_report() {
    let d = start(|_| {});
    let mut c = Client::new(&d.sock);
    let r = c.call("kernels.list", json!({}));
    assert_eq!(r["ok"], true, "{r}");
    assert!(r["result"]["boot"]["bytes"].is_u64());
    assert!(r["result"]["kernels"].is_array());
}

#[test]
fn chat_test_fails_cleanly_without_key() {
    let d = start(|_| {});
    let mut c = Client::new(&d.sock);
    let r = c.call("chat.test", json!({}));
    assert_eq!(r["ok"], false, "{r}");
    assert!(r["error"].as_str().unwrap_or("").contains("API key"));
}

#[test]
fn disk_health_returns_drives_array() {
    let d = start(|_| {});
    let mut c = Client::new(&d.sock);
    let r = c.call("disk.health", json!({}));
    assert_eq!(r["ok"], true, "{r}");
    assert!(r["result"]["drives"].is_array());
}
