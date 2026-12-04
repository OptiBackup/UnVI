//! A gamepad driven by the keyboard, added to Windows' GameInput.
//!
//! A console title waits for a gamepad (its first screen ties the first pad
//! that presses a button to the user) and reads the keyboard only as a
//! keyboard. On a PC without a controller nothing would ever reach it, so
//! UnVI adds one gamepad of its own whose buttons and sticks come from the
//! keyboard while the title's window has focus. Real devices (gamepads and the
//! keyboard itself) still come from GameInput unchanged. Device and reading
//! layouts follow what the title expects from a GameInput gamepad.
//! `UNVI_KEYBOARD_PAD=0` turns it off.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use unvi_diagnostics::{Severity, record};

const S_OK: i32 = 0;
const READING_NOT_FOUND: i32 = 0x838A_0003_u32 as i32;
const REFERENCE_TOO_OLD: i32 = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;

// Gamepad buttons, as GameInput numbers them.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

/// Virtual key -> button (arrows on the D-pad). Sticks:
/// W/A/S/D left, I/J/K/L right; triggers Z (left) and C (right).
const BUTTONS: [(i32, u32); 21] = [
    (0x1B, MENU), // Esc
    (0x09, VIEW), // Tab
    (0x0D, A),    // Enter
    (0xA0, A),    // left Shift
    (0x08, B),    // Backspace
    (b'O' as i32, B),
    (b'X' as i32, X),
    (0x20, X), // Space
    (b'Y' as i32, Y),
    (b'1' as i32, UP),
    (b'2' as i32, DOWN),
    (b'3' as i32, LEFT),
    (b'4' as i32, RIGHT),
    (0x26, UP), // arrow keys
    (0x28, DOWN),
    (0x25, LEFT),
    (0x27, RIGHT),
    (b'Q' as i32, LEFT_SHOULDER),
    (b'E' as i32, RIGHT_SHOULDER),
    (b'F' as i32, LEFT_STICK),
    (b'H' as i32, RIGHT_STICK),
];

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(key: i32) -> i16;
    fn GetForegroundWindow() -> *mut c_void;
    fn GetWindowThreadProcessId(window: *mut c_void, process: *mut u32) -> u32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcessId() -> u32;
}

/// `GameInputGamepadState`.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

fn down(key: i32) -> bool {
    (unsafe { GetAsyncKeyState(key) }) < 0
}

/// The keyboard as a pad, only while one of this process's windows has focus.
fn pad_state() -> PadState {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    if process != unsafe { GetCurrentProcessId() } {
        return PadState::default();
    }
    let axis = |negative: i32, positive: i32| {
        f32::from(i8::from(down(positive)) - i8::from(down(negative)))
    };
    let buttons = BUTTONS
        .iter()
        .filter(|(key, _)| down(*key))
        .fold(0, |all, (_, button)| all | button);
    PadState {
        buttons,
        left_trigger: f32::from(u8::from(down(b'Z' as i32))),
        right_trigger: f32::from(u8::from(down(b'C' as i32))),
        left_x: axis(b'A' as i32, b'D' as i32),
        left_y: axis(b'S' as i32, b'W' as i32),
        right_x: axis(b'J' as i32, b'L' as i32),
        right_y: axis(b'K' as i32, b'I' as i32),
    }
}

/// `GameInputDeviceInfo` as far as titles read it; the title reads `id` (+0x20).
#[repr(C)]
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    rest: [u64; 26],
}
const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

const fn device_id() -> [u8; 32] {
    let mut id = [0u8; 32];
    let name = b"unvi-keyboard-pad";
    let mut i = 0;
    while i < name.len() {
        id[i] = name[i];
        i += 1;
    }
    id
}

static INFO: DeviceInfo = DeviceInfo {
    size: size_of::<DeviceInfo>() as u32,
    vendor: 0,
    product: 0,
    revision: 0,
    interface: 0,
    collection: 0,
    usage: [0; 2],
    versions: [0; 8],
    id: device_id(),
    root_id: device_id(),
    family: 0,
    capabilities: 0,
    supported_input: GAMEPAD_KIND,
    rumble_motors: 0,
    rest: [0; 26],
};

