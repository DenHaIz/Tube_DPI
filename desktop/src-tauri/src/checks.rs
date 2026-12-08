//! Проверки доступности, как в Android-версии (core-strategy): ответ должен прийти целиком
//! и быть не меньше порога — замедление ТСПУ обрывает ответ после первых ~16 КБ.
//! Весь трафик идёт через WinDivert, поэтому проверки видят тот же обход, что и браузер.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    pub id: &'static str,
    pub title: &'static str,
    pub ok: bool,
    pub ms: u64,
    pub bytes: usize,
    pub error: Option<String>,
}

struct Probe {
    id: &'static str,
    title: &'static str,
    url: String,
    min_bytes: usize,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(UA)
        .timeout(TIMEOUT)
        .connect_timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()
        .expect("http client")
}

async fn probe(c: &reqwest::Client, p: &Probe) -> CheckResult {
    let start = Instant::now();
    let mut res = CheckResult { id: p.id, title: p.title, ok: false, ms: 0, bytes: 0, error: None };
    let outcome: anyhow::Result<()> = async {
        let resp = c.get(&p.url).send().await?;
        let status = resp.status();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            res.bytes += chunk?.len();
            if res.bytes >= 256 * 1024 {
                break;
            }
        }
        if status.is_server_error() {
            anyhow::bail!("HTTP {status}");
        }
        if res.bytes < p.min_bytes {
            anyhow::bail!("ответ {} Б из {}", res.bytes, p.min_bytes);
        }
        Ok(())
    }
    .await;
    res.ms = start.elapsed().as_millis() as u64;
    match outcome {
        Ok(()) => res.ok = true,
        Err(e) => res.error = Some(short_error(&e)),
    }
    res
}

fn short_error(e: &anyhow::Error) -> String {
    if let Some(r) = e.downcast_ref::<reqwest::Error>() {
        if r.is_timeout() {
            return "нет ответа".into();
        }
        if r.is_connect() {
            return "нет соединения".into();
        }
        if r.is_body() || r.is_decode() {
            return "ответ оборвался".into();
        }
    }
    let s = e.to_string();
    s.chars().take(80).collect()
}

fn probes(video_host: Option<&str>) -> Vec<Probe> {
    vec![
        Probe { id: "youtube", title: "YouTube", url: "https://www.youtube.com/".into(), min_bytes: 48 * 1024 },
        Probe {
            id: "thumbs",
            title: "Превью",
            url: "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg".into(),
            min_bytes: 8 * 1024,
        },
        match video_host {
            Some(h) => Probe { id: "video", title: "Видео", url: format!("https://{h}/generate_204"), min_bytes: 0 },
            None => Probe {
                id: "video",
                title: "Видео",
                url: "https://redirector.googlevideo.com/report_mapping?di=no".into(),
                min_bytes: 12,
            },
        },
        Probe { id: "discord", title: "Discord", url: "https://discord.com/".into(), min_bytes: 8 * 1024 },
    ]
}

/// Все проверки параллельно.
pub async fn run(video_host: Option<&str>) -> Vec<CheckResult> {
    let c = client();
    let list = probes(video_host);
    futures_util::future::join_all(list.iter().map(|p| probe(&c, p))).await
}

/// Есть ли интернет вообще (сайты, которые не блокируются).
pub async fn online() -> bool {
    let c = client();
    let list = [
        Probe { id: "ya", title: "ya.ru", url: "https://ya.ru/".into(), min_bytes: 0 },
        Probe { id: "gstatic", title: "gstatic", url: "https://www.gstatic.com/generate_204".into(), min_bytes: 0 },
    ];
    futures_util::future::join_all(list.iter().map(|p| probe(&c, p))).await.iter().any(|r| r.ok)
}

/// Настоящий видеоузел сети (rrN---sn-….googlevideo.com) — из страницы просмотра.
pub async fn discover_video_host() -> Option<String> {
    let c = client();
    let text = c.get("https://www.youtube.com/watch?v=jNQXAC9IVRw").send().await.ok()?.text().await.ok()?;
    let re = regex::Regex::new(r"rr\d+---sn-[a-z0-9-]+\.googlevideo\.com").ok()?;
    re.find(&text).map(|m| m.as_str().to_string())
}

/// Итоговая оценка стратегии: сколько проверок прошло и суммарное время.
pub fn score(results: &[CheckResult]) -> (usize, u64) {
    (results.iter().filter(|r| r.ok).count(), results.iter().map(|r| r.ms).sum())
}
