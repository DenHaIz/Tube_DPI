//! Tube DPI для Windows: оболочка над winws2 (zapret2) со стратегиями Flowseal,
//! автоподбором и сторожем как в Android-версии и встроенным прокси для Telegram.

mod checks;
mod diag;
mod engine;
mod guard;
mod journal;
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

use checks::{full, grade, passed, CheckResult, VideoHosts};
use engine::{push_level, push_log, Engine, Log};
use journal::Level;
use settings::Settings;
use strategies::{IpsetMode, Options, Paths, Strategy, YoutubeWs};

#[derive(Clone, Debug, Default, Serialize)]
struct Progress {
    index: usize,
    total: usize,
    current: String,
    /// Не подбор, а починка текущей стратегии (перезапуск и другие режимы видео).
    fixing: bool,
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
    /// Работает кандидат подбора (настройки могут отличаться от выбранных) — после отмены запустить выбранное заново.
    candidate: AtomicBool,
    /// Когда режим обхода для видео подбирали в последний раз.
    tuned_at: Mutex<Option<std::time::Instant>>,
    /// Подбор попросили снова, пока отменённый ещё не закончился.
    repick: AtomicBool,
    cancel: AtomicBool,
    /// Растёт с каждым действием пользователя (включил, выключил, выбрал стратегию, остановил подбор): автоматика,
    /// начавшая проверку раньше, по нему видит, что её вывод устарел.
    epoch: std::sync::atomic::AtomicU64,
    /// Настройки обхода сменили во время подбора — применить после него.
    restart_after: AtomicBool,
    checking: AtomicBool,
    /// Идёт проверка только что включённой стратегии (first_check) — сторож ждёт.
    first: AtomicBool,
    /// Стратегия ломается снова и снова после удачного перезапуска — подбору не оставлять её из-за того, что она ожила.
    flaky: AtomicBool,
    /// Эта проверка запустила подбор — сторожу отсчитать от него паузу до следующего.
    first_picked: AtomicBool,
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

    fn warn(&self, line: impl Into<String>) {
        push_level(&self.log, Level::Warn, line);
    }

    fn error(&self, line: impl Into<String>) {
        push_level(&self.log, Level::Error, line);
    }

    fn notice(&self, text: impl Into<String>) {
        self.notice_as(Level::Info, text);
    }

    /// Сообщение о сбое: в окно и в сводку проблем журнала.
    fn trouble(&self, text: impl Into<String>) {
        self.notice_as(Level::Error, text);
    }

