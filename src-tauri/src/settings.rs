//! Настройки и результаты подбора: %APPDATA%\Tube DPI\settings.json (запись через временный файл).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::guard::Trust;
use crate::strategies::Options;

/// Что работало в одной сети: дома и на работе провайдеры фильтруют по-разному, и стратегии подходят разные.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkMemo {
    pub strategy: Option<String>,
    pub youtube_ws: crate::strategies::YoutubeWs,
    pub good: Vec<String>,
    pub trust: HashMap<String, Trust>,
    pub video_host: Option<String>,
    pub video_spare: Option<String>,
    /// Когда были в этой сети (unix, с): хранятся последние NETWORKS_MAX.
    pub seen: u64,
}

const NETWORKS_MAX: usize = 12;

/// Стратегии, с которыми YouTube и Discord работали у двух разных провайдеров (проверено браузером 25.12.2026), —
/// с них начинается первый подбор.
const FIRST: [&str; 9] = [
    "general (ALT13)",
    "general (ALT7)",
    "general (ALT9)",
    "general (FAKE TLS AUTO ALT)",
    "general (ALT5)",
    "general (EXP)",
    "general (SIMPLE FAKE)",
    "general (ALT14)",
    "general (ALT11)",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Выбранная стратегия (id .bat-файла).
    pub strategy: Option<String>,
    /// Включать обход при запуске приложения.
    pub enabled: bool,
    pub options: Options,
    /// Сторож: проверять YouTube раз в минуту и переподбирать стратегию при сбое.
    pub watchdog: bool,
    pub tg_enabled: bool,
    pub tg_port: u16,
    pub tg_secret: String,
    pub check_updates: bool,
    /// Ставить найденное обновление само (только установленная версия). По умолчанию выключено.
    pub auto_update: bool,
    /// Последние удачные стратегии (новые первыми) — с них начинается подбор.
    pub good: Vec<String>,
    /// Как долго стратегии работают в этой сети: проверенную сторож без веских причин не меняет (guard.rs).
    pub trust: HashMap<String, Trust>,
    /// Время последнего провала стратегии (unix, с) — такие уходят в конец очереди на сутки.
    pub failed_at: HashMap<String, u64>,
    /// Видеоузлы YouTube этой сети: основной (кэш провайдера) и запасной (Google за рубежом).
    pub video_host: Option<String>,
    pub video_spare: Option<String>,
    /// Результаты прежних проверок пересмотрены (см. `migrate`).
    pub ws_rechecked: bool,
    /// Сеть, к которой ПК подключён сейчас (system::network_id), и настройки для каждой знакомой сети.
    pub network: Option<String>,
    pub networks: HashMap<String, NetworkMemo>,
    /// Тема окна: system (как в Windows), light, dark или oled.
    pub theme: String,
    /// Запуск вместе с Windows включён: задача планировщика восстанавливается, если её удалило переустановка.
    pub autostart: bool,
    /// Выбранный режим IP-списка: обновление перезаписывает ipset-all.txt, режим возвращается при запуске.
    pub ipset: Option<crate::strategies::IpsetMode>,
    /// Версия, которая не встала: автообновление её больше не ставит (вручную — можно).
    pub skip_auto_update: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            strategy: None,
            enabled: false,
            options: Options::default(),
            watchdog: true,
            tg_enabled: false,
            tg_port: 1443,
            tg_secret: String::new(),
            check_updates: true,
            auto_update: false,
            good: Vec::new(),
            trust: HashMap::new(),
            failed_at: HashMap::new(),
            video_host: None,
            video_spare: None,
            ws_rechecked: false,
            network: None,
            networks: HashMap::new(),
            theme: "system".into(),
            autostart: false,
            ipset: None,
            skip_auto_update: None,
        }
    }
}

