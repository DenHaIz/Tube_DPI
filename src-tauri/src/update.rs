//! Обновления из релизов DenHaIz/Tube_DPI: проверка (API GitHub, при сбое — редирект страницы релиза)
//! и установка: установщик скачивается в папку программы (Program Files — писать туда может только
//! администратор, поэтому подменить файл до запуска нельзя), сверяется с SHA-256 из API (поле digest),
//! ставится тихо (`/S`) и снова запускает приложение. Без контрольной суммы и в портативной версии — только
//! ссылка на релиз.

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

/// Папка для скачанного установщика: рядом с программой (только для установленной версии).
fn update_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("update")))
}

/// Убрать установщик, оставшийся от прошлого обновления.
pub fn cleanup() {
    if let Some(d) = update_dir() {
        let _ = std::fs::remove_dir_all(d);
    }
}

const MAX_SETUP: usize = 200 * 1024 * 1024;

/// Скачивает установщик и сверяет SHA-256 (без неё не ставит). Возвращает путь к файлу.
pub async fn download(info: &UpdateInfo, progress: impl Fn(u64, u64)) -> anyhow::Result<PathBuf> {
    let want = info.sha256.clone().ok_or_else(|| anyhow::anyhow!("GitHub не сообщил контрольную сумму"))?;
    if !tag_ok(&info.version) {
        anyhow::bail!("непонятная версия");
    }
    let url = info.setup_url.clone().ok_or_else(|| anyhow::anyhow!("в релизе нет установщика"))?;
    let resp = client(600)?.get(&url).send().await?.error_for_status()?;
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
    if data.len() < 512 * 1024 || !data.starts_with(b"MZ") {
        anyhow::bail!("скачан не установщик ({} Б)", data.len());
    }
    if hex::encode(Sha256::digest(&data)) != want {
        anyhow::bail!("контрольная сумма установщика не совпала");
    }
    let dir = update_dir().ok_or_else(|| anyhow::anyhow!("нет папки программы"))?;
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(format!("TubeDPI-{}-setup.exe", info.version));
    tokio::fs::write(&path, &data).await?;
    Ok(path)
}

/// Тихая установка поверх и повторный запуск. Приложение после вызова должно завершиться:
/// установщик ждёт, пока освободится exe.
pub fn run_installer(setup: &Path) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    // cmd ждёт ~2 с (приложение успевает закрыться), ставит тихо и запускает новую версию.
    // Не timeout: без консоли он сразу выходит с ошибкой «перенаправление ввода не поддерживается».
    let script = format!("ping -n 3 127.0.0.1 >nul & \"{}\" /S & start \"\" \"{}\"", setup.display(), exe.display());
    std::process::Command::new("cmd").args(["/C", &script]).creation_flags(0x0800_0000).spawn()?;
    Ok(())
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
