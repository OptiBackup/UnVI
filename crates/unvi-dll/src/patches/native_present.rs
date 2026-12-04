//! Direct title window and presentation callsites.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_graphics::d3d12::native_present::NativePresent;
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};

use super::native_shaders::allocate_thunk;
use super::native_sync::call_bytes;

const WINDOW: &str = "0F B6 15 ? ? ? ? 48 89 C1 FF 15 ? ? ? ? 0F B6 05 ? ? ? ? C5 F8 57 C0";
const PRESENT: &str = "41 8B 54 24 38 49 8B 07 4C 89 F9 4C 8D 84 24 00 01 00 00 4C 8D 8C 24 C0 00 00 00 FF 90 00 01 00 00 89 C1 E8";
const E_NOTIMPL: i32 = 0x80004001u32 as i32;
const E_INVALIDARG: i32 = 0x80070057u32 as i32;
static WINDOW_HANDLE: AtomicUsize = AtomicUsize::new(0);
static SHOW_SLOT: AtomicUsize = AtomicUsize::new(0);
static TITLE_PRESENTS: AtomicU64 = AtomicU64::new(0);

fn capture_frame(sequence: u64, interval: u64) -> bool {
    interval != 0 && (sequence <= 3 || sequence.is_multiple_of(interval))
}

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClientRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
}

thread_local! {
    static SWAP_CHAIN: RefCell<Option<NativePresent>> = const { RefCell::new(None) };
}

unsafe extern "system" fn show_window(hwnd: *mut c_void, command: i32) -> i32 {
    type Show = unsafe extern "system" fn(*mut c_void, i32) -> i32;
    let slot = SHOW_SLOT.load(Ordering::Acquire);
    let show: Show = unsafe { std::mem::transmute(*(slot as *const usize)) };
    let result = unsafe { show(hwnd, command) };
    WINDOW_HANDLE.store(hwnd as usize, Ordering::Release);
    record(
        Severity::Info,
        "native-present",
        format!("title HWND={hwnd:p}"),
    );
    result
}

