//! Обновления из релизов DenHaIz/Tube_DPI: проверка (API GitHub, при сбое — редирект страницы релиза)
//! и установка: установщик скачивается в папку программы (Program Files — писать туда может только
//! администратор, поэтому подменить файл до запуска нельзя), сверяется с SHA-256 из API (поле digest),
//! ставится тихо (`/S`) помощником — копией exe, которая дожидается закрытия приложения, останавливает
//! winws2 и WinDivert и запускает новую версию. Качается с GitHub, при сбое — с зеркал GitHub. Без контрольной
//! суммы и в портативной версии — только ссылка на релиз.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};

const REPO: &str = "DenHaIz/Tube_DPI";

#[derive(Clone, Debug, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    /// Прямая ссылка на установщик (`TubeDPI-X.Y.Z-setup.exe`), если она есть в релизе.
    #[serde(skip)]
    pub setup_url: Option<String>,
    /// SHA-256 установщика из API GitHub (hex), если API его отдал.
    #[serde(skip)]
    pub sha256: Option<String>,
}

fn parse(v: &str) -> Vec<u32> {
    v.trim_start_matches('v').split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

pub fn newer(candidate: &str, current: &str) -> bool {
    let (a, b) = (parse(candidate), parse(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

fn client(timeout: u64) -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent("TubeDPI")
        .timeout(Duration::from_secs(timeout))
        .connect_timeout(Duration::from_secs(10))
        .build()?)
}

struct Latest {
    tag: String,
    setup_url: Option<String>,
    sha256: Option<String>,
}

async fn latest() -> anyhow::Result<Latest> {
    let c = client(15)?;
    if let Ok(r) = c.get(format!("https://api.github.com/repos/{REPO}/releases/latest")).send().await {
        if r.status().is_success() {
            let v: serde_json::Value = r.json().await?;
            if let Some(tag) = v["tag_name"].as_str() {
                let setup = v["assets"].as_array().and_then(|a| {
                    a.iter().find(|x| x["name"].as_str().is_some_and(|n| n.ends_with("-setup.exe")))
                });
                return Ok(Latest {
                    tag: tag.to_string(),
                    setup_url: setup.and_then(|s| s["browser_download_url"].as_str()).map(str::to_string),
                    sha256: setup
                        .and_then(|s| s["digest"].as_str())
                        .and_then(|d| d.strip_prefix("sha256:"))
                        .map(str::to_lowercase),
                });
            }
        }
    }
    // Лимит API исчерпан — github.com отвечает редиректом на /releases/tag/<тег>.
    let nr = reqwest::Client::builder().user_agent("TubeDPI").timeout(Duration::from_secs(10)).redirect(reqwest::redirect::Policy::none()).build()?;
    let r = nr.get(format!("https://github.com/{REPO}/releases/latest")).send().await?;
    let loc = r.headers().get("location").and_then(|h| h.to_str().ok()).unwrap_or_default();
    let tag = loc.rsplit('/').next().filter(|t| !t.is_empty() && *t != "latest").map(str::to_string).ok_or_else(|| anyhow::anyhow!("нет релиза"))?;
    let ver = tag.trim_start_matches('v').to_string();
    Ok(Latest {
        setup_url: Some(format!("https://github.com/{REPO}/releases/download/{tag}/TubeDPI-{ver}-setup.exe")),
        tag,
        sha256: None,
    })
}

/// Тег релиза — только версия (v1.2.3): он попадает в путь к файлу и в команду установки.
fn tag_ok(tag: &str) -> bool {
    let v = tag.strip_prefix('v').unwrap_or(tag);
    !v.is_empty() && v.len() <= 20 && v.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

pub async fn check(current: &str) -> anyhow::Result<Option<UpdateInfo>> {
    let l = latest().await?;
    if !tag_ok(&l.tag) {
        anyhow::bail!("непонятный тег релиза");
    }
    Ok(newer(&l.tag, current).then(|| UpdateInfo {
        version: l.tag.trim_start_matches('v').to_string(),
        url: format!("https://github.com/{REPO}/releases/tag/{}", l.tag),
        setup_url: l.setup_url,
        sha256: l.sha256,
    }))
}

/// Установлено ли приложение установщиком (рядом с exe есть uninstall.exe) — тогда обновляется само.
pub fn installed() -> bool {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("uninstall.exe").exists())).unwrap_or(false)
}

/// Папка для скачанного установщика и помощника: рядом с программой (только для установленной версии).
fn update_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("update")))
}