#[repr(C)]
struct Device {
    vtable: *const *const (),
}
// SAFETY: a static object of function pointers.
unsafe impl Sync for Device {}

struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

unsafe extern "system" fn static_ref(_: *const c_void) -> u32 {
    1
}
unsafe extern "system" fn no_interface(
    _: *const c_void,
    _: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        unsafe { out.write(std::ptr::null_mut()) };
    }
    E_NOINTERFACE
}
unsafe extern "system" fn device_info(_: *const Device) -> *const DeviceInfo {
    &INFO
}
unsafe extern "system" fn device_status(_: *const Device) -> u32 {
    STATUS_CONNECTED
}
/// What the pad cannot do (battery, haptics, force feedback, raw access...).
unsafe extern "system" fn unsupported(_: *const Device) -> i32 {
    0x8000_4001_u32 as i32
}
/// No motors: rumble requests are accepted and have no effect.
unsafe extern "system" fn set_rumble(_: *const Device, _: *const c_void) {}

static DEVICE_TABLE: Table<21> = Table([
    no_interface as *const (),
    static_ref as *const (),
    static_ref as *const (),
    device_info as *const (),   // 0x18
    device_status as *const (), // 0x20
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    set_rumble as *const (), // 0x50
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
    unsupported as *const (),
]);

static PAD: Device = Device {
    vtable: DEVICE_TABLE.0.as_ptr(),
};

fn pad() -> *const c_void {
    (&raw const PAD).cast()
}

/// One reading of the pad; counted, freed at its last release.
#[repr(C)]
struct Reading {
    vtable: *const *const (),
    refs: AtomicU32,
    sequence: u64,
    timestamp: u64,
    state: PadState,
}

unsafe extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}
unsafe extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
unsafe extern "system" fn input_kind(_: *const Reading) -> u32 {
    GAMEPAD_KIND
}
unsafe extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    if kind & GAMEPAD_KIND != 0 {
        unsafe { (*this).sequence }
    } else {
        0
    }
}
unsafe extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    unsafe { (*this).timestamp }
}
unsafe extern "system" fn reading_device(_: *const Reading, out: *mut *const c_void) {
    if !out.is_null() {
        unsafe { out.write(pad()) };
    }
}
/// Kinds the pad does not have: no count, no state.
unsafe extern "system" fn nothing(_: *const c_void) -> usize {
    0
}
unsafe extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    if out.is_null() {
        return false;
    }
    unsafe { out.write((*this).state) };
    true
}

static READING_TABLE: Table<25> = Table([
    no_interface as *const (),
    reading_add_ref as *const (),
    reading_release as *const (),
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    nothing as *const (),           // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),
    nothing as *const (),
    nothing as *const (),
    nothing as *const (),
    nothing as *const (),
    nothing as *const (), // 0x70 keys
    nothing as *const (), // 0x78
    nothing as *const (), // 0x80 mouse
    nothing as *const (), // 0x88 touch
    nothing as *const (),
    nothing as *const (),       // 0x98 motion
    nothing as *const (),       // 0xa0 arcade stick
    nothing as *const (),       // 0xa8 flight stick
    gamepad_state as *const (), // 0xb0
    nothing as *const (),       // 0xb8 racing wheel
    nothing as *const (),       // 0xc0 UI navigation
]);

/// The newest reading: a new one, with the next sequence number, when the state changed.
struct Latest {
    sequence: u64,
    state: PadState,
    timestamp: u64,
}
static LATEST: Mutex<Latest> = Mutex::new(Latest {
    sequence: 0,
    state: PadState {
        buttons: 0,
        left_trigger: 0.0,
        right_trigger: 0.0,
        left_x: 0.0,
        left_y: 0.0,
        right_x: 0.0,
        right_y: 0.0,
    },
    timestamp: 0,
});

fn current(now: u64) -> *mut Reading {
    let state = pad_state();
    let mut latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    if latest.sequence == 0 || latest.state != state {
        latest.sequence += 1;
        latest.state = state;
        latest.timestamp = now;
    }
    Box::into_raw(Box::new(Reading {
        vtable: READING_TABLE.0.as_ptr(),
        refs: AtomicU32::new(1),
        sequence: latest.sequence,
        timestamp: latest.timestamp,
        state: latest.state,
    }))
}

