//! Локальный MTProto-прокси для Telegram Desktop — порт ядра Flowseal/tg-ws-proxy (MIT).
//! Клиент присылает obfuscated2-рукопожатие (ключи из секрета), мы узнаём DC,
//! перешифровываем поток и везём его через WebSocket на kwsN.web.telegram.org,
//! а если провайдер закрыл адреса Telegram — тем же WebSocket через Cloudflare (домены Flowseal),
//! в последнюю очередь — прямым TCP до IP дата-центра.
//! Не перенесены: воркеры Cloudflare, HTTP/2 для медиа, fake-TLS (ee-секрет), SNI-фронтинг.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aes::cipher::{KeyIvInit, StreamCipher};
use anyhow::{anyhow, bail, Context};
use futures_util::future::join_all;
use futures_util::{FutureExt, SinkExt, StreamExt};
use rand::seq::SliceRandom;
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Настройки прокси: порт на 127.0.0.1 и секрет (32 hex-символа = 16 байт).
#[derive(Clone)]
pub struct TgConfig {
    pub port: u16,
    pub secret_hex: String,
}

type Log = Arc<dyn Fn(String) + Send + Sync>;
type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;
type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

// --- obfuscated2 ---
const HANDSHAKE_LEN: usize = 64;
const SKIP_LEN: usize = 8;
const PREKEY_LEN: usize = 32;
const IV_LEN: usize = 16;
const PROTO_TAG_POS: usize = 56;
const DC_IDX_POS: usize = 60;

const TAG_ABRIDGED: [u8; 4] = [0xef; 4];
const TAG_INTERMEDIATE: [u8; 4] = [0xee; 4];
const TAG_SECURE: [u8; 4] = [0xdd; 4];

// Начала, которые нельзя ставить в init к Telegram (HTTP-методы, TLS, теги протоколов)
const RESERVED_STARTS: [[u8; 4]; 7] = [
    *b"HEAD",
    *b"POST",
    *b"GET ",
    [0xee; 4],
    [0xdd; 4],
    [0x16, 0x03, 0x01, 0x02],
    *b"OPTI",
];

// --- адреса DC (как в оригинале) ---
const DC_DEFAULT_IPS: [(u32, &str); 6] = [
    (1, "149.154.175.50"),
    (2, "149.154.167.51"),
    (3, "149.154.175.100"),
    (4, "149.154.167.91"),
    (5, "149.154.171.5"),
    (203, "91.105.192.100"),
];
const DC_TEST_IPS: [(u32, &str); 3] = [
    (1, "149.154.175.10"),
    (2, "149.154.167.40"),
    (3, "149.154.175.117"),
];
// Для каких DC есть WS-вход и на какой IP стучаться (по умолчанию оригинала: только 2 и 4)
const DC_WS_REDIRECTS: [(u32, &str); 2] = [(2, "149.154.167.220"), (4, "149.154.167.220")];
const WS_PATH: &str = "/apiws";
const WS_PATH_TEST: &str = "/apiws_test";

// --- таймауты и лимиты ---
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const DIRECT_WS_TIMEOUT: Duration = Duration::from_secs(10);
/// Прямой вход Telegram отвечает за десятки миллисекунд; дольше — параллельно пробуется Cloudflare.
const DIRECT_HEAD_START: Duration = Duration::from_millis(1200);
// Живой узел отвечает за десятки миллисекунд; заблокированный молчит — долго его ждать значит держать Telegram.
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const SEND_INIT_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const BAD_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const BAD_DRAIN_LIMIT: usize = 64 * 1024;
const SOCK_BUF: u32 = 256 * 1024;
const READ_BUF: usize = 64 * 1024;
const MAX_PACKET: usize = 16 * 1024 * 1024;

const POOL_SIZE: usize = 4;
const POOL_MAX_AGE: Duration = Duration::from_secs(120);
const POOL_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// DC, к которому Telegram не обращался столько времени, пул не держит: в трее без Telegram — ни одного соединения.
const POOL_IDLE: Duration = Duration::from_secs(10 * 60);
const REFILL_BACKOFF_INITIAL: f64 = 1.0;
const TCP_BACKOFF_INITIAL: f64 = 30.0;
const BACKOFF_MAX: f64 = 3600.0;

// --- Cloudflare (как в tg-ws-proxy 1.10+) ---
// Домены Flowseal ведут через Cloudflare к kwsN Telegram. Записаны так же, как в оригинале (сдвиг букв), чтобы их
// не собирали поиском по коду. Содержимое переписки шифрует сам Telegram — посредник его не видит.
const CF_DOMAINS: [&str; 20] = [
    "virkgj.com", "vmmzovy.com", "mkuosckvso.com", "zaewayzmplad.com", "twdmbzcm.com",
    "awzwsldi.com", "clngqrflngqin.com", "tjacxbqtj.com", "bxaxtxmrw.com", "dmohrsgmohcrwb.com",
    "vwbmtmoi.com", "khgrre.com", "ulihssf.com", "tmhqsdqmfpmk.com", "xwuwoqbm.com",
    "orgcnunpj.com", "zhkuldz.com", "zypoljnslxa.com", "efabnxaowuzs.com", "zaftuzsftqdq.com",
];
const CF_LIST_URL: &str = "https://raw.githubusercontent.com/Flowseal/tg-ws-proxy/main/.github/cfproxy-domains.txt";
const CF_LIST_AGE: Duration = Duration::from_secs(6 * 3600);
/// Меньше доменов в скачанном списке — это не список (страница-заглушка).
const CF_LIST_MIN: usize = 3;
/// Сколько доменов пробовать для одного соединения и сколько на это всего времени.
const CF_TRIES: usize = 5;
const CF_TOTAL_TIMEOUT: Duration = Duration::from_secs(12);
/// Провайдеры рвут TLS к этим доменам, а без TLS пропускают: второй способ стартует следом за первым.
const CF_HEAD_START: Duration = Duration::from_millis(1200);

// ---------------------------------------------------------------------------
// Публичные помощники
// ---------------------------------------------------------------------------

/// Случайный секрет: 16 байт в hex.
pub fn generate_secret() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Ссылка для Telegram Desktop; как в оригинале — секрет с префиксом "dd".
pub fn tg_link(port: u16, secret_hex: &str) -> String {
    format!(
        "tg://proxy?server=127.0.0.1&port={port}&secret=dd{}",
        normalize_secret(secret_hex)
    )
}

// Снимаем пробелы/регистр и лишний "dd", если секрет вставили из ссылки
fn normalize_secret(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    if s.len() == 34 && s.starts_with("dd") {
        s[2..].to_string()
    } else {
        s
    }
}

fn parse_secret(s: &str) -> anyhow::Result<[u8; 16]> {
    let n = normalize_secret(s);
    if n.len() != 32 {
        bail!("секрет должен быть из 32 hex-символов");
    }
    let v = hex::decode(&n).context("секрет не в hex")?;
    v.try_into().map_err(|_| anyhow!("секрет должен быть 16 байт"))
}

// ---------------------------------------------------------------------------
// Криптография obfuscated2
// ---------------------------------------------------------------------------

fn ctr_cipher(key: &[u8], iv: &[u8]) -> Aes256Ctr {
    Aes256Ctr::new_from_slices(key, iv).expect("ключ 32 байта, IV 16 байт")
}

fn sha256_key(prekey: &[u8], secret: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(prekey);
    h.update(secret);
    h.finalize().into()
}

/// Разобранное рукопожатие клиента.
#[derive(Debug, Clone, PartialEq)]
struct ClientInit {
    dc: u32,
    is_media: bool,
    proto_tag: [u8; 4],
    prekey_iv: [u8; 48],
}

