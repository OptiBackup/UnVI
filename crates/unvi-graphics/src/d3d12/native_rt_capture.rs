//! Bounded diagnostics for the two observed native render-target contracts.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_FAIL, E_POINTER};
use windows_sys::core::HRESULT;

use super::{
    com::OwnedInterface, fence::NativeFence, native_sync, texture_upload, xbox_abi, xbox_lists,
};

struct Sample {
    _source: OwnedInterface,
    readback: texture_upload::Rgba8Readback,
    layout: u32,
    before: bool,
    frame: u64,
    pipeline: Option<usize>,
    reported: bool,
}

#[derive(Default)]
struct State {
    started: BTreeSet<(u32, u64)>,
    open: BTreeMap<(usize, usize), (u64, Option<usize>)>,
    lists: BTreeMap<usize, Vec<Sample>>,
    display_targets: BTreeMap<usize, usize>,
}

static PRESENT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Keep the diagnostic paired with the observed title presentation sequence.
pub fn presented(sequence: u64) {
    PRESENT_SEQUENCE.store(sequence, Ordering::Relaxed);
}

fn capture_window(sequence: u64) -> Option<u64> {
    match sequence {
        0 => Some(0),
        480..=499 => Some(480),
        600..=619 => Some(600),
        720..=739 => Some(720),
        _ => None,
    }
}

// Native D3D12 objects are free-threaded; access and ownership are serialized.
unsafe impl Send for State {}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("UNVI_CAPTURE_RT_CONTRACT").is_some())
}

/// The caller owns an open DIRECT list and has established COMMON at this boundary.
pub(super) unsafe fn capture(list: *mut c_void, resource: usize, layout: u32, before: bool) {
    unsafe { capture_at_state(list, resource, layout, before, 0) };
}

/// Remember only the exact display RTV, never other render targets.
pub fn bind_targets(list: usize, handles: &[usize]) {
    if !enabled() {
        return;
    }
    let resource = match handles {
        [handle] => super::native_present_startup::display_for_rtv(*handle),
        _ => None,
    };
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    state.display_targets.remove(&list);
    if let Some(resource) = resource {
        state.display_targets.insert(list, resource);
    }
}

/// # Safety
/// The title owns the open DIRECT list, its exact display RTV is bound and
/// remains in RENDER_TARGET, and the original three-vertex draw is about to run or has returned.
pub unsafe fn capture_display_draw(list: *mut c_void, before: bool) {
    if !enabled()
        || !super::xbox_lists::recorded_pipeline(list as usize).is_some_and(|pso| pso != 0)
    {
        return;
    }
    let resource = state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .display_targets
        .get(&(list as usize))
        .copied();
    if let Some(resource) = resource {
        unsafe { capture_at_state(list, resource, 3, before, 4) };
    }
}

unsafe fn capture_at_state(
    list: *mut c_void,
    resource: usize,
    layout: u32,
    before: bool,
    current: u32,
) {
    if !enabled() {
        return;
    }
    let device = native_sync::title_device();
    let Some(source) = NonNull::new(resource as *mut c_void) else {
        return;
    };
    if device.is_null() {
        return;
    }
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    let key = (list as usize, resource);
    let (frame, pipeline) = if before {
        let frame = PRESENT_SEQUENCE.load(Ordering::Relaxed);
        let Some(window) = capture_window(frame) else {
            return;
        };
        if !state.started.insert((layout, window)) {
            return;
        }
        (frame, xbox_lists::recorded_pipeline(list as usize))
    } else {
        let Some(sample) = state.open.remove(&key) else {
            return;
        };
        sample
    };
    let source = unsafe { OwnedInterface::retain(source) };
    let barrier: unsafe extern "system" fn(*mut c_void, u32, *const [u64; 4]) =
        unsafe { std::mem::transmute(xbox_abi::native_list_method(list, 26)) };
    unsafe {
        barrier(
            list,
            1,
            &xbox_lists::legacy_transition(resource, current, 0x800),
        )
    };
    let sample = unsafe { texture_upload::record_rgba8_readback(device, list, source.as_ptr()) };
    unsafe {
        barrier(
            list,
            1,
            &xbox_lists::legacy_transition(resource, 0x800, current),
        )
    };
    match sample {
        Ok(readback) => {
            if before {
                state.open.insert(key, (frame, pipeline));
            }
            state.lists.entry(list as usize).or_default().push(Sample {
                _source: source,
                readback,
                layout,
                before,
                frame,
                pipeline,
                reported: false,
            });
        }
        Err(hr) => record(
            Severity::Warning,
            "native-rt-capture",
            format!("record failed layout={layout:#x} hr={hr:#010x}"),
        ),
    }
}

pub(super) fn discard_list(list: usize) {
    if !enabled() {
        return;
    }
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    state.lists.remove(&list);
    state.display_targets.remove(&list);
    state.open.retain(|(owner, _), _| *owner != list);
}

/// # Safety
/// The lists have just been submitted and cannot reset before this hook returns.
pub unsafe fn after_submit(
    device: *mut c_void,
    queue: *mut c_void,
    lists: &[*mut c_void],
) -> Result<(), HRESULT> {
    if !enabled() {
        return Ok(());
    }
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    if !lists
        .iter()
        .any(|list| state.lists.contains_key(&(*list as usize)))
    {
        return Ok(());
    }
    let queue_ref = unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_POINTER)?) };
    let fence = unsafe { NativeFence::create(device, 0, 0) }?;
    let hr = unsafe { fence.signal_on(queue, 1) };
    // shortcut: synchronous wait only for the bounded diagnostic lists; normal submissions never wait here.
    let deadline = Instant::now() + Duration::from_secs(10);
    if hr >= 0 {
        while fence.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    if hr < 0 || fence.completed_value() != 1 {
        // The caller aborts on failure; do not release in-flight references.
        std::mem::forget(fence);
        std::mem::forget(queue_ref);
        return Err(if hr < 0 { hr } else { E_FAIL });
    }
    for list in lists {
        if let Some(samples) = state.lists.get_mut(&(*list as usize)) {
            for sample in samples.iter_mut().filter(|sample| !sample.reported) {
                let result = unsafe { sample.readback.inspect() };
                record(
                    Severity::Info,
                    "native-rt-capture",
                    format!(
                        "list={:p} resource={:p} layout={:#x} before={} frame={} pso={:x?} fence=1 readback={result:?}",
                        *list,
                        sample._source.as_ptr(),
                        sample.layout,
                        sample.before,
                        sample.frame,
                        sample.pipeline
                    ),
                );
                sample.reported = true;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_only_bounded_late_windows() {
        assert_eq!(capture_window(0), Some(0));
        assert_eq!(capture_window(479), None);
        assert_eq!(capture_window(480), Some(480));
        assert_eq!(capture_window(499), Some(480));
        assert_eq!(capture_window(500), None);
        assert_eq!(capture_window(600), Some(600));
        assert_eq!(capture_window(720), Some(720));
        assert_eq!(capture_window(740), None);
    }
}
