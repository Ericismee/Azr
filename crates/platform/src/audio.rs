use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use windows::core::{implement, Interface, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, AudioSessionStateActive, EDataFlow, ERole, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    ISimpleAudioVolume, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

static LEVEL: AtomicU32 = AtomicU32::new(0);
static MUTED: AtomicBool = AtomicBool::new(false);
static AVAILABLE: AtomicBool = AtomicBool::new(false);
static NAME: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn output_name() -> String {
    NAME.lock().map(|g| g.clone()).unwrap_or_default()
}

fn read_name(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<String> {
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PropVariantToStringAlloc,
    };
    use windows::Win32::System::Com::{CoTaskMemFree, STGM_READ};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    const KEY: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    unsafe {
        let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut pv = store.GetValue(&KEY).ok()?;
        let s = PropVariantToStringAlloc(&pv).ok().and_then(|p| {
            let t = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            t
        });
        let _ = PropVariantClear(&mut pv);
        s.filter(|t| !t.is_empty())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Volume {
    pub level: f32,
    pub muted: bool,
    pub available: bool,
}

pub fn latest() -> Volume {
    Volume {
        level: f32::from_bits(LEVEL.load(Ordering::Relaxed)),
        muted: MUTED.load(Ordering::Relaxed),
        available: AVAILABLE.load(Ordering::Relaxed),
    }
}

pub enum Cmd {
    SetLevel(f32),
    SetMuted(bool),
    ToggleMute,
    Refresh,
}

pub struct Audio {
    pub commands: Sender<Cmd>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MixerSession {
    pub pid: u32,
    pub name: String,
    pub image: Option<String>,
    pub level: f32,
    pub muted: bool,
}

pub enum MixerCmd {
    SetLevel { pid: u32, level: f32 },
    SetMuted { pid: u32, muted: bool },
    SetOutput(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct MixerOutput {
    pub id: String,
    pub name: String,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MixerSnapshot {
    pub sessions: Vec<MixerSession>,
    pub outputs: Vec<MixerOutput>,
    pub switch_failed: bool,
}

pub struct Mixer {
    pub commands: Sender<MixerCmd>,
    pub snapshots: Receiver<MixerSnapshot>,
}

windows::core::imp::define_interface!(
    PolicyConfig,
    PolicyConfigVtable,
    0xf8679f50_850a_41cf_9c72_430f290290c8
);

#[repr(C)]
pub struct PolicyConfigVtable {
    base: windows::core::IUnknown_Vtbl,
    // Slots preceding SetDefaultEndpoint in the Windows policy interface.
    unused: [usize; 10],
    set_default_endpoint:
        unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, ERole) -> windows::core::HRESULT,
}

unsafe fn select_output(id: &str) -> windows::core::Result<()> {
    use windows::Win32::Media::Audio::{eCommunications, eMultimedia};
    const CLIENT: windows::core::GUID =
        windows::core::GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    let policy: PolicyConfig = CoCreateInstance(&CLIENT, None, CLSCTX_ALL)?;
    let id: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    for role in [eConsole, eMultimedia, eCommunications] {
        (policy.vtable().set_default_endpoint)(policy.as_raw(), PCWSTR(id.as_ptr()), role).ok()?;
    }
    Ok(())
}

unsafe fn output_id(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<String> {
    let ptr = device.GetId().ok()?;
    let id = ptr.to_string().ok();
    windows::Win32::System::Com::CoTaskMemFree(Some(ptr.0.cast()));
    id
}

unsafe fn enumerate_outputs(enumerator: &IMMDeviceEnumerator) -> Vec<MixerOutput> {
    use windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE;
    let selected = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .ok()
        .and_then(|d| output_id(&d));
    let Ok(devices) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
        return Vec::new();
    };
    let mut outputs: Vec<_> = (0..devices.GetCount().unwrap_or(0))
        .filter_map(|i| {
            let device = devices.Item(i).ok()?;
            let id = output_id(&device)?;
            let name = read_name(&device)?;
            Some(MixerOutput {
                selected: selected.as_ref() == Some(&id),
                id,
                name,
            })
        })
        .collect();
    outputs.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    outputs
}

pub fn session_label(path: &str, pid: u32) -> String {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("App {pid}"))
}

fn process_image(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(path.as_mut_ptr()),
            &mut len,
        )
    };
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(process);
    }
    result.ok()?;
    Some(String::from_utf16_lossy(&path[..len as usize]))
}

unsafe fn enumerate_sessions(
    enumerator: &IMMDeviceEnumerator,
) -> (Vec<MixerSession>, Vec<(u32, ISimpleAudioVolume)>) {
    let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(manager): windows::core::Result<IAudioSessionManager2> =
        device.Activate(CLSCTX_ALL, None)
    else {
        return (Vec::new(), Vec::new());
    };
    let Ok(sessions) = manager.GetSessionEnumerator() else {
        return (Vec::new(), Vec::new());
    };
    let count = sessions.GetCount().unwrap_or(0).clamp(0, 512);
    let mut rows = Vec::new();
    let mut controls = Vec::new();
    for index in 0..count {
        let Ok(control) = sessions.GetSession(index) else {
            continue;
        };
        if control.GetState().ok() != Some(AudioSessionStateActive) {
            continue;
        }
        let Ok(control2): windows::core::Result<IAudioSessionControl2> = control.cast() else {
            continue;
        };
        let Ok(pid) = control2.GetProcessId() else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Ok(volume): windows::core::Result<ISimpleAudioVolume> = control.cast() else {
            continue;
        };
        let level = volume.GetMasterVolume().unwrap_or(1.0).clamp(0.0, 1.0);
        let muted = volume.GetMute().is_ok_and(|m| m.as_bool());
        if !controls.iter().any(|(existing, _)| *existing == pid) {
            let image = process_image(pid);
            let name = session_label(image.as_deref().unwrap_or_default(), pid);
            rows.push(MixerSession {
                pid,
                name,
                image,
                level,
                muted,
            });
        }
        controls.push((pid, volume));
    }
    rows.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.pid.cmp(&b.pid))
    });
    (rows, controls)
}

