use std::ffi::c_void;
use std::time::Duration;

// The Quick Settings Energy Saver tile publishes this Windows power state.
// Older builds without the state fail the read and leave the UI untouched.
const ENERGY_SAVER_OVERRIDE: u64 = 0x41c6013da3bc3075;
const FORCE_ON: u32 = 1;
const FORCE_OFF: u32 = 2;

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryWnfStateData(
        name: *const u64,
        type_id: *const c_void,
        scope: *const c_void,
        stamp: *mut u32,
        data: *mut u32,
        size: *mut u32,
    ) -> i32;
    fn NtUpdateWnfStateData(
        name: *const u64,
        data: *const u32,
        size: u32,
        type_id: *const c_void,
        scope: *const c_void,
        stamp: u32,
        check_stamp: u32,
    ) -> i32;
}

fn override_state() -> Option<(u32, u32)> {
    let mut value = 0;
    let mut stamp = 0;
    let mut size = 4;
    let result = unsafe {
        NtQueryWnfStateData(
            &ENERGY_SAVER_OVERRIDE,
            std::ptr::null(),
            std::ptr::null(),
            &mut stamp,
            &mut value,
            &mut size,
        )
    };
    (result == 0 && size == 4 && value <= FORCE_OFF).then_some((value, stamp))
}

fn write_override(value: u32, stamp: u32) -> bool {
    unsafe {
        NtUpdateWnfStateData(
            &ENERGY_SAVER_OVERRIDE,
            &value,
            4,
            std::ptr::null(),
            std::ptr::null(),
            stamp,
            1,
        ) == 0
    }
}

pub fn toggle() -> Option<bool> {
    let (previous, stamp) = override_state()?;
    let before = crate::sys::energy_saver_status()?;
    let target = !before;
    let value = if target { FORCE_ON } else { FORCE_OFF };
    if !write_override(value, stamp) {
        return None;
    }
    for _ in 0..16 {
        if crate::sys::energy_saver_status() == Some(target) {
            return Some(target);
        }
        std::thread::sleep(Duration::from_millis(45));
    }
    // Do not leave an ineffective override, or replace a concurrent user change.
    if override_state() == Some((value, stamp.wrapping_add(1))) {
        let _ = write_override(previous, stamp.wrapping_add(1));
    }
    None
}
