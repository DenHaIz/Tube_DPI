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

/// Служба работает. Через диспетчер служб напрямую: без запуска sc.exe (поиск чужих обходчиков идёт
/// раз в 30 с, пока открыто окно, и в стороже).
pub fn service_running(name: &str) -> bool {
    use windows_service::service::{ServiceAccess, ServiceState};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let Ok(manager) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) else { return false };
    let Ok(service) = manager.open_service(name, ServiceAccess::QUERY_STATUS) else { return false };
    service.query_status().is_ok_and(|s| s.current_state == ServiceState::Running)
}

/// Другие обходчики на WinDivert: два перехватчика одновременно ломают друг друга.
pub fn conflicts(own_pid: Option<u32>) -> Vec<Conflict> {
    let mut out = Vec::new();
    for (pid, name) in process_list() {
        if PROCESSES.contains(&name.as_str()) && Some(pid) != own_pid {
            out.push(Conflict { kind: "process", name: format!("{name} (PID {pid})") });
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
    for (pid, name) in process_list() {
        if PROCESSES.contains(&name.as_str()) && Some(pid) != own_pid {
            kill_if_named(pid, &name);
        }
    }
}

/// Завершить процесс, только если по тому же дескриптору это всё ещё процесс с этим именем: номер мог
/// достаться другой программе между поиском и завершением (служба работает от имени системы).
fn kill_if_named(pid: u32, name: &str) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
            let path = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
            if path.rsplit(['\\', '/']).next() == Some(name) {
                TerminateProcess(h, 1);
            }
        }
        CloseHandle(h);
    }
}

/// Имена всех процессов (в нижнем регистре).
fn process_names() -> Vec<String> {
    process_list().into_iter().map(|(_, n)| n).collect()
}

/// Все процессы: PID и имя в нижнем регистре. Виден и без прав администратора; занимает миллисекунды.
fn process_list() -> Vec<(u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            out.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase()));
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// Античиты игр. Пока игра с ними запущена, драйвер WinDivert заново не открывается (проверено с Rust и
/// Easy Anti-Cheat: «error opening filter: The object is referenced by other objects…» до закрытия игры),
/// а уже работающий winws2 продолжает работать. Поэтому во время игры движок не перезапускается.
/// Только античиты, которые работают, пока открыта игра: клиент FACEIT и служба PunkBuster работают всегда —
/// с ними «игра» не заканчивалась бы, и стратегия не менялась бы никогда.
const ANTICHEATS: &[(&str, &str)] = &[
    ("easyanticheat.exe", "Easy Anti-Cheat"),
    ("easyanticheat_eos.exe", "Easy Anti-Cheat"),
    ("beservice.exe", "BattlEye"),
    ("beservice_x64.exe", "BattlEye"),
    ("eaanticheat.gameservice.exe", "EA Anti-Cheat"),
    ("sguard64.exe", "ACE"),
    ("gamemon64.des", "GameGuard"),
    ("xxd-0.xem", "XIGNCODE"),
];

/// Запущенный античит игры (название для окна), если есть.
pub fn anticheat() -> Option<&'static str> {
    let names = process_names();
    ANTICHEATS.iter().find(|(exe, _)| names.iter().any(|n| n == exe)).map(|(_, title)| *title)
}