fn is_ours(reading: u64) -> bool {
    reading != 0 && unsafe { (*(reading as *const Reading)).vtable } == READING_TABLE.0.as_ptr()
}

pub(super) fn enabled() -> bool {
    std::env::var("UNVI_KEYBOARD_PAD").map_or(true, |value| value != "0")
}

static ANNOUNCED: AtomicU64 = AtomicU64::new(0);

/// `GameInputDeviceCallback`.
type DeviceCallback = unsafe extern "system" fn(u64, *mut c_void, *const c_void, u64, u32, u32);

/// The title's call to IGameInput method `slot`, answered here when it concerns the
/// pad; `None` passes it to Windows. `now` reads GameInput's timestamp.
///
/// # Safety
/// The arguments are the title's, in the method's order.
pub(super) unsafe fn intercept(slot: usize, args: [u64; 7], now: impl Fn() -> u64) -> Option<u64> {
    match slot {
        // GetCurrentReading(kind, device, out)
        4 => {
            let (kind, device, out) = (args[0] as u32, args[1], args[2] as *mut *mut Reading);
            if kind & GAMEPAD_KIND == 0 || (device != 0 && device != pad() as u64) || out.is_null()
            {
                return None;
            }
            if device == 0 && kind != GAMEPAD_KIND {
                return None;
            }
            unsafe { out.write(current(now())) };
            Some(S_OK as u64)
        }
        // GetNextReading / GetPreviousReading(reference, kind, device, out)
        5 | 6 if is_ours(args[0]) => {
            let out = args[3] as *mut *mut Reading;
            if !out.is_null() {
                unsafe { out.write(std::ptr::null_mut()) };
            }
            let reference = unsafe { &*(args[0] as *const Reading) };
            if slot == 6 {
                return Some(REFERENCE_TOO_OLD as u32 as u64);
            }
            let reading = current(now());
            if unsafe { (*reading).sequence } > reference.sequence && !out.is_null() {
                unsafe { out.write(reading) };
                Some(S_OK as u64)
            } else {
                unsafe { reading_release(reading) };
                Some(READING_NOT_FOUND as u32 as u64)
            }
        }
        _ => None,
    }
}

/// After Windows registered a device callback: the pad is announced as connected
/// when the title asks about gamepads and enumeration.
///
/// # Safety
/// The arguments are the title's `RegisterDeviceCallback` arguments.
pub(super) unsafe fn after_register(args: [u64; 7], now: u64) {
    // (device, kind, status, enumeration, context, callback, token out)
    let (device, kind, status, enumeration) =
        (args[0], args[1] as u32, args[2] as u32, args[3] as u32);
    if kind & GAMEPAD_KIND == 0 || status & STATUS_CONNECTED == 0 || enumeration == 0 {
        return;
    }
    if device != 0 && device != pad() as u64 {
        return;
    }
    let (context, callback, token) = (args[4] as *mut c_void, args[5], args[6] as *const u64);
    if callback == 0 {
        return;
    }
    let callback: DeviceCallback = unsafe { std::mem::transmute(callback as usize) };
    let token = unsafe { token.as_ref() }.copied().unwrap_or(0);
    unsafe { callback(token, context, pad(), now, STATUS_CONNECTED, 0) };
    if ANNOUNCED.fetch_add(1, Ordering::Relaxed) == 0 {
        record(
            Severity::Info,
            "keyboard-pad",
            "keyboard gamepad announced to the title",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_are_counted_and_report_the_pad() {
        let reading = current(7);
        unsafe {
            assert_eq!(input_kind(reading), GAMEPAD_KIND);
            assert_eq!(sequence_number(reading, GAMEPAD_KIND), (*reading).sequence);
            assert_eq!(sequence_number(reading, 0x10), 0);
            let mut device = std::ptr::null();
            reading_device(reading, &mut device);
            assert_eq!(device, pad());
            assert!(is_ours(reading as u64));
            assert_eq!(reading_add_ref(reading), 2);
            assert_eq!(reading_release(reading), 1);
            assert_eq!(reading_release(reading), 0);
            assert_eq!((*device_info(&PAD)).supported_input, GAMEPAD_KIND);
        }
    }
}
