//! Tube DPI для Windows: оболочка над winws2 (zapret2) со стратегиями Flowseal,
//! автоподбором и сторожем как в Android-версии и встроенным прокси для Telegram.

mod checks;
mod engine;
mod settings;
mod strategies;
mod system;
mod tgproxy;
mod update;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, WindowEvent};

use checks::CheckResult;
use engine::{push_log, Engine, Log};
use settings::Settings;
use strategies::{IpsetMode, Options, Paths};

#[derive(Clone, Debug, Default, Serialize)]
struct Progress {
    index: usize,
    total: usize,
    current: String,
}

struct App {
    paths: Paths,
    settings_path: PathBuf,
    settings: Mutex<Settings>,
    engine: Mutex<Engine>,
    log: Log,
    picking: Mutex<Option<Progress>>,
    cancel: AtomicBool,
    checking: AtomicBool,
    checks: Mutex<Vec<CheckResult>>,
    /// Короткое сообщение для пользователя: итог подбора, ошибка запуска.
    notice: Mutex<Option<String>>,
    tg: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    update: Mutex<Option<update::UpdateInfo>>,
}

impl App {
    fn log(&self, line: impl Into<String>) {
        push_log(&self.log, line);
    }

    fn notice(&self, text: impl Into<String>) {
        let text = text.into();
        self.log(format!("• {text}"));
        *self.notice.lock().unwrap() = Some(text);
    }

    fn save(&self) {
        self.settings.lock().unwrap().save(&self.settings_path);
    }

    fn strategy_ids(&self) -> Vec<String> {
        strategies::list(&self.paths).into_iter().map(|s| s.id).collect()
    }

    fn start(&self, id: &str) -> anyhow::Result<()> {
        let opts = self.settings.lock().unwrap().options.clone();
        let args = strategies::build_args(&self.paths, id, &opts)?;
        self.engine.lock().unwrap().start(&self.paths.bin, &args, id)
    }

    /// Запуск из подбора: отмена проверяется под той же блокировкой движка, что и ручной выбор,
    /// поэтому подбор не перезапишет стратегию, которую пользователь только что выбрал или выключил.
    fn start_for_pick(&self, id: &str) -> anyhow::Result<bool> {
        let opts = self.settings.lock().unwrap().options.clone();
        let args = strategies::build_args(&self.paths, id, &opts)?;
        let mut engine = self.engine.lock().unwrap();
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        engine.start(&self.paths.bin, &args, id)?;
        Ok(true)
    }

    /// Подбор отменён: вернуть то, что выбрано в настройках (или выключить, если обход выключен).
    fn restore_after_cancel(&self) {
        let (enabled, selected) = {
            let s = self.settings.lock().unwrap();
            (s.enabled, s.strategy.clone())
        };
        let opts = self.settings.lock().unwrap().options.clone();
        let mut engine = self.engine.lock().unwrap();
        if !enabled {
            engine.stop();
            return;
        }
        if engine.strategy.is_some() && engine.strategy == selected {
            return;
        }
        match selected.and_then(|id| strategies::build_args(&self.paths, &id, &opts).ok().map(|a| (id, a))) {
            Some((id, args)) => {
                let _ = engine.start(&self.paths.bin, &args, &id);
            }
            None => engine.stop(),
        }
    }

    fn stop(&self) {
        self.engine.lock().unwrap().stop();
    }

    fn running(&self) -> bool {
        self.engine.lock().unwrap().is_running()
    }
}

type AppState<'a> = State<'a, Arc<App>>;

#[derive(Serialize)]
struct StrategyDto {
    id: String,
    title: String,
}

#[derive(Serialize)]
struct StateDto {
    version: String,
    engine_ok: bool,
    elevated: bool,
    running: bool,
    strategy: Option<String>,
    strategies: Vec<StrategyDto>,
    settings: Settings,
    ipset: IpsetMode,
    picking: Option<Progress>,
    checking: bool,
    checks: Vec<CheckResult>,
    notice: Option<String>,
    tg_running: bool,
    tg_link: String,
    autostart: bool,
    update: Option<update::UpdateInfo>,
}

