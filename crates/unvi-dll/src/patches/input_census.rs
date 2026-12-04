//! The title's GameInput object, wrapped: the keyboard gamepad (`keyboard_pad`) is
//! answered here, everything else goes to Windows' GameInput unchanged.
//! `UNVI_INPUT_CENSUS=1` also logs each method call and its result.
//!
//! The title imports `GameInputCreate` by ordinal 1 of `GameInput.dll`.

use std::ffi::{CStr, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};

const SLOTS: usize = 22;
const NAMES: [&str; SLOTS] = [
    "QueryInterface",
    "AddRef",
    "Release",
    "GetCurrentTimestamp",
    "GetCurrentReading",
    "GetNextReading",
    "GetPreviousReading",
    "GetTemporalReading",
    "RegisterReadingCallback",
    "RegisterDeviceCallback",
    "RegisterGuideButtonCallback",
    "RegisterKeyboardLayoutCallback",
    "StopCallback",
    "UnregisterCallback",
    "CreateDispatcher",
    "CreateAggregateDevice",
    "FindDeviceFromId",
    "FindDeviceFromObject",
    "FindDeviceFromPlatformHandle",
    "FindDeviceFromPlatformString",
    "EnableOemDeviceSupport",
    "SetFocusPolicy",
];

static CREATE: AtomicUsize = AtomicUsize::new(0);

fn census() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("UNVI_INPUT_CENSUS").is_some())
}

fn keyboard_pad_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(super::keyboard_pad::enabled)
}

#[repr(C)]
struct Proxy {
    vtable: *const *const (),
    inner: *mut c_void,
}

unsafe extern "system" fn forward<const SLOT: usize>(
    this: *const Proxy,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
    g: u64,
    h: u64,
    i: u64,
    j: u64,
) -> u64 {
    static CALLS: Mutex<[u32; SLOTS]> = Mutex::new([0; SLOTS]);
    let inner = unsafe { (*this).inner };
    let method: unsafe extern "system" fn(
        *mut c_void,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
    ) -> u64 = unsafe { std::mem::transmute((*inner.cast::<*const usize>()).add(SLOT).read()) };
    let args = [a, b, c, d, e, f, g];
    let now = || {
        let timestamp: unsafe extern "system" fn(*mut c_void) -> u64 =
            unsafe { std::mem::transmute((*inner.cast::<*const usize>()).add(3).read()) };
        unsafe { timestamp(inner) }
    };
    let pad = keyboard_pad_enabled();
    // A current gamepad reading for any device: a real gamepad first.
    let real_first = SLOT == 4 && b == 0;
    let result = match (pad, real_first) {
        (true, false) => match unsafe { super::keyboard_pad::intercept(SLOT, args, now) } {
            Some(result) => result,
            None => unsafe { method(inner, a, b, c, d, e, f, g, h, i, j) },
        },
        (true, true) => {
            let result = unsafe { method(inner, a, b, c, d, e, f, g, h, i, j) };
            if (result as i32) >= 0 {
                result
            } else {
                unsafe { super::keyboard_pad::intercept(SLOT, args, now) }.unwrap_or(result)
            }
        }
        (false, _) => unsafe { method(inner, a, b, c, d, e, f, g, h, i, j) },
    };
    if pad && SLOT == 9 && (result as i32) >= 0 {
        unsafe { super::keyboard_pad::after_register(args, now()) };
    }
    if !census() {
        return result;
    }
    let count = {
        let mut calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
        calls[SLOT] += 1;
        calls[SLOT]
    };
    if SLOT > 2 && (count <= 3 || count.is_power_of_two()) {
        record(
            Severity::Warning,
            "input-census",
            format!(
                "{} call {count}: args {a:#x} {b:#x} {c:#x} {d:#x} -> {:#010x}",
                NAMES[SLOT], result as u32
            ),
        );
    }
    result
}

macro_rules! forwarders {
    ($($n:literal)*) => { Table([$(forward::<$n> as *const ()),*]) };
}
struct Table([*const (); SLOTS]);
// SAFETY: function addresses only.
unsafe impl Sync for Table {}
static VTABLE: Table = forwarders!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21);

unsafe extern "system" fn game_input_create(out: *mut *mut c_void) -> i32 {
    let create: unsafe extern "system" fn(*mut *mut c_void) -> i32 =
        unsafe { std::mem::transmute(CREATE.load(Ordering::Acquire)) };
    let hr = unsafe { create(out) };
    record(
        Severity::Info,
        "input-census",
        format!("GameInputCreate -> {hr:#010x}"),
    );
    if hr >= 0 && !out.is_null() {
        let inner = unsafe { out.read() };
        let proxy = Box::into_raw(Box::new(Proxy {
            vtable: VTABLE.0.as_ptr(),
            inner,
        }));
        unsafe { out.write(proxy.cast()) };
    }
    hr
}

/// The IAT slot of `dll`'s import by `ordinal`.
unsafe fn ordinal_import(host: *const u8, dll: &[u8], ordinal: u16) -> Option<*mut *mut c_void> {
    let at = |offset: usize| unsafe { host.add(offset) };
    let read32 = |offset: usize| unsafe { at(offset).cast::<u32>().read_unaligned() } as usize;
    let pe = read32(0x3c);
    let imports = read32(pe + 24 + 0x78);
    let mut descriptor = imports;
    while imports != 0 && read32(descriptor + 12) != 0 {
        let name = unsafe { CStr::from_ptr(at(read32(descriptor + 12)).cast()) }.to_bytes();
        if name.eq_ignore_ascii_case(dll) {
            let lookup = match read32(descriptor) {
                0 => read32(descriptor + 16),
                table => table,
            };
            let iat = read32(descriptor + 16);
            for index in 0.. {
                let entry = unsafe { at(lookup + index * 8).cast::<u64>().read_unaligned() };
                if entry == 0 {
                    break;
                }
                if entry >> 63 == 1 && entry as u16 == ordinal {
                    return Some(at(iat + index * 8).cast_mut().cast());
                }
            }
        }
        descriptor += 20;
    }
    None
}

/// # Safety
/// `host` is the mapped title image with its imports bound; no title thread runs yet.
pub(super) unsafe fn install(host: *const u8) {
    if !census() && !keyboard_pad_enabled() {
        return;
    }
    let Some(slot) = (unsafe { ordinal_import(host, b"GameInput.dll", 1) }) else {
        record(
            Severity::Warning,
            "input-census",
            "GameInput.dll ordinal 1 not imported",
        );
        return;
    };
    let current = unsafe { slot.read() };
    CREATE.store(current as usize, Ordering::Release);
    if let Err(error) =
        unsafe { unvi_hooks::install_global_iat(slot, current, game_input_create as *mut c_void) }
    {
        record(
            Severity::Error,
            "input-census",
            format!("hook failed: {error}"),
        );
    }
}
