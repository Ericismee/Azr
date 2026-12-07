use crate::popup::Popup;
use crate::prefs;
use azr_core::mission::{grid, Rect};
use azr_platform::icons::{self, Bitmap};
use azr_platform::log;
use azr_platform::text::{measure, render, Style};
use azr_platform::wins::{enumerate, focus, snapshot, thumbnail, tracker};
use azr_ui::gfx::Gfx;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT,
    VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Color;
use windows::UI::Composition::{
    CompositionDrawingSurface, CompositionLinearGradientBrush, CompositionStretch,
    CompositionStrokeCap, Compositor, ShapeVisual, SpriteVisual,
};
use windows_numerics::{Vector2, Vector3};

const T_ANIM: usize = 1;
const T_SWITCH_WINDOWS: usize = 2;
const T_SWITCH_EXIT: usize = 3;
const SWITCH_EXIT: Duration = Duration::from_millis(145);
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_SWITCH_ICONS: u32 = WM_APP + 2;
const WM_ANIMATION_FRAME: u32 = WM_APP + 1;
const ANIMATION_TIME: Duration = Duration::from_millis(190);
const SWITCH_ENTRANCE: Duration = Duration::from_millis(195);
const READY: u8 = 0;
const POSTED: u8 = 1;
const STOPPED: u8 = 2;
static NEXT_FRAME_ID: AtomicUsize = AtomicUsize::new(1);

struct FramePump {
    id: usize,
    state: Arc<AtomicU8>,
}

impl FramePump {
    fn start(
        hwnd: HWND,
        start: Instant,
        refresh_hz: u32,
        duration: Duration,
    ) -> std::io::Result<Self> {
        let id = NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(AtomicU8::new(READY));
        let worker_state = state.clone();
        let target = hwnd.0 as isize;
        let period = Duration::from_secs_f64(1.0 / f64::from(refresh_hz.clamp(30, 360)));
        std::thread::Builder::new()
            .name("azr-overview-frames".into())
            .spawn(move || {
                let end = start + duration;
                let mut next = start + period;
                loop {
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                    if worker_state.load(Ordering::Acquire) == STOPPED {
                        break;
                    }
                    let enqueue = worker_state
                        .compare_exchange(READY, POSTED, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok();
                    if enqueue {
                        let sent = unsafe {
                            PostMessageW(
                                Some(HWND(target as *mut _)),
                                WM_ANIMATION_FRAME,
                                WPARAM(id),
                                LPARAM(0),
                            )
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                    let now = Instant::now();
                    if now >= end {
                        if enqueue {
                            break;
                        }
                        // The queued frame may have run just before the deadline.
                        // Retry at the next refresh so the last frame is always sent.
                        next = now + period;
                        continue;
                    }
                    // Advance the deadline without replaying frames missed by a busy UI thread.
                    while next <= now {
                        next += period;
                    }
                    next = next.min(end);
                }
            })?;
        Ok(Self { id, state })
    }
}

impl Drop for FramePump {
    fn drop(&mut self) {
        self.state.store(STOPPED, Ordering::Release);
    }
}

struct Tile {
    hwnd: isize,
    pid: u32,
    path: String,
    preview_size: (f32, f32),
    handle: Option<isize>,
    from: Rect,
    to: Rect,
    title: String,
    last_rect: Option<(i32, i32, i32, i32)>,
    switch_visual: Option<windows::UI::Composition::ContainerVisual>,
}

impl Tile {
    fn still_open(&self) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        let mut pid = 0;
        let visible = unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            pid != 0 && pid == self.pid && IsWindowVisible(hwnd).as_bool()
        };
        visible && !enumerate::cloaked(self.hwnd)
    }
}

impl Drop for Tile {
    fn drop(&mut self) {
        if let Some(handle) = self.handle {
            thumbnail::unregister(handle);
        }
    }
}

const CLOSE_DESIGN_WIDTH: f32 = 34.0;
const CLOSE_DESIGN_HEIGHT: f32 = 24.0;

struct CloseButton {
    hwnd: HWND,
    surface: azr_ui::host::Surface,
    plate: ShapeVisual,
    glow: ShapeVisual,
    glyph: ShapeVisual,
    rect: Cell<Option<Rect>>,
}

unsafe extern "system" fn close_button_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_MOUSELEAVE => {
            if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                let translated = if msg == WM_MOUSELEAVE {
                    lp
                } else {
                    let mut button = windows::Win32::Foundation::RECT::default();
                    let mut popup = windows::Win32::Foundation::RECT::default();
                    if GetWindowRect(hwnd, &mut button).is_err()
                        || GetWindowRect(owner, &mut popup).is_err()
                    {
                        return LRESULT(0);
                    }
                    let (x, y) = pointer_position(lp);
                    let x = x as i32 + button.left - popup.left;
                    let y = y as i32 + button.top - popup.top;
                    LPARAM(((y as isize & 0xffff) << 16) | (x as isize & 0xffff))
                };
                if msg == WM_MOUSEMOVE {
                    let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    });
                }
                if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP) {
                    return SendMessageW(owner, msg, Some(wp), Some(translated));
                }
                let _ = PostMessageW(Some(owner), msg, wp, translated);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

impl CloseButton {
    fn gradient(
        comp: &Compositor,
        top: [u8; 4],
        bottom: [u8; 4],
    ) -> windows_core::Result<CompositionLinearGradientBrush> {
        let brush = comp.CreateLinearGradientBrush()?;
        brush.SetStartPoint(Vector2 { X: 0.18, Y: 0.0 })?;
        brush.SetEndPoint(Vector2 { X: 0.83, Y: 1.0 })?;
        let stops = brush.ColorStops()?;
        for (offset, [a, r, g, b]) in [(0.0, top), (1.0, bottom)] {
            stops.Append(&comp.CreateColorGradientStopWithOffsetAndColor(
                offset,
                Color {
                    A: a,
                    R: r,
                    G: g,
                    B: b,
                },
            )?)?;
        }
        Ok(brush)
    }

