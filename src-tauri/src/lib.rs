//! Tube DPI для Windows: оболочка над winws2 (zapret2) со стратегиями Flowseal,
//! автоподбором и сторожем как в Android-версии и встроенным прокси для Telegram.

mod checks;
mod diag;
mod engine;
mod settings;
mod strategies;
mod system;
mod tgproxy;
mod update;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, WindowEvent};

use checks::CheckResult;
use engine::{push_log, Engine, Log};
use settings::Settings;
use strategies::{IpsetMode, Options, Paths, Strategy, YoutubeWs};

#[derive(Clone, Debug, Default, Serialize)]
struct Progress {
    index: usize,
    total: usize,
    current: String,
}

struct App {
    paths: Paths,
    /// Стратегии читаются из папки движка один раз: get_state зовётся каждую секунду.
    strategies: Vec<Strategy>,
    ipset: Mutex<IpsetMode>,
    /// Тема, применённая к окну: 0 — ещё нет, 1 — светлая, 2 — тёмная.
    theme_applied: AtomicU8,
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
    /// Ход обновления для окна: «Скачиваю 40 %», «Устанавливаю…».
    updating: Mutex<Option<String>>,
    update_checking: AtomicBool,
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
        self.strategies.iter().map(|s| s.id.clone()).collect()
    }

    fn start(&self, id: &str) -> anyhow::Result<()> {
        let opts = self.settings.lock().unwrap().options.clone();
        let args = strategies::build_args(&self.paths, id, &opts)?;
        self.engine.lock().unwrap().start(&self.paths.bin, &args, id)
    }

    /// Запуск из подбора: отмена проверяется под той же блокировкой движка, что и ручной выбор,
    /// поэтому подбор не перезапишет стратегию, которую пользователь только что выбрал или выключил.
    fn start_for_pick(&self, id: &str, opts: &Options) -> anyhow::Result<bool> {
        let args = strategies::build_args(&self.paths, id, opts)?;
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

impl App {
    fn new(engine_dir: &std::path::Path, settings_path: PathBuf) -> Arc<App> {
        let paths = Paths::new(engine_dir);
        strategies::ensure_user_lists(&paths);
        let settings = Settings::load(&settings_path);
        let log: Log = Arc::new(Mutex::new(VecDeque::new()));
        Arc::new(App {
            strategies: strategies::list(&paths),
            ipset: Mutex::new(strategies::ipset_mode(&paths)),
            theme_applied: AtomicU8::new(0),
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
            updating: Mutex::new(None),
            update_checking: AtomicBool::new(false),
        })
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
    /// Оформление: light, dark или oled.
    look: &'static str,
    dark: bool,
    ipset: IpsetMode,
    picking: Option<Progress>,
    checking: bool,
    checks: Vec<CheckResult>,
    notice: Option<String>,
    tg_running: bool,
    tg_link: String,
    autostart: bool,
    update: Option<update::UpdateInfo>,
    updating: Option<String>,
    update_checking: bool,
    /// Установлено установщиком — может обновляться само (портативная — только ссылка на релиз).
    installed: bool,
}

/// Тема окна (заголовок и цвета WebView2) — только при изменении.
fn apply_theme(app: &AppHandle, st: &App, dark: bool) {
    let code = if dark { 2 } else { 1 };
    if st.theme_applied.swap(code, Ordering::Relaxed) == code {
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_theme(Some(if dark { tauri::Theme::Dark } else { tauri::Theme::Light }));
    }
}

#[tauri::command]
fn get_state(app: AppHandle, st: AppState) -> StateDto {
    let running = st.running();
    let settings = st.settings.lock().unwrap().clone();
    let dark = settings.dark();
    apply_theme(&app, &st, dark);
    StateDto {
        look: settings.look(),
        dark,
        version: app.package_info().version.to_string(),
        engine_ok: st.paths.bin.join("winws2.exe").exists(),
        elevated: ELEVATED.load(Ordering::Relaxed),
        running,
        strategy: st.engine.lock().unwrap().strategy.clone(),
        strategies: st.strategies.iter().map(|s| StrategyDto { id: s.id.clone(), title: s.title.clone() }).collect(),
        ipset: *st.ipset.lock().unwrap(),
        picking: st.picking.lock().unwrap().clone(),
        checking: st.checking.load(Ordering::Relaxed),
        checks: st.checks.lock().unwrap().clone(),
        notice: st.notice.lock().unwrap().clone(),
        tg_running: st.tg.lock().unwrap().is_some(),
        tg_link: tgproxy::tg_link(settings.tg_port, &settings.tg_secret),
        autostart: AUTOSTART.load(Ordering::Relaxed),
        update: st.update.lock().unwrap().clone(),
        updating: st.updating.lock().unwrap().clone(),
        update_checking: st.update_checking.load(Ordering::Relaxed),
        installed: INSTALLED.load(Ordering::Relaxed),
        settings,
    }
}

static ELEVATED: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);

// ---------- Обновления ----------

/// Проверка новой версии; включено автообновление и версия установлена — сразу ставит.
async fn check_for_update(app: &AppHandle, st: &Arc<App>) {
    if st.update_checking.swap(true, Ordering::Relaxed) {
        return;
    }
    let version = app.package_info().version.to_string();
    let res = update::check(&version).await;
    st.update_checking.store(false, Ordering::Relaxed);
    match res {
        Ok(Some(info)) => {
            st.log(format!("доступна версия {}", info.version));
            *st.update.lock().unwrap() = Some(info);
            let auto = st.settings.lock().unwrap().auto_update;
            if auto && INSTALLED.load(Ordering::Relaxed) && st.picking.lock().unwrap().is_none() {
                if let Err(e) = install_update_now(app, st).await {
                    st.notice(format!("Обновление не установилось: {e}"));
                }
            }
        }
        Ok(None) => *st.update.lock().unwrap() = None,
        Err(e) => st.log(format!("проверка обновлений: {e}")),
    }
}

async fn install_update_now(app: &AppHandle, st: &Arc<App>) -> Result<(), String> {
    let info = st.update.lock().unwrap().clone().ok_or("обновлений нет")?;
    {
        let mut u = st.updating.lock().unwrap();
        if u.is_some() {
            return Ok(());
        }
        *u = Some("Скачиваю…".into());
    }
    st.log(format!("обновление до {}: скачиваю", info.version));
    let st2 = st.clone();
    let res = update::download(&info, move |got, total| {
        if total > 0 {
            *st2.updating.lock().unwrap() = Some(format!("Скачиваю {} %", got * 100 / total));
        }
    })
    .await;
    let setup = match res {
        Ok(p) => p,
        Err(e) => {
            *st.updating.lock().unwrap() = None;
            return Err(e.to_string());
        }
    };
    *st.updating.lock().unwrap() = Some("Устанавливаю…".into());
    st.log("обновление: ставлю и перезапускаю");
    if let Err(e) = update::run_installer(&setup) {
        *st.updating.lock().unwrap() = None;
        return Err(e.to_string());
    }
    st.cancel.store(true, Ordering::Relaxed);
    st.stop();
    tg_stop(st);
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn check_update(app: AppHandle, st: AppState<'_>) -> Result<(), String> {
    let st = st.inner().clone();
    check_for_update(&app, &st).await;
    Ok(())
}

#[tauri::command]
async fn install_update(app: AppHandle, st: AppState<'_>) -> Result<(), String> {
    let st = st.inner().clone();
    if !INSTALLED.load(Ordering::Relaxed) {
        let url = st.update.lock().unwrap().as_ref().map(|u| u.url.clone());
        if let Some(url) = url {
            system::open(&url);
        }
        return Ok(());
    }
    install_update_now(&app, &st).await
}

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
    *st.ipset.lock().unwrap() = strategies::ipset_mode(&st.paths);
    restart_current(&st)
}

#[tauri::command]
fn set_theme(theme: String, app: AppHandle, st: AppState) -> Result<&'static str, String> {
    if !["system", "light", "dark", "oled"].contains(&theme.as_str()) {
        return Err("неизвестная тема".into());
    }
    let look = {
        let mut s = st.settings.lock().unwrap();
        s.theme = theme;
        s.look()
    };
    st.save();
    apply_theme(&app, &st, look != "light");
    Ok(look)
}

