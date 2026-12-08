//! Проверка новой версии в релизах DenHaIz/Tube_DPI (API GitHub, при сбое — редирект страницы релиза).

use std::time::Duration;

use serde::Serialize;

const REPO: &str = "DenHaIz/Tube_DPI";

#[derive(Clone, Debug, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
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

async fn latest_tag() -> anyhow::Result<String> {
    let c = reqwest::Client::builder()
        .user_agent("TubeDPI")
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    if let Ok(r) = c.get(format!("https://api.github.com/repos/{REPO}/releases/latest")).send().await {
        if r.status().is_success() {
            let v: serde_json::Value = r.json().await?;
            if let Some(tag) = v["tag_name"].as_str() {
                return Ok(tag.to_string());
            }
        }
    }
    // Лимит API исчерпан — github.com отвечает редиректом на /releases/tag/<тег>.
    let r = c.get(format!("https://github.com/{REPO}/releases/latest")).send().await?;
    let loc = r.headers().get("location").and_then(|h| h.to_str().ok()).unwrap_or_default();
    loc.rsplit('/').next().filter(|t| !t.is_empty() && *t != "latest").map(str::to_string).ok_or_else(|| anyhow::anyhow!("нет релиза"))
}

pub async fn check(current: &str) -> anyhow::Result<Option<UpdateInfo>> {
    let tag = latest_tag().await?;
    Ok(newer(&tag, current).then(|| UpdateInfo {
        version: tag.trim_start_matches('v').to_string(),
        url: format!("https://github.com/{REPO}/releases/tag/{tag}"),
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::newer("v0.6.1", "0.6.0"));
        assert!(super::newer("0.7", "0.6.9"));
        assert!(!super::newer("v0.6", "0.6.0"));
        assert!(!super::newer("v0.5", "0.6.0"));
    }
}
