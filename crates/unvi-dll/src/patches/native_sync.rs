//! Redirect the title's marker table and its two known write callsites.

use std::ffi::c_void;

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::Pattern;

use super::native_shaders::allocate_thunk;

const ALLOC: &str =
    "B9 D8 00 00 00 BA 04 00 00 00 E8 AD AA BD FF C5 F8 57 C0 C5 FC 11 80 A0 00 00 00";
const WRITE_A: &str =
    "4C 8B 17 48 89 F9 48 89 C2 41 89 F0 45 31 C9 C7 44 24 20 00 00 00 00 41 FF 92 38 02 00 00 90";
const WRITE_B: &str =
    "4C 8B 13 48 89 D9 48 89 C2 41 89 F0 45 31 C9 C7 44 24 20 00 00 00 00 41 FF 92 38 02 00 00 90";

unsafe extern "system" fn allocate(size: usize, alignment: usize) -> *mut u8 {
    match unsafe { unvi_graphics::d3d12::native_sync::allocate_table(size, alignment) } {
        Ok(pointer) => pointer,
        Err(hr) => {
            record(
                Severity::Error,
                "native-sync",
                format!("native marker allocation failed: {hr:#010x}"),
            );
            unvi_diagnostics::abort();
        }
    }
}

unsafe extern "system" fn write(
    list: *mut c_void,
    address: u64,
    value: u32,
    flush: u32,
    flags: u32,
) {
    match unsafe {
        unvi_graphics::d3d12::native_sync::write_marker(list, address, value, flush, flags)
    } {
        Ok(()) => record(
            Severity::Info,
            "native-sync",
            format!("GPU marker queued address={address:#x} value={value:#x}"),
        ),
        Err(hr) => {
            record(
                Severity::Error,
                "native-sync",
                format!(
                    "GPU marker failed list={list:p} address={address:#x} value={value:#x}: {hr:#010x}"
                ),
            );
            unvi_diagnostics::abort();
        }
    }
}

pub(super) fn call_bytes(address: usize, target: usize, len: usize) -> Option<Vec<u8>> {
    if len < 5 {
        return None;
    }
    let relative = i32::try_from(target as i64 - (address as i64 + 5)).ok()?;
    let mut bytes = vec![0x90; len];
    bytes[0] = 0xe8;
    bytes[1..5].copy_from_slice(&relative.to_le_bytes());
    Some(bytes)
}

/// # Safety
/// Called before title threads start. All sites are installed together so
/// the native allocation cannot be passed to the original Xbox write call.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let mut writes = Vec::new();
    for (signature, offset, len, target) in [
        (ALLOC, 10, 5, allocate as *const () as usize),
        (WRITE_A, 23, 7, write as *const () as usize),
        (WRITE_B, 23, 7, write as *const () as usize),
    ] {
        let pattern = Pattern::parse(signature).expect("built-in marker pattern");
        let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
            return Vec::new();
        };
        let [start] = matches[..] else {
            record(
                Severity::Warning,
                "native-sync",
                format!("marker hook expected one match, got {}", matches.len()),
            );
            return Vec::new();
        };
        let address = start + offset;
        let Some(thunk) = (unsafe { allocate_thunk(address, target) }) else {
            return Vec::new();
        };
        let Some(bytes) = call_bytes(address, thunk, len) else {
            return Vec::new();
        };
        writes.push((address, bytes));
    }
    let mut patches = Vec::new();
    for (address, bytes) in writes {
        match unsafe { write_bytes(address, &bytes) } {
            Ok(patch) => patches.push(patch),
            Err(error) => {
                record(
                    Severity::Error,
                    "native-sync",
                    format!("marker hook installation: {error}"),
                );
                for patch in patches.into_iter().rev() {
                    if unsafe { patch.restore() }.is_err() {
                        unvi_diagnostics::abort();
                    }
                }
                return Vec::new();
            }
        }
    }
    record(
        Severity::Info,
        "native-sync",
        "installed native marker table and two title writes",
    );
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_marker_hook_offsets() {
        assert_eq!(ALLOC.split_whitespace().nth(10), Some("E8"));
        for pattern in [WRITE_A, WRITE_B] {
            let bytes: Vec<_> = pattern.split_whitespace().collect();
            assert_eq!(&bytes[23..30], &["41", "FF", "92", "38", "02", "00", "00"]);
        }
        assert_eq!(
            call_bytes(0x1000, 0x2000, 7),
            Some(vec![0xe8, 0xfb, 0xf, 0, 0, 0x90, 0x90])
        );
        assert!(call_bytes(0x1000, 0x1_0000_0000, 7).is_none());
    }
}
