//! Трей: значок и меню показывают, работает ли обход и с какой стратегией, и дают включить,
//! сменить стратегию, проверить и подключить Telegram без окна.
//!
//! Меню обновляется только из главного потока и только когда что-то изменилось: фоновые задачи
//! зовут `refresh`, который ставит одно обновление в очередь главного потока (без ожидания —
//! так фоновый поток никогда не ждёт главный и не может с ним заблокироваться).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, IconMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Wry};

use crate::checks::CheckResult;
use crate::{App, ELEVATED};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ok,
    Warn,
    Bad,
    Busy,
    Off,
}

/// Итог проверки для трея: всё открывается, частично или YouTube не открывается.
pub fn judge(res: &[CheckResult]) -> (Kind, String) {
    let fail = |id: &str| res.iter().any(|c| c.id == id && !c.ok);
    if fail("youtube") {
        (Kind::Bad, "YouTube не открывается".into())
    } else if fail("video") {
        (Kind::Warn, "Видео YouTube не грузится".into())
    } else if fail("thumbs") {
        (Kind::Warn, "Превью YouTube не грузятся".into())
    } else if fail("discord") {
        (Kind::Warn, "Discord не подключается".into())
    } else {
        (Kind::Ok, "Обход работает".into())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct View {
    look: &'static str,
    kind: Kind,
    status: String,
    tooltip: String,
    elevated: bool,
    enabled: bool,
    strategy: String,
    selected: Option<String>,
    picking: bool,
    can_check: bool,
    checking: bool,
    tg: bool,
    tg_running: bool,
    update: (String, bool),
}

pub struct Tray {
    status: IconMenuItem<Wry>,
    bypass: CheckMenuItem<Wry>,
    strategy: Submenu<Wry>,
    pick: MenuItem<Wry>,
    items: Vec<(String, CheckMenuItem<Wry>)>,
    check: MenuItem<Wry>,
    tg: CheckMenuItem<Wry>,
    tg_connect: IconMenuItem<Wry>,
    update: IconMenuItem<Wry>,
    /// Значок приложения размера трея: из него делаются серый и с точкой-бейджем.
    base: Option<Image<'static>>,
    last: Mutex<Option<View>>,
}

static PENDING: AtomicBool = AtomicBool::new(false);

/// Обновить трей из любого потока: одно обновление в очереди главного потока, сколько бы ни звали.
pub fn refresh(app: &AppHandle) {
    if PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let h = app.clone();
    if app.run_on_main_thread(move || {
        PENDING.store(false, Ordering::Release);
        apply(&h, false);
    })
    .is_err()
    {
        PENDING.store(false, Ordering::Release);
    }
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn view(app: &AppHandle, st: &App) -> View {
    let (enabled, selected, tg, look, watch) = {
        let s = st.settings.lock().unwrap();
        (s.enabled, s.strategy.clone(), s.tg_enabled, s.look(), s.watchdog)
    };
    let running = st.running();
    let (current, generation) = {
        let e = st.engine.lock().unwrap();
        (e.strategy.clone(), e.generation)
    };
    let picking = st.picking.lock().unwrap().clone();
    let verdict = st.verdict.lock().unwrap().clone().filter(|v| v.0 == generation);
    let checking = st.checking.load(Ordering::Relaxed);
    let elevated = ELEVATED.load(Ordering::Relaxed);
    let notice = st.notice.lock().unwrap().clone();
    let (kind, status) = if !elevated {
        (Kind::Bad, "Нужны права администратора".to_string())
    } else if let Some(p) = &picking {
        if p.total > 0 {
            (Kind::Busy, format!("Подбираю стратегию: {} из {}", p.index, p.total))
        } else {
            (Kind::Busy, "Подбираю стратегию…".to_string())
        }
    } else if !enabled {
        (Kind::Off, "Обход выключен".to_string())
    } else if !running {
        (Kind::Bad, notice.map(|n| short(&n, 64)).unwrap_or_else(|| "Обход не запущен".to_string()))
    } else {
        match verdict {
            Some((_, kind, text)) => (kind, text),
            None if checking || watch => (Kind::Busy, "Проверяю…".to_string()),
            None => (Kind::Ok, "Обход включён".to_string()),
        }
    };
    let shown = current.clone().or_else(|| selected.clone());
    let strategy = match &shown {
        Some(id) => format!("Стратегия: {}", crate::title(id)),
        None => "Стратегия: не выбрана".to_string(),
    };
    let tg_running = st.tg.lock().unwrap().is_some();
    let mut tooltip = format!("Tube DPI — {}", status.to_lowercase_first());
    if enabled && running {
        if let Some(id) = &current {
            tooltip += &format!("\nСтратегия: {}", crate::title(id));
        }
    }
    if tg {
        tooltip += if tg_running { "\nTelegram: прокси работает" } else { "\nTelegram: прокси не запущен" };
    }
    let updating = st.updating.lock().unwrap().clone();
    let available = st.update.lock().unwrap().as_ref().map(|u| u.version.clone());
    let update = match (updating, available) {
        (Some(t), _) => (t, false),
        (None, Some(v)) if crate::INSTALLED.load(Ordering::Relaxed) => (format!("Обновить до {v}"), true),
        (None, Some(v)) => (format!("Скачать версию {v}"), true),
        (None, None) => (format!("Версия {}", app.package_info().version), false),
    };
    View {
        look,
        kind,
        status,
        tooltip: short(&tooltip, 127),
        elevated,
        enabled,
        strategy,
        selected,
        picking: picking.is_some(),
        can_check: elevated && enabled && running && picking.is_none(),
        checking,
        tg,
        tg_running,
        update,
    }
}

trait LowerFirst {
    fn to_lowercase_first(&self) -> String;
}

impl LowerFirst for String {
    /// «Обход работает» → «обход работает» для подсказки «Tube DPI — обход работает»; YouTube и Telegram не трогаются.
    fn to_lowercase_first(&self) -> String {
        let mut c = self.chars();
        match c.next() {
            Some(f) if f.is_lowercase() || self.starts_with("YouTube") || self.starts_with("Telegram") => self.clone(),
            Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
            None => String::new(),
        }
    }
}

// ---------- Цвета и значки (палитра окна: ui/style.css) ----------

fn color(look: &str, kind: Kind) -> u32 {
    let dark = look != "light";
    match (kind, dark) {
        (Kind::Ok, false) => 0x4fb07f,
        (Kind::Ok, true) => 0x62c391,
        (Kind::Warn, false) => 0xe0973f,
        (Kind::Warn, true) => 0xf0b86e,
        (Kind::Bad, false) => 0xe0606f,
        (Kind::Bad, true) => 0xec8b97,
        (Kind::Busy, false) => 0x8d78dc,
        (Kind::Busy, true) => 0xa895f0,
        (Kind::Off, false) => 0xa29eb0,
        (Kind::Off, true) => 0x7c788c,
    }
}

const SKY_LIGHT: u32 = 0x4f97d8;
const SKY_DARK: u32 = 0x78b4ec;

/// Доля пикселя внутри круга (сглаживание 4×4 подвыборками, без «лесенки»).
fn coverage(x: u32, y: u32, cx: f32, cy: f32, r: f32) -> f32 {
    let mut n = 0;
    for sy in 0..4 {
        for sx in 0..4 {
            let px = x as f32 + (sx as f32 + 0.5) / 4.0 - cx;
            let py = y as f32 + (sy as f32 + 0.5) / 4.0 - cy;
            if px * px + py * py <= r * r {
                n += 1;
            }
        }
    }
    n as f32 / 16.0
}

/// Цветная точка для пункта меню (muda рисует значки пунктов 16×16).
fn dot(rgb: u32) -> Image<'static> {
    const S: u32 = 16;
    let mut px = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            let a = coverage(x, y, 8.0, 8.0, 5.0);
            let i = ((y * S + x) * 4) as usize;
            px[i] = (rgb >> 16) as u8;
            px[i + 1] = (rgb >> 8) as u8;
            px[i + 2] = rgb as u8;
            px[i + 3] = (a * 255.0).round() as u8;
        }
    }
    Image::new_owned(px, S, S)
}

