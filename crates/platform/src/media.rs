use crate::icons::Bitmap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_core::{IUnknown, Interface};

const IPC_TIMEOUT: Duration = Duration::from_millis(1500);
const ART_CHUNK_TIMEOUT: Duration = Duration::from_millis(1000);
const ART_TOTAL_BUDGET: Duration = Duration::from_millis(2000);

pub enum ArtUpdate {
    Unchanged,
    None,
    New(Bitmap),
}

pub struct Snapshot {
    pub has_media: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub playing: bool,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub can_seek: bool,
    pub art: ArtUpdate,
    pub app: String,
}

pub enum Command {
    Refresh,
    PlayPause,
    Next,
    Prev,
    SeekMs(i64),
}

pub struct Media {
    pub commands: Sender<Command>,
    pub snapshots: Receiver<Snapshot>,
}

macro_rules! await_op {
    ($op:expr, $timeout:expr) => {{
        let op = $op;
        let start = Instant::now();
        loop {
            // Windows.Foundation.AsyncStatus: Started = 0, Completed = 1
            match op.Status().map(|s| s.0) {
                Ok(1) => break op.GetResults().ok(),
                Ok(0) => {
                    if start.elapsed() >= $timeout {
                        let _ = op.Cancel();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => break None,
            }
        }
    }};
}

fn read_art(r: Option<IRandomAccessStreamReference>) -> Option<Vec<u8>> {
    let deadline = Instant::now() + ART_TOTAL_BUDGET;
    let open_op = r?.OpenReadAsync().ok()?;
    let stream = await_op!(open_op, IPC_TIMEOUT)?;
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let mut all = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let load_op = reader.LoadAsync(65536).ok()?;
        let n = await_op!(load_op, left.min(ART_CHUNK_TIMEOUT))?;
        if n == 0 {
            break;
        }
        let mut chunk = vec![0u8; n as usize];
        reader.ReadBytes(&mut chunk).ok()?;
        all.extend_from_slice(&chunk);
        if all.len() > 8 * 1024 * 1024 {
            return None;
        }
    }
    (!all.is_empty()).then_some(all)
}

struct ArtState {
    key: String,
    hash: u64,
    since: Instant,
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn session_id(s: &GlobalSystemMediaTransportControlsSession) -> usize {
    s.cast::<IUnknown>()
        .map(|u| u.as_raw() as usize)
        .unwrap_or_else(|_| s.as_raw() as usize)
}

struct SessionSub {
    id: usize,
    session: GlobalSystemMediaTransportControlsSession,
    tokens: (Option<i64>, Option<i64>, Option<i64>),
}

impl SessionSub {
    fn unsubscribe(&self) {
        if let Some(t) = self.tokens.0 {
            let _ = self.session.RemoveMediaPropertiesChanged(t);
        }
        if let Some(t) = self.tokens.1 {
            let _ = self.session.RemovePlaybackInfoChanged(t);
        }
        if let Some(t) = self.tokens.2 {
            let _ = self.session.RemoveTimelinePropertiesChanged(t);
        }
    }
}

struct Subscriptions {
    entries: Vec<SessionSub>,
}

impl Subscriptions {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn drop_all(&mut self) {
        for sub in self.entries.drain(..) {
            sub.unsubscribe();
        }
    }

    fn sync(
        &mut self,
        sessions: &[GlobalSystemMediaTransportControlsSession],
        tx: &Sender<Command>,
        props_dirty: &Arc<AtomicBool>,
    ) {
        let live_ids: Vec<usize> = sessions.iter().map(session_id).collect();
        let mut i = 0;
        while i < self.entries.len() {
            if !live_ids.contains(&self.entries[i].id) {
                let sub = self.entries.swap_remove(i);
                sub.unsubscribe();
            } else {
                i += 1;
            }
        }
        for s in sessions {
            let id = session_id(s);
            if self.entries.iter().any(|e| e.id == id) {
                continue;
            }
            let t1 = tx.clone();
            let dirty = props_dirty.clone();
            let a = s
                .MediaPropertiesChanged(
                    &TypedEventHandler::<_, MediaPropertiesChangedEventArgs>::new(move |_, _| {
                        dirty.store(true, Ordering::Relaxed);
                        let _ = t1.send(Command::Refresh);
                        Ok(())
                    }),
                )
                .ok();
            let t2 = tx.clone();
            let b = s
                .PlaybackInfoChanged(&TypedEventHandler::<_, PlaybackInfoChangedEventArgs>::new(
                    move |_, _| {
                        let _ = t2.send(Command::Refresh);
                        Ok(())
                    },
                ))
                .ok();
            let t3 = tx.clone();
            let c = s
                .TimelinePropertiesChanged(&TypedEventHandler::<
                    _,
                    TimelinePropertiesChangedEventArgs,
                >::new(move |_, _| {
                    let _ = t3.send(Command::Refresh);
                    Ok(())
                }))
                .ok();
            self.entries.push(SessionSub {
                id,
                session: s.clone(),
                tokens: (a, b, c),
            });
        }
    }
}

fn collect_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
) -> Vec<GlobalSystemMediaTransportControlsSession> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    if let Ok(cur) = manager.GetCurrentSession() {
        seen.push(session_id(&cur));
        out.push(cur);
    }
    if let Ok(list) = manager.GetSessions() {
        for s in list {
            let id = session_id(&s);
            if !seen.contains(&id) {
                seen.push(id);
                out.push(s);
            }
        }
    }
    out
}