/// Интернет идёт через VPN: адаптер маршрута по умолчанию — туннель (WireGuard, OpenVPN, Amnezia, WARP,
/// NetBird…). Тогда обход не нужен, а проверки показывают работу VPN, а не стратегий. Возвращает имя адаптера.
pub fn vpn_route() -> Option<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GetBestInterface, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GAA_FLAG_SKIP_UNICAST, IF_TYPE_PPP, IF_TYPE_PROP_VIRTUAL, IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH,
    };
    let mut index = 0u32;
    // 8.8.8.8 в порядке байтов сети.
    if unsafe { GetBestInterface(u32::from_ne_bytes([8, 8, 8, 8]), &mut index) } != 0 {
        return None;
    }
    let flags = GAA_FLAG_SKIP_UNICAST | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..3 {
        buf = vec![0u64; size as usize / 8 + 1];
        let r = unsafe { GetAdaptersAddresses(2, flags, std::ptr::null(), buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH, &mut size) };
        if r == 0 {
            break;
        }
        if r != 111 {
            return None; // не ERROR_BUFFER_OVERFLOW
        }
    }
    let wide = |p: *const u16| -> String {
        if p.is_null() {
            return String::new();
        }
        let len = (0..512).take_while(|i| unsafe { *p.add(*i) } != 0).count();
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    };
    let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !a.is_null() {
        let ad = unsafe { &*a };
        if unsafe { ad.Anonymous1.Anonymous.IfIndex } == index {
            let name = wide(ad.FriendlyName);
            let text = format!("{} {}", name, wide(ad.Description)).to_lowercase();
            const WORDS: &[&str] = &[
                "vpn", "wireguard", "wintun", "tap-windows", "openvpn", "amnezia", "warp", "netbird", "outline", "hiddify",
                "v2ray", "sing-box", "singbox", "nekobox", "clash", "zerotier", "tailscale", "proton", "nord",
            ];
            let tunnel = matches!(ad.IfType, IF_TYPE_PROP_VIRTUAL | IF_TYPE_TUNNEL | IF_TYPE_PPP);
            return (tunnel || WORDS.iter().any(|w| text.contains(w))).then(|| if name.is_empty() { "VPN".into() } else { name });
        }
        a = ad.Next;
    }
    None
}

/// Метка сети, к которой подключён ПК, — по MAC-адресу шлюза (сам адрес не хранится, только отпечаток). Имя Wi-Fi не
/// подходит: по кабелю его нет. None — шлюза нет или он не ответил.
pub fn network_id() -> Option<String> {
    use sha2::Digest;
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute, SendARP, MIB_IPFORWARDROW};
    let mut row: MIB_IPFORWARDROW = unsafe { std::mem::zeroed() };
    if unsafe { GetBestRoute(u32::from_ne_bytes([8, 8, 8, 8]), 0, &mut row) } != 0 || row.dwForwardNextHop == 0 {
        return None;
    }
    let mut mac = [0u8; 8];
    let mut len = 6u32;
    if unsafe { SendARP(row.dwForwardNextHop, 0, mac.as_mut_ptr() as *mut _, &mut len) } != 0 || len != 6 || mac == [0u8; 8] {
        return None;
    }
    Some(hex::encode(&sha2::Sha256::digest([b"tube-dpi:".as_slice(), &mac[..6]].concat())[..6]))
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

/// Удалить задачу планировщика; true — она была (автозапуск до 1.1).
pub fn delete_task(name: &str) -> bool {
    ok("schtasks", &["/Query", "/TN", name]) && ok("schtasks", &["/Delete", "/TN", name, "/F"])
}

/// Списки сайтов пользователя (lists\*-user.txt) в папке программы: правка без прав администратора
/// (это только имена сайтов и адреса для winws2, не аргументы и не код).
pub fn allow_users_edit(lists: &Path) {
    for name in ["list-general-user.txt", "list-exclude-user.txt", "ipset-exclude-user.txt"] {
        let file = lists.join(name);
        if file.is_file() {
            // *S-1-5-32-545 — группа «Пользователи» на любом языке Windows.
            // Чтение и запись, но не удаление (было «изменение»): удалённый список ломал бы запуск всем.
            // /grant:r заменяет прежнее разрешение группы, а не добавляет к нему.
            ok("icacls", &[&file.display().to_string(), "/grant:r", "*S-1-5-32-545:(R,W)"]);
        }
    }
}