impl Settings {
    /// Оформление с учётом выбора пользователя: light, dark или oled («как в Windows» — light или dark).
    pub fn look(&self) -> &'static str {
        match self.theme.as_str() {
            "oled" => "oled",
            "dark" => "dark",
            "light" => "light",
            _ if crate::system::system_dark() => "dark",
            _ => "light",
        }
    }

    pub fn dark(&self) -> bool {
        self.look() != "light"
    }

    /// Повреждённый файл не затирается молча: он сохраняется рядом как settings.json.bad.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else { return Self::default() };
        match serde_json::from_str(&text) {
            Ok(s) => s,
            Err(_) => {
                let _ = std::fs::copy(path, path.with_extension("json.bad"));
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Во временный файл, на диск (sync), затем замена: при выключении питания остаётся прежний файл целиком,
        // а не обрезанный (обрезанный сбрасывался к настройкам по умолчанию — с новым секретом прокси Telegram).
        use std::io::Write;
        let tmp = path.with_extension("json.tmp");
        let Ok(json) = serde_json::to_string_pretty(self) else { return };
        let written = std::fs::File::create(&tmp).and_then(|mut f| {
            f.write_all(json.as_bytes())?;
            f.sync_all()
        });
        if written.is_ok() {
            let _ = std::fs::rename(&tmp, path);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// До 1.3 проверка принимала намеренный первый обрыв YouTube WS за сбой: подбор выключал обход для видео и
    /// отмечал рабочие стратегии провалившимися. Один раз вернуть режим по умолчанию и забыть эти провалы.
    pub fn migrate(&mut self) -> bool {
        if self.ws_rechecked {
            return false;
        }
        self.ws_rechecked = true;
        let mut changed = !self.failed_at.is_empty();
        self.failed_at.clear();
        if self.options.youtube_ws == crate::strategies::YoutubeWs::Disabled {
            self.options.youtube_ws = Options::default().youtube_ws;
            changed = true;
        }
        changed
    }

    /// Перейти в сеть `id`: запомнить настройки прежней, вернуть настройки новой. true — здесь уже были. В незнакомой
    /// сети стратегия остаётся (обычно подходит), а провалы и видеоузлы прежней сети забываются.
    pub fn enter_network(&mut self, id: &str) -> bool {
        let memo = NetworkMemo {
            strategy: self.strategy.clone(),
            youtube_ws: self.options.youtube_ws,
            good: self.good.clone(),
            trust: self.trust.clone(),
            video_host: self.video_host.clone(),
            video_spare: self.video_spare.clone(),
            seen: now(),
        };
        let Some(old) = self.network.replace(id.to_string()) else { return false };
        self.networks.insert(old, memo);
        self.failed_at.clear();
        let known = match self.networks.remove(id) {
            Some(m) => {
                self.strategy = m.strategy.or(self.strategy.take());
                self.options.youtube_ws = m.youtube_ws;
                self.good = m.good;
                self.trust = m.trust;
                self.video_host = m.video_host;
                self.video_spare = m.video_spare;
                true
            }
            None => {
                self.trust.clear();
                self.video_host = None;
                self.video_spare = None;
                false
            }
        };
        while self.networks.len() > NETWORKS_MAX {
            let Some(oldest) = self.networks.iter().min_by_key(|(_, m)| m.seen).map(|(k, _)| k.clone()) else { break };
            self.networks.remove(&oldest);
        }
        known
    }

    pub fn stable(&self, id: &str) -> bool {
        self.trust.get(id).is_some_and(Trust::stable)
    }

    pub fn mark_good(&mut self, id: &str) {
        self.good.retain(|s| s != id);
        self.good.insert(0, id.to_string());
        self.good.truncate(8);
        self.failed_at.remove(id);
    }

    pub fn mark_failed(&mut self, id: &str) {
        self.failed_at.insert(id.to_string(), now());
    }

    /// Кого пробовать вместо работающей, но не полностью: сначала FIRST — удачные раньше могли болеть тем же.
    pub fn alternatives(&self, all: &[String]) -> Vec<String> {
        let order = self.order(all);
        let mut out: Vec<String> = FIRST.iter().map(|s| s.to_string()).filter(|s| all.contains(s)).collect();
        out.extend(order.into_iter().filter(|s| !FIRST.contains(&s.as_str())));
        out.retain(|s| self.strategy.as_ref() != Some(s));
        out
    }

    /// Порядок подбора: удачные раньше, затем FIRST, свежие провалы (за сутки) в конце.
    pub fn order(&self, all: &[String]) -> Vec<String> {
        let day_ago = now().saturating_sub(24 * 3600);
        let recent_fail = |s: &String| self.failed_at.get(s).is_some_and(|t| *t > day_ago);
        let mut out: Vec<String> = self.good.iter().filter(|g| all.contains(g) && !recent_fail(g)).cloned().collect();
        let first: Vec<String> = FIRST.iter().map(|s| s.to_string()).filter(|s| all.contains(s) && !out.contains(s) && !recent_fail(s)).collect();
        out.extend(first);
        let fresh: Vec<String> = all.iter().filter(|s| !out.contains(s) && !recent_fail(s)).cloned().collect();
        out.extend(fresh);
        let rest: Vec<String> = all.iter().filter(|s| !out.contains(s)).cloned().collect();
        out.extend(rest);
        out
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Дом → работа → дом: у каждой сети своя стратегия и свой режим видео.
    #[test]
    fn each_network_keeps_its_strategy() {
        use crate::strategies::YoutubeWs;
        let mut s = Settings { strategy: Some("a".into()), good: vec!["a".into()], ..Default::default() };
        assert!(!s.enter_network("home") && s.strategy.as_deref() == Some("a"));
        assert!(!s.enter_network("work"));
        assert_eq!(s.strategy.as_deref(), Some("a"));
        s.strategy = Some("b".into());
        s.options.youtube_ws = YoutubeWs::WsFake;
        s.mark_failed("c");
        assert!(s.enter_network("home"));
        assert!(s.strategy.as_deref() == Some("a") && s.options.youtube_ws == Options::default().youtube_ws && s.failed_at.is_empty());
        assert!(s.enter_network("work"));
        assert!(s.strategy.as_deref() == Some("b") && s.options.youtube_ws == YoutubeWs::WsFake);
        for i in 0..40 {
            s.enter_network(&i.to_string());
        }
        assert!(s.networks.len() <= NETWORKS_MAX);
    }

    #[test]
    fn migrate_restores_ws_once() {
        let mut s: Settings = serde_json::from_str(r#"{"strategy":"general (ALT13)","options":{"youtube_ws":"disabled"},"failed_at":{"a":1}}"#).unwrap();
        assert!(s.migrate());
        assert!(s.failed_at.is_empty() && s.options.youtube_ws == Options::default().youtube_ws);
        s.options.youtube_ws = crate::strategies::YoutubeWs::Disabled;
        assert!(!s.migrate());
        assert!(s.options.youtube_ws == crate::strategies::YoutubeWs::Disabled);
    }

    #[test]
    fn order_good_first_failed_last() {
        let mut s = Settings::default();
        let all: Vec<String> = ["a", "b", "c", "d"].iter().map(|x| x.to_string()).collect();
        s.mark_good("c");
        s.mark_failed("a");
        assert_eq!(s.order(&all), vec!["c", "b", "d", "a"]);
    }
}