    fn notice_as(&self, level: Level, text: impl Into<String>) {
        let text = text.into();
        push_level(&self.log, level, format!("• {text}"));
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

    /// Результат проверки — в окно и трей; движок с тех пор перезапустили — результат уже ни о чём.
    fn record(&self, generation: u64, res: Vec<CheckResult>) {
        if self.generation() != generation {
            return;
        }
        self.record_verdict(generation, &res);
        *self.checks.lock().unwrap() = res;
        self.changed();
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Пользователь вмешался: остановить подбор и всё, что задумала автоматика. Порядок важен для `claim`.
    fn user_acted(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        self.repick.store(false, Ordering::Relaxed);
    }

    /// Занять движок подбором или починкой. `epoch` — у автоматики: пользователь с тех пор вмешался или выключил
    /// обход — не начинать (иначе она включала бы обход, который только что выключили).
    fn claim(&self, epoch: Option<u64>, first: Progress) -> bool {
        let mut p = self.picking.lock().unwrap();
        if p.is_some() {
            return false;
        }
        self.cancel.store(false, Ordering::SeqCst);
        // После сброса отмены: вмешательство позже этой строки снова поставит отмену, раньше — видно здесь.
        if epoch.is_some_and(|e| self.epoch() != e || !self.settings.lock().unwrap().enabled) {
            self.cancel.store(true, Ordering::SeqCst);
            return false;
        }
        *p = Some(first);
        true
    }

    /// Ход подбора для окна и трея: отменённый, но ещё не закончившийся — уже не виден (переключатель и кнопки
    /// показывают то, что выбрал пользователь).
    fn visible_picking(&self) -> Option<Progress> {
        let p = self.picking.lock().unwrap().clone()?;
        if self.repick.load(Ordering::Relaxed) {
            return Some(Progress::default());
        }
        (!self.cancel.load(Ordering::Relaxed)).then_some(p)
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
        let mut engine = self.engine.lock().unwrap();
        self.candidate.store(false, Ordering::Relaxed);
        engine.start(&self.paths, id, &opts, &prefer)
    }

    /// Перезапуск сторожем: только если пользователь с тех пор ничего не менял.
    fn start_unless_changed(&self, id: &str, epoch: u64) -> anyhow::Result<bool> {
        let mut engine = self.engine.lock().unwrap();
        let (enabled, opts, prefer) = {
            let s = self.settings.lock().unwrap();
            (s.enabled, s.options.clone(), s.good.clone())
        };
        if !enabled || self.epoch() != epoch {
            return Ok(false);
        }
        self.candidate.store(false, Ordering::Relaxed);
        engine.start(&self.paths, id, &opts, &prefer)?;
        Ok(true)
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
        self.candidate.store(true, Ordering::Relaxed);
        engine.start(&self.paths, id, opts, &prefer)?;
        Ok(true)
    }

    /// Подбор закончен: запустить выбранное с настройками пользователя. false — подбор отменили, ничего не запущено.
    fn start_final(&self, id: &str) -> anyhow::Result<bool> {
        let opts = self.settings.lock().unwrap().options.clone();
        let started = self.start_for_pick(id, &opts)?;
        if started {
            self.candidate.store(false, Ordering::Relaxed);
        }
        Ok(started)
    }

    fn video_hosts(&self) -> VideoHosts {
        let s = self.settings.lock().unwrap();
        VideoHosts { main: s.video_host.clone(), spare: s.video_spare.clone() }
    }

    /// Подбор отменён: вернуть то, что выбрано в настройках (или выключить, если обход выключен).
    fn restore_after_cancel(&self) {
        // Настройки — под блокировкой движка: пока её ждали, пользователь мог включить другое.
        let mut engine = self.engine.lock().unwrap();
        let (enabled, selected, opts, prefer) = {
            let s = self.settings.lock().unwrap();
            (s.enabled, s.strategy.clone(), s.options.clone(), s.good.clone())
        };
        if !enabled {
            engine.stop();
            return;
        }
        if engine.strategy.is_some() && engine.strategy == selected && !self.candidate.load(Ordering::Relaxed) {
            return;
        }
        self.candidate.store(false, Ordering::Relaxed);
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

/// Полная проверка.
async fn checks_fresh(st: &App) -> Vec<CheckResult> {
    checks_with(st, checks::Depth::Full).await
}

/// Проверка из подбора или починки: остановили — не ждать её конца (до 9 с), вернуть пусто; дальше подбор видит отмену.
async fn checks_pick(st: &App, depth: checks::Depth) -> Vec<CheckResult> {
    tokio::select! {
        res = checks_with(st, depth) => res,
        _ = async {
            while !st.cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        } => Vec::new(),
    }
}

/// Проверки с запомненными видеоузлами YouTube. Узлы сети меняются (VPN, другой провайдер, перестройка CDN):
/// YouTube открывается, а старый узел нет — узнать новые и проверить ещё раз, иначе «не работает» любая стратегия.
async fn checks_with(st: &App, depth: checks::Depth) -> Vec<CheckResult> {
    let hosts = st.video_hosts();
    let res = checks::run(&hosts, depth).await;
    let ok = |id: &str| res.iter().any(|c| c.id == id && c.ok);
    if !ok("youtube") || (hosts.main.is_some() && hosts.spare.is_some() && full_video(&res)) {
        return res;
    }
    // Страница просмотра весит больше мегабайта: основной узел не отвечает — искать не чаще раза в минуту
    // (подбор проверяет десятки стратегий), дело только в запасном — раз в полчаса.
    let every = if hosts.main.is_some() && ok("video") { 30 * 60 } else { 60 };
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(every)) {
            return res;
        }
        *last = Some(std::time::Instant::now());
    }
    match checks::discover_video_hosts().await {
        Some(new) if new != hosts => {
            st.log(format!(
                "видеоузлы: {}, запасной {}",
                new.main.as_deref().unwrap_or("нет"),
                new.spare.as_deref().unwrap_or("не назван")
            ));
            {
                let mut s = st.settings.lock().unwrap();
                s.video_host = new.main.clone();
                s.video_spare = new.spare.clone();
            }
            st.save();
            checks::run(&new, depth).await
        }
        _ => res,
    }
}

/// Видео открывается и с основного, и с запасного узла.
fn full_video(r: &[CheckResult]) -> bool {
    r.iter().any(|c| c.id == "video" && c.ok && c.warn.is_none())
}

fn game_text(game: &str) -> String {
    format!("Идёт игра с античитом ({game}): он не даёт перезапустить обход. Стратегия сменится после закрытия игры")
}

impl App {
    fn new(engine_dir: &std::path::Path, settings_path: PathBuf) -> Arc<App> {
        let paths = Paths::new(engine_dir);
        strategies::ensure_user_lists(&paths);
        let mut settings = Settings::load(&settings_path);
        let migrated = settings.migrate();
        settings.save(&settings_path);
        let log: Log = Arc::new(Mutex::new(VecDeque::new()));
        if migrated {
            push_log(&log, "настройки прежней версии: обход для видео снова включён, старые провалы стратегий забыты");
        }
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
            candidate: AtomicBool::new(false),
            tuned_at: Mutex::new(None),
            repick: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            checking: AtomicBool::new(false),
            epoch: Default::default(),
            restart_after: AtomicBool::new(false),
            first: AtomicBool::new(false),
            first_picked: AtomicBool::new(false),
            flaky: AtomicBool::new(false),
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
    ipset: IpsetMode,
    picking: Option<Progress>,
    checking: bool,
    checks: Vec<CheckResult>,
    notice: Option<String>,
    tg_running: bool,
    /// Связь прокси с Telegram: "" (ещё не пробовали), direct, cloudflare, fail.
    tg_link_state: &'static str,
    tg_link: String,
    autostart: bool,
    update: Option<update::UpdateInfo>,
    updating: Option<String>,
    update_checking: bool,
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
    apply_theme(&app, &st, settings.dark());
    StateDto {
        look: settings.look(),
        version: app.package_info().version.to_string(),
        engine_ok: st.paths.bin.join("winws2.exe").exists(),
        elevated: ELEVATED.load(Ordering::Relaxed),
        running,
        strategy: st.engine.lock().unwrap().strategy.clone(),
        strategies: st.strategies.iter().map(|s| StrategyDto { id: s.id.clone(), title: s.title.clone() }).collect(),
        ipset: *st.ipset.lock().unwrap(),
        picking: st.visible_picking(),
        checking: st.checking.load(Ordering::Relaxed),
        checks: st.checks.lock().unwrap().clone(),
        notice: st.notice.lock().unwrap().clone(),
        tg_running: st.tg.lock().unwrap().is_some(),
        tg_link_state: tgproxy::link(),
        tg_link: tgproxy::tg_link(settings.tg_port, &settings.tg_secret),
        autostart: AUTOSTART.load(Ordering::Relaxed),
        update: st.update.lock().unwrap().clone(),
        updating: st.updating.lock().unwrap().clone(),
        update_checking: st.update_checking.load(Ordering::Relaxed),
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
                    st.trouble(format!("Обновление не установилось: {e}"));
                }
            }
        }
        Ok(None) => *st.update.lock().unwrap() = None,
        Err(e) => st.warn(format!("проверка обновлений: {e}")),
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
        // Удалось — помощник закроет программу. Не удалось (нет связи с GitHub, не сошлась сумма) — служба скажет почему:
        // раньше кнопка так и оставалась «Устанавливаю…» до перезапуска программы.
        let st = st.clone();
        tauri::async_runtime::spawn(async move {
            let error = loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let r = tokio::task::spawn_blocking(|| service::call(&service::Request::Status { since: u64::MAX })).await;
                // Нет ответа — службу уже остановил установщик.
                if let Ok(Ok(Some(s))) = r.map(|r| r.map(|r| r.status)) {
                    match s.updating {
                        Some(_) => {}
                        None => break s.update_error,
                    }
                }
            };
            *st.updating.lock().unwrap() = None;
            st.trouble(format!("Обновление не установилось: {}", error.unwrap_or_else(|| "служба прервала его".into())));
            st.changed();
        });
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
    st.log(if on { "обход включает пользователь" } else { "обход выключает пользователь" });
    if !on {
        st.settings.lock().unwrap().enabled = false;
        st.user_acted();
        st.save();
        st.stop();
        *st.notice.lock().unwrap() = None;
        st.changed();
        return Ok(());
    }
    if !ELEVATED.load(Ordering::Relaxed) {
        return Err("нужны права администратора".into());
    }
    // Уже идёт подбор (кнопка «Подобрать» при выключенном обходе) — он и включит обход. Раньше переключатель его отменял
    // и запускал прежнюю, нерабочую стратегию.
    if st.picking.lock().unwrap().is_some() && !st.cancel.load(Ordering::Relaxed) {
        st.settings.lock().unwrap().enabled = true;
        st.save();
        st.changed();
        return Ok(());
    }
    let selected = st.settings.lock().unwrap().strategy.clone();
    match selected.filter(|s| st.known(s)) {
        Some(id) => {
            // До запуска: заканчивающийся подбор вернёт то, что в настройках. Не запустилось — снова выключено, иначе
            // сторож перезапускал бы сбойную. Исключение — игра с античитом: обход включится сам, когда её закроют.
            let was = std::mem::replace(&mut st.settings.lock().unwrap().enabled, true);
            st.user_acted();
            st.pick_full.store(true, Ordering::Relaxed);
            st.checks.lock().unwrap().clear();
            if let Err(e) = st.start(&id) {
                if let Some(game) = system::anticheat() {
                    st.save();
                    st.notice(format!("Античит игры ({game}) не даёт включить обход — он включится сам после её закрытия"));
                    return Ok(());
                }
                st.settings.lock().unwrap().enabled = was;
                return Err(e.to_string());
            }
            st.save();
            *st.notice.lock().unwrap() = None;
            spawn_first_check(app.clone(), st.clone());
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
fn choose_strategy(app: &AppHandle, st: &Arc<App>, id: &str) -> Result<(), String> {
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
        st.user_acted();
        let switched = {
            let mut engine = st.engine.lock().unwrap();
            let r = engine.switch(&st.paths, id);
            if r.is_ok() {
                let mut s = st.settings.lock().unwrap();
                s.strategy = Some(id.to_string());
                s.enabled = true;
            }
            r
        };
        return match switched {
            Ok(()) => {
                st.log(format!("игра ({game}): стратегия сменена без перезапуска — {id}"));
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
    st.log(format!("стратегию выбирает пользователь: {id}"));
    // Настройки — до запуска, как в set_bypass; не запустилось — прежние.
    st.user_acted();
    let was = {
        let mut s = st.settings.lock().unwrap();
        (s.strategy.replace(id.to_string()), std::mem::replace(&mut s.enabled, true))
    };
    st.pick_full.store(true, Ordering::Relaxed);
    st.checks.lock().unwrap().clear();
    if let Err(e) = st.start(id) {
        let mut s = st.settings.lock().unwrap();
        (s.strategy, s.enabled) = was;
        return Err(e.to_string());
    }
    st.save();
    *st.notice.lock().unwrap() = None;
    st.changed();
    spawn_first_check(app.clone(), st.clone());
    spawn_reset(st.clone());
    Ok(())
}

#[tauri::command(async)]
fn set_enabled(on: bool, app: AppHandle, st: AppState) -> Result<(), String> {
    set_bypass(&app, st.inner(), on)
}

#[tauri::command(async)]
fn select_strategy(id: String, app: AppHandle, st: AppState) -> Result<(), String> {
    choose_strategy(&app, st.inner(), &id)
}

#[tauri::command]
fn auto_pick(app: AppHandle, st: AppState) {
    if ELEVATED.load(Ordering::Relaxed) {
        // То, что в эту минуту решает сторож, — уже не нужно.
        st.epoch.fetch_add(1, Ordering::SeqCst);
        spawn_pick(app, st.inner().clone());
    }
}

/// Кнопка «Исправить»: сначала текущая стратегия (перезапуск, другой режим видео), не помогло — подбор.
#[tauri::command]
fn fix_now(app: AppHandle, st: AppState) -> Result<(), String> {
    if !ELEVATED.load(Ordering::Relaxed) || st.picking.lock().unwrap().is_some() {
        return Ok(());
    }
    if let Some(game) = st.game_lock() {
        return Err(game_text(game));
    }
    let st = st.inner().clone();
    tauri::async_runtime::spawn(async move {
        // Не работает только видео — это лечит другой режим; иначе перезапуск.
        let soft = { let c = st.checks.lock().unwrap(); passed(&c) && !full_video(&c) };
        let epoch = st.epoch();
        match repair(Some(&app), &st, soft, Some(epoch)).await {
            Some(true) => st.notice("Исправлено"),
            Some(false) => {
                spawn_pick_as(app, st, true, Some(epoch));
            }
            None => {}
        }
    });
    Ok(())
}

#[tauri::command]
fn cancel_pick(st: AppState) {
    {
        // Первый подбор остановили, стратегии ещё нет — выключить, иначе сторож начал бы его заново.
        let mut s = st.settings.lock().unwrap();
        if s.strategy.is_none() {
            s.enabled = false;
        }
    }
    st.user_acted();
    st.save();
    st.changed();
}

/// Проверка YouTube через текущую стратегию; итог — в окно и трей.
async fn check_now(st: &Arc<App>) {
    if st.checking.swap(true, Ordering::Relaxed) {
        return;
    }
    st.changed();
    // Обход перезапустили посреди проверки — результат не о нём: ещё раз.
    for _ in 0..4 {
        let generation = st.generation();
        let res = checks_fresh(st).await;
        if st.generation() == generation {
            st.checking.store(false, Ordering::Relaxed);
            return st.record(generation, res);
        }
        tokio::time::sleep(START_WAIT).await;
        if st.picking.lock().unwrap().is_some() {
            break;
        }
    }
    st.checking.store(false, Ordering::Relaxed);
    st.changed();
}

/// Через 2 с после включения стратегии — оборвать зависшие соединения Discord и браузеров к YouTube и Discord:
/// открытые без обхода или через неподходящую стратегию, они висят минуту-две, хотя обход уже работает.
fn spawn_reset(st: Arc<App>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !st.running() {
            return;
        }
        let hosts = st.video_hosts();
        let n = tokio::task::spawn_blocking(move || {
            if service::remote() {
                service::call(&service::Request::Reset { video_host: hosts.main, video_spare: hosts.spare }).ok().and_then(|r| r.count).unwrap_or(0)
            } else {
                system::reset_connections(&[hosts.main.as_deref(), hosts.spare.as_deref()])
            }
        })
        .await
        .unwrap_or(0);
        if n > 0 {
            st.log(format!("сброшено зависших соединений: {n}"));
        }
    });
}

/// Две проверки: первая не ответила за 3 с — вторая идёт рядом, не дожидаясь конца первой. Возвращает лучшую и
/// true, если в обеих не работает одно и то же главное.
async fn check_twice(st: &App) -> (Vec<CheckResult>, bool) {
    let first = checks_fresh(st);
    tokio::pin!(first);
    let (a, b) = match tokio::time::timeout(Duration::from_secs(3), &mut first).await {
        Ok(a) if passed(&a) => return (a, false),
        Ok(a) => {
            tokio::time::sleep(Duration::from_secs(1)).await;
            (a, checks_fresh(st).await)
        }
        Err(_) => tokio::join!(first, checks_fresh(st)),
    };
    let broken = guard::broken_twice(&a, &b);
    (if grade(&a) > grade(&b) { a } else { b }, broken)
}

fn spawn_first_check(app: AppHandle, st: Arc<App>) {
    tauri::async_runtime::spawn(first_check(app, st));
}

/// Снимает отметку, даже если задача прервалась.
struct Unset<'a>(&'a AtomicBool);

impl Drop for Unset<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Стратегию только что включили: не работает — замену искать сразу (около 10 с на две проверки), а не после трёх сбоев
/// у сторожа. Беречь здесь нечего: ни одного рабочего соединения через неё ещё нет.
async fn first_check(app: AppHandle, st: Arc<App>) {
    loop {
        // Уже идёт другая: увидит, что пользователь вмешался (epoch), и начнёт сначала.
        if st.first.swap(true, Ordering::SeqCst) {
            return;
        }
        let epoch = st.epoch();
        {
            let _busy = Unset(&st.first);
            first_round(&app, &st, epoch).await;
        }
        if st.epoch() == epoch {
            return;
        }
    }
}

async fn first_round(app: &AppHandle, st: &Arc<App>, epoch: u64) {
    // Отменённый подбор ещё заканчивает последнюю проверку.
    for _ in 0..60 {
        if st.picking.lock().unwrap().is_none() || !st.cancel.load(Ordering::Relaxed) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let ready = || st.epoch() == epoch && st.picking.lock().unwrap().is_none() && st.running();
    let mut offline = 0;
    let res = loop {
        let generation = st.generation();
        tokio::time::sleep(START_WAIT).await;
        if !ready() {
            return;
        }
        let (res, broken) = {
            st.checking.store(true, Ordering::Relaxed);
            let _checking = Unset(&st.checking);
            st.changed();
            check_twice(st).await
        };
        if st.generation() != generation {
            continue;
        }
        st.record(generation, res.clone());
        st.changed();
        let id = st.settings.lock().unwrap().strategy.clone().unwrap_or_default();
        log_result(st, &id, &res);
        if !broken {
            return;
        }
        match checks::online_ms().await {
            Some(ms) if ms <= BUSY_NET_MS => break res,
            // Сеть занята — решает сторож.
            Some(_) => return,
            // Windows только запустилась, Wi-Fi ещё подключается: дождаться интернета (до двух минут) и проверить снова.
            None => {
                while !checks::online().await {
                    offline += 1;
                    if offline > 40 || !ready() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
    };
    if !st.settings.lock().unwrap().watchdog {
        return;
    }
    // Игра с античитом и VPN — дело сторожа; другая сеть — он вернёт её настройки и вызовет проверку снова.
    let (game, vpn, network) = tokio::task::spawn_blocking(|| (system::anticheat(), system::vpn_route(), system::network_id())).await.unwrap_or_default();
    let moved = network.is_some_and(|n| st.settings.lock().unwrap().network.as_ref().is_some_and(|old| *old != n));
    if game.is_some() || vpn.is_some() || moved {
        return;
    }
    if tunable(&res) && repair(Some(app), st, true, Some(epoch)).await != Some(false) {
        return;
    }
    st.warn("стратегия не работает сразу после включения — ищу другую");
    if spawn_pick_as(app.clone(), st.clone(), true, Some(epoch)) {
        st.first_picked.store(true, Ordering::Relaxed);
    }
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
    st.log(format!(
        "настройки обхода: видео — {}, игры — {:?} (TCP {}, UDP {}), смена во время игр — {}",
        ws_title(options.youtube_ws),
        options.game_filter,
        options.game_tcp,
        options.game_udp,
        options.game_switch
    ));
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
    // Идёт подбор: перезапуск сбил бы проверку очередной стратегии — применить, когда он закончится.
    if st.picking.lock().unwrap().is_some() {
        st.restart_after.store(true, Ordering::Relaxed);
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
fn set_telegram(st: &Arc<App>, on: bool) {
    st.settings.lock().unwrap().tg_enabled = on;
    st.save();
    if on {
        tg_start(st);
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
        "watchdog" => {
            let enabled = {
                let mut s = st.settings.lock().unwrap();
                s.watchdog = value;
                s.enabled
            };
            st.log(format!("автосмена стратегии {}", if value { "включена" } else { "выключена" }));
            // Включили, когда стратегия не работает, — менять сразу.
            if value && enabled && st.running() && st.picking.lock().unwrap().is_none() {
                spawn_first_check(app.clone(), st.clone());
            }
        }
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
        "telegram" => set_telegram(&st, value),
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

/// Списки сайтов поправили в Блокноте — перезапустить обход с ними.
#[tauri::command(async)]
fn apply_lists(st: AppState) -> Result<(), String> {
    let st = st.inner();
    if st.picking.lock().unwrap().is_some() || !st.running() {
        return Ok(());
    }
    if st.game_lock().is_none() {
        // Те же аргументы — winws2 не перезапустился бы: сначала остановить.
        let current = st.engine.lock().unwrap().strategy.clone();
        st.stop();
        if let Some(id) = current {
            st.start(&id).map_err(|e| e.to_string())?;
        }
        st.changed();
        spawn_check(st.clone(), 2500);
        return Ok(());
    }
    restart_current(st)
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

/// Открыть папку журнала в проводнике.
#[tauri::command(async)]
fn open_journal(st: AppState) -> Result<(), String> {
    let dir = journal::dir().ok_or("журнал не ведётся")?;
    st.log("открыта папка журнала");
    system::open_file_as_user(&dir);
    Ok(())
}

/// Сводка проблем программы и службы: «25.12 08:31 ✖ текст (×3 с 24.12 17:40, версия 1.3.0)».
#[tauri::command(async)]
fn get_problems() -> Vec<String> {
    problem_lines()
}

fn problem_lines() -> Vec<String> {
    journal::problems()
        .iter()
        .map(|p| {
            let count = if p.count > 1 { format!("×{} с {}, ", p.count, journal::stamp(p.first)) } else { String::new() };
            format!("{} {}{} ({count}версия {})", journal::stamp(p.last), p.level.mark(), p.text, p.version)
        })
        .collect()
}

/// Ошибка самого окна (JavaScript) или команда, которая не удалась, — в журнал.
#[tauri::command]
fn ui_error(text: String, st: AppState) {
    st.error(format!("окно: {}", text.chars().take(300).collect::<String>()));
}

#[tauri::command]
fn dismiss_notice(st: AppState) {
    *st.notice.lock().unwrap() = None;
}

// ---------- Подбор ----------

/// Подбор по просьбе пользователя (кнопка, первое включение).
fn spawn_pick(app: AppHandle, st: Arc<App>) {
    spawn_pick_as(app, st, false, None);
}

/// `auto` — замену сломавшейся стратегии ищет сторож или кнопка «Исправить»: прежняя остаётся, если найденное не лучше.
/// `epoch` — см. `claim`. false — не начат.
fn spawn_pick_as(app: AppHandle, st: Arc<App>, auto: bool, epoch: Option<u64>) -> bool {
    if !st.claim(epoch, Progress::default()) {
        // Прошлый подбор ещё заканчивается (его только что отменили), а пользователь просит новый — запустить после него.
        if epoch.is_none() && st.picking.lock().unwrap().is_some() && st.cancel.load(Ordering::Relaxed) {
            st.repick.store(true, Ordering::Relaxed);
            st.changed();
        }
        return false;
    }
    st.changed();
    tauri::async_runtime::spawn(async move {
        pick(&st, auto).await;
        if release(Some(&app), &st) {
            return;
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
    true
}

/// Подбор или починка закончились: освободить движок и сделать то, о чём попросили за это время. true — начат новый подбор.
fn release(app: Option<&AppHandle>, st: &Arc<App>) -> bool {
    *st.picking.lock().unwrap() = None;
    st.changed();
    let restart = st.restart_after.swap(false, Ordering::Relaxed);
    if let Some(app) = app.filter(|_| st.repick.swap(false, Ordering::Relaxed)) {
        spawn_pick(app.clone(), st.clone());
        return true;
    }
    if restart {
        let st = st.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(e) = restart_current(&st) {
                st.error(e);
            }
        });
    }
    false
}

/// Обход сломался во время игры с античитом: перебрать стратегии работающей сборки переключателем — без
/// перезапуска winws2 (его античит не дал бы открыть заново). Сначала рабочие в этой сети (они первые в
/// сборке). Нашлась — остаётся; нет — прежняя. false — сборки нет или ничего не помогло.
async fn game_switch_pick(app: &AppHandle, st: &Arc<App>, game: &str, epoch: u64) -> bool {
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
    if !st.claim(Some(epoch), Progress { index: 1, total: order.len(), current: order[0].clone(), fixing: false }) {
        return true;
    }
    st.log(format!("игра ({game}): обход не работает — смена внутри сборки без перезапуска"));
    let total = order.len();
    let mut found: Option<String> = None;
    for (i, id) in order.iter().enumerate() {
        if st.cancel.load(Ordering::Relaxed) || system::anticheat().is_none() {
            break;
        }
        *st.picking.lock().unwrap() = Some(Progress { index: i + 1, total, current: id.clone(), fixing: false });
        st.changed();
        let (st2, id2) = (st.clone(), id.clone());
        let ok = tokio::task::spawn_blocking(move || st2.engine.lock().unwrap().switch(&st2.paths, &id2)).await;
        if !matches!(ok, Ok(Ok(()))) {
            continue;
        }
        // Переключатель читает номер раз в секунду; уже открытые соединения доживают со старой стратегией.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let generation = st.generation();
        let res = checks_pick(st, checks::Depth::Full).await;
        st.record(generation, res.clone());
        let sc = checks::score(&res);
        st.log(format!("  {} — {}/{}", title(id), sc.0, res.len()));
        if passed(&res) {
            found = Some(id.clone());
            break;
        }
    }
    // Найденную — в настройки, если пользователь не вмешался; затем включить то, что в настройках (под блокировкой
    // движка: выбранное вручную не перезаписывается, а после «Стоп» не остаётся случайная из перебора).
    if let Some(keep) = &found {
        let mut s = st.settings.lock().unwrap();
        if !st.cancel.load(Ordering::SeqCst) {
            s.strategy = Some(keep.clone());
            s.mark_good(keep);
        }
    }
    let st2 = st.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let mut engine = st2.engine.lock().unwrap();
        let wanted = { let s = st2.settings.lock().unwrap(); s.strategy.clone().filter(|_| s.enabled) };
        match wanted {
            Some(id) if engine.strategy.as_ref() != Some(&id) => engine.switch(&st2.paths, &id),
            _ => Ok(()),
        }
    })
    .await;
    let cancelled = st.cancel.load(Ordering::SeqCst);
    release(Some(app), st);
    if cancelled {
        return true;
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

fn cancelled(st: &App) {
    st.log("подбор отменён");
    st.restore_after_cancel();
}

async fn pick(st: &App, auto: bool) {
    let flaky = st.flaky.swap(false, Ordering::Relaxed);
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
    // Прежняя стратегия с её настройками — при `auto` последнее слово за ней, если она здесь хоть раз работала.
    let incumbent = {
        let s = st.settings.lock().unwrap();
        s.strategy.clone().filter(|id| auto && st.known(id)).map(|id| (id, Options { game_switch: false, ..s.options.clone() }))
    };
    let proven = incumbent.as_ref().is_some_and(|(id, _)| st.settings.lock().unwrap().trust.get(id).is_some_and(|t| t.ok > 0));
    st.stop();
    *st.notice.lock().unwrap() = None;
    st.log(if auto { "— ищу замену стратегии —" } else { "— подбор стратегии —" });
    let own = st.engine.lock().unwrap().pid();
    let others = tokio::task::spawn_blocking(move || system::conflicts(own)).await.unwrap_or_default();
    if !others.is_empty() {
        let names: Vec<String> = others.into_iter().map(|c| c.name).collect();
        st.notice(format!("Работает другая программа обхода ({}) — остановите её, иначе стратегии не проверить", names.join(", ")));
        st.restore_after_cancel();
        return;
    }
    // Открывается ли YouTube без обхода — только для журнала; замену сломавшейся ищем без этой задержки.
    let (online, open) = tokio::join!(checks::online(), async { !auto && checks::youtube_opens().await });
    if !online {
        st.notice("Нет интернета — подбор отложен");
        st.restore_after_cancel();
        return;
    }
    // Провалы этого подбора не портят порядок, если рабочей не найдётся вовсе: тогда дело в сети, а не в стратегиях.
    let failed_before = st.settings.lock().unwrap().failed_at.clone();
    let mut dead = 0;
    if open {
        st.log("без обхода YouTube открывается — подбираю всё равно");
    }

    let ids = st.strategy_ids();
    let ws_before = st.settings.lock().unwrap().options.youtube_ws;
    let (order, mut opts, previous) = {
        let s = st.settings.lock().unwrap();
        let mut order = s.order(&ids);
        if let Some((id, _)) = &incumbent {
            order.retain(|x| x != id);
        }
        (order, s.options.clone(), s.strategy.clone())
    };
    let mut outage = guard::Outage::default();
    let total = order.len();
    // Кандидаты проверяются по одному (без сборки с переключателем): так быстрее и проверяется сама стратегия.
    opts.game_switch = false;
    let mut best: Option<Best> = None;
    // Режим обхода для видео подбирается у первых стратегий; трём подряд не помогло — дело не в нём.
    let mut tunes_left = 3;
    // Нашлась стратегия, с которой работает всё, но с замечаниями: посмотреть ещё несколько и остановиться.
    let mut more = MORE_AFTER_PASSED;

    for (i, id) in order.iter().enumerate() {
        *st.picking.lock().unwrap() = Some(Progress { index: i + 1, total, current: id.clone(), fixing: false });
        st.changed();
        match st.start_for_pick(id, &opts) {
            Ok(true) => {}
            Ok(false) => return cancelled(st),
            Err(e) => {
                st.error(format!("{id}: {e}"));
                continue;
            }
        }
        tokio::time::sleep(START_WAIT).await;
        // Сорвался один запуск (Windows изредка не поднимает процесс, 0xc0000142) — ещё раз, стратегия ни при чём.
        if !st.running() {
            match st.start_for_pick(id, &opts) {
                Ok(true) => tokio::time::sleep(START_WAIT).await,
                Ok(false) => return cancelled(st),
                Err(_) => {}
            }
        }
        if !st.running() {
            st.error(format!("{id}: winws2 не запустился"));
            // Драйвер WinDivert не открывается (античит игры, другой перехватчик) — дальше перебирать бесполезно.
            dead += 1;
            if dead >= 2 {
                st.settings.lock().unwrap().failed_at = failed_before;
                st.save();
                let why = match system::anticheat() {
                    Some(game) => format!("античит игры ({game}) не даёт его запустить — обход включится сам после её закрытия"),
                    None => "драйвер WinDivert занят — сторож попробует снова".into(),
                };
                st.trouble(format!("Обход не запускается: {why}"));
                st.restore_after_cancel();
                return;
            }
            continue;
        }
        dead = 0;
        let mut res = checks_pick(st, checks::Depth::Quick).await;
        if tunes_left > 0 && tunable(&res) {
            let before = grade(&res);
            res = match tune_ws(st, id, &mut opts, res).await {
                Some(r) => r,
                None => return cancelled(st),
            };
            if grade(&res) <= before {
                tunes_left -= 1;
            }
        }
        if st.cancel.load(Ordering::Relaxed) {
            return cancelled(st);
        }
        *st.checks.lock().unwrap() = res.clone();
        st.changed();
        log_result(st, id, &res);
        if passed(&res) {
            // Второй круг: случайный успех на одном соединении не считается.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let generation = st.generation();
            res = checks_pick(st, checks::Depth::Full).await;
            st.record(generation, res.clone());
            if st.cancel.load(Ordering::Relaxed) {
                return cancelled(st);
            }
            // Замена работающей раньше стратегии — только проверенная трижды.
            if passed(&res) && proven {
                tokio::time::sleep(Duration::from_secs(3)).await;
                res = checks_pick(st, checks::Depth::Full).await;
                st.record(generation, res.clone());
            }
            if st.cancel.load(Ordering::Relaxed) {
                return cancelled(st);
            }
            if !full(&res) {
                st.log(format!("{}: ещё раз — {}", title(id), checks::problems(&res)));
            }
        }
        let this = Best {
            id: id.clone(),
            opts: opts.clone(),
            grade: grade(&res),
            ms: checks::score(&res).1,
            passed: passed(&res),
            notes: checks::problems(&res),
            res: res.clone(),
        };
        if full(&res) {
            best = Some(this);
            break;
        }
        if !this.passed {
            st.settings.lock().unwrap().mark_failed(id);
        }
        if best.as_ref().is_none_or(|b| this.better_than(b, previous.as_deref())) {
            best = Some(this);
        }
        if best.as_ref().is_some_and(|b| b.passed) {
            if more == 0 {
                break;
            }
            more -= 1;
        } else if proven && outage.add(&res) {
            st.warn(format!("у {} стратегий один и тот же сбой — похоже, дело не в них", guard::OUTAGE_AFTER));
            break;
        }
    }
    // Пока шла последняя проверка, пользователь мог выбрать стратегию сам — её не трогать.
    if st.cancel.load(Ordering::Relaxed) {
        st.save();
        return cancelled(st);
    }
    *st.tuned_at.lock().unwrap() = Some(std::time::Instant::now());
    if let Some((id, old_opts)) = &incumbent {
        // Прежняя здесь ни разу не работала, а найденная прошла две проверки — к прежней не возвращаться.
        // Работавшая раз за разом ломается вскоре после перезапуска (flaky) — ей последнее слово тоже не давать.
        let choice = if (!proven || flaky) && best.as_ref().is_some_and(|b| b.passed) {
            Some(guard::Choice::Switch)
        } else {
            settle(st, id, old_opts, best.as_ref()).await
        };
        match choice {
            None => return cancelled(st),
            Some(guard::Choice::Switch) => {
                let mut s = st.settings.lock().unwrap();
                s.trust.entry(id.clone()).or_default().broke();
                s.mark_failed(id);
            }
            Some(choice) => {
                let works = choice == guard::Choice::KeepWorking;
                {
                    let mut s = st.settings.lock().unwrap();
                    if !works {
                        s.trust.entry(id.clone()).or_default().broke();
                    }
                    // Прежняя осталась: сбой был общий — другие стратегии в нём не виноваты.
                    s.failed_at = failed_before;
                }
                st.save();
                st.pick_full.store(works, Ordering::Relaxed);
                match st.start_final(id) {
                    Ok(true) => {}
                    Ok(false) => return cancelled(st),
                    Err(e) => st.error(format!("{id}: {e}")),
                }
                if works {
                    st.notice(format!("{} снова работает — стратегия не меняется", title(id)));
                } else {
                    st.notice_as(Level::Warn, format!("Другие стратегии не лучше — осталась {}. Возможно, сбой у провайдера или у самого сайта", title(id)));
                }
                return;
            }
        }
    }
    let best = best.filter(|b| guard::main_ok(&b.res) > 0);
    if best.as_ref().is_none_or(|b| !b.passed) && !checks::online().await {
        st.settings.lock().unwrap().failed_at = failed_before;
        st.save();
        st.trouble("Интернет пропал во время подбора — попробуйте, когда он появится");
        st.restore_after_cancel();
        return;
    }
    let Some(b) = best else {
        st.settings.lock().unwrap().failed_at = failed_before;
        st.save();
        st.pick_full.store(false, Ordering::Relaxed);
        st.stop();
        st.trouble("Ни одна стратегия не помогла");
        return;
    };
    let ws_changed = {
        let mut s = st.settings.lock().unwrap();
        // Пользователь вмешался в последний момент: его выбор — в настройках, не перезаписывать.
        if st.cancel.load(Ordering::SeqCst) {
            drop(s);
            return cancelled(st);
        }
        s.strategy = Some(b.id.clone());
        s.enabled = true;
        if b.passed {
            s.mark_good(&b.id);
        } else {
            s.failed_at = failed_before;
        }
        // Режим видео сменили в настройках, пока шёл подбор, — остаётся выбранный.
        let changed = s.options.youtube_ws == ws_before && b.opts.youtube_ws != ws_before;
        if changed {
            s.options.youtube_ws = b.opts.youtube_ws;
        }
        changed
    };
    st.save();
    st.pick_full.store(b.passed, Ordering::Relaxed);
    // Найденная — с настройками пользователя (со сборкой для смены во время игр, выбранная в ней — первой).
    match st.start_final(&b.id) {
        Ok(true) => {}
        Ok(false) => return cancelled(st),
        Err(e) => {
            st.trouble(format!("{} не запустилась: {e}", title(&b.id)));
            return;
        }
    }
    let ws = if ws_changed { format!(" (обход для видео — {})", ws_title(b.opts.youtube_ws)) } else { String::new() };
    if b.passed {
        if !b.notes.is_empty() {
            st.warn(format!("лучше среди проверенных не нашлось: {}", b.notes));
        }
        st.notice(format!("Работает: {}{ws}", title(&b.id)));
    } else {
        st.notice_as(Level::Warn, format!("Полностью рабочей нет — включена лучшая: {}{ws}", title(&b.id)));
    }
}

/// Замена найдена (или нет) — проверить прежнюю стратегию ещё раз прямо сейчас: сбой мог пройти сам. None — отменено.
async fn settle(st: &App, id: &str, opts: &Options, best: Option<&Best>) -> Option<guard::Choice> {
    *st.picking.lock().unwrap() = Some(Progress { index: 1, total: 1, current: id.to_string(), fixing: true });
    st.changed();
    match st.start_for_pick(id, opts) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => st.error(format!("{id}: {e}")),
    }
    tokio::time::sleep(START_WAIT).await;
    let mut old = checks_pick(st, checks::Depth::Full).await;
    if !passed(&old) {
        tokio::time::sleep(START_WAIT).await;
        old = checks_pick(st, checks::Depth::Full).await;
    }
    if st.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let choice = guard::choose(&old, best.map(|b| b.res.as_slice()));
    let why = checks::problems(&old);
    st.log(format!("прежняя {}: {}", title(id), if why.is_empty() { "снова работает" } else { &why }));
    if choice != guard::Choice::Switch {
        st.record(st.generation(), old);
    }
    Some(choice)
}

/// Незаблокированный сайт отвечает дольше — сеть занята: неудачи в такой момент не считаются.
const BUSY_NET_MS: u64 = 1500;
/// Сколько ждать после запуска winws2, прежде чем проверять.
const START_WAIT: Duration = Duration::from_millis(1500);
/// Сколько ещё стратегий смотреть, когда уже есть рабочая, но с замечаниями.
const MORE_AFTER_PASSED: usize = 6;

/// Лучший кандидат подбора — со своими настройками (режим видео мог смениться по ходу).
struct Best {
    id: String,
    opts: Options,
    grade: checks::Grade,
    ms: u64,
    passed: bool,
    /// Чего не хватило до полной работы.
    notes: String,
    res: Vec<CheckResult>,
}

impl Best {
    /// При равной оценке остаётся прежняя стратегия (не менять без пользы), иначе — более быстрая.
    fn better_than(&self, other: &Best, previous: Option<&str>) -> bool {
        if self.grade != other.grade {
            return self.grade > other.grade;
        }
        let is_prev = |b: &Best| previous == Some(b.id.as_str());
        is_prev(self) || (!is_prev(other) && self.ms < other.ms)
    }
}

fn log_result(st: &App, id: &str, res: &[CheckResult]) {
    if res.is_empty() {
        return;
    }
    let (n, ms) = checks::score(res);
    let why = checks::problems(res);
    st.log(format!("{}: {n}/{} за {ms} мс{}", title(id), res.len(), if why.is_empty() { String::new() } else { format!(" ({why})") }));
}

/// Работает всё, кроме видео (или видео — не со всех узлов): дело может быть в режиме YouTube WS. Не работает и
/// другое — режим его не починит, перебирать режимы незачем.
fn tunable(r: &[CheckResult]) -> bool {
    r.iter().all(|c| c.ok || c.id == "video") && !full_video(r)
}

/// Перебрать режимы YouTube WS для этой стратегии; остаётся работать лучший, он же — в `opts`. None — отменено.
async fn tune_ws(st: &App, id: &str, opts: &mut Options, res: Vec<CheckResult>) -> Option<Vec<CheckResult>> {
    let mut running = opts.youtube_ws;
    let mut best = (opts.clone(), res);
    for ws in [YoutubeWs::WsDisorder, YoutubeWs::WsDisorder2, YoutubeWs::WsFake, YoutubeWs::Disabled] {
        if ws == opts.youtube_ws {
            continue;
        }
        let alt = Options { youtube_ws: ws, ..opts.clone() };
        match st.start_for_pick(id, &alt) {
            Ok(true) => running = ws,
            Ok(false) => return None,
            Err(e) => {
                st.error(format!("{id}: {e}"));
                continue;
            }
        }
        tokio::time::sleep(START_WAIT).await;
        let r = checks_pick(st, checks::Depth::Full).await;
        if st.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let why = checks::problems(&r);
        st.log(format!("{}: обход для видео «{}» — {}", title(id), ws_title(ws), if why.is_empty() { "работает всё" } else { &why }));
        if grade(&r) > grade(&best.1) {
            best = (alt, r);
        }
        if full(&best.1) {
            break;
        }
    }
    if running != best.0.youtube_ws {
        if let Ok(false) = st.start_for_pick(id, &best.0) {
            return None;
        }
        tokio::time::sleep(START_WAIT).await;
    }
    *opts = best.0;
    Some(best.1)
}

/// Починить текущую стратегию, не меняя её: перезапуск winws2, затем другие режимы видео. `soft` — всё работает,
/// не отвечает только запасной видеоузел. Some(true) — теперь работает, Some(false) — не помогло, None — не начата или
/// вмешался пользователь: ничего больше не делать.
async fn repair(app: Option<&AppHandle>, st: &Arc<App>, soft: bool, epoch: Option<u64>) -> Option<bool> {
    // Игра с античитом могла запуститься после шага сторожа: остановленный обход до её конца не поднялся бы.
    let st2 = st.clone();
    if tokio::task::spawn_blocking(move || st2.game_lock()).await.ok().flatten().is_some() {
        return None;
    }
    let (id, user_opts) = {
        let s = st.settings.lock().unwrap();
        (s.strategy.clone(), s.options.clone())
    };
    let id = id.filter(|id| st.known(id))?;
    if !st.claim(epoch, Progress { index: 1, total: 1, current: id.clone(), fixing: true }) {
        return None;
    }
    st.changed();
    *st.tuned_at.lock().unwrap() = Some(std::time::Instant::now());
    st.log(format!("чиню {}: {}", title(&id), if soft { "другой режим обхода для видео" } else { "перезапуск" }));
    let fixed = repair_run(st, &id, &user_opts, soft).await;
    if fixed.is_none() {
        cancelled(st);
    }
    release(app, st);
    fixed
}

async fn repair_run(st: &Arc<App>, id: &str, user_opts: &Options, soft: bool) -> Option<bool> {
    // Чиним запасной видеоузел (soft при работающем видео) — успех только с ним; не грузилось и основное — хватит и его.
    let mut need_full = false;
    let good = |r: &[CheckResult], need_full: bool| passed(r) && (!need_full || full_video(r));
    let mut opts = Options { game_switch: false, ..user_opts.clone() };
    if !soft {
        // Уже работает ровно это — winws2 не перезапустился бы: сначала остановить.
        let st2 = st.clone();
        let _ = tokio::task::spawn_blocking(move || st2.stop()).await;
    }
    match st.start_for_pick(id, &opts) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            st.error(format!("{id}: {e}"));
            return Some(false);
        }
    }
    tokio::time::sleep(START_WAIT).await;
    let mut res = checks_pick(st, checks::Depth::Full).await;
    log_result(st, id, &res);
    if !passed(&res) {
        // Сразу после перезапуска одно соединение могло сорваться — не судить по нему.
        tokio::time::sleep(START_WAIT).await;
        res = checks_pick(st, checks::Depth::Full).await;
        log_result(st, id, &res);
    }
    need_full |= soft && passed(&res);
    if !good(&res, need_full) && tunable(&res) {
        res = tune_ws(st, id, &mut opts, res).await?;
    }
    if good(&res, need_full) {
        // Второй круг, как в подборе.
        res = checks_pick(st, checks::Depth::Full).await;
    }
    if st.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let ok = good(&res, need_full);
    if ok && opts.youtube_ws != user_opts.youtube_ws && st.settings.lock().unwrap().options.youtube_ws == user_opts.youtube_ws {
        st.settings.lock().unwrap().options.youtube_ws = opts.youtube_ws;
        st.save();
        st.log(format!("обход для видео теперь «{}»", ws_title(opts.youtube_ws)));
    }
    if ok {
        st.settings.lock().unwrap().mark_good(id);
        st.save();
    }
    match st.start_final(id) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => st.error(format!("{id}: {e}")),
    }
    st.record(st.generation(), res);
    st.log(if ok { "починено" } else { "не помогло" });
    Some(ok)
}

/// Стратегия работает, но часть адресов Discord с ней молчит (у провайдера правила разные для разных адресов).
/// Попробовать несколько других и сменить, только если новая три раза подряд прошла без единого замечания;
/// иначе вернуть прежнюю — она рабочая. true — стало лучше или вмешался пользователь.
async fn improve(app: Option<&AppHandle>, st: &Arc<App>, epoch: Option<u64>) -> bool {
    const TRY: usize = 5;
    let ids = st.strategy_ids();
    let (current, order, opts) = {
        let s = st.settings.lock().unwrap();
        (s.strategy.clone(), s.alternatives(&ids), Options { game_switch: false, ..s.options.clone() })
    };
    let Some(current) = current.filter(|id| st.known(id)) else { return false };
    let order: Vec<String> = order.into_iter().take(TRY).collect();
    let show = |i: usize, id: &str| Progress { index: i + 1, total: order.len(), current: id.to_string(), fixing: false };
    let st2 = st.clone();
    if tokio::task::spawn_blocking(move || st2.game_lock()).await.ok().flatten().is_some() || order.is_empty() || !st.claim(epoch, show(0, &order[0])) {
        return true;
    }
    st.log(format!("{}: Discord открыт не весь — ищу стратегию без замечаний", title(&current)));
    let mut found = None;
    'next: for (i, id) in order.iter().enumerate() {
        *st.picking.lock().unwrap() = Some(show(i, id));
        st.changed();
        match st.start_for_pick(id, &opts) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                st.error(format!("{id}: {e}"));
                continue;
            }
        }
        for round in 0..3 {
            tokio::time::sleep(START_WAIT).await;
            let res = checks_pick(st, checks::Depth::Full).await;
            if st.cancel.load(Ordering::Relaxed) {
                break 'next;
            }
            if !full(&res) {
                st.log(format!("  {} — {}", title(id), checks::problems(&res)));
                continue 'next;
            }
            if round == 2 {
                found = Some((id.clone(), res));
                break 'next;
            }
        }
    }
    let better = found.is_some();
    let id = found.as_ref().map_or(current.clone(), |f| f.0.clone());
    let stopped = {
        let mut s = st.settings.lock().unwrap();
        let stopped = st.cancel.load(Ordering::SeqCst);
        if better && !stopped {
            s.strategy = Some(id.clone());
            s.mark_good(&id);
        }
        stopped
    };
    if stopped {
        cancelled(st);
        release(app, st);
        return true;
    }
    st.save();
    match st.start_final(&id) {
        Ok(_) => {}
        Err(e) => st.error(format!("{id}: {e}")),
    }
    if let Some((_, res)) = found {
        st.record(st.generation(), res);
        st.notice(format!("Discord открывался не полностью — включена {}, с ней работает всё", title(&id)));
    } else {
        st.log(format!("лучше не нашлось — остаётся {}", title(&current)));
    }
    release(app, st);
    spawn_reset(st.clone());
    better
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
/// Проверка YouTube и Discord: раз в 3–5 минут, после сбоя — через 20–40 с. Когда сбой — повод действовать, решает
/// guard.rs: проверенной стратегии нужно больше доказательств. Затем починка текущей стратегии, и только если она не
/// помогла, — поиск замены; прежняя остаётся, если снова работает или найденное не лучше (pick, settle). Не отвечает только запасной
/// видеоузел — другой режим обхода для видео у той же стратегии, не чаще раза в 6 часов.
/// Во время игры с античитом движок не перезапускается: античит не даёт открыть WinDivert заново,
/// а работающий обход не трогает. Переподбор, если нужен, — сразу после закрытия игры.
async fn watchdog(app: AppHandle, st: Arc<App>) {
    const TICK: Duration = Duration::from_secs(15);
    const HEALTHY_EVERY: Duration = Duration::from_secs(180);
    // Всё работает пять проверок подряд — проверять реже: меньше трафика и лишних соединений.
    const CALM_EVERY: Duration = Duration::from_secs(300);
    const TUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
    const TUNE_EVERY_MAX: Duration = Duration::from_secs(24 * 3600);
    // Часть адресов Discord молчит столько проверок подряд — поискать стратегию без замечаний (improve).
    const PARTIAL_AFTER: u32 = 3;
    let mut partial_checks = 0u32;
    let mut improve_at = std::time::Instant::now();
    let mut improve_every = TUNE_EVERY;
    // Другой режим видео не помог — следующая попытка вдвое позже: каждая обрывает соединения.
    let mut tune_every = TUNE_EVERY;
    let mut calm = 0u32;
    // Прошлый подбор не нашёл полностью рабочей стратегии — следующий не раньше чем через 10 минут, после
    // каждого такого же — вдвое позже (до часа): подбор по кругу нагружает ПК и может разозлить ТСПУ.
    const REPICK_BACKOFF: Duration = Duration::from_secs(10 * 60);
    const REPICK_BACKOFF_MAX: Duration = Duration::from_secs(60 * 60);
    let mut backoff = REPICK_BACKOFF;
    // Время по часам Windows: после сна (ноутбук закрыли) шаги идут с большим разрывом.
    let mut last_wall = std::time::SystemTime::now();
    let now = std::time::Instant::now;
    let mut judge = guard::Guard::default();
    // Сколько проверок подряд не отвечает только запасной видеоузел.
    let mut soft_fails = 0;
    let mut last_notes = String::new();
    let mut offline = false;
    let mut next_check = now() + Duration::from_secs(30);
    let mut last_repick: Option<std::time::Instant> = None;
    let mut next_restart = now();
    // Мешает другой обходчик — искать его (tasklist, sc) не на каждом шаге, а раз в минуту.
    let mut conflict_wait = 0u32;
    let mut repick_after_game = false;
    let mut tick = 0u64;
    let mut seen_network: Option<String> = None;
    // Какую стратегию сторож видел включённой: сменили или только включили — проверить сразу.
    let mut seen_strategy: Option<String> = None;
    // Непроверенной здесь стратегии уже подбирали режим видео без ожидания — второй раз только по общим правилам.
    let mut tuned_new = false;
    // Удачные перезапуски этой стратегии за последний час: два уже были — она ненадёжна, искать замену.
    let mut repairs: Vec<std::time::Instant> = Vec::new();
    loop {
        tokio::time::sleep(TICK).await;
        tick += 1;
        let wall = std::time::SystemTime::now();
        let gap = wall.duration_since(last_wall).unwrap_or_default();
        last_wall = wall;
        if gap > TICK * 4 {
            // Выход из сна или гибернации: сеть могла смениться, соединения — оборваться. Проверить сразу.
            st.log(format!("перерыв {} с (сон?) — проверка", gap.as_secs()));
            judge.reset();
            last_repick = None;
            backoff = REPICK_BACKOFF;
            next_check = now();
            next_restart = now();
        }
        // Тема Windows («как в Windows») могла смениться — трей сверится и перекрасится, если нужно.
        if tick % 4 == 0 {
            st.changed();
            let _ = tokio::task::spawn_blocking(journal::heartbeat).await;
        }
        let (game, vpn, network) = tokio::task::spawn_blocking(|| {
            let vpn = system::vpn_route();
            let network = if vpn.is_none() { system::network_id() } else { None };
            (system::anticheat(), vpn, network)
        })
        .await
        .unwrap_or((None, None, None));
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
            judge.reset();
            last_repick = None;
            backoff = REPICK_BACKOFF;
            next_check = now();
            next_restart = now();
        }
        // Другая сеть (ноутбук принесли домой): своя стратегия для каждой. Два шага подряд — чтобы не дёргаться,
        // пока адаптеры переключаются; во время игры и подбора — позже.
        let moved = network.is_some() && network == seen_network;
        seen_network = network.clone();
        if let Some(id) = network.filter(|_| moved && game.is_none()) {
            if st.picking.lock().unwrap().is_none() && change_network(&st, &id, true).await {
                judge.reset();
                soft_fails = 0;
                calm = 0;
                last_repick = None;
                backoff = REPICK_BACKOFF;
                tune_every = TUNE_EVERY;
                partial_checks = 0;
                improve_at = now();
                improve_every = TUNE_EVERY;
                next_check = now() + Duration::from_secs(3);
                if st.settings.lock().unwrap().enabled && st.running() {
                    spawn_first_check(app.clone(), st.clone());
                    continue;
                }
            }
        }
        if st.first_picked.swap(false, Ordering::Relaxed) {
            last_repick = Some(now());
        }
        // Всё, что решит этот шаг, — о нынешнем выборе пользователя: вмешается позже — решение не выполняется.
        let epoch = st.epoch();
        let (enabled, watch, selected) = {
            let s = st.settings.lock().unwrap();
            (s.enabled, s.watchdog, s.strategy.clone())
        };
        if !enabled || !ELEVATED.load(Ordering::Relaxed) || st.first.load(Ordering::Relaxed) || st.picking.lock().unwrap().is_some() {
            judge.reset();
            if !enabled {
                seen_strategy = None;
            }
            continue;
        }
        if seen_strategy != selected {
            seen_strategy = selected.clone();
            judge.reset();
            calm = 0;
            soft_fails = 0;
            tuned_new = false;
            repairs.clear();
            partial_checks = 0;
            next_check = now();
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
                        spawn_pick_as(app.clone(), st.clone(), false, Some(epoch));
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
            let (st2, id2) = (st.clone(), id.clone());
            match tokio::task::spawn_blocking(move || st2.start_unless_changed(&id2, epoch)).await {
                Ok(Ok(false)) => continue,
                Ok(Ok(true)) => {
                    st.warn("winws2 не работал — перезапущен");
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
                Ok(Err(e)) => st.warn(format!("winws2 не работает, перезапуск не удался: {e}")),
                Err(_) => {}
            }
            if st.running() {
                st.changed();
                spawn_first_check(app.clone(), st.clone());
                spawn_reset(st.clone());
                judge.reset();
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
            judge.reset();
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
        let light = calm > 0 && last_notes.is_empty();
        let res = checks_with(&st, if light { checks::Depth::Light } else { checks::Depth::Full }).await;
        // Пока шла проверка, обход перезапустили, сменили или выключили — она уже не о нём.
        if st.generation() != generation || st.epoch() != epoch {
            continue;
        }
        st.record(generation, res.clone());
        partial_checks = if guard::discord_partial(&res) { partial_checks + 1 } else { 0 };
        if partial_checks >= PARTIAL_AFTER && game.is_none() && now() >= improve_at && checks::online_ms().await.is_some_and(|ms| ms <= BUSY_NET_MS) {
            partial_checks = 0;
            judge.reset();
            calm = 0;
            let better = improve(Some(&app), &st, Some(epoch)).await;
            improve_every = if better { TUNE_EVERY } else { (improve_every * 2).min(TUNE_EVERY_MAX) };
            improve_at = now() + improve_every;
            // Новую стратегию проверила improve — не считать её «только что выбранной».
            seen_strategy = st.settings.lock().unwrap().strategy.clone();
            next_check = now() + HEALTHY_EVERY;
            continue;
        }
        if passed(&res) {
            if judge.ok() {
                st.log("сторож: снова работает");
            }
            let save = {
                let mut s = st.settings.lock().unwrap();
                let id = s.strategy.clone().unwrap_or_default();
                s.trust.entry(id).or_default().passed()
            };
            if save {
                st.save();
            }
            calm += 1;
            let unproven = selected.as_deref().is_some_and(|id| !st.settings.lock().unwrap().stable(id));
            next_check = now()
                + match () {
                    // Discord открыт не весь, а стратегия новая — не тянуть с поиском лучшей (improve).
                    _ if partial_checks > 0 && unproven && now() >= improve_at => Duration::from_secs(30),
                    _ if calm > 5 => CALM_EVERY,
                    _ => HEALTHY_EVERY,
                };
            let notes = checks::problems(&res);
            if notes != last_notes {
                if notes.is_empty() {
                    st.log("сторож: замечаний больше нет");
                } else {
                    st.warn(format!("сторож: {notes}"));
                }
                last_notes = notes;
            }
            // Замечания о Discord сами обход не перезапускают: он работает. Держатся три проверки подряд — improve (выше).
            soft_fails = if full_video(&res) { 0 } else { soft_fails + 1 };
            let tuned = st.tuned_at.lock().unwrap().is_some_and(|t| t.elapsed() < tune_every);
            if soft_fails >= 2 && game.is_none() && !tuned {
                soft_fails = 0;
                calm = 0;
                tune_every = if repair(Some(&app), &st, true, Some(epoch)).await != Some(false) { TUNE_EVERY } else { (tune_every * 2).min(TUNE_EVERY_MAX) };
            }
            continue;
        }
        calm = 0;
        let Some(net_ms) = checks::online_ms().await else {
            if !offline {
                st.log("сторож: нет интернета — жду");
            }
            offline = true;
            judge.reset();
            next_check = now() + Duration::from_secs(60);
            continue;
        };
        if std::mem::take(&mut offline) {
            st.log("сторож: интернет снова есть");
        }
        let why = checks::problems(&res);
        if net_ms > BUSY_NET_MS {
            st.log(format!("сторож: {why}, но сеть занята (обычный сайт отвечает {net_ms} мс) — не считаю"));
            next_check = now() + Duration::from_secs(60);
            continue;
        }
        // Стратегия здесь ещё ни разу не работала полностью, а не грузится только видео — беречь нечего: другой режим
        // видео сразу, а не после трёх сбоев.
        let unproven = selected.as_deref().is_some_and(|id| st.settings.lock().unwrap().trust.get(id).is_none_or(|t| t.ok == 0));
        let just_tuned = st.tuned_at.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(600));
        if unproven && !tuned_new && !just_tuned && game.is_none() && tunable(&res) {
            tuned_new = true;
            next_check = now() + if repair(Some(&app), &st, true, Some(epoch)).await != Some(false) { HEALTHY_EVERY } else { Duration::from_secs(20) };
            continue;
        }
        let stable = selected.as_deref().is_some_and(|id| st.settings.lock().unwrap().stable(id));
        match judge.fail(&res, stable) {
            guard::Verdict::Wait(pause, n, need) => {
                st.warn(format!("сторож: {why} ({n}/{need})"));
                next_check = now() + pause;
                continue;
            }
            guard::Verdict::Leave => {
                if why != last_notes {
                    st.warn(format!("сторож: {why} — остальное работает, стратегия не меняется"));
                    last_notes = why;
                }
                next_check = now() + HEALTHY_EVERY;
                continue;
            }
            guard::Verdict::Act => st.warn(format!("сторож: {why} — чиню")),
        }
        if let Some(g) = game {
            // Во время игры с античитом winws2 не перезапускается: смена внутри работающей сборки (если она
            // запущена), иначе — подбор после игры.
            if !game_switch_pick(&app, &st, g, epoch).await && !repick_after_game {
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
        repairs.retain(|t| t.elapsed() < Duration::from_secs(3600));
        let flaky = repairs.len() >= 2;
        if !flaky {
            match repair(Some(&app), &st, false, Some(epoch)).await {
                Some(false) => {}
                fixed => {
                    if fixed.is_some() {
                        repairs.push(now());
                    }
                    next_check = now() + HEALTHY_EVERY;
                    continue;
                }
            }
        }
        if !checks::online().await || st.picking.lock().unwrap().is_some() {
            next_check = now() + Duration::from_secs(60);
            continue;
        }
        st.warn(if flaky { "сторож: перезапуск помогает ненадолго — ищу замену" } else { "сторож: починка не помогла — ищу замену" });
        st.flaky.store(flaky, Ordering::Relaxed);
        spawn_pick_as(app.clone(), st.clone(), true, Some(epoch));
        next_check = now() + HEALTHY_EVERY;
    }
}

/// Сеть сменилась: запомнить настройки прежней и вернуть настройки новой, если здесь уже были. true — сеть другая.
/// `start` — перезапустить обход со стратегией этой сети.
async fn change_network(st: &Arc<App>, id: &str, start: bool) -> bool {
    let (first, known, before, after, enabled) = {
        let mut s = st.settings.lock().unwrap();
        if s.network.as_deref() == Some(id) {
            return false;
        }
        let first = s.network.is_none();
        let before = (s.strategy.clone(), s.options.youtube_ws);
        let known = s.enter_network(id);
        (first, known, before, (s.strategy.clone(), s.options.youtube_ws), s.enabled)
    };
    st.save();
    if first {
        return false;
    }
    let name = after.0.as_deref().map(title).unwrap_or_default();
    if known && !name.is_empty() {
        st.log(format!("другая сеть, здесь уже были: {name}, обход для видео — {}", ws_title(after.1)));
    } else {
        st.log("новая сеть: проверяю, работает ли в ней выбранная стратегия");
    }
    if start && enabled && before != after {
        let st2 = st.clone();
        let started = tokio::task::spawn_blocking(move || match after.0.filter(|id| st2.known(id)) {
            Some(id) => st2.start(&id),
            None => Ok(()),
        })
        .await;
        if let Ok(Err(e)) = started {
            st.error(format!("{name}: {e}"));
        }
        st.changed();
    }
    true
}

// ---------- Telegram ----------

fn tg_start(st: &Arc<App>) {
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
    tauri::async_runtime::spawn(async move {
        // Порт всегда один и тот же (settings.tg_port, секрет тоже хранится): профиль прокси в Telegram добавляется
        // один раз. Порт занят — прошлый слушатель (быстрое «выключить — включить», перезапуск после обновления)
        // ещё не закрылся: ждать до минуты, а не сдаваться через 2 секунды.
        let mut tries = 0;
        let res = loop {
            let logger: Arc<dyn Fn(String) + Send + Sync> = {
                let log = log.clone();
                Arc::new(move |l: String| {
                    let bad = ["недоступен", "не удался", "ошибка", "нет маршрута"].iter().any(|w| l.contains(w));
                    push_level(&log, if bad { Level::Warn } else { Level::Info }, format!("[tg] {l}"))
                })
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
            st2.trouble(format!("Прокси Telegram: {e}"));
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

/// Окно свёрнуто — страница должна это знать: сам WebView2 сворачивания не замечает, и окно продолжало опрашивать
/// программу и рисовать анимации. Скрытая страница останавливает и то и другое (app.js, visibilitychange).
static PAGE_HIDDEN: AtomicBool = AtomicBool::new(false);
fn sync_page_visibility(app: &AppHandle) {
    let Some(w) = app.get_webview_window("main") else { return };
    let hidden = w.is_minimized().unwrap_or(false);
    if PAGE_HIDDEN.swap(hidden, Ordering::Relaxed) == hidden {
        return;
    }
    let _ = w.with_webview(move |v| unsafe {
        let _ = v.controller().SetIsVisible(!hidden);
    });
}

fn window_icons(window: &tauri::WebviewWindow, scale: f64) {
    if let Ok(h) = window.hwnd() {
        system::set_window_icons(h.0 as isize, scale);
    }
}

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
    PAGE_HIDDEN.store(false, Ordering::Relaxed);
    window_icons(&window, window.scale_factor().unwrap_or(1.0));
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
    st.error(format!("окно не открылось: {err}"));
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
                st.error(format!("окно снова не открылось: {e}"));
                if e.to_string() == err { err } else { format!("{err}
(повторно: {e})") }
            }
        }
    };
    forget_window();
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if !SHOWN.swap(true, Ordering::Relaxed) {
        let log = journal::dir().map(|d| d.display().to_string()).unwrap_or_default();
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
        journal::write_panic(&format!("сбой программы: {info}"));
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
    //   --diag-pick <файл> — настоящий автоподбор с настройками рядом с файлом, журнал — в файл;
    //     --via-service — через установленную службу, без прав (движок и стратегии — её; обход остаётся включён);
    //     --checks N — только проверки N раз подряд (обход не трогается);
    //     --repair — не подбор, а починка выбранной стратегии (как сторож, когда не отвечает запасной видеоузел).
    let diag_dir = || {
        [std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("engine")))]
            .into_iter()
            .flatten()
            .chain(std::iter::once(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../engine")))
            .find(|d| d.join("bin").join("winws2.exe").exists())
            .unwrap_or_else(|| PathBuf::from("engine"))
    };
    if let Some(i) = args.iter().position(|a| a == "--diag" || a == "--diag-pick") {
        checks::install_tls();
        let out = args.get(i + 1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("tube-dpi-diag.txt"));
        if args[i] == "--diag" {
            diag::run(&diag_dir(), out, args.get(i + 2).cloned());
        } else {
            journal::init(&out.with_extension("journal"), "diag");
            let via_service = args.iter().any(|a| a == "--via-service");
            let dir = if via_service {
                if !service::connect() {
                    let _ = std::fs::write(&out, "служба не отвечает");
                    return;
                }
                update::installed_dir().map(|d| d.join("engine")).unwrap_or_else(diag_dir)
            } else {
                diag_dir()
            };
            let st = App::new(&dir, out.with_extension("settings.json"));
            let rt = tokio::runtime::Runtime::new().expect("runtime");
            let start = std::time::Instant::now();
            let rounds = args.iter().position(|a| a == "--checks").and_then(|i| args.get(i + 1)).and_then(|n| n.parse::<u32>().ok());
            if let Some(n) = rounds {
                rt.block_on(async {
                    for i in 1..=n {
                        let t = std::time::Instant::now();
                        let res = checks_fresh(&st).await;
                        let ms: Vec<String> = res.iter().map(|c| format!("{} {}", c.id, c.ms)).collect();
                        st.log(format!("#{i} {} с: {} | {}", t.elapsed().as_secs(), ms.join(", "), checks::problems(&res)));
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                });
            } else if args.iter().any(|a| a == "--repair") {
                let res = rt.block_on(async {
                    let first = checks_fresh(&st).await;
                    st.log(format!("до починки: {:?} {}", grade(&first), checks::problems(&first)));
                    repair(None, &st, true, None).await
                });
                st.log(format!("починка: {res:?}"));
            } else if args.iter().any(|a| a == "--improve") {
                let res = rt.block_on(improve(None, &st, None));
                let id = st.settings.lock().unwrap().strategy.clone().unwrap_or_default();
                st.log(format!("улучшение: {res}, теперь {}", title(&id)));
            } else {
                rt.block_on(pick(&st, args.iter().any(|a| a == "--auto")));
            }
            if !via_service {
                st.stop();
            }
            journal::flush();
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
    checks::install_tls();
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
            journal::init(&config_dir.join("journal"), "tube");
            let _ = std::fs::remove_file(config_dir.join("tube-dpi.log")); // журнал до 1.3
            let version = app.package_info().version.to_string();
            let last_run = journal::session_start(&version);
            let st = App::new(&engine_dir, config_dir.join("settings.json"));
            let mode = if service::remote() { "через службу" } else if ADMIN.load(Ordering::Relaxed) { "с правами администратора" } else { "без прав" };
            st.log(format!("Tube DPI {} · движок {} · {mode}", app.package_info().version, engine_dir.display()));
            st.log(format!("{}, WebView2 {}", report::windows(), report::webview2()));
            {
                let s = st.settings.lock().unwrap().clone();
                st.log(format!(
                    "обход {}, стратегия {}, видео — {}, автосмена {}, Telegram {}, удачные раньше: {}",
                    if s.enabled { "включён" } else { "выключен" },
                    s.strategy.as_deref().unwrap_or("не выбрана"),
                    ws_title(s.options.youtube_ws),
                    if s.watchdog { "включена" } else { "выключена" },
                    if s.tg_enabled { "включён" } else { "выключен" },
                    if s.good.is_empty() { "нет".into() } else { s.good.join(", ") }
                ));
            }
            match last_run {
                journal::LastRun::Crashed { alive } => {
                    st.error(format!("прошлый запуск оборвался (сбой или программу сняли), работал до {}", journal::stamp(alive)))
                }
                journal::LastRun::SessionEnded => st.log("прошлый запуск закончился вместе с сеансом Windows"),
                journal::LastRun::Updated => st.log("прошлый запуск закрыла установка новой версии"),
                journal::LastRun::Clean | journal::LastRun::First => {}
            }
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
                    st.trouble(format!("Обновление до {} не установилось — скачайте установщик со страницы релиза", u.version));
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
                // Ноутбук включили в другой сети — сразу с её стратегией, а не с последней.
                let network = tokio::task::spawn_blocking(|| if system::vpn_route().is_none() { system::network_id() } else { None }).await.ok().flatten();
                if let Some(id) = network {
                    change_network(&st2, &id, false).await;
                }
                let (enabled, strategy, tg) = {
                    let s = st2.settings.lock().unwrap();
                    (s.enabled, s.strategy.clone(), s.tg_enabled)
                };
                if tg {
                    tg_start(&st2);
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
                                    spawn_first_check(h2.clone(), st2.clone());
                                    spawn_reset(st2.clone());
                                }
                                Err(e) => st2.trouble(format!("Не удалось запустить: {e}")),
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
            if let WindowEvent::ScaleFactorChanged { scale_factor, .. } = event {
                if let Some(w) = window.app_handle().get_webview_window("main") {
                    window_icons(&w, *scale_factor);
                }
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
            WindowEvent::Resized(_) | WindowEvent::Focused(_) => sync_page_visibility(window.app_handle()),
            WindowEvent::Destroyed => trim_later(5),
            _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            make_report,
            get_log,
            open_journal,
            get_problems,
            ui_error,
            set_enabled,
            select_strategy,
            auto_pick,
            fix_now,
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
            apply_lists,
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
                st.log("программа закрывается");
                st.stop();
                journal::session_end();
            }
            _ => {}
        });
}

/// Окно по умолчанию (480×780) на маленьком экране с масштабом 150 % не помещается по высоте:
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
