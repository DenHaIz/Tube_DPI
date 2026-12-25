//! «Отчёт о проблеме»: всё, что нужно, чтобы разобраться без доступа к ПК, — версия и режим, Windows и WebView2,
//! служба, обход и проверки, VPN и игры, другие обходчики, настройки (без секрета прокси) и весь журнал.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use crate::{service, system, App, ADMIN, AUTOSTART, ELEVATED, INSTALLED};

/// Переменные WEBVIEW2_* на момент запуска (программа часть из них убирает у себя — см. `lib::run`).
pub static WEBVIEW_ENV: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

const HKCU: isize = 0x8000_0001u32 as i32 as isize;
const WEBVIEW2_CLIENT: &str = r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
const WEBVIEW2_CLIENT_USER: &str = r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";

pub fn capture_webview_env() {
    let vars = std::env::vars().filter(|(k, _)| k.to_uppercase().starts_with("WEBVIEW2_")).collect();
    let _ = WEBVIEW_ENV.set(vars);
}

fn yes(b: bool) -> &'static str {
    if b {
        "да"
    } else {
        "нет"
    }
}

pub fn windows() -> String {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let get = |v: &str| system::reg_string(system::HKEY_LOCAL_MACHINE_ROOT, key, v).unwrap_or_default();
    let build = get("CurrentBuildNumber");
    // ProductName у Windows 11 по-прежнему «Windows 10 …» — номер сборки от 22000 значит 11.
    let mut name = get("ProductName");
    if build.parse::<u32>().unwrap_or(0) >= 22000 {
        name = name.replace("Windows 10", "Windows 11");
    }
    format!("{name} {} (сборка {build})", get("DisplayVersion"))
}

pub fn webview2() -> String {
    system::reg_string(system::HKEY_LOCAL_MACHINE_ROOT, WEBVIEW2_CLIENT, "pv")
        .or_else(|| system::reg_string(HKCU, WEBVIEW2_CLIENT_USER, "pv"))
        .filter(|v| !v.is_empty() && v != "0.0.0.0")
        .unwrap_or_else(|| "не найден".into())
}

