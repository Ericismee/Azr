use windows::core::{w, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};

const KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops");

fn binary(subkey: &str, value: PCWSTR) -> Option<Vec<u8>> {
    unsafe {
        let k = HSTRING::from(subkey);
        let mut size = 0u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            &k,
            value,
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut size),
        )
        .is_err()
            || size == 0
        {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        RegGetValueW(
            HKEY_CURRENT_USER,
            &k,
            value,
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        buf.truncate(size as usize);
        Some(buf)
    }
}

fn guid_text(b: &[u8]) -> String {
    format!(
        "{{{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn name_of(guid: &str) -> Option<String> {
    unsafe {
        let sub = HSTRING::from(format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops\\Desktops\\{guid}"));
        let mut size = 0u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            &sub,
            w!("Name"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
        .is_err()
            || size < 4
        {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        RegGetValueW(
            HKEY_CURRENT_USER,
            &sub,
            w!("Name"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
    }
}

pub struct Desktop {
    pub name: String,
    pub id: GUID,
}

pub fn desktop_list() -> (Vec<Desktop>, usize) {
    let ids = binary(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops",
        w!("VirtualDesktopIDs"),
    )
    .unwrap_or_default();
    let cur = binary(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops",
        w!("CurrentVirtualDesktop"),
    );
    let _ = KEY;
    let mut names = Vec::new();
    let mut idx = 0;
    for (i, c) in ids.chunks_exact(16).enumerate() {
        let g = guid_text(c);
        if cur
            .as_deref()
            .map(|b| b.len() >= 16 && &b[..16] == c)
            .unwrap_or(false)
        {
            idx = i;
        }
        let bytes: [u8; 16] = c.try_into().expect("desktop GUID is 16 bytes");
        let id = GUID::from_u128(u128::from_be_bytes([
            bytes[3], bytes[2], bytes[1], bytes[0], bytes[5], bytes[4], bytes[7], bytes[6],
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]));
        names.push(Desktop {
            name: name_of(&g).unwrap_or_else(|| format!("Desktop {}", i + 1)),
            id,
        });
    }
    if names.is_empty() {
        names.push(Desktop {
            name: "Desktop 1".to_string(),
            id: GUID::zeroed(),
        });
    }
    (names, idx)
}

pub fn list() -> (Vec<String>, usize) {
    let (desktops, current) = desktop_list();
    (
        desktops.into_iter().map(|desktop| desktop.name).collect(),
        current,
    )
}

pub fn window_desktops(windows: impl IntoIterator<Item = isize>) -> Vec<(isize, GUID)> {
    let Ok(manager): windows::core::Result<IVirtualDesktopManager> =
        (unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_INPROC_SERVER) })
    else {
        return Vec::new();
    };
    windows
        .into_iter()
        .filter_map(|window| {
            let id = unsafe { manager.GetWindowDesktopId(HWND(window as *mut _)) }.ok()?;
            Some((window, id))
        })
        .collect()
}
