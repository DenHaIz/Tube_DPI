//! Проверки доступности, как в Android-версии (core-strategy): ответ должен прийти целиком
//! и быть не меньше порога — замедление ТСПУ обрывает ответ после первых ~16 КБ.
//! Весь трафик идёт через WinDivert, поэтому проверки видят тот же обход, что и браузер.
//!
//! Приветствие TLS тоже должно быть как у браузера (install_tls): ТСПУ и стратегии смотрят на его размер.
//! Chrome и Discord шлют постквантовый ключ X25519MLKEM768 — приветствие ~1,7 КБ в двух пакетах; короткое
//! (ring, curl) блокируется иначе. До 1.3 проверка с коротким приветствием браковала стратегии, с которыми
//! браузер работал (ALT7, ALT9, ALT12, ALT13, EXP).

use std::cmp::Reverse;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const TIMEOUT: Duration = Duration::from_secs(6);

/// Криптопровайдер rustls для всего процесса — с постквантовым ключом, как у Chrome.
pub fn install_tls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    pub id: &'static str,
    pub title: &'static str,
    pub ok: bool,
    pub ms: u64,
    pub bytes: usize,
    pub error: Option<String>,
    /// Работает, но не полностью (запасной видеоузел, часть адресов Discord, голос): что именно.
    pub warn: Option<String>,
}

const SKIPPED: &str = "не проверялось";

impl CheckResult {
    fn new(id: &'static str, title: &'static str) -> Self {
        CheckResult { id, title, ok: false, ms: 0, bytes: 0, error: None, warn: None }
    }

    /// Подбор не стал ждать ответа (run_quick).
    pub fn skipped(&self) -> bool {
        self.error.as_deref() == Some(SKIPPED)
    }

    #[cfg(test)]
    pub fn sample(id: &'static str, ok: bool) -> Self {
        CheckResult { ok, error: (!ok).then(|| "нет ответа".into()), ..Self::new(id, id) }
    }
}

/// Видеоузлы из страницы просмотра. Основной — кэш провайдера, запасной — узел Google за рубежом: с него идёт
/// всё, чего в кэше нет. ТСПУ блокирует их по-разному, поэтому проверять только основной нельзя: в 1.2.0
/// «Видео» было зелёным, а часть роликов не грузилась.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoHosts {
    pub main: Option<String>,
    pub spare: Option<String>,
}

struct Probe {
    id: &'static str,
    title: &'static str,
    url: String,
    min_bytes: usize,
}

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(UA)
        .timeout(TIMEOUT)
        .connect_timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::limited(3))
}

fn client() -> reqwest::Client {
    builder().build().expect("http client")
}