pub fn spawn_mixer(notify: impl Fn() + Send + Sync + 'static) -> Mixer {
    let (command_tx, command_rx) = channel::<MixerCmd>();
    let (snapshot_tx, snapshot_rx) = channel::<MixerSnapshot>();
    let notify: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(notify);
    std::thread::Builder::new()
        .name("Azr-audio-mixer".into())
        .spawn(move || unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return;
            }
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                crate::log::line("audio-mixer", "enumerator gagal");
                windows::Win32::System::Com::CoUninitialize();
                return;
            };
            let mut controls: Vec<(u32, ISimpleAudioVolume)> = Vec::new();
            let mut next_refresh = std::time::Instant::now();
            let mut switch_failed = false;
            loop {
                match command_rx.recv_timeout(std::time::Duration::from_millis(250)) {
                    Ok(MixerCmd::SetLevel { pid, level }) => {
                        for (session_pid, volume) in &controls {
                            if *session_pid == pid {
                                let v = level.clamp(0.0, 1.0);
                                let _ = volume.SetMasterVolume(v, std::ptr::null());
                                if v > 0.0 {
                                    let _ = volume.SetMute(false, std::ptr::null());
                                }
                            }
                        }
                    }
                    Ok(MixerCmd::SetMuted { pid, muted }) => {
                        for (session_pid, volume) in &controls {
                            if *session_pid == pid {
                                let _ = volume.SetMute(muted, std::ptr::null());
                            }
                        }
                    }
                    Ok(MixerCmd::SetOutput(id)) => {
                        switch_failed = select_output(&id).is_err();
                        next_refresh = std::time::Instant::now();
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                if std::time::Instant::now() >= next_refresh {
                    let (rows, active_controls) = enumerate_sessions(&enumerator);
                    controls = active_controls;
                    let _ = snapshot_tx.send(MixerSnapshot {
                        sessions: rows,
                        outputs: enumerate_outputs(&enumerator),
                        switch_failed,
                    });
                    notify();
                    next_refresh = std::time::Instant::now() + std::time::Duration::from_secs(1);
                }
            }
            drop(controls);
            drop(enumerator);
            windows::Win32::System::Com::CoUninitialize();
        })
        .ok();
    Mixer {
        commands: command_tx,
        snapshots: snapshot_rx,
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolCb {
    notify: Box<dyn Fn() + Send + Sync>,
}

impl IAudioEndpointVolumeCallback_Impl for VolCb_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if !pnotify.is_null() {
            let d = unsafe { &*pnotify };
            LEVEL.store(d.fMasterVolume.to_bits(), Ordering::Relaxed);
            MUTED.store(d.bMuted.as_bool(), Ordering::Relaxed);
            (self.notify)();
        }
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct DevCb {
    tx: Sender<Cmd>,
}

impl IMMNotificationClient_Impl for DevCb_Impl {
    fn OnDeviceStateChanged(
        &self,
        _id: &PCWSTR,
        _state: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            let _ = self.tx.send(Cmd::Refresh);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _id: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

struct Attached {
    ep: IAudioEndpointVolume,
    cb: IAudioEndpointVolumeCallback,
}

impl Drop for Attached {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ep.UnregisterControlChangeNotify(&self.cb);
        }
    }
}

fn attach(
    enumerator: &IMMDeviceEnumerator,
    notify: &std::sync::Arc<dyn Fn() + Send + Sync>,
) -> Option<Attached> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        if let (Some(n), Ok(mut g)) = (read_name(&device), NAME.lock()) {
            *g = n;
        }
        let ep: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
        let n = notify.clone();
        let cb: IAudioEndpointVolumeCallback = VolCb {
            notify: Box::new(move || n()),
        }
        .into();
        ep.RegisterControlChangeNotify(&cb).ok()?;
        if let Ok(v) = ep.GetMasterVolumeLevelScalar() {
            LEVEL.store(v.to_bits(), Ordering::Relaxed);
        }
        if let Ok(m) = ep.GetMute() {
            MUTED.store(m.as_bool(), Ordering::Relaxed);
        }
        Some(Attached { ep, cb })
    }
}

