//! Служба Windows «Tube DPI» (`TubeDPI.exe --service`, LocalSystem): права администратора нужны только при
//! установке. Служба делает лишь то, что без прав нельзя: запускает и останавливает winws2 (WinDivert),
//! сбрасывает зависшие соединения, останавливает чужие обходчики, переключает IP-список, включает автозапуск
//! и ставит обновления. Окно, трей, проверки, сторож и прокси Telegram работают в программе пользователя
//! без прав и обращаются к службе через именованный канал.
//!
//! Безопасность: канал — только локальный (удалённые клиенты отклоняются), доступ — у вошедших пользователей
//! без права создавать свои экземпляры канала. Служба не принимает готовых аргументов winws2: только имя
//! стратегии из своей папки движка и проверенные настройки — аргументы она собирает сама.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engine::{push_log, Engine, Log};
use crate::strategies::{self, IpsetMode, Options, Paths};

pub const SERVICE_NAME: &str = "TubeDPI";
const PIPE: &str = r"\\.\pipe\TubeDPI-service";
/// Старая задача планировщика (до 1.1 автозапуск был через неё) — удаляется при установке службы.
const OLD_TASK: &str = "Tube DPI";
const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Tube DPI";

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status { since: u64 },
    Start { id: String, options: Options },
    Stop,
    Reset { video_host: Option<String> },
    StopConflicts,
    Ipset { mode: IpsetMode },
    Autostart { on: bool },
    Update { show: bool },
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct Status {
    pub version: String,
    pub running: bool,
    pub pid: Option<u32>,
    pub strategy: Option<String>,
    /// Номер последней строки журнала службы и строки после `since`.
    pub seq: u64,
    pub lines: Vec<String>,
    pub updating: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Response {
    pub ok: bool,
    pub error: Option<String>,
    pub status: Option<Status>,
    pub count: Option<usize>,
}

impl Response {
    fn ok() -> Self {
        Response { ok: true, ..Default::default() }
    }
    fn err(e: impl ToString) -> Self {
        Response { ok: false, error: Some(e.to_string()), ..Default::default() }
    }
}

// ---------- Программа пользователя: клиент ----------

/// Программа работает через службу (установлена и служба отвечает).
static REMOTE: AtomicBool = AtomicBool::new(false);

pub fn remote() -> bool {
    REMOTE.load(Ordering::Relaxed)
}

/// Подключиться к службе при запуске; true — служба отвечает, движком управляет она.
pub fn connect() -> bool {
    let ok = call(&Request::Status { since: u64::MAX }).is_ok_and(|r| r.ok);
    REMOTE.store(ok, Ordering::Relaxed);
    ok
}

/// Открыть канал службы: чтение и запись данных (FILE_GENERIC_READ | FILE_WRITE_DATA) — ровно то, что
/// разрешено пользователям; общий GENERIC_WRITE включает создание экземпляров канала, и его служба не даёт.
fn open_pipe(name: &str) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).write(true).access_mode(0x0012_008B).open(name)
}

/// Один запрос — одно соединение: запрос строкой JSON, ответ строкой JSON.
pub fn call(req: &Request) -> anyhow::Result<Response> {
    let mut last = None;
    for _ in 0..20 {
        match open_pipe(PIPE) {
            Ok(mut pipe) => {
                let mut line = serde_json::to_string(req)?;
                line.push('\n');
                pipe.write_all(line.as_bytes())?;
                let mut reader = BufReader::new(pipe);
                let mut answer = String::new();
                reader.read_line(&mut answer)?;
                return Ok(serde_json::from_str(answer.trim())?);
            }
            // Все экземпляры канала заняты (231) — подождать; канала нет — службы нет.
            Err(e) if e.raw_os_error() == Some(231) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(last.map(Into::into).unwrap_or_else(|| anyhow::anyhow!("служба занята")))
}

/// Запрос, у которого важен только успех.
pub fn command(req: &Request) -> anyhow::Result<Response> {
    let r = call(req)?;
    if !r.ok {
        anyhow::bail!(r.error.unwrap_or_else(|| "служба не выполнила команду".into()));
    }
    Ok(r)
}

/// Автозапуск программы при входе любого пользователя (HKLM\…\Run, без прав и без окна UAC).
/// Читать значение может кто угодно, менять — служба.
pub fn autostart_enabled() -> bool {
    crate::system::reg_string(crate::system::HKEY_LOCAL_MACHINE_ROOT, RUN_KEY, RUN_VALUE).is_some()
}

// ---------- Служба ----------

struct Service {
    paths: Paths,
    strategies: Vec<String>,
    engine: Mutex<Engine>,
    log: Log,
    updating: Mutex<Option<String>>,
}

fn slog(log: &Log, line: impl Into<String>) {
    push_log(log, line);
}

fn engine_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("engine"))).unwrap_or_else(|| PathBuf::from("engine"))
}