unsafe extern "system" fn present(
    queue: *mut c_void,
    plane_count: u32,
    planes: *const c_void,
    options: *const c_void,
) -> i32 {
    let hwnd = WINDOW_HANDLE.load(Ordering::Acquire) as *mut c_void;
    if hwnd.is_null() || queue.is_null() || planes.is_null() || plane_count == 0 {
        return E_INVALIDARG;
    }
    // The verified native queue GetDesc returns a 16-byte Windows structure.
    type GetDesc = unsafe extern "system" fn(*mut c_void, *mut [u32; 4]) -> *mut [u32; 4];
    let table = unsafe { *queue.cast::<*const usize>() };
    let get_desc: GetDesc = unsafe { std::mem::transmute(*table.add(18)) };
    let mut desc = [0; 4];
    unsafe { get_desc(queue, &mut desc) };
    if desc[0] != 0 {
        return E_INVALIDARG;
    }
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return E_INVALIDARG;
    }
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width <= 0 || height <= 0 {
        return E_INVALIDARG;
    }
    SWAP_CHAIN.with(|state| {
        let mut state = state.borrow_mut();
        unsafe { unvi_graphics::d3d12::native_present::inspect_planes(plane_count, planes) };
        if state.is_none() && std::env::var_os("UNVI_PRESENT_STARTUP_CLEAR").is_some() {
            if let Some((source, _, _)) = unsafe { unvi_graphics::d3d12::native_present::take_startup_plane(queue, plane_count, planes) } {
                match unsafe { NativePresent::create(hwnd, queue, width as u32, height as u32) } {
                    Ok(mut chain) => {
                        let result = unsafe { chain.present_startup_clear(source) };
                        *state = Some(chain);
                        return result.unwrap_or_else(|hr| {
                            record(Severity::Error, "native-present", format!("startup plane copy failed: {hr:#010x}"));
                            hr
                        });
                    }
                    Err(hr) => return hr,
                }
            }
        }
        if state.is_none() {
            match unsafe { NativePresent::create(hwnd, queue, width as u32, height as u32) } {
                Ok(chain) => {
                    record(Severity::Info, "native-present",
                        format!("DXGI swap chain created {width}x{height}, index={}", chain.current_index()));
                    *state = Some(chain);
                }
                Err(hr) => {
                    record(Severity::Error, "native-present", format!("DXGI creation failed: {hr:#010x}"));
                    return hr;
                }
            }
        }
        if let Some(chain) = state.as_mut() {
            if !chain.owns_queue(queue) {
                record(Severity::Error, "native-present", "present queue differs from swap chain owner");
                return E_INVALIDARG;
            }
            if let Err(hr) = chain.resize(width as u32, height as u32) {
                record(Severity::Error, "native-present", format!("DXGI resize failed: {hr:#010x}"));
                return hr;
            }
        }
        // shortcut: recurring presentation remains opt-in until producer states are tracked.
        let frame = std::env::var_os("UNVI_PRESENT_TITLE_FRAMES")
            .is_some_and(|value| value == "1")
            .then(|| unsafe { unvi_graphics::d3d12::native_present::title_frame_plane(plane_count, planes) })
            .flatten();
        let (Some(chain), Some(frame)) = (state.as_mut(), frame) else {
            record(Severity::Warning, "native-present",
                format!("title present reached: queue={queue:p} planes={plane_count} data={planes:p} options={options:p}; plane layout not presentable"));
            return E_NOTIMPL;
        };
        // shortcut: the plane is presented from RENDER_TARGET, the state the verified
        // startup frame uses; HDR/colour-space options and extra planes are not composed.
        let sequence = TITLE_PRESENTS.fetch_add(1, Ordering::Relaxed) + 1;
        unvi_graphics::d3d12::native_rt_capture::presented(sequence);
        let token = unsafe { unvi_graphics::d3d12::native_present::title_frame_token(planes) };
        let interval = std::env::var("UNVI_CAPTURE_TITLE_INTERVAL").ok()
            .and_then(|value| value.parse::<u64>().ok()).unwrap_or(0);
        let capture = capture_frame(sequence, interval);
        match unsafe { chain.present_verified_rgba8(frame, capture) } {
            Ok((hr, sample)) => {
                if capture {
                    record(Severity::Info, "native-present", format!("title frame sequence={sequence} token={token:#x} source={frame:p} queue={queue:p} hr={hr:#010x} back_readback={sample:?}"));
                }
                hr
            }
            Err(hr) => {
                record(Severity::Error, "native-present", format!("title frame present failed: {hr:#010x}"));
                hr
            }
        }
    })
}

/// # Safety
/// The game is mapped and has not started executing these callsites.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let mut patches = Vec::new();
    for (signature, offset, target) in [
        (WINDOW, 10, show_window as *const () as usize),
        (PRESENT, 27, present as *const () as usize),
    ] {
        let pattern = Pattern::parse(signature).expect("built-in presentation pattern");
        let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
            continue;
        };
        let [start] = matches[..] else {
            record(
                Severity::Warning,
                "native-present",
                format!("expected one callsite, got {}", matches.len()),
            );
            continue;
        };
        let call = start + offset;
        if offset == 10 {
            let slot = unsafe { rip_relative_target(call, 2, 6) };
            SHOW_SLOT.store(slot, Ordering::Release);
        }
        let Some(thunk) = (unsafe { allocate_thunk(call, target) }) else {
            continue;
        };
        let Some(bytes) = call_bytes(call, thunk, 6) else {
            continue;
        };
        match unsafe { write_bytes(call, &bytes) } {
            Ok(patch) => patches.push(patch),
            Err(error) => record(
                Severity::Error,
                "native-present",
                format!("hook failed: {error}"),
            ),
        }
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_callsite_offsets() {
        let window: Vec<_> = WINDOW.split_whitespace().collect();
        let present: Vec<_> = PRESENT.split_whitespace().collect();
        assert_eq!(&window[10..12], &["FF", "15"]);
        assert_eq!(&present[27..33], &["FF", "90", "00", "01", "00", "00"]);
        assert_eq!(std::mem::size_of::<Rect>(), 16);
    }

    #[test]
    fn capture_is_bounded_and_opt_in() {
        assert!(!capture_frame(1, 0));
        assert!(capture_frame(1, 120));
        assert!(capture_frame(3, 120));
        assert!(!capture_frame(4, 120));
        assert!(capture_frame(120, 120));
    }
}
