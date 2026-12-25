//! Журнал работы: файлы по дням с датой и временем, которые переживают перезапуск программы и Windows, и сводка
//! проблем — одинаковые ошибки складываются в одну строку со счётчиком, первым и последним разом.
//!
//! Программа пишет в `%APPDATA%\com.tube.dpi.desktop\journal\tube-ГГГГ-ММ-ДД.log`, служба — в
//! `<папка движка>\journal\service-ГГГГ-ММ-ДД.log` (читать может любой пользователь). Хранится 14 дней и не больше
//! 20 МБ. Файл `session.json` отмечает, что программа работает: не закрылась как следует — при следующем запуске
//! это видно в журнале (сбой, а не выключение ПК).

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    /// Отметка в строке журнала (в окне и в канале службы): по ней уровень узнаётся обратно.
    pub fn mark(self) -> &'static str {
        match self {
            Level::Info => "",
            Level::Warn => "⚠ ",
            Level::Error => "✖ ",
        }
    }

    fn word(self) -> &'static str {
        match self {
            Level::Info => "инфо  ",
            Level::Warn => "внимание",
            Level::Error => "ОШИБКА",
        }
    }

    /// Уровень строки «ЧЧ:ММ:СС ✖ текст» (или без времени).
    pub fn of_line(line: &str) -> Level {
        let text = strip_time(line);
        if text.starts_with('✖') {
            Level::Error
        } else if text.starts_with('⚠') {
            Level::Warn
        } else {
            Level::Info
        }
    }
}

/// Строка без «ЧЧ:ММ:СС » в начале.
pub fn strip_time(line: &str) -> &str {
    let b = line.as_bytes();
    if b.len() > 9 && b[2] == b':' && b[5] == b':' && b[8] == b' ' && b[..2].iter().all(u8::is_ascii_digit) {
        &line[9..]
    } else {
        line
    }
}

const KEEP_DAYS: u64 = 14;
const TOTAL_MAX: u64 = 20 * 1024 * 1024;
/// Обычные строки пишутся, пока файл дня меньше; предупреждения и ошибки — ещё 2 МБ сверх.
const DAY_MAX: u64 = 5 * 1024 * 1024;
const DAY_MAX_PROBLEMS: u64 = DAY_MAX + 2 * 1024 * 1024;
const PROBLEMS_MAX: usize = 100;

/// Одинаковая проблема (без чисел в тексте) за всё время хранения.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Problem {
    key: String,
    pub text: String,
    pub level: Level,
    pub count: u64,
    /// Время по часам Windows, unix-секунды.
    pub first: u64,
    pub last: u64,
    pub version: String,
}

struct Journal {
    dir: PathBuf,
    prefix: String,
    file: Option<File>,
    day: String,
    size: u64,
    full: bool,
    problems: Vec<Problem>,
    saved: Option<std::time::Instant>,
    dirty: bool,
}

static JOURNAL: OnceLock<Mutex<Journal>> = OnceLock::new();

#[derive(Clone, Copy)]
struct Local {
    y: u16,
    mo: u16,
    d: u16,
    h: u16,
    mi: u16,
    s: u16,
    ms: u16,
}

fn local() -> Local {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    Local { y: t.wYear, mo: t.wMonth, d: t.wDay, h: t.wHour, mi: t.wMinute, s: t.wSecond, ms: t.wMilliseconds }
}

/// «ЧЧ:ММ:СС» — для строк в окне.
pub fn clock() -> String {
    let t = local();
    format!("{:02}:{:02}:{:02}", t.h, t.mi, t.s)
}

fn unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// «25.12 08:31» по местному времени.
pub fn stamp(unix_secs: u64) -> String {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let ticks = (unix_secs + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut loc: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 {
            return String::new();
        }
        format!("{:02}.{:02} {:02}:{:02}", loc.wDay, loc.wMonth, loc.wHour, loc.wMinute)
    }
}

/// Текст без чисел: «winws2 завершился: exit code: 10» и «…: 11» — одна проблема.
fn key_of(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().take(200) {
        if c.is_ascii_digit() {
            if !out.ends_with('#') {
                out.push('#');
            }
        } else {
            out.push(c);
        }
    }
    out
}