fn is_playing(s: &GlobalSystemMediaTransportControlsSession) -> bool {
    s.GetPlaybackInfo()
        .ok()
        .and_then(|p| p.PlaybackStatus().ok())
        .is_some_and(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
}

pub fn friendly_app_name(aumid: &str) -> String {
    let lower = aumid.to_ascii_lowercase();
    for (needle, name) in [
        ("chrome", "Google Chrome"),
        ("msedge", "Microsoft Edge"),
        ("firefox", "Firefox"),
        ("brave", "Brave"),
        ("opera", "Opera"),
        ("vivaldi", "Vivaldi"),
        ("spotify", "Spotify"),
    ] {
        if lower.contains(needle) {
            return name.to_string();
        }
    }
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return "Media".to_string();
    }
    let before_bang = trimmed.split('!').next().unwrap_or(trimmed);
    let file_part = before_bang
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(before_bang);
    let stem = file_part
        .strip_suffix(".exe")
        .or_else(|| file_part.strip_suffix(".EXE"))
        .unwrap_or(file_part)
        .trim();
    if stem.is_empty() {
        "Media".to_string()
    } else {
        stem.to_string()
    }
}

fn now_utc_100ns() -> i64 {
    let ft = unsafe { GetSystemTimeAsFileTime() };
    ((ft.dwHighDateTime as i64) << 32) | (ft.dwLowDateTime as u32 as i64)
}

#[allow(unused_assignments)]
pub fn spawn(notify: impl Fn() + Send + 'static) -> Media {
    let (cmd_tx, cmd_rx) = channel::<Command>();
    let (snap_tx, snap_rx) = channel::<Snapshot>();
    let tx_for_events = cmd_tx.clone();
    std::thread::spawn(move || {
        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let Some(manager) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .ok()
            .and_then(|op| await_op!(op, IPC_TIMEOUT))
        else {
            crate::log::line("media", "manajer sesi tidak tersedia");
            if com_ok {
                unsafe { CoUninitialize() };
            }
            return;
        };
        let t = tx_for_events.clone();
        let cur_tok = manager
            .CurrentSessionChanged(
                &TypedEventHandler::<_, CurrentSessionChangedEventArgs>::new(move |_, _| {
                    let _ = t.send(Command::Refresh);
                    Ok(())
                }),
            )
            .ok();
        let t = tx_for_events.clone();
        let sess_tok = manager
            .SessionsChanged(&TypedEventHandler::<_, SessionsChangedEventArgs>::new(
                move |_, _| {
                    let _ = t.send(Command::Refresh);
                    Ok(())
                },
            ))
            .ok();

        let props_dirty = Arc::new(AtomicBool::new(false));
        let mut subs = Subscriptions::new();
        let mut art_state = ArtState {
            key: String::new(),
            hash: 0,
            since: Instant::now(),
        };
        let mut active_session: Option<GlobalSystemMediaTransportControlsSession> = None;
        let mut last_start_ms: i64 = 0;
        let mut pending = true;

        loop {
            if pending {
                pending = false;
                let sessions = collect_sessions(&manager);
                subs.sync(&sessions, &tx_for_events, &props_dirty);
                let recheck = props_dirty.swap(false, Ordering::Relaxed);
                let (chosen, snap, start_ms) = pick_snapshot(&sessions, &mut art_state, recheck);
                active_session = chosen;
                last_start_ms = start_ms;
                if snap_tx.send(snap).is_err() {
                    break;
                }
                notify();
            }
            match cmd_rx.recv() {
                Ok(Command::Refresh) => {
                    let deadline = Instant::now() + Duration::from_millis(250);
                    loop {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        match cmd_rx.recv_timeout(left.min(Duration::from_millis(80))) {
                            Ok(Command::Refresh) => continue,
                            Ok(other) => {
                                act(active_session.as_ref(), &manager, last_start_ms, other);
                                break;
                            }
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => {
                                subs.drop_all();
                                if let Some(t) = cur_tok {
                                    let _ = manager.RemoveCurrentSessionChanged(t);
                                }
                                if let Some(t) = sess_tok {
                                    let _ = manager.RemoveSessionsChanged(t);
                                }
                                if com_ok {
                                    unsafe { CoUninitialize() };
                                }
                                return;
                            }
                        }
                    }
                    pending = true;
                }
                Ok(other) => {
                    act(active_session.as_ref(), &manager, last_start_ms, other);
                    std::thread::sleep(Duration::from_millis(120));
                    pending = true;
                }
                Err(_) => break,
            }
        }

        subs.drop_all();
        if let Some(t) = cur_tok {
            let _ = manager.RemoveCurrentSessionChanged(t);
        }
        if let Some(t) = sess_tok {
            let _ = manager.RemoveSessionsChanged(t);
        }
        if com_ok {
            unsafe { CoUninitialize() };
        }
    });
    Media {
        commands: cmd_tx,
        snapshots: snap_rx,
    }
}