pub fn spawn(notify: impl Fn() + Send + Sync + 'static) -> Audio {
    let (tx, rx) = channel::<Cmd>();
    let tx_dev = tx.clone();
    let notify: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(notify);
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            crate::log::line("audio", "enumerator gagal");
            return;
        };
        let dev_cb: IMMNotificationClient = DevCb { tx: tx_dev }.into();
        let _ = enumerator.RegisterEndpointNotificationCallback(&dev_cb);
        let mut at = attach(&enumerator, &notify);
        AVAILABLE.store(at.is_some(), Ordering::Relaxed);
        notify();
        while let Ok(cmd) = rx.recv() {
            match cmd {
                Cmd::Refresh => {
                    drop(at.take());
                    at = attach(&enumerator, &notify);
                    AVAILABLE.store(at.is_some(), Ordering::Relaxed);
                    notify();
                }
                Cmd::SetLevel(v) => {
                    if let Some(a) = &at {
                        let v = v.clamp(0.0, 1.0);
                        let _ = a.ep.SetMasterVolumeLevelScalar(v, std::ptr::null());
                        if v > 0.0 && MUTED.load(Ordering::Relaxed) {
                            let _ = a.ep.SetMute(false, std::ptr::null());
                        }
                    }
                }
                Cmd::SetMuted(m) => {
                    if let Some(a) = &at {
                        let _ = a.ep.SetMute(m, std::ptr::null());
                    }
                }
                Cmd::ToggleMute => {
                    if let Some(a) = &at {
                        let now = a.ep.GetMute().map(|m| m.as_bool()).unwrap_or(false);
                        let _ = a.ep.SetMute(!now, std::ptr::null());
                    }
                }
            }
        }
    });
    Audio { commands: tx }
}

#[cfg(test)]
mod mixer_tests {
    use super::session_label;

    #[test]
    fn session_labels_use_executable_stem_and_fallback_to_pid() {
        assert_eq!(session_label(r"C:\Apps\Brave\brave.exe", 42), "brave");
        assert_eq!(session_label("", 42), "App 42");
    }
}