impl Journal {
    fn open(dir: &Path, prefix: &str) -> Self {
        let _ = std::fs::create_dir_all(dir);
        let problems = std::fs::read_to_string(dir.join(format!("{prefix}-problems.json")))
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<Problem>>(&t).ok())
            .unwrap_or_default();
        let mut j = Journal {
            dir: dir.to_path_buf(),
            prefix: prefix.to_string(),
            file: None,
            day: String::new(),
            size: 0,
            full: false,
            problems,
            saved: None,
            dirty: false,
        };
        let old = unix().saturating_sub(KEEP_DAYS * 86_400);
        j.problems.retain(|p| p.last >= old);
        j
    }

    /// Файлы журнала этого писателя, новые — первыми.
    fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                n.strip_prefix(&self.prefix).and_then(|r| r.strip_prefix('-')).and_then(|r| r.strip_suffix(".log")).is_some_and(|d| {
                    d.len() == 10 && d.chars().all(|c| c.is_ascii_digit() || c == '-')
                })
            })
            .collect();
        v.sort();
        v.reverse();
        v
    }

    fn cleanup(&self) {
        let mut total = 0;
        for (i, p) in self.files().into_iter().enumerate() {
            total += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            // Файл сегодняшнего дня остаётся всегда.
            if i > 0 && (i as u64 >= KEEP_DAYS || total > TOTAL_MAX) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    fn write(&mut self, level: Level, text: &str) {
        let t = local();
        let day = format!("{}-{:02}-{:02}", t.y, t.mo, t.d);
        if self.file.is_none() || self.day != day {
            let path = self.dir.join(format!("{}-{day}.log", self.prefix));
            let new = !path.exists();
            self.file = std::fs::OpenOptions::new().create(true).append(true).open(&path).ok();
            self.size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            self.day = day;
            self.full = false;
            if new {
                // BOM: старый Блокнот иначе показывает кириллицу кракозябрами.
                if let Some(f) = self.file.as_mut() {
                    let _ = f.write_all("\u{feff}".as_bytes());
                }
            }
            self.cleanup();
        }
        let Some(f) = self.file.as_mut() else { return };
        let limit = if level == Level::Info { DAY_MAX } else { DAY_MAX_PROBLEMS };
        if self.size >= limit {
            if !self.full {
                self.full = true;
                let _ = f.write_all("… за день больше 5 МБ — дальше только предупреждения и ошибки\r\n".as_bytes());
            }
            return;
        }
        let line = format!("{:02}:{:02}:{:02}.{:03}  {}  {}\r\n", t.h, t.mi, t.s, t.ms, level.word(), text.replace('\n', " / ").replace('\r', ""));
        // Одной записью и без буфера: строка на диске, даже если программа тут же упадёт.
        if f.write_all(line.as_bytes()).is_ok() {
            self.size += line.len() as u64;
        } else {
            self.file = None;
        }
    }

    fn problem(&mut self, level: Level, text: &str) {
        let key = key_of(text);
        let now = unix();
        match self.problems.iter_mut().find(|p| p.key == key) {
            Some(p) => {
                p.count += 1;
                p.last = now;
                p.text = text.chars().take(300).collect();
                p.level = level;
                p.version = env!("CARGO_PKG_VERSION").into();
            }
            None => {
                self.problems.push(Problem {
                    key,
                    text: text.chars().take(300).collect(),
                    level,
                    count: 1,
                    first: now,
                    last: now,
                    version: env!("CARGO_PKG_VERSION").into(),
                });
                if self.problems.len() > PROBLEMS_MAX {
                    if let Some(i) = self.problems.iter().enumerate().min_by_key(|(_, p)| p.last).map(|(i, _)| i) {
                        self.problems.remove(i);
                    }
                }
            }
        }
        self.dirty = true;
        // Частая ошибка не должна переписывать файл каждую секунду.
        if self.saved.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            self.save_problems();
        }
    }

    fn save_problems(&mut self) {
        if !self.dirty {
            return;
        }
        let path = self.dir.join(format!("{}-problems.json", self.prefix));
        let tmp = path.with_extension("json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(&self.problems) {
            if std::fs::write(&tmp, json).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                self.dirty = false;
                self.saved = Some(std::time::Instant::now());
            }
        }
    }
}