fn now() -> (String, String) {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    (
        format!("{:02}.{:02}.{} {:02}:{:02}:{:02}", t.wDay, t.wMonth, t.wYear, t.wHour, t.wMinute, t.wSecond),
        format!("{}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond),
    )
}

/// Текст отчёта. Секрет прокси Telegram (он же — в ссылке tg://) заменяется звёздочками.
pub fn build(st: &App, version: &str) -> String {
    let mut r = String::new();
    let (when, _) = now();
    let settings = st.settings.lock().unwrap().clone();
    let mode = if service::remote() {
        "через службу"
    } else if ADMIN.load(Ordering::Relaxed) {
        "с правами администратора"
    } else if ELEVATED.load(Ordering::Relaxed) {
        "с правами"
    } else {
        "без прав"
    };
    let _ = writeln!(r, "Tube DPI — отчёт о проблеме, {when}");
    let _ = writeln!(r);
    let _ = writeln!(r, "Версия: {version} ({}), работает {mode}", if INSTALLED.load(Ordering::Relaxed) { "установлена" } else { "портативная" });
    let _ = writeln!(r, "Windows: {}", windows());
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    let in_domain = !domain.is_empty() && !domain.eq_ignore_ascii_case(&computer);
    let _ = writeln!(r, "ПК в домене: {}, окно с правами администратора: {}", yes(in_domain), yes(system::is_elevated()));
    let _ = writeln!(r, "WebView2: {}", webview2());
    let env = WEBVIEW_ENV.get().cloned().unwrap_or_default();
    if env.is_empty() {
        let _ = writeln!(r, "Переменные WEBVIEW2_*: нет");
    } else {
        for (k, v) in env {
            let _ = writeln!(r, "Переменная {k}={v}");
        }
    }
    let _ = writeln!(r, "Служба: {}, автозапуск: {}", if service::remote() { "подключена" } else { "нет связи" }, yes(AUTOSTART.load(Ordering::Relaxed)));
    let _ = writeln!(r, "Движок: winws2.exe {}", if st.paths.bin.join("winws2.exe").exists() { "на месте" } else { "НЕ НАЙДЕН" });
    let _ = writeln!(r);

    let engine_running = st.running();
    let strategy = st.engine.lock().unwrap().strategy.clone();
    let _ = writeln!(r, "Обход: {}, движок {}", if settings.enabled { "включён" } else { "выключен" }, if engine_running { "работает" } else { "не работает" });
    let _ = writeln!(r, "Стратегия: {}", strategy.or(settings.strategy.clone()).unwrap_or_else(|| "не выбрана".into()));
    let _ = writeln!(r, "Подбор идёт: {}, сторож: {}", yes(st.picking.lock().unwrap().is_some()), yes(settings.watchdog));
    let checks = st.checks.lock().unwrap().clone();
    if checks.is_empty() {
        let _ = writeln!(r, "Проверки: ещё не было");
    } else {
        let _ = writeln!(r, "Проверки:");
        for c in checks {
            let res = if c.ok { format!("{} мс{}", c.ms, c.warn.as_ref().map(|w| format!(" ({w})")).unwrap_or_default()) } else { c.error.clone().unwrap_or_else(|| "не работает".into()) };
            let _ = writeln!(r, "  {} — {}", c.title, res);
        }
    }
    let _ = writeln!(r, "VPN: {}", st.vpn.lock().unwrap().clone().unwrap_or_else(|| "нет".into()));
    let _ = writeln!(r, "Игра с античитом: {}", st.game.lock().unwrap().unwrap_or("нет"));
    let own = st.engine.lock().unwrap().pid();
    let conflicts = system::conflicts(own);
    if conflicts.is_empty() {
        let _ = writeln!(r, "Другие обходчики: нет");
    } else {
        let names: Vec<String> = conflicts.iter().map(|c| format!("{} ({})", c.name, c.kind)).collect();
        let _ = writeln!(r, "Другие обходчики: {}", names.join(", "));
    }
    // Что ещё ломает обход (по опыту zapret и Flowseal): выключенная служба BFE (без неё WinDivert не работает),
    // системный прокси, записи YouTube и Discord в hosts.
    let _ = writeln!(r, "Служба BFE (фильтрация Windows): {}", if system::service_running("BFE") { "работает" } else { "НЕ РАБОТАЕТ" });
    let inet = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let proxy_on = system::reg_dword(HKCU, inet, "ProxyEnable").unwrap_or(0) != 0;
    let proxy = system::reg_string(HKCU, inet, "ProxyServer").unwrap_or_default();
    let _ = writeln!(r, "Системный прокси: {}", if proxy_on { format!("включён ({proxy})") } else { "нет".into() });
    let hosts_path = std::env::var("SystemRoot").map(|w| PathBuf::from(w).join(r"System32\drivers\etc\hosts")).unwrap_or_default();
    let hosts: Vec<String> = std::fs::read_to_string(&hosts_path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && ["youtube", "youtu.be", "googlevideo", "ytimg", "discord", "telegram"].iter().any(|k| l.to_lowercase().contains(k)))
        .map(String::from)
        .collect();
    let _ = writeln!(r, "Записи в hosts для YouTube, Discord, Telegram: {}", if hosts.is_empty() { "нет".into() } else { hosts.join("; ") });
    if let Some(n) = st.notice.lock().unwrap().clone() {
        let _ = writeln!(r, "Сообщение в окне: {n}");
    }
    let _ = writeln!(r);

    let _ = writeln!(r, "Настройки:");
    let mut value = serde_json::to_value(&settings).unwrap_or_default();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("tg_secret".into(), "***".into());
    }
    let _ = writeln!(r, "{}", serde_json::to_string_pretty(&value).unwrap_or_default());
    let _ = writeln!(r);
    let problems = crate::problem_lines();
    let _ = writeln!(r, "Проблемы за 14 дней:{}", if problems.is_empty() { " нет" } else { "" });
    for line in problems.iter().take(40) {
        let _ = writeln!(r, "  {line}");
    }
    // Журнал с диска, а не из памяти: видно и прошлые запуски.
    if let Some(dir) = crate::journal::dir() {
        let _ = writeln!(r);
        let _ = writeln!(r, "Журнал программы ({}):", dir.display());
        for line in crate::journal::tail(&dir, "tube", 1500) {
            let _ = writeln!(r, "{line}");
        }
    }
    let _ = writeln!(r);
    let _ = writeln!(r, "Журнал службы (последние строки):");
    for line in crate::journal::tail(&service::journal_dir(&st.paths.root), "service", 200) {
        let _ = writeln!(r, "{line}");
    }
    if settings.tg_secret.len() >= 8 {
        r = r.replace(&settings.tg_secret, "***");
    }
    hide_personal(r, &settings, &[("USERPROFILE", "%USERPROFILE%"), ("COMPUTERNAME", "ПК")].map(|(k, v)| (std::env::var(k).unwrap_or_default(), v)))
}

