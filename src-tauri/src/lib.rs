//! Tube DPI для Windows: оболочка над winws2 (zapret2) со стратегиями Flowseal,
//! автоподбором и сторожем как в Android-версии и встроенным прокси для Telegram.

mod checks;
mod diag;
mod engine;
mod settings;
mod strategies;
mod system;
mod tgproxy;
mod service;
mod tray;
mod update;
mod report;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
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
    /// Последний подбор нашёл стратегию, с которой работает всё (иначе сторож не дёргает подбор каждые 2 минуты).
    pick_full: AtomicBool,
    /// Подбор попросили снова, пока отменённый ещё не закончился.
    repick: AtomicBool,
    cancel: AtomicBool,
    checking: AtomicBool,
    checks: Mutex<Vec<CheckResult>>,
    /// Итог последней проверки для трея: номер запуска движка, оценка и текст.
    verdict: Mutex<Option<(u64, tray::Kind, String)>>,
    /// Что-то изменилось — обновить трей (задаётся при старте окна; в --diag-pick не задаётся).
    on_change: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Короткое сообщение для пользователя: итог подбора, ошибка запуска.
    notice: Mutex<Option<String>>,
    /// Работающий прокси Telegram: номер запуска и канал остановки.
    tg: Mutex<Option<(u64, tokio::sync::watch::Sender<bool>)>>,
    tg_runs: std::sync::atomic::AtomicU64,
    update: Mutex<Option<update::UpdateInfo>>,
    /// Ход обновления для окна: «Скачиваю 40 %», «Устанавливаю…».
    updating: Mutex<Option<String>>,
    update_checking: AtomicBool,
    /// Запущена игра с античитом (название античита): движок в это время не перезапускается.
    game: Mutex<Option<&'static str>>,
    /// Интернет идёт через VPN (имя адаптера): обход не нужен, проверки и подбор не идут.
    vpn: Mutex<Option<String>>,
}

impl App {
    fn log(&self, line: impl Into<String>) {
        push_log(&self.log, line);
    }

    fn notice(&self, text: impl Into<String>) {
        let text = text.into();
        self.log(format!("• {text}"));
        *self.notice.lock().unwrap() = Some(text);
        self.changed();
    }

    fn changed(&self) {
        if let Some(f) = self.on_change.get() {
            f();
        }
    }

    fn generation(&self) -> u64 {
        self.engine.lock().unwrap().generation
    }

    /// Результат проверки: в окно — всегда, в трей — если движок с тех пор не перезапускался.
    fn record(&self, generation: u64, res: Vec<CheckResult>) {
        self.record_verdict(generation, &res);
        *self.checks.lock().unwrap() = res;
        self.changed();
    }

    /// Только итог для трея (сторож проверяет без Discord — список проверок в окне не меняется).
    fn record_verdict(&self, generation: u64, res: &[CheckResult]) {
        if self.generation() == generation && self.running() {
            let (kind, text) = tray::judge(res);
            *self.verdict.lock().unwrap() = Some((generation, kind, text));
        }
        self.changed();
    }

    fn save(&self) {
        self.settings.lock().unwrap().save(&self.settings_path);
    }

    fn strategy_ids(&self) -> Vec<String> {
        self.strategies.iter().map(|s| s.id.clone()).collect()
    }

    /// Стратегия есть в папке движка: имя из окна или settings.json не может указать на чужой .bat.
    fn known(&self, id: &str) -> bool {
        self.strategies.iter().any(|s| s.id == id)
    }

    fn start(&self, id: &str) -> anyhow::Result<()> {
        if !self.known(id) {
            anyhow::bail!("нет стратегии {id}");
        }
        let (opts, prefer) = {
            let s = self.settings.lock().unwrap();
            (s.options.clone(), s.good.clone())
        };
        self.engine.lock().unwrap().start(&self.paths, id, &opts, &prefer)
    }

    /// Запуск из подбора: отмена проверяется под той же блокировкой движка, что и ручной выбор,
    /// поэтому подбор не перезапишет стратегию, которую пользователь только что выбрал или выключил.
    fn start_for_pick(&self, id: &str, opts: &Options) -> anyhow::Result<bool> {
        if !self.known(id) {
            anyhow::bail!("нет стратегии {id}");
        }
        let prefer = self.settings.lock().unwrap().good.clone();
        let mut engine = self.engine.lock().unwrap();
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        engine.start(&self.paths, id, opts, &prefer)?;
        Ok(true)
    }

    /// Подбор отменён: вернуть то, что выбрано в настройках (или выключить, если обход выключен).
    fn restore_after_cancel(&self) {
        let (enabled, selected) = {
            let s = self.settings.lock().unwrap();
            (s.enabled, s.strategy.clone())
        };
        let (opts, prefer) = {
            let s = self.settings.lock().unwrap();
            (s.options.clone(), s.good.clone())
        };
        let mut engine = self.engine.lock().unwrap();
        if !enabled {
            engine.stop();
            return;
        }
        if engine.strategy.is_some() && engine.strategy == selected {
            return;
        }
        match selected.filter(|id| self.known(id)) {
            Some(id) => {
                if engine.start(&self.paths, &id, &opts, &prefer).is_err() {
                    engine.stop();
                }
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

    /// Игра с античитом запущена, а обход работает: перезапуск движка (смена стратегии, подбор) выключил бы
    /// обход до конца игры — античит не даёт открыть WinDivert заново. Возвращает название античита.
    fn game_lock(&self) -> Option<&'static str> {
        let game = system::anticheat();
        *self.game.lock().unwrap() = game;
        game.filter(|_| self.running())
    }
}

/// Проверки с запомненным видеоузлом YouTube. Узел сети меняется (VPN, другой провайдер, перестройка CDN):
/// YouTube открывается, а старый узел нет — узнать новый и проверить ещё раз, иначе «не работает» любая стратегия.
async fn checks_fresh(st: &App) -> Vec<CheckResult> {
    let host = st.settings.lock().unwrap().video_host.clone();
    let res = checks::run(host.as_deref()).await;
    let ok = |id: &str| res.iter().any(|c| c.id == id && c.ok);
    if !ok("youtube") || (host.is_some() && ok("video")) {
        return res;
    }
    // Страница просмотра весит около мегабайта: искать узел не чаще раза в минуту (подбор проверяет десятки стратегий).
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return res;
        }
        *last = Some(std::time::Instant::now());
    }
    match checks::discover_video_host().await {
        Some(h) if host.as_deref() != Some(h.as_str()) => {
            st.log(format!("видеоузел: {h}"));
            st.settings.lock().unwrap().video_host = Some(h.clone());
            st.save();
            checks::run(Some(&h)).await
        }
        _ => res,
    }
}

fn game_text(game: &str) -> String {
    format!("Идёт игра с античитом ({game}): он не даёт перезапустить обход. Стратегия сменится после закрытия игры")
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
            engine: Mutex::new(if service::remote() { Engine::new_remote(log.clone()) } else { Engine::new(log.clone()) }),
            log,
            picking: Mutex::new(None),
            pick_full: AtomicBool::new(true),
            repick: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            checking: AtomicBool::new(false),
            checks: Mutex::new(Vec::new()),
            verdict: Mutex::new(None),
            on_change: std::sync::OnceLock::new(),
            notice: Mutex::new(None),
            tg: Mutex::new(None),
            tg_runs: std::sync::atomic::AtomicU64::new(0),
            update: Mutex::new(None),
            updating: Mutex::new(None),
            update_checking: AtomicBool::new(false),
            game: Mutex::new(None),
            vpn: Mutex::new(None),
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
    game: Option<&'static str>,
    vpn: Option<String>,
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

#[tauri::command(async)]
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
        game: *st.game.lock().unwrap(),
        vpn: st.vpn.lock().unwrap().clone(),
        settings,
    }
}

/// Идентификатор из tauri.conf.json: по нему плагин single-instance называет своё окно.
const APP_ID: &str = "com.tube.dpi.desktop";

