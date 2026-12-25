//! Трей: значок и своё меню (ui/tray.html) показывают, работает ли обход и с какой стратегией, и дают включить,
//! сменить стратегию, проверить и подключить Telegram без окна.
//!
//! Значок обновляется только из главного потока и только когда что-то изменилось: фоновые задачи
//! зовут `refresh`, который ставит одно обновление в очередь главного потока (без ожидания —
//! так фоновый поток никогда не ждёт главный и не может с ним заблокироваться). Меню само берёт
//! состояние (`tray_view`) раз в секунду, пока открыто.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::image::Image;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

use crate::checks::CheckResult;
use crate::{App, ADMIN, ELEVATED};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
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
    let warn = |id: &str| res.iter().any(|c| c.id == id && c.warn.is_some());
    if fail("youtube") {
        (Kind::Bad, "YouTube не открывается".into())
    } else if fail("video") {
        (Kind::Warn, "Видео YouTube не грузится".into())
    } else if fail("thumbs") {
        (Kind::Warn, "Превью YouTube не грузятся".into())
    } else if fail("discord") {
        (Kind::Warn, "Discord не подключается".into())
    } else if fail("files") {
        (Kind::Warn, "Картинки Discord не грузятся".into())
    } else if warn("video") || warn("youtube") {
        (Kind::Warn, "Часть видео YouTube может подвисать".into())
    } else {
        // Замечания о Discord (часть адресов, голос) видны в окне: значок из-за них не тревожит.
        (Kind::Ok, "Обход работает".into())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct View {
    look: &'static str,
    kind: Kind,
    status: String,
    #[serde(skip)]
    tooltip: String,
    elevated: bool,
    enabled: bool,
    strategy: String,
    picking: bool,
    tg: bool,
    tg_running: bool,
    update: String,
    update_enabled: bool,
}

pub struct Tray {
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
    let picking = st.visible_picking();
    let verdict = st.verdict.lock().unwrap().clone().filter(|v| v.0 == generation);
    let checking = st.checking.load(Ordering::Relaxed);
    let elevated = ELEVATED.load(Ordering::Relaxed);
    let notice = st.notice.lock().unwrap().clone();
    let (kind, status) = if !elevated {
        (Kind::Bad, "Нужны права администратора".to_string())
    } else if let Some(p) = &picking {
        if p.total > 0 {
            (Kind::Busy, if p.fixing { "Восстанавливаю обход…".to_string() } else { format!("Подбираю стратегию: {} из {}", p.index, p.total) })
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
        Some(id) => crate::title(id),
        None => "не выбрана".to_string(),
    };
    let tg_running = st.tg.lock().unwrap().is_some();
    let mut tooltip = format!("Tube DPI — {}", status.to_lowercase_first());
    if enabled && running {
        if let Some(id) = &current {
            tooltip += &format!("\nСтратегия: {}", crate::title(id));
        }
    }
    if tg {
        tooltip += if tg_running && crate::tgproxy::link() == "fail" { "\nTelegram: нет связи" } else if tg_running { "\nTelegram: прокси работает" } else { "\nTelegram: прокси не запущен" };
    }
    let updating = st.updating.lock().unwrap().clone();
    let available = st.update.lock().unwrap().as_ref().map(|u| u.version.clone());
    let (update, update_enabled) = match (updating, available) {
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
        picking: picking.is_some(),
        tg,
        tg_running,
        update,
        update_enabled,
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

// ---------- Значок и меню ----------
//
// Меню — своё окно (ui/tray.html) в цветах приложения, но устроено как обычное меню Windows: состояние, галочки
// обхода и прокси Telegram, «Открыть», обновление, «Выход»; остальное — в окне приложения. Как в 1.0: левый щелчок
// по значку — окно приложения, правый — меню у курсора. Меню закрывается, когда теряет фокус; через минуту после
// закрытия выгружается (WebView2 не держится в памяти).

pub fn build(app: &AppHandle, _st: &Arc<App>) -> tauri::Result<()> {
    let base = Image::from_app_icon_resource(crate::system::small_icon_size())
        .ok()
        .or_else(|| app.default_window_icon().cloned().map(|i| i.to_owned()));
    let mut builder = TrayIconBuilder::with_id("main").tooltip("Tube DPI");
    if let Some(icon) = base.clone() {
        builder = builder.icon(icon);
    }
    builder
        .on_tray_icon_event(|tray, e| match e {
            TrayIconEvent::Click { button: MouseButton::Right, button_state: MouseButtonState::Up, position, .. } => {
                toggle_popup(tray.app_handle(), position.x, position.y)
            }
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => {
                hide_popup(tray.app_handle());
                crate::show_window(tray.app_handle());
            }
            _ => {}
        })
        .build(app)?;
    app.manage(Tray { base, last: Mutex::new(None) });
    apply(app, true);
    Ok(())
}

/// Где щёлкнули (физические пиксели): меню встаёт углом к курсору, как обычное меню Windows.
static ANCHOR: Mutex<Option<(f64, f64)>> = Mutex::new(None);
/// Меню должно быть на экране (окно показывается после того, как страница сообщит свою высоту).
static OPEN: AtomicBool = AtomicBool::new(false);
static CREATING: AtomicBool = AtomicBool::new(false);
static POPUP_GEN: AtomicU64 = AtomicU64::new(0);
static HIDDEN_AT: Mutex<Option<Instant>> = Mutex::new(None);
const POPUP_WIDTH: f64 = 280.0;

fn toggle_popup(app: &AppHandle, x: f64, y: f64) {
    *ANCHOR.lock().unwrap() = Some((x, y));
    if let Some(w) = app.get_webview_window("tray") {
        if w.is_visible().unwrap_or(false) {
            return hide_popup(app);
        }
        // Щелчок по значку при открытом меню: меню уже закрылось (потеряло фокус) — не открывать снова.
        if HIDDEN_AT.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(400)) {
            return;
        }
        OPEN.store(true, Ordering::Release);
        POPUP_GEN.fetch_add(1, Ordering::AcqRel);
        let _ = w.eval("window.trayShown && window.trayShown()");
        place(&w, None);
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    if CREATING.swap(true, Ordering::AcqRel) {
        return;
    }
    OPEN.store(true, Ordering::Release);
    POPUP_GEN.fetch_add(1, Ordering::AcqRel);
    // WebView2 нельзя создавать из обработчика событий главного потока — из фоновой задачи.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = create_popup(&app) {
            app.state::<Arc<App>>().log(format!("меню трея не открылось: {e}"));
        }
        CREATING.store(false, Ordering::Release);
    });
}

fn create_popup(app: &AppHandle) -> tauri::Result<()> {
    let st = app.state::<Arc<App>>();
    let look = st.settings.lock().unwrap().look();
    let bg = match look {
        "oled" => tauri::window::Color(0, 0, 0, 0xff),
        "dark" => tauri::window::Color(0x16, 0x14, 0x1d, 0xff),
        _ => tauri::window::Color(0xf5, 0xf3, 0xfb, 0xff),
    };
    // Та же папка данных WebView2, что у окна: иначе два окна не уживутся в одном процессе WebView2.
    tauri::WebviewWindowBuilder::new(app, "tray", tauri::WebviewUrl::App("tray.html".into()))
        .title("Tube DPI")
        .data_directory(crate::system::webview_dir(ADMIN.load(Ordering::Relaxed)))
        .inner_size(POPUP_WIDTH, 240.0)
        .decorations(false)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .shadow(true)
        .visible(false)
        .theme(Some(if look == "light" { tauri::Theme::Light } else { tauri::Theme::Dark }))
        .background_color(bg)
        .initialization_script(format!("document.documentElement.dataset.theme = '{look}'"))
        .build()?;
    Ok(())
}

/// Размер по содержимому и место как у меню Windows: угол у курсора, меню над курсором (у панели задач внизу)
/// или под ним (панель сверху), левее курсора, если справа не помещается; всё — в пределах рабочей области.
fn place(w: &tauri::WebviewWindow, height: Option<f64>) {
    let Some((ax, ay)) = *ANCHOR.lock().unwrap() else { return };
    let monitor = w.app_handle().monitor_from_point(ax, ay).ok().flatten().or_else(|| w.primary_monitor().ok().flatten());
    let Some(m) = monitor else { return };
    let s = m.scale_factor();
    let area = m.work_area();
    let (wx, wy, ww, wh) = (area.position.x as f64, area.position.y as f64, area.size.width as f64, area.size.height as f64);
    let logical_h = height.unwrap_or_else(|| w.inner_size().map(|p| p.height as f64 / s).unwrap_or(240.0));
    let pw = (POPUP_WIDTH * s).min(ww);
    let ph = (logical_h * s).min(wh);
    // Панель задач слева — меню вправо от курсора, справа — влево; снизу или сверху — как поместится.
    let x = if ax < wx {
        wx
    } else if ax >= wx + ww {
        wx + ww - pw
    } else if ax + pw <= wx + ww {
        ax
    } else {
        ax - pw
    };
    let y = if ay > wy + wh / 2.0 { ay - ph } else { ay };
    let x = x.clamp(wx, (wx + ww - pw).max(wx));
    let y = y.clamp(wy, (wy + wh - ph).max(wy));
    // Сначала место (на мониторе с другим масштабом Windows пересчитает размер), потом размер.
    let _ = w.set_position(tauri::PhysicalPosition::new(x.round() as i32, y.round() as i32));
    let _ = w.set_size(tauri::PhysicalSize::new(pw.round() as u32, ph.round() as u32));
}

pub fn hide_popup(app: &AppHandle) {
    OPEN.store(false, Ordering::Release);
    if let Some(w) = app.get_webview_window("tray") {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
            *HIDDEN_AT.lock().unwrap() = Some(Instant::now());
        }
    }
    // Через минуту закрытое меню выгружается: в трее не держится лишний WebView2.
    let gen = POPUP_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        if POPUP_GEN.load(Ordering::Acquire) == gen && !OPEN.load(Ordering::Acquire) {
            if let Some(w) = app.get_webview_window("tray") {
                let _ = w.destroy();
            }
        }
    });
}