impl Service {
    fn status(&self, since: u64) -> Status {
        let (running, pid, strategy) = {
            let mut e = self.engine.lock().unwrap();
            let running = e.is_running();
            (running, e.pid(), e.strategy.clone())
        };
        let seq = crate::engine::log_seq();
        let lines = if since >= seq {
            Vec::new()
        } else {
            let log = self.log.lock().unwrap();
            let n = ((seq - since) as usize).min(log.len());
            log.iter().skip(log.len() - n).cloned().collect()
        };
        Status {
            version: env!("CARGO_PKG_VERSION").to_string(),
            running,
            pid,
            strategy,
            seq,
            lines,
            updating: self.updating.lock().unwrap().clone(),
        }
    }

    fn handle(self: &Arc<Self>, req: Request) -> Response {
        match req {
            Request::Status { since } => Response { ok: true, status: Some(self.status(since)), ..Default::default() },
            Request::Start { id, options } => {
                if !self.strategies.contains(&id) {
                    return Response::err(format!("нет стратегии {id}"));
                }
                match self.engine.lock().unwrap().start_local(&self.paths, &id, &options) {
                    Ok(()) => Response::ok(),
                    Err(e) => Response::err(e),
                }
            }
            Request::Stop => {
                self.engine.lock().unwrap().stop();
                Response::ok()
            }
            Request::Reset { video_host } => {
                let host = video_host.filter(|h| h.len() < 256 && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'));
                Response { ok: true, count: Some(crate::system::reset_connections(host.as_deref())), ..Default::default() }
            }
            Request::StopConflicts => {
                let own = self.engine.lock().unwrap().pid();
                crate::system::stop_conflicts(own);
                Response::ok()
            }
            Request::Ipset { mode } => match strategies::set_ipset_mode(&self.paths, mode) {
                Ok(()) => Response::ok(),
                Err(e) => Response::err(e),
            },
            Request::Autostart { on } => match set_run_value(on) {
                Ok(()) => Response::ok(),
                Err(e) => Response::err(e),
            },
            Request::Update { show } => {
                {
                    let mut u = self.updating.lock().unwrap();
                    if u.is_some() {
                        return Response::ok();
                    }
                    *u = Some("Скачиваю обновление…".into());
                }
                let me = self.clone();
                tokio::runtime::Handle::current().spawn(async move {
                    if let Err(e) = me.update(show).await {
                        slog(&me.log, format!("обновление: {e}"));
                        *me.updating.lock().unwrap() = None;
                    }
                });
                Response::ok()
            }
        }
    }

    /// Обновление ставит служба: версию и контрольную сумму берёт с GitHub сама (пользователь не может
    /// подсунуть свой установщик), затем запускает помощника обновления.
    async fn update(&self, show: bool) -> anyhow::Result<()> {
        let info = crate::update::check(env!("CARGO_PKG_VERSION")).await?.ok_or_else(|| anyhow::anyhow!("новой версии нет"))?;
        if info.sha256.is_none() {
            anyhow::bail!("GitHub не дал контрольную сумму установщика");
        }
        let setup = crate::update::download(&info, |_, _| {}).await?;
        *self.updating.lock().unwrap() = Some(format!("Устанавливаю {}…", info.version));
        slog(&self.log, format!("ставлю обновление {}", info.version));
        crate::update::run_installer(&setup, &info.version, !show)?;
        Ok(())
    }
}

/// Канал: SYSTEM и администраторы — всё; вошедшие пользователи — чтение и запись данных, без права
/// создавать экземпляры канала (FILE_APPEND_DATA), чтобы никто не подменил службу своим экземпляром.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x0012018B;;;AU)";

fn security_attributes() -> Option<Box<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>> {
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    let sddl: Vec<u16> = PIPE_SDDL.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) };
    if ok == 0 {
        return None;
    }
    // Дескриптор живёт до конца процесса службы.
    Some(Box::new(SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 }))
}