/// Можно управлять движком: с правами администратора или через службу.
static ELEVATED: AtomicBool = AtomicBool::new(false);
/// Процесс действительно с правами администратора (папка WebView2, уборка папки программы).
static ADMIN: AtomicBool = AtomicBool::new(false);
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
            st.changed();
            let auto = {
                let s = st.settings.lock().unwrap();
                s.auto_update && s.skip_auto_update.as_deref() != st.update.lock().unwrap().as_ref().map(|u| u.version.as_str())
            };
            // Во время игры с античитом не ставить: установка перезапускает движок, и обход пропал бы до конца игры.
            let game = tokio::task::spawn_blocking(system::anticheat).await.ok().flatten();
            if auto && game.is_some() {
                st.log("обновление отложено: идёт игра с античитом");
            }
            if auto && game.is_none() && can_self_update() && st.picking.lock().unwrap().is_none() {
                if let Err(e) = install_update_now(app, st).await {
                    st.notice(format!("Обновление не установилось: {e}"));
                }
            }
        }
        Ok(None) => *st.update.lock().unwrap() = None,
        Err(e) => st.log(format!("проверка обновлений: {e}")),
    }
}

/// Ставить обновление само можно только установленной в Program Files версии — через службу или с правами
/// администратора: в папку, куда пишут обычные пользователи, установщик могли бы подменить.
fn can_self_update() -> bool {
    INSTALLED.load(Ordering::Relaxed) && (service::remote() || ADMIN.load(Ordering::Relaxed)) && system::in_program_files()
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
    if service::remote() {
        // Скачивает, проверяет и ставит служба; помощник закроет программу и запустит новую версию.
        let show = app.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false));
        *st.updating.lock().unwrap() = Some("Устанавливаю…".into());
        st.changed();
        st.log(format!("обновление до {}: ставит служба", info.version));
        let r = tokio::task::spawn_blocking(move || service::command(&service::Request::Update { show })).await;
        if let Err(e) = r.map_err(|e| e.to_string()).and_then(|r| r.map_err(|e| e.to_string())) {
            *st.updating.lock().unwrap() = None;
            st.changed();
            return Err(e);
        }
        return Ok(());
    }
    st.log(format!("обновление до {}: скачиваю", info.version));
    let st2 = st.clone();
    st.changed();
    let shown = std::sync::atomic::AtomicU64::new(u64::MAX);
    let res = update::download(&info, move |got, total| {
        let pct = if total > 0 { got * 100 / total } else { u64::MAX };
        if total > 0 && shown.swap(pct, Ordering::Relaxed) != pct {
            *st2.updating.lock().unwrap() = Some(format!("Скачиваю {pct} %"));
            st2.changed();
        }
    })
    .await;
    let setup = match res {
        Ok(p) => p,
        Err(e) => {
            *st.updating.lock().unwrap() = None;
            st.changed();
            return Err(e.to_string());
        }
    };
    *st.updating.lock().unwrap() = Some("Устанавливаю…".into());
    st.changed();
    st.log("обновление: закрываюсь, помощник ставит новую версию и запускает её");
    let minimized = app.get_webview_window("main").is_none_or(|w| !w.is_visible().unwrap_or(false));
    if let Err(e) = update::run_installer(&setup, &info.version, minimized) {
        *st.updating.lock().unwrap() = None;
        st.changed();
        return Err(e.to_string());
    }
    // winws2 и прокси останавливаются сразу: их файлы и порт освобождаются до установки.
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
    install_or_open_update(&app, &st).await
}

/// Обновление по одной кнопке. Через службу — без окон; без службы (портативная версия, служба не отвечает) —
/// скачивается само, одно окно UAC, тихая установка и запуск новой версии. Только если GitHub не дал
/// контрольную сумму — открывается страница релиза: непроверенный файл не ставим.
async fn install_or_open_update(app: &AppHandle, st: &Arc<App>) -> Result<(), String> {
    let (url, verified) = match st.update.lock().unwrap().as_ref() {
        Some(u) => (u.url.clone(), u.sha256.is_some()),
        None => return Err("обновлений нет".into()),
    };
    if !verified {
        system::open(&url);
        return Ok(());
    }
    if can_self_update() {
        return install_update_now(app, st).await;
    }
    install_update_user(app, st).await
}

async fn install_update_user(app: &AppHandle, st: &Arc<App>) -> Result<(), String> {
    let info = st.update.lock().unwrap().clone().ok_or("обновлений нет")?;
    {
        let mut u = st.updating.lock().unwrap();
        if u.is_some() {
            return Ok(());
        }
        *u = Some("Скачиваю…".into());
    }
    st.changed();
    st.log(format!("обновление до {}: скачиваю, установка — после подтверждения в окне Windows", info.version));
    let _ = tokio::task::spawn_blocking(update::cleanup_user).await;
    let st2 = st.clone();
    let shown = std::sync::atomic::AtomicU64::new(u64::MAX);
    let res = update::download_to(&info, &update::user_update_dir(), move |got, total| {
        let pct = if total > 0 { got * 100 / total } else { u64::MAX };
        if total > 0 && shown.swap(pct, Ordering::Relaxed) != pct {
            *st2.updating.lock().unwrap() = Some(format!("Скачиваю {pct} %"));
            st2.changed();
        }
    })
    .await;
    let fail = |e: String| {
        *st.updating.lock().unwrap() = None;
        st.changed();
        Err(e)
    };
    let setup = match res {
        Ok(p) => p,
        Err(e) => return fail(e.to_string()),
    };
    let sha = info.sha256.clone().unwrap_or_default();
    let minimized = app.get_webview_window("main").is_none_or(|w| !w.is_visible().unwrap_or(false));
    if let Err(e) = update::run_user_installer(&setup, &sha, minimized) {
        return fail(e.to_string());
    }
    *st.updating.lock().unwrap() = Some("Устанавливаю…".into());
    st.changed();
    st.log("обновление: закрываюсь, помощник ставит новую версию (окно Windows попросит разрешение) и запускает её");
    // Свой winws2 и прокси — остановить: установленная версия запустит свои (через службу).
    st.cancel.store(true, Ordering::Relaxed);
    st.stop();
    tg_stop(st);
    app.exit(0);
    Ok(())
}

static AUTOSTART: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn get_log(st: AppState) -> Vec<String> {
    st.log.lock().unwrap().iter().cloned().collect()
}

/// Включить или выключить обход (окно и трей).
fn set_bypass(app: &AppHandle, st: &Arc<App>, on: bool) -> Result<(), String> {
    if !on {
        st.settings.lock().unwrap().enabled = false;
        st.save();
        st.cancel.store(true, Ordering::Relaxed);
        st.stop();
        *st.notice.lock().unwrap() = None;
        st.changed();
        return Ok(());
    }
    if !ELEVATED.load(Ordering::Relaxed) {
        return Err("нужны права администратора".into());
    }
    let selected = st.settings.lock().unwrap().strategy.clone();
    match selected.filter(|s| st.known(s)) {
        Some(id) => {
            st.cancel.store(true, Ordering::Relaxed);
            // Включено сохраняется только после удачного запуска: иначе сторож перезапускал бы сбойную.
            // Исключение — игра с античитом: обход включится сам, когда её закроют.
            if let Err(e) = st.start(&id) {
                if let Some(game) = system::anticheat() {
                    st.settings.lock().unwrap().enabled = true;
                    st.save();
                    st.notice(format!("Античит игры ({game}) не даёт включить обход — он включится сам после её закрытия"));
                    return Ok(());
                }
                return Err(e.to_string());
            }
            st.settings.lock().unwrap().enabled = true;
            st.save();
            *st.notice.lock().unwrap() = None;
            spawn_check(st.clone(), 2500);
            spawn_reset(st.clone());
        }
        None => {
            st.settings.lock().unwrap().enabled = true;
            st.save();
            spawn_pick(app.clone(), st.clone());
        }
    }
    st.changed();
    Ok(())
}