#[tauri::command]
fn get_state(app: AppHandle, st: AppState) -> StateDto {
    let running = st.running();
    let settings = st.settings.lock().unwrap().clone();
    StateDto {
        version: app.package_info().version.to_string(),
        engine_ok: st.paths.bin.join("winws2.exe").exists(),
        elevated: ELEVATED.load(Ordering::Relaxed),
        running,
        strategy: st.engine.lock().unwrap().strategy.clone(),
        strategies: strategies::list(&st.paths).into_iter().map(|s| StrategyDto { id: s.id, title: s.title }).collect(),
        ipset: strategies::ipset_mode(&st.paths),
        picking: st.picking.lock().unwrap().clone(),
        checking: st.checking.load(Ordering::Relaxed),
        checks: st.checks.lock().unwrap().clone(),
        notice: st.notice.lock().unwrap().clone(),
        tg_running: st.tg.lock().unwrap().is_some(),
        tg_link: tgproxy::tg_link(settings.tg_port, &settings.tg_secret),
        autostart: AUTOSTART.load(Ordering::Relaxed),
        update: st.update.lock().unwrap().clone(),
        settings,
    }
}

static ELEVATED: AtomicBool = AtomicBool::new(false);
static AUTOSTART: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn get_log(st: AppState) -> Vec<String> {
    st.log.lock().unwrap().iter().cloned().collect()
}

#[tauri::command]
fn set_enabled(on: bool, app: AppHandle, st: AppState) -> Result<(), String> {
    st.settings.lock().unwrap().enabled = on;
    st.save();
    if !on {
        st.cancel.store(true, Ordering::Relaxed);
        st.stop();
        *st.notice.lock().unwrap() = None;
        refresh_tray(&app);
        return Ok(());
    }
    let selected = st.settings.lock().unwrap().strategy.clone();
    match selected.filter(|s| st.strategy_ids().contains(s)) {
        Some(id) => st.start(&id).map_err(|e| e.to_string())?,
        None => spawn_pick(app.clone(), st.inner().clone()),
    }
    refresh_tray(&app);
    Ok(())
}

#[tauri::command]
fn select_strategy(id: String, app: AppHandle, st: AppState) -> Result<(), String> {
    {
        let mut s = st.settings.lock().unwrap();
        s.strategy = Some(id.clone());
        s.enabled = true;
    }
    st.save();
    st.cancel.store(true, Ordering::Relaxed);
    st.start(&id).map_err(|e| e.to_string())?;
    *st.notice.lock().unwrap() = None;
    refresh_tray(&app);
    Ok(())
}

#[tauri::command]
fn auto_pick(app: AppHandle, st: AppState) {
    spawn_pick(app, st.inner().clone());
}

#[tauri::command]
fn cancel_pick(st: AppState) {
    st.cancel.store(true, Ordering::Relaxed);
}