// Расшифровываем init секретом; None — чужой секрет или неизвестный протокол
fn parse_client_init(init: &[u8; HANDSHAKE_LEN], secret: &[u8]) -> Option<ClientInit> {
    let mut prekey_iv = [0u8; PREKEY_LEN + IV_LEN];
    prekey_iv.copy_from_slice(&init[SKIP_LEN..SKIP_LEN + PREKEY_LEN + IV_LEN]);
    let key = sha256_key(&prekey_iv[..PREKEY_LEN], secret);
    let mut dec = *init;
    ctr_cipher(&key, &prekey_iv[PREKEY_LEN..]).apply_keystream(&mut dec);

    let tag = [
        dec[PROTO_TAG_POS],
        dec[PROTO_TAG_POS + 1],
        dec[PROTO_TAG_POS + 2],
        dec[PROTO_TAG_POS + 3],
    ];
    if ![TAG_ABRIDGED, TAG_INTERMEDIATE, TAG_SECURE].contains(&tag) {
        return None;
    }
    let dc_idx = i16::from_le_bytes([dec[DC_IDX_POS], dec[DC_IDX_POS + 1]]);
    Some(ClientInit {
        dc: u32::from(dc_idx.unsigned_abs()),
        is_media: dc_idx < 0,
        proto_tag: tag,
        prekey_iv,
    })
}

// Свой init к Telegram: случайные ключи без секрета, в хвосте тег и номер DC
fn generate_relay_init(proto_tag: [u8; 4], dc_idx: i16) -> [u8; HANDSHAKE_LEN] {
    let mut rng = rand::thread_rng();
    let mut rnd = [0u8; HANDSHAKE_LEN];
    loop {
        rng.fill_bytes(&mut rnd);
        let start = [rnd[0], rnd[1], rnd[2], rnd[3]];
        if rnd[0] == 0xef || RESERVED_STARTS.contains(&start) || rnd[4..8] == [0u8; 4] {
            continue;
        }
        break;
    }
    let mut enc = rnd;
    ctr_cipher(
        &rnd[SKIP_LEN..SKIP_LEN + PREKEY_LEN],
        &rnd[SKIP_LEN + PREKEY_LEN..SKIP_LEN + PREKEY_LEN + IV_LEN],
    )
    .apply_keystream(&mut enc);

    let mut tail = [0u8; 8];
    tail[..4].copy_from_slice(&proto_tag);
    tail[4..6].copy_from_slice(&dc_idx.to_le_bytes());
    rng.fill_bytes(&mut tail[6..]);

    let mut out = rnd;
    for i in 0..8 {
        // keystream = enc ^ rnd; хвост = открытый хвост ^ keystream
        out[PROTO_TAG_POS + i] = tail[i] ^ enc[PROTO_TAG_POS + i] ^ rnd[PROTO_TAG_POS + i];
    }
    out
}

/// Шифры направления клиент → Telegram.
struct UpCrypto {
    clt_dec: Aes256Ctr,
    tg_enc: Aes256Ctr,
}

/// Шифры направления Telegram → клиент.
struct DownCrypto {
    tg_dec: Aes256Ctr,
    clt_enc: Aes256Ctr,
}

fn build_crypto(
    prekey_iv: &[u8; 48],
    secret: &[u8],
    relay_init: &[u8; HANDSHAKE_LEN],
) -> (UpCrypto, DownCrypto) {
    // сторона клиента: ключ = SHA256(prekey + secret)
    let mut clt_dec = ctr_cipher(&sha256_key(&prekey_iv[..PREKEY_LEN], secret), &prekey_iv[PREKEY_LEN..]);
    let mut rev = *prekey_iv;
    rev.reverse();
    let clt_enc = ctr_cipher(&sha256_key(&rev[..PREKEY_LEN], secret), &rev[PREKEY_LEN..]);
    // пропускаем 64 байта init
    clt_dec.apply_keystream(&mut [0u8; HANDSHAKE_LEN]);

    // сторона Telegram: обычная обфускация, ключ берётся как есть
    let relay = &relay_init[SKIP_LEN..SKIP_LEN + PREKEY_LEN + IV_LEN];
    let mut tg_enc = ctr_cipher(&relay[..PREKEY_LEN], &relay[PREKEY_LEN..]);
    tg_enc.apply_keystream(&mut [0u8; HANDSHAKE_LEN]);
    let mut rrev = [0u8; PREKEY_LEN + IV_LEN];
    rrev.copy_from_slice(relay);
    rrev.reverse();
    let tg_dec = ctr_cipher(&rrev[..PREKEY_LEN], &rrev[PREKEY_LEN..]);

    (UpCrypto { clt_dec, tg_enc }, DownCrypto { tg_dec, clt_enc })
}

// ---------------------------------------------------------------------------
// Нарезка потока на пакеты MTProto: каждый пакет — отдельный WS-кадр
// ---------------------------------------------------------------------------

struct MsgSplitter {
    proto: [u8; 4],
    cipher: Vec<u8>,
    plain: Vec<u8>,
    disabled: bool,
}

impl MsgSplitter {
    fn new(proto: [u8; 4]) -> Self {
        Self { proto, cipher: Vec::new(), plain: Vec::new(), disabled: false }
    }

    // chunk — уже зашифрованное к Telegram, plain — те же байты в открытом виде
    fn split(&mut self, chunk: &[u8], plain: &[u8]) -> Vec<Vec<u8>> {
        if chunk.is_empty() {
            return Vec::new();
        }
        if self.disabled {
            return vec![chunk.to_vec()];
        }
        self.cipher.extend_from_slice(chunk);
        self.plain.extend_from_slice(plain);

        let mut parts = Vec::new();
        let len = self.cipher.len();
        let mut off = 0;
        while off < len {
            match self.next_len(off, len - off) {
                None => break,
                Some(0) => {
                    // непонятная длина — дальше шлём как есть
                    parts.push(self.cipher[off..].to_vec());
                    off = len;
                    self.disabled = true;
                }
                Some(n) => {
                    parts.push(self.cipher[off..off + n].to_vec());
                    off += n;
                }
            }
        }
        if off > 0 {
            self.cipher.drain(..off);
            self.plain.drain(..off);
        }
        parts
    }

    fn flush(&mut self) -> Option<Vec<u8>> {
        if self.cipher.is_empty() {
            return None;
        }
        self.plain.clear();
        Some(std::mem::take(&mut self.cipher))
    }

    // None — ждём ещё байт, Some(0) — длину понять нельзя
    fn next_len(&self, off: usize, avail: usize) -> Option<usize> {
        if avail == 0 {
            return None;
        }
        let p = &self.plain[off..];
        let (header, payload) = if self.proto == TAG_ABRIDGED {
            let first = p[0];
            if first == 0x7f || first == 0xff {
                if avail < 4 {
                    return None;
                }
                (4, u32::from_le_bytes([p[1], p[2], p[3], 0]) as usize * 4)
            } else {
                (1, (first & 0x7f) as usize * 4)
            }
        } else if self.proto == TAG_INTERMEDIATE || self.proto == TAG_SECURE {
            if avail < 4 {
                return None;
            }
            (4, (u32::from_le_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff) as usize)
        } else {
            return Some(0);
        };
        if payload == 0 || payload > MAX_PACKET {
            return Some(0);
        }
        let n = header + payload;
        if avail < n {
            None
        } else {
            Some(n)
        }
    }
}

// ---------------------------------------------------------------------------
// Общее состояние одного запуска
// ---------------------------------------------------------------------------

type PoolKey = (u32, bool, bool); // DC, медиа, тестовый

#[derive(Default)]
struct PoolSlot {
    idle: VecDeque<(Ws, Instant)>,
    /// Когда клиент последний раз брал соединение этого DC.
    used: Option<Instant>,
    refilling: bool,
    failures: u32,
    retry_after: Option<Instant>,
}

#[derive(Default)]
struct TcpBackoff {
    failures: HashMap<&'static str, u32>,
    retry_after: HashMap<&'static str, Instant>,
    connecting: HashSet<&'static str>,
    /// Когда в журнал последний раз писали «Telegram недоступен».
    logged: Option<Instant>,
}

