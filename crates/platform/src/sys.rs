use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Once;
use windows::core::{w, GUID};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    GetSystemPowerStatus, PowerSettingRegisterNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
    POWERBROADCAST_SETTING, SYSTEM_POWER_STATUS,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE, SM_REMOTESESSION,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conditions {
    pub transparency: bool,
    pub battery_saver: bool,
    pub remote_session: bool,
}

const ENERGY_SAVER_STATUS: GUID = GUID::from_u128(0x550e8400_e29b_41d4_a716_446655440000);
static ENERGY_STATUS: AtomicU8 = AtomicU8::new(u8::MAX);
static WATCH_ENERGY: Once = Once::new();

unsafe extern "system" fn energy_changed(
    _: *const std::ffi::c_void,
    event: u32,
    setting: *const std::ffi::c_void,
) -> u32 {
    if event == PBT_POWERSETTINGCHANGE {
        if let Some(setting) = (setting as *const POWERBROADCAST_SETTING).as_ref() {
            if setting.PowerSetting == ENERGY_SAVER_STATUS && setting.DataLength >= 4 {
                let state = setting.Data[0];
                if state <= 2 {
                    ENERGY_STATUS.store(state, Ordering::Relaxed);
                }
            }
        }
    }
    0
}

pub(crate) fn energy_saver_status() -> Option<bool> {
    WATCH_ENERGY.call_once(|| {
        let mut subscription = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(energy_changed),
            Context: std::ptr::null_mut(),
        };
        let mut registration = std::ptr::null_mut();
        // This subscription lasts for the desktop process. Older releases
        // leave ENERGY_STATUS unset and continue to use their battery flag.
        unsafe {
            let _ = PowerSettingRegisterNotification(
                &ENERGY_SAVER_STATUS,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE((&mut subscription as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast()),
                &mut registration,
            );
        }
    });
    let energy = ENERGY_STATUS.load(Ordering::Relaxed);
    (energy != u8::MAX).then_some(energy != 0)
}

pub fn battery_saver() -> bool {
    if let Some(active) = energy_saver_status() {
        return active;
    }
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status).is_ok() && status.SystemStatusFlag & 1 != 0 }
}

pub fn conditions() -> Conditions {
    let mut v = 1u32;
    let mut size = 4u32;
    let transparency = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
        .is_err()
            || v != 0
    };
    let remote_session = unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 };
    Conditions {
        transparency,
        battery_saver: battery_saver(),
        remote_session,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryPower {
    Unplugged,
    Charging,
    Full,
    PluggedIn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryStatus {
    pub percent: u8,
    pub power: BatteryPower,
    pub saver: bool,
}

fn battery_reading(ps: &SYSTEM_POWER_STATUS, energy_saver: Option<bool>) -> Option<BatteryStatus> {
    let percent = ps.BatteryLifePercent;
    if ps.BatteryFlag & 128 != 0 || percent > 100 {
        return None;
    }
    let power = match (ps.ACLineStatus, ps.BatteryFlag & 8 != 0, percent) {
        (1, _, 100) => BatteryPower::Full,
        (_, true, _) => BatteryPower::Charging,
        (1, false, _) => BatteryPower::PluggedIn,
        _ => BatteryPower::Unplugged,
    };
    Some(BatteryStatus {
        percent,
        power,
        saver: energy_saver.unwrap_or(ps.SystemStatusFlag & 1 != 0),
    })
}

pub fn battery_status() -> Option<BatteryStatus> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut ps).ok()? };
    battery_reading(&ps, energy_saver_status())
}

pub fn battery() -> Option<(u8, bool)> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut ps).ok()? };
    if ps.BatteryFlag & 128 != 0 || ps.BatteryLifePercent > 100 {
        return None;
    }
    Some((
        ps.BatteryLifePercent,
        ps.BatteryFlag & 8 != 0 || ps.ACLineStatus == 1,
    ))
}

pub fn accent_color() -> Option<[u8; 3]> {
    let mut v: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\DWM"),
            w!("AccentColor"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    Some([
        (v & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        ((v >> 16) & 0xFF) as u8,
    ])
}

pub fn screen_size() -> (i32, i32) {
    if let Some(p) = std::env::var_os("AZR_SCREEN_FILE") {
        if let Ok(text) = std::fs::read_to_string(p) {
            if let Some((w, h)) = text.trim().split_once('x') {
                if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                    return (w, h);
                }
            }
        }
    }
    unsafe {
        (
            GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN),
            GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN),
        )
    }
}

pub fn apps_dark() -> bool {
    let mut v = 1u32;
    let mut size = 4u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
        .is_ok()
    };
    ok && v == 0
}

pub fn screen_luma(points: &[(i32, i32)]) -> Option<f32> {
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    unsafe {
        let dc = GetDC(None);
        if dc.is_invalid() {
            return None;
        }
        let (mut sum, mut n) = (0.0f32, 0u32);
        for (x, y) in points {
            let c = GetPixel(dc, *x, *y).0;
            if c == 0xFFFF_FFFF {
                continue;
            }
            let (r, g, b) = (
                (c & 0xFF) as f32,
                ((c >> 8) & 0xFF) as f32,
                ((c >> 16) & 0xFF) as f32,
            );
            sum += (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
            n += 1;
        }
        ReleaseDC(None, dc);
        (n > 0).then(|| sum / n as f32)
    }
}

pub fn cpu_times() -> Option<(u64, u64)> {
    use windows::Win32::Foundation::FILETIME;
    let (mut idle, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        windows::Win32::System::Threading::GetSystemTimes(
            Some(&mut idle),
            Some(&mut kernel),
            Some(&mut user),
        )
        .ok()?
    };
    let v = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    Some((v(idle), v(kernel) + v(user)))
}

pub fn memory_load() -> Option<u8> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut m).ok()? };
    Some(m.dwMemoryLoad.min(100) as u8)
}

pub fn utc_offset_min() -> i32 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let mut tz = TIME_ZONE_INFORMATION::default();
    let r = unsafe { GetTimeZoneInformation(&mut tz) };
    let dst = if r == 2 {
        tz.DaylightBias
    } else {
        tz.StandardBias
    };
    -(tz.Bias + dst)
}

static TRIM_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn trim_memory() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub fn trim_later(ms: u64) {
    use std::sync::atomic::Ordering;
    let gen = TRIM_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let _ = std::thread::Builder::new()
        .name("Azr-trim".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            if TRIM_GEN.load(Ordering::Relaxed) == gen {
                trim_memory();
            }
        });
}

#[cfg(test)]
mod battery_tests {
    use super::*;

    #[test]
    fn distinguishes_charging_full_idle_and_unplugged() {
        let state = |percent, flags, ac| {
            battery_reading(
                &SYSTEM_POWER_STATUS {
                    BatteryFlag: flags,
                    BatteryLifePercent: percent,
                    ACLineStatus: ac,
                    SystemStatusFlag: 1,
                    ..Default::default()
                },
                None,
            )
        };
        assert_eq!(state(67, 8, 1).unwrap().power, BatteryPower::Charging);
        assert_eq!(state(100, 8, 1).unwrap().power, BatteryPower::Full);
        assert_eq!(state(80, 0, 1).unwrap().power, BatteryPower::PluggedIn);
        assert_eq!(state(100, 0, 0).unwrap().power, BatteryPower::Unplugged);
        assert!(state(71, 0, 0).unwrap().saver);
        assert!(state(255, 128, 0).is_none());
    }
}