#[tauri::command]
async fn run_checks(st: AppState<'_>) -> Result<(), String> {
    let st = st.inner().clone();
    if st.checking.swap(true, Ordering::Relaxed) {
        return Ok(());
    }
    let host = st.settings.lock().unwrap().video_host.clone();
    let res = checks::run(host.as_deref()).await;
    *st.checks.lock().unwrap() = res;
    st.checking.store(false, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
fn set_options(options: Options, st: AppState) -> Result<(), String> {
    st.settings.lock().unwrap().options = options;
    st.save();
    restart_current(&st)
}

fn restart_current(st: &App) -> Result<(), String> {
    let current = st.engine.lock().unwrap().strategy.clone();
    if let Some(id) = current {
        st.start(&id).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn set_ipset(mode: IpsetMode, st: AppState) -> Result<(), String> {
    strategies::set_ipset_mode(&st.paths, mode).map_err(|e| e.to_string())?;
    restart_current(&st)
}

#[tauri::command]
fn set_flag(name: String, value: bool, app: AppHandle, st: AppState) -> Result<(), String> {
    match name.as_str() {
        "watchdog" => st.settings.lock().unwrap().watchdog = value,
        "check_updates" => st.settings.lock().unwrap().check_updates = value,
        "autostart" => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            system::set_autostart(value, &exe).map_err(|e| e.to_string())?;
            AUTOSTART.store(system::autostart_enabled(), Ordering::Relaxed);
        }
        "telegram" => {
            st.settings.lock().unwrap().tg_enabled = value;
            if value {
                tg_start(&app, &st);
            } else {
                tg_stop(&st);
            }
        }
        _ => return Err(format!("неизвестная настройка {name}")),
    }
    st.save();
    Ok(())
}

#[tauri::command]
fn tg_open(st: AppState) {
    let s = st.settings.lock().unwrap();
    system::open(&tgproxy::tg_link(s.tg_port, &s.tg_secret));
}

#[tauri::command]
fn stop_conflicts(st: AppState) -> Vec<system::Conflict> {
    let pid = own_pid(&st);
    system::stop_conflicts(pid);
    std::thread::sleep(Duration::from_millis(800));
    system::conflicts(pid)
}

#[tauri::command]
fn get_conflicts(st: AppState) -> Vec<system::Conflict> {
    system::conflicts(own_pid(&st))
}

fn own_pid(st: &App) -> Option<u32> {
    st.engine.lock().unwrap().pid()
}

#[tauri::command]
fn open_list(name: String, st: AppState) -> Result<(), String> {
    const ALLOWED: [&str; 3] = ["list-general-user.txt", "list-exclude-user.txt", "ipset-exclude-user.txt"];
    if !ALLOWED.contains(&name.as_str()) {
        return Err("нет такого списка".into());
    }
    strategies::ensure_user_lists(&st.paths);
    system::open_in_notepad(&st.paths.lists.join(name));
    Ok(())
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://github.com/") {
        return Err("ссылка не разрешена".into());
    }
    system::open(&url);
    Ok(())
}

#[tauri::command]
fn dismiss_notice(st: AppState) {
    *st.notice.lock().unwrap() = None;
}

// ---------- Подбор ----------

fn spawn_pick(app: AppHandle, st: Arc<App>) {
    if st.picking.lock().unwrap().is_some() {
        return;
    }
    *st.picking.lock().unwrap() = Some(Progress::default());
    st.cancel.store(false, Ordering::Relaxed);
    tauri::async_runtime::spawn(async move {
        pick(&st).await;
        *st.picking.lock().unwrap() = None;
        refresh_tray(&app);
    });
}

fn passed(r: &[CheckResult]) -> bool {
    r.iter().filter(|c| c.id != "discord").all(|c| c.ok)
}

fn cancelled(st: &App) {
    st.log("подбор отменён");
    st.restore_after_cancel();
}

async fn pick(st: &App) {
    st.stop();
    *st.notice.lock().unwrap() = None;
    st.log("— подбор стратегии —");
    if !checks::online().await {
        st.notice("Нет интернета — подбор отложен");
        return;
    }
    let mut host = st.settings.lock().unwrap().video_host.clone();
    let base = checks::run(host.as_deref()).await;
    if passed(&base) {
        st.log("без обхода YouTube открывается — подбираю всё равно");
    }

    let ids = st.strategy_ids();
    let order = st.settings.lock().unwrap().order(&ids);
    let total = order.len();
    let mut best: Option<(String, (usize, u64))> = None;

    for (i, id) in order.iter().enumerate() {
        *st.picking.lock().unwrap() = Some(Progress { index: i + 1, total, current: id.clone() });
        match st.start_for_pick(id) {
            Ok(true) => {}
            Ok(false) => return cancelled(st),
            Err(e) => {
                st.log(format!("{id}: {e}"));
                continue;
            }
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if !st.running() {
            st.log(format!("{id}: winws2 не запустился"));
            continue;
        }
        let mut res = checks::run(host.as_deref()).await;
        // Видеоузел сети ищется один раз — через первую стратегию, с которой открылся YouTube.
        if host.is_none() && res.iter().any(|c| c.id == "youtube" && c.ok) {
            if let Some(h) = checks::discover_video_host().await {
                st.log(format!("видеоузел: {h}"));
                st.settings.lock().unwrap().video_host = Some(h.clone());
                host = Some(h);
                res = checks::run(host.as_deref()).await;
            }
        }
        *st.checks.lock().unwrap() = res.clone();
        let sc = checks::score(&res);
        st.log(format!("{id}: {}/{} за {} мс", sc.0, res.len(), sc.1));
        if passed(&res) {
            // Второй круг: случайный успех на одном соединении не считается.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let again = checks::run(host.as_deref()).await;
            *st.checks.lock().unwrap() = again.clone();
            if st.cancel.load(Ordering::Relaxed) {
                return cancelled(st);
            }
            if passed(&again) {
                {
                    let mut s = st.settings.lock().unwrap();
                    s.strategy = Some(id.clone());
                    s.enabled = true;
                    s.mark_good(id);
                }
                st.save();
                st.notice(format!("Работает: {}", title(id)));
                return;
            }
        }
        st.settings.lock().unwrap().mark_failed(id);
        if best.as_ref().is_none_or(|(_, b)| sc.0 > b.0 || (sc.0 == b.0 && sc.1 < b.1)) {
            best = Some((id.clone(), sc));
        }
    }
    st.save();
    match best.filter(|(_, sc)| sc.0 > 0) {
        Some((id, _)) => {
            if !matches!(st.start_for_pick(&id), Ok(true)) {
                return cancelled(st);
            }
            {
                let mut s = st.settings.lock().unwrap();
                s.strategy = Some(id.clone());
                s.enabled = true;
            }
            st.save();
            st.notice(format!("Полностью рабочей нет — включена лучшая: {}", title(&id)));
        }
        None => {
            st.stop();
            st.notice("Ни одна стратегия не помогла");
        }
    }
}

fn title(id: &str) -> String {
    strategies::title_of(id)
}

// ---------- Сторож ----------

async fn watchdog(app: AppHandle, st: Arc<App>) {
    let mut fails = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let (enabled, watch, selected) = {
            let s = st.settings.lock().unwrap();
            (s.enabled, s.watchdog, s.strategy.clone())
        };
        if !enabled || st.picking.lock().unwrap().is_some() {
            fails = 0;
            continue;
        }
        // winws2 сам завершился (например, драйвер не загрузился) — перезапуск выбранной стратегии.
        if !st.running() {
            if let Some(id) = selected {
                st.log("winws2 не работает — перезапуск");
                let _ = st.start(&id);
            }
            continue;
        }
        if !watch {
            continue;
        }
        let host = st.settings.lock().unwrap().video_host.clone();
        let res = checks::run(host.as_deref()).await;
        if passed(&res) {
            fails = 0;
            continue;
        }
        if !checks::online().await {
            continue;
        }
        fails += 1;
        st.log(format!("сторож: YouTube не открывается ({fails}/2)"));
        if fails >= 2 {
            fails = 0;
            if let Some(id) = st.engine.lock().unwrap().strategy.clone() {
                st.settings.lock().unwrap().mark_failed(&id);
            }
            st.log("сторож: переподбор");
            spawn_pick(app.clone(), st.clone());
        }
    }
}

// ---------- Telegram ----------

fn tg_start(app: &AppHandle, st: &Arc<App>) {
    let mut guard = st.tg.lock().unwrap();
    if guard.is_some() {
        return;
    }
    let cfg = {
        let mut s = st.settings.lock().unwrap();
        if s.tg_secret.len() != 32 {
            s.tg_secret = tgproxy::generate_secret();
        }
        tgproxy::TgConfig { port: s.tg_port, secret_hex: s.tg_secret.clone() }
    };
    st.save();
    let (tx, rx) = tokio::sync::watch::channel(false);
    *guard = Some(tx);
    let log = st.log.clone();
    let st2 = st.clone();
    let _ = app;
    tauri::async_runtime::spawn(async move {
        let logger: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |l| push_log(&log, format!("[tg] {l}")));
        if let Err(e) = tgproxy::run(cfg, rx, logger).await {
            st2.notice(format!("Прокси Telegram: {e}"));
        }
        *st2.tg.lock().unwrap() = None;
    });
}

fn tg_stop(st: &App) {
    if let Some(tx) = st.tg.lock().unwrap().take() {
        let _ = tx.send(true);
    }
}

// ---------- Трей и окно ----------

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn refresh_tray(app: &AppHandle) {
    let st = app.state::<Arc<App>>();
    let on = st.settings.lock().unwrap().enabled;
    if let Some(item) = app.try_state::<TrayToggle>() {
        let _ = item.0.set_text(if on { "Выключить обход" } else { "Включить обход" });
    }
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(if on { "Tube DPI — обход включён" } else { "Tube DPI — выключен" }));
    }
}