/// Открыть ссылку (https://, tg://) программой по умолчанию с обычными правами, а не администратора, как
/// Tube DPI. Ссылка кладётся в ярлык `.url` в профиле пользователя за компьютером, и его открывает explorer.exe:
/// запуск передаётся уже работающей оболочке пользователя. Саму ссылку explorer.exe не понимает: tg://proxy?…
/// он открывал как папку (в 1.0.4 «Подключить Telegram» показывала проводник). Не вышло — запасной путь
/// через rundll32 (программа может запуститься с правами администратора).
pub fn open(target: &str) {
    let allowed = target.starts_with("https://") || target.starts_with("tg://");
    if !allowed || target.chars().any(|c| c.is_control()) {
        return;
    }
    if let Some(file) = url_file(target) {
        if Command::new(sys_exe("explorer.exe")).arg(&file).spawn().is_ok() {
            return;
        }
    }
    let _ = Command::new(sys_exe("rundll32")).args(["url.dll,FileProtocolHandler", target]).creation_flags(CREATE_NO_WINDOW).spawn();
}

/// Ярлык ссылки в папке, которую может прочитать пользователь за компьютером (на ПК в домене приложение работает
/// от имени другой учётки администратора, и её временная папка ему недоступна). Папка — в профиле пользователя,
/// а пишет туда процесс администратора: подложенная ссылка на другую папку (junction) направила бы запись и
/// удаление старых ярлыков куда угодно, поэтому папки-ссылки не принимаются, а файл создаётся только новым.
fn url_file(target: &str) -> Option<std::path::PathBuf> {
    use rand::RngCore;
    let local = desktop_user_profile()
        .map(|p| p.join("AppData").join("Local"))
        .filter(|p| p.is_dir())
        .or_else(|| std::env::var("LOCALAPPDATA").ok().map(std::path::PathBuf::from))?;
    let app = local.join("Tube DPI");
    let dir = app.join("links");
    std::fs::create_dir_all(&dir).ok()?;
    if is_reparse(&local) || is_reparse(&app) || is_reparse(&dir) {
        return None;
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
            let old = meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 60);
            if meta.is_file() && old && e.path().extension().is_some_and(|x| x == "url") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let file = dir.join(format!("open-{:016x}.url", rand::thread_rng().next_u64()));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&file).ok()?;
    use std::io::Write;
    f.write_all(format!("[InternetShortcut]\r\nURL={target}\r\n").as_bytes()).ok()?;
    Some(file)
}

/// Папка или файл — точка повторной обработки (символьная ссылка, junction).
fn is_reparse(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    std::fs::symlink_metadata(p).map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0).unwrap_or(true)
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

/// Сообщение Windows (без окна программы: WebView2 не запустился). Ждёт, пока его закроют.
pub fn message_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, m) = (wide(title), wide(text));
    unsafe { MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND) };
}

/// Открыть папку файла в проводнике и выделить сам файл.
pub fn show_in_explorer(path: &Path) {
    let p = path.display().to_string();
    if p.chars().any(|c| c.is_control() || c == '"') {
        return;
    }
    let _ = Command::new(sys_exe("explorer.exe")).raw_arg(format!("/select,\"{p}\"")).spawn();
}

/// Открыть файл программой по умолчанию от имени пользователя за компьютером (explorer.exe передаёт запуск
/// уже работающей оболочке без прав).
pub fn open_file_as_user(path: &Path) {
    let _ = Command::new(sys_exe("explorer.exe")).arg(path).spawn();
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

pub const HKEY_LOCAL_MACHINE_ROOT: isize = 0x8000_0002u32 as i32 as isize;

pub fn reg_string(root: isize, key: &str, value: &str) -> Option<String> {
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

/// Данные WebView2 версий до 1.1, работавших с правами администратора (WebView2-admin), — программа теперь
/// работает без прав, и эта папка больше не используется.
pub fn remove_admin_webview_dir() {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let dir = std::path::PathBuf::from(local).join("Tube DPI").join("WebView2-admin");
        if dir.is_dir() && !is_reparse(&dir) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Профили пользователей этого ПК (папки из HKLM\…\ProfileList, кроме системных).
fn user_profiles() -> Vec<std::path::PathBuf> {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, KEY_READ};
    let key: Vec<u16> = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList".encode_utf16().chain(std::iter::once(0)).collect();
    let mut out = Vec::new();
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE_ROOT as HKEY, key.as_ptr(), 0, KEY_READ, &mut h) != 0 {
            return out;
        }
        let mut i = 0;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(h, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
                break;
            }
            i += 1;
            let sid = String::from_utf16_lossy(&name[..len as usize]);
            // Пользователи — S-1-5-21-…; системные учётки (S-1-5-18/19/20) пропускаются.
            if !sid.starts_with("S-1-5-21-") {
                continue;
            }
            let k = format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}");
            if let Some(p) = reg_string(HKEY_LOCAL_MACHINE_ROOT, &k, "ProfileImagePath") {
                let p = std::path::PathBuf::from(p);
                if p.is_dir() {
                    out.push(p);
                }
            }
        }
        RegCloseKey(h);
    }
    out
}

