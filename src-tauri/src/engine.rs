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

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LOG_LINES: usize = 400;

pub type Log = Arc<Mutex<VecDeque<String>>>;

/// Копия журнала в файл (%APPDATA%\com.tube.dpi.desktop\tube-dpi.log, новый при каждом запуске):
/// по нему разбираются сбои у пользователей, когда окно уже закрыто.
static LOG_FILE: std::sync::OnceLock<Mutex<std::fs::File>> = std::sync::OnceLock::new();
static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn set_log_file(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(f) = std::fs::File::create(path) {
        let _ = LOG_FILE.set(Mutex::new(f));
    }
}

/// Файл журнала не растёт больше 4 МБ за запуск (прокси Telegram пишет строку на каждое соединение).
const LOG_FILE_MAX: u64 = 4 * 1024 * 1024;
static LOG_FILE_SIZE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Сколько строк записано в журнал за всё время: служба отдаёт программе только новые строки.
static LOG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn log_seq() -> u64 {
    LOG_SEQ.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn push_log(log: &Log, line: impl Into<String>) {
    let line = line.into();
    if let Some(f) = LOG_FILE.get() {
        use std::io::Write;
        use std::sync::atomic::Ordering;
        let size = LOG_FILE_SIZE.fetch_add(line.len() as u64 + 12, Ordering::Relaxed);
        if size < LOG_FILE_MAX {
            let t = STARTED.get_or_init(std::time::Instant::now).elapsed().as_secs_f32();
            let _ = writeln!(f.lock().unwrap(), "[{t:8.1}] {line}");
        } else if size < LOG_FILE_MAX + 4096 {
            let _ = writeln!(f.lock().unwrap(), "… журнал достиг 4 МБ, дальше — только в окне");
            LOG_FILE_SIZE.store(LOG_FILE_MAX + 8192, Ordering::Relaxed);
        }
    }
    let mut l = log.lock().unwrap();
    if l.len() >= LOG_LINES {
        l.pop_front();
    }
    l.push_back(line);
    LOG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
        Self { child: None, job, strategy: None, generation: 0, log, remote: None, args: Vec::new() }
    }

    /// Движок в службе: состояние берётся у неё (если она уже запустила стратегию — продолжить с ней).
    pub fn new_remote(log: Log) -> Self {
        let mut e = Self { child: None, job: std::ptr::null_mut(), strategy: None, generation: 0, log, remote: Some(Remote { seq: u64::MAX, last: None }), args: Vec::new() };
        if let Some(st) = e.remote_status(true) {
            e.strategy = st.strategy.filter(|_| st.running);
        }
        e
    }

    /// Запуск стратегии: сам (с правами) или через службу. Аргументы собираются из имени и настроек.
    pub fn start(&mut self, paths: &crate::strategies::Paths, id: &str, opts: &crate::strategies::Options) -> anyhow::Result<()> {
        if self.remote.is_some() {
            crate::service::command(&crate::service::Request::Start { id: id.to_string(), options: opts.clone() })?;
            self.generation += 1;
            self.strategy = Some(id.to_string());
            if let Some(r) = self.remote.as_mut() {
                r.last = None;
            }
            return Ok(());
        }
        self.start_local(paths, id, opts)
    }

    pub fn start_local(&mut self, paths: &crate::strategies::Paths, id: &str, opts: &crate::strategies::Options) -> anyhow::Result<()> {
        let args = crate::strategies::build_args(paths, id, opts)?;
        // Уже работает ровно это — не перезапускать: пока открыта игра с античитом (Easy Anti-Cheat и др.),
        // WinDivert заново не открывается, и перезапуск выключил бы обход до конца игры.
        if self.args == args && self.strategy.as_deref() == Some(id) && self.is_running() {
            return Ok(());
        }
        self.spawn(&paths.bin, &args, id)?;
        self.args = args;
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
                push_log(&self.log, l);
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
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    let line = line.trim_end().to_string();
                    if !line.is_empty() && !is_startup_noise(&line) {
                        push_log(&log, line);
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
            push_log(&self.log, format!("winws2 завершился: {status}"));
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