struct TrayToggle(MenuItem<tauri::Wry>);

fn quit(app: &AppHandle) {
    let st = app.state::<Arc<App>>();
    st.cancel.store(true, Ordering::Relaxed);
    st.stop();
    tg_stop(&st);
    app.exit(0);
}

pub fn run() {
    let minimized = std::env::args().any(|a| a == "--minimized");
    // WinDivert работает только с правами администратора: без них — перезапуск через UAC.
    // Отказались в окне UAC — приложение открывается без обхода и говорит, почему.
    let elevated = system::is_elevated();
    let no_elevate = std::env::args().any(|a| a == "--no-elevate");
    if !elevated && !no_elevate && system::relaunch_elevated() {
        return;
    }
    ELEVATED.store(elevated, Ordering::Relaxed);
    // Один криптопровайдер rustls на всё приложение: иначе WebSocket к Telegram падает,
    // если в сборку попадут сразу ring и aws-lc-rs.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_window(app)))
        .setup(move |app| {
            let handle = app.handle().clone();
            let engine_dir = engine_dir(&handle);
            let paths = Paths::new(&engine_dir);
            strategies::ensure_user_lists(&paths);
            let settings_path = app.path().app_config_dir()?.join("settings.json");
            let settings = Settings::load(&settings_path);
            let log: Log = Arc::new(Mutex::new(VecDeque::new()));
            let st = Arc::new(App {
                paths,
                settings_path,
                settings: Mutex::new(settings),
                engine: Mutex::new(Engine::new(log.clone())),
                log,
                picking: Mutex::new(None),
                cancel: AtomicBool::new(false),
                checking: AtomicBool::new(false),
                checks: Mutex::new(Vec::new()),
                notice: Mutex::new(None),
                tg: Mutex::new(None),
                update: Mutex::new(None),
            });
            app.manage(st.clone());

            // Трей.
            let show = MenuItem::with_id(app, "show", "Открыть Tube DPI", true, None::<&str>)?;
            let toggle = MenuItem::with_id(app, "toggle", "Включить обход", true, None::<&str>)?;
            let exit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &toggle, &PredefinedMenuItem::separator(app)?, &exit])?;
            app.manage(TrayToggle(toggle));
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("icon"))
                .tooltip("Tube DPI")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, e| match e.id.as_ref() {
                    "show" => show_window(app),
                    "toggle" => {
                        let st = app.state::<Arc<App>>();
                        let on = !st.settings.lock().unwrap().enabled;
                        let _ = set_enabled(on, app.clone(), st);
                    }
                    "quit" => quit(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                        show_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // Фоновый старт: права, конфликты, автозапуск обхода и прокси, обновления.
            let st2 = st.clone();
            let h2 = handle.clone();
            tauri::async_runtime::spawn(async move {
                let elevated = ELEVATED.load(Ordering::Relaxed);
                AUTOSTART.store(tokio::task::spawn_blocking(system::autostart_enabled).await.unwrap_or(false), Ordering::Relaxed);
                if !elevated {
                    st2.notice("Нужны права администратора — перезапустите Tube DPI от имени администратора");
                    return;
                }
                let _ = tokio::task::spawn_blocking(system::enable_tcp_timestamps).await;
                let (enabled, strategy, tg, upd) = {
                    let s = st2.settings.lock().unwrap();
                    (s.enabled, s.strategy.clone(), s.tg_enabled, s.check_updates)
                };
                if tg {
                    tg_start(&h2, &st2);
                }
                if enabled {
                    let conflicts = tokio::task::spawn_blocking(|| system::conflicts(None)).await.unwrap_or_default();
                    if !conflicts.is_empty() {
                        st2.notice("Работает другой обходчик (zapret или GoodbyeDPI) — остановите его в окне Tube DPI");
                    } else {
                        match strategy {
                            Some(id) if st2.strategy_ids().contains(&id) => {
                                if let Err(e) = st2.start(&id) {
                                    st2.notice(format!("Не удалось запустить: {e}"));
                                }
                            }
                            _ => spawn_pick(h2.clone(), st2.clone()),
                        }
                    }
                }
                refresh_tray(&h2);
                if upd {
                    let version = h2.package_info().version.to_string();
                    if let Ok(Some(info)) = update::check(&version).await {
                        st2.log(format!("доступна версия {}", info.version));
                        *st2.update.lock().unwrap() = Some(info);
                    }
                }
            });
            tauri::async_runtime::spawn(watchdog(handle.clone(), st.clone()));

            // Окно создаётся здесь, а не из tauri.conf.json: нужна своя папка данных WebView2 (system::webview_dir).
            let config = app.config().app.windows.first().cloned().expect("window config");
            let data_dir = system::webview_dir(ELEVATED.load(Ordering::Relaxed));
            st.log(format!("WebView2: {}", data_dir.display()));
            tauri::WebviewWindowBuilder::from_config(&handle, &config)?.data_directory(data_dir).build()?;

            if !minimized {
                show_window(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Крестик прячет окно в трей; выход — из меню трея.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            get_log,
            set_enabled,
            select_strategy,
            auto_pick,
            cancel_pick,
            run_checks,
            set_options,
            set_ipset,
            set_flag,
            tg_open,
            stop_conflicts,
            get_conflicts,
            open_list,
            open_url,
            dismiss_notice
        ])
        .build(tauri::generate_context!())
        .expect("tauri")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                let st = app.state::<Arc<App>>();
                st.stop();
            }
        });
}

/// Папка движка: рядом с exe (установка и портативная версия), при разработке — desktop/engine.
fn engine_dir(app: &AppHandle) -> PathBuf {
    let candidates = [
        app.path().resource_dir().ok().map(|d| d.join("engine")),
        std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("engine"))),
        Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../engine")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|d| d.join("bin").join("winws2.exe").exists())
        .unwrap_or_else(|| PathBuf::from("engine"))
}
