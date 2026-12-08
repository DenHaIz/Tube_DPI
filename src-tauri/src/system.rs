//! Работа с Windows: конфликтующие программы, автозапуск через планировщик, системные мелочи.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Serialize;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).creation_flags(CREATE_NO_WINDOW).output().ok()?;
    // Вывод консольных утилит — в OEM-кодировке; нужны только латинские имена, поэтому lossy.
    Some(String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr))
}

fn ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[derive(Clone, Debug, Serialize)]
pub struct Conflict {
    pub kind: &'static str,
    pub name: String,
}

const PROCESSES: [&str; 3] = ["winws.exe", "winws2.exe", "goodbyedpi.exe"];
const SERVICES: [&str; 3] = ["zapret", "GoodbyeDPI", "winws1"];

fn service_running(name: &str) -> bool {
    run("sc", &["query", name]).is_some_and(|s| s.contains("RUNNING"))
}

/// Другие обходчики на WinDivert: два перехватчика одновременно ломают друг друга.
pub fn conflicts(own_pid: Option<u32>) -> Vec<Conflict> {
    let mut out = Vec::new();
    if let Some(list) = run("tasklist", &["/FO", "CSV", "/NH"]) {
        for line in list.lines() {
            let cols: Vec<&str> = line.split("\",\"").map(|c| c.trim_matches('"')).collect();
            if cols.len() < 2 {
                continue;
            }
            let name = cols[0].to_lowercase();
            let pid: Option<u32> = cols[1].parse().ok();
            if PROCESSES.contains(&name.as_str()) && pid != own_pid {
                out.push(Conflict { kind: "process", name: format!("{} (PID {})", cols[0], cols[1]) });
            }
        }
    }
    for s in SERVICES {
        if service_running(s) {
            out.push(Conflict { kind: "service", name: s.to_string() });
        }
    }
    out
}

/// Останавливает чужие обходчики (службы — только останавливает, не удаляет).
pub fn stop_conflicts(own_pid: Option<u32>) {
    for s in SERVICES {
        if service_running(s) {
            ok("sc", &["stop", s]);
        }
    }
    if let Some(list) = run("tasklist", &["/FO", "CSV", "/NH"]) {
        for line in list.lines() {
            let cols: Vec<&str> = line.split("\",\"").map(|c| c.trim_matches('"')).collect();
            if cols.len() >= 2 && PROCESSES.contains(&cols[0].to_lowercase().as_str()) {
                if cols[1].parse::<u32>().ok() != own_pid {
                    ok("taskkill", &["/F", "/PID", cols[1]]);
                }
            }
        }
    }
}

/// Отметки времени TCP нужны части стратегий (service.bat включает их так же).
pub fn enable_tcp_timestamps() {
    if let Some(s) = run("netsh", &["interface", "tcp", "show", "global"]) {
        let enabled = s.lines().any(|l| l.to_lowercase().contains("timestamps") && l.to_lowercase().contains("enabled"));
        if !enabled {
            ok("netsh", &["interface", "tcp", "set", "global", "timestamps=enabled"]);
        }
    }
}

const TASK: &str = "Tube DPI";

pub fn autostart_enabled() -> bool {
    ok("schtasks", &["/Query", "/TN", TASK])
}

/// Задача планировщика при входе в систему с наивысшими правами — без окна UAC при каждом старте.
pub fn set_autostart(on: bool, exe: &Path) -> anyhow::Result<()> {
    if !on {
        ok("schtasks", &["/Delete", "/TN", TASK, "/F"]);
        return Ok(());
    }
    let tr = format!("\"{}\" --minimized", exe.display());
    if !ok("schtasks", &["/Create", "/TN", TASK, "/TR", &tr, "/SC", "ONLOGON", "/RL", "HIGHEST", "/F"]) {
        anyhow::bail!("не удалось создать задачу планировщика");
    }
    // Ноутбук от батареи: по умолчанию задача не стартует и останавливается — убираем это.
    let ps = format!(
        "$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0; \
         Set-ScheduledTask -TaskName '{TASK}' -Settings $s | Out-Null"
    );
    ok("powershell", &["-NoProfile", "-NonInteractive", "-Command", &ps]);
    Ok(())
}

/// Открыть файл, папку или ссылку (в том числе tg://) программой по умолчанию.
pub fn open(target: &str) {
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", target]).creation_flags(CREATE_NO_WINDOW).spawn();
}

pub fn open_in_notepad(path: &Path) {
    let _ = Command::new("notepad.exe").arg(path).spawn();
}

/// Папка данных WebView2 (окна приложения). По умолчанию Tauri кладёт её в
/// %LOCALAPPDATA%\com.tube.dpi.desktop\EBWebView, и WebView2 падает с «не может выполнять чтение и запись
/// в своём каталоге данных», если папку создал процесс с другими правами (запуск без прав после отказа в UAC,
/// затем — с правами, или учётная запись администратора, введённая в окне UAC). Поэтому у запуска
/// с правами и без — разные папки, и каждая проверяется записью; не вышло — временная папка.
pub fn webview_dir(elevated: bool) -> std::path::PathBuf {
    use std::path::PathBuf;
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if elevated {
        if let Ok(p) = std::env::var("ProgramData") {
            candidates.push(PathBuf::from(p).join("Tube DPI").join("WebView2").join(&user));
        }
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(p).join("Tube DPI").join("WebView2-admin"));
        }
    } else if let Ok(p) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(p).join("Tube DPI").join("WebView2"));
    }
    let suffix = if elevated { "admin" } else { "user" };
    candidates.push(std::env::temp_dir().join(format!("TubeDPI-WebView2-{user}-{suffix}")));
    for dir in &candidates {
        if writable(dir) {
            return dir.clone();
        }
    }
    candidates.pop().unwrap_or_else(|| std::env::temp_dir().join("TubeDPI-WebView2"))
}

fn writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write-test");
    let ok = std::fs::write(&probe, b"ok").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Запущен ли процесс с повышенными правами (токен TokenElevation).
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

/// Перезапуск себя с запросом прав администратора (окно UAC). true — новый процесс запущен.
pub fn relaunch_elevated() -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(exe) = std::env::current_exe() else { return false };
    let args: Vec<String> = std::env::args().skip(1).map(|a| format!("\"{a}\"")).collect();
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (verb, file, params) = (wide("runas"), wide(&exe.display().to_string()), wide(&args.join(" ")));
    let r = unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), SW_SHOWNORMAL)
    };
    r as isize > 32
}