/// Значок в трее: обычный, серый (обход выключен) или с цветной точкой (проблема, подбор).
fn tray_icon(base: &Image<'static>, look: &str, kind: Kind) -> Image<'static> {
    let (w, h) = (base.width(), base.height());
    let mut px = base.rgba().to_vec();
    match kind {
        Kind::Ok => {}
        Kind::Off => {
            for p in px.chunks_exact_mut(4) {
                let l = (0.3 * p[0] as f32 + 0.59 * p[1] as f32 + 0.11 * p[2] as f32) as u8;
                p[0] = l;
                p[1] = l;
                p[2] = l;
                p[3] = (p[3] as f32 * 0.85) as u8;
            }
        }
        Kind::Warn | Kind::Bad | Kind::Busy => {
            let rgb = color(look, kind);
            let r = w as f32 * 0.24;
            let (cx, cy) = (w as f32 - r - 0.2, h as f32 - r - 0.2);
            let gap = (w as f32 / 16.0).max(1.0);
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    // Прозрачное кольцо вокруг точки отделяет её от логотипа.
                    let hole = coverage(x, y, cx, cy, r + gap);
                    px[i + 3] = (px[i + 3] as f32 * (1.0 - hole)) as u8;
                    let a = coverage(x, y, cx, cy, r);
                    if a > 0.0 {
                        px[i] = (rgb >> 16) as u8;
                        px[i + 1] = (rgb >> 8) as u8;
                        px[i + 2] = rgb as u8;
                        px[i + 3] = px[i + 3].max((a * 255.0).round() as u8);
                    }
                }
            }
        }
    }
    Image::new_owned(px, w, h)
}

