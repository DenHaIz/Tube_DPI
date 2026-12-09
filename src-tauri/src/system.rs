//! Работа с Windows: конфликтующие программы, автозапуск через планировщик, системные мелочи.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Serialize;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Полный путь к системной программе (System32): Command без пути сначала ищет exe в папке программы
/// и в PATH пользователя — подложенный там sc.exe запустился бы с правами администратора.
pub fn sys_exe(name: &str) -> std::path::PathBuf {
    let dir = system_dir();
    match name {
        "powershell" => dir.join(r"WindowsPowerShell\v1.0\powershell.exe"),
        "explorer.exe" => dir.parent().map(|w| w.join("explorer.exe")).unwrap_or_else(|| dir.join("explorer.exe")),
        n if n.contains('.') => dir.join(n),
        n => dir.join(format!("{n}.exe")),
    }
}

fn system_dir() -> std::path::PathBuf {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return std::path::PathBuf::from(r"C:\Windows\System32");
    }
    std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n]))
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(sys_exe(cmd)).args(args).creation_flags(CREATE_NO_WINDOW).output().ok()?;
    // Вывод консольных утилит — в OEM-кодировке; нужны только латинские имена, поэтому lossy.
    Some(String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr))
}

fn ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(sys_exe(cmd))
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

/// Открыть ссылку (https://, tg://) программой по умолчанию. Через explorer.exe: он передаёт ссылку
/// оболочке пользователя, и браузер или Telegram запускаются с обычными правами, а не администратора,
/// как Tube DPI. Не вышло — запасной путь через rundll32.
pub fn open(target: &str) {
    if Command::new(sys_exe("explorer.exe")).arg(target).spawn().is_err() {
        let _ = Command::new(sys_exe("rundll32")).args(["url.dll,FileProtocolHandler", target]).creation_flags(CREATE_NO_WINDOW).spawn();
    }
}

/// Программа лежит в Program Files (писать туда могут только администраторы).
pub fn in_program_files() -> bool {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exe.to_string_lossy().to_lowercase();
    let exe = exe.strip_prefix(r"\\?\").unwrap_or(&exe).to_string();
    let dir = unsafe {
        let mut p: *mut u16 = std::ptr::null_mut();
        if SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut p) != 0 || p.is_null() {
            return false;
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        CoTaskMemFree(p as *const _);
        s
    };
    !dir.is_empty() && exe.starts_with(&(dir.to_lowercase().trim_end_matches('\\').to_string() + "\\"))
}

pub fn open_in_notepad(path: &Path) {
    let _ = Command::new(sys_exe("notepad.exe")).arg(path).spawn();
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
        // 1. %LOCALAPPDATA% учётки, под которой запущено приложение, — если её профиль настоящий (существует и это
        //    не профиль системы). Не Program Files: часть процессов WebView2 работает с урезанными правами и писать
        //    туда не может (1.0.3: «can't read and write to its data directory»). Не общая ProgramData: там папку
        //    может заранее создать другой пользователь и подложить ссылку.
        // 2. %LOCALAPPDATA% пользователя за компьютером (владельца explorer): на ПК в домене права вводят другой
        //    учёткой администратора, у которой на этом ПК может не быть рабочего профиля.
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            let p = PathBuf::from(p);
            if p.is_dir() && !p.to_string_lossy().to_lowercase().contains(r"\config\systemprofile") {
                candidates.push(p.join("Tube DPI").join("WebView2-admin"));
            }
        }
        if let Some(home) = desktop_user_profile() {
            let local = home.join("AppData").join("Local");
            if local.is_dir() {
                candidates.push(local.join("Tube DPI").join("WebView2-admin"));
            }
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

/// Тёмная ли тема приложений в Windows у пользователя, который сидит за компьютером.
/// Читается раздел реестра владельца рабочего стола (процесс explorer): если в окне UAC ввели
/// другую учётную запись администратора, HKCU процесса — чужой, и тема была бы не та.
pub fn system_dark() -> bool {
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    let light = desktop_user_sid()
        .and_then(|sid| reg_dword(HKEY_USERS_ROOT, &format!(r"{sid}\{KEY}"), "AppsUseLightTheme"))
        .or_else(|| reg_dword(HKEY_CURRENT_USER_ROOT, KEY, "AppsUseLightTheme"));
    light == Some(0)
}

const HKEY_USERS_ROOT: isize = 0x8000_0003u32 as i32 as isize;
const HKEY_CURRENT_USER_ROOT: isize = 0x8000_0001u32 as i32 as isize;

/// Папка профиля пользователя за компьютером (по SID владельца explorer, из ProfileList).
fn desktop_user_profile() -> Option<std::path::PathBuf> {
    let sid = desktop_user_sid()?;
    let key = format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}");
    reg_string(HKEY_LOCAL_MACHINE_ROOT, &key, "ProfileImagePath").map(std::path::PathBuf::from).filter(|p| p.is_dir())
}

const HKEY_LOCAL_MACHINE_ROOT: isize = 0x8000_0002u32 as i32 as isize;

fn reg_string(root: isize, key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (k, v) = (wide(key), wide(value));
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(root as HKEY, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut _, &mut size)
    };
    if r != 0 {
        return None;
    }
    let n = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string())
}

