//! The title's own diagnostic strings (`OutputDebugStringA`), copied into the UnVI log.
//!
//! The console build still reports its state this way; on Windows nothing listens
//! unless a debugger is attached.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// The title can be chatty; the first lines are the useful ones.
const MAX_LINES: u32 = 4096;

unsafe extern "system" fn output_debug_string(text: *const u8) {
    static LINES: AtomicU32 = AtomicU32::new(0);
    if !text.is_null() && LINES.fetch_add(1, Ordering::Relaxed) < MAX_LINES {
        let line = unsafe { CStr::from_ptr(text.cast()) }.to_string_lossy();
        record(Severity::Info, "title-debug", line.trim_end());
    }
    let original: unsafe extern "system" fn(*const u8) =
        unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    unsafe { original(text) };
}

/// # Safety
/// `host` is the mapped title image with its imports bound; no title thread runs yet.
pub(super) unsafe fn install(host: *const u8) {
    let imports = unsafe { super::console_paths::named_imports(host) };
    let mut slots = imports
        .iter()
        .filter(|(name, _)| *name == b"OutputDebugStringA");
    let (Some(&(_, slot)), None) = (slots.next(), slots.next()) else {
        record(
            Severity::Warning,
            "title-debug",
            "OutputDebugStringA: expected one import",
        );
        return;
    };
    let current = unsafe { slot.read() };
    ORIGINAL.store(current as usize, Ordering::Release);
    if let Err(error) =
        unsafe { unvi_hooks::install_global_iat(slot, current, output_debug_string as *mut c_void) }
    {
        record(
            Severity::Error,
            "title-debug",
            format!("OutputDebugStringA hook failed: {error}"),
        );
    }
}