/// Запасной путь через Cloudflare: какие домены есть и что сработало в прошлый раз.
#[derive(Default)]
struct Cf {
    domains: Vec<String>,
    by_dc: HashMap<u32, String>,
    /// В прошлый раз ответил вариант без TLS — начинать с него.
    plain: bool,
    /// Пауза после неудачи — своя у каждого DC: (сколько подряд, до какого времени).
    pause: HashMap<u32, (u32, Instant)>,
    /// В журнале уже сказано, что прямой вход молчит.
    direct_down: bool,
    /// Когда снова сверить список доменов с GitHub.
    refresh_at: Option<Instant>,
}

impl Cf {
    /// Сначала домен, который уже работал для этого DC, потом остальные вразброс (нагрузка делится между ними).
    fn candidates(&self, dc: u32) -> Vec<String> {
        let last = self.by_dc.get(&dc).filter(|d| self.domains.contains(d));
        let mut rest: Vec<String> = self.domains.iter().filter(|d| Some(*d) != last).cloned().collect();
        rest.shuffle(&mut rand::thread_rng());
        last.cloned().into_iter().chain(rest).take(CF_TRIES).collect()
    }
}

struct Shared {
    secret: [u8; 16],
    log: Log,
    pool: Mutex<HashMap<PoolKey, PoolSlot>>,
    tcp: Mutex<TcpBackoff>,
    cf: Mutex<Cf>,
    stop: watch::Receiver<bool>,
}