/// Итог прошлого обновления: какую версию ставили, встала ли она (версия этого exe не ниже) и журнал помощника.
pub struct LastUpdate {
    pub version: String,
    pub failed: bool,
    pub log: String,
}

pub fn last_update(current: &str) -> Option<LastUpdate> {
    if !installed() {
        return None;
    }
    let dir = update_dir()?;
    let version = std::fs::read_to_string(dir.join("expected.txt")).ok()?.trim().to_string();
    if !tag_ok(&version) {
        return None;
    }
    let log = std::fs::read_to_string(dir.join("update.log")).unwrap_or_default();
    Some(LastUpdate { failed: newer(&version, current), version, log })
}

/// Файлы, которые обновление кладёт в папку update; удаляются только они (и пустая папка).
const UPDATE_FILES: [&str; 4] = ["TubeDPI-updater.exe", "expected.txt", "update.log", "result.txt"];

pub fn cleanup() {
    if !installed() {
        return;
    }
    let Some(dir) = update_dir() else { return };
    let Ok(list) = std::fs::read_dir(&dir) else { return };
    for e in list.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let setup = name.starts_with("TubeDPI-") && name.ends_with("-setup.exe");
        if setup || UPDATE_FILES.contains(&name.as_str()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let _ = std::fs::remove_dir(&dir);
}

const MAX_SETUP: usize = 200 * 1024 * 1024;

/// Откуда качать установщик: GitHub, затем зеркала GitHub (если он недоступен или очень медленный).
/// Зеркалу не нужно доверять: файл сверяется с SHA-256, полученной от самого api.github.com.
fn sources(url: &str) -> Vec<String> {
    let mut v = vec![url.to_string()];
    for m in ["https://ghfast.top/", "https://gh-proxy.com/", "https://ghproxy.net/"] {
        v.push(format!("{m}{url}"));
    }
    v
}

async fn fetch(url: &str, progress: &impl Fn(u64, u64)) -> anyhow::Result<Vec<u8>> {
    let c = reqwest::Client::builder()
        .user_agent("TubeDPI")
        .connect_timeout(Duration::from_secs(10))
        // Ни байта за 20 с — источник считается неработающим, берётся следующий.
        .read_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(900))
        .build()?;
    let resp = c.get(url).send().await?.error_for_status()?;
    let total = resp.content_length().unwrap_or(0);
    let mut stream = resp.bytes_stream();
    let mut data = Vec::with_capacity((total as usize).min(MAX_SETUP));
    while let Some(chunk) = stream.next().await {
        data.extend_from_slice(&chunk?);
        if data.len() > MAX_SETUP {
            anyhow::bail!("установщик слишком большой");
        }
        progress(data.len() as u64, total);
    }
    Ok(data)
}

/// Скачивает установщик (GitHub или зеркало) и сверяет SHA-256 (без неё не ставит). Возвращает путь к файлу.
pub async fn download(info: &UpdateInfo, progress: impl Fn(u64, u64)) -> anyhow::Result<PathBuf> {
    let dir = update_dir().ok_or_else(|| anyhow::anyhow!("нет папки программы"))?;
    download_to(info, &dir, progress).await
}