fn act(
    active: Option<&GlobalSystemMediaTransportControlsSession>,
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    last_start_ms: i64,
    cmd: Command,
) {
    let target = active
        .cloned()
        .or_else(|| collect_sessions(manager).into_iter().next());
    let Some(s) = target else {
        return;
    };
    match cmd {
        Command::PlayPause => {
            let _ = s.TryTogglePlayPauseAsync();
        }
        Command::Next => {
            let _ = s.TrySkipNextAsync();
        }
        Command::Prev => {
            let _ = s.TrySkipPreviousAsync();
        }
        Command::SeekMs(ms) => {
            let target_ticks = last_start_ms.saturating_add(ms).saturating_mul(10_000);
            let _ = s.TryChangePlaybackPositionAsync(target_ticks);
        }
        Command::Refresh => {}
    }
}

fn empty_snapshot(st: &mut ArtState) -> Snapshot {
    st.key.clear();
    st.hash = 0;
    Snapshot {
        has_media: false,
        title: String::new(),
        artist: String::new(),
        album: String::new(),
        playing: false,
        position_ms: 0,
        duration_ms: 0,
        can_seek: false,
        art: ArtUpdate::None,
        app: String::new(),
    }
}

fn pick_snapshot(
    sessions: &[GlobalSystemMediaTransportControlsSession],
    art_state: &mut ArtState,
    recheck: bool,
) -> (
    Option<GlobalSystemMediaTransportControlsSession>,
    Snapshot,
    i64,
) {
    if let Some(playing_session) = sessions.iter().find(|s| is_playing(s)) {
        let (snap, start_ms) = build(Some(playing_session), art_state, recheck);
        if snap.has_media {
            return (Some(playing_session.clone()), snap, start_ms);
        }
    }
    for s in sessions {
        let (snap, start_ms) = build(Some(s), art_state, recheck);
        if snap.has_media {
            return (Some(s.clone()), snap, start_ms);
        }
    }
    (None, empty_snapshot(art_state), 0)
}