/// Папка WebView2 в Program Files, оставшаяся от 1.0.3 (там WebView2 не работает), — удалить.
pub fn remove_old_webview_dir() {
    if in_program_files() {
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("WebView2"))) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn reg_dword(root: isize, key: &str, value: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY, RRF_RT_REG_DWORD};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (k, v) = (wide(key), wide(value));
    let mut data = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(root as HKEY, k.as_ptr(), v.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut data as *mut u32 as *mut _, &mut size)
    };
    (r == 0).then_some(data)
}

/// SID владельца оболочки (explorer.exe) — один раз за запуск.
fn desktop_user_sid() -> Option<String> {
    static SID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SID.get_or_init(|| unsafe { shell_sid() }).clone()
}

unsafe fn shell_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

    let hwnd = GetShellWindow();
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return None;
    }
    let mut token: HANDLE = std::ptr::null_mut();
    let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
    CloseHandle(process);
    if !opened {
        return None;
    }
    let mut buf = vec![0u64; 64];
    let mut len = 0u32;
    let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as *mut _, (buf.len() * 8) as u32, &mut len) != 0;
    CloseHandle(token);
    if !ok {
        return None;
    }
    let user = &*(buf.as_ptr() as *const TOKEN_USER);
    let mut str_sid: *mut u16 = std::ptr::null_mut();
    if ConvertSidToStringSidW(user.User.Sid, &mut str_sid) == 0 {
        return None;
    }
    let mut n = 0;
    while *str_sid.add(n) != 0 {
        n += 1;
    }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(str_sid, n));
    LocalFree(str_sid as *mut _);
    Some(s)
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

/// Размер значка в трее с учётом масштаба экрана (16 px при 100 %, 24 px при 150 %).
pub fn small_icon_size() -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
    match unsafe { GetSystemMetrics(SM_CXSMICON) } {
        n if n > 0 => n as u32,
        _ => 16,
    }
}

/// Вернуть системе память, оставшуюся после закрытого окна: страницы подгрузятся обратно по требованию.
pub fn trim_memory() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
}

// ---------- Помощник обновления ----------

/// Ждёт завершения процесса; true — завершился (или его уже нет).
pub fn wait_process(pid: u32, ms: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return true;
        }
        let r = WaitForSingleObject(h, ms);
        CloseHandle(h);
        r == WAIT_OBJECT_0
    }
}

pub fn kill_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