/// Выбрать стратегию вручную (окно и трей): подбор, если идёт, останавливается.
fn choose_strategy(st: &Arc<App>, id: &str) -> Result<(), String> {
    if !st.known(id) {
        return Err("нет такой стратегии".into());
    }
    if !ELEVATED.load(Ordering::Relaxed) {
        return Err("нужны права администратора".into());
    }
    if let Some(game) = st.game_lock() {
        // Во время игры с античитом winws2 не перезапускается — смена переключателем внутри работающего
        // (сборка совместимых стратегий, см. strategies::build_switchable). Только вручную: сторож и подбор
        // во время игры стратегию не меняют.
        st.cancel.store(true, Ordering::Relaxed);
        let switched = st.engine.lock().unwrap().switch(&st.paths, id);
        return match switched {
            Ok(()) => {
                st.log(format!("игра ({game}): стратегия сменена без перезапуска — {id}"));
                {
                    let mut s = st.settings.lock().unwrap();
                    s.strategy = Some(id.to_string());
                    s.enabled = true;
                }
                st.save();
                *st.notice.lock().unwrap() = None;
                st.changed();
                spawn_check(st.clone(), 2500);
                Ok(())
            }
            Err(e) => {
                st.log(format!("смена во время игры: {e}"));
                // Из трея ошибка не видна — сообщение и в окне.
                let text = format!("Идёт игра с античитом ({game}): эту стратегию нельзя включить без перезапуска обхода. Выберите её после закрытия игры");
                st.notice(text.clone());
                Err(text)
            }
        };
    }
    st.cancel.store(true, Ordering::Relaxed);
    st.start(id).map_err(|e| e.to_string())?;
    {
        let mut s = st.settings.lock().unwrap();
        s.strategy = Some(id.to_string());
        s.enabled = true;
    }
    st.save();
    *st.notice.lock().unwrap() = None;
    st.changed();
    spawn_check(st.clone(), 2500);
    spawn_reset(st.clone());
    Ok(())
}

#[tauri::command(async)]
fn set_enabled(on: bool, app: AppHandle, st: AppState) -> Result<(), String> {
    set_bypass(&app, st.inner(), on)
}

#[tauri::command(async)]
fn select_strategy(id: String, st: AppState) -> Result<(), String> {
    choose_strategy(st.inner(), &id)
}

#[tauri::command]
fn auto_pick(app: AppHandle, st: AppState) {
    if ELEVATED.load(Ordering::Relaxed) {
        spawn_pick(app, st.inner().clone());
    }
}

#[tauri::command]
fn cancel_pick(st: AppState) {
    st.cancel.store(true, Ordering::Relaxed);
}

/// Проверка YouTube через текущую стратегию; итог — в окно и трей.
async fn check_now(st: &Arc<App>) {
    if st.checking.swap(true, Ordering::Relaxed) {
        return;
    }
    st.changed();
    let generation = st.generation();
    let res = checks_fresh(st).await;
    st.checking.store(false, Ordering::Relaxed);
    st.record(generation, res);
}

/// Через 2 с после включения стратегии — оборвать зависшие соединения Discord и браузеров к YouTube и Discord:
/// открытые без обхода или через неподходящую стратегию, они висят минуту-две, хотя обход уже работает.
fn spawn_reset(st: Arc<App>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !st.running() {
            return;
        }
        let host = st.settings.lock().unwrap().video_host.clone();
        let n = tokio::task::spawn_blocking(move || {
            if service::remote() {
                service::call(&service::Request::Reset { video_host: host }).ok().and_then(|r| r.count).unwrap_or(0)
            } else {
                system::reset_connections(host.as_deref())
            }
        })
        .await
        .unwrap_or(0);
        if n > 0 {
            st.log(format!("сброшено зависших соединений: {n}"));
        }
    });
}

/// Проверка в фоне через delay_ms (после запуска стратегии — дать ей подняться).
fn spawn_check(st: Arc<App>, delay_ms: u64) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        if st.picking.lock().unwrap().is_none() && st.running() {
            check_now(&st).await;
        }
    });
}

#[tauri::command]
async fn run_checks(st: AppState<'_>) -> Result<(), String> {
    let st = st.inner().clone();
    check_now(&st).await;
    Ok(())
}

#[tauri::command(async)]
fn set_options(options: Options, st: AppState) -> Result<(), String> {
    if !strategies::ports_ok(&options.game_tcp) || !strategies::ports_ok(&options.game_udp) {
        return Err("Порты — только цифры, запятые и дефисы, например 1024-65535".into());
    }
    st.settings.lock().unwrap().options = options;
    st.save();
    restart_current(st.inner())
}

/// Настройки сменили во время игры с античитом — применить после её закрытия (сторож).
static RESTART_AFTER_GAME: AtomicBool = AtomicBool::new(false);

fn restart_current(st: &Arc<App>) -> Result<(), String> {
    // Во время игры с античитом перезапуск выключил бы обход до её конца — настройки применятся после игры.
    if let Some(game) = st.game_lock() {
        RESTART_AFTER_GAME.store(true, Ordering::Relaxed);
        st.notice(format!("Идёт игра с античитом ({game}): настройки обхода применятся после её закрытия"));
        return Ok(());
    }
    let current = st.engine.lock().unwrap().strategy.clone();
    if let Some(id) = current {
        st.start(&id).map_err(|e| e.to_string())?;
        st.changed();
        spawn_check(st.clone(), 2500);
    }
    Ok(())
}

/// Режим IP-списка пишется в папку программы: через службу или с правами администратора.
fn apply_ipset(st: &App, mode: IpsetMode) -> anyhow::Result<()> {
    if service::remote() {
        service::command(&service::Request::Ipset { mode })?;
        Ok(())
    } else {
        strategies::set_ipset_mode(&st.paths, mode)
    }
}

#[tauri::command(async)]
fn set_ipset(mode: IpsetMode, st: AppState) -> Result<(), String> {
    apply_ipset(&st, mode).map_err(|e| e.to_string())?;
    *st.ipset.lock().unwrap() = strategies::ipset_mode(&st.paths);
    st.settings.lock().unwrap().ipset = Some(mode);
    st.save();
    restart_current(st.inner())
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
    st.changed();
    Ok(look)
}

/// Прокси для Telegram (окно и трей).
fn set_telegram(app: &AppHandle, st: &Arc<App>, on: bool) {
    st.settings.lock().unwrap().tg_enabled = on;
    st.save();
    if on {
        tg_start(app, st);
    } else {
        tg_stop(st);
    }
    st.changed();
}

fn open_telegram(st: &App) {
    let link = {
        let s = st.settings.lock().unwrap();
        tgproxy::tg_link(s.tg_port, &s.tg_secret)
    };
    system::open(&link);
}

