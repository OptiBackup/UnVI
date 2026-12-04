//! Provenance of the title's tagged fence owners and CPU waits.

use std::ffi::c_void;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};

use super::{native_shaders::allocate_thunk, native_sync::call_bytes};

const CREATE: &str =
    "31 D2 41 B8 01 00 00 00 48 8B 01 48 89 7C 24 20 FF 90 20 01 00 00 89 C1 89 C7";
const OWNER: &str = "44 89 C3 49 89 D6 48 89 CE E8 19 51 28 FC 48 89 C7 48 89 46 10 48 85 C0";
const WAIT: &str = "B0 38 C4 C1 78 11 40 10 C4 E2 F8 F5 D2 E8 0C 00 00 00 90 48 83 C4 48 C3";
static ORIGINAL_OWNER: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_WAIT: AtomicUsize = AtomicUsize::new(0);
static COMPARATOR: AtomicUsize = AtomicUsize::new(0);
#[derive(Clone, Copy)]
struct Owner {
    address: usize,
    fence: usize,
    vtable: usize,
}
static OWNERS: Mutex<[Option<Owner>; 5]> = Mutex::new([None; 5]);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
}

fn read_word(address: usize) -> Option<usize> {
    let mut value = 0usize;
    let mut bytes = 0;
    (unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const c_void,
            (&raw mut value).cast(),
            8,
            &mut bytes,
        )
    } != 0
        && bytes == 8)
        .then_some(value)
}

unsafe extern "system" fn create(
    device: *mut c_void,
    initial: u64,
    flags: u32,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    type Create =
        unsafe extern "system" fn(*mut c_void, u64, u32, *const c_void, *mut *mut c_void) -> i32;
    let method: Create = unsafe { std::mem::transmute(*(*device.cast::<*const usize>()).add(36)) };
    let hr = unsafe { method(device, initial, flags, iid, out) };
    let fence = read_word(out as usize).unwrap_or(0);
    record(
        Severity::Info,
        "title-fence",
        format!(
            "create device={device:p} initial={initial} flags={flags} hr={hr:#010x} fence={fence:#x} vtable={:?}",
            read_word(fence)
        ),
    );
    hr
}

unsafe extern "system" fn owner(owner: *mut c_void, queue: *mut c_void, tag: u32) -> *mut c_void {
    let original: unsafe extern "system" fn() -> *mut c_void =
        unsafe { std::mem::transmute(ORIGINAL_OWNER.load(Ordering::Acquire)) };
    let fence = unsafe { original() };
    if let Some(table) = read_word(fence as usize).filter(|&value| value != 0) {
        if let Some(entry) = OWNERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut((tag & 255) as usize)
        {
            *entry = Some(Owner {
                address: owner as usize,
                fence: fence as usize,
                vtable: table,
            });
        }
    }
    record(
        Severity::Info,
        "title-fence",
        format!(
            "owner={owner:p} queue={queue:p} tag={} fence={fence:p} vtable={:?}",
            tag & 255,
            read_word(fence as usize)
        ),
    );
    fence
}

unsafe extern "system" fn wait(
    fence: *mut c_void,
    target: u64,
    comparator: *const usize,
    mode: u32,
) {
    let table = read_word(fence as usize);
    let words = [
        read_word(comparator as usize),
        read_word((comparator as usize).wrapping_add(8)),
    ];
    record(
        Severity::Info,
        "title-fence",
        format!(
            "wait fence={fence:p} vtable={table:?} target={target} mode={:#x} comparator={words:x?}",
            mode & 255
        ),
    );
    let known = OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .flatten()
        .any(|entry| {
            entry.fence == fence as usize
                && table == Some(entry.vtable)
                && read_word(entry.address + 0x10) == Some(entry.fence)
        });
    // shortcut: only the observed default comparison and nonwrapping sequence
    // are supported; other predicates require their own native equivalent.
    if !known || words != [Some(0), Some(COMPARATOR.load(Ordering::Acquire))] || mode & 255 != 1 {
        record(
            Severity::Error,
            "title-fence",
            "unsupported CPU wait identity or comparison",
        );
        unvi_diagnostics::abort();
    }
    match unsafe { unvi_graphics::d3d12::fence::wait_title_cpu(fence, target) } {
        Ok((before, after)) => record(
            Severity::Info,
            "title-fence",
            format!(
                "native CPU wait completed fence={fence:p} target={target} before={before} after={after}"
            ),
        ),
        Err(hr) => {
            record(
                Severity::Error,
                "title-fence",
                format!("native CPU wait failed: {hr:#010x}"),
            );
            unvi_diagnostics::abort();
        }
    }
}

pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let comparison =
        Pattern::parse("48 29 D1 48 0F BA E1 37 0F 93 C0 C3").expect("verified fence comparison");
    let Ok(matches) = (unsafe { comparison.find_in_module(host) }) else {
        return Vec::new();
    };
    // The original default callback is referenced by the verified CPU wait wrapper.
    let comparator = host as usize + 0x10a330;
    if !matches.contains(&comparator) {
        return Vec::new();
    }
    COMPARATOR.store(comparator, Ordering::Release);
    let mut prepared = Vec::new();
    for (pattern, offset, len, target, original) in [
        (CREATE, 16, 6, create as *const () as usize, None),
        (
            OWNER,
            9,
            5,
            owner as *const () as usize,
            Some(&ORIGINAL_OWNER),
        ),
        (
            WAIT,
            13,
            5,
            wait as *const () as usize,
            Some(&ORIGINAL_WAIT),
        ),
    ] {
        let pattern = Pattern::parse(pattern).expect("verified fence signature");
        let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
            return Vec::new();
        };
        let [start] = matches[..] else {
            record(
                Severity::Warning,
                "title-fence",
                format!("fence hook matches={}", matches.len()),
            );
            return Vec::new();
        };
        let call = start + offset;
        if let Some(original) = original {
            original.store(
                unsafe { rip_relative_target(call, 1, 5) },
                Ordering::Release,
            );
        }
        let Some(thunk) = (unsafe { allocate_thunk(call, target) }) else {
            return Vec::new();
        };
        let Some(bytes) = call_bytes(call, thunk, len) else {
            return Vec::new();
        };
        prepared.push((call, bytes));
    }
    let mut patches = Vec::new();
    for (call, bytes) in prepared {
        match unsafe { write_bytes(call, &bytes) } {
            Ok(patch) => {
                record(
                    Severity::Info,
                    "title-fence",
                    format!("installed at {call:#x}"),
                );
                patches.push(patch);
            }
            Err(error) => {
                record(
                    Severity::Error,
                    "title-fence",
                    format!("install failed: {error}"),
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
    patches
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_fence_call_offsets() {
        let tokens: Vec<_> = CREATE.split_whitespace().collect();
        assert_eq!(&tokens[16..22], &["FF", "90", "20", "01", "00", "00"]);
        assert_eq!(OWNER.split_whitespace().nth(9), Some("E8"));
        assert_eq!(WAIT.split_whitespace().nth(13), Some("E8"));
    }
}