async fn probe(c: &reqwest::Client, p: &Probe) -> CheckResult {
    let start = Instant::now();
    let mut res = CheckResult::new(p.id, p.title);
    let outcome: anyhow::Result<()> = async {
        let resp = c.get(&p.url).send().await?;
        let status = resp.status();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            res.bytes += chunk?.len();
            // Порог пройден с запасом — дальше не читать (сторож проверяет каждые несколько минут).
            if res.bytes >= p.min_bytes.max(16 * 1024) + 8 * 1024 {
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

/// Проверка с повтором — только для googlevideo.com. Первое соединение к новому адресу режим YouTube WS нарочно
/// обрывает (wssize_first_retry: узнать имя узла), работает следующее — так же, как в браузере. Без повтора все
/// режимы WS выглядели нерабочими. Время — у удачной попытки.
async fn probe_retry(c: &reqwest::Client, p: &Probe) -> CheckResult {
    let start = Instant::now();
    let mut res = probe(c, p).await;
    if std::env::var_os("TUBE_DIAG_TRACE").is_some() && !res.ok {
        println!("{} {} мс {:?}", p.url, res.ms, res.error);
    }
    for _ in 0..3 {
        if res.ok || start.elapsed() > Duration::from_secs(5) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        res = probe(c, p).await;
    }
    res
}

async fn video(c: &reqwest::Client, hosts: &VideoHosts) -> CheckResult {
    let node = |h: &str| Probe { id: "video", title: "Видео", url: format!("https://{h}/generate_204"), min_bytes: 0 };
    let main = match &hosts.main {
        Some(h) => node(h),
        None => Probe { id: "video", title: "Видео", url: "https://redirector.googlevideo.com/report_mapping?di=no".into(), min_bytes: 12 },
    };
    let spare = async {
        match &hosts.spare {
            Some(h) => Some(probe_retry(c, &node(h)).await),
            None => None,
        }
    };
    let (mut res, spare) = futures_util::future::join(probe_retry(c, &main), spare).await;
    if let Some(s) = spare.filter(|s| !s.ok) {
        res.warn = Some(format!("запасной видеоузел: {}", s.error.unwrap_or_default()));
    }
    res
}

/// Главная YouTube — двумя новыми соединениями сразу: неустойчивая стратегия пропускает одно из нескольких, и по
/// одному удачному её не отличить от рабочей.
async fn youtube(c: &reqwest::Client, depth: Depth) -> CheckResult {
    let p = Probe { id: "youtube", title: "YouTube", url: "https://www.youtube.com/".into(), min_bytes: 48 * 1024 };
    let second = client();
    if depth == Depth::Light {
        let a = probe(c, &p).await;
        if a.ok {
            return a;
        }
    }
    let (a, b) = futures_util::future::join(probe(c, &p), probe(&second, &p)).await;
    match (a.ok, b.ok) {
        (true, true) | (false, false) => a,
        (true, false) => CheckResult { warn: Some("открывается не с первого раза".into()), ..a },
        (false, true) => CheckResult { warn: Some("открывается не с первого раза".into()), ..b },
    }
}

/// Насколько подробно проверять.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    /// Всё: YouTube двумя соединениями, каждый адрес Discord.
    Full,
    /// Первый взгляд подбора: YouTube не открылся — стратегия не подходит, остальных ответов не ждать (перебор
    /// вдвое короче). Недождавшиеся проверки — «не проверялось».
    Quick,
    /// Сторож, пока всё работает: одно соединение и один адрес (каждый раз следующий) — втрое меньше трафика.
    /// Не ответили — тут же полная проверка этой части.
    Light,
}

/// Все проверки параллельно: YouTube, превью, видео, Discord (вход, файлы, голос).
pub async fn run(hosts: &VideoHosts, depth: Depth) -> Vec<CheckResult> {
    let c = client();
    let thumb = Probe { id: "thumbs", title: "Превью", url: "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg".into(), min_bytes: 8 * 1024 };
    let mut jobs: futures_util::stream::FuturesUnordered<futures_util::future::BoxFuture<'_, CheckResult>> = Default::default();
    jobs.push(Box::pin(youtube(&c, depth)));
    jobs.push(Box::pin(video(&c, hosts)));
    jobs.push(Box::pin(probe(&c, &thumb)));
    jobs.push(Box::pin(discord(&c, depth)));
    jobs.push(Box::pin(files(&c, depth)));
    jobs.push(Box::pin(voice(&c)));
    let mut done: Vec<CheckResult> = Vec::new();
    while let Some(r) = jobs.next().await {
        let stop = depth == Depth::Quick && r.id == "youtube" && !r.ok;
        done.push(r);
        if stop {
            break;
        }
    }
    drop(jobs);
    ALL.iter()
        .map(|(id, title)| {
            done.iter().find(|r| r.id == *id).cloned().unwrap_or_else(|| CheckResult { error: Some(SKIPPED.into()), ..CheckResult::new(id, title) })
        })
        .collect()
}

/// Открывается ли YouTube без обхода (для журнала подбора) — недолго: без обхода он обычно просто молчит.
pub async fn youtube_opens() -> bool {
    let c = client();
    let p = Probe { id: "youtube", title: "YouTube", url: "https://www.youtube.com/".into(), min_bytes: 48 * 1024 };
    tokio::time::timeout(Duration::from_millis(1500), probe(&c, &p)).await.is_ok_and(|r| r.ok)
}

/// Порядок проверок в окне и в журнале.
const ALL: [(&str, &str); 6] =
    [("youtube", "YouTube"), ("video", "Видео"), ("thumbs", "Превью"), ("discord", "Discord"), ("files", "Файлы Discord"), ("voice", "Голос Discord")];

/// Работает всё, что проверяется.
pub fn passed(r: &[CheckResult]) -> bool {
    !r.is_empty() && r.iter().all(|c| c.ok)
}

/// Работает всё и полностью: и запасной видеоузел, и все адреса Discord, и голос.
pub fn full(r: &[CheckResult]) -> bool {
    passed(r) && r.iter().all(|c| c.warn.is_none())
}

/// Оценка для сравнения: YouTube открывается, сколько проверок прошло, у скольких есть замечания (меньше — лучше).
pub type Grade = (bool, usize, Reverse<usize>);

pub fn grade(r: &[CheckResult]) -> Grade {
    (r.iter().any(|c| c.id == "youtube" && c.ok), score(r).0, Reverse(r.iter().filter(|c| c.warn.is_some()).count()))
}

/// «YouTube — нет ответа; Видео — запасной видеоузел: нет соединения» — для журнала.
pub fn problems(r: &[CheckResult]) -> String {
    r.iter()
        .filter(|c| !c.skipped())
        .filter_map(|c| {
            let why = if c.ok { c.warn.clone()? } else { c.error.clone().unwrap_or_else(|| "не работает".into()) };
            Some(format!("{} — {why}", c.title))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

const DISCORD_GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json";

/// Discord: сайт мало что говорит — приложение входит и держит связь через шлюз gateway.discord.gg
/// (WebSocket). Проверка открывает шлюз как клиент Discord, ждёт приветствие (op 10), шлёт пульс (op 1)
/// и ждёт подтверждения (op 11). Вместе с ней — API discord.com (без него не грузятся серверы и сообщения).
/// Время в карточке — ответ API discord.com, как у остальных карточек: пульс шлюза (он в США, ~150 мс из России)
/// с пингом в самом Discord (до ближайшего голосового сервера) не сравнить.
/// Остальные адреса шлюза — замечание: их ТСПУ фильтрует по-разному, а какой достанется приложению, решает DNS.
async fn discord(c: &reqwest::Client, depth: Depth) -> CheckResult {
    let mut res = CheckResult::new("discord", "Discord");
    let api = Probe { id: "discord", title: "Discord", url: "https://discord.com/api/v10/gateway".into(), min_bytes: 16 };
    let gateway = Probe { id: "discord", title: "Discord", url: "https://gateway.discord.gg/".into(), min_bytes: 0 };
    let (gw, api, rest) = futures_util::future::join3(tokio::time::timeout(TIMEOUT, gateway_ping()), probe(c, &api), each_address(&gateway, depth)).await;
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
    res.warn = rest.partial("вход");
    res
}

/// Сколько адресов сайта ответило.
struct Addresses {
    ok: usize,
    total: usize,
    ms: u64,
    bytes: usize,
    error: Option<String>,
}

impl Addresses {
    /// «картинки: отвечают 2 адреса из 5»; отвечают все — None.
    fn partial(&self, what: &str) -> Option<String> {
        (self.ok < self.total).then(|| format!("{what}: отвечает {} из {} адресов", self.ok, self.total))
    }
}

/// Проверка каждого адреса сайта, который назвал DNS (у Cloudflare их пять): имя и путь те же, соединение своё.
async fn each_address(p: &Probe, depth: Depth) -> Addresses {
    let host = reqwest::Url::parse(&p.url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    let mut ips: Vec<IpAddr> = match tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host.as_str(), 443))).await {
        Ok(Ok(list)) => list.map(|a| a.ip()).filter(IpAddr::is_ipv4).collect(),
        _ => Vec::new(),
    };
    ips.sort();
    ips.dedup();
    ips.truncate(6);
    let one = |ip: IpAddr| {
        let c = builder().resolve(&host, SocketAddr::new(ip, 443)).build().expect("http client");
        async move { probe(&c, p).await }
    };
    if depth == Depth::Light && !ips.is_empty() {
        static TURN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let r = one(ips[TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) / 2 % ips.len()]).await;
        if r.ok {
            return Addresses { ok: 1, total: 1, ms: r.ms, bytes: r.bytes, error: None };
        }
    }
    let res = futures_util::future::join_all(ips.into_iter().map(one)).await;
    let good: Vec<&CheckResult> = res.iter().filter(|r| r.ok).collect();
    Addresses {
        ok: good.len(),
        total: res.len(),
        ms: good.iter().map(|r| r.ms).min().unwrap_or(0),
        bytes: good.iter().map(|r| r.bytes).sum(),
        error: res.iter().find_map(|r| r.error.clone()).or_else(|| res.is_empty().then(|| "адрес не найден".into())),
    }
}

/// Файлы Discord: картинки и вложения (cdn.discordapp.com, все адреса, больше 16 КБ — замедление обрывает ответ
/// именно там), отправка файлов (хранилище Google) и обновление приложения. Без картинок — сбой, остальное — замечание.
async fn files(c: &reqwest::Client, depth: Depth) -> CheckResult {
    let (id, title) = ("files", "Файлы Discord");
    let image = Probe {
        id,
        title,
        url: "https://cdn.discordapp.com/app-assets/710982414301790216/store/761773777976819732.png?size=2048".into(),
        min_bytes: 20 * 1024,
    };
    let upload = Probe { id, title, url: "https://discord-attachments-uploads-prd.storage.googleapis.com/".into(), min_bytes: 1 };
    let update = Probe {
        id,
        title,
        url: "https://updates.discord.com/distributions/app/manifests/latest?channel=stable&platform=win&arch=x64".into(),
        min_bytes: 1024,
    };
    let (img, upl, upd) = futures_util::future::join3(each_address(&image, depth), probe(c, &upload), probe(c, &update)).await;
    let mut res = CheckResult { ms: img.ms, bytes: img.bytes, ok: img.ok > 0, ..CheckResult::new(id, title) };
    if !res.ok {
        res.error = Some(format!("картинки: {}", img.error.unwrap_or_default()));
        return res;
    }
    let notes: Vec<String> = [
        img.partial("картинки"),
        (!upl.ok).then(|| "отправка файлов не работает".to_string()),
        (!upd.ok).then(|| "обновление приложения не работает".to_string()),
    ]
    .into_iter()
    .flatten()
    .collect();
    res.warn = (!notes.is_empty()).then(|| notes.join(", "));
    res
}

/// Голосовые серверы Discord рядом (сервер задержек Discord называет ближайшие первыми) — на час.
async fn voice_servers(c: &reqwest::Client) -> Vec<SocketAddr> {
    static CACHE: std::sync::Mutex<Option<(Instant, Vec<SocketAddr>)>> = std::sync::Mutex::new(None);
    if let Some((at, list)) = CACHE.lock().unwrap().as_ref() {
        if at.elapsed() < Duration::from_secs(3600) {
            return list.clone();
        }
    }
    let Ok(resp) = c.get("https://latency.discord.media/rtc").send().await else { return Vec::new() };
    let Ok(text) = resp.text().await else { return Vec::new() };
    let list = parse_voice(&text);
    if !list.is_empty() {
        *CACHE.lock().unwrap() = Some((Instant::now(), list.clone()));
    }
    list
}

/// По одному адресу из четырёх ближайших регионов. На поиск адреса серверы Cloudflare (104.29.*) отвечают
/// на порту 19302, серверы Google — на 50001.
fn parse_voice(text: &str) -> Vec<SocketAddr> {
    #[derive(serde::Deserialize)]
    struct Region {
        ips: Vec<IpAddr>,
    }
    let regions: Vec<Region> = serde_json::from_str(text).unwrap_or_default();
    regions
        .iter()
        .filter_map(|r| r.ips.iter().find(|ip| ip.is_ipv4()))
        .take(4)
        .map(|ip| SocketAddr::new(*ip, if ip.to_string().starts_with("104.29.") { 19302 } else { 50001 }))
        .collect()
}

/// Голос Discord (UDP): тот же пакет поиска своего адреса, что приложение шлёт при входе в канал. Не отвечает
/// ни один сервер — замечание, а не сбой: UDP бывает закрыт самой сетью (на работе), стратегии тут ни при чём.
async fn voice(c: &reqwest::Client) -> CheckResult {
    let mut res = CheckResult { ok: true, ..CheckResult::new("voice", "Голос Discord") };
    let servers = voice_servers(c).await;
    if servers.is_empty() {
        res.warn = Some("список голосовых серверов не получен".into());
        return res;
    }
    let found = futures_util::future::join_all(servers.iter().map(|a| voice_ping(*a))).await;
    match found.iter().flatten().min() {
        Some(ms) => {
            res.ms = *ms;
            res.bytes = 74;
        }
        None => res.warn = Some("голосовые серверы не отвечают".into()),
    }
    res
}

async fn voice_ping(to: SocketAddr) -> Option<u64> {
    let s = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    s.connect(to).await.ok()?;
    let mut packet = [0u8; 74];
    (packet[1], packet[3], packet[7]) = (1, 70, 1);
    for _ in 0..3 {
        let start = Instant::now();
        s.send(&packet).await.ok()?;
        let mut buf = [0u8; 128];
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(900), s.recv(&mut buf)).await {
            if n == 74 && buf[1] == 2 {
                return Some((start.elapsed().as_millis() as u64).max(1));
            }
        }
    }
    None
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
    online_ms().await.is_some()
}

/// Время ответа самого быстрого из незаблокированных сайтов. Долго — сеть занята (загрузка, плохой Wi-Fi): по
/// неудачным проверкам в такой момент о стратегии судить нельзя.
pub async fn online_ms() -> Option<u64> {
    let c = client();
    let list = [
        Probe { id: "ya", title: "ya.ru", url: "https://ya.ru/".into(), min_bytes: 0 },
        Probe { id: "gstatic", title: "gstatic", url: "https://www.gstatic.com/generate_204".into(), min_bytes: 0 },
    ];
    futures_util::future::join_all(list.iter().map(|p| probe(&c, p))).await.iter().filter(|r| r.ok).map(|r| r.ms).min()
}

/// Настоящие видеоузлы сети (rrN---sn-….googlevideo.com) — из страницы просмотра.
pub async fn discover_video_hosts() -> Option<VideoHosts> {
    let c = client();
    let text = c.get("https://www.youtube.com/watch?v=jNQXAC9IVRw").send().await.ok()?.text().await.ok()?;
    let hosts = parse_hosts(&text);
    hosts.main.is_some().then_some(hosts)
}

/// Основной узел — готовым именем; запасной — вторым в «mn=sn-основной%2Csn-запасной», его номер — в «fvip=N»
/// (так же его имя составляет плеер YouTube).
fn parse_hosts(text: &str) -> VideoHosts {
    let find = |re: &str| regex::Regex::new(re).ok().and_then(|r| r.captures(text)).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
    let main = find(r"(rr\d+---sn-[a-z0-9-]+\.googlevideo\.com)");
    let spare = find(r"mn=sn-[a-z0-9-]+(?:%2C|,)(sn-[a-z0-9-]+)").map(|n| {
        let vip = find(r"fvip=(\d{1,2})").unwrap_or_else(|| "1".into());
        format!("rr{vip}---{n}.googlevideo.com")
    });
    VideoHosts { spare: spare.filter(|s| Some(s) != main.as_ref()), main }
}

/// Итоговая оценка стратегии: сколько проверок прошло и суммарное время.
pub fn score(results: &[CheckResult]) -> (usize, u64) {
    (results.iter().filter(|r| r.ok).count(), results.iter().map(|r| r.ms).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_from_watch_page() {
        let t = r#"src="https://rr2---sn-wnj58pxag0-1p5e.googlevideo.com/generate_204" ... \u0026mn=sn-wnj58pxag0-1p5e%2Csn-aj5goc-5x\u0026ms=au\u0026fvip=4\u0026"#;
        let h = parse_hosts(t);
        assert_eq!(h.main.as_deref(), Some("rr2---sn-wnj58pxag0-1p5e.googlevideo.com"));
        assert_eq!(h.spare.as_deref(), Some("rr4---sn-aj5goc-5x.googlevideo.com"));
        assert_eq!(parse_hosts("нет узлов"), VideoHosts::default());
    }

    #[test]
    fn spare_node_lowers_grade_but_passes() {
        let r = |warn: Option<&str>, ok| CheckResult { id: "youtube", title: "YouTube", ok, ms: 1, bytes: 0, error: None, warn: warn.map(Into::into) };
        let (all, soft, bad) = ([r(None, true)], [r(Some("x"), true)], [r(None, false)]);
        assert!(full(&all) && passed(&soft) && !full(&soft) && !passed(&bad));
        assert!(grade(&all) > grade(&soft) && grade(&soft) > grade(&bad));
    }

    /// Первое соединение обрывается, второе отвечает — проверка с повтором проходит, без повтора нет.
    #[tokio::test]
    #[allow(deprecated)]
    async fn retry_survives_first_reset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        install_tls();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/generate_204", l.local_addr().unwrap());
        tokio::spawn(async move {
            for n in 0.. {
                let (mut s, _) = l.accept().await.unwrap();
                if n % 2 == 0 {
                    let _ = s.set_linger(Some(Duration::ZERO));
                    continue;
                }
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b).await;
                let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await;
            }
        });
        let p = Probe { id: "video", title: "Видео", url, min_bytes: 0 };
        let c = reqwest::Client::builder().no_proxy().timeout(TIMEOUT).build().unwrap();
        assert!(probe_retry(&c, &p).await.ok);
        assert!(!probe(&c, &p).await.ok);
    }

    /// Живая проверка шлюза Discord (нужен интернет): cargo test --lib discord_live -- --ignored
    #[tokio::test]
    #[ignore]
    async fn discord_live() {
        install_tls();
        let c = super::client();
        let r = super::discord(&c, Depth::Full).await;
        println!("{r:?}");
        assert!(r.ok, "{:?}", r.error);
    }

    /// Все проверки вживую (нужен интернет без блокировок): cargo test --lib all_live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn all_live() {
        install_tls();
        let hosts = discover_video_hosts().await.unwrap_or_default();
        run(&hosts, Depth::Light).await.iter().for_each(|c| assert!(c.ok, "{c:?}"));
        let r = run(&hosts, Depth::Full).await;
        for c in &r {
            println!("{} ok={} {} мс {} Б {:?} {:?}", c.title, c.ok, c.ms, c.bytes, c.error, c.warn);
        }
        assert!(full(&r), "{}", problems(&r));
    }

    /// Приветствие TLS — как у Chrome: с постквантовым ключом, больше одного пакета.
    #[test]
    #[allow(deprecated)]
    fn hello_like_chrome() {
        use std::sync::Arc;
        install_tls();
        let cfg = rustls::ClientConfig::builder().with_root_certificates(rustls::RootCertStore::empty()).with_no_client_auth();
        let mut c = rustls::ClientConnection::new(Arc::new(cfg), "www.youtube.com".try_into().unwrap()).unwrap();
        let mut hello = Vec::new();
        c.write_tls(&mut hello).unwrap();
        assert!(hello.len() > 1460, "{} байт", hello.len());
        assert!(hello.windows(2).any(|w| w == [0x11, 0xec]), "нет X25519MLKEM768");
    }

    #[test]
    fn voice_servers_from_rtc() {
        let t = r#"[{"region":"helsinki","ips":["104.29.129.31","104.29.139.253"]},{"region":"finland","ips":["35.217.24.252"]},{"region":"x","ips":[]}]"#;
        let v: Vec<String> = parse_voice(t).iter().map(|a| a.to_string()).collect();
        assert_eq!(v, ["104.29.129.31:19302", "35.217.24.252:50001"]);
        assert!(parse_voice("oops").is_empty());
    }

    #[test]
    fn addresses_note() {
        let a = |ok| Addresses { ok, total: 5, ms: 1, bytes: 1, error: None };
        assert_eq!(a(5).partial("картинки"), None);
        assert_eq!(a(2).partial("картинки").as_deref(), Some("картинки: отвечает 2 из 5 адресов"));
    }
}