/// Асинхронная: обращение к службе за автозапуском не должно держать окно.
#[tauri::command]
async fn set_flag(name: String, value: bool, app: AppHandle, st: AppState<'_>) -> Result<(), String> {
    let st = st.inner().clone();
    match name.as_str() {
        "watchdog" => st.settings.lock().unwrap().watchdog = value,
        "check_updates" => st.settings.lock().unwrap().check_updates = value,
        "auto_update" => st.settings.lock().unwrap().auto_update = value,
        "autostart" => {
            // Автозапуск — значение HKLM\…\Run: программа стартует при входе любого пользователя без прав
            // и без окна UAC, движком управляет служба. Только у установленной версии.
            if !(INSTALLED.load(Ordering::Relaxed) && system::in_program_files()) {
                return Err("Запуск вместе с Windows — только у установленной версии".into());
            }
            tokio::task::spawn_blocking(move || {
                let r = if service::remote() {
                    service::command(&service::Request::Autostart { on: value }).map(|_| ())
                } else if ADMIN.load(Ordering::Relaxed) {
                    service::set_run_value(value)
                } else {
                    Err(anyhow::anyhow!("служба Tube DPI не отвечает"))
                };
                AUTOSTART.store(service::autostart_enabled(), Ordering::Relaxed);
                r
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            st.settings.lock().unwrap().autostart = value;
        }
        "telegram" => set_telegram(&app, &st, value),
        _ => return Err(format!("неизвестная настройка {name}")),
    }
    st.save();
    st.changed();
    Ok(())
}

#[tauri::command]
fn tg_open(st: AppState) {
    open_telegram(&st);
}

#[tauri::command]
async fn stop_conflicts(st: AppState<'_>) -> Result<Vec<system::Conflict>, String> {
    let pid = own_pid(&st);
    tokio::task::spawn_blocking(move || {
        if service::remote() {
            let _ = service::command(&service::Request::StopConflicts);
        } else {
            system::stop_conflicts(pid);
        }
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
    let file = st.paths.lists.join(name);
    if ADMIN.load(Ordering::Relaxed) {
        // С правами администратора Блокнот тоже был бы с правами, и его окно «Открыть» дало бы их пользователю
        // за компьютером. Через проводник файл открывается обычной программой без прав.
        system::open_file_as_user(&file);
    } else {
        system::open_in_notepad(&file);
    }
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

/// «Отчёт о проблеме»: файл на рабочем столе (показывается в проводнике) и тот же текст — для буфера обмена.
#[tauri::command]
async fn make_report(app: AppHandle, st: AppState<'_>) -> Result<(String, String), String> {
    let st = st.inner().clone();
    let version = app.package_info().version.to_string();
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let text = report::build(&st, &version);
        let path = report::save(&text, &dir)?;
        st.log(format!("отчёт о проблеме сохранён: {}", path.display()));
        Ok((path.display().to_string(), text))
    })
    .await
    .map_err(|e| e.to_string())?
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
            // Прошлый подбор ещё заканчивается (например, его только что отменили) — запустить новый после него.
            if st.cancel.load(Ordering::Relaxed) {
                st.repick.store(true, Ordering::Relaxed);
            }
            return;
        }
        *p = Some(Progress::default());
    }
    st.cancel.store(false, Ordering::Relaxed);
    st.changed();
    tauri::async_runtime::spawn(async move {
        pick(&st).await;
        *st.picking.lock().unwrap() = None;
        st.changed();
        if st.repick.swap(false, Ordering::Relaxed) && st.settings.lock().unwrap().enabled {
            return spawn_pick(app, st);
        }
        if st.running() {
            spawn_reset(st.clone());
        }
        // Включена «лучшая из неполных» или стратегия после отмены — проверить её для трея.
        let generation = st.generation();
        if st.verdict.lock().unwrap().as_ref().is_none_or(|v| v.0 != generation) {
            spawn_check(st.clone(), 1500);
        }
    });
}

/// Стратегия рабочая, только если открывается всё: YouTube, превью, видео и вход в Discord.
/// Обход сломался во время игры с античитом: перебрать стратегии работающей сборки переключателем — без
/// перезапуска winws2 (его античит не дал бы открыть заново). Сначала рабочие в этой сети (они первые в
/// сборке). Нашлась — остаётся; нет — лучшая из неполных или прежняя. false — сборки нет или ничего не помогло.
async fn game_switch_pick(st: &Arc<App>, game: &str) -> bool {
    let st2 = st.clone();
    let (bundle, current) = tokio::task::spawn_blocking(move || {
        let mut e = st2.engine.lock().unwrap();
        (e.bundle(), e.strategy.clone())
    })
    .await
    .unwrap_or_default();
    let Some(current) = current else { return false };
    if bundle.len() < 2 {
        return false;
    }
    let order: Vec<String> = bundle.iter().filter(|id| **id != current).cloned().collect();
    st.cancel.store(false, Ordering::Relaxed);
    st.log(format!("игра ({game}): обход не работает — смена внутри сборки без перезапуска"));
    let total = order.len();
    let mut best: Option<(String, (usize, usize, u64))> = None;
    let mut found: Option<String> = None;
    for (i, id) in order.iter().enumerate() {
        if st.cancel.load(Ordering::Relaxed) || system::anticheat().is_none() {
            break;
        }
        *st.picking.lock().unwrap() = Some(Progress { index: i + 1, total, current: id.clone() });
        st.changed();
        let (st2, id2) = (st.clone(), id.clone());
        let ok = tokio::task::spawn_blocking(move || st2.engine.lock().unwrap().switch(&st2.paths, &id2)).await;
        if !matches!(ok, Ok(Ok(()))) {
            continue;
        }
        // Переключатель читает номер раз в секунду; уже открытые соединения доживают со старой стратегией.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let generation = st.generation();
        let res = checks_fresh(st).await;
        st.record(generation, res.clone());
        let sc = checks::score(&res);
        st.log(format!("  {} — {}/{}", title(id), sc.0, res.len()));
        if passed(&res) {
            found = Some(id.clone());
            break;
        }
        let key = (res.iter().any(|c| c.id == "youtube" && c.ok) as usize, sc.0, sc.1);
        if best.as_ref().is_none_or(|(_, b)| (key.0, key.1) > (b.0, b.1) || ((key.0, key.1) == (b.0, b.1) && key.2 < b.2)) {
            best = Some((id.clone(), key));
        }
    }
    *st.picking.lock().unwrap() = None;
    st.changed();
    // Пользователь сам выбрал стратегию, пока шёл перебор, — её не трогать.
    if st.cancel.load(Ordering::Relaxed) {
        return true;
    }
    let keep = found.clone().or_else(|| best.filter(|(_, k)| k.1 > 0).map(|(id, _)| id)).unwrap_or(current.clone());
    let (st2, keep2) = (st.clone(), keep.clone());
    let _ = tokio::task::spawn_blocking(move || st2.engine.lock().unwrap().switch(&st2.paths, &keep2)).await;
    {
        let mut s = st.settings.lock().unwrap();
        s.strategy = Some(keep.clone());
        if found.is_some() {
            s.mark_good(&keep);
        }
    }
    st.save();
    match found {
        Some(id) => {
            st.notice(format!("Во время игры стратегия сменена на {} без перезапуска обхода", title(&id)));
            true
        }
        None => false,
    }
}

fn passed(r: &[CheckResult]) -> bool {
    !r.is_empty() && r.iter().all(|c| c.ok)
}

fn cancelled(st: &App) {
    st.log("подбор отменён");
    st.restore_after_cancel();
}

async fn pick(st: &App) {
    // До остановки движка: во время игры с античитом остановленный обход не запустится до её конца,
    // а через VPN проверки показывают VPN, а не стратегии.
    if let Some(game) = st.game_lock() {
        st.notice(game_text(game));
        return;
    }
    if let Some(vpn) = tokio::task::spawn_blocking(system::vpn_route).await.ok().flatten() {
        *st.vpn.lock().unwrap() = Some(vpn.clone());
        st.notice(format!("Интернет идёт через VPN ({vpn}) — подбирать стратегию сейчас не нужно. Выключите VPN, и обход подберётся сам"));
        return;
    }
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
    let base = checks_fresh(st).await;
    // Провалы этого подбора не портят порядок, если рабочей не найдётся вовсе: тогда дело в сети, а не в стратегиях.
    let failed_before = st.settings.lock().unwrap().failed_at.clone();
    let mut dead = 0;
    if passed(&base) {
        st.log("без обхода YouTube открывается — подбираю всё равно");
    }

    let ids = st.strategy_ids();
    let order = st.settings.lock().unwrap().order(&ids);
    let total = order.len();
    // Лучшая из неполных: сначала те, с которыми открывается YouTube, потом по числу проверок, потом по времени.
    let mut best: Option<(String, (usize, usize, u64))> = None;
    // Режим обхода для видео (YouTube WS) тоже подбирается: в части сетей он рвёт TCP-соединения
    // с googlevideo.com, и тогда видео открывается только без него (проверено на ПК в России).
    let mut opts = st.settings.lock().unwrap().options.clone();
    // Кандидаты проверяются по одному (без сборки с переключателем): так быстрее и проверяется сама стратегия.
    let switch_after = opts.game_switch;
    opts.game_switch = false;

    for (i, id) in order.iter().enumerate() {
        *st.picking.lock().unwrap() = Some(Progress { index: i + 1, total, current: id.clone() });
        st.changed();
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
            // Драйвер WinDivert не открывается (античит игры, другой перехватчик) — дальше перебирать бесполезно.
            dead += 1;
            if dead >= 2 {
                st.settings.lock().unwrap().failed_at = failed_before;
                st.save();
                let why = match system::anticheat() {
                    Some(game) => format!("античит игры ({game}) не даёт его запустить — обход включится сам после её закрытия"),
                    None => "драйвер WinDivert занят — сторож попробует снова".into(),
                };
                st.notice(format!("Обход не запускается: {why}"));
                st.restore_after_cancel();
                return;
            }
            continue;
        }
        dead = 0;
        let mut res = checks_fresh(st).await;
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
                let r = checks_fresh(st).await;
                let video = ok(&r, "video");
                st.log(format!("{}: видео с режимом {} — {}", title(id), ws_title(ws), if video { "открывается" } else { "нет" }));
                if passed(&r) {
                    opts = alt;
                    res = r;
                    break;
                }
            }
        }
        if st.cancel.load(Ordering::Relaxed) {
            return cancelled(st);
        }
        *st.checks.lock().unwrap() = res.clone();
        st.changed();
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
            let generation = st.generation();
            let again = checks_fresh(st).await;
            st.record(generation, again.clone());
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
                st.pick_full.store(true, Ordering::Relaxed);
                // Найденная — со сборкой для смены во время игр (выбранная в ней работает так же, первой).
                if switch_after && !st.cancel.load(Ordering::Relaxed) {
                    let _ = st.start(id);
                }
                if ws_changed {
                    st.notice(format!("Работает: {} (обход для видео — {})", title(id), ws_title(opts.youtube_ws)));
                } else {
                    st.notice(format!("Работает: {}", title(id)));
                }
                return;
            }
        }
        st.settings.lock().unwrap().mark_failed(id);
        let key = (ok(&res, "youtube") as usize, sc.0, sc.1);
        if best.as_ref().is_none_or(|(_, b)| (key.0, key.1) > (b.0, b.1) || ((key.0, key.1) == (b.0, b.1) && key.2 < b.2)) {
            best = Some((id.clone(), key));
        }
    }
    // Пока шла последняя проверка, пользователь мог выбрать стратегию сам — её не трогать.
    if st.cancel.load(Ordering::Relaxed) {
        st.save();
        return cancelled(st);
    }
    st.settings.lock().unwrap().failed_at = failed_before;
    st.save();
    st.pick_full.store(false, Ordering::Relaxed);
    match best.filter(|(_, sc)| sc.1 > 0) {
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

/// Сторож. Раз в 15 с (дёшево: список процессов и маршрут) — игра с античитом, VPN, упавший winws2.
/// Проверка YouTube и Discord: раз в 3 минуты, после сбоя — через 20 с; два сбоя подряд — переподбор
/// (сначала удачные раньше стратегии, первая полностью рабочая включается сразу).
/// Во время игры с античитом движок не перезапускается: античит не даёт открыть WinDivert заново,
/// а работающий обход не трогает. Переподбор, если нужен, — сразу после закрытия игры.
async fn watchdog(app: AppHandle, st: Arc<App>) {
    const TICK: Duration = Duration::from_secs(15);
    const HEALTHY_EVERY: Duration = Duration::from_secs(180);
    const RETRY_AFTER: Duration = Duration::from_secs(20);
    // Прошлый подбор не нашёл полностью рабочей стратегии — следующий не раньше чем через 10 минут, после
    // каждого такого же — вдвое позже (до часа): подбор по кругу нагружает ПК и может разозлить ТСПУ.
    const REPICK_BACKOFF: Duration = Duration::from_secs(10 * 60);
    const REPICK_BACKOFF_MAX: Duration = Duration::from_secs(60 * 60);
    let mut backoff = REPICK_BACKOFF;
    // Время по часам Windows: после сна (ноутбук закрыли) шаги идут с большим разрывом.
    let mut last_wall = std::time::SystemTime::now();
    let now = std::time::Instant::now;
    let mut fails = 0;
    let mut next_check = now() + Duration::from_secs(30);
    let mut last_repick: Option<std::time::Instant> = None;
    let mut next_restart = now();
    // Мешает другой обходчик — искать его (tasklist, sc) не на каждом шаге, а раз в минуту.
    let mut conflict_wait = 0u32;
    let mut repick_after_game = false;
    let mut tick = 0u64;
    loop {
        tokio::time::sleep(TICK).await;
        tick += 1;
        let wall = std::time::SystemTime::now();
        let gap = wall.duration_since(last_wall).unwrap_or_default();
        last_wall = wall;
        if gap > TICK * 4 {
            // Выход из сна или гибернации: сеть могла смениться, соединения — оборваться. Проверить сразу.
            st.log(format!("перерыв {} с (сон?) — проверка", gap.as_secs()));
            fails = 0;
            last_repick = None;
            backoff = REPICK_BACKOFF;
            next_check = now();
            next_restart = now();
        }
        // Тема Windows («как в Windows») могла смениться — трей сверится и перекрасится, если нужно.
        if tick % 4 == 0 {
            st.changed();
        }
        let (game, vpn) = tokio::task::spawn_blocking(|| (system::anticheat(), system::vpn_route())).await.unwrap_or((None, None));
        let game_changed = std::mem::replace(&mut *st.game.lock().unwrap(), game) != game;
        let vpn_changed = { let mut v = st.vpn.lock().unwrap(); std::mem::replace(&mut *v, vpn.clone()) != vpn };
        if game_changed || vpn_changed {
            st.changed();
            match (&game, game_changed) {
                (Some(g), true) => st.log(format!("игра с античитом ({g}) — обход не перезапускается до её закрытия")),
                (None, true) => {
                    st.log("игра закрыта");
                    if RESTART_AFTER_GAME.swap(false, Ordering::Relaxed) {
                        st.log("применяю настройки, изменённые во время игры");
                        let st2 = st.clone();
                        let _ = tokio::task::spawn_blocking(move || restart_current(&st2)).await;
                    }
                }
                _ => {}
            }
            if vpn_changed {
                st.log(match &vpn {
                    Some(v) => format!("интернет через VPN ({v}) — проверки на паузе"),
                    None => "VPN выключен".into(),
                });
            }
            // Сеть или игра изменились — проверить сразу, без ожидания и паузы переподбора.
            fails = 0;
            last_repick = None;
            backoff = REPICK_BACKOFF;
            next_check = now();
            next_restart = now();
        }
        let (enabled, watch, selected) = {
            let s = st.settings.lock().unwrap();
            (s.enabled, s.watchdog, s.strategy.clone())
        };
        if !enabled || !ELEVATED.load(Ordering::Relaxed) || st.picking.lock().unwrap().is_some() {
            fails = 0;
            continue;
        }
        // winws2 сам завершился (например, драйвер не загрузился) — перезапуск выбранной стратегии,
        // но не поверх другой программы обхода: два WinDivert-обходчика сразу ломают сеть.
        if !st.running() {
            let Some(id) = selected.filter(|id| st.known(id)) else {
                // Обход включён, а стратегия ещё ни разу не выбрана (подбор прервал VPN, другой обходчик или нет
                // сети) — подобрать, когда помехи уйдут, не чаще паузы переподбора.
                if vpn.is_none() && game.is_none() && last_repick.is_none_or(|t| t.elapsed() >= backoff) {
                    let busy = tokio::task::spawn_blocking(|| !system::conflicts(None).is_empty()).await.unwrap_or(true);
                    if !busy && checks::online().await && st.picking.lock().unwrap().is_none() {
                        last_repick = Some(now());
                        st.log("сторож: стратегия не выбрана — подбор");
                        spawn_pick(app.clone(), st.clone());
                    }
                }
                continue;
            };
            // Во время игры с античитом запуск не удастся — пробовать раз в минуту, после игры — сразу.
            if now() < next_restart {
                continue;
            }
            next_restart = now() + if game.is_some() { Duration::from_secs(300) } else { TICK };
            if conflict_wait > 0 {
                conflict_wait -= 1;
                continue;
            }
            let busy = tokio::task::spawn_blocking(|| !system::conflicts(None).is_empty()).await.unwrap_or(true);
            if busy {
                conflict_wait = 4;
                continue;
            }
            if st.picking.lock().unwrap().is_some() || st.running() {
                continue;
            }
            st.log("winws2 не работает — перезапуск");
            if st.start(&id).is_ok() {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            if st.running() {
                st.changed();
                spawn_check(st.clone(), 1000);
                spawn_reset(st.clone());
                fails = 0;
                next_check = now() + HEALTHY_EVERY;
            } else if let Some(g) = game {
                let text = format!("Античит игры ({g}) не даёт запустить обход — он включится сам после её закрытия");
                if st.notice.lock().unwrap().as_deref() != Some(text.as_str()) {
                    st.notice(text);
                }
            }
            continue;
        }
        if !watch || vpn.is_some() {
            fails = 0;
            continue;
        }
        if game.is_none() && repick_after_game {
            repick_after_game = false;
            next_check = now();
        }
        if now() < next_check {
            continue;
        }
        let generation = st.generation();
        let res = checks_fresh(&st).await;
        st.record(generation, res.clone());
        if passed(&res) {
            fails = 0;
            next_check = now() + HEALTHY_EVERY;
            continue;
        }
        if !checks::online().await {
            next_check = now() + Duration::from_secs(60);
            continue;
        }
        fails += 1;
        let broken: Vec<&str> = res.iter().filter(|c| !c.ok).map(|c| c.title).collect();
        st.log(format!("сторож: не работает {} ({fails}/2)", broken.join(", ")));
        next_check = now() + RETRY_AFTER;
        if fails < 2 {
            continue;
        }
        fails = 0;
        if let Some(g) = game {
            // Во время игры с античитом winws2 не перезапускается: смена внутри работающей сборки (если она
            // запущена), иначе — подбор после игры.
            if !game_switch_pick(&st, g).await && !repick_after_game {
                repick_after_game = true;
                st.notice(game_text(g));
            }
            next_check = now() + HEALTHY_EVERY;
            continue;
        }
        let partial = !st.pick_full.load(Ordering::Relaxed);
        if partial && last_repick.is_some_and(|t| t.elapsed() < backoff) {
            next_check = now() + HEALTHY_EVERY;
            continue;
        }
        backoff = if partial && last_repick.is_some() { (backoff * 2).min(REPICK_BACKOFF_MAX) } else { REPICK_BACKOFF };
        last_repick = Some(now());
        if let Some(id) = st.engine.lock().unwrap().strategy.clone() {
            st.settings.lock().unwrap().mark_failed(&id);
        }
        st.log("сторож: переподбор");
        spawn_pick(app.clone(), st.clone());
        next_check = now() + HEALTHY_EVERY;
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
    let run = st.tg_runs.fetch_add(1, Ordering::Relaxed) + 1;
    *guard = Some((run, tx));
    drop(guard);
    let log = st.log.clone();
    let st2 = st.clone();
    let _ = app;
    tauri::async_runtime::spawn(async move {
        // Порт всегда один и тот же (settings.tg_port, секрет тоже хранится): профиль прокси в Telegram добавляется
        // один раз. Порт занят — прошлый слушатель (быстрое «выключить — включить», перезапуск после обновления)
        // ещё не закрылся: ждать до минуты, а не сдаваться через 2 секунды.
        let mut tries = 0;
        let res = loop {
            let logger: Arc<dyn Fn(String) + Send + Sync> = {
                let log = log.clone();
                Arc::new(move |l| push_log(&log, format!("[tg] {l}")))
            };
            let r = tgproxy::run(cfg.clone(), rx.clone(), logger).await;
            let stopped = *rx.borrow();
            match r {
                Err(e) if !stopped && tries < 60 && e.to_string().contains("занят") => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(if tries < 5 { 400 } else { 1000 })).await;
                }
                other => break other,
            }
        };
        if let Err(e) = res {
            st2.notice(format!("Прокси Telegram: {e}"));
        }
        // Слот очищается только своим запуском: новый, начатый после выключения, не трогается.
        let mut g = st2.tg.lock().unwrap();
        if g.as_ref().is_some_and(|(r, _)| *r == run) {
            *g = None;
        }
        drop(g);
        st2.changed();
    });
    st.changed();
}

fn tg_stop(st: &App) {
    if let Some((_, tx)) = st.tg.lock().unwrap().take() {
        let _ = tx.send(true);
    }
}

// ---------- Окно ----------
//
// Окно с WebView2 занимает 100–200 МБ (процессы msedgewebview2). Закрытое крестиком окно
// уничтожается целиком, а в трее остаётся только сам Tube DPI; при открытии окно создаётся заново
// на прежнем месте. Обход, сторож и прокси работают в Rust и от окна не зависят.

/// Где было окно перед закрытием: при повторном открытии оно встаёт туда же.
static WINDOW_PLACE: Mutex<Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>> = Mutex::new(None);
static CREATING: AtomicBool = AtomicBool::new(false);
/// Окно закрыли развёрнутым — открыть так же.
static WINDOW_MAXIMIZED: AtomicBool = AtomicBool::new(false);

fn create_window(app: &AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    let st = app.state::<Arc<App>>();
    // Окно создаётся из кода, а не из tauri.conf.json: нужна своя папка данных WebView2 (system::webview_dir).
    let config = app.config().app.windows.first().cloned().expect("window config");
    let data_dir = system::webview_dir(ADMIN.load(Ordering::Relaxed));
    let look = st.settings.lock().unwrap().look();
    let dark = look != "light";
    st.theme_applied.store(if dark { 2 } else { 1 }, Ordering::Relaxed);
    let bg = match look {
        "oled" => tauri::window::Color(0, 0, 0, 0xff),
        "dark" => tauri::window::Color(0x16, 0x14, 0x1d, 0xff),
        _ => tauri::window::Color(0xf5, 0xf3, 0xfb, 0xff),
    };
    let window = tauri::WebviewWindowBuilder::from_config(app, &config)?
        .data_directory(data_dir)
        .theme(Some(if dark { tauri::Theme::Dark } else { tauri::Theme::Light }))
        .background_color(bg)
        .initialization_script(format!("document.documentElement.dataset.theme = '{look}'"))
        .build()?;
    let place = *WINDOW_PLACE.lock().unwrap();
    match place {
        Some((pos, size)) => {
            // Сначала место, потом размер: на мониторе с другим масштабом Windows пересчитает размер при переносе.
            let _ = window.set_position(pos);
            let _ = window.set_size(size);
            keep_on_screen(&window);
        }
        None => fit_to_screen(&window),
    }
    if WINDOW_MAXIMIZED.load(Ordering::Relaxed) {
        let _ = window.maximize();
    }
    Ok(window)
}

/// Окно не создалось (WebView2 ответил ошибкой): убрать остальные переменные WEBVIEW2_* (свой браузер, аргументы,
/// канал — их задают политики на рабочих ПК) и попробовать ещё раз. Не вышло — сообщение Windows с причиной;
/// программа остаётся в трее, обход и прокси Telegram работают.
fn create_window_or_explain(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    let st = app.state::<Arc<App>>().inner().clone();
    let err = match create_window(app) {
        Ok(w) => return Some(w),
        Err(e) => e.to_string(),
    };
    st.log(format!("окно не открылось: {err}"));
    let forget_window = || {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.destroy();
        }
    };
    let rest: Vec<String> = std::env::vars().map(|(k, _)| k).filter(|k| k.to_uppercase().starts_with("WEBVIEW2_")).collect();
    let err = if rest.is_empty() {
        err
    } else {
        forget_window();
        for k in &rest {
            std::env::remove_var(k);
        }
        st.log(format!("ещё раз без {}", rest.join(", ")));
        match create_window(app) {
            Ok(w) => return Some(w),
            Err(e) => {
                st.log(format!("окно снова не открылось: {e}"));
                if e.to_string() == err { err } else { format!("{err}
(повторно: {e})") }
            }
        }
    };
    forget_window();
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if !SHOWN.swap(true, Ordering::Relaxed) {
        let log = app.path().app_config_dir().map(|d| d.join("tube-dpi.log").display().to_string()).unwrap_or_default();
        let text = format!(
            "Окно Tube DPI не открылось: компонент Microsoft Edge WebView2 ответил ошибкой.

{err}

             Обход и прокси Telegram продолжают работать в фоне. Обычно помогает перезагрузка ПК или переустановка              «Microsoft Edge WebView2 Runtime» с сайта Microsoft.

Журнал: {log}"
        );
        std::thread::spawn(move || system::message_box("Tube DPI", &text));
    }
    None
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        // Пока окно было скрыто, мониторы могли поменяться.
        keep_on_screen(&w);
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // WebView2 нельзя создавать из обработчика событий главного потока (взаимная блокировка) —
    // создаётся из фоновой задачи, как в асинхронной команде.
    if CREATING.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Some(w) = create_window_or_explain(&app) {
            let _ = w.show();
            let _ = w.set_focus();
        }
        CREATING.store(false, Ordering::Release);
    });
}

