//! Direct engine callsites for native queue submission and timestamps.

use std::ffi::c_void;

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::Pattern;

use super::native_shaders::allocate_thunk;
use super::native_sync::call_bytes;

const SUBMIT_ONE: &str = "4C 8D 04 C2 48 8B 01 BA 01 00 00 00 C7 44 24 20 00 00 00 00 FF 90 18 01 00 00 90 48 83 C4 28 C3";
const SUBMIT_MANY: &str = "4C 89 F9 44 89 EA 4C 8D 84 24 90 01 00 00 C7 44 24 20 03 00 00 00 FF 90 18 01 00 00 45 85 ED 74 23";
const SIGNAL_OWNER: &str = "48 8B 94 24 98 00 00 00 48 8B B4 24 A0 00 00 00 49 BE 00 00 00 00 01 00 00 00 48 85 D2 74 16 49 8B 07 4C 89 F9 49 89 F0 FF 90 80 00 00 00 89 C1 E8 4B 90 A1 02";
const SIGNAL_CALL_OFFSET: usize = 40;

#[repr(C)]
#[derive(Default)]
struct QueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    node_mask: u32,
}

unsafe fn method(object: *mut c_void, slot: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(slot) }
}

unsafe extern "system" fn signal_owner(queue: *mut c_void, fence: *mut c_void, value: u64) -> i32 {
    type Signal = unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> i32;
    // The title's Xbox slot 16 is Signal; Windows slot 16 writes a timestamp frequency.
    let signal: Signal = unsafe { std::mem::transmute(method(queue, 14)) };
    let hr = unsafe { signal(queue, fence, value) };
    record(
        Severity::Info,
        "native-queue",
        format!("owner Signal queue={queue:p} fence={fence:p} value={value:#x} -> {hr:#010x}"),
    );
    hr
}

unsafe extern "system" fn submit(
    queue: *mut c_void,
    count: u32,
    lists: *const *mut c_void,
    token: u64,
    flags: u32,
) {
    if count == 0 {
        return;
    }
    if queue.is_null() || lists.is_null() || count > 4096 || !matches!(flags, 0 | 3) {
        record(
            Severity::Error,
            "native-queue",
            format!("invalid submission count={count} flags={flags:#x}"),
        );
        unvi_diagnostics::abort();
    }
    type GetDesc = unsafe extern "system" fn(*mut c_void, *mut QueueDesc) -> *mut QueueDesc;
    type GetType = unsafe extern "system" fn(*mut c_void) -> u32;
    let mut desc = QueueDesc::default();
    let get_desc: GetDesc = unsafe { std::mem::transmute(method(queue, 18)) };
    unsafe { get_desc(queue, &mut desc) };
    let lists_slice = unsafe { std::slice::from_raw_parts(lists, count as usize) };
    for &list in lists_slice {
        if list.is_null() {
            record(
                Severity::Error,
                "native-queue",
                "null command list in submission",
            );
            unvi_diagnostics::abort();
        }
        let get_type: GetType = unsafe { std::mem::transmute(method(list, 8)) };
        let kind = unsafe { get_type(list) };
        if kind != desc.kind {
            record(
                Severity::Error,
                "native-queue",
                format!(
                    "list type {kind} incompatible with queue type {}",
                    desc.kind
                ),
            );
            unvi_diagnostics::abort();
        }
    }
    record(
        Severity::Info,
        "native-queue",
        format!(
            "ExecuteCommandLists queue={queue:p} count={count} kind={} frame_token={token:#x} flags={flags:#x}",
            desc.kind,
        ),
    );
    if std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some() {
        record(
            Severity::Info,
            "native-queue",
            format!("submitted list identities={lists_slice:?}"),
        );
    }
    // shortcut: frame tokens and flags are not yet connected to DXGI pacing; preserve the native queue ordering while adding presentation ownership.
    if let Err(hr) =
        unsafe { unvi_graphics::d3d12::native_startup_gate::before_submit(queue, lists_slice) }
    {
        record(
            Severity::Error,
            "native-wait",
            format!("startup gate queue wait failed: {hr:#010x}"),
        );
        unvi_diagnostics::abort();
    }
    if let Err(hr) = unsafe {
        unvi_graphics::d3d12::native_constants::submit_title_lists(queue, desc.kind, count, lists)
    } {
        record(
            Severity::Error,
            "native-queue",
            format!("native constant upload/submission failed: {hr:#010x}"),
        );
        unvi_diagnostics::abort();
    }
    if let Err(hr) = unsafe {
        unvi_graphics::d3d12::native_timestamps::after_submit(
            unvi_graphics::d3d12::native_sync::title_device(),
            queue,
            lists_slice,
        )
    } {
        record(
            Severity::Error,
            "native-timestamps",
            format!("timestamp retirement fence failed: {hr:#010x}"),
        );
        unvi_diagnostics::abort();
    }
    if let Err(hr) = unsafe {
        unvi_graphics::d3d12::native_clear_data::after_submit(
            unvi_graphics::d3d12::native_sync::title_device(),
            queue,
            lists_slice,
        )
    } {
        record(
            Severity::Error,
            "native-clear-data",
            format!("retirement failed: {hr:#010x}"),
        );
        unvi_diagnostics::abort();
    }
    if let Err(hr) = unsafe {
        unvi_graphics::d3d12::native_rt_capture::after_submit(
            unvi_graphics::d3d12::native_sync::title_device(),
            queue,
            lists_slice,
        )
    } {
        record(
            Severity::Error,
            "native-rt-capture",
            format!("readback fence failed: {hr:#010x}"),
        );
        unvi_diagnostics::abort();
    }
    if std::env::var_os("UNVI_PRESENT_STARTUP_CLEAR").is_some() {
        let identities: Vec<_> = lists_slice.iter().map(|&list| list as usize).collect();
        unvi_graphics::d3d12::native_present_startup::submitted(
            queue as usize,
            &identities,
            token,
            flags,
            desc.kind,
        );
    }
}