/// Начать журнал: `prefix` — «tube» у программы, «service» у службы.
pub fn init(dir: &Path, prefix: &str) {
    let _ = JOURNAL.set(Mutex::new(Journal::open(dir, prefix)));
}

fn with<R>(f: impl FnOnce(&mut Journal) -> R) -> Option<R> {
    // Паника в другом потоке могла «отравить» блокировку — журнал нужен как раз тогда.
    JOURNAL.get().map(|j| f(&mut j.lock().unwrap_or_else(|e| e.into_inner())))
}

/// Строка в файл; предупреждения и ошибки — ещё и в сводку проблем.
pub fn write(level: Level, text: &str) {
    with(|j| {
        j.write(level, text);
        if level != Level::Info {
            j.problem(level, text);
        }
    });
}

/// Из обработчика паники: блокировку мог держать упавший поток — ждать её нельзя.
pub fn write_panic(text: &str) {
    if let Some(j) = JOURNAL.get() {
        let mut j = match j.try_lock() {
            Ok(j) => j,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(_) => return,
        };
        j.write(Level::Error, text);
        j.problem(Level::Error, text);
        j.save_problems();
    }
}

pub fn dir() -> Option<PathBuf> {
    with(|j| j.dir.clone())
}

/// Сводка проблем, свежие — первыми.
pub fn problems() -> Vec<Problem> {
    let mut v = with(|j| j.problems.clone()).unwrap_or_default();
    v.sort_by(|a, b| b.last.cmp(&a.last));
    v
}

