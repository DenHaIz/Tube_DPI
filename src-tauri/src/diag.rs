//! Диагностика без окна: `TubeDPI.exe --diag <файл> [часть имени стратегии]`.
//! Каждая стратегия запускается по очереди и проверяется проверками приложения и curl.exe —
//! так видно, кто ошибается: стратегия или проверка. Нужны права администратора.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::engine::{Engine, Log};
use crate::strategies::{self, Options, Paths};
use crate::{checks, system};

const CURL_URLS: [&str; 4] = [
    "https://www.youtube.com/",
    "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
    "https://redirector.googlevideo.com/report_mapping?di=no",
    "https://rr1---sn-jvhnu5g-n8ve7.googlevideo.com/generate_204",
];

fn curl(url: &str) -> String {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(crate::system::sys_exe("curl.exe"))
        .args(["-sS", "-o", "NUL", "-m", "6", "-w", "%{http_code}/%{size_download}B/%{time_total}s", url])
        .creation_flags(0x0800_0000)
        .output()
        .map(|o| {
            let err = String::from_utf8_lossy(&o.stderr).trim().replace("curl: ", "");
            let out = String::from_utf8_lossy(&o.stdout).to_string();
            if err.is_empty() { out } else { format!("{out} [{err}]") }
        })
        .unwrap_or_else(|e| e.to_string())
}

pub fn run(engine_dir: &Path, out: PathBuf, filter: Option<String>) {
    let mut file = std::fs::File::create(&out).expect("diag file");
    let mut w = |s: String| {
        let _ = writeln!(file, "{s}");
        let _ = file.flush();
    };
    w(format!("elevated={} engine={}", system::is_elevated(), engine_dir.display()));
    let paths = Paths::new(engine_dir);
    strategies::ensure_user_lists(&paths);
    let log: Log = Arc::new(Mutex::new(Default::default()));
    let mut engine = Engine::new(log.clone());
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    // TUBE_DIAG_WS=disabled|ws-fake|ws-disorder|ws-disorder2 — режим обхода для видео.
    let mut opts = Options::default();
    if let Ok(ws) = std::env::var("TUBE_DIAG_WS") {
        if let Ok(v) = serde_json::from_value(serde_json::Value::String(ws)) {
            opts.youtube_ws = v;
        }
    }
    w(format!("youtube_ws={:?}", opts.youtube_ws));

    let summary = |res: &[checks::CheckResult]| {
        res.iter()
            .map(|r| format!("{}={}", r.id, if r.ok { format!("ok/{}ms", r.ms) } else { r.error.clone().unwrap_or_default() }))
            .collect::<Vec<_>>()
            .join(" ")
    };
    w(format!("online={}", rt.block_on(checks::online())));
    w(format!("без обхода: {}", summary(&rt.block_on(checks::run(None)))));
    w(format!("curl без обхода: {}", CURL_URLS.iter().map(|u| curl(u)).collect::<Vec<_>>().join("  ")));

    let mut host: Option<String> = None;
    for s in strategies::list(&paths) {
        if filter.as_ref().is_some_and(|f| !s.id.contains(f.as_str())) {
            continue;
        }
        let args = match strategies::build_args(&paths, &s.id, &opts) {
            Ok(a) => a,
            Err(e) => {
                w(format!("{}: {e}", s.id));
                continue;
            }
        };
        if let Err(e) = engine.start(&paths.bin, &args, &s.id) {
            w(format!("{}: запуск: {e}", s.id));
            continue;
        }
        std::thread::sleep(Duration::from_millis(1500));
        if !engine.is_running() {
            let tail: Vec<String> = log.lock().unwrap().iter().rev().take(6).cloned().collect();
            w(format!("{}: winws2 не запустился: {}", s.id, tail.join(" | ")));
            continue;
        }
        let res = rt.block_on(checks::run(host.as_deref()));
        if host.is_none() && res.iter().any(|c| c.id == "youtube" && c.ok) {
            host = rt.block_on(checks::discover_video_host());
            w(format!("видеоузел: {host:?}"));
        }
        let curls: Vec<String> = CURL_URLS.iter().map(|u| curl(u)).collect();
        w(format!("{:<34} app: {}", s.id, summary(&res)));
        w(format!("{:<34} curl: {}", "", curls.join("  ")));
    }
    engine.stop();
    w("готово".into());
}