// ---------- Меню ----------

pub fn build(app: &AppHandle, st: &Arc<App>) -> tauri::Result<()> {
    let status = IconMenuItem::with_id(app, "status", "Tube DPI", true, None, None::<&str>)?;
    let bypass = CheckMenuItem::with_id(app, "bypass", "YouTube и Discord", true, false, None::<&str>)?;
    let pick = MenuItem::with_id(app, "pick", "Подобрать автоматически", true, None::<&str>)?;
    let mut items = Vec::new();
    for s in &st.strategies {
        let item = CheckMenuItem::with_id(app, format!("s:{}", s.id), &s.title, true, false, None::<&str>)?;
        items.push((s.id.clone(), item));
    }
    let strategy = Submenu::with_id(app, "strategy", "Стратегия", true)?;
    strategy.append(&pick)?;
    strategy.append(&PredefinedMenuItem::separator(app)?)?;
    for (_, item) in &items {
        strategy.append(item)?;
    }
    let check = MenuItem::with_id(app, "check", "Проверить сейчас", true, None::<&str>)?;
    let tg = CheckMenuItem::with_id(app, "tg", "Прокси для Telegram", true, false, None::<&str>)?;
    let tg_connect = IconMenuItem::with_id(app, "tg_connect", "Подключить Telegram", false, None, None::<&str>)?;
    let logo = Image::from_app_icon_resource(16).ok();
    let show = IconMenuItem::with_id(app, "show", "Открыть Tube DPI", true, logo, None::<&str>)?;
    let update = IconMenuItem::with_id(app, "update", "Версия", false, None, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
    let sep = || PredefinedMenuItem::separator(app);
    let menu = Menu::with_items(
        app,
        &[&status, &sep()?, &bypass, &strategy, &check, &sep()?, &tg, &tg_connect, &sep()?, &show, &update, &quit],
    )?;

    let base = Image::from_app_icon_resource(crate::system::small_icon_size())
        .ok()
        .or_else(|| app.default_window_icon().cloned().map(|i| i.to_owned()));
    let mut builder = TrayIconBuilder::with_id("main").tooltip("Tube DPI").menu(&menu).show_menu_on_left_click(false);
    if let Some(icon) = base.clone() {
        builder = builder.icon(icon);
    }
    builder
        .on_menu_event(|app, e| on_menu(app, e.id.as_ref()))
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                crate::show_window(tray.app_handle());
            }
        })
        .build(app)?;
    app.manage(Tray { status, bypass, strategy, pick, items, check, tg, tg_connect, update, base, last: Mutex::new(None) });
    apply(app, true);
    Ok(())
}

