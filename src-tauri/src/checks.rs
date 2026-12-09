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
            // Порог пройден с запасом — дальше не читать (сторож проверяет каждые несколько минут).
            if res.bytes >= p.min_bytes.max(16 * 1024) + 16 * 1024 {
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
    ]
}

/// Все проверки параллельно: YouTube, превью, видео и Discord.
pub async fn run(video_host: Option<&str>) -> Vec<CheckResult> {
    let c = client();
    let list = probes(video_host);
    let (mut res, discord) =
        futures_util::future::join(futures_util::future::join_all(list.iter().map(|p| probe(&c, p))), discord(&c)).await;
    res.push(discord);
    res
}

const DISCORD_GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json";

/// Discord: сайт мало что говорит — приложение входит и держит связь через шлюз gateway.discord.gg
/// (WebSocket). Проверка открывает шлюз как клиент Discord, ждёт приветствие (op 10), шлёт пульс (op 1)
/// и ждёт подтверждения (op 11). Вместе с ней — API discord.com (без него не грузятся серверы и сообщения).
/// Время в карточке — ответ API discord.com, как у остальных карточек: пульс шлюза (он в США, ~150 мс из России)
/// с пингом в самом Discord (до ближайшего голосового сервера) не сравнить.
async fn discord(c: &reqwest::Client) -> CheckResult {
    let mut res = CheckResult { id: "discord", title: "Discord", ok: false, ms: 0, bytes: 0, error: None };
    let api = Probe { id: "discord", title: "Discord", url: "https://discord.com/api/v10/gateway".into(), min_bytes: 16 };
    let (gw, api) = futures_util::future::join(tokio::time::timeout(TIMEOUT, gateway_ping()), probe(c, &api)).await;
    match gw {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            res.error = Some(format!("вход в Discord: {}", short_ws_error(&e)));
            return res;
        }
        Err(_) => {
            res.error = Some("вход в Discord: нет ответа".into());
            return res;
        }
    }
    if !api.ok {
        res.error = Some(format!("API Discord: {}", api.error.unwrap_or_default()));
        return res;
    }
    res.bytes = api.bytes;
    res.ms = api.ms;
    res.ok = true;
    res
}

async fn gateway_ping() -> anyhow::Result<u64> {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let (mut ws, _) = tokio_tungstenite::connect_async(DISCORD_GATEWAY).await?;
    // Приветствие шлюза.
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) if t.contains("\"op\":10") => break,
            Some(Ok(Message::Close(_))) | None => anyhow::bail!("шлюз закрыл соединение"),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    }
    let start = Instant::now();
    ws.send(Message::Text(r#"{"op":1,"d":null}"#.into())).await?;
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) if t.contains("\"op\":11") => break,
            Some(Ok(Message::Close(_))) | None => anyhow::bail!("шлюз закрыл соединение"),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    }
    let ms = start.elapsed().as_millis() as u64;
    let _ = ws.close(None).await;
    Ok(ms.max(1))
}

fn short_ws_error(e: &anyhow::Error) -> String {
    use tokio_tungstenite::tungstenite::Error as W;
    match e.downcast_ref::<W>() {
        Some(W::Io(io)) if io.kind() == std::io::ErrorKind::ConnectionReset => "соединение сброшено".into(),
        Some(W::Io(_)) => "нет соединения".into(),
        Some(W::Tls(_)) => "ошибка TLS".into(),
        Some(W::ConnectionClosed | W::AlreadyClosed) => "соединение оборвалось".into(),
        _ => e.to_string().chars().take(60).collect(),
    }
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

#[cfg(test)]
mod tests {
    /// Живая проверка шлюза Discord (нужен интернет): cargo test --lib discord_live -- --ignored
    #[tokio::test]
    #[ignore]
    #[allow(deprecated)]
    async fn discord_live() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let c = super::client();
        let r = super::discord(&c).await;
        println!("{r:?}");
        assert!(r.ok, "{:?}", r.error);
    }
}