    fn new(comp: &Compositor, owner: HWND) -> windows_core::Result<Self> {
        let size = Vector2 {
            X: CLOSE_DESIGN_WIDTH,
            Y: CLOSE_DESIGN_HEIGHT,
        };
        let frame = comp.CreateRoundedRectangleGeometry()?;
        frame.SetOffset(Vector2 { X: 0.75, Y: 0.75 })?;
        frame.SetSize(Vector2 {
            X: size.X - 1.5,
            Y: size.Y - 1.5,
        })?;
        frame.SetCornerRadius(Vector2 { X: 11.25, Y: 11.25 })?;

        let plate = comp.CreateShapeVisual()?;
        let base = comp.CreateSpriteShapeWithGeometry(&frame)?;
        base.SetFillBrush(&Self::gradient(
            comp,
            [154, 67, 82, 101],
            [196, 18, 28, 41],
        )?)?;
        plate.Shapes()?.Append(&base)?;

        let glow = comp.CreateShapeVisual()?;
        let sheen = comp.CreateSpriteShapeWithGeometry(&frame)?;
        sheen.SetFillBrush(&Self::gradient(
            comp,
            [121, 148, 202, 236],
            [17, 68, 123, 171],
        )?)?;
        sheen.SetStrokeBrush(&Self::gradient(
            comp,
            [218, 241, 251, 255],
            [140, 119, 185, 229],
        )?)?;
        sheen.SetStrokeThickness(1.1)?;
        glow.Shapes()?.Append(&sheen)?;
        glow.SetOpacity(0.0)?;

        let glyph = comp.CreateShapeVisual()?;
        let ink = comp.CreateColorBrushWithColor(Color {
            A: 255,
            R: 255,
            G: 255,
            B: 255,
        })?;
        for (start, end) in [(8.4, 15.6), (15.6, 8.4)] {
            let line = comp.CreateLineGeometry()?;
            line.SetStart(Vector2 { X: 13.4, Y: start })?;
            line.SetEnd(Vector2 { X: 20.6, Y: end })?;
            let stroke = comp.CreateSpriteShapeWithGeometry(&line)?;
            stroke.SetStrokeBrush(&ink)?;
            stroke.SetStrokeThickness(1.85)?;
            stroke.SetStrokeStartCap(CompositionStrokeCap::Round)?;
            stroke.SetStrokeEndCap(CompositionStrokeCap::Round)?;
            glyph.Shapes()?.Append(&stroke)?;
        }

        let class = w!("AzrMissionClose");
        let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(close_button_proc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                Some(instance),
                None,
            )?
        };
        let result = (|| {
            let surface = azr_ui::host::attach(comp, hwnd, (1.0, 1.0))?;
            let children = surface.root.Children()?;
            for visual in [&plate, &glow, &glyph] {
                visual.SetSize(size)?;
                children.InsertAtTop(visual)?;
            }
            Ok(Self {
                hwnd,
                surface,
                plate,
                glow,
                glyph,
                rect: Cell::new(None),
            })
        })();
        if result.is_err() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        result
    }

    fn show(
        &self,
        comp: &Compositor,
        origin: (i32, i32),
        rect: Rect,
        hovered: bool,
        animate: bool,
    ) {
        let opacity = if hovered { 1.0 } else { 0.0 };
        if animate {
            let from = self.glow.Opacity().unwrap_or(1.0 - opacity);
            let _ = crate::motion::scalar(comp, &self.glow, "Opacity", from, opacity, 120);
        } else {
            let _ = self.glow.SetOpacity(opacity);
        }
        if self.rect.replace(Some(rect)) == Some(rect) {
            return;
        }
        let size = Vector2 {
            X: rect.w.max(1.0),
            Y: rect.h.max(1.0),
        };
        let scale = (size.X / CLOSE_DESIGN_WIDTH).min(size.Y / CLOSE_DESIGN_HEIGHT);
        let offset = Vector3 {
            X: (size.X - CLOSE_DESIGN_WIDTH * scale) * 0.5,
            Y: (size.Y - CLOSE_DESIGN_HEIGHT * scale) * 0.5,
            Z: 0.0,
        };
        let _ = self.surface.root.SetSize(size);
        for visual in [&self.plate, &self.glow, &self.glyph] {
            let _ = visual.SetScale(Vector3 {
                X: scale,
                Y: scale,
                Z: 1.0,
            });
            let _ = visual.SetOffset(offset);
        }
        unsafe {
            // Let Composition antialias the rounded geometry. A native
            // window region would clip the translucent edge to whole pixels.
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                origin.0 + rect.x.round() as i32,
                origin.1 + rect.y.round() as i32,
                size.X as i32,
                size.Y as i32,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    fn hide(&self) {
        self.rect.set(None);
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for CloseButton {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[derive(Default)]
struct DesktopThumbnails(Vec<(isize, Rect)>);

impl Drop for DesktopThumbnails {
    fn drop(&mut self) {
        for (handle, _) in self.0.drain(..) {
            thumbnail::unregister(handle);
        }
    }
}

struct Mc {
    popup: Popup,
    gfx: Gfx,
    comp: Compositor,
    dpi: f32,
    tiles: Vec<Tile>,
    t0: Instant,
    refresh_hz: u32,
    intervals: Option<Vec<f32>>,
    last_tick: Option<Instant>,
    frames: Option<FramePump>,
    done: bool,
    hover: Option<usize>,
    pointer_tile: Option<usize>,
    switch_control_scale: f32,
    tracking_pointer: bool,
    close_button: Option<CloseButton>,
    close_hot: bool,
    close_pressed: Option<isize>,
    switch_selection: Option<usize>,
    switch_only: bool,
    switch_light: bool,
    switch_animations: bool,
    icon_worker: Option<icons::Worker>,
    highlight: SpriteVisual,
    desks: Vec<(Rect, usize)>,
    desktop_thumbnails: DesktopThumbnails,
    exit_from: f32,
    plus: Option<Rect>,
    cur_desk: usize,
    text_cache: HashMap<String, (CompositionDrawingSurface, i32, i32)>,
}

struct Ctl {
    comp: Compositor,
}

thread_local! {
    static MC: RefCell<Option<Box<Mc>>> = const { RefCell::new(None) };
    static EXITING_SWITCH: RefCell<Option<Box<Mc>>> = const { RefCell::new(None) };
    static PENDING_DESKTOP: std::cell::Cell<Option<Result<i32, ()>>> = const { std::cell::Cell::new(None) };
    static CTL: RefCell<Option<Ctl>> = const { RefCell::new(None) };
}

fn with_mc<R>(f: impl FnOnce(&mut Mc) -> R) -> Option<R> {
    MC.with(|c| {
        c.try_borrow_mut()
            .ok()
            .and_then(|mut b| b.as_mut().map(|b| f(b)))
    })
}

fn recolor(b: &Bitmap, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = b.bgra.clone();
    for px in out.chunks_exact_mut(4) {
        let a = px[3] as u32;
        px[0] = (rgb[2] as u32 * a / 255) as u8;
        px[1] = (rgb[1] as u32 * a / 255) as u8;
        px[2] = (rgb[0] as u32 * a / 255) as u8;
    }
    out
}

pub fn init(comp: &Compositor) -> windows_core::Result<()> {
    unsafe {
        let hi: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("AzrMissionCtl");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(ctl_proc),
            hInstance: hi,
            lpszClassName: class,
            ..Default::default()
        });
        let _hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Azr-mc-ctl"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hi),
            None,
        )?;
        CTL.with(|c| *c.borrow_mut() = Some(Ctl { comp: comp.clone() }));
    }
    Ok(())
}

pub fn toggle() {
    if MC.with(|c| c.borrow().is_some()) {
        close();
    } else {
        show();
    }
}

pub fn show() {
    show_mode(false);
}

fn show_mode(switch_only: bool) {
    finish_switch_exit();
    if !switch_only && crate::fullscreen::on_selected() {
        return;
    }
    if MC.with(|c| c.borrow().is_some()) {
        return;
    }
    let comp = CTL.with(|c| c.borrow().as_ref().map(|c| c.comp.clone()));
    let Some(comp) = comp else { return };
    match create(&comp, switch_only) {
        Ok(Some(m)) => {
            MC.with(|c| *c.borrow_mut() = Some(m));
            with_mc(|m| {
                m.t0 = Instant::now();
                if m.switch_only {
                    m.done = true;
                    m.draw_desktops();
                    m.draw_switch_entrance(if m.switch_animations { 0.0 } else { 1.0 });
                    m.draw_switch_tiles();
                    m.queue_switch_icons();
                    unsafe {
                        SetTimer(Some(m.popup.hwnd), T_SWITCH_WINDOWS, 250, None);
                    }
                    m.popup.show_active();
                    crate::topmost::request_raise();
                    if m.switch_animations {
                        m.t0 = Instant::now();
                        match FramePump::start(m.popup.hwnd, m.t0, m.refresh_hz, SWITCH_ENTRANCE) {
                            Ok(frames) => m.frames = Some(frames),
                            Err(_) => m.draw_switch_entrance(1.0),
                        }
                    }
                    return;
                }
                m.step();
                m.popup.show_active();
                crate::topmost::request_raise();
                match FramePump::start(m.popup.hwnd, m.t0, m.refresh_hz, ANIMATION_TIME) {
                    Ok(frames) => m.frames = Some(frames),
                    Err(_) => unsafe {
                        if SetTimer(Some(m.popup.hwnd), T_ANIM, 16, None) == 0 {
                            m.t0 = Instant::now() - ANIMATION_TIME;
                            m.step();
                        }
                    },
                }
            });
        }
        Ok(None) => log::line("mission", "tidak ada jendela untuk ditampilkan"),
        Err(e) => log::line("mission", &format!("gagal: {e}")),
    }
}

pub fn step_switch(reverse: bool) {
    let active = focus::foreground();
    if with_mc(|m| !m.switch_only).unwrap_or(false) {
        close();
    }
    show_mode(true);
    with_mc(|m| {
        let windows: Vec<_> = m
            .tiles
            .iter()
            .map(|tile| (tile.hwnd, tile.still_open()))
            .collect();
        let Some(selected) = next_live_selection(&windows, m.switch_selection, active, reverse)
        else {
            return;
        };
        m.switch_selection = Some(selected);
        m.set_hover(Some(selected));
    });
}

pub fn accept_alt_tab() {
    if let Some(action) = PENDING_DESKTOP.with(|slot| slot.take()) {
        desktop_action(action);
        return;
    }
    if with_mc(|m| m.switch_only).unwrap_or(false) {
        commit_switch();
    }
}

pub fn cancel_alt_tab() {
    PENDING_DESKTOP.with(|slot| slot.set(None));
    if with_mc(|m| m.switch_only).unwrap_or(false) {
        dismiss_switch();
    }
}

pub fn commit_switch() {
    let target = with_mc(|m| {
        m.switch_selection
            .or(m.hover)
            .and_then(|i| m.tiles.get(i))
            .filter(|tile| tile.still_open())
            .map(|tile| tile.hwnd)
    })
    .flatten();
    if let Some(hwnd) = target {
        let activated = if focus::is_minimized(hwnd) {
            unsafe {
                let _ = ShowWindowAsync(HWND(hwnd as *mut _), SW_RESTORE);
            }
            dismiss_switch();
            focus::force_foreground(hwnd)
        } else {
            let switched = unsafe { SetForegroundWindow(HWND(hwnd as *mut _)).as_bool() };
            dismiss_switch();
            switched || focus::force_foreground(hwnd)
        };
        if std::env::var_os("AZR_UI_TIMINGS").is_some() {
            log::line(
                "overview",
                &format!("switch target={hwnd} activated={activated}"),
            );
        }
    } else {
        dismiss_switch();
    }
}

fn next_live_selection(
    windows: &[(isize, bool)],
    current: Option<usize>,
    active: isize,
    reverse: bool,
) -> Option<usize> {
    let live: Vec<usize> = windows
        .iter()
        .enumerate()
        .filter_map(|(i, (_, alive))| alive.then_some(i))
        .collect();
    if live.is_empty() {
        return None;
    }
    let anchor = current.or_else(|| live.iter().copied().find(|&i| windows[i].0 == active));
    if let Some(position) = anchor.and_then(|index| live.iter().position(|&i| i == index)) {
        let next = if reverse {
            (position + live.len() - 1) % live.len()
        } else {
            (position + 1) % live.len()
        };
        return Some(live[next]);
    }
    if reverse {
        live.last().copied()
    } else {
        live.first().copied()
    }
}

pub fn close_for_fullscreen() {
    if with_mc(|m| !m.switch_only && crate::fullscreen::on_window(m.popup.hwnd)).unwrap_or(false) {
        close();
    }
}

pub fn close() {
    let m = MC.with(|c| c.borrow_mut().take());
    if let Some(m) = m {
        let h = m.popup.hwnd;
        let was_switcher = m.switch_only;
        drop(m);
        unsafe {
            let _ = DestroyWindow(h);
        }
        if !was_switcher {
            azr_platform::sys::trim_later(5000);
        }
    }
}

fn finish_switch_exit() {
    let previous = EXITING_SWITCH.with(|slot| slot.borrow_mut().take());
    if let Some(previous) = previous {
        let hwnd = previous.popup.hwnd;
        drop(previous);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn dismiss_switch() {
    if !with_mc(|m| m.switch_animations).unwrap_or(false) {
        close();
        return;
    }
    finish_switch_exit();
    if let Some(mut current) = MC.with(|slot| slot.borrow_mut().take()) {
        current.close_button = None;
        current.exit_from = if current.frames.take().is_some() {
            (current.t0.elapsed().as_secs_f32() / SWITCH_ENTRANCE.as_secs_f32()).min(1.0)
        } else {
            1.0
        };
        let hwnd = current.popup.hwnd;
        current.t0 = Instant::now();
        unsafe {
            let _ = KillTimer(Some(hwnd), T_SWITCH_WINDOWS);
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(hwnd, false);
            if SetTimer(Some(hwnd), T_SWITCH_EXIT, 10, None) != 0 {
                EXITING_SWITCH.with(|slot| *slot.borrow_mut() = Some(current));
                return;
            }
            drop(current);
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn switch_strip((w, h): (i32, i32), dpi: f32) -> Rect {
    let width = (w as f32 * 0.92).min(870.0 * dpi);
    Rect {
        x: (w as f32 - width) / 2.0,
        y: (12.0 * dpi).min(h as f32 * 0.03),
        w: width,
        h: (112.0 * dpi).min(h as f32 * 0.23),
    }
}

fn switch_close_rect(preview: Rect, dpi: f32) -> Rect {
    let limit = preview.w.min(preview.h);
    let inset = (7.0 * dpi).min(limit * 0.12);
    let available = (limit - 2.0 * inset).max(1.0);
    let width = (CLOSE_DESIGN_WIDTH * dpi).min(available).floor().max(1.0);
    let height = (width * CLOSE_DESIGN_HEIGHT / CLOSE_DESIGN_WIDTH)
        .round()
        .max(1.0);
    Rect {
        x: (preview.x + preview.w - width - inset).floor(),
        y: (preview.y + inset).ceil(),
        w: width,
        h: height,
    }
}

fn contains(rect: Rect, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h
}

fn switch_controls_scale(count: usize, height: i32, dpi: f32) -> f32 {
    // Leave room for actual previews when a small display has many windows.
    dpi.min(height as f32 / (72.0 * (count.max(1) as f32).sqrt()))
}

fn preview_rows(sizes: &[(f32, f32)], area: Rect, gap: f32) -> Vec<Rect> {
    let count = sizes.len();
    let mut best = (0.0, Vec::new());
    for per_row in 1..=count {
        let rows = sizes.chunks(per_row);
        let height_budget = area.h - gap * (rows.len() - 1) as f32;
        if height_budget <= 0.0 {
            continue;
        }
        let mut row_scales = Vec::with_capacity(rows.len());
        let mut heights = Vec::with_capacity(rows.len());
        for row in rows.clone() {
            let width = row.iter().map(|size| size.0).sum::<f32>();
            let height = row.iter().map(|size| size.1).fold(1.0, f32::max);
            let available = area.w - gap * (row.len() - 1) as f32;
            if available <= 0.0 {
                row_scales.clear();
                break;
            }
            let scale = (available / width).min(1.0);
            row_scales.push(scale);
            heights.push(height * scale);
        }
        if row_scales.is_empty() {
            continue;
        }
        let height_sum = heights.iter().sum::<f32>();
        let shrink = (height_budget / height_sum).min(1.0);
        let score = rows
            .clone()
            .zip(&row_scales)
            .map(|(row, scale)| {
                row.iter().map(|size| (size.0 * size.1).sqrt()).sum::<f32>() * scale * shrink
            })
            .sum::<f32>();
        if score <= best.0 {
            continue;
        }
        let mut y = area.y + (height_budget - height_sum * shrink) / 2.0;
        let mut rects = Vec::with_capacity(count);
        for ((row, scale), height) in rows.zip(row_scales).zip(heights) {
            let scale = scale * shrink;
            let height = height * shrink;
            let width =
                row.iter().map(|size| size.0 * scale).sum::<f32>() + gap * (row.len() - 1) as f32;
            let mut x = area.x + (area.w - width) / 2.0;
            for &(w, h) in row {
                let (w, h) = (w * scale, h * scale);
                rects.push(Rect {
                    x,
                    y: y + (height - h) / 2.0,
                    w,
                    h,
                });
                x += w + gap;
            }
            y += height + gap;
        }
        best = (score, rects);
    }
    best.1
}

fn switch_grid(tiles: &[Tile], (width, height): (i32, i32), dpi: f32) -> Vec<Rect> {
    let strip = switch_strip((width, height), dpi);
    let d = switch_controls_scale(tiles.len(), height, dpi);
    let (w, h) = (width as f32, height as f32);
    let margin = (28.0 * d).min(w * 0.08);
    let top = strip.y + strip.h + 18.0 * d;
    let gap = (22.0 * d).min(w.min(h) / (tiles.len().max(1) as f32).sqrt() * 0.4);
    let sizes: Vec<_> = tiles.iter().map(|tile| tile.preview_size).collect();
    preview_rows(
        &sizes,
        Rect {
            x: margin,
            y: top,
            w: w - 2.0 * margin,
            h: (h - top - margin.max(h * 0.06)).max(1.0),
        },
        gap,
    )
}

fn desktop_miniature(source: Rect, (w, h): (i32, i32), mini: Rect, dpi: f32) -> Option<Rect> {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    let left = source.x.clamp(0.0, w);
    let top = source.y.clamp(0.0, h);
    let right = (source.x + source.w).clamp(0.0, w);
    let bottom = (source.y + source.h).clamp(0.0, h);
    let pad = (3.0 * dpi).min(mini.w.min(mini.h) * 0.18);
    let sx = (mini.w - 2.0 * pad) / w;
    let sy = (mini.h - 2.0 * pad) / h;
    let rect = Rect {
        x: mini.x + pad + left * sx,
        y: mini.y + pad + top * sy,
        w: (right - left) * sx,
        h: (bottom - top) * sy,
    };
    (rect.w >= 2.0 && rect.h >= 2.0).then_some(rect)
}

fn switch_glass_colors(light: bool, dock_alpha: u8) -> ([u8; 4], [u8; 4], [u8; 4]) {
    let alpha = (dock_alpha / 3 + 10).clamp(32, 70);
    if light {
        (
            [alpha + 10, 226, 240, 255],
            [180, 255, 255, 255],
            [255, 217, 231, 248],
        )
    } else {
        ([alpha, 36, 50, 73], [150, 214, 235, 255], [255, 32, 47, 68])
    }
}

fn create(comp: &Compositor, switch_only: bool) -> windows_core::Result<Option<Box<Mc>>> {
    let display = if switch_only {
        crate::display::for_pointer(focus::foreground())
    } else {
        crate::display::selected()
    };
    let screen = display.size();
    let (ox, oy) = display.origin();
    let mut wins = enumerate::list(std::process::id());
    if switch_only && wins.is_empty() {
        return Ok(None);
    }
    wins.sort_by_key(|w| std::cmp::Reverse(tracker::recent(w.hwnd)));
    let dpi = display.dpi();
    let (panel_w, panel_h) = screen;
    let mut look = prefs::look(prefs::Role::Dark);
    let switch_light = switch_only && !prefs::look(prefs::Role::Themed).dark;
    let switch_animations = switch_only && client_animations();
    let radius = if switch_only { 19.0 * dpi } else { 0.0 };
    if switch_only {
        let glass = prefs::look(prefs::Role::Dock);
        let refraction = prefs::get().refraction;
        look.blur_sigma = (glass.blur_sigma * 0.42).clamp(3.0, 8.0);
        look.saturation = 1.32;
        let (tint, rim, solid) = switch_glass_colors(switch_light, glass.tint[0]);
        look.tint = tint;
        look.rim = rim;
        look.solid = solid;
        look.liquify = refraction;
        look.highlight = if refraction { 0.52 } else { 0.26 };
    } else {
        look.blur_sigma = look.blur_sigma.clamp(12.0, 20.0);
        look.tint = [72, 16, 20, 30];
    }
    let base = azr_ui::glass::GlassParams::dark((10.0, 10.0), radius);
    let mut popup = Popup::new_with(
        comp,
        w!("AzrMission"),
        Some(mc_proc),
        WINDOW_EX_STYLE(0),
        prefs::apply(base, &look),
        true,
    )?;
    popup.set_rect(ox, oy, panel_w, panel_h)?;
    if switch_only {
        let strip = switch_strip(screen, dpi);
        popup.panel.set_rect(strip.x, strip.y, strip.w, strip.h)?;
    }
    if !azr_platform::sys::conditions().transparency {
        popup.panel.set_tier(azr_ui::glass::Tier::Solid)?;
    }
    let dst = popup.hwnd.0 as isize;

    let mut tiles = Vec::new();
    let mut sizes = Vec::new();
    for w in &wins {
        let handle = if !switch_only && focus::is_minimized(w.hwnd) {
            None
        } else {
            thumbnail::register(dst, w.hwnd)
        };
        let size = handle
            .and_then(thumbnail::source_size)
            .filter(|&(w, h)| w > 0 && h > 0);
        let (sw, sh) = size.unwrap_or((480, 300));
        let (fx, fy, fw, fh) = if size.is_some() {
            snapshot::frame_rect(w.hwnd).unwrap_or((ox, oy, sw, sh))
        } else {
            (ox, oy, sw, sh)
        };
        let (preview_w, preview_h) = (sw as f32, sh as f32);
        let factor = if switch_only {
            let longest = preview_w.max(preview_h);
            (960.0 * dpi / longest)
                .min(1.0)
                .sqrt()
                .max((140.0 * dpi / longest).min(1.35))
        } else {
            1.0
        };
        let preview_size = (preview_w * factor, preview_h * factor);
        sizes.push(preview_size);
        let title = if switch_only || w.name.is_empty() {
            w.title.clone()
        } else {
            w.name.clone()
        };
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(HWND(w.hwnd as *mut _), Some(&mut pid));
        }
        tiles.push(Tile {
            hwnd: w.hwnd,
            pid,
            path: w.path.clone(),
            preview_size,
            handle: handle.filter(|handle| {
                if size.is_none() {
                    thumbnail::unregister(*handle);
                }
                size.is_some()
            }),
            from: Rect {
                x: (fx - ox) as f32,
                y: (fy - oy) as f32,
                w: fw as f32,
                h: fh as f32,
            },
            to: Rect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            },
            title,
            last_rect: None,
            switch_visual: None,
        });
    }
    if switch_only {
        // Each row is constructed in this order, so Tab follows the visible layout.
        let band_height = (screen.1 as f32 / 3.0).max(1.0);
        tiles.sort_by_key(|tile| {
            let r = tile.from;
            let x = (r.x + r.w / 2.0).clamp(0.0, screen.0 as f32);
            let y = (r.y + r.h / 2.0).clamp(0.0, screen.1 as f32);
            ((y / band_height) as i32, x as i32, y as i32)
        });
    }
    let g = if switch_only {
        switch_grid(&tiles, (panel_w, panel_h), dpi)
    } else {
        let margin = (60.0 * dpi).min(screen.0 as f32 / 8.0);
        let top = 124.0 * dpi;
        let area = Rect {
            x: margin,
            y: top,
            w: screen.0 as f32 - 2.0 * margin,
            h: (screen.1 as f32 - top - 50.0 * dpi).max(1.0),
        };
        grid(&sizes, area, 24.0 * dpi, 34.0 * dpi)
    };
    for (t, r) in tiles.iter_mut().zip(g) {
        t.to = r;
    }
    let highlight = comp.CreateSpriteVisual()?;
    highlight.SetOpacity(0.0)?;
    popup.content.Children()?.InsertAtTop(&highlight)?;
    let gfx = Gfx::shared(comp)?;
    Ok(Some(Box::new(Mc {
        popup,
        gfx,
        comp: comp.clone(),
        dpi,
        tiles,
        t0: Instant::now(),
        refresh_hz: display.refresh_hz(),
        intervals: std::env::var_os("AZR_FRAME_LOG").map(|_| Vec::with_capacity(24)),
        last_tick: None,
        frames: None,
        done: false,
        hover: None,
        pointer_tile: None,
        switch_control_scale: switch_controls_scale(wins.len(), panel_h, dpi),
        tracking_pointer: false,
        close_button: None,
        close_hot: false,
        close_pressed: None,
        switch_selection: None,
        switch_only,
        switch_light,
        switch_animations,
        icon_worker: None,
        highlight,
        desks: vec![],
        desktop_thumbnails: DesktopThumbnails::default(),
        exit_from: 1.0,
        plus: None,
        cur_desk: 0,
        text_cache: HashMap::new(),
    })))
}

fn client_animations() -> bool {
    let mut enabled = windows::core::BOOL(1);
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut windows::core::BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    enabled.as_bool()
}

fn switch_entrance(progress: f32, size: (i32, i32), dpi: f32) -> (f32, Vector3, f32) {
    let remaining = (1.0 - progress.clamp(0.0, 1.0)).powi(3);
    let scale = 1.0 - 0.032 * remaining;
    let offset = Vector3 {
        X: size.0 as f32 * (1.0 - scale) / 2.0,
        Y: size.1 as f32 * (1.0 - scale) / 2.0 + 12.0 * dpi * remaining,
        Z: 0.0,
    };
    (scale, offset, 1.0 - 0.76 * remaining)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

impl Mc {
    fn step(&mut self) {
        if self.switch_only {
            let progress =
                (self.t0.elapsed().as_secs_f32() / SWITCH_ENTRANCE.as_secs_f32()).min(1.0);
            self.draw_switch_entrance(progress);
            if progress >= 1.0 {
                self.frames = None;
            }
            return;
        }
        let t = (self.t0.elapsed().as_secs_f32() / ANIMATION_TIME.as_secs_f32()).clamp(0.0, 1.0);
        let e = 1.0 - (1.0 - t).powi(3);
        if let Some(intervals) = self.intervals.as_mut() {
            let now = Instant::now();
            if let Some(last) = self.last_tick.replace(now) {
                intervals.push((now - last).as_secs_f32() * 1000.0);
            }
        }
        for tile in &mut self.tiles {
            let (f, to) = (tile.from, tile.to);
            let r = (
                lerp(f.x, to.x, e).round() as i32,
                lerp(f.y, to.y, e).round() as i32,
                (lerp(f.x, to.x, e) + lerp(f.w, to.w, e)).round() as i32,
                (lerp(f.y, to.y, e) + lerp(f.h, to.h, e)).round() as i32,
            );
            if tile.last_rect != Some(r) {
                if let Some(handle) = tile.handle {
                    thumbnail::place(handle, r, 255);
                }
                tile.last_rect = Some(r);
            }
        }
        if t >= 1.0 && !self.done {
            self.done = true;
            self.frames = None;
            unsafe {
                let _ = KillTimer(Some(self.popup.hwnd), T_ANIM);
            }
            if let Some(mut samples) = self.intervals.take().filter(|values| !values.is_empty()) {
                samples.sort_by(f32::total_cmp);
                let median = samples[samples.len() / 2];
                let max = samples[samples.len() - 1];
                log::line(
                    "overview",
                    &format!(
                        "refresh_hz={} samples={} median_ms={median:.1} max_ms={max:.1}",
                        self.refresh_hz,
                        samples.len()
                    ),
                );
            }
            self.draw_desktops();
            self.draw_window_labels();
            let active = self.hover.take();
            self.set_hover(active);
        }
    }

    fn draw_switch_tiles(&mut self) {
        let d = self.controls_scale();
        for index in 0..self.tiles.len() {
            let r = self.tiles[index].to;
            let pad = 2.0 * d;
            let frame = Rect {
                x: r.x - pad,
                y: r.y - pad,
                w: r.w + 2.0 * pad,
                h: r.h + 2.0 * pad,
            };
            // DWM can temporarily stop painting a source. Keep the recess dark
            // so a missing frame cannot become a large white rectangle.
            let recess = self.card(
                r,
                7.0 * d,
                Color {
                    A: 228,
                    R: 20,
                    G: 28,
                    B: 44,
                },
            );
            let draw_border =
                || -> windows_core::Result<windows::UI::Composition::ContainerVisual> {
                    let shape = self.comp.CreateRoundedRectangleGeometry()?;
                    shape.SetSize(Vector2 {
                        X: frame.w,
                        Y: frame.h,
                    })?;
                    shape.SetCornerRadius(Vector2 {
                        X: 8.0 * d,
                        Y: 8.0 * d,
                    })?;
                    let border = self.comp.CreateSpriteShapeWithGeometry(&shape)?;
                    border.SetStrokeThickness((1.3 * d).max(1.0))?;
                    border.SetStrokeBrush(&self.comp.CreateColorBrushWithColor(Color {
                        A: 183,
                        R: 201,
                        G: 220,
                        B: 246,
                    })?)?;
                    let visual = self.comp.CreateShapeVisual()?;
                    visual.SetSize(Vector2 {
                        X: frame.w,
                        Y: frame.h,
                    })?;
                    visual.SetOffset(Vector3 {
                        X: frame.x,
                        Y: frame.y,
                        Z: 0.0,
                    })?;
                    visual.Shapes()?.Append(&border)?;
                    let group = self.comp.CreateContainerVisual()?;
                    let children = self.popup.content.Children()?;
                    if let Some(recess) = &recess {
                        children.Remove(recess)?;
                        group.Children()?.InsertAtTop(recess)?;
                    }
                    group.Children()?.InsertAtTop(&visual)?;
                    children.InsertAtTop(&group)?;
                    Ok(group)
                };
            self.tiles[index].switch_visual = draw_border().ok();
        }
    }

    fn draw_window_labels(&mut self) {
        let dpi = self.dpi;
        for i in 0..self.tiles.len() {
            let tile = &self.tiles[i];
            let r = tile.to;
            let title = tile.title.clone();
            let missing = tile.handle.is_none();
            self.card(
                Rect {
                    x: r.x - 5.0 * dpi,
                    y: r.y - 5.0 * dpi,
                    w: r.w + 10.0 * dpi,
                    h: r.h + 34.0 * dpi,
                },
                13.0 * dpi,
                Color {
                    A: if self.switch_light {
                        92
                    } else if self.switch_only {
                        64
                    } else {
                        76
                    },
                    R: if self.switch_light { 241 } else { 145 },
                    G: if self.switch_light { 248 } else { 169 },
                    B: if self.switch_light { 255 } else { 204 },
                },
            );
            if missing && !self.switch_only {
                let _ = self.put_text(
                    prefs::tr("Preview unavailable"),
                    (12.0 * dpi) as i32,
                    500,
                    r.x,
                    r.y + r.h / 2.0,
                    r.w,
                    0.75,
                );
            }
            if self.switch_only {
                self.card(
                    Rect {
                        x: r.x,
                        y: r.y + r.h + 4.0 * dpi,
                        w: r.w,
                        h: 22.0 * dpi,
                    },
                    7.0 * dpi,
                    if self.switch_light {
                        Color {
                            A: 235,
                            R: 241,
                            G: 248,
                            B: 255,
                        }
                    } else {
                        Color {
                            A: 221,
                            R: 25,
                            G: 38,
                            B: 58,
                        }
                    },
                );
            }
            let _ = self.put_text(
                &title,
                (12.0 * dpi) as i32,
                600,
                r.x,
                r.y + r.h + 7.0 * dpi,
                r.w,
                0.95,
            );
        }
    }

    fn draw_switch_entrance(&self, progress: f32) {
        self.draw_switch_frame(progress, 1.0);
    }

    fn draw_switch_frame(&self, progress: f32, fade: f32) {
        let size = (self.popup.rect.2, self.popup.rect.3);
        let (scale, offset, opacity) = switch_entrance(progress, size, self.dpi);
        let root = self.popup.root();
        let _ = root.SetScale(Vector3 {
            X: scale,
            Y: scale,
            Z: 1.0,
        });
        let _ = root.SetOffset(offset);
        let opacity = opacity * fade;
        let _ = root.SetOpacity(opacity);
        let opacity = (opacity * 255.0).round() as u8;
        for (handle, r) in self
            .tiles
            .iter()
            .filter_map(|tile| Some((tile.handle?, tile.to)))
            .chain(self.desktop_thumbnails.0.iter().copied())
        {
            thumbnail::place(
                handle,
                (
                    (r.x * scale + offset.X).round() as i32,
                    (r.y * scale + offset.Y).round() as i32,
                    ((r.x + r.w) * scale + offset.X).round() as i32,
                    ((r.y + r.h) * scale + offset.Y).round() as i32,
                ),
                opacity,
            );
        }
    }

    fn prune_switch_windows(&mut self) -> bool {
        if self.tiles.iter().all(Tile::still_open) {
            return false;
        }
        let target = self
            .switch_selection
            .and_then(|i| self.tiles.get(i))
            .map(|tile| tile.hwnd);
        // Keep live DWM destinations fixed for this session. Moving them while a
        // source disappears can leave the composition frames and DWM out of sync.
        let children = self.popup.content.Children().ok();
        self.tiles.retain(|tile| {
            if tile.still_open() {
                return true;
            }
            if let (Some(children), Some(visual)) = (&children, &tile.switch_visual) {
                let _ = children.Remove(visual);
            }
            false
        });
        if self.tiles.is_empty() {
            return true;
        }
        let next = target
            .and_then(|hwnd| self.tiles.iter().position(|tile| tile.hwnd == hwnd))
            .or(Some(0));
        self.switch_selection = next;
        self.hover = None;
        self.set_pointer_tile(None, 0.0, 0.0);
        self.set_hover(next);
        false
    }

    fn queue_switch_icons(&mut self) {
        if self.tiles.iter().all(|tile| tile.handle.is_some()) {
            self.icon_worker = None;
            return;
        }
        let hwnd = self.popup.hwnd.0 as isize;
        let size = (48.0 * self.dpi).round() as i32;
        let worker = icons::spawn_worker(size, move || unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut _)),
                WM_SWITCH_ICONS,
                WPARAM(0),
                LPARAM(0),
            );
        });
        let mut seen = HashSet::new();
        for tile in self.tiles.iter().filter(|tile| tile.handle.is_none()) {
            if seen.insert(&tile.path) {
                let _ = worker.requests.send(tile.path.clone());
            }
        }
        self.icon_worker = Some(worker);
    }

    fn receive_switch_icons(&self) {
        let Some(worker) = &self.icon_worker else {
            return;
        };
        for (path, bitmap) in worker.results.try_iter() {
            let Some(bmp) = bitmap else {
                continue;
            };
            let draw = || -> windows_core::Result<()> {
                let surface = self.gfx.surface_from_bgra(bmp.w, bmp.h, &bmp.bgra)?;
                let brush = self.comp.CreateSurfaceBrushWithSurface(&surface)?;
                brush.SetStretch(CompositionStretch::Uniform)?;
                let children = self.popup.content.Children()?;
                for tile in self
                    .tiles
                    .iter()
                    .filter(|tile| tile.path == path && tile.handle.is_none())
                {
                    let r = tile.to;
                    let size = (48.0 * self.dpi).min(r.h * 0.8).min(r.w * 0.8);
                    let icon = self.comp.CreateSpriteVisual()?;
                    icon.SetBrush(&brush)?;
                    icon.SetSize(Vector2 { X: size, Y: size })?;
                    icon.SetOffset(Vector3 {
                        X: (r.x + (r.w - size) / 2.0).round(),
                        Y: (r.y + (r.h - size) / 2.0).round(),
                        Z: 0.0,
                    })?;
                    if let Some(group) = &tile.switch_visual {
                        group.Children()?.InsertAtTop(&icon)?;
                    } else {
                        children.InsertAtTop(&icon)?;
                    }
                }
                Ok(())
            };
            let _ = draw();
        }
    }

    fn put_text(
        &mut self,
        text: &str,
        px: i32,
        weight: i32,
        x: f32,
        y: f32,
        maxw: f32,
        op: f32,
    ) -> Option<SpriteVisual> {
        let key = format!("{px}|{weight}|{text}|{}", maxw as i32);
        let hit = self.text_cache.get(&key).cloned();
        let (surf, w, h) = match hit {
            Some(v) => v,
            None => {
                let style = Style { px, weight };
                let (tw, th) = measure(text, &style);
                let tw = (tw + 2).min(maxw.max(40.0) as i32);
                let bmp = render(text, &style, tw, th)?;
                let sf = self
                    .gfx
                    .surface_from_bgra(
                        bmp.w,
                        bmp.h,
                        &recolor(
                            &bmp,
                            if self.switch_light {
                                [23, 42, 68]
                            } else {
                                [255, 255, 255]
                            },
                        ),
                    )
                    .ok()?;
                let v = (sf, tw, th);
                self.text_cache.insert(key, v.clone());
                v
            }
        };
        let go = || -> windows_core::Result<SpriteVisual> {
            let b = self.comp.CreateSurfaceBrushWithSurface(&surf)?;
            b.SetStretch(CompositionStretch::None)?;
            let v = self.comp.CreateSpriteVisual()?;
            v.SetBrush(&b)?;
            v.SetSize(Vector2 {
                X: w as f32,
                Y: h as f32,
            })?;
            v.SetOffset(Vector3 {
                X: x + (maxw - w as f32) / 2.0,
                Y: y,
                Z: 0.0,
            })?;
            v.SetOpacity(op)?;
            self.popup.content.Children()?.InsertAtTop(&v)?;
            Ok(v)
        };
        go().ok()
    }

    fn card(&self, r: Rect, radius: f32, c: Color) -> Option<SpriteVisual> {
        let go = || -> windows_core::Result<SpriteVisual> {
            let v = self.comp.CreateSpriteVisual()?;
            v.SetSize(Vector2 { X: r.w, Y: r.h })?;
            v.SetOffset(Vector3 {
                X: r.x,
                Y: r.y,
                Z: 0.0,
            })?;
            v.SetBrush(&self.comp.CreateColorBrushWithColor(c)?)?;
            let g = self.comp.CreateRoundedRectangleGeometry()?;
            g.SetSize(Vector2 { X: r.w, Y: r.h })?;
            g.SetCornerRadius(Vector2 {
                X: radius,
                Y: radius,
            })?;
            let clip = self.comp.CreateGeometricClip()?;
            clip.SetGeometry(&g)?;
            v.SetClip(&clip)?;
            self.popup.content.Children()?.InsertAtTop(&v)?;
            Ok(v)
        };
        go().ok()
    }

    fn draw_desktop_strip(&mut self) {
        use azr_platform::vdesk::{desktop_list, window_desktops};

        let (desktops, current) = desktop_list();
        self.cur_desk = current;
        self.desks.clear();
        self.desktop_thumbnails = DesktopThumbnails::default();
        let (ox, oy, w, h) = self.popup.rect;
        let strip = switch_strip((w, h), self.dpi);
        let d = self
            .dpi
            .min(strip.w * 0.94 / (desktops.len() as f32 * 154.0 + 54.0));
        let label = 20.0 * d;
        let gap = 12.0 * d;
        let plus_w = 44.0 * d;
        let height = (strip.h - label - 12.0 * d).min(73.0 * d);
        let aspect = (w as f32 / h as f32).clamp(0.7, 2.5);
        let width = (height * aspect).min(142.0 * d);
        let count = desktops.len() as f32;
        let mut x = strip.x + (strip.w - count * (width + gap) - plus_w) / 2.0;
        let y = strip.y + (strip.h - height - label) / 2.0;

        // Limit miniature windows independently of the main switcher's list.
        let windows: Vec<_> = enumerate::for_desktop_previews(std::process::id())
            .into_iter()
            .filter(|w| !focus::is_minimized(w.hwnd))
            .take(80)
            .collect();
        let affiliation: HashMap<_, _> = if desktops.len() > 1 {
            window_desktops(windows.iter().map(|window| window.hwnd))
                .into_iter()
                .collect()
        } else {
            HashMap::new()
        };
        for (i, desktop) in desktops.iter().enumerate() {
            let mini = Rect {
                x,
                y,
                w: width,
                h: height,
            };
            if i == current {
                self.card(
                    Rect {
                        x: x - 2.5 * d,
                        y: y - 2.5 * d,
                        w: width + 5.0 * d,
                        h: height + 5.0 * d,
                    },
                    8.0 * d,
                    Color {
                        A: 255,
                        R: 70,
                        G: 154,
                        B: 255,
                    },
                );
            }
            let glass = self.card(
                mini,
                6.0 * d,
                Color {
                    A: 245,
                    R: 51,
                    G: 76,
                    B: 112,
                },
            );
            if let Some(visual) = glass {
                let gradient = (|| -> windows_core::Result<_> {
                    let gradient = self.comp.CreateLinearGradientBrush()?;
                    gradient.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
                    gradient.SetEndPoint(Vector2 { X: 1.0, Y: 1.0 })?;
                    let stops = gradient.ColorStops()?;
                    stops.Append(&self.comp.CreateColorGradientStopWithOffsetAndColor(
                        0.0,
                        Color {
                            A: 255,
                            R: 70,
                            G: 120,
                            B: 181,
                        },
                    )?)?;
                    stops.Append(&self.comp.CreateColorGradientStopWithOffsetAndColor(
                        1.0,
                        Color {
                            A: 255,
                            R: 22,
                            G: 41,
                            B: 77,
                        },
                    )?)?;
                    Ok(gradient)
                })();
                if let Ok(gradient) = gradient {
                    let _ = visual.SetBrush(&gradient);
                }
            }
            let mut sources: Vec<_> = windows
                .iter()
                .filter_map(|window| {
                    let id = affiliation.get(&window.hwnd);
                    let cloaked = enumerate::cloaked(window.hwnd);
                    if id.map_or(i != current || cloaked, |id| *id != desktop.id) {
                        return None;
                    }
                    let (left, top, width, height) = snapshot::frame_rect(window.hwnd)?;
                    let source = Rect {
                        x: (left - ox) as f32,
                        y: (top - oy) as f32,
                        w: width as f32,
                        h: height as f32,
                    };
                    let rect = desktop_miniature(source, (w, h), mini, d)?;
                    Some((window.hwnd, rect, cloaked))
                })
                .take(5)
                .collect();
            // EnumWindows returns the foreground-most windows first.
            for (window, rect, cloaked) in sources.drain(..).rev() {
                self.card(
                    rect,
                    2.0 * d,
                    Color {
                        A: 238,
                        R: 221,
                        G: 236,
                        B: 255,
                    },
                );
                if !cloaked {
                    if let Some(handle) = thumbnail::register(self.popup.hwnd.0 as isize, window) {
                        self.desktop_thumbnails.0.push((handle, rect));
                    }
                }
            }
            let font = (11.0 * d).round().max(7.0) as i32;
            let _ = self.put_text(
                &desktop.name,
                font,
                600,
                x,
                y + height + 3.0 * d,
                width,
                1.0,
            );
            self.desks.push((
                Rect {
                    h: height + label,
                    ..mini
                },
                i,
            ));
            x += width + gap;
        }
        let plus = Rect {
            x,
            y: y + (height - plus_w) / 2.0,
            w: plus_w,
            h: plus_w,
        };
        self.card(
            plus,
            9.0 * d,
            if self.switch_light {
                Color {
                    A: 202,
                    R: 223,
                    G: 237,
                    B: 255,
                }
            } else {
                Color {
                    A: 223,
                    R: 40,
                    G: 64,
                    B: 103,
                }
            },
        );
        let _ = self.put_text(
            "+",
            (24.0 * d).round().max(8.0) as i32,
            500,
            plus.x,
            plus.y + plus.h / 2.0 - 14.0 * d,
            plus.w,
            1.0,
        );
        self.plus = Some(plus);
    }

    fn draw_desktops(&mut self) {
        if self.switch_only {
            self.draw_desktop_strip();
            return;
        }
        let d = self.dpi;
        let (names, cur) = azr_platform::vdesk::list();
        self.cur_desk = cur;
        let n = names.len() as f32;
        let sw = self.popup.rect.2 as f32;
        let strip = switch_strip((self.popup.rect.2, self.popup.rect.3), d);
        let room = if self.switch_only {
            strip.w * 0.94
        } else {
            sw * 0.92
        };
        let d = d.min(room / (n * 156.0 + 48.0));
        let (cw, gap) = (144.0 * d, 12.0 * d);
        let ch = if self.switch_only {
            (32.0 * d).min(strip.h * 0.78)
        } else {
            64.0 * d
        };
        let plus_w = 48.0 * d;
        let total = n * cw + (n - 1.0) * gap + gap + plus_w;
        let x0 = (sw - total) / 2.0;
        let y = if self.switch_only {
            strip.y + (strip.h - ch) / 2.0
        } else {
            37.0 * d
        };
        self.desks.clear();
        for (i, name) in names.iter().enumerate() {
            let r = Rect {
                x: x0 + i as f32 * (cw + gap),
                y,
                w: cw,
                h: ch,
            };
            if i == cur {
                self.card(
                    Rect {
                        x: r.x - 3.0 * d,
                        y: r.y - 3.0 * d,
                        w: r.w + 6.0 * d,
                        h: r.h + 6.0 * d,
                    },
                    14.0 * d,
                    if self.switch_light {
                        Color {
                            A: 225,
                            R: 128,
                            G: 177,
                            B: 237,
                        }
                    } else {
                        crate::prefs::accent_c(175)
                    },
                );
            }
            self.card(
                r,
                12.0 * d,
                Color {
                    A: 110,
                    R: 255,
                    G: 255,
                    B: 255,
                },
            );
            let _ = self.put_text(
                name,
                (13.0 * d) as i32,
                600,
                r.x,
                r.y + r.h / 2.0 - 8.0 * d,
                r.w,
                1.0,
            );
            self.desks.push((r, i));
        }
        let pr = Rect {
            x: x0 + n * (cw + gap),
            y,
            w: plus_w,
            h: ch,
        };
        self.card(
            pr,
            12.0 * d,
            Color {
                A: 70,
                R: 255,
                G: 255,
                B: 255,
            },
        );
        let _ = self.put_text(
            "+",
            (28.0 * d) as i32,
            300,
            pr.x,
            pr.y + pr.h / 2.0 - 18.0 * d,
            pr.w,
            1.0,
        );
        self.plus = Some(pr);
    }

    fn controls_scale(&self) -> f32 {
        self.switch_control_scale
    }

    fn close_hit(&self, x: f32, y: f32) -> Option<&Tile> {
        self.pointer_tile
            .and_then(|i| self.tiles.get(i))
            .filter(|tile| {
                self.close_button.is_some()
                    && contains(switch_close_rect(tile.to, self.controls_scale()), x, y)
            })
            .filter(|tile| tile.still_open())
    }

    fn set_pointer_tile(&mut self, index: Option<usize>, x: f32, y: f32) {
        if !self.switch_only {
            return;
        }
        let rect = index.map(|i| switch_close_rect(self.tiles[i].to, self.controls_scale()));
        let hot = rect.is_some_and(|r| contains(r, x, y));
        if index == self.pointer_tile && hot == self.close_hot {
            return;
        }
        let reveal = self.pointer_tile.is_none() && index.is_some();
        self.pointer_tile = index;
        self.close_hot = hot;
        let Some(rect) = rect else {
            if let Some(button) = &self.close_button {
                button.hide();
            }
            return;
        };
        if self.close_button.is_none() {
            self.close_button = CloseButton::new(&self.comp, self.popup.hwnd).ok();
        }
        if let Some(button) = &self.close_button {
            let (left, top, _, _) = self.popup.rect;
            if reveal && self.switch_animations {
                let _ = crate::motion::scalar(
                    &self.comp,
                    &button.surface.root,
                    "Opacity",
                    0.45,
                    1.0,
                    95,
                );
            }
            button.show(&self.comp, (left, top), rect, hot, self.switch_animations);
        }
    }

    fn tile_at(&self, x: f32, y: f32) -> Option<usize> {
        self.tiles.iter().position(|tile| {
            if self.done {
                let r = tile.to;
                x >= r.x
                    && x < r.x + r.w
                    && y >= r.y
                    && y < r.y
                        + r.h
                        + if self.switch_only {
                            0.0
                        } else {
                            25.0 * self.dpi
                        }
            } else {
                tile.last_rect.is_some_and(|(l, t, r, b)| {
                    x >= l as f32 && x < r as f32 && y >= t as f32 && y < b as f32
                })
            }
        })
    }

    fn set_hover(&mut self, index: Option<usize>) {
        if index == self.hover {
            return;
        }
        let previous = self
            .hover
            .and_then(|i| self.tiles.get(i))
            .map(|tile| tile.to);
        self.hover = index;
        let Some(rect) = index.filter(|_| self.done).map(|i| self.tiles[i].to) else {
            let _ = self.highlight.StopAnimation(&HSTRING::from("Opacity"));
            let _ = self.highlight.SetOpacity(0.0);
            return;
        };
        let pad = 9.0
            * if self.switch_only {
                self.controls_scale()
            } else {
                self.dpi
            };
        let size = Vector2 {
            X: rect.w + 2.0 * pad,
            Y: rect.h
                + 2.0 * pad
                + if self.switch_only {
                    0.0
                } else {
                    22.0 * self.dpi
                },
        };
        let accent = if self.switch_only {
            Color {
                A: 255,
                R: 42,
                G: 139,
                B: 255,
            }
        } else {
            prefs::accent_c(108)
        };
        let update = || -> windows_core::Result<()> {
            self.highlight.SetSize(size)?;
            let offset = Vector3 {
                X: rect.x - pad,
                Y: rect.y - pad,
                Z: 0.0,
            };
            self.highlight.SetOffset(offset)?;
            if self.switch_animations {
                if let Some(previous) = previous {
                    let travel = 11.0 * self.dpi;
                    let start = Vector3 {
                        X: offset.X + (previous.x - rect.x).clamp(-travel, travel),
                        Y: offset.Y + (previous.y - rect.y).clamp(-travel, travel),
                        Z: 0.0,
                    };
                    let _ = crate::motion::vec3(
                        &self.comp,
                        &self.highlight,
                        "Offset",
                        start,
                        offset,
                        120,
                    );
                }
            }
            self.highlight
                .SetBrush(&self.comp.CreateColorBrushWithColor(accent)?)?;
            let shape = self.comp.CreateRoundedRectangleGeometry()?;
            shape.SetSize(size)?;
            shape.SetCornerRadius(Vector2 {
                X: 10.0 * self.dpi,
                Y: 10.0 * self.dpi,
            })?;
            let clip = self.comp.CreateGeometricClip()?;
            clip.SetGeometry(&shape)?;
            self.highlight.SetClip(&clip)?;
            if self.switch_animations
                && crate::motion::scalar(&self.comp, &self.highlight, "Opacity", 0.86, 1.0, 82)
                    .is_ok()
            {
                return Ok(());
            }
            self.highlight.SetOpacity(1.0)
        };
        let _ = update();
    }
}

unsafe extern "system" fn ctl_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            toggle();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn desktop_action(action: Result<i32, ()>) {
    use azr_platform::keys::{chord, CTRL, WIN};
    match action {
        Err(()) => chord(&[WIN, CTRL, 0x44]),
        Ok(delta) => {
            for _ in 0..delta.unsigned_abs() {
                chord(&[WIN, CTRL, if delta > 0 { 0x27 } else { 0x25 }]);
            }
        }
    }
}

fn pointer_position(lp: LPARAM) -> (f32, f32) {
    ((lp.0 as i16) as f32, ((lp.0 >> 16) as i16) as f32)
}

fn force_quit(window: isize, pid: u32, path: String, title: String) {
    let prompt = HSTRING::from(format!(
        "{}\n\n{}",
        title,
        prefs::tr("Force quit this app? Unsaved changes may be lost.")
    ));
    let error = HSTRING::from(prefs::tr("Windows could not force quit this app."));
    std::thread::spawn(move || unsafe {
        if MessageBoxW(
            None,
            &prompt,
            w!("Azr"),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND,
        ) != IDYES
        {
            return;
        }
        let mut current_pid = 0;
        GetWindowThreadProcessId(HWND(window as *mut _), Some(&mut current_pid));
        if current_pid == pid && azr_platform::process::force_quit_windows(&[window], &path) == 0 {
            let _ = MessageBoxW(None, &error, w!("Azr"), MB_OK | MB_ICONWARNING);
        }
    });
}

unsafe extern "system" fn mc_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            if with_mc(|m| m.popup.hwnd == hwnd).unwrap_or(false) {
                close();
            }
            LRESULT(0)
        }
        WM_ANIMATION_FRAME => {
            with_mc(|m| {
                if let Some(frames) = m.frames.as_ref().filter(|frames| frames.id == wp.0) {
                    frames.state.store(READY, Ordering::Release);
                    m.step();
                }
            });
            LRESULT(0)
        }
        WM_SWITCH_ICONS => {
            with_mc(|m| m.receive_switch_icons());
            LRESULT(0)
        }
        WM_TIMER if wp.0 == T_SWITCH_EXIT => {
            let complete = EXITING_SWITCH.with(|slot| {
                let slot = slot.borrow();
                let Some(m) = slot.as_ref().filter(|m| m.popup.hwnd == hwnd) else {
                    return false;
                };
                let progress = (m.t0.elapsed().as_secs_f32() / SWITCH_EXIT.as_secs_f32()).min(1.0);
                let ease = progress * progress * (3.0 - 2.0 * progress);
                m.draw_switch_frame(m.exit_from * (1.0 - 0.62 * ease), 1.0 - ease);
                progress >= 1.0
            });
            if complete {
                finish_switch_exit();
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == T_SWITCH_WINDOWS => {
            if with_mc(Mc::prune_switch_windows).unwrap_or(false) {
                close();
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == T_ANIM => {
            with_mc(|m| m.step());
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = pointer_position(lp);
            with_mc(|m| {
                let tile = m.tile_at(x, y);
                if m.switch_only && !m.tracking_pointer {
                    let mut cursor = windows::Win32::Foundation::POINT::default();
                    if GetCursorPos(&mut cursor).is_ok()
                        && (WindowFromPoint(cursor) == hwnd
                            || m.close_button
                                .as_ref()
                                .is_some_and(|button| WindowFromPoint(cursor) == button.hwnd))
                    {
                        m.tracking_pointer = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        })
                        .is_ok();
                    }
                }
                // Finish the small entrance transform before revealing an interactive control.
                if tile.is_some() && m.switch_only && m.frames.take().is_some() {
                    m.draw_switch_entrance(1.0);
                }
                m.set_pointer_tile(tile, x, y);
                m.set_hover(m.switch_selection.or(tile));
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_mc(|m| {
                m.tracking_pointer = false;
                // Entering the floating close button can send a leave for its
                // parent first. Retain hover as long as the pointer is on the tile.
                let mut cursor = windows::Win32::Foundation::POINT::default();
                if m.switch_only && GetCursorPos(&mut cursor).is_ok() {
                    let (left, top, _, _) = m.popup.rect;
                    let x = (cursor.x - left) as f32;
                    let y = (cursor.y - top) as f32;
                    let tile = m.tile_at(x, y);
                    m.set_pointer_tile(tile, x, y);
                    m.set_hover(m.switch_selection.or(tile));
                } else {
                    m.set_pointer_tile(None, 0.0, 0.0);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = pointer_position(lp);
            with_mc(|m| {
                let tile = m.tile_at(x, y);
                if m.switch_only {
                    m.set_pointer_tile(tile, x, y);
                }
                m.close_pressed = m.close_hit(x, y).map(|tile| tile.hwnd);
            });
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = pointer_position(lp);
            let target = with_mc(|m| {
                let tile = m.close_hit(x, y)?;
                azr_platform::process::force_quit_supported_image(&tile.path)
                    .then(|| (tile.hwnd, tile.pid, tile.path.clone(), tile.title.clone()))
            })
            .flatten();
            if let Some((window, pid, path, title)) = target {
                close();
                force_quit(window, pid, path, title);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // Initial placement on a monitor at another DPI can send this
            // synchronously, before there is an active switcher to close.
            if !with_mc(|m| m.popup.hwnd == hwnd).unwrap_or(false) {
                return LRESULT(0);
            }
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wp.0 as u16;
            if key == VK_ESCAPE.0 {
                dismiss_switch();
            } else if key == VK_RETURN.0 {
                commit_switch();
            } else if [VK_LEFT.0, VK_RIGHT.0, VK_UP.0, VK_DOWN.0].contains(&key) {
                with_mc(|m| {
                    if m.tiles.is_empty() {
                        return;
                    }
                    let Some(index) = m.hover else {
                        m.set_hover(Some(0));
                        return;
                    };
                    let origin = m.tiles[index].to;
                    let mut candidates = m.tiles.iter().enumerate().filter_map(|(i, tile)| {
                        let rect = tile.to;
                        let dx = rect.x + rect.w / 2.0 - (origin.x + origin.w / 2.0);
                        let dy = rect.y + rect.h / 2.0 - (origin.y + origin.h / 2.0);
                        let (forward, lateral) = if key == VK_LEFT.0 {
                            (-dx, dy)
                        } else if key == VK_RIGHT.0 {
                            (dx, dy)
                        } else if key == VK_UP.0 {
                            (-dy, dx)
                        } else {
                            (dy, dx)
                        };
                        (forward > 1.0).then_some((i, forward + 2.0 * lateral.abs()))
                    });
                    if let Some((i, _)) = candidates.by_ref().min_by(|a, b| a.1.total_cmp(&b.1)) {
                        if m.switch_selection.is_some() {
                            m.switch_selection = Some(i);
                        }
                        m.set_hover(Some(i));
                    }
                });
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = pointer_position(lp);
            let handled = with_mc(|m| {
                let pressed = m.close_pressed.take();
                let hit = m.close_hit(x, y).map(|tile| tile.hwnd);
                if let Some(window) = pressed.filter(|window| Some(*window) == hit) {
                    focus::request_close(window);
                }
                pressed.is_some() || hit.is_some()
            })
            .unwrap_or(false);
            if handled {
                return LRESULT(0);
            }
            let in_r = |r: &Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
            let desk = with_mc(|m| {
                if let Some(p) = m.plus.filter(|p| in_r(p)) {
                    let _ = p;
                    return Some(Err(()));
                }
                m.desks
                    .iter()
                    .find(|(r, _)| in_r(r))
                    .map(|(_, i)| Ok((*i as i32) - (m.cur_desk as i32)))
            })
            .flatten();
            if let Some(act) = desk {
                close();
                if windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                    windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU.0 as i32,
                ) < 0
                {
                    PENDING_DESKTOP.with(|slot| slot.set(Some(act)));
                } else {
                    desktop_action(act);
                }
                return LRESULT(0);
            }
            let hit = with_mc(|m| {
                let index = m.tile_at(x, y)?;
                m.switch_selection = Some(index);
                Some(())
            })
            .flatten()
            .is_some();
            if hit {
                commit_switch();
            } else {
                dismiss_switch();
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wp.0 & 0xFFFF) == 0 && with_mc(|m| !m.switch_only).unwrap_or(false) {
                let _ = PostMessageW(Some(hwnd), WM_APP + 90, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        m if m == WM_APP + 90 => {
            close();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::{next_live_selection, switch_grid, switch_strip, Rect, Tile};

    fn tiles(sizes: &[(f32, f32)]) -> Vec<Tile> {
        sizes
            .iter()
            .enumerate()
            .map(|(i, &(w, h))| {
                let rect = Rect {
                    x: (i % 4) as f32 * 220.0,
                    y: (i / 4) as f32 * 180.0,
                    w,
                    h,
                };
                Tile {
                    hwnd: 0,
                    pid: 0,
                    path: String::new(),
                    preview_size: (w, h),
                    handle: None,
                    from: rect,
                    to: rect,
                    title: String::new(),
                    last_rect: None,
                    switch_visual: None,
                }
            })
            .collect()
    }

    #[test]
    fn switch_keyboard_wraps_in_visual_order_even_across_a_closed_card() {
        let windows = [(10, true), (20, false), (30, true), (40, true)];
        let mut current = None;
        for expected in [2, 3, 0, 2] {
            current = next_live_selection(&windows, current, 10, false);
            assert_eq!(current, Some(expected));
        }
        for expected in [0, 3, 2] {
            current = next_live_selection(&windows, current, 10, true);
            assert_eq!(current, Some(expected));
        }
    }

    #[test]
    fn spatial_previews_preserve_large_and_small_windows_without_overlap() {
        let small = (260.0, 410.0);
        let large = (920.0, 580.0);
        let previews = switch_grid(
            &tiles(&[small, large, (620.0, 620.0), small]),
            (1366, 768),
            1.25,
        );
        assert_eq!(previews.len(), 4);
        assert!(previews[1].w > previews[0].w * 1.8);
        assert!(previews[0].h > previews[0].w);
        for (i, a) in previews.iter().enumerate() {
            for b in &previews[i + 1..] {
                assert!(
                    a.x + a.w <= b.x + 0.01
                        || b.x + b.w <= a.x + 0.01
                        || a.y + a.h <= b.y + 0.01
                        || b.y + b.h <= a.y + 0.01
                );
            }
        }
    }

    #[test]
    fn switch_glass_retains_backdrop_in_both_themes() {
        for light in [true, false] {
            let (clear, _, _) = super::switch_glass_colors(light, 0);
            let (dense, rim, solid) = super::switch_glass_colors(light, 255);
            assert!(clear[0] < dense[0] && dense[0] <= 80);
            assert!(rim[0] > dense[0]);
            assert_eq!(solid[0], 255);
        }
    }

    #[test]
    fn switch_entrance_settles_at_the_exact_click_geometry() {
        let size = (960, 540);
        let (scale, offset, opacity) = super::switch_entrance(0.0, size, 1.5);
        assert!(scale > 0.96 && scale < 1.0);
        assert!(offset.Y > 0.0 && opacity > 0.0 && opacity < 1.0);
        let (scale, offset, opacity) = super::switch_entrance(0.5, size, 1.5);
        assert!(scale > 0.99 && opacity > 0.9 && offset.Y > 0.0);
        let (scale, offset, opacity) = super::switch_entrance(1.0, size, 1.5);
        assert_eq!((scale, offset.X, offset.Y, opacity), (1.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn switch_close_button_fits_inside_preview_without_touching_other_tiles() {
        for (screen, dpi) in [((600, 480), 2.0), ((1920, 1080), 1.0)] {
            for count in [1, 8, 40] {
                let (w, h) = screen;
                let previews = switch_grid(&tiles(&vec![(480.0, 300.0); count]), (w, h), dpi);
                for preview in previews.iter().copied() {
                    let button = super::switch_close_rect(
                        preview,
                        super::switch_controls_scale(count, h, dpi),
                    );
                    assert!(button.x >= 0.0 && button.y >= 0.0);
                    assert!(
                        button.w > button.h,
                        "the close control should be wider than tall"
                    );
                    assert!(button.x + button.w <= preview.x + preview.w + 0.01);
                    assert!(button.x + button.w / 2.0 >= preview.x + preview.w / 2.0);
                    assert!(button.y > preview.y && button.x >= preview.x);
                    assert!(button.y + button.h < preview.y + preview.h);
                    assert!(previews
                        .iter()
                        .filter(|other| **other != preview)
                        .all(|other| {
                            button.x >= other.x + other.w
                                || other.x >= button.x + button.w
                                || button.y >= other.y + other.h
                                || other.y >= button.y + button.h
                        }));
                }
            }
        }
    }

    #[test]
    fn switch_cards_fit_below_the_strip_on_small_and_large_displays() {
        for (width, height, dpi) in [(600, 480, 2.0), (1920, 1080, 1.0), (2560, 1440, 1.5)] {
            for count in [1, 3, 8, 40] {
                let (w, h) = (width, height);
                let strip = switch_strip((w, h), dpi);
                let sizes = vec![(480.0, 300.0); count];
                for tile in switch_grid(&tiles(&sizes), (w, h), dpi) {
                    assert!(tile.w > 0.0 && tile.h > 0.0);
                    assert!(tile.x >= 0.0 && tile.y >= strip.y + strip.h);
                    assert!(tile.x + tile.w <= w as f32 && tile.y + tile.h <= h as f32);
                }
            }
        }
    }

    #[test]
    fn switch_grid_preserves_window_preview_aspects() {
        let sizes = [(720.0, 405.0), (400.0, 600.0), (720.0, 450.0)];
        let tiles = switch_grid(&tiles(&sizes), (1920, 1080), 1.0);
        assert_eq!(tiles.len(), 3);
        for (tile, (w, h)) in tiles.iter().zip(sizes) {
            assert!((tile.w / tile.h - w / h).abs() < 0.001);
            assert!(tile.x >= 0.0 && tile.y >= 0.0 && tile.x + tile.w <= 1920.0);
        }
    }

    #[test]
    fn alt_tab_skips_windows_that_closed_after_overview_opened() {
        let windows = [(10, true), (20, false), (30, true)];
        assert_eq!(next_live_selection(&windows, Some(0), 10, false), Some(2));
        assert_eq!(next_live_selection(&windows, Some(2), 30, false), Some(0));
    }

    #[test]
    fn alt_tab_starts_after_active_window_and_handles_reverse() {
        let windows = [(10, true), (20, true), (30, true)];
        assert_eq!(next_live_selection(&windows, None, 20, false), Some(2));
        assert_eq!(next_live_selection(&windows, None, 20, true), Some(0));
    }

    #[test]
    fn alt_tab_returns_none_for_empty_or_all_closed_window_lists() {
        assert_eq!(next_live_selection(&[], None, 0, false), None);
        assert_eq!(next_live_selection(&[(10, false)], None, 0, false), None);
    }
}