/// Последние `max` строк файлов `prefix-*.log` из папки (для отчёта), не больше 256 КБ с конца каждого дня.
pub fn tail(dir: &Path, prefix: &str, max: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let probe = Journal::open_readonly(dir, prefix);
    let mut out: Vec<String> = Vec::new();
    for p in probe.files().into_iter().take(3) {
        let Ok(mut f) = File::open(&p) else { continue };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let from = len.saturating_sub(256 * 1024);
        let _ = f.seek(SeekFrom::Start(from));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<String> = text.trim_start_matches('\u{feff}').lines().skip(usize::from(from > 0)).map(str::to_string).collect();
        lines.insert(0, format!("— {} —", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
        lines.extend(out);
        out = lines;
        if out.len() >= max {
            break;
        }
    }
    let skip = out.len().saturating_sub(max);
    out.split_off(skip)
}

impl Journal {
    fn open_readonly(dir: &Path, prefix: &str) -> Self {
        Journal {
            dir: dir.to_path_buf(),
            prefix: prefix.into(),
            file: None,
            day: String::new(),
            size: 0,
            full: false,
            problems: Vec::new(),
            saved: None,
            dirty: false,
        }
    }
}

// ---------- Отметка «программа работает» ----------

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Session {
    pub version: String,
    pub pid: u32,
    pub started: u64,
    pub alive: u64,
    pub clean: bool,
}

/// Как закончился прошлый запуск.
#[derive(Debug, PartialEq, Eq)]
pub enum LastRun {
    First,
    Clean,
    /// Программа работала, когда закончился сеанс Windows (выключение, перезагрузка, выход).
    SessionEnded,
    /// Закрыта установщиком: теперь другая версия.
    Updated,
    /// Оборвалась сама или её сняли из диспетчера задач.
    Crashed { alive: u64 },
}

fn session_path() -> Option<PathBuf> {
    dir().map(|d| d.join("session.json"))
}

fn read_session(p: &Path) -> Option<Session> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn write_session(p: &Path, s: &Session) {
    let tmp = p.with_extension("json.tmp");
    if let Ok(json) = serde_json::to_string(s) {
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }
}

/// `shell_started` — когда началась работа проводника в этом сеансе Windows.
fn judge_last(prev: Option<&Session>, version: &str, shell_started: Option<u64>) -> LastRun {
    let Some(p) = prev else { return LastRun::First };
    if p.clean {
        LastRun::Clean
    } else if shell_started.is_some_and(|t| t >= p.alive) {
        LastRun::SessionEnded
    } else if p.version != version {
        LastRun::Updated
    } else {
        LastRun::Crashed { alive: p.alive }
    }
}

/// Начало работы: чем закончился прошлый запуск, и отметка о новом.
pub fn session_start(version: &str) -> LastRun {
    let Some(path) = session_path() else { return LastRun::First };
    let last = judge_last(read_session(&path).as_ref(), version, crate::system::shell_started());
    let now = unix();
    write_session(&path, &Session { version: version.into(), pid: std::process::id(), started: now, alive: now, clean: false });
    last
}

fn update_session(clean: bool) {
    if let Some(path) = session_path() {
        if let Some(mut s) = read_session(&path).filter(|s| s.pid == std::process::id()) {
            s.alive = unix();
            s.clean = clean;
            write_session(&path, &s);
        }
    }
}

/// Раз в минуту из сторожа.
pub fn heartbeat() {
    update_session(false);
    with(|j| j.save_problems());
}

/// Записать отложенную сводку проблем (перед завершением).
pub fn flush() {
    with(|j| j.save_problems());
}

/// Программа закрывается сама (выход, обновление).
pub fn session_end() {
    update_session(true);
    with(|j| j.save_problems());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tubedpi-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn same_problem_with_other_numbers_is_counted() {
        let dir = temp("count");
        let mut j = Journal::open(&dir, "tube");
        j.problem(Level::Error, "winws2 завершился: exit code: 10");
        j.problem(Level::Error, "winws2 завершился: exit code: 1");
        j.problem(Level::Warn, "сторож: не работает YouTube (1/2)");
        j.dirty = true;
        j.save_problems();
        let back = Journal::open(&dir, "tube");
        assert_eq!(back.problems.len(), 2);
        assert_eq!(back.problems[0].count, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn day_file_appends_and_limits_info_only() {
        let dir = temp("day");
        let mut j = Journal::open(&dir, "tube");
        j.write(Level::Info, "первая");
        drop(j);
        let mut j = Journal::open(&dir, "tube");
        j.write(Level::Info, "вторая\nстрока");
        j.size = DAY_MAX;
        j.write(Level::Info, "лишняя");
        j.write(Level::Error, "важная");
        let text = tail(&dir, "tube", 100).join("\n");
        assert!(text.contains("первая") && text.contains("вторая / строка") && text.contains("важная"));
        assert!(!text.contains("лишняя"));
        assert_eq!(tail(&dir, "tube", 2).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_files_are_removed_and_foreign_are_kept() {
        let dir = temp("old");
        std::fs::create_dir_all(&dir).unwrap();
        for d in 1..=20 {
            std::fs::write(dir.join(format!("tube-2020-01-{d:02}.log")), "x").unwrap();
        }
        std::fs::write(dir.join("tube-notes.log"), "x").unwrap();
        std::fs::write(dir.join("service-2020-01-01.log"), "x").unwrap();
        let mut j = Journal::open(&dir, "tube");
        j.write(Level::Info, "сегодня");
        assert_eq!(j.files().len(), KEEP_DAYS as usize);
        assert!(dir.join("tube-notes.log").exists() && dir.join("service-2020-01-01.log").exists());
        drop(j);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn last_run_verdicts() {
        let s = |clean| Session { version: "1".into(), pid: 1, started: 100, alive: 200, clean };
        assert_eq!(judge_last(None, "1", None), LastRun::First);
        assert_eq!(judge_last(Some(&s(true)), "1", Some(50)), LastRun::Clean);
        assert_eq!(judge_last(Some(&s(false)), "1", Some(300)), LastRun::SessionEnded);
        assert_eq!(judge_last(Some(&s(false)), "2", Some(50)), LastRun::Updated);
        assert_eq!(judge_last(Some(&s(false)), "1", Some(50)), LastRun::Crashed { alive: 200 });
    }

    #[test]
    fn level_is_read_back_from_line() {
        for l in [Level::Info, Level::Warn, Level::Error] {
            assert_eq!(Level::of_line(&format!("08:31:05 {}текст", l.mark())), l);
            assert_eq!(Level::of_line(&format!("{}текст", l.mark())), l);
        }
        assert_eq!(strip_time("08:31:05 ▶ запуск"), "▶ запуск");
        assert!(!stamp(1_798_000_000).is_empty());
    }
}
