//! Настройки и результаты подбора: %APPDATA%\Tube DPI\settings.json (запись через временный файл).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::strategies::Options;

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
    /// Время последнего провала стратегии (unix, с) — такие уходят в конец очереди на сутки.
    pub failed_at: HashMap<String, u64>,
    pub video_host: Option<String>,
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
            failed_at: HashMap::new(),
            video_host: None,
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

    pub fn mark_good(&mut self, id: &str) {
        self.good.retain(|s| s != id);
        self.good.insert(0, id.to_string());
        self.good.truncate(8);
        self.failed_at.remove(id);
    }

    pub fn mark_failed(&mut self, id: &str) {
        self.failed_at.insert(id.to_string(), now());
    }

    /// Порядок подбора: удачные раньше, свежие провалы (за сутки) в конце.
    pub fn order(&self, all: &[String]) -> Vec<String> {
        let day_ago = now().saturating_sub(24 * 3600);
        let mut out: Vec<String> = self.good.iter().filter(|g| all.contains(g)).cloned().collect();
        let recent_fail = |s: &String| self.failed_at.get(s).is_some_and(|t| *t > day_ago);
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

    #[test]
    fn order_good_first_failed_last() {
        let mut s = Settings::default();
        let all: Vec<String> = ["a", "b", "c", "d"].iter().map(|x| x.to_string()).collect();
        s.mark_good("c");
        s.mark_failed("a");
        assert_eq!(s.order(&all), vec!["c", "b", "d", "a"]);
    }
}