/// Удаление программы (`--uninstall-service --purge`): кэш WebView2 и ярлыки ссылок у всех пользователей,
/// с `--settings` (галочка «удалить данные» в окне удаления) — ещё настройки и журнал. Папки-ссылки
/// (junction) не проходятся: remove_dir_all удаляет саму ссылку, а не то, на что она указывает.
pub fn remove_user_data(settings: bool) {
    for home in user_profiles() {
        let local = home.join("AppData").join("Local");
        for dir in [local.join("Tube DPI"), local.join("com.tube.dpi.desktop")] {
            if dir.exists() && !is_reparse(&local) {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        if settings {
            let roaming = home.join("AppData").join("Roaming");
            let dir = roaming.join("com.tube.dpi.desktop");
            if dir.exists() && !is_reparse(&roaming) {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
    // Запасная папка WebView2 во временной папке системы (если профиль был недоступен).
    if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("TubeDPI-WebView2-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

pub fn reg_set_string(root: isize, key: &str, value: &str, data: &str) -> anyhow::Result<()> {
    use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY, REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (k, v, d) = (wide(key), wide(value), wide(data));
    let r = unsafe { RegSetKeyValueW(root as HKEY, k.as_ptr(), v.as_ptr(), REG_SZ, d.as_ptr() as *const _, (d.len() * 2) as u32) };
    if r != 0 {
        anyhow::bail!("реестр: ошибка {r}");
    }
    Ok(())
}

pub fn reg_delete_value(root: isize, key: &str, value: &str) {
    use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, HKEY};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (k, v) = (wide(key), wide(value));
    unsafe { RegDeleteKeyValueW(root as HKEY, k.as_ptr(), v.as_ptr()) };
}

pub fn reg_dword(root: isize, key: &str, value: &str) -> Option<u32> {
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

/// Когда в этом сеансе Windows запустился проводник (unix, с): журнал отличает по нему сбой программы от
/// выключения ПК или выхода из учётной записи.
pub fn shell_started() -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
    unsafe {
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
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
        let ok = GetProcessTimes(process, &mut created, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(process);
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        ok.then(|| (ticks / 10_000_000).saturating_sub(11_644_473_600))
    }
}

unsafe fn shell_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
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
    let sid = process_sid(process);
    CloseHandle(process);
    sid
}

/// SID пользователя, от имени которого работает процесс.
unsafe fn process_sid(process: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    let mut token: HANDLE = std::ptr::null_mut();
    if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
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

/// Окно, через которое плагин single-instance принимает запуск второй копии (имена — как в плагине 2.x).
fn instance_window(id: &str) -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    let wide = |s: String| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (class, name) = (wide(format!("{id}-sic")), wide(format!("{id}-siw")));
    let hwnd = unsafe { FindWindowW(class.as_ptr(), name.as_ptr()) };
    (!hwnd.is_null()).then_some(hwnd)
}

/// Программа уже работает (в трее, с правами администратора — в том числе от имени другой учётки на ПК в
/// домене): попросить её показать окно и не запускать вторую копию. Без этого копия без прав сначала
/// просила права в окне UAC (на ПК в домене — пароль администратора) и только потом показывала окно.
pub fn show_running_instance(id: &str) -> bool {
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, GetWindowThreadProcessId, SendMessageTimeoutW, SMTO_NORMAL, WM_COPYDATA};
    let Some(hwnd) = instance_window(id) else { return false };
    let mut data = std::env::current_dir().unwrap_or_default().to_string_lossy().into_owned();
    for arg in std::env::args_os() {
        data.push('\0');
        data.push_str(&arg.to_string_lossy());
    }
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 {
            AllowSetForegroundWindow(pid);
        }
        // 1543 — данные через NUL, как у плагина.
        let cds = COPYDATASTRUCT { dwData: 1543, cbData: data.len() as u32, lpData: data.as_ptr() as *mut _ };
        let mut result = 0usize;
        SendMessageTimeoutW(hwnd, WM_COPYDATA, 0, &cds as *const _ as isize, SMTO_NORMAL, 3000, &mut result) != 0
    }
}

/// Копия с правами администратора принимает сообщение о повторном запуске и от копии без прав: иначе Windows
/// (UIPI) отбрасывает WM_COPYDATA от процесса с меньшими правами. Окно — только своего процесса.
pub fn accept_instance_messages(id: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{ChangeWindowMessageFilterEx, GetWindowThreadProcessId, MSGFLT_ALLOW, WM_COPYDATA};
    let Some(hwnd) = instance_window(id) else { return };
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == std::process::id() {
            ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, std::ptr::null_mut());
        }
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

/// Значки окна (заголовок, панель задач, Alt+Tab) — готовым рисунком нужного размера из ресурсов программы. Tauri
/// отдаёт Windows один большой, и та ужимает его грубо: края получаются рваными. Звать и при смене масштаба экрана.
pub fn set_window_icons(hwnd: isize, scale: f64) {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, WM_SETICON};
    // Номер значка программы, который ставит tauri-build.
    const APP_ICON: usize = 32512;
    for (kind, size) in [(ICON_SMALL, 16.0), (ICON_BIG, 32.0)] {
        let px = (size * scale).round() as i32;
        unsafe {
            let icon = LoadImageW(GetModuleHandleW(std::ptr::null()), APP_ICON as *const u16, IMAGE_ICON, px, px, 0);
            if !icon.is_null() {
                // Прежний значок не уничтожается: он мог достаться окну от Tauri.
                SendMessageW(hwnd as _, WM_SETICON, kind as usize, icon as isize);
            }
        }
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
pub fn kill_in_dir(dir: &Path, except: &Path) -> (usize, Vec<u32>) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let norm = |p: &Path| p.to_string_lossy().to_lowercase().trim_start_matches(r"\\?\").to_string().trim_end_matches('\\').to_string() + "\\";
    let (dir, except) = (norm(dir), norm(except));
    if dir.len() < 4 {
        return (0, Vec::new());
    }
    let me = std::process::id();
    let mut pids = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return (0, Vec::new());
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
    let mut sessions = Vec::new();
    for pid in pids.into_iter().filter(|p| *p != me && *p > 4) {
        let Some(path) = process_path(pid) else { continue };
        let path = path.to_lowercase();
        let path = path.trim_start_matches(r"\\?\");
        if path.starts_with(&dir) && !path.starts_with(&except) {
            if path.ends_with(r"\tubedpi.exe") {
                let mut session = 0u32;
                if unsafe { windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(pid, &mut session) } != 0 && session != 0 && !sessions.contains(&session) {
                    sessions.push(session);
                }
            }
            kill_process(pid);
            wait_process(pid, 3_000);
            n += 1;
        }
    }
    (n, sessions)
}

/// Запустить программу в сеансе пользователя от его имени (без прав администратора) — из службы или
/// помощника обновления, которые работают от имени системы.
pub fn launch_in_session(session: u32, exe: &Path, args: &str) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows_sys::Win32::System::RemoteDesktop::WTSQueryUserToken;
    use windows_sys::Win32::System::Threading::{CreateProcessAsUserW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if WTSQueryUserToken(session, &mut token) == 0 {
            return false;
        }
        let mut env: *mut std::ffi::c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env, token, 0) != 0;
        let exe_s = exe.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let app = wide(&exe_s);
        let mut cmd = wide(&format!("\"{exe_s}\" {args}"));
        let dir = exe.parent().map(|d| wide(d.to_string_lossy().trim_start_matches(r"\\?\"))).unwrap_or_else(|| wide("C:\\"));
        let mut desktop = wide("winsta0\\default");
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessAsUserW(
            token,
            app.as_ptr(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            if has_env { CREATE_UNICODE_ENVIRONMENT } else { 0 },
            if has_env { env } else { std::ptr::null() },
            dir.as_ptr(),
            &si,
            &mut pi,
        ) != 0;
        if has_env {
            DestroyEnvironmentBlock(env);
        }
        if ok {
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
        CloseHandle(token);
        ok
    }
}

/// Запустить себя с правами администратора (окно UAC) и дождаться конца: установка службы при первом запуске.
pub fn run_elevated_wait(args: &str) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let Ok(exe) = std::env::current_exe() else { return false };
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (verb, file, params) = (wide("runas"), wide(&exe.display().to_string()), wide(args));
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = 0;
        if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
            return false;
        }
        WaitForSingleObject(info.hProcess, 120_000);
        let mut code = 1u32;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        code == 0
    }
}

/// Выгрузить драйвер WinDivert, чтобы установщик мог заменить WinDivert64.sys (занят, пока драйвер загружен).
pub fn stop_windivert() {
    ok("sc", &["stop", "WinDivert"]);
}

/// Драйвер WinDivert загружен, а файла драйвера по его пути нет — остановить (только такой: работающий
/// WinDivert другой программы не трогаем). true — был такой и остановлен.
pub fn stop_orphan_windivert() -> bool {
    if !service_running("WinDivert") {
        return false;
    }
    let key = r"SYSTEM\CurrentControlSet\Services\WinDivert";
    let Some(image) = reg_string(HKEY_LOCAL_MACHINE_ROOT, key, "ImagePath") else { return false };
    let path = image.trim().trim_matches('"').trim_start_matches(r"\??\").to_string();
    if path.is_empty() || Path::new(&path).exists() {
        return false;
    }
    stop_windivert();
    true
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
pub fn reset_connections(video_hosts: &[Option<&str>]) -> usize {
    use std::collections::HashSet;
    use std::net::{IpAddr, ToSocketAddrs};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, SetTcpEntry, MIB_TCPROW_LH, MIB_TCPROW_LH_0, MIB_TCPROW_OWNER_PID, MIB_TCP_STATE_DELETE_TCB,
        MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_SYN_SENT, TCP_TABLE_OWNER_PID_ALL,
    };
    const AF_INET: u32 = 2;

    let mut ips: HashSet<u32> = HashSet::new();
    for host in RESET_HOSTS.iter().copied().chain(video_hosts.iter().flatten().copied()) {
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
    // Буфер из u32: строки таблицы выровнены по 4 байта (из Vec<u8> выравнивание не гарантировано).
    let mut buf = vec![0u32; (size as usize + 4096) / 4 + 1];
    size = (buf.len() * 4) as u32;
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr() as *mut _, &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) } != 0 {
        return 0;
    }
    let row = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let count = (buf[0] as usize).min((buf.len() * 4 - 4) / row);
    let rows = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(1) as *const MIB_TCPROW_OWNER_PID, count) };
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

#[cfg(test)]
mod tests {

    #[test]
    fn network_id_is_stable() {
        assert_eq!(super::network_id(), super::network_id());
    }

    /// Живая проверка на этом ПК: cargo test --lib route_and_games -- --ignored --nocapture
    #[test]
    #[ignore]
    fn route_and_games() {
        println!("vpn={:?} anticheat={:?}", super::vpn_route(), super::anticheat());
        println!("conflicts={:?} winmgmt={}", super::conflicts(None).iter().map(|c| c.name.clone()).collect::<Vec<_>>(), super::service_running("Winmgmt"));
        assert!(super::process_names().iter().any(|n| n == "explorer.exe" || n == "svchost.exe"));
    }
}