async fn serve(svc: Arc<Service>, stop: tokio::sync::watch::Receiver<bool>, name: &str) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ServerOptions;
    let sa = security_attributes().ok_or_else(|| anyhow::anyhow!("нет дескриптора безопасности канала"))?;
    // Атрибуты нужны, пока служба работает: адрес хранится числом, чтобы задача оставалась Send.
    let sa_addr = Box::into_raw(sa) as usize;
    let create = |first: bool| unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, sa_addr as *mut std::ffi::c_void)
    };
    let mut server = create(true)?;
    let mut stop = stop;
    loop {
        tokio::select! {
            r = server.connect() => r?,
            _ = stop.changed() => return Ok(()),
        }
        let client = server;
        server = create(false)?;
        let svc = svc.clone();
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(client);
            let mut reader = tokio::io::BufReader::new(read).take(64 * 1024);
            let mut line = String::new();
            let res = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
            let resp = match res {
                Ok(Ok(n)) if n > 0 => match serde_json::from_str::<Request>(line.trim()) {
                    Ok(req) => {
                        let svc = svc.clone();
                        tokio::task::spawn_blocking(move || svc.handle(req)).await.unwrap_or_else(|e| Response::err(e))
                    }
                    Err(e) => Response::err(format!("неверный запрос: {e}")),
                },
                _ => return,
            };
            if let Ok(mut out) = serde_json::to_string(&resp) {
                out.push('\n');
                let _ = write.write_all(out.as_bytes()).await;
                let _ = write.flush().await;
            }
        });
    }
}

fn new_service() -> Arc<Service> {
    let paths = Paths::new(&engine_dir());
    strategies::ensure_user_lists(&paths);
    let log: Log = Arc::new(Mutex::new(VecDeque::new()));
    let strategies = strategies::list(&paths).into_iter().map(|s| s.id).collect();
    Arc::new(Service { engine: Mutex::new(Engine::new(log.clone())), paths, strategies, log, updating: Mutex::new(None) })
}

/// Работа службы до команды остановки: подготовка системы и канал.
fn run_service(stop: tokio::sync::watch::Receiver<bool>) {
    // Тот же криптопровайдер rustls, что у программы: служба сама скачивает обновления с GitHub.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let svc = new_service();
    slog(&svc.log, format!("служба Tube DPI {} запущена", env!("CARGO_PKG_VERSION")));
    crate::system::enable_tcp_timestamps();
    crate::system::remove_old_webview_dir();
    // Файлы прошлого обновления (установщик, помощник) — через минуту, когда помощник точно закончил.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        crate::update::cleanup();
    });
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio");
    let svc2 = svc.clone();
    let _ = rt.block_on(serve(svc2, stop, PIPE));
    svc.engine.lock().unwrap().stop();
}

// ---------- Диспетчер служб ----------

windows_service::define_windows_service!(ffi_service_main, service_main);

/// Точка входа `--service` (запускает диспетчер служб Windows).
pub fn run_dispatcher() {
    let _ = windows_service::service_dispatcher::start(SERVICE_NAME, ffi_service_main);
}

fn service_main(_args: Vec<std::ffi::OsString>) {
    use windows_service::service::{ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType};
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(handle) = service_control_handler::register(SERVICE_NAME, handler) else { return };
    let status = |state, accept| ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::from_secs(5),
        process_id: None,
    };
    let _ = handle.set_service_status(status(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN));
    run_service(rx);
    let _ = handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty()));
}

// ---------- Установка и удаление (из установщика, с правами администратора) ----------