/// Асинхронная: schtasks и PowerShell для автозапуска не должны держать окно.
#[tauri::command]
async fn set_flag(name: String, value: bool, app: AppHandle, st: AppState<'_>) -> Result<(), String> {
    let st = st.inner().clone();
    match name.as_str() {
        "watchdog" => st.settings.lock().unwrap().watchdog = value,
        "check_updates" => st.settings.lock().unwrap().check_updates = value,
        "auto_update" => st.settings.lock().unwrap().auto_update = value,
        "autostart" => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            tokio::task::spawn_blocking(move || {
                let r = system::set_autostart(value, &exe);
                AUTOSTART.store(system::autostart_enabled(), Ordering::Relaxed);
                r
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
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
async fn stop_conflicts(st: AppState<'_>) -> Result<Vec<system::Conflict>, String> {
    let pid = own_pid(&st);
    tokio::task::spawn_blocking(move || {
        system::stop_conflicts(pid);
        std::thread::sleep(Duration::from_millis(800));
        system::conflicts(pid)
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_conflicts(st: AppState<'_>) -> Result<Vec<system::Conflict>, String> {
    let pid = own_pid(&st);
    tokio::task::spawn_blocking(move || system::conflicts(pid)).await.map_err(|e| e.to_string())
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
    {
        let mut p = st.picking.lock().unwrap();
        if p.is_some() {
            return;
        }
        *p = Some(Progress::default());
    }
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
    let own = st.engine.lock().unwrap().pid();
    let others = tokio::task::spawn_blocking(move || system::conflicts(own)).await.unwrap_or_default();
    if !others.is_empty() {
        let names: Vec<String> = others.into_iter().map(|c| c.name).collect();
        st.notice(format!("Работает другая программа обхода ({}) — остановите её, иначе стратегии не проверить", names.join(", ")));
        return;
    }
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
    // Режим обхода для видео (YouTube WS) тоже подбирается: в части сетей он рвёт TCP-соединения
    // с googlevideo.com, и тогда видео открывается только без него (проверено на ПК в России).
    let mut opts = st.settings.lock().unwrap().options.clone();

    for (i, id) in order.iter().enumerate() {
        *st.picking.lock().unwrap() = Some(Progress { index: i + 1, total, current: id.clone() });
        match st.start_for_pick(id, &opts) {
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
        // YouTube и превью открываются, а видеоузел нет — пробуем другие режимы YouTube WS.
        let ok = |r: &[CheckResult], id: &str| r.iter().any(|c| c.id == id && c.ok);
        if !passed(&res) && ok(&res, "youtube") && ok(&res, "thumbs") && !ok(&res, "video") {
            for ws in [YoutubeWs::Disabled, YoutubeWs::WsDisorder2, YoutubeWs::WsFake, YoutubeWs::WsDisorder] {
                if ws == opts.youtube_ws {
                    continue;
                }
                let alt = Options { youtube_ws: ws, ..opts.clone() };
                match st.start_for_pick(id, &alt) {
                    Ok(true) => {}
                    Ok(false) => return cancelled(st),
                    Err(_) => continue,
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let r = checks::run(host.as_deref()).await;
                let video = ok(&r, "video");
                st.log(format!("{}: видео с режимом {} — {}", title(id), ws_title(ws), if video { "открывается" } else { "нет" }));
                if passed(&r) {
                    opts = alt;
                    res = r;
                    break;
                }
            }
        }
        *st.checks.lock().unwrap() = res.clone();
        let sc = checks::score(&res);
        let fails: Vec<String> =
            res.iter().filter(|c| !c.ok).map(|c| format!("{} — {}", c.title, c.error.clone().unwrap_or_default())).collect();
        st.log(format!(
            "{}: {}/{} за {} мс{}",
            title(id),
            sc.0,
            res.len(),
            sc.1,
            if fails.is_empty() { String::new() } else { format!(" ({})", fails.join("; ")) }
        ));
        if passed(&res) {
            // Второй круг: случайный успех на одном соединении не считается.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let again = checks::run(host.as_deref()).await;
            *st.checks.lock().unwrap() = again.clone();
            if st.cancel.load(Ordering::Relaxed) {
                return cancelled(st);
            }
            if passed(&again) {
                let ws_changed = {
                    let mut s = st.settings.lock().unwrap();
                    s.strategy = Some(id.clone());
                    s.enabled = true;
                    s.mark_good(id);
                    let changed = s.options.youtube_ws != opts.youtube_ws;
                    s.options.youtube_ws = opts.youtube_ws;
                    changed
                };
                st.save();
                if ws_changed {
                    st.notice(format!("Работает: {} (обход для видео — {})", title(id), ws_title(opts.youtube_ws)));
                } else {
                    st.notice(format!("Работает: {}", title(id)));
                }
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
            let opts = st.settings.lock().unwrap().options.clone();
            if !matches!(st.start_for_pick(&id, &opts), Ok(true)) {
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

fn ws_title(ws: YoutubeWs) -> &'static str {
    match ws {
        YoutubeWs::Disabled => "выключен",
        YoutubeWs::WsDisorder => "обычный",
        YoutubeWs::WsDisorder2 => "усиленный",
        YoutubeWs::WsFake => "с фейком",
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
    let args: Vec<String> = std::env::args().collect();
    // Диагностика без окна (нужны права администратора):
    //   --diag <файл> [часть имени] — каждая стратегия проверками приложения и curl;
    //   --diag-pick <файл> — настоящий автоподбор с настройками рядом с файлом, журнал — в файл.
    let diag_dir = || {
        [std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("engine")))]
            .into_iter()
            .flatten()
            .chain(std::iter::once(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../engine")))
            .find(|d| d.join("bin").join("winws2.exe").exists())
            .unwrap_or_else(|| PathBuf::from("engine"))
    };
    if let Some(i) = args.iter().position(|a| a == "--diag" || a == "--diag-pick") {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let out = args.get(i + 1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("tube-dpi-diag.txt"));
        if args[i] == "--diag" {
            diag::run(&diag_dir(), out, args.get(i + 2).cloned());
        } else {
            let st = App::new(&diag_dir(), out.with_extension("settings.json"));
            let rt = tokio::runtime::Runtime::new().expect("runtime");
            let start = std::time::Instant::now();
            rt.block_on(pick(&st));
            st.stop();
            let mut lines: Vec<String> = st.log.lock().unwrap().iter().cloned().collect();
            lines.push(format!("итог: {:?} за {} с", st.notice.lock().unwrap(), start.elapsed().as_secs()));
            let _ = std::fs::write(&out, lines.join("\n"));
        }
        return;
    }
    let minimized = std::env::args().any(|a| a == "--minimized");
    // WinDivert работает только с правами администратора: без них — перезапуск через UAC.
    // Отказались в окне UAC — приложение открывается без обхода и говорит, почему.
    let elevated = system::is_elevated();
    let no_elevate = std::env::args().any(|a| a == "--no-elevate");
    if !elevated && !no_elevate && system::relaunch_elevated() {
        return;
    }
    ELEVATED.store(elevated, Ordering::Relaxed);
    INSTALLED.store(update::installed(), Ordering::Relaxed);
    // Один криптопровайдер rustls на всё приложение: иначе WebSocket к Telegram падает,
    // если в сборку попадут сразу ring и aws-lc-rs.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_window(app)))
        .setup(move |app| {
            let handle = app.handle().clone();
            let engine_dir = engine_dir(&handle);
            let config_dir = app.path().app_config_dir()?;
            engine::set_log_file(&config_dir.join("tube-dpi.log"));
            let st = App::new(&engine_dir, config_dir.join("settings.json"));
            st.log(format!("Tube DPI {} · движок {} · права администратора: {}", app.package_info().version, engine_dir.display(), ELEVATED.load(Ordering::Relaxed)));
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
                // Обновления: при старте и раз в 6 часов, пока включена проверка.
                let _ = upd;
                loop {
                    if st2.settings.lock().unwrap().check_updates {
                        check_for_update(&h2, &st2).await;
                    }
                    tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
                }
            });
            tauri::async_runtime::spawn(watchdog(handle.clone(), st.clone()));

            // Окно создаётся здесь, а не из tauri.conf.json: нужна своя папка данных WebView2 (system::webview_dir).
            let config = app.config().app.windows.first().cloned().expect("window config");
            let data_dir = system::webview_dir(ELEVATED.load(Ordering::Relaxed));
            st.log(format!("WebView2: {}", data_dir.display()));
            let look = st.settings.lock().unwrap().look();
            let dark = look != "light";
            st.theme_applied.store(if dark { 2 } else { 1 }, Ordering::Relaxed);
            let bg = match look {
                "oled" => tauri::window::Color(0, 0, 0, 0xff),
                "dark" => tauri::window::Color(0x16, 0x14, 0x1d, 0xff),
                _ => tauri::window::Color(0xf5, 0xf3, 0xfb, 0xff),
            };
            let window = tauri::WebviewWindowBuilder::from_config(&handle, &config)?
                .data_directory(data_dir)
                .theme(Some(if dark { tauri::Theme::Dark } else { tauri::Theme::Light }))
                .background_color(bg)
                .initialization_script(format!("document.documentElement.dataset.theme = '{look}'"))
                .build()?;
            fit_to_screen(&window);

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
            set_theme,
            check_update,
            install_update,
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

/// Окно по умолчанию (480×720) на маленьком экране с масштабом 150 % не помещается по высоте:
/// уменьшить до рабочей области монитора и поставить по центру.
fn fit_to_screen(window: &tauri::WebviewWindow) {
    let Ok(Some(monitor)) = window.current_monitor() else { return };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let (aw, ah) = (area.size.width as f64 / scale, area.size.height as f64 / scale);
    let Ok(size) = window.outer_size() else { return };
    let (w, h) = (size.width as f64 / scale, size.height as f64 / scale);
    let (nw, nh) = (w.min(aw - 24.0), h.min(ah - 24.0));
    if nw < w || nh < h {
        let _ = window.set_size(tauri::LogicalSize::new(nw.max(420.0), nh.max(480.0)));
    }
    let _ = window.center();
}

/// Папка движка: рядом с exe (установка и портативная версия), при разработке — TubeDPI/engine.
fn engine_dir(app: &AppHandle) -> PathBuf {
    let candidates = [
        app.path().resource_dir().ok().map(|d| d.join("engine")),
        std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("engine"))),
        Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../engine")),
    ];
    let dir = candidates
        .into_iter()
        .flatten()
        .find(|d| d.join("bin").join("winws2.exe").exists())
        .unwrap_or_else(|| PathBuf::from("engine"));
    plain_path(dir)
}

/// Tauri отдаёт папку ресурсов «дословным» путём `\\?\C:\Program Files\...`, а winws2 (cygwin)
/// такие пути не открывает («bad file ...lua»): в установленных 0.6–0.6.1 ни одна стратегия не запускалась.
fn plain_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().into_owned();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p,
    }
}

#[cfg(test)]
mod path_tests {
    use super::plain_path;
    use std::path::PathBuf;

    #[test]
    fn strips_verbatim_prefix() {
        assert_eq!(plain_path(PathBuf::from(r"\\?\C:\Program Files\Tube DPI\engine")), PathBuf::from(r"C:\Program Files\Tube DPI\engine"));
        assert_eq!(plain_path(PathBuf::from(r"\\?\UNC\srv\share\e")), PathBuf::from(r"\\srv\share\e"));
        assert_eq!(plain_path(PathBuf::from(r"C:\a")), PathBuf::from(r"C:\a"));
    }
}