fn on_menu(app: &AppHandle, id: &str) {
    let st = app.state::<Arc<App>>().inner().clone();
    match id {
        "status" | "show" => crate::show_window(app),
        "bypass" => {
            let on = !st.settings.lock().unwrap().enabled;
            if let Err(e) = crate::set_bypass(app, &st, on) {
                st.notice(format!("Не удалось запустить: {e}"));
            }
        }
        "pick" => {
            if st.picking.lock().unwrap().is_some() {
                st.cancel.store(true, Ordering::Relaxed);
            } else {
                crate::spawn_pick(app.clone(), st.clone());
            }
        }
        "check" => crate::spawn_check(st.clone(), 0),
        "tg" => {
            let on = !st.settings.lock().unwrap().tg_enabled;
            crate::set_telegram(app, &st, on);
        }
        "tg_connect" => crate::open_telegram(&st),
        "update" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let st = app.state::<Arc<App>>().inner().clone();
                if let Err(e) = crate::install_or_open_update(&app, &st).await {
                    st.notice(format!("Обновление не установилось: {e}"));
                }
            });
        }
        "quit" => return crate::quit(app),
        s => {
            if let Some(sid) = s.strip_prefix("s:") {
                if let Err(e) = crate::choose_strategy(&st, sid) {
                    st.notice(format!("Не удалось запустить: {e}"));
                }
            }
        }
    }
    // Пункты-галочки переключаются сами при щелчке: вернуть им настоящее состояние.
    apply(app, true);
}

/// Привести меню и значок к текущему состоянию (только главный поток).
fn apply(app: &AppHandle, force: bool) {
    let Some(tray) = app.try_state::<Tray>() else { return };
    let st = app.state::<Arc<App>>();
    let v = view(app, &st);
    let mut last = tray.last.lock().unwrap();
    let old = if force { None } else { last.clone() };
    if old.as_ref() == Some(&v) {
        return;
    }
    let differs = |f: &dyn Fn(&View) -> bool| old.as_ref().is_none_or(|o| f(o) != f(&v));
    let look_changed = old.as_ref().is_none_or(|o| o.look != v.look);
    if look_changed {
        crate::system::set_menu_theme(v.look != "light");
        let sky = if v.look == "light" { SKY_LIGHT } else { SKY_DARK };
        let _ = tray.tg_connect.set_icon(Some(dot(sky)));
        let _ = tray.update.set_icon(Some(dot(color(v.look, Kind::Busy))));
        let _ = tray.strategy.set_icon(Some(dot(color(v.look, Kind::Busy))));
    }
    if look_changed || old.as_ref().is_none_or(|o| o.kind != v.kind) {
        let _ = tray.status.set_icon(Some(dot(color(v.look, v.kind))));
        if let (Some(base), Some(icon)) = (&tray.base, app.tray_by_id("main")) {
            let _ = icon.set_icon(Some(tray_icon(base, v.look, v.kind)));
        }
    }
    if old.as_ref().is_none_or(|o| o.status != v.status) {
        let _ = tray.status.set_text(&v.status);
    }
    if old.as_ref().is_none_or(|o| o.tooltip != v.tooltip) {
        if let Some(icon) = app.tray_by_id("main") {
            let _ = icon.set_tooltip(Some(&v.tooltip));
        }
    }
    if differs(&|o| o.enabled) || differs(&|o| o.elevated) {
        let _ = tray.bypass.set_checked(v.enabled);
        let _ = tray.bypass.set_enabled(v.elevated);
        let _ = tray.strategy.set_enabled(v.elevated);
    }
    if old.as_ref().is_none_or(|o| o.strategy != v.strategy) {
        let _ = tray.strategy.set_text(&v.strategy);
    }
    if old.as_ref().is_none_or(|o| o.selected != v.selected) {
        for (id, item) in &tray.items {
            let _ = item.set_checked(v.selected.as_deref() == Some(id.as_str()));
        }
    }
    if differs(&|o| o.picking) {
        let _ = tray.pick.set_text(if v.picking { "Остановить подбор" } else { "Подобрать автоматически" });
    }
    if differs(&|o| o.checking) || differs(&|o| o.can_check) {
        let _ = tray.check.set_text(if v.checking { "Проверяю…" } else { "Проверить сейчас" });
        let _ = tray.check.set_enabled(v.can_check && !v.checking);
    }
    if differs(&|o| o.tg) {
        let _ = tray.tg.set_checked(v.tg);
    }
    if differs(&|o| o.tg_running) {
        let _ = tray.tg_connect.set_enabled(v.tg_running);
    }
    if old.as_ref().is_none_or(|o| o.update != v.update) {
        let _ = tray.update.set_text(&v.update.0);
        let _ = tray.update.set_enabled(v.update.1);
    }
    *last = Some(v);
}