/// `--install-service`: служба с автозапуском и перезапуском при сбое; старая задача планировщика —
/// в автозапуск через HKLM\…\Run; списки пользователя доступны для правки без прав.
pub fn install() -> anyhow::Result<()> {
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
        ServiceStartType, ServiceType,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let exe = std::env::current_exe()?;
    let exe = PathBuf::from(exe.to_string_lossy().trim_start_matches(r"\\?\"));
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: "Tube DPI".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: vec!["--service".into()],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP | ServiceAccess::CHANGE_CONFIG | ServiceAccess::DELETE;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Ok(s) => {
            stop_and_wait(&s);
            s.change_config(&info)?;
            s
        }
        Err(_) => manager.create_service(&info, access)?,
    };
    let _ = service.set_description("Обход блокировок YouTube, Discord и Telegram: запускает движок winws2 для программы Tube DPI");
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(5) };
    let _ = service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart.clone(), restart.clone(), restart]),
    });
    // Автозапуск до 1.1 — задача планировщика от имени администратора; теперь — HKLM\…\Run.
    let had_task = crate::system::delete_task(OLD_TASK);
    if had_task {
        let _ = set_run_value(true);
    }
    let paths = Paths::new(&engine_dir());
    strategies::ensure_user_lists(&paths);
    crate::system::allow_users_edit(&paths.lists);
    service.start::<&str>(&[])?;
    Ok(())
}

/// `--uninstall-service`: остановить и удалить службу, убрать автозапуск.
pub fn uninstall() {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    if let Ok(manager) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) {
        if let Ok(s) = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE) {
            stop_and_wait(&s);
            let _ = s.delete();
        }
    }
    let _ = set_run_value(false);
    crate::system::delete_task(OLD_TASK);
}

/// `--stop-service`: перед обновлением — служба держит exe и драйвер.
pub fn stop() {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    if let Ok(manager) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) {
        if let Ok(s) = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP) {
            stop_and_wait(&s);
        }
    }
}

/// Служба установлена (для помощника обновления).
pub fn installed() -> bool {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS))
        .is_ok()
}

fn stop_and_wait(s: &windows_service::service::Service) {
    use windows_service::service::ServiceState;
    let _ = s.stop();
    for _ in 0..50 {
        match s.query_status() {
            Ok(st) if st.current_state != ServiceState::Stopped => std::thread::sleep(Duration::from_millis(200)),
            _ => break,
        }
    }
}

/// Автозапуск программы: значение HKLM\…\Run (нужны права — служба или администратор).
pub fn set_run_value(on: bool) -> anyhow::Result<()> {
    if on {
        let exe = std::env::current_exe()?;
        let exe = exe.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        crate::system::reg_set_string(crate::system::HKEY_LOCAL_MACHINE_ROOT, RUN_KEY, RUN_VALUE, &format!("\"{exe}\" --minimized"))
    } else {
        crate::system::reg_delete_value(crate::system::HKEY_LOCAL_MACHINE_ROOT, RUN_KEY, RUN_VALUE);
        Ok(())
    }
}

/// Проверка канала без прав администратора: свой сервер на другом имени и настоящий клиентский протокол.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        let req = Request::Start { id: "general (ALT2)".into(), options: Options::default() };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"cmd\":\"start\""));
        let back: Request = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Request::Start { .. }));
        assert!(serde_json::from_str::<Request>("{\"cmd\":\"rm\"}").is_err());
    }

    #[test]
    fn pipe_serves_status_and_rejects_unknown_strategy() {
        let name = format!(r"\\.\pipe\TubeDPI-test-{}", std::process::id());
        let svc = Arc::new(Service {
            paths: Paths::new(std::path::Path::new("engine-missing")),
            strategies: vec!["general".into()],
            engine: Mutex::new(Engine::new(Arc::new(Mutex::new(VecDeque::new())))),
            log: Arc::new(Mutex::new(VecDeque::new())),
            updating: Mutex::new(None),
        });
        let (tx, rx) = tokio::sync::watch::channel(false);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let name2 = name.clone();
        rt.spawn(async move { serve(svc, rx, &name2).await.unwrap() });
        std::thread::sleep(Duration::from_millis(200));
        let ask = |req: &Request| {
            let mut pipe = open_pipe(&name).unwrap();
            let mut line = serde_json::to_string(req).unwrap();
            line.push('\n');
            pipe.write_all(line.as_bytes()).unwrap();
            let mut answer = String::new();
            BufReader::new(pipe).read_line(&mut answer).unwrap();
            serde_json::from_str::<Response>(answer.trim()).unwrap()
        };
        let st = ask(&Request::Status { since: 0 });
        assert!(st.ok && st.status.is_some_and(|s| !s.running && s.version == env!("CARGO_PKG_VERSION")));
        let bad = ask(&Request::Start { id: "../../evil".into(), options: Options::default() });
        assert!(!bad.ok);
        let _ = tx.send(true);
    }
}
