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
        Self { child: None, job, strategy: None, generation: 0, log }
    }

    /// Запускает winws2 с готовыми аргументами; предыдущий экземпляр останавливается.
    pub fn start(&mut self, bin_dir: &Path, args: &[String], strategy: &str) -> anyhow::Result<()> {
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
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            push_log(&self.log, "■ остановлено");
        }
        self.strategy = None;
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    /// Работает ли процесс; если он сам завершился — пишет код выхода в журнал.
    pub fn is_running(&mut self) -> bool {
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
        self.stop();
        if !self.job.is_null() {
            unsafe { CloseHandle(self.job) };
        }
    }
}