fn quit(app: &AppHandle) {
    let st = app.state::<Arc<App>>();
    st.cancel.store(true, Ordering::Relaxed);
    st.stop();
    tg_stop(&st);
    app.exit(0);
}

/// Вернуть память после закрытия окна (через несколько секунд, когда WebView2 завершится).
fn trim_later(secs: u64) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(secs)).await;
        system::trim_memory();
    });
}

pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    // Помощник обновления (копия exe в папке update): без окна и Tauri, см. update::apply.
    // Панику — в журнал, где бы она ни случилась (служба и помощники тоже): консоли нет, иначе следа не останется.
    std::panic::set_hook(Box::new(|info| {
        engine::file_log(&format!("сбой программы: {info}"));
        eprintln!("{info}");
    }));
    if args.get(1).map(String::as_str) == Some("--apply-update") {
        update::apply(&args[2..]);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--user-update") {
        update::apply_user(&args[2..]);
        return;
    }
    // Служебное: сменить стратегию в службе без перезапуска winws2 (проверка переключателя без игры).
    if args.get(1).map(String::as_str) == Some("--pipe-switch") {
        let id = args.get(2).cloned().unwrap_or_default();
        match service::command(&service::Request::Switch { id }) {
            Ok(_) => println!("ok"),
            Err(e) => println!("ошибка: {e}"),
        }
        return;
    }
    // Служба и её установка (из установщика, с правами администратора).
    match args.get(1).map(String::as_str) {
        Some("--service") => return service::run_dispatcher(),
        Some("--install-service") => std::process::exit(if service::install().is_ok() { 0 } else { 1 }),
        Some("--uninstall-service") => {
            service::uninstall();
            if args.iter().any(|a| a == "--purge") {
                system::remove_user_data(args.iter().any(|a| a == "--settings"));
            }
            return;
        }
        Some("--stop-service") => return service::stop(),
        _ => {}
    }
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
    // Программа уже работает (у этого пользователя): показать её окно (при автозапуске — ничего), вторую копию
    // не запускать и прав не просить.
    if system::show_running_instance(APP_ID) {
        return;
    }
    let elevated = system::is_elevated();
    let no_elevate = std::env::args().any(|a| a == "--no-elevate");
    INSTALLED.store(update::installed(), Ordering::Relaxed);
    // Установленная версия работает без прав: движком управляет служба (ставится установщиком). Нет службы
    // (поставлена старым установщиком) — один раз окно UAC для её установки, дальше права не нужны.
    let mut remote = false;
    if INSTALLED.load(Ordering::Relaxed) && system::in_program_files() && !no_elevate {
        remote = service::connect();
        // Служба установлена, но ещё запускается (сразу после установки или обновления, при входе в Windows) —
        // подождать её, а не просить права на установку заново (в 1.2.0 было второе окно UAC после обновления).
        if !remote && service::installed() {
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(500));
                if service::connect() {
                    remote = true;
                    break;
                }
            }
        }
        if !remote {
            let installed = if elevated { service::install().is_ok() } else { system::run_elevated_wait("--install-service") };
            if installed {
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(250));
                    if service::connect() {
                        remote = true;
                        break;
                    }
                }
            }
        }
    }
    // Портативная версия (или служба не встала): WinDivert — только с правами, перезапуск через UAC.
    // Отказались в окне UAC — приложение открывается без обхода и говорит, почему.
    if !remote && !elevated && !no_elevate && system::relaunch_elevated() {
        return;
    }
    ELEVATED.store(elevated || remote, Ordering::Relaxed);
    ADMIN.store(elevated, Ordering::Relaxed);
    // Один криптопровайдер rustls на всё приложение: иначе WebSocket к Telegram падает,
    // если в сборку попадут сразу ring и aws-lc-rs.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    // WEBVIEW2_USER_DATA_FOLDER (её ставят на ПК в домене, например C:\WebView2Cache) отменяет свою папку
    // данных WebView2: окно попадает в общую папку, где уже работает чужая программа с другими настройками,
    // и WebView2 отвечает 0x8007139F — окно не создаётся (1.1.2 на рабочем ПК). Своя папка — всегда своя.
    report::capture_webview_env();
    let shared_webview_dir = std::env::var("WEBVIEW2_USER_DATA_FOLDER").ok().filter(|v| !v.trim().is_empty());
    std::env::remove_var("WEBVIEW2_USER_DATA_FOLDER");
    // С правами администратора — никаких чужих настроек WebView2 из окружения (свой браузер, аргументы).
    if elevated {
        for (k, _) in std::env::vars().filter(|(k, _)| k.to_uppercase().starts_with("WEBVIEW2_")) {
            std::env::remove_var(k);
        }
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _| {
            // Второй запуск при входе в Windows (--minimized) окно не открывает.
            if !args.iter().any(|a| a == "--minimized") {
                show_window(app)
            }
        }))
        .setup(move |app| {
            let handle = app.handle().clone();
            system::accept_instance_messages(APP_ID);
            let engine_dir = engine_dir(&handle);
            let config_dir = app.path().app_config_dir()?;
            engine::set_log_file(&config_dir.join("tube-dpi.log"));
            let st = App::new(&engine_dir, config_dir.join("settings.json"));
            let mode = if service::remote() { "через службу" } else if ADMIN.load(Ordering::Relaxed) { "с правами администратора" } else { "без прав" };
            st.log(format!("Tube DPI {} · движок {} · {mode}", app.package_info().version, engine_dir.display()));
            if ADMIN.load(Ordering::Relaxed) {
                system::remove_old_webview_dir();
            }
            // Данные WebView2 прежних версий, работавших с правами администратора, — больше не нужны.
            if !ADMIN.load(Ordering::Relaxed) {
                system::remove_admin_webview_dir();
            }
            st.log(format!("WebView2: {}", system::webview_dir(ADMIN.load(Ordering::Relaxed)).display()));
            if let Some(v) = &shared_webview_dir {
                st.log(format!("WEBVIEW2_USER_DATA_FOLDER={v} пропущена: у окна своя папка данных"));
            }
            app.manage(st.clone());
            if let Some(u) = update::last_update(&app.package_info().version.to_string()) {
                for line in u.log.lines() {
                    st.log(format!("помощник обновления: {line}"));
                }
                if u.failed {
                    // Не встала — автообновление больше не пробует эту версию (иначе — по кругу при каждом запуске).
                    st.settings.lock().unwrap().skip_auto_update = Some(u.version.clone());
                    st.notice(format!("Обновление до {} не установилось — скачайте установщик со страницы релиза", u.version));
                } else {
                    st.settings.lock().unwrap().skip_auto_update = None;
                    st.log(format!("обновлено до {}", u.version));
                }
                st.save();
            }
            // Через минуту — уборка папки update (помощник, запустивший эту версию, к тому времени закрыт).
            let st3 = st.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                // Через службу папку программы убирает служба (у программы нет прав писать туда).
                if st3.updating.lock().unwrap().is_none() && ADMIN.load(Ordering::Relaxed) && !service::remote() {
                    let _ = tokio::task::spawn_blocking(update::cleanup).await;
                }
                // Установщик и помощник обновления без службы — во временной папке пользователя.
                if st3.updating.lock().unwrap().is_none() {
                    let _ = tokio::task::spawn_blocking(update::cleanup_user).await;
                }
            });

            tray::build(&handle, &st)?;
            let h = handle.clone();
            let _ = st.on_change.set(Box::new(move || tray::refresh(&h)));

            // Фоновый старт: права, конфликты, автозапуск обхода и прокси, обновления.
            let st2 = st.clone();
            let h2 = handle.clone();
            tauri::async_runtime::spawn(async move {
                let can = ELEVATED.load(Ordering::Relaxed);
                // Автозапуск: значение HKLM\…\Run (служба переносит туда задачу планировщика прежних версий).
                let auto = service::autostart_enabled();
                AUTOSTART.store(auto, Ordering::Relaxed);
                if st2.settings.lock().unwrap().autostart != auto {
                    st2.settings.lock().unwrap().autostart = auto;
                    st2.save();
                }
                if !can {
                    st2.notice("Нужны права администратора — перезапустите Tube DPI от имени администратора");
                    return;
                }
                if ADMIN.load(Ordering::Relaxed) && !service::remote() {
                    let _ = tokio::task::spawn_blocking(system::enable_tcp_timestamps).await;
                }
                // Обновление перезаписывает ipset-all.txt — вернуть выбранный режим.
                let wanted_ipset = st2.settings.lock().unwrap().ipset;
                if let Some(mode) = wanted_ipset {
                    if strategies::ipset_mode(&st2.paths) != mode && apply_ipset(&st2, mode).is_ok() {
                        *st2.ipset.lock().unwrap() = strategies::ipset_mode(&st2.paths);
                        st2.log("режим IP-списка восстановлен после обновления");
                    }
                }
                let (enabled, strategy, tg) = {
                    let s = st2.settings.lock().unwrap();
                    (s.enabled, s.strategy.clone(), s.tg_enabled)
                };
                if tg {
                    tg_start(&h2, &st2);
                }
                if !enabled {
                    // Служба могла остаться с запущенной стратегией от прошлого сеанса — обход выключен.
                    st2.stop();
                }
                if enabled {
                    // Свой winws2 (уже запущенный службой) — не чужой обходчик.
                    let own = own_pid(&st2);
                    let conflicts = tokio::task::spawn_blocking(move || system::conflicts(own)).await.unwrap_or_default();
                    if !conflicts.is_empty() {
                        st2.notice("Работает другой обходчик (zapret или GoodbyeDPI) — остановите его в окне Tube DPI");
                    } else {
                        match strategy {
                            Some(id) if st2.known(&id) => match st2.start(&id) {
                                Ok(()) => {
                                    spawn_check(st2.clone(), 3000);
                                    spawn_reset(st2.clone());
                                }
                                Err(e) => st2.notice(format!("Не удалось запустить: {e}")),
                            },
                            _ => spawn_pick(h2.clone(), st2.clone()),
                        }
                    }
                }
                st2.changed();
                // Обновления: при старте и раз в 6 часов, пока включена проверка.
                loop {
                    if st2.settings.lock().unwrap().check_updates {
                        check_for_update(&h2, &st2).await;
                    }
                    tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
                }
            });
            tauri::async_runtime::spawn(watchdog(handle.clone(), st.clone()));

            // Запуск с Windows (--minimized) — сразу в трей, окно не создаётся вовсе.
            if minimized {
                trim_later(20);
            } else {
                // Окно не создалось — программа остаётся в трее (обход работает), а не закрывается молча.
                match create_window_or_explain(&handle) {
                    Some(window) => {
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                    None => trim_later(20),
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Меню трея закрывается, когда теряет фокус (щелчок мимо, Esc, другое окно).
            if window.label() == "tray" {
                if let WindowEvent::Focused(false) = event {
                    tray::hide_popup(window.app_handle());
                }
                return;
            }
            match event {
            // Крестик закрывает окно в трей (оно выгружается), выход — из меню трея.
            WindowEvent::CloseRequested { .. } => {
                // Развёрнутое окно откроется развёрнутым, а обычный размер — прежний (не на весь экран).
                let maximized = window.is_maximized().unwrap_or(false);
                WINDOW_MAXIMIZED.store(maximized, Ordering::Relaxed);
                if let (Ok(pos), Ok(size), Ok(false), false) =
                    (window.outer_position(), window.inner_size(), window.is_minimized(), maximized)
                {
                    *WINDOW_PLACE.lock().unwrap() = Some((pos, size));
                }
            }
            WindowEvent::Destroyed => trim_later(5),
            _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            make_report,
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
            dismiss_notice,
            tray::tray_view,
            tray::tray_fit,
            tray::tray_hide,
            tray::tray_open_main,
            tray::tray_quit
        ])
        .build(tauri::generate_context!())
        .expect("tauri")
        .run(|app, event| match event {
            // Последнее окно закрыто — приложение остаётся в трее; выход — только app.exit из меню.
            tauri::RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
            tauri::RunEvent::Exit => {
                let st = app.state::<Arc<App>>();
                st.stop();
            }
            _ => {}
        });
}

/// Окно по умолчанию (480×720) на маленьком экране с масштабом 150 % не помещается по высоте:
/// уменьшить до рабочей области монитора и поставить по центру.
fn fit_to_screen(window: &tauri::WebviewWindow) {
    let Ok(Some(monitor)) = window.current_monitor() else { return };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let (aw, ah) = (area.size.width as f64 / scale, area.size.height as f64 / scale);
    let (Ok(outer), Ok(inner)) = (window.outer_size(), window.inner_size()) else { return };
    // set_size задаёт размер без рамки и заголовка — их тоже нужно уместить в рабочую область.
    let (fw, fh) = ((outer.width.saturating_sub(inner.width)) as f64 / scale, (outer.height.saturating_sub(inner.height)) as f64 / scale);
    let (w, h) = (inner.width as f64 / scale, inner.height as f64 / scale);
    let (nw, nh) = (w.min(aw - fw - 24.0), h.min(ah - fh - 24.0));
    if nw < w || nh < h {
        let _ = window.set_size(tauri::LogicalSize::new(nw.max(MIN_WIDTH), nh.max(MIN_HEIGHT)));
    }
    let _ = window.center();
}

/// Наименьший размер окна — как в tauri.conf.json.
const MIN_WIDTH: f64 = 420.0;
const MIN_HEIGHT: f64 = 520.0;

/// Окно целиком на экране: монитор, где оно было, могли отключить, разрешение — уменьшить. Тогда — на монитор
/// под серединой окна (нет такого — основной), с размером не больше рабочей области.
fn keep_on_screen(window: &tauri::WebviewWindow) {
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else { return };
    let (cx, cy) = (pos.x as f64 + size.width as f64 / 2.0, pos.y as f64 + size.height as f64 / 2.0);
    let monitor = window.monitor_from_point(cx, cy).ok().flatten().or_else(|| window.primary_monitor().ok().flatten());
    let Some(m) = monitor else { return };
    let area = m.work_area();
    let (ax, ay, aw, ah) = (area.position.x as f64, area.position.y as f64, area.size.width as f64, area.size.height as f64);
    let (mut w, mut h) = (size.width as f64, size.height as f64);
    if w > aw || h > ah {
        let inner = window.inner_size().unwrap_or(size);
        let (fw, fh) = ((size.width.saturating_sub(inner.width)) as f64, (size.height.saturating_sub(inner.height)) as f64);
        w = w.min(aw);
        h = h.min(ah);
        let _ = window.set_size(tauri::PhysicalSize::new((w - fw).max(1.0) as u32, (h - fh).max(1.0) as u32));
    }
    let x = (pos.x as f64).clamp(ax, (ax + aw - w).max(ax));
    let y = (pos.y as f64).clamp(ay, (ay + ah - h).max(ay));
    if x != pos.x as f64 || y != pos.y as f64 {
        let _ = window.set_position(tauri::PhysicalPosition::new(x.round() as i32, y.round() as i32));
    }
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