/// Полный путь exe процесса.
fn process_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Завершает процессы, запущенные из папки программы (TubeDPI.exe, engine\bin\winws2.exe), кроме папки
/// `except` (там сам помощник). Чужие winws2 из других папок не трогаются. Возвращает, сколько завершено.
pub fn kill_in_dir(dir: &Path, except: &Path) -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let norm = |p: &Path| p.to_string_lossy().to_lowercase().trim_start_matches(r"\\?\").to_string().trim_end_matches('\\').to_string() + "\\";
    let (dir, except) = (norm(dir), norm(except));
    if dir.len() < 4 {
        return 0;
    }
    let me = std::process::id();
    let mut pids = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            pids.push(e.th32ProcessID);
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    let mut n = 0;
    for pid in pids.into_iter().filter(|p| *p != me && *p > 4) {
        let Some(path) = process_path(pid) else { continue };
        let path = path.to_lowercase();
        let path = path.trim_start_matches(r"\\?\");
        if path.starts_with(&dir) && !path.starts_with(&except) {
            kill_process(pid);
            wait_process(pid, 3_000);
            n += 1;
        }
    }
    n
}

/// Выгрузить драйвер WinDivert, чтобы установщик мог заменить WinDivert64.sys (занят, пока драйвер загружен).
pub fn stop_windivert() {
    ok("sc", &["stop", "WinDivert"]);
}

// ---------- Сброс зависших соединений ----------

/// Программы, которым мешают старые соединения: Discord целиком, браузеры — только к адресам YouTube и Discord.
const DISCORD_APPS: [&str; 3] = ["discord.exe", "discordptb.exe", "discordcanary.exe"];
const BROWSERS: [&str; 9] =
    ["chrome.exe", "msedge.exe", "firefox.exe", "browser.exe", "opera.exe", "brave.exe", "vivaldi.exe", "yandex.exe", "arc.exe"];

/// Сайты, адреса которых сбрасываются у браузеров (плюс видеоузел сети).
const RESET_HOSTS: [&str; 12] = [
    "www.youtube.com",
    "youtube.com",
    "m.youtube.com",
    "i.ytimg.com",
    "yt3.ggpht.com",
    "youtubei.googleapis.com",
    "redirector.googlevideo.com",
    "discord.com",
    "gateway.discord.gg",
    "cdn.discordapp.com",
    "media.discordapp.net",
    "discord.gg",
];

/// Обрывает TCP-соединения (IPv4), открытые до включения рабочей стратегии: через неподходящую стратегию
/// или без обхода они зависают, и браузер с Discord минуту-две ждут их таймаута, хотя обход уже работает.
/// Discord — все соединения на 443, браузеры — только к адресам YouTube и Discord (остальные вкладки и загрузки
/// не трогаются). Возвращает, сколько соединений сброшено.
pub fn reset_connections(video_host: Option<&str>) -> usize {
    use std::collections::HashSet;
    use std::net::{IpAddr, ToSocketAddrs};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, SetTcpEntry, MIB_TCPROW_LH, MIB_TCPROW_LH_0, MIB_TCPROW_OWNER_PID, MIB_TCP_STATE_DELETE_TCB,
        MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_SYN_SENT, TCP_TABLE_OWNER_PID_ALL,
    };
    const AF_INET: u32 = 2;

    let mut ips: HashSet<u32> = HashSet::new();
    for host in RESET_HOSTS.iter().copied().chain(video_host) {
        if let Ok(addrs) = (host, 443).to_socket_addrs() {
            for a in addrs {
                if let IpAddr::V4(v4) = a.ip() {
                    ips.insert(u32::from_ne_bytes(v4.octets()));
                }
            }
        }
    }

    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) };
    if size == 0 {
        return 0;
    }
    let mut buf = vec![0u8; size as usize + 4096];
    size = buf.len() as u32;
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr() as *mut _, &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) } != 0 {
        return 0;
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let rows = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(4) as *const MIB_TCPROW_OWNER_PID, count) };
    let mut names: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    let mut n = 0;
    for r in rows {
        let state = r.dwState as i32;
        if state != MIB_TCP_STATE_ESTAB && state != MIB_TCP_STATE_SYN_SENT {
            continue;
        }
        let port = u16::from_be(r.dwRemotePort as u16);
        if port != 443 && port != 80 {
            continue;
        }
        let name = names
            .entry(r.dwOwningPid)
            .or_insert_with(|| {
                process_path(r.dwOwningPid)
                    .and_then(|p| Path::new(&p).file_name().map(|f| f.to_string_lossy().to_lowercase()))
                    .unwrap_or_default()
            })
            .clone();
        let discord = DISCORD_APPS.contains(&name.as_str());
        let browser = BROWSERS.contains(&name.as_str()) && ips.contains(&r.dwRemoteAddr);
        if !discord && !browser {
            continue;
        }
        let row = MIB_TCPROW_LH {
            Anonymous: MIB_TCPROW_LH_0 { dwState: MIB_TCP_STATE_DELETE_TCB as u32 },
            dwLocalAddr: r.dwLocalAddr,
            dwLocalPort: r.dwLocalPort,
            dwRemoteAddr: r.dwRemoteAddr,
            dwRemotePort: r.dwRemotePort,
        };
        if unsafe { SetTcpEntry(&row) } == 0 {
            n += 1;
        }
    }
    n
}
