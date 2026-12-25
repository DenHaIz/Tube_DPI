//! Запуск winws2.exe (zapret2) как дочернего процесса.
//! Процесс кладётся в Job Object с KILL_ON_JOB_CLOSE: если Tube DPI упадёт или его снимут
//! из диспетчера задач, winws2 завершится вместе с ним и не останется перехватывать трафик.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::journal::Level;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LOG_LINES: usize = 400;

pub type Log = Arc<Mutex<VecDeque<String>>>;

/// Сколько строк записано в журнал за всё время: служба отдаёт программе только новые строки.
static LOG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn log_seq() -> u64 {
    LOG_SEQ.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn push_log(log: &Log, line: impl Into<String>) {
    push_level(log, Level::Info, line);
}

/// Строка журнала: в окно — «ЧЧ:ММ:СС текст» (предупреждения и ошибки — с отметкой), в файл — с датой и уровнем.
pub fn push_level(log: &Log, level: Level, line: impl Into<String>) {
    let line = line.into();
    crate::journal::write(level, &line);
    push_line(log, format!("{} {}{line}", crate::journal::clock(), level.mark()));
}

/// Строка журнала службы (уже со временем и отметкой): в окно — как есть, в файл — с пометкой «служба».
fn push_service_line(log: &Log, line: String) {
    let level = Level::of_line(&line);
    crate::journal::write(level, &format!("служба: {}", crate::journal::strip_time(&line).trim_start_matches(['⚠', '✖', ' '])));
    push_line(log, line);
}

fn push_line(log: &Log, line: String) {
    let mut l = log.lock().unwrap();
    if l.len() >= LOG_LINES {
        l.pop_front();
    }
    l.push_back(line);
    LOG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Сообщение winws2 об ошибке (остальной его вывод — обычные строки).
fn winws2_level(line: &str) -> Level {
    let l = line.to_lowercase();
    if ["error", "failed", "cannot", "could not", "bad file", "invalid"].iter().any(|w| l.contains(w)) {
        Level::Error
    } else if l.contains("warning") {
        Level::Warn
    } else {
        Level::Info
    }
}

/// Служебные строки winws2 при каждом запуске (~30 штук: версия, загрузка списков) — в журнал не пишутся.
fn is_startup_noise(line: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "github version",
        "we have ",
        "Loading hostlist",
        "Loading ipset",
        "loading plain text list",
        "Loaded ",
        "LUA v",
        "JIT:",
        "windivert initialized",
    ];
    PREFIXES.iter().any(|p| line.starts_with(p))
}

pub struct Engine {
    child: Option<Child>,
    job: HANDLE,
    pub strategy: Option<String>,
    /// Номер запуска: растёт при каждом старте, по нему проверка понимает, к какому запуску относится.
    pub generation: u64,
    pub log: Log,
    /// Движок в службе (программа без прав): запуск и состояние — через канал.
    remote: Option<Remote>,
    /// Аргументы работающего winws2: тот же запуск ещё раз — без перезапуска.
    args: Vec<String>,
    /// Запущен со сборкой стратегий (build_switchable): имена по номерам переключателя.
    switch_ids: Vec<String>,
    /// Настройки, с которыми запущен winws2.
    opts: Option<crate::strategies::Options>,
    /// Стратегия сменена переключателем (без перезапуска): аргументы запуска относятся к прежней.
    switched: bool,
}

#[derive(Default)]
struct Remote {
    /// Строки журнала службы, уже перенесённые в журнал программы.
    seq: u64,
    /// Последнее состояние службы и когда оно получено (опрос не чаще, чем раз в 300 мс).
    last: Option<(std::time::Instant, crate::service::Status)>,
}

// HANDLE задания используется только под Mutex.
unsafe impl Send for Engine {}

impl Engine {
    pub fn new(log: Log) -> Self {
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if !job.is_null() {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
            }
            job
        };
        Self { child: None, job, strategy: None, generation: 0, log, remote: None, args: Vec::new(), switch_ids: Vec::new(), opts: None, switched: false }
    }

    /// Движок в службе: состояние берётся у неё (если она уже запустила стратегию — продолжить с ней).
    pub fn new_remote(log: Log) -> Self {
        let mut e = Self {
            child: None,
            job: std::ptr::null_mut(),
            strategy: None,
            generation: 0,
            log,
            remote: Some(Remote { seq: u64::MAX, last: None }),
            args: Vec::new(),
            switch_ids: Vec::new(),
            opts: None,
            switched: false,
        };
        if let Some(st) = e.remote_status(true) {
            e.strategy = st.strategy.filter(|_| st.running);
        }
        e
    }

    /// Запуск стратегии: сам (с правами) или через службу. Аргументы собираются из имени и настроек.
    pub fn start(&mut self, paths: &crate::strategies::Paths, id: &str, opts: &crate::strategies::Options, prefer: &[String]) -> anyhow::Result<()> {
        if self.remote.is_some() {
            crate::service::command(&crate::service::Request::Start { id: id.to_string(), options: opts.clone(), prefer: prefer.to_vec() })?;
            self.generation += 1;
            self.strategy = Some(id.to_string());
            if let Some(r) = self.remote.as_mut() {
                r.last = None;
            }
            return Ok(());
        }
        self.start_local(paths, id, opts, prefer)
    }

    pub fn start_local(&mut self, paths: &crate::strategies::Paths, id: &str, opts: &crate::strategies::Options, prefer: &[String]) -> anyhow::Result<()> {
        // Уже работает ровно это — не перезапускать: пока открыта игра с античитом (Easy Anti-Cheat и др.),
        // WinDivert заново не открывается, и перезапуск выключил бы обход до конца игры. В том числе если
        // стратегию уже сменил переключатель.
        if self.switched && self.strategy.as_deref() == Some(id) && self.opts.as_ref() == Some(opts) && self.is_running() {
            return Ok(());
        }
        // Со сменой во время игр — сборка совместимых стратегий (выбранная — первая, работает только она);
        // не собралась — обычный запуск одной стратегии.
        let switchable = if opts.game_switch {
            match crate::strategies::build_switchable(paths, id, opts, prefer)
                .and_then(|r| crate::strategies::ensure_select_lua(paths).map(|_| r))
                .and_then(|r| crate::strategies::write_selection(paths, 1).map(|_| r))
            {
                Ok(r) => Some(r),
                Err(e) => {
                    push_log(&self.log, format!("смена стратегии во время игр недоступна: {e}"));
                    None
                }
            }
        } else {
            None
        };
        if let Some((args, ids)) = switchable {
            if self.args == args && self.strategy.as_deref() == Some(id) && self.is_running() {
                return Ok(());
            }
            // Не запустился (длинная командная строка и т. п.) или сразу вышел (ошибка в Lua, старый движок) —
            // обычный запуск одной стратегии: обход важнее смены во время игр.
            // Сразу после установки или старта службы Windows изредка не даёт winws2 подняться (0xc0000142) —
            // вторая попытка проходит.
            let mut up = false;
            for attempt in 0..2 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(700));
                }
                if let Err(e) = self.spawn(&paths.bin, &args, id) {
                    push_level(&self.log, Level::Warn, format!("сборка стратегий: {e}"));
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1200));
                up = self.is_running();
                if up {
                    break;
                }
            }
            if up {
                push_log(&self.log, format!("смена во время игр: {} совместимых стратегий", ids.len()));
                self.args = args;
                self.switch_ids = ids;
                self.opts = Some(opts.clone());
                self.switched = false;
                return Ok(());
            }
            push_level(&self.log, Level::Warn, "сборка стратегий не запустилась — обычный запуск");
        }
        let args = crate::strategies::build_args(paths, id, opts)?;
        if self.args == args && self.strategy.as_deref() == Some(id) && self.is_running() {
            return Ok(());
        }
        self.spawn(&paths.bin, &args, id)?;
        self.args = args;
        self.switch_ids.clear();
        self.opts = Some(opts.clone());
        self.switched = false;
        Ok(())
    }

    /// Стратегии работающей сборки с переключателем (пусто — запущена одна стратегия).
    pub fn bundle(&mut self) -> Vec<String> {
        if self.remote.is_some() {
            return self.remote_status(true).map(|s| s.bundle).unwrap_or_default();
        }
        self.switch_ids.clone()
    }

    /// Сменить стратегию без перезапуска winws2 (во время игры с античитом). Ошибка — если winws2 запущен
    /// не со сборкой или в ней нет этой стратегии.
    pub fn switch(&mut self, paths: &crate::strategies::Paths, id: &str) -> anyhow::Result<()> {
        if self.remote.is_some() {
            crate::service::command(&crate::service::Request::Switch { id: id.to_string() })?;
            self.generation += 1;
            self.strategy = Some(id.to_string());
            if let Some(r) = self.remote.as_mut() {
                r.last = None;
            }
            return Ok(());
        }
        if !self.is_running() {
            anyhow::bail!("обход не работает");
        }
        let Some(n) = self.switch_ids.iter().position(|s| s == id) else {
            anyhow::bail!("эту стратегию нельзя включить без перезапуска обхода");
        };
        crate::strategies::write_selection(paths, n + 1)?;
        push_log(&self.log, format!("⇄ смена без перезапуска: {id}"));
        self.generation += 1;
        self.strategy = Some(id.to_string());
        self.switched = n != 0;
        Ok(())
    }

    /// Состояние службы (с кэшем); новые строки её журнала переносятся в журнал программы.
    fn remote_status(&mut self, fresh: bool) -> Option<crate::service::Status> {
        let r = self.remote.as_mut()?;
        if !fresh {
            if let Some((t, st)) = &r.last {
                if t.elapsed() < std::time::Duration::from_millis(300) {
                    return Some(st.clone());
                }
            }
        }
        let since = r.seq;
        let resp = crate::service::call(&crate::service::Request::Status { since }).ok()?;
        let mut st = resp.status?;
        let lines = std::mem::take(&mut st.lines);
        let r = self.remote.as_mut()?;
        r.seq = st.seq;
        r.last = Some((std::time::Instant::now(), st.clone()));
        if since != u64::MAX {
            for l in lines {
                push_service_line(&self.log, l);
            }
        }
        Some(st)
    }

    /// Запускает winws2 с готовыми аргументами; предыдущий экземпляр останавливается.
    fn spawn(&mut self, bin_dir: &Path, args: &[String], strategy: &str) -> anyhow::Result<()> {
        self.stop();
        self.generation += 1;
        let exe = bin_dir.join("winws2.exe");
        if !exe.exists() {
            anyhow::bail!("не найден {}", exe.display());
        }
        let mut child = Command::new(&exe)
            .args(args)
            .current_dir(bin_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        if !self.job.is_null() {
            unsafe { AssignProcessToJobObject(self.job, child.as_raw_handle() as HANDLE) };
        }
        for out in [child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
                    child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)]
            .into_iter()
            .flatten()
        {
            let log = self.log.clone();
            std::thread::spawn(move || {
                // Не lines(): сообщение Windows не в UTF-8 обрывало бы чтение вместе со всеми следующими строками.
                let mut reader = BufReader::new(out);
                let mut raw = Vec::new();
                while matches!(reader.read_until(b'\n', &mut raw), Ok(n) if n > 0) {
                    let line = String::from_utf8_lossy(&raw).trim_end().to_string();
                    raw.clear();
                    if !line.is_empty() && !is_startup_noise(&line) {
                        push_level(&log, winws2_level(&line), format!("winws2: {line}"));
                    }
                }
            });
        }
        push_log(&self.log, format!("▶ запуск: {strategy}"));
        self.child = Some(child);
        self.strategy = Some(strategy.to_string());
        Ok(())
    }

    pub fn stop(&mut self) {
        if self.remote.is_some() {
            if self.strategy.is_some() || self.remote_status(false).is_some_and(|s| s.running) {
                let _ = crate::service::command(&crate::service::Request::Stop);
            }
            if let Some(r) = self.remote.as_mut() {
                r.last = None;
            }
            self.strategy = None;
            return;
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            push_log(&self.log, "■ остановлено");
        }
        self.strategy = None;
        self.switch_ids.clear();
        self.switched = false;
    }

    pub fn pid(&self) -> Option<u32> {
        if let Some(r) = &self.remote {
            return r.last.as_ref().and_then(|(_, s)| s.pid);
        }
        self.child.as_ref().map(|c| c.id())
    }

    /// Работает ли процесс; если он сам завершился — пишет код выхода в журнал.
    pub fn is_running(&mut self) -> bool {
        if self.remote.is_some() {
            let Some(st) = self.remote_status(false) else { return false };
            if !st.running && self.strategy.is_some() {
                self.strategy = None;
            }
            return st.running;
        }
        let exited = match self.child.as_mut() {
            None => return false,
            Some(c) => c.try_wait().ok().flatten(),
        };
        if let Some(status) = exited {
            push_level(&self.log, Level::Error, format!("winws2 сам завершился: {status}"));
            self.child = None;
            self.strategy = None;
            return false;
        }
        true
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.remote.is_some() {
            return;
        }
        self.stop();
        if !self.job.is_null() {
            unsafe { CloseHandle(self.job) };
        }
    }
}