/// # Safety
/// The game image is mapped and its threads have not started.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let mut patches = Vec::new();
    for (signature, offset) in [(SUBMIT_ONE, 20), (SUBMIT_MANY, 22)] {
        let pattern = Pattern::parse(signature).expect("built-in queue signature");
        let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
            continue;
        };
        let [start] = matches[..] else {
            record(
                Severity::Warning,
                "native-queue",
                format!("submission hook expected one match, got {}", matches.len()),
            );
            continue;
        };
        let call = start + offset;
        let Some(thunk) = (unsafe { allocate_thunk(call, submit as *const () as usize) }) else {
            continue;
        };
        let Some(bytes) = call_bytes(call, thunk, 6) else {
            continue;
        };
        match unsafe { write_bytes(call, &bytes) } {
            Ok(patch) => patches.push(patch),
            Err(error) => record(
                Severity::Error,
                "native-queue",
                format!("submission hook: {error}"),
            ),
        }
    }
    let pattern = Pattern::parse(SIGNAL_OWNER).expect("built-in owner signal signature");
    if let Ok(matches) = unsafe { pattern.find_in_module(host) } {
        if let [start] = matches[..] {
            let call = start + SIGNAL_CALL_OFFSET;
            if let Some(thunk) = unsafe { allocate_thunk(call, signal_owner as *const () as usize) }
                && let Some(bytes) = call_bytes(call, thunk, 6)
            {
                match unsafe { write_bytes(call, &bytes) } {
                    Ok(patch) => patches.push(patch),
                    Err(error) => record(
                        Severity::Error,
                        "native-queue",
                        format!("owner signal hook: {error}"),
                    ),
                }
            }
        } else {
            record(
                Severity::Warning,
                "native-queue",
                format!(
                    "owner signal hook expected one match, got {}",
                    matches.len()
                ),
            );
        }
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submission_patterns_point_at_the_calls() {
        for (signature, at) in [(SUBMIT_ONE, 20), (SUBMIT_MANY, 22)] {
            let bytes: Vec<_> = signature.split_whitespace().collect();
            assert_eq!(&bytes[at..at + 6], &["FF", "90", "18", "01", "00", "00"]);
        }
        assert_eq!(std::mem::size_of::<QueueDesc>(), 16);
    }

    #[test]
    fn owner_signal_preserves_fence_value_and_hresult() {
        let bytes: Vec<_> = SIGNAL_OWNER.split_whitespace().collect();
        assert_eq!(
            &bytes[SIGNAL_CALL_OFFSET..SIGNAL_CALL_OFFSET + 6],
            &["FF", "90", "80", "00", "00", "00"]
        );
        unsafe extern "system" fn mock_signal(
            _: *mut c_void,
            fence: *mut c_void,
            value: u64,
        ) -> i32 {
            unsafe { *fence.cast::<u64>() = value };
            -7
        }
        let mut table = [0usize; 19];
        table[14] = mock_signal as *const () as usize;
        let mut queue = table.as_ptr();
        let mut value = 0u64;
        let hr = unsafe {
            signal_owner(
                (&mut queue as *mut *const usize).cast(),
                (&mut value as *mut u64).cast(),
                0x123456789,
            )
        };
        assert_eq!(hr, -7);
        assert_eq!(value, 0x123456789);
    }
}