fn build(
    session: Option<&GlobalSystemMediaTransportControlsSession>,
    art_state: &mut ArtState,
    recheck: bool,
) -> (Snapshot, i64) {
    let Some(s) = session else {
        return (empty_snapshot(art_state), 0);
    };
    let playing = is_playing(s);
    let app = s
        .SourceAppUserModelId()
        .map(|h| h.to_string())
        .unwrap_or_default();
    let sid = session_id(s);

    let props = s
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|op| await_op!(op, IPC_TIMEOUT));

    let (mut title, mut artist, album) = match &props {
        Some(p) => (
            p.Title().map(|t| t.to_string()).unwrap_or_default(),
            p.Artist().map(|t| t.to_string()).unwrap_or_default(),
            p.AlbumTitle().map(|t| t.to_string()).unwrap_or_default(),
        ),
        None => (String::new(), String::new(), String::new()),
    };

    if title.is_empty() {
        if !artist.is_empty() {
            title = std::mem::take(&mut artist);
        } else if playing {
            title = friendly_app_name(&app);
        } else {
            return (empty_snapshot(art_state), 0);
        }
    }

    let key = format!("{sid}\u{1}{title}\u{1}{artist}");
    let new_track = art_state.key != key;
    if new_track {
        art_state.key = key;
        art_state.hash = 0;
        art_state.since = Instant::now();
    }
    let art = if let Some(p) = &props {
        if new_track || recheck || art_state.since.elapsed() < Duration::from_secs(8) {
            match read_art(p.Thumbnail().ok()) {
                Some(bytes) => {
                    let h = fnv(&bytes);
                    if h == art_state.hash && !new_track {
                        ArtUpdate::Unchanged
                    } else {
                        art_state.hash = h;
                        match crate::wic::decode_artwork(&bytes, 128) {
                            Some(bmp) => ArtUpdate::New(bmp),
                            None if new_track => ArtUpdate::None,
                            None => ArtUpdate::Unchanged,
                        }
                    }
                }
                None if new_track => ArtUpdate::None,
                None => ArtUpdate::Unchanged,
            }
        } else {
            ArtUpdate::Unchanged
        }
    } else if new_track {
        ArtUpdate::None
    } else {
        ArtUpdate::Unchanged
    };

    let can_seek = s
        .GetPlaybackInfo()
        .ok()
        .and_then(|p| p.Controls().ok())
        .and_then(|c| c.IsPlaybackPositionEnabled().ok())
        .unwrap_or(false);
    let (position_ms, duration_ms, start_ms) = match s.GetTimelineProperties() {
        Ok(t) => {
            let ms = |r: windows::core::Result<windows::Foundation::TimeSpan>| {
                r.map(|v| v.Duration / 10_000).unwrap_or(0)
            };
            let (start, end, pos) = (ms(t.StartTime()), ms(t.EndTime()), ms(t.Position()));
            let dur = (end - start).max(0);
            let mut rel_pos = (pos - start).max(0);
            let last_updated = t
                .LastUpdatedTime()
                .ok()
                .map(|d| d.UniversalTime)
                .unwrap_or(0);
            if playing && last_updated > 0 {
                let elapsed_ms = (now_utc_100ns() - last_updated) / 10_000;
                if elapsed_ms > 0 && elapsed_ms < 24 * 3600 * 1000 {
                    rel_pos = rel_pos.saturating_add(elapsed_ms);
                }
            }
            if dur > 0 {
                rel_pos = rel_pos.min(dur);
            }
            (rel_pos, dur, start)
        }
        Err(_) => (0, 0, 0),
    };
    (
        Snapshot {
            has_media: true,
            title,
            artist,
            album,
            playing,
            position_ms,
            duration_ms,
            can_seek,
            art,
            app,
        },
        start_ms,
    )
}

pub fn pause_app(exe_stem: String, done: impl FnOnce(Vec<String>) + Send + 'static) {
    std::thread::spawn(move || {
        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let mut paused = Vec::new();
        if let Some(m) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .ok()
            .and_then(|op| await_op!(op, IPC_TIMEOUT))
        {
            if let Ok(list) = m.GetSessions() {
                for s in list {
                    let id = s
                        .SourceAppUserModelId()
                        .map(|h| h.to_string())
                        .unwrap_or_default();
                    if !id.to_ascii_lowercase().contains(&exe_stem) {
                        continue;
                    }
                    let playing = s
                        .GetPlaybackInfo()
                        .and_then(|i| i.PlaybackStatus())
                        .map(|p| {
                            p == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                        })
                        .unwrap_or(false);
                    if playing
                        && s.TryPauseAsync()
                            .ok()
                            .and_then(|op| await_op!(op, IPC_TIMEOUT))
                            .unwrap_or(false)
                    {
                        paused.push(id);
                    }
                }
            }
        }
        if com_ok {
            unsafe { CoUninitialize() };
        }
        done(paused);
    });
}

pub fn resume_ids(ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        if let Some(m) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .ok()
            .and_then(|op| await_op!(op, IPC_TIMEOUT))
        {
            if let Ok(list) = m.GetSessions() {
                for s in list {
                    let id = s
                        .SourceAppUserModelId()
                        .map(|h| h.to_string())
                        .unwrap_or_default();
                    if ids.contains(&id) {
                        if let Ok(op) = s.TryPlayAsync() {
                            let _ = await_op!(op, IPC_TIMEOUT);
                        }
                    }
                }
            }
        }
        if com_ok {
            unsafe { CoUninitialize() };
        }
    });
}

#[cfg(test)]
mod tests {
    use super::friendly_app_name;

    #[test]
    fn friendly_app_name_recognizes_browsers_and_stems() {
        assert_eq!(friendly_app_name("Chrome"), "Google Chrome");
        assert_eq!(
            friendly_app_name("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"),
            "Google Chrome"
        );
        assert_eq!(friendly_app_name("MSEdge"), "Microsoft Edge");
        assert_eq!(
            friendly_app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(friendly_app_name("vlc.exe"), "vlc");
        assert_eq!(friendly_app_name(""), "Media");
    }
}