impl Shared {
    fn log(&self, s: String) {
        (self.log)(s)
    }
    fn pool(&self) -> MutexGuard<'_, HashMap<PoolKey, PoolSlot>> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn tcp(&self) -> MutexGuard<'_, TcpBackoff> {
        self.tcp.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn cf(&self) -> MutexGuard<'_, Cf> {
        self.cf.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Есть ли связь с Telegram и какая — для окна.
#[derive(Clone, Copy)]
enum Link {
    Unknown = 0,
    Direct = 1,
    Cloudflare = 2,
    Fail = 3,
}
static LINK: AtomicU8 = AtomicU8::new(0);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub fn link() -> &'static str {
    match LINK.load(Ordering::Relaxed) {
        1 => "direct",
        2 => "cloudflare",
        3 => "fail",
        _ => "",
    }
}

fn next_link(now: u8, link: Link, main: bool) -> u8 {
    if main || now == Link::Unknown as u8 || now == Link::Fail as u8 {
        link as u8
    } else {
        now
    }
}

/// Действующее соединение; счётчик уменьшается и при обрыве задачи (выключение прокси).
struct Active;
impl Active {
    /// main — соединение с DC, у которого есть прямой вход: только оно решает, что показать в окне. Остальные DC
    /// идут через Cloudflare в любой сети, и надпись переключалась бы с каждым новым соединением.
    fn new(link: Link, main: bool) -> Self {
        ACTIVE.fetch_add(1, Ordering::Relaxed);
        let _ = LINK.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |now| Some(next_link(now, link, main)));
        Active
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Ни один путь не вышел. true — об этом пора написать в журнал (Telegram стучится десятки раз в минуту).
fn note_unreachable(sh: &Shared) -> bool {
    if ACTIVE.load(Ordering::Relaxed) == 0 {
        LINK.store(Link::Fail as u8, Ordering::Relaxed);
    }
    let mut tcp = sh.tcp();
    let now = Instant::now();
    let due = tcp.logged.is_none_or(|t| now.duration_since(t) > Duration::from_secs(30));
    if due {
        tcp.logged = Some(now);
    }
    due
}

fn lookup(table: &[(u32, &'static str)], dc: u32) -> Option<&'static str> {
    table.iter().find(|(d, _)| *d == dc).map(|(_, ip)| *ip)
}

fn ws_domains(dc: u32, is_media: bool) -> Vec<String> {
    let dc = if dc == 203 { 2 } else { dc };
    if is_media {
        vec![format!("kws{dc}-1.web.telegram.org"), format!("kws{dc}.web.telegram.org")]
    } else {
        vec![format!("kws{dc}.web.telegram.org")]
    }
}

fn dc_tag(dc: u32, is_media: bool, is_test: bool) -> String {
    format!(
        "DC{dc}{}{}",
        if is_test { " тест" } else { "" },
        if is_media { " медиа" } else { "" }
    )
}

fn backoff(initial: f64, failures: u32, max_shift: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(max_shift);
    Duration::from_secs_f64((initial * f64::from(1u32 << shift)).min(BACKOFF_MAX))
}

fn human_bytes(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 {
            return format!("{v:.1}{unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1}TB")
}

// Ждём, пока run() не попросит остановиться
async fn stopped(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Сеть
// ---------------------------------------------------------------------------

const TCP_TIMEOUT: &str = "таймаут TCP";

async fn tcp_connect(ip: &str, port: u16) -> anyhow::Result<TcpStream> {
    let addr: Ipv4Addr = ip.parse()?;
    let sock = TcpSocket::new_v4()?;
    let _ = sock.set_recv_buffer_size(SOCK_BUF);
    let _ = sock.set_send_buffer_size(SOCK_BUF);
    let s = timeout(TCP_CONNECT_TIMEOUT, sock.connect(SocketAddrV4::new(addr, port).into()))
        .await
        .map_err(|_| anyhow!(TCP_TIMEOUT))??;
    let _ = s.set_nodelay(true);
    Ok(s)
}

// TCP до IP фронтенда, TLS и Host — по домену kwsN
async fn ws_connect(ip: &str, domain: &str, path: &str, secure: bool) -> anyhow::Result<Ws> {
    let fut = async {
        let (scheme, port) = if secure { ("wss", 443) } else { ("ws", 80) };
        let tcp = tcp_connect(ip, port).await?;
        let mut req = format!("{scheme}://{domain}{path}").into_client_request()?;
        req.headers_mut()
            .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("binary"));
        match tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None).await {
            Ok((ws, _)) => Ok(ws),
            Err(WsError::Http(resp)) => Err(anyhow!("HTTP {}", resp.status())),
            Err(e) => Err(e.into()),
        }
    };
    timeout(WS_CONNECT_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow!("таймаут WS"))?
}

async fn ws_connect_any(ip: &str, domains: &[String], path: &str) -> anyhow::Result<Ws> {
    let mut last = anyhow!("нет доменов");
    for d in domains {
        match ws_connect(ip, d, path, true).await {
            Ok(ws) => return Ok(ws),
            Err(e) => last = e,
        }
        if last.to_string() == TCP_TIMEOUT {
            break; // адрес один на все домены — второй раз ждать незачем
        }
    }
    Err(last)
}

fn cf_decode(s: &str) -> Option<String> {
    let p = s.trim().strip_suffix(".com")?;
    let ok = !p.is_empty() && p.len() <= 60 && p.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
    if !ok || p.starts_with('-') || p.ends_with('-') {
        return None;
    }
    let n = p.bytes().filter(u8::is_ascii_lowercase).count() as i32;
    let name: String = p
        .bytes()
        .map(|c| if c.is_ascii_lowercase() { (b'a' + (i32::from(c - b'a') - n).rem_euclid(26) as u8) as char } else { c as char })
        .collect();
    Some(name + ".co.uk")
}

fn cf_parse_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in text.lines().filter_map(cf_decode).take(100) {
        if !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

/// Свежий список доменов с GitHub — в фоне и только пока путь через Cloudflare нужен.
fn cf_refresh(sh: &Arc<Shared>) {
    {
        let mut cf = sh.cf();
        let now = Instant::now();
        if cf.refresh_at.is_some_and(|t| now < t) {
            return;
        }
        cf.refresh_at = Some(now + CF_LIST_AGE);
    }
    let sh = sh.clone();
    tokio::spawn(async move {
        let get = async {
            let c = reqwest::Client::builder().user_agent("TubeDPI").timeout(Duration::from_secs(10)).build().ok()?;
            let r = c.get(CF_LIST_URL).send().await.ok()?.error_for_status().ok()?;
            if r.content_length().is_some_and(|n| n > 64 * 1024) {
                return None;
            }
            Some(cf_parse_list(&r.text().await.ok()?)).filter(|l| l.len() >= CF_LIST_MIN)
        };
        let list = tokio::select! {
            _ = stopped(sh.stop.clone()) => return,
            l = get => l,
        };
        let mut cf = sh.cf();
        match list {
            Some(l) => cf.domains = l,
            None => cf.refresh_at = Some(Instant::now() + Duration::from_secs(15 * 60)),
        }
    });
}

/// Одно подключение к домену: с TLS и без, второй способ — с задержкой. Возвращает, что сработал вариант без TLS.
async fn cf_one(host: &str, plain_first: bool) -> anyhow::Result<(Ws, bool)> {
    let ip = timeout(Duration::from_secs(3), tokio::net::lookup_host((host, 443)))
        .await
        .map_err(|_| anyhow!("таймаут DNS"))??
        .find_map(|a| match a {
            SocketAddr::V4(v) => Some(v.ip().to_string()),
            SocketAddr::V6(_) => None,
        })
        .ok_or_else(|| anyhow!("нет адреса"))?;
    let first = async { ws_connect(&ip, host, WS_PATH, !plain_first).await.map(|ws| (ws, plain_first)) };
    let second = async { ws_connect(&ip, host, WS_PATH, plain_first).await.map(|ws| (ws, !plain_first)) };
    tokio::pin!(first);
    match timeout(CF_HEAD_START, &mut first).await {
        Ok(Ok(x)) => return Ok(x),
        // Домен ответил отказом (лимит Cloudflare) — вторым способом будет то же самое.
        Ok(Err(e)) if e.to_string().starts_with("HTTP") => return Err(e),
        Ok(Err(_)) => return second.await,
        Err(_) => {}
    }
    tokio::pin!(second);
    tokio::select! {
        r = &mut first => match r { Ok(x) => Ok(x), Err(_) => second.await },
        r = &mut second => match r { Ok(x) => Ok(x), Err(_) => first.await },
    }
}

async fn cf_connect(sh: &Arc<Shared>, dc: u32) -> anyhow::Result<Ws> {
    let (domains, plain) = {
        let cf = sh.cf();
        if cf.pause.get(&dc).is_some_and(|(_, t)| Instant::now() < *t) {
            bail!("Cloudflare на паузе");
        }
        (cf.candidates(dc), cf.plain)
    };
    cf_refresh(sh);
    let tries = async {
        let mut last = anyhow!("нет доменов");
        for d in domains {
            match cf_one(&format!("kws{dc}.{d}"), plain).await {
                Ok((ws, plain)) => return Ok((ws, d, plain)),
                Err(e) => last = e,
            }
        }
        Err(last)
    };
    let r = timeout(CF_TOTAL_TIMEOUT, tries).await.unwrap_or_else(|_| Err(anyhow!("таймаут")));
    let mut cf = sh.cf();
    match r {
        Ok((ws, domain, plain)) => {
            cf.by_dc.insert(dc, domain);
            cf.plain = plain;
            cf.pause.remove(&dc);
            Ok(ws)
        }
        Err(e) => {
            cf.by_dc.remove(&dc);
            // Одновременные соединения Telegram падают вместе — это одна неудача, а не десять.
            let (n, until) = cf.pause.get(&dc).copied().unwrap_or((0, Instant::now()));
            if Instant::now() >= until {
                cf.pause.insert(dc, (n + 1, Instant::now() + backoff(5.0, n + 1, 3)));
            }
            Err(anyhow!("Cloudflare: {e}"))
        }
    }
}

// Жив ли простаивающий WS: сервер не закрыл и не прислал лишнего
fn ws_alive(ws: &mut Ws) -> bool {
    loop {
        match ws.next().now_or_never() {
            None => return true,
            Some(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => return false,
        }
    }
}

// ---------------------------------------------------------------------------
// Пул WS: заранее открытые соединения на DC (как ws_pool в оригинале)
// ---------------------------------------------------------------------------

fn pool_take(sh: &Arc<Shared>, key: PoolKey) -> Option<Ws> {
    let now = Instant::now();
    let mut got = None;
    {
        let mut pool = sh.pool();
        let slot = pool.entry(key).or_default();
        slot.used = Some(now);
        while let Some((mut ws, created)) = slot.idle.pop_front() {
            if now.duration_since(created) < POOL_MAX_AGE && ws_alive(&mut ws) {
                got = Some(ws);
                break;
            }
        }
    }
    schedule_refill(sh, key);
    got
}

/// Прошлая попытка прямого входа не удалась (и с тех пор он не ожил).
fn pool_troubled(sh: &Shared, key: PoolKey) -> bool {
    sh.pool().get(&key).is_some_and(|s| s.failures > 0)
}

// Отмечаем неудачу WS для ключа; возвращаем паузу до следующей попытки
fn note_ws_failure(slot: &mut PoolSlot) -> Duration {
    slot.failures += 1;
    // Не реже раза в 4 минуты: сеть могла смениться (VPN), и прямой вход снова открыт.
    let d = backoff(REFILL_BACKOFF_INITIAL, slot.failures, 8);
    slot.retry_after = Some(Instant::now() + d);
    d
}

fn note_ws_success(slot: &mut PoolSlot) {
    slot.failures = 0;
    slot.retry_after = None;
}

fn schedule_refill(sh: &Arc<Shared>, key: PoolKey) {
    let Some(ip) = lookup(&DC_WS_REDIRECTS, key.0) else {
        return;
    };
    let needed = {
        let mut pool = sh.pool();
        let slot = pool.entry(key).or_default();
        if slot.refilling || slot.retry_after.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let n = POOL_SIZE.saturating_sub(slot.idle.len());
        if n == 0 {
            return;
        }
        slot.refilling = true;
        n
    };
    let sh = sh.clone();
    tokio::spawn(async move {
        let stop = sh.stop.clone();
        tokio::select! {
            _ = stopped(stop) => {}
            _ = refill(&sh, key, ip, needed) => {}
        }
    });
}

async fn refill(sh: &Shared, key: PoolKey, ip: &'static str, needed: usize) {
    let (dc, is_media, is_test) = key;
    let domains = ws_domains(dc, is_media);
    let path = if is_test { WS_PATH_TEST } else { WS_PATH };
    let results = join_all((0..needed).map(|_| ws_connect_any(ip, &domains, path))).await;

    let mut ok = Vec::new();
    let mut last_err = None;
    for r in results {
        match r {
            Ok(ws) => ok.push(ws),
            Err(e) => last_err = Some(e),
        }
    }
    let mut pool = sh.pool();
    let slot = pool.entry(key).or_default();
    slot.refilling = false;
    if ok.is_empty() {
        note_ws_failure(slot);
        drop(pool);
        // Одна строка на все DC (вход у них общий) и пока он не ожил; это не ошибка — есть путь через Cloudflare.
        if !std::mem::replace(&mut sh.cf().direct_down, true) {
            let err = last_err.map(|e| e.to_string()).unwrap_or_default();
            sh.log(format!("TG: прямой вход Telegram молчит ({err}) — иду через Cloudflare"));
        }
    } else {
        note_ws_success(slot);
        let now = Instant::now();
        slot.idle.extend(ok.into_iter().map(|ws| (ws, now)));
        drop(pool);
        if std::mem::replace(&mut sh.cf().direct_down, false) {
            sh.log("TG: прямой вход Telegram снова работает".to_string());
        }
    }
}

// Раз в 5 с выкидываем старые/мёртвые соединения и доливаем пул
async fn maintenance(sh: Arc<Shared>) {
    loop {
        tokio::time::sleep(POOL_CHECK_INTERVAL).await;
        let keys: Vec<PoolKey> = {
            let mut pool = sh.pool();
            let now = Instant::now();
            let mut active = Vec::new();
            for (key, slot) in pool.iter_mut() {
                if slot.used.is_none_or(|t| now.duration_since(t) > POOL_IDLE) {
                    slot.idle.clear();
                    continue;
                }
                slot.idle
                    .retain_mut(|(ws, created)| now.duration_since(*created) < POOL_MAX_AGE && ws_alive(ws));
                active.push(*key);
            }
            active
        };
        for k in keys {
            schedule_refill(&sh, k);
        }
    }
}

// ---------------------------------------------------------------------------
// Мосты с перешифровкой
// ---------------------------------------------------------------------------

struct SessionEnd {
    up: u64,
    down: u64,
    reason: String,
}

// клиент TCP ⇄ WS Telegram
async fn bridge_ws(
    client: TcpStream,
    ws: Ws,
    mut up: UpCrypto,
    mut down: DownCrypto,
    mut splitter: MsgSplitter,
) -> SessionEnd {
    let (mut cr, mut cw) = client.into_split();
    let (mut sink, mut stream) = ws.split();
    let (mut up_n, mut down_n) = (0u64, 0u64);

    let reason = {
        let to_ws = async {
            let mut buf = vec![0u8; READ_BUF];
            loop {
                let n = match cr.read(&mut buf).await {
                    Ok(0) => {
                        if let Some(tail) = splitter.flush() {
                            let _ = sink.send(Message::Binary(tail)).await;
                        }
                        return "клиент закрыл".to_string();
                    }
                    Ok(n) => n,
                    Err(e) => return format!("клиент: {e}"),
                };
                up_n += n as u64;
                let mut data = buf[..n].to_vec();
                up.clt_dec.apply_keystream(&mut data);
                let plain = data.clone();
                up.tg_enc.apply_keystream(&mut data);
                let parts = splitter.split(&data, &plain);
                if parts.is_empty() {
                    continue;
                }
                for part in parts {
                    if let Err(e) = sink.feed(Message::Binary(part)).await {
                        return format!("WS: {e}");
                    }
                }
                if let Err(e) = sink.flush().await {
                    return format!("WS: {e}");
                }
            }
        };
        let from_ws = async {
            while let Some(msg) = stream.next().await {
                let mut data = match msg {
                    Ok(Message::Binary(d)) => d,
                    Ok(Message::Text(t)) => t.into_bytes(),
                    Ok(Message::Close(_)) => return "WS закрыт сервером".to_string(),
                    Ok(_) => continue,
                    Err(e) => return format!("WS: {e}"),
                };
                down_n += data.len() as u64;
                down.tg_dec.apply_keystream(&mut data);
                down.clt_enc.apply_keystream(&mut data);
                if let Err(e) = cw.write_all(&data).await {
                    return format!("клиент: {e}");
                }
            }
            "WS закрыт".to_string()
        };
        tokio::select! {
            r = to_ws => r,
            r = from_ws => r,
        }
    };

    let _ = timeout(CLOSE_TIMEOUT, sink.close()).await;
    let _ = timeout(CLOSE_TIMEOUT, cw.shutdown()).await;
    SessionEnd { up: up_n, down: down_n, reason }
}

// клиент TCP ⇄ TCP до DC
async fn bridge_tcp(
    client: TcpStream,
    remote: TcpStream,
    mut up: UpCrypto,
    mut down: DownCrypto,
) -> SessionEnd {
    let (mut cr, mut cw) = client.into_split();
    let (mut rr, mut rw) = remote.into_split();
    let (mut up_n, mut down_n) = (0u64, 0u64);

    let reason = {
        let to_dc = async {
            let mut buf = vec![0u8; READ_BUF];
            loop {
                let n = match cr.read(&mut buf).await {
                    Ok(0) => return "клиент закрыл".to_string(),
                    Ok(n) => n,
                    Err(e) => return format!("клиент: {e}"),
                };
                up_n += n as u64;
                let d = &mut buf[..n];
                up.clt_dec.apply_keystream(d);
                up.tg_enc.apply_keystream(d);
                if let Err(e) = rw.write_all(d).await {
                    return format!("DC: {e}");
                }
            }
        };
        let from_dc = async {
            let mut buf = vec![0u8; READ_BUF];
            loop {
                let n = match rr.read(&mut buf).await {
                    Ok(0) => return "DC закрыл".to_string(),
                    Ok(n) => n,
                    Err(e) => return format!("DC: {e}"),
                };
                down_n += n as u64;
                let d = &mut buf[..n];
                down.tg_dec.apply_keystream(d);
                down.clt_enc.apply_keystream(d);
                if let Err(e) = cw.write_all(d).await {
                    return format!("клиент: {e}");
                }
            }
        };
        tokio::select! {
            r = to_dc => r,
            r = from_dc => r,
        }
    };

    let _ = timeout(CLOSE_TIMEOUT, rw.shutdown()).await;
    let _ = timeout(CLOSE_TIMEOUT, cw.shutdown()).await;
    SessionEnd { up: up_n, down: down_n, reason }
}

// Прямой TCP до DC с паузой после неудач (как _tcp_fallback)
async fn tcp_fallback(
    sh: &Shared,
    label: &str,
    dst: &'static str,
    relay_init: &[u8; HANDSHAKE_LEN],
) -> Option<TcpStream> {
    {
        let mut tcp = sh.tcp();
        if tcp.connecting.contains(dst)
            || tcp.retry_after.get(dst).is_some_and(|t| Instant::now() < *t)
        {
            return None;
        }
        tcp.connecting.insert(dst);
    }
    let res = async {
        let mut s = tcp_connect(dst, 443).await?;
        timeout(SEND_INIT_TIMEOUT, s.write_all(relay_init))
            .await
            .map_err(|_| anyhow!("таймаут записи"))??;
        anyhow::Ok(s)
    }
    .await;

    let mut tcp = sh.tcp();
    tcp.connecting.remove(dst);
    match res {
        Ok(s) => {
            tcp.failures.remove(dst);
            tcp.retry_after.remove(dst);
            Some(s)
        }
        Err(e) => {
            let f = tcp.failures.entry(dst).or_insert(0);
            *f += 1;
            let d = backoff(TCP_BACKOFF_INITIAL, *f, 7);
            tcp.retry_after.insert(dst, Instant::now() + d);
            drop(tcp);
            sh.log(format!(
                "{label} TCP до {dst} не удался: {e}; повтор через {}с",
                d.as_secs()
            ));
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Обработка клиента
// ---------------------------------------------------------------------------

async fn drain_bad(client: &mut TcpStream) {
    let _ = timeout(BAD_DRAIN_TIMEOUT, async {
        let mut left = BAD_DRAIN_LIMIT;
        let mut buf = [0u8; 4096];
        while left > 0 {
            let want = left.min(buf.len());
            match client.read(&mut buf[..want]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left -= n,
            }
        }
    })
    .await;
}

async fn handle_client(sh: Arc<Shared>, mut client: TcpStream, peer: SocketAddr) {
    let label = format!("TG:{}", peer.port());
    let _ = client.set_nodelay(true);

    let mut init = [0u8; HANDSHAKE_LEN];
    match timeout(INIT_TIMEOUT, client.read_exact(&mut init)).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => return, // ушёл до рукопожатия
        Err(_) => {
            if bad_handshake_log_allowed() {
                sh.log(format!("{label} таймаут рукопожатия"));
            }
            return;
        }
    }
    let Some(ci) = parse_client_init(&init, &sh.secret) else {
        if bad_handshake_log_allowed() {
            sh.log(format!("{label} неверный секрет или протокол"));
        }
        drain_bad(&mut client).await;
        return;
    };

    // тестовые DC приходят как 10000+N
    let mut dc = ci.dc;
    let is_test = dc >= 10000;
    if is_test {
        dc -= 10000;
    }
    let is_media = ci.is_media;
    let dc_idx = if is_media { (dc as i16).wrapping_neg() } else { dc as i16 };
    let tag = dc_tag(dc, is_media, is_test);

    let relay_init = generate_relay_init(ci.proto_tag, dc_idx);
    let (up, down) = build_crypto(&ci.prekey_iv, &sh.secret, &relay_init);
    let started = Instant::now();

    // 1) WebSocket до Telegram: из пула или свежий; 2) WebSocket через Cloudflare.
    let mut why = String::new();
    let mut found: Option<(Ws, Route)> = None;
    if let Some(ip) = lookup(&DC_WS_REDIRECTS, dc) {
        let key: PoolKey = (dc, is_media, is_test);
        if let Some(mut ws) = pool_take(&sh, key) {
            match send_init(&mut ws, &relay_init).await {
                Ok(()) => found = Some((ws, Route::Pool)),
                Err(e) => why = format!("WS: {e}"),
            }
        } else if pool_troubled(&sh, key) {
            // Прямой вход молчит — его проверяет пополнение пула, а клиент ждать не должен.
            why = "прямой вход молчит".into();
        } else {
            let path = if is_test { WS_PATH_TEST } else { WS_PATH };
            match first_ws(&sh, key, ip, path, !is_test).await {
                Ok(x) => found = send_or_none(x, &relay_init, &mut why).await,
                Err(e) => why = format!("WS: {e}"),
            }
        }
    }
    if found.is_none() && !is_test && lookup(&DC_DEFAULT_IPS, dc).is_some() {
        match cf_connect(&sh, dc).await {
            Ok(ws) => found = send_or_none((ws, Route::Cloudflare), &relay_init, &mut why).await,
            Err(e) => why = format!("{why}{}{e}", if why.is_empty() { "" } else { "; " }),
        }
    }
    if let Some((ws, route)) = found {
        sh.log(format!("{label} {tag} → WS ({})", route.name()));
        let link = if route == Route::Cloudflare { Link::Cloudflare } else { Link::Direct };
        let _on = Active::new(link, lookup(&DC_WS_REDIRECTS, dc).is_some());
        let end = bridge_ws(client, ws, up, down, MsgSplitter::new(ci.proto_tag)).await;
        log_end(&sh, &label, &tag, "WS", &end, started);
        return;
    }

    // 3) Запасной путь — прямой TCP до DC
    let table: &[(u32, &'static str)] = if is_test { &DC_TEST_IPS } else { &DC_DEFAULT_IPS };
    let remote = match lookup(table, dc) {
        Some(dst) => tcp_fallback(&sh, &label, dst, &relay_init).await,
        None => None,
    };
    let Some(remote) = remote else {
        if note_unreachable(&sh) {
            sh.log(format!("{label} {tag}: Telegram недоступен ({why})"));
        }
        return;
    };
    sh.log(format!("{label} {tag} → TCP ({why})"));
    let on = Active::new(Link::Direct, false);
    let end = bridge_tcp(client, remote, up, down).await;
    drop(on);
    if end.down == 0 {
        note_unreachable(&sh); // соединение приняли, но не ответили — такую связь рабочей не считаем
    }
    log_end(&sh, &label, &tag, "TCP", &end, started);
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Pool,
    New,
    Cloudflare,
}
impl Route {
    fn name(self) -> &'static str {
        match self {
            Route::Pool => "пул",
            Route::New => "новое",
            Route::Cloudflare => "Cloudflare",
        }
    }
}

async fn send_init(ws: &mut Ws, relay_init: &[u8; HANDSHAKE_LEN]) -> anyhow::Result<()> {
    timeout(SEND_INIT_TIMEOUT, ws.send(Message::Binary(relay_init.to_vec())))
        .await
        .map_err(|_| anyhow!("таймаут init"))??;
    Ok(())
}

async fn send_or_none(
    (mut ws, route): (Ws, Route),
    relay_init: &[u8; HANDSHAKE_LEN],
    why: &mut String,
) -> Option<(Ws, Route)> {
    match send_init(&mut ws, relay_init).await {
        Ok(()) => Some((ws, route)),
        Err(e) => {
            *why = format!("WS: {e}");
            None
        }
    }
}

/// Прямой вход, а если он не ответил за DIRECT_HEAD_START — одновременно и Cloudflare: кто первый.
async fn first_ws(sh: &Arc<Shared>, key: PoolKey, ip: &str, path: &str, cf: bool) -> anyhow::Result<(Ws, Route)> {
    let (dc, is_media, _) = key;
    let domains = ws_domains(dc, is_media);
    let direct = async {
        let r = timeout(DIRECT_WS_TIMEOUT, ws_connect_any(ip, &domains, path))
            .await
            .unwrap_or_else(|_| Err(anyhow!("таймаут WS")));
        let mut pool = sh.pool();
        let slot = pool.entry(key).or_default();
        match r {
            Ok(ws) => {
                note_ws_success(slot);
                Ok((ws, Route::New))
            }
            Err(e) => {
                note_ws_failure(slot);
                Err(e)
            }
        }
    };
    if !cf {
        return direct.await;
    }
    tokio::pin!(direct);
    if let Ok(r) = timeout(DIRECT_HEAD_START, &mut direct).await {
        return r;
    }
    let spare = async { cf_connect(sh, dc).await.map(|ws| (ws, Route::Cloudflare)) };
    tokio::pin!(spare);
    tokio::select! {
        r = &mut direct => match r { Ok(x) => Ok(x), Err(_) => spare.await },
        r = &mut spare => match r { Ok(x) => Ok(x), Err(_) => direct.await },
    }
}

fn log_end(sh: &Shared, label: &str, tag: &str, kind: &str, end: &SessionEnd, started: Instant) {
    sh.log(format!(
        "{label} {tag} {kind} закрыт ({}): ↑{} ↓{} за {:.1}с",
        end.reason,
        human_bytes(end.up),
        human_bytes(end.down),
        started.elapsed().as_secs_f64()
    ));
}

fn bind_listener(port: u16) -> std::io::Result<TcpListener> {
    let sock = TcpSocket::new_v4()?;
    // принятые сокеты наследуют размеры буферов
    let _ = sock.set_recv_buffer_size(SOCK_BUF);
    let _ = sock.set_send_buffer_size(SOCK_BUF);
    sock.bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into())?;
    sock.listen(1024)
}

/// Запускает прокси на 127.0.0.1:port и работает, пока `shutdown` не станет true.
/// Сколько клиентов прокси обслуживается одновременно (Telegram открывает их десятки, не сотни).
const MAX_CLIENTS: usize = 256;

/// Неудачные рукопожатия — в журнал не чаще 5 строк в минуту: иначе чужой процесс мог бы забить журнал.
fn bad_handshake_log_allowed() -> bool {
    use std::sync::atomic::AtomicU64;
    static WINDOW: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let minute = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() / 60).unwrap_or(0);
    if WINDOW.swap(minute, Ordering::Relaxed) != minute {
        COUNT.store(0, Ordering::Relaxed);
    }
    COUNT.fetch_add(1, Ordering::Relaxed) < 5
}

pub async fn run(
    cfg: TgConfig,
    mut shutdown: watch::Receiver<bool>,
    log: Arc<dyn Fn(String) + Send + Sync>,
) -> anyhow::Result<()> {
    let secret = parse_secret(&cfg.secret_hex)?;
    let listener = bind_listener(cfg.port)
        .with_context(|| format!("не удалось занять 127.0.0.1:{}", cfg.port))?;
    log(format!("TG-прокси слушает 127.0.0.1:{}", cfg.port));

    LINK.store(Link::Unknown as u8, Ordering::Relaxed);
    let (stop_tx, stop_rx) = watch::channel(false);
    let sh = Arc::new(Shared {
        secret,
        log,
        pool: Mutex::new(HashMap::new()),
        tcp: Mutex::new(TcpBackoff::default()),
        cf: Mutex::new(Cf { domains: CF_DOMAINS.iter().filter_map(|d| cf_decode(d)).collect(), ..Cf::default() }),
        stop: stop_rx,
    });

    // прогрев пула для DC с WS-входом
    for (dc, _) in DC_WS_REDIRECTS {
        for is_media in [false, true] {
            // Первые 10 минут пул держится и без клиента: Telegram обычно подключается сразу после запуска.
            sh.pool().entry((dc, is_media, false)).or_default().used = Some(Instant::now());
            schedule_refill(&sh, (dc, is_media, false));
        }
    }
    let maint = tokio::spawn(maintenance(sh.clone()));

    let mut clients = JoinSet::new();
    loop {
        if *shutdown.borrow_and_update() {
            break;
        }
        tokio::select! {
            r = shutdown.changed() => {
                if r.is_err() {
                    break;
                }
            }
            acc = listener.accept() => match acc {
                Ok((stream, peer)) => {
                    // Не больше MAX_CLIENTS соединений сразу: любой процесс на ПК может открыть их тысячи.
                    if clients.len() >= MAX_CLIENTS {
                        drop(stream);
                        continue;
                    }
                    clients.spawn(handle_client(sh.clone(), stream, peer));
                }
                Err(e) => {
                    sh.log(format!("TG-прокси: ошибка accept: {e}"));
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            },
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
        }
    }

    let _ = stop_tx.send(true);
    maint.abort();
    drop(listener);
    clients.shutdown().await;
    sh.pool().clear();
    sh.log("TG-прокси остановлен".to_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Тесты
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET_HEX: &str = "00112233445566778899aabbccddeeff";

    fn secret() -> [u8; 16] {
        parse_secret(SECRET_HEX).unwrap()
    }

    /// Клиентская сторона obfuscated2 (как у Telegram Desktop с dd-секретом).
    struct FakeClient {
        enc: Aes256Ctr,
        dec: Aes256Ctr,
    }

    impl FakeClient {
        fn new(rnd: [u8; 64], tag: [u8; 4], dc_idx: i16, secret: &[u8]) -> (Self, [u8; 64]) {
            let mut plain = rnd;
            plain[PROTO_TAG_POS..PROTO_TAG_POS + 4].copy_from_slice(&tag);
            plain[DC_IDX_POS..DC_IDX_POS + 2].copy_from_slice(&dc_idx.to_le_bytes());
            let mut enc = ctr_cipher(&sha256_key(&plain[8..40], secret), &plain[40..56]);
            let mut ct = plain;
            enc.apply_keystream(&mut ct);
            let mut packet = plain;
            packet[56..].copy_from_slice(&ct[56..]);

            let mut rev = [0u8; 48];
            rev.copy_from_slice(&plain[8..56]);
            rev.reverse();
            let dec = ctr_cipher(&sha256_key(&rev[..32], secret), &rev[32..]);
            (Self { enc, dec }, packet)
        }
    }

    /// Сторона Telegram: разбирает наш init без секрета.
    struct FakeServer {
        dec: Aes256Ctr,
        enc: Aes256Ctr,
        tag: [u8; 4],
        dc_idx: i16,
    }

    impl FakeServer {
        fn accept(init: &[u8; 64]) -> Self {
            let mut dec = ctr_cipher(&init[8..40], &init[40..56]);
            let mut plain = *init;
            dec.apply_keystream(&mut plain);
            let mut rev = [0u8; 48];
            rev.copy_from_slice(&init[8..56]);
            rev.reverse();
            let enc = ctr_cipher(&rev[..32], &rev[32..]);
            Self {
                dec,
                enc,
                tag: [plain[56], plain[57], plain[58], plain[59]],
                dc_idx: i16::from_le_bytes([plain[60], plain[61]]),
            }
        }
    }

    fn sample_rnd() -> [u8; 64] {
        let mut r = [0u8; 64];
        for (i, b) in r.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        r
    }

    #[test]
    fn link_format() {
        assert_eq!(
            tg_link(1443, SECRET_HEX),
            "tg://proxy?server=127.0.0.1&port=1443&secret=dd00112233445566778899aabbccddeeff"
        );
        // секрет, скопированный из ссылки, не удваивает "dd"
        assert_eq!(tg_link(1443, "dd00112233445566778899AABBCCDDEEFF"), tg_link(1443, SECRET_HEX));
    }

    #[test]
    fn secret_generation_and_parsing() {
        let a = generate_secret();
        let b = generate_secret();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(parse_secret(&a).is_ok());
        assert!(parse_secret("abc").is_err());
        assert!(parse_secret("zz112233445566778899aabbccddeeff").is_err());
    }

    // Вектор посчитан отдельно: Python hashlib + `openssl enc -aes-256-ctr`
    #[test]
    fn known_vector_dc2_media_intermediate() {
        let pkt = hex::decode(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
             202122232425262728292a2b2c2d2e2f3031323334353637bc0e7366c3747a8e",
        )
        .unwrap();
        let init: [u8; 64] = pkt.try_into().unwrap();
        let ci = parse_client_init(&init, &secret()).expect("рукопожатие");
        assert_eq!(ci.dc, 2);
        assert!(ci.is_media);
        assert_eq!(ci.proto_tag, TAG_INTERMEDIATE);
        assert_eq!(&ci.prekey_iv[..], &init[8..56]);

        // другой секрет — отказ
        let wrong = parse_secret("ffeeddccbbaa99887766554433221100").unwrap();
        assert!(parse_client_init(&init, &wrong).is_none());
    }

    #[test]
    fn dc_extraction_all_tags() {
        for (tag, dc_idx) in [(TAG_ABRIDGED, 1i16), (TAG_INTERMEDIATE, -4), (TAG_SECURE, 5), (TAG_SECURE, -10003)] {
            let (_, init) = FakeClient::new(sample_rnd(), tag, dc_idx, &secret());
            let ci = parse_client_init(&init, &secret()).unwrap();
            assert_eq!(ci.proto_tag, tag);
            assert_eq!(ci.dc, u32::from(dc_idx.unsigned_abs()));
            assert_eq!(ci.is_media, dc_idx < 0);
        }
    }

    #[test]
    fn relay_init_is_valid() {
        for _ in 0..200 {
            let init = generate_relay_init(TAG_SECURE, -2);
            assert_ne!(init[0], 0xef);
            assert!(!RESERVED_STARTS.contains(&[init[0], init[1], init[2], init[3]]));
            assert_ne!(&init[4..8], &[0u8; 4]);
            let srv = FakeServer::accept(&init);
            assert_eq!(srv.tag, TAG_SECURE);
            assert_eq!(srv.dc_idx, -2);
        }
    }

    #[test]
    fn round_trip_through_proxy() {
        let s = secret();
        let (mut client, init) = FakeClient::new(sample_rnd(), TAG_INTERMEDIATE, 2, &s);
        let ci = parse_client_init(&init, &s).unwrap();
        let relay_init = generate_relay_init(ci.proto_tag, ci.dc as i16);
        let (mut up, mut down) = build_crypto(&ci.prekey_iv, &s, &relay_init);
        let mut server = FakeServer::accept(&relay_init);
        assert_eq!(server.dc_idx, 2);
        assert_eq!(server.tag, TAG_INTERMEDIATE);

        // клиент → прокси → Telegram, несколькими кусками
        for msg in [&b"hello telegram"[..], &[7u8; 1000][..], b"x"] {
            let mut data = msg.to_vec();
            client.enc.apply_keystream(&mut data);
            up.clt_dec.apply_keystream(&mut data);
            up.tg_enc.apply_keystream(&mut data);
            server.dec.apply_keystream(&mut data);
            assert_eq!(data, msg);
        }
        // Telegram → прокси → клиент
        for msg in [&b"answer"[..], &[9u8; 4096][..]] {
            let mut data = msg.to_vec();
            server.enc.apply_keystream(&mut data);
            down.tg_dec.apply_keystream(&mut data);
            down.clt_enc.apply_keystream(&mut data);
            client.dec.apply_keystream(&mut data);
            assert_eq!(data, msg);
        }
    }

    #[test]
    fn splitter_intermediate() {
        let mut sp = MsgSplitter::new(TAG_INTERMEDIATE);
        let mut stream = Vec::new();
        for len in [8u32, 4, 12] {
            stream.extend_from_slice(&len.to_le_bytes());
            stream.extend(std::iter::repeat(len as u8).take(len as usize));
        }
        // шифротекст для проверки берём «как есть» — режем по открытому тексту
        let parts = sp.split(&stream[..5], &stream[..5]);
        assert!(parts.is_empty());
        let parts = sp.split(&stream[5..], &stream[5..]);
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), vec![12, 8, 16]);
        assert_eq!(parts.concat(), stream);
        assert!(sp.flush().is_none());

        // quick-ack бит в длине игнорируется
        let mut sp = MsgSplitter::new(TAG_SECURE);
        let mut pkt = (0x8000_0004u32).to_le_bytes().to_vec();
        pkt.extend_from_slice(&[1, 2, 3, 4, 5]);
        let parts = sp.split(&pkt, &pkt);
        assert_eq!(parts, vec![pkt[..8].to_vec()]);
        assert_eq!(sp.flush(), Some(vec![5]));
    }

    #[test]
    fn splitter_abridged_and_disable() {
        let mut sp = MsgSplitter::new(TAG_ABRIDGED);
        let mut stream = vec![0x02u8];
        stream.extend_from_slice(&[1; 8]);
        stream.extend_from_slice(&[0x7f, 0x01, 0x00, 0x00]);
        stream.extend_from_slice(&[2; 4]);
        stream.extend_from_slice(&[0x81]); // quick-ack, 4 байта
        stream.extend_from_slice(&[3; 4]);
        let parts = sp.split(&stream, &stream);
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), vec![9, 8, 5]);

        // нулевая длина — нарезка отключается, дальше всё насквозь
        let parts = sp.split(&[0x00, 9, 9], &[0x00, 9, 9]);
        assert_eq!(parts, vec![vec![0x00, 9, 9]]);
        assert_eq!(sp.split(&[1, 2], &[1, 2]), vec![vec![1, 2]]);
    }

    #[test]
    fn domains_and_tables() {
        assert_eq!(ws_domains(2, false), vec!["kws2.web.telegram.org"]);
        assert_eq!(ws_domains(4, true), vec!["kws4-1.web.telegram.org", "kws4.web.telegram.org"]);
        assert_eq!(ws_domains(203, false), vec!["kws2.web.telegram.org"]);
        assert_eq!(lookup(&DC_DEFAULT_IPS, 203), Some("91.105.192.100"));
        assert_eq!(lookup(&DC_WS_REDIRECTS, 1), None);
        assert_eq!(backoff(TCP_BACKOFF_INITIAL, 1, 7), Duration::from_secs(30));
        assert_eq!(backoff(TCP_BACKOFF_INITIAL, 20, 7), Duration::from_secs(3600));
        assert_eq!(human_bytes(1536), "1.5KB");
    }

    #[test]
    fn cloudflare_domains() {
        let all: Vec<String> = CF_DOMAINS.iter().filter_map(|d| cf_decode(d)).collect();
        assert_eq!(all.len(), CF_DOMAINS.len());
        assert_eq!(all[0], "pclead.co.uk");
        assert_eq!(cf_parse_list("virkgj.com\r\n# прим\n<html>.com\nvirkgj.com\n-a.com\n\n"), vec!["pclead.co.uk"]);

        let mut cf = Cf { domains: all.clone(), ..Cf::default() };
        assert_eq!(cf.candidates(2).len(), CF_TRIES);
        cf.by_dc.insert(2, all[7].clone());
        let c = cf.candidates(2);
        assert_eq!(c[0], all[7]);
        assert_eq!(c.iter().filter(|d| **d == all[7]).count(), 1);
        // домен убрали из списка — больше не первый
        cf.domains.remove(7);
        assert!(!cf.candidates(2).contains(&all[7]));
    }

    #[test]
    fn link_label_is_steady() {
        let (unknown, direct, cf, fail) = (Link::Unknown as u8, Link::Direct as u8, Link::Cloudflare as u8, Link::Fail as u8);
        assert_eq!(next_link(unknown, Link::Cloudflare, false), cf); // пока больше ничего нет
        assert_eq!(next_link(cf, Link::Direct, true), direct);
        assert_eq!(next_link(direct, Link::Cloudflare, false), direct); // DC1 в обычной сети надпись не меняет
        assert_eq!(next_link(direct, Link::Cloudflare, true), cf);
        assert_eq!(next_link(fail, Link::Cloudflare, false), cf);
    }

    #[test]
    fn run_future_is_send() {
        fn assert_send<T: Send>(_: &T) {}
        let (_tx, rx) = watch::channel(false);
        let log: Log = Arc::new(|_| {});
        let fut = run(TgConfig { port: 0, secret_hex: SECRET_HEX.into() }, rx, log);
        assert_send(&fut);
    }

    #[tokio::test]
    async fn run_stops_on_shutdown() {
        let (tx, rx) = watch::channel(false);
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let l2 = lines.clone();
        let log: Log = Arc::new(move |s| l2.lock().unwrap().push(s));
        // порт 0 — система выдаст свободный
        let h = tokio::spawn(run(TgConfig { port: 0, secret_hex: SECRET_HEX.into() }, rx, log));
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send(true).unwrap();
        timeout(Duration::from_secs(5), h).await.unwrap().unwrap().unwrap();
        assert!(lines.lock().unwrap().iter().any(|l| l.contains("остановлен")));
    }

    #[tokio::test]
    async fn bad_secret_rejected() {
        let (_tx, rx) = watch::channel(false);
        let log: Log = Arc::new(|_| {});
        assert!(run(TgConfig { port: 0, secret_hex: "123".into() }, rx, log).await.is_err());
    }

    // Живая проверка WS до Telegram: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn live_ws_connect() {
        crate::checks::install_tls();
        let ws = ws_connect("149.154.167.220", "kws2.web.telegram.org", WS_PATH, true).await;
        assert!(ws.is_ok(), "{:?}", ws.err());
    }

    // Живой сквозной тест: req_pq_multi через прокси (по умолчанию DC2 — WS, DC1 — Cloudflare; другие — TUBE_TEST_DC="2,4")
    #[tokio::test]
    #[ignore]
    async fn live_req_pq() {
        crate::checks::install_tls();
        let port = 21443;
        let (tx, rx) = watch::channel(false);
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let l2 = lines.clone();
        let log: Log = Arc::new(move |s| l2.lock().unwrap().push(s));
        let h = tokio::spawn(run(TgConfig { port, secret_hex: SECRET_HEX.into() }, rx, log));
        tokio::time::sleep(Duration::from_millis(200)).await;

        let dcs = std::env::var("TUBE_TEST_DC").unwrap_or_else(|_| "2,1".into());
        for dc in dcs.split(',').map(|d| d.trim().parse::<i16>().unwrap()) {
            println!("DC{dc}");
            let mut rnd = [0u8; 64];
            rand::thread_rng().fill_bytes(&mut rnd);
            let (mut cl, init) = FakeClient::new(rnd, TAG_INTERMEDIATE, dc, &secret());
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(&init).await.unwrap();

            let mut nonce = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut nonce);
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mut msg = Vec::new();
            msg.extend_from_slice(&40u32.to_le_bytes());
            msg.extend_from_slice(&[0u8; 8]);
            msg.extend_from_slice(&(secs << 32).to_le_bytes());
            msg.extend_from_slice(&20u32.to_le_bytes());
            msg.extend_from_slice(&0xbe7e8ef1u32.to_le_bytes());
            msg.extend_from_slice(&nonce);
            cl.enc.apply_keystream(&mut msg);
            s.write_all(&msg).await.unwrap();

            let mut len = [0u8; 4];
            timeout(Duration::from_secs(20), s.read_exact(&mut len)).await.unwrap().unwrap();
            cl.dec.apply_keystream(&mut len);
            let n = u32::from_le_bytes(len) as usize;
            let mut body = vec![0u8; n];
            s.read_exact(&mut body).await.unwrap();
            cl.dec.apply_keystream(&mut body);
            assert_eq!(&body[20..24], &0x05162463u32.to_le_bytes(), "resPQ от DC{dc}");
            assert_eq!(&body[24..40], &nonce);
        }
        tx.send(true).unwrap();
        h.await.unwrap().unwrap();
        for l in lines.lock().unwrap().iter() {
            println!("{l}");
        }
    }
}