/// Скачать установщик в `dir` и сверить с SHA-256 из API GitHub.
pub async fn download_to(info: &UpdateInfo, dir: &Path, progress: impl Fn(u64, u64)) -> anyhow::Result<PathBuf> {
    let want = info.sha256.clone().ok_or_else(|| anyhow::anyhow!("GitHub не сообщил контрольную сумму"))?;
    if !tag_ok(&info.version) {
        anyhow::bail!("непонятная версия");
    }
    let url = info.setup_url.clone().ok_or_else(|| anyhow::anyhow!("в релизе нет установщика"))?;
    let mut last = anyhow::anyhow!("не удалось скачать");
    let mut data = None;
    for src in sources(&url) {
        match fetch(&src, &progress).await {
            Ok(d) if d.len() >= 512 * 1024 && d.starts_with(b"MZ") && hex::encode(Sha256::digest(&d)) == want => {
                data = Some(d);
                break;
            }
            Ok(d) => last = anyhow::anyhow!("файл не совпал с релизом ({} Б)", d.len()),
            Err(e) => last = e,
        }
    }
    let data = data.ok_or(last)?;
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join(format!("TubeDPI-{}-setup.exe", info.version));
    tokio::fs::write(&path, &data).await?;
    Ok(path)
}

/// Запускает помощника обновления — копию exe из папки update с `--apply-update`: он ждёт, пока
/// приложение закроется, останавливает winws2 и драйвер WinDivert, ставит новую версию тихо и запускает её.
/// Приложение после вызова должно сразу завершиться.
pub fn run_installer(setup: &Path, version: &str, minimized: bool) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    let dir = setup.parent().ok_or_else(|| anyhow::anyhow!("нет папки update"))?;
    let helper = dir.join("TubeDPI-updater.exe");
    std::fs::copy(&exe, &helper)?;
    for f in ["result.txt", "update.log"] {
        let _ = std::fs::remove_file(dir.join(f));
    }
    // Какую версию ставим: новая проверит при запуске, что встала именно она.
    std::fs::write(dir.join("expected.txt"), version)?;
    let mut cmd = std::process::Command::new(&helper);
    cmd.arg("--apply-update").arg(setup).arg(std::process::id().to_string()).arg(&exe).arg(if minimized { "min" } else { "show" }).current_dir(dir);
    // Без окна, отдельно от приложения; вне задания планировщика (иначе помощник мог бы закрыться вместе с ним).
    const NO_WINDOW_DETACHED: u32 = 0x0800_0000 | 0x0000_0008;
    const BREAKAWAY: u32 = 0x0100_0000;
    if cmd.creation_flags(NO_WINDOW_DETACHED | BREAKAWAY).spawn().is_err() {
        cmd.creation_flags(NO_WINDOW_DETACHED).spawn()?;
    }
    Ok(())
}

// ---------- Обновление без службы (портативная версия, служба не отвечает) ----------

/// Папка пользователя для установщика и помощника, когда писать в папку программы нельзя.
pub fn user_update_dir() -> PathBuf {
    std::env::temp_dir().join("TubeDPI-update")
}

/// Убрать папку прошлого такого обновления.
pub fn cleanup_user() {
    let dir = user_update_dir();
    if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Помощник (копия exe рядом с установщиком, `--user-update`): ждёт закрытия программы, просит права
/// (одно окно UAC), ставит обновление тихо и запускает установленную версию; отказались или не встало —
/// снова прежнюю. Программа после вызова должна сразу завершиться.
pub fn run_user_installer(setup: &Path, sha256: &str, minimized: bool) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    let dir = setup.parent().ok_or_else(|| anyhow::anyhow!("нет папки обновления"))?;
    let helper = dir.join("TubeDPI-updater.exe");
    std::fs::copy(&exe, &helper)?;
    let mut cmd = std::process::Command::new(&helper);
    cmd.arg("--user-update")
        .arg(setup)
        .arg(sha256)
        .arg(std::process::id().to_string())
        .arg(&exe)
        .arg(if minimized { "min" } else { "show" })
        .current_dir(dir);
    const NO_WINDOW_DETACHED: u32 = 0x0800_0000 | 0x0000_0008;
    const BREAKAWAY: u32 = 0x0100_0000;
    if cmd.creation_flags(NO_WINDOW_DETACHED | BREAKAWAY).spawn().is_err() {
        cmd.creation_flags(NO_WINDOW_DETACHED).spawn()?;
    }
    Ok(())
}