/// Отчёт выкладывают в открытые обсуждения: имя пользователя и ПК — убрать; отпечаток сети — из адреса роутера, по нему
/// можно найти место, вместо него — номер.
fn hide_personal(mut r: String, settings: &crate::settings::Settings, names: &[(String, &str)]) -> String {
    for (i, id) in settings.network.iter().chain(settings.networks.keys()).enumerate() {
        if id.len() >= 6 {
            r = r.replace(id.as_str(), &format!("сеть {}", i + 1));
        }
    }
    for (name, instead) in names {
        if name.len() >= 3 {
            // В JSON настроек обратная черта удвоена.
            r = r.replace(&name.replace('\\', "\\\\"), instead).replace(name.as_str(), instead);
        }
    }
    r
}

#[cfg(test)]
mod privacy_tests {
    #[test]
    fn report_hides_personal() {
        let mut s = crate::settings::Settings { network: Some("91eba35de979".into()), ..Default::default() };
        s.networks.insert("aabbccddeeff".into(), Default::default());
        let text = r#"сеть 91eba35de979, "aabbccddeeff": {}, C:\Users\Ivan\AppData, "C:\\Users\\Ivan\\x", IVAN-PC"#;
        let out = super::hide_personal(text.into(), &s, &[(r"C:\Users\Ivan".into(), "%USERPROFILE%"), ("IVAN-PC".into(), "ПК")]);
        assert_eq!(out, r#"сеть сеть 1, "сеть 2": {}, %USERPROFILE%\AppData, "%USERPROFILE%\\x", ПК"#);
    }
}

/// Папка «Рабочий стол» (может быть перенесена, например в OneDrive или на сетевой диск).
fn desktop() -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Desktop, SHGetKnownFolderPath};
    unsafe {
        let mut p: *mut u16 = std::ptr::null_mut();
        if SHGetKnownFolderPath(&FOLDERID_Desktop, 0, std::ptr::null_mut(), &mut p) != 0 || p.is_null() {
            return None;
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        CoTaskMemFree(p as *const _);
        Some(PathBuf::from(s)).filter(|d| d.is_dir())
    }
}

/// Сохранить отчёт на рабочий стол (не вышло — рядом с журналом) и показать файл в проводнике.
pub fn save(text: &str, fallback_dir: &std::path::Path) -> Result<PathBuf, String> {
    let (_, stamp) = now();
    let name = format!("TubeDPI-report-{stamp}.txt");
    let mut last_err = String::new();
    for dir in desktop().into_iter().chain(std::iter::once(fallback_dir.to_path_buf())) {
        let path = dir.join(&name);
        // BOM — чтобы старый Блокнот не показал кириллицу кракозябрами.
        match std::fs::write(&path, format!("\u{feff}{text}").replace('\n', "\r\n")) {
            Ok(()) => {
                system::show_in_explorer(&path);
                return Ok(path);
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    /// Отчёт собирается, секрет прокси в нём скрыт, проблемы и настройки есть.
    #[test]
    fn report_hides_secret() {
        let dir = std::env::temp_dir().join(format!("tubedpi-report-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lists")).unwrap();
        let st = crate::App::new(&dir, dir.join("settings.json"));
        let secret = "0123456789abcdef0123456789abcdef";
        st.settings.lock().unwrap().tg_secret = secret.into();
        st.log(format!("ссылка с секретом {secret}"));
        let text = super::build(&st, "1.3.0");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!text.contains(secret) && text.contains("Проблемы за 14 дней") && text.contains("ws_rechecked"));
    }
}
