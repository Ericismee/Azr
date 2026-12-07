use crate::popup::Popup;
use crate::prefs;
use azr_core::mission::{grid, Rect};
use azr_platform::icons::{self, Bitmap};
use azr_platform::log;
use azr_platform::text::{measure, render, Style};
use azr_platform::wins::{enumerate, focus, snapshot, thumbnail, tracker};
use azr_ui::gfx::Gfx;
use std::cell::RefCell;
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
    CompositionDrawingSurface, CompositionStretch, Compositor, SpriteVisual,
};
use windows_numerics::{Vector2, Vector3};

const T_ANIM: usize = 1;
const T_SWITCH_WINDOWS: usize = 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
const SWITCH_HEADER: f32 = 29.0;
const WM_SWITCH_ICONS: u32 = WM_APP + 2;
const WM_ANIMATION_FRAME: u32 = WM_APP + 1;
const ANIMATION_TIME: Duration = Duration::from_millis(190);
const READY: u8 = 0;
const POSTED: u8 = 1;
const STOPPED: u8 = 2;
static NEXT_FRAME_ID: AtomicUsize = AtomicUsize::new(1);

struct FramePump {
    id: usize,
    state: Arc<AtomicU8>,
}

impl FramePump {
    fn start(hwnd: HWND, start: Instant, refresh_hz: u32) -> std::io::Result<Self> {
        let id = NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(AtomicU8::new(READY));
        let worker_state = state.clone();
        let target = hwnd.0 as isize;
        let period = Duration::from_secs_f64(1.0 / f64::from(refresh_hz.clamp(30, 360)));
        std::thread::Builder::new()
            .name("azr-overview-frames".into())
            .spawn(move || {
                let end = start + ANIMATION_TIME;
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
    tracking_pointer: bool,
    close_button: Option<(SpriteVisual, SpriteVisual)>,
    close_hot: bool,
    close_pressed: Option<isize>,
    switch_selection: Option<usize>,
    switch_only: bool,
    icon_worker: Option<icons::Worker>,
    highlight: SpriteVisual,
    desks: Vec<(Rect, usize)>,
    plus: Option<Rect>,
    cur_desk: usize,
    text_cache: HashMap<String, (CompositionDrawingSurface, i32, i32)>,
}

struct Ctl {
    comp: Compositor,
}

thread_local! {
    static MC: RefCell<Option<Box<Mc>>> = const { RefCell::new(None) };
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
                    m.place_switch_thumbnails(0);
                    m.draw_window_labels();
                    m.queue_switch_icons();
                    unsafe {
                        SetTimer(Some(m.popup.hwnd), T_SWITCH_WINDOWS, 250, None);
                    }
                    m.popup.show_active();
                    let root = m.popup.root();
                    let _ = crate::motion::scalar(&m.comp, root, "Opacity", 0.0, 1.0, 75);
                    crate::topmost::request_raise();
                    match FramePump::start(m.popup.hwnd, m.t0, m.refresh_hz) {
                        Ok(frames) => m.frames = Some(frames),
                        Err(_) => m.place_switch_thumbnails(255),
                    }
                    return;
                }
                m.step();
                m.popup.show_active();
                crate::topmost::request_raise();
                match FramePump::start(m.popup.hwnd, m.t0, m.refresh_hz) {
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
    if with_mc(|m| m.switch_only).unwrap_or(false) {
        commit_switch();
    }
}

pub fn cancel_alt_tab() {
    if with_mc(|m| m.switch_only).unwrap_or(false) {
        close();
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
            close();
            focus::force_foreground(hwnd)
        } else {
            let switched = unsafe { SetForegroundWindow(HWND(hwnd as *mut _)).as_bool() };
            close();
            switched || focus::force_foreground(hwnd)
        };
        if std::env::var_os("AZR_UI_TIMINGS").is_some() {
            log::line(
                "overview",
                &format!("switch target={hwnd} activated={activated}"),
            );
        }
    } else {
        close();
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
    if let Some(position) = current.and_then(|index| live.iter().position(|&i| i == index)) {
        let next = if reverse {
            (position + live.len() - 1) % live.len()
        } else {
            (position + 1) % live.len()
        };
        return Some(live[next]);
    }
    let candidates = live.iter().copied().filter(|&i| windows[i].0 != active);
    if reverse {
        candidates.last().or_else(|| live.last().copied())
    } else {
        candidates
            .into_iter()
            .next()
            .or_else(|| live.first().copied())
    }
}

pub fn close_for_fullscreen() {
    if with_mc(|m| crate::fullscreen::on_window(m.popup.hwnd)).unwrap_or(false) {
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

fn switch_panel(count: usize, screen: (i32, i32), dpi: f32) -> (i32, i32, i32, i32) {
    let (width, height) = screen;
    let rows = if count <= 3 {
        1.0
    } else if count <= 8 {
        2.0
    } else {
        3.0
    };
    let w = ((count.clamp(2, 4) as f32 * 232.0 + 42.0) * dpi)
        .min(width as f32 * 0.90)
        .round() as i32;
    let h = ((rows * 204.0 + 48.0) * dpi)
        .min(height as f32 * 0.80)
        .round() as i32;
    ((width - w) / 2, (height - h) / 2, w, h)
}

fn switch_close_rect(preview: Rect, dpi: f32) -> Rect {
    let size = (25.0 * dpi).min(preview.w);
    Rect {
        x: preview.x + preview.w - size,
        y: preview.y - size - 2.0 * dpi,
        w: size,
        h: size,
    }
}

fn contains(rect: Rect, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h
}

fn switch_controls_scale(count: usize, height: i32, dpi: f32) -> f32 {
    // Leave room for actual previews when a small display has many windows.
    dpi.min(height as f32 / (72.0 * (count.max(1) as f32).sqrt()))
}

fn switch_grid(sizes: &[(f32, f32)], (width, height): (i32, i32), dpi: f32) -> Vec<Rect> {
    let dpi = switch_controls_scale(sizes.len(), height, dpi);
    let (width, height) = (width as f32, height as f32);
    let margin = (22.0 * dpi).min(width * 0.08);
    let top = (18.0 * dpi).min(height * 0.08);
    let mut previews = grid(
        sizes,
        Rect {
            x: margin,
            y: top,
            w: width - 2.0 * margin,
            h: height - 2.0 * top,
        },
        16.0 * dpi,
        (30.0 + SWITCH_HEADER) * dpi,
    );
    for preview in &mut previews {
        preview.y += SWITCH_HEADER * dpi;
    }
    previews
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
    let (x, y, panel_w, panel_h) = if switch_only {
        switch_panel(wins.len(), screen, dpi)
    } else {
        (0, 0, screen.0, screen.1)
    };
    let mut look = prefs::look(prefs::Role::Dark);
    let radius = if switch_only { 25.0 * dpi } else { 0.0 };
    if switch_only {
        let glass = prefs::look(prefs::Role::Dock);
        look.blur_sigma = glass.blur_sigma.clamp(9.0, 23.0);
        look.tint = [glass.tint[0].clamp(88, 144), 22, 26, 35];
        look.rim = [126, 255, 255, 255];
        look.solid = [244, 23, 27, 36];
        look.liquify = glass.liquify;
        look.highlight = if glass.liquify { 0.58 } else { 0.28 };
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
    popup.set_rect(ox + x, oy + y, panel_w, panel_h)?;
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
            (720.0 * dpi / preview_w.max(preview_h)).min(1.0)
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
        });
    }
    let g = if switch_only {
        switch_grid(&sizes, (panel_w, panel_h), dpi)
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
        tracking_pointer: false,
        close_button: None,
        close_hot: false,
        close_pressed: None,
        switch_selection: None,
        switch_only,
        icon_worker: None,
        highlight,
        desks: vec![],
        plus: None,
        cur_desk: 0,
        text_cache: HashMap::new(),
    })))
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

impl Mc {
    fn step(&mut self) {
        let t = (self.t0.elapsed().as_secs_f32() / ANIMATION_TIME.as_secs_f32()).clamp(0.0, 1.0);
        let e = 1.0 - (1.0 - t).powi(3);
        if self.switch_only {
            self.place_switch_thumbnails((255.0 * e).round() as u8);
            if t >= 1.0 {
                self.frames = None;
            }
            return;
        }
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

    fn draw_window_labels(&mut self) {
        let dpi = self.dpi;
        for i in 0..self.tiles.len() {
            let tile = &self.tiles[i];
            let r = tile.to;
            let title = tile.title.clone();
            let missing = tile.handle.is_none();
            let header = if self.switch_only {
                SWITCH_HEADER * self.controls_scale()
            } else {
                0.0
            };
            self.card(
                Rect {
                    x: r.x - 5.0 * dpi,
                    y: r.y - 5.0 * dpi - header,
                    w: r.w + 10.0 * dpi,
                    h: r.h + 34.0 * dpi + header,
                },
                12.0 * dpi,
                Color {
                    A: 52,
                    R: 145,
                    G: 169,
                    B: 204,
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
                    Color {
                        A: 190,
                        R: 17,
                        G: 22,
                        B: 32,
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

    fn place_switch_thumbnails(&self, opacity: u8) {
        for tile in &self.tiles {
            if let Some(handle) = tile.handle {
                let r = tile.to;
                thumbnail::place(
                    handle,
                    (
                        r.x.round() as i32,
                        r.y.round() as i32,
                        (r.x + r.w).round() as i32,
                        (r.y + r.h).round() as i32,
                    ),
                    opacity,
                );
            }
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
        self.tiles.retain(Tile::still_open);
        if self.tiles.is_empty() {
            return true;
        }
        let sizes: Vec<_> = self.tiles.iter().map(|tile| tile.preview_size).collect();
        let rects = switch_grid(&sizes, (self.popup.rect.2, self.popup.rect.3), self.dpi);
        for (tile, rect) in self.tiles.iter_mut().zip(rects) {
            tile.to = rect;
        }
        let next = target
            .and_then(|hwnd| self.tiles.iter().position(|tile| tile.hwnd == hwnd))
            .or(Some(0));
        self.switch_selection = next;
        self.hover = None;
        self.pointer_tile = None;
        self.close_button = None;
        self.close_pressed = None;
        if let Ok(children) = self.popup.content.Children() {
            let _ = children.RemoveAll();
            let _ = children.InsertAtTop(&self.highlight);
        }
        self.place_switch_thumbnails(255);
        self.draw_window_labels();
        self.queue_switch_icons();
        self.set_hover(next);
        false
    }

    fn queue_switch_icons(&mut self) {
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
                    children.InsertAtTop(&icon)?;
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
                    .surface_from_bgra(bmp.w, bmp.h, &recolor(&bmp, [255, 255, 255]))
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

    fn draw_desktops(&mut self) {
        let d = self.dpi;
        let (names, cur) = azr_platform::vdesk::list();
        self.cur_desk = cur;
        let n = names.len() as f32;
        let sw = self.popup.rect.2 as f32;
        let d = d.min((sw * 0.92) / (n * 156.0 + 48.0));
        let (cw, ch, gap) = (144.0 * d, 64.0 * d, 12.0 * d);
        let plus_w = 48.0 * d;
        let total = n * cw + (n - 1.0) * gap + gap + plus_w;
        let x0 = (sw - total) / 2.0;
        let y = 37.0 * d;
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
                    crate::prefs::accent_c(175),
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
        switch_controls_scale(self.tiles.len(), self.popup.rect.3, self.dpi)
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
        let hot = index
            .and_then(|i| self.tiles.get(i))
            .is_some_and(|tile| contains(switch_close_rect(tile.to, self.controls_scale()), x, y));
        if index != self.pointer_tile {
            if let Some((background, glyph)) = self.close_button.take() {
                if let Ok(children) = self.popup.content.Children() {
                    let _ = children.Remove(&background);
                    let _ = children.Remove(&glyph);
                }
            }
            self.pointer_tile = index;
            self.close_hot = !hot;
            if let Some(r) =
                index.map(|i| switch_close_rect(self.tiles[i].to, self.controls_scale()))
            {
                let px = (20.0 * self.dpi).min(r.h * 0.85).round() as i32;
                if let Some(background) = self.card(r, 7.0 * self.dpi, Color::default()) {
                    let style = Style { px, weight: 700 };
                    let (_, height) = measure("×", &style);
                    if let Some(glyph) = self.put_text(
                        "×",
                        px,
                        700,
                        r.x,
                        r.y + (r.h - height as f32) / 2.0,
                        r.w,
                        1.0,
                    ) {
                        self.close_button = Some((background, glyph));
                    } else if let Ok(children) = self.popup.content.Children() {
                        let _ = children.Remove(&background);
                    }
                }
            }
        }
        if hot != self.close_hot {
            self.close_hot = hot;
            if let Some((background, _)) = &self.close_button {
                let c = if hot {
                    Color {
                        A: 255,
                        R: 189,
                        G: 38,
                        B: 54,
                    }
                } else {
                    Color {
                        A: 248,
                        R: 43,
                        G: 51,
                        B: 65,
                    }
                };
                if let Ok(brush) = self.comp.CreateColorBrushWithColor(c) {
                    let _ = background.SetBrush(&brush);
                }
            }
        }
    }

    fn tile_at(&self, x: f32, y: f32) -> Option<usize> {
        self.tiles.iter().position(|tile| {
            if self.done {
                let r = tile.to;
                let header = if self.switch_only {
                    SWITCH_HEADER * self.controls_scale()
                } else {
                    0.0
                };
                x >= r.x && x < r.x + r.w && y >= r.y - header && y < r.y + r.h + 25.0 * self.dpi
            } else {
                tile.last_rect.is_some_and(|(l, t, r, b)| {
                    x >= l as f32 && x < r as f32 && y >= t as f32 && y < b as f32
                })
            }
        })
    }

    fn set_hover(&mut self, i: Option<usize>) {
        if i == self.hover {
            return;
        }
        self.hover = i;
        match i.map(|i| self.tiles[i].to) {
            Some(r) if self.done => {
                let pad = 7.0 * self.dpi;
                let header = if self.switch_only {
                    SWITCH_HEADER * self.controls_scale()
                } else {
                    0.0
                };
                let go = || -> windows_core::Result<()> {
                    self.highlight.SetSize(Vector2 {
                        X: r.w + 2.0 * pad,
                        Y: r.h + header + 2.0 * pad + 22.0 * self.dpi,
                    })?;
                    self.highlight.SetOffset(Vector3 {
                        X: r.x - pad,
                        Y: r.y - pad - header,
                        Z: 0.0,
                    })?;
                    self.highlight.SetBrush(
                        &self
                            .comp
                            .CreateColorBrushWithColor(crate::prefs::accent_c(108))?,
                    )?;
                    let g = self.comp.CreateRoundedRectangleGeometry()?;
                    g.SetSize(Vector2 {
                        X: r.w + 2.0 * pad,
                        Y: r.h + header + 2.0 * pad + 22.0 * self.dpi,
                    })?;
                    g.SetCornerRadius(Vector2 {
                        X: 10.0 * self.dpi,
                        Y: 10.0 * self.dpi,
                    })?;
                    let clip = self.comp.CreateGeometricClip()?;
                    clip.SetGeometry(&g)?;
                    self.highlight.SetClip(&clip)?;
                    self.highlight.SetOpacity(1.0)
                };
                let _ = go();
            }
            _ => {
                let _ = self.highlight.SetOpacity(0.0);
            }
        }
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
            close();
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
                    if GetCursorPos(&mut cursor).is_ok() && WindowFromPoint(cursor) == hwnd {
                        m.tracking_pointer = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        })
                        .is_ok();
                    }
                }
                m.set_pointer_tile(tile, x, y);
                m.set_hover(tile.or(m.switch_selection));
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_mc(|m| {
                m.tracking_pointer = false;
                m.set_pointer_tile(None, 0.0, 0.0);
                if m.switch_only {
                    m.set_hover(m.switch_selection);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = pointer_position(lp);
            with_mc(|m| m.close_pressed = m.close_hit(x, y).map(|tile| tile.hwnd));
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
                close();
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
                match act {
                    Err(()) => azr_platform::keys::chord(&[
                        azr_platform::keys::WIN,
                        azr_platform::keys::CTRL,
                        0x44,
                    ]),
                    Ok(delta) => {
                        for _ in 0..delta.abs() {
                            azr_platform::keys::chord(&[
                                azr_platform::keys::WIN,
                                azr_platform::keys::CTRL,
                                if delta > 0 { 0x27 } else { 0x25 },
                            ]);
                        }
                    }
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
                close();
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
    use super::{next_live_selection, switch_grid, switch_panel};

    #[test]
    fn switch_close_button_fits_above_preview_without_touching_other_tiles() {
        for (screen, dpi) in [((600, 480), 2.0), ((1920, 1080), 1.0)] {
            for count in [1, 8, 40] {
                let (_, _, w, h) = switch_panel(count, screen, dpi);
                let previews = switch_grid(&vec![(480.0, 300.0); count], (w, h), dpi);
                for preview in previews.iter().copied() {
                    let button = super::switch_close_rect(
                        preview,
                        super::switch_controls_scale(count, h, dpi),
                    );
                    assert!(button.x >= 0.0 && button.y >= 0.0);
                    assert!(button.x + button.w <= preview.x + preview.w + 0.01);
                    assert!(button.y + button.h <= preview.y);
                    assert!(previews.iter().all(|other| {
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
    fn switch_panel_is_centered_and_bounded_on_small_and_large_displays() {
        for (width, height, dpi) in [(600, 480, 2.0), (1920, 1080, 1.0), (2560, 1440, 1.5)] {
            for count in [1, 3, 8, 40] {
                let (x, y, w, h) = switch_panel(count, (width, height), dpi);
                assert!(x > 0 && y > 0);
                assert!(x + w < width && y + h < height);
                assert!((width - (2 * x + w)).abs() <= 1);
                assert!((height - (2 * y + h)).abs() <= 1);
                let sizes = vec![(480.0, 300.0); count];
                for tile in switch_grid(&sizes, (w, h), dpi) {
                    assert!(tile.w > 0.0 && tile.h > 0.0);
                    assert!(tile.x >= 0.0 && tile.y >= 0.0);
                    assert!(tile.x + tile.w <= w as f32 && tile.y + tile.h <= h as f32);
                }
            }
        }
    }

    #[test]
    fn switch_grid_preserves_window_preview_aspects() {
        let sizes = [(720.0, 405.0), (400.0, 600.0), (720.0, 450.0)];
        let tiles = switch_grid(&sizes, (1920, 1080), 1.0);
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
        assert_eq!(next_live_selection(&windows, None, 20, false), Some(0));
        assert_eq!(next_live_selection(&windows, None, 20, true), Some(2));
    }

    #[test]
    fn alt_tab_returns_none_for_empty_or_all_closed_window_lists() {
        assert_eq!(next_live_selection(&[], None, 0, false), None);
        assert_eq!(next_live_selection(&[(10, false)], None, 0, false), None);
    }
}