/// Папка установленной версии.
pub fn installed_dir() -> Option<PathBuf> {
    installed_exe()?.parent().map(Path::to_path_buf)
}

/// Где стоит установленная версия (после установки) — по записи в «Программах и компонентах».
fn installed_exe() -> Option<PathBuf> {
    let key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Tube DPI";
    let dir = crate::system::reg_string(crate::system::HKEY_LOCAL_MACHINE_ROOT, key, "InstallLocation")?;
    let exe = PathBuf::from(dir.trim().trim_matches('"')).join("TubeDPI.exe");
    exe.is_file().then_some(exe)
}

/// Установщик с правами (окно UAC), тихо, с ожиданием; None — отказались в окне UAC или он не запустился.
fn run_setup_elevated(setup: &Path) -> Option<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (verb, file, params) = (wide("runas"), wide(&setup.display().to_string()), wide("/S"));
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
            return None;
        }
        WaitForSingleObject(info.hProcess, 10 * 60 * 1000);
        let mut code = u32::MAX;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        Some(code)
    }
}

/// Режим помощника `--user-update <setup> <sha256> <pid> <exe> <min|show>`.
pub fn apply_user(args: &[String]) {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    let (Some(setup), Some(want), Some(pid), Some(exe)) =
        (args.first(), args.get(1), args.get(2).and_then(|p| p.parse::<u32>().ok()), args.get(3))
    else {
        return;
    };
    let minimized = args.get(4).is_some_and(|a| a == "min");
    let (setup, exe) = (PathBuf::from(setup), PathBuf::from(exe));
    let dir = setup.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut log = Vec::new();
    if !crate::system::wait_process(pid, 15_000) {
        crate::system::kill_process(pid);
        crate::system::wait_process(pid, 5_000);
    }
    // Установщик открыт без права записи и удаления для других до конца установки: сверенный файл
    // нельзя подменить между проверкой и запуском.
    const FILE_SHARE_READ: u32 = 1;
    let mut target = exe.clone();
    match std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&setup) {
        Ok(mut f) => {
            let mut data = Vec::new();
            let same = f.read_to_end(&mut data).is_ok() && hex::encode(Sha256::digest(&data)).eq_ignore_ascii_case(want);
            if !same {
                log.push("установщик не совпал с релизом".to_string());
            } else {
                match run_setup_elevated(&setup) {
                    None => log.push("установка отменена в окне UAC".to_string()),
                    Some(0) => match installed_exe() {
                        Some(new) => {
                            log.push(format!("установлено: {}", new.display()));
                            target = new;
                        }
                        None => log.push("установлено, но папка программы не найдена".to_string()),
                    },
                    Some(code) => log.push(format!("установщик завершился с кодом {code}")),
                }
            }
            drop(f);
        }
        Err(e) => log.push(format!("установщик не открылся: {e}")),
    }
    let _ = std::fs::write(dir.join("update.log"), log.join("\n"));
    // Новая версия работает через службу — запускать, когда служба уже отвечает (иначе программа решила бы,
    // что службы нет, и попросила права ещё раз).
    if target != exe {
        for _ in 0..60 {
            if crate::service::connect() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let mut cmd = std::process::Command::new(&target);
    if let Some(d) = target.parent() {
        cmd.current_dir(d);
    }
    if minimized {
        cmd.arg("--minimized");
    }
    let _ = cmd.spawn();
}

fn file_hash(p: &Path) -> Option<String> {
    std::fs::read(p).ok().map(|d| hex::encode(Sha256::digest(&d)))
}

/// Установщик с ограничением по времени: зависший `/S` не должен оставить пользователя без программы.
fn run_setup(setup: &Path, app_dir: &Path) -> i32 {
    use std::os::windows::process::CommandExt;
    // /D= — папка установки, всегда последним аргументом и без кавычек (так требует NSIS).
    let mut cmd = std::process::Command::new(setup);
    cmd.arg("/S").raw_arg(format!("/D={}", app_dir.display()));
    let Ok(mut child) = cmd.spawn() else { return -2 };
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.code().unwrap_or(-1),
            Ok(None) if start.elapsed() < Duration::from_secs(300) => std::thread::sleep(Duration::from_millis(500)),
            _ => {
                let _ = child.kill();
                return -3;
            }
        }
    }
}