#[tauri::command(async)]
pub fn tray_view(app: AppHandle) -> View {
    let st = app.state::<Arc<App>>();
    view(&app, &st)
}

#[tauri::command]
pub fn tray_fit(window: tauri::WebviewWindow, height: f64) {
    if window.label() != "tray" || !(60.0..4000.0).contains(&height) {
        return;
    }
    place(&window, Some(height));
    if OPEN.load(Ordering::Acquire) && !window.is_visible().unwrap_or(false) {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[tauri::command]
pub fn tray_hide(app: AppHandle) {
    hide_popup(&app);
}

#[tauri::command]
pub fn tray_open_main(app: AppHandle) {
    hide_popup(&app);
    crate::show_window(&app);
}

#[tauri::command(async)]
pub fn tray_quit(app: AppHandle) {
    crate::quit(&app);
}

/// Привести значок и подсказку к текущему состоянию (только главный поток).
fn apply(app: &AppHandle, force: bool) {
    let Some(tray) = app.try_state::<Tray>() else { return };
    let st = app.state::<Arc<App>>();
    let v = view(app, &st);
    let mut last = tray.last.lock().unwrap();
    let old = if force { None } else { last.clone() };
    if old.as_ref() == Some(&v) {
        return;
    }
    if old.as_ref().is_none_or(|o| o.look != v.look || o.kind != v.kind) {
        if let (Some(base), Some(icon)) = (&tray.base, app.tray_by_id("main")) {
            let _ = icon.set_icon(Some(tray_icon(base, v.look, v.kind)));
        }
    }
    if old.as_ref().is_none_or(|o| o.tooltip != v.tooltip) {
        if let Some(icon) = app.tray_by_id("main") {
            let _ = icon.set_tooltip(Some(&v.tooltip));
        }
    }
    *last = Some(v);
}