/// Режим помощника (`TubeDPI-updater.exe --apply-update <setup> <pid> <exe>`): без окна и без Tauri.
pub fn apply(args: &[String]) {
    let (Some(setup), Some(pid), Some(exe)) = (args.first(), args.get(1).and_then(|p| p.parse::<u32>().ok()), args.get(2)) else {
        return;
    };
    let minimized = args.get(3).is_some_and(|a| a == "min");
    let setup = PathBuf::from(setup);
    let exe = PathBuf::from(exe);
    let dir = setup.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut log = Vec::new();
    // 0. Обновление ставит служба: остановить её (pid — её процесс), она держит exe и драйвер.
    let service = crate::service::installed();
    if service {
        crate::service::stop();
    }
    // 1. Дождаться выхода приложения (до 15 с), затем завершить принудительно.
    if !crate::system::wait_process(pid, 15_000) {
        log.push("приложение не закрылось — завершаю".to_string());
        crate::system::kill_process(pid);
        crate::system::wait_process(pid, 5_000);
    }
    let app_dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    let before = file_hash(&exe);
    let mut ok = false;
    // Сеансы пользователей, где была открыта программа: после установки она запускается там снова.
    let mut sessions: Vec<u32> = Vec::new();
    for attempt in 1..=2 {
        // 2. Всё, что держит файлы программы: оставшиеся TubeDPI.exe и winws2.exe из её папки, драйвер WinDivert.
        let (killed, s) = crate::system::kill_in_dir(&app_dir, &dir);
        if killed > 0 {
            log.push(format!("завершено процессов: {killed}"));
        }
        for x in s {
            if !sessions.contains(&x) {
                sessions.push(x);
            }
        }
        crate::system::stop_windivert();
        std::thread::sleep(Duration::from_millis(800));
        // 3. Тихая установка поверх.
        let code = run_setup(&setup, &app_dir);
        // Код 0 ещё не значит, что exe заменён: сверяется сам файл.
        let replaced = code == 0 && file_hash(&exe).is_some_and(|h| Some(&h) != before.as_ref());
        log.push(format!("установщик, попытка {attempt}: код {code}, exe {}", if replaced { "заменён" } else { "прежний" }));
        if replaced {
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    if !ok {
        log.push("обновление не установилось".to_string());
    }
    let _ = std::fs::write(dir.join("update.log"), log.join("\n"));
    // 4. Запустить программу (новую или, если не вышло, прежнюю) — в трей, если окно было закрыто.
    //    Помощник службы работает от имени системы: программа запускается в сеансах пользователей от их имени.
    let flag = if minimized { "--minimized" } else { "" };
    if service {
        // Служба нужна в любом случае: новая её запускает сама, но после неудачной установки её никто не поднял бы.
        crate::service::start_if_stopped();
        // Помощник службы работает от имени системы: программу — только в сеансах пользователей и от их имени.
        // Свою копию от имени системы не запускать (у неё свои настройки — она выключила бы обход всем).
        for s in &sessions {
            crate::system::launch_in_session(*s, &exe, flag);
        }
        return;
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.current_dir(&app_dir);
    if minimized {
        cmd.arg("--minimized");
    }
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::newer("v0.6.1", "0.6.0"));
        assert!(super::newer("0.7", "0.6.9"));
        assert!(!super::newer("v0.6", "0.6.0"));
        assert!(!super::newer("v0.5", "0.6.0"));
        assert!(super::newer("v0.6.3", "0.6.2"));
        assert!(super::newer("v1.0", "0.6.2"));
        assert!(super::tag_ok("v1.0.0") && super::tag_ok("1.2"));
        assert!(!super::tag_ok("v1.0\" & calc") && !super::tag_ok("v1..0") && !super::tag_ok("latest"));
    }
}
