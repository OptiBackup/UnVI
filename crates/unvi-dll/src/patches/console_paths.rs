//! Console drive paths in the title's own Windows file calls.
//!
//! The title keeps its Xbox package root `G:/` (and `T:` for temporary data):
//! `g:` paths select its DirectStorage device, which resolves drives itself.
//! The title also passes those paths straight to Windows file APIs, which have
//! no such drives; these IAT hooks hand Windows the host folder instead.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_xbox::files::host_path;

type Handle = *mut c_void;

static CREATE_FILE: AtomicUsize = AtomicUsize::new(0);
static CREATE_DIRECTORY: AtomicUsize = AtomicUsize::new(0);
static DELETE_FILE: AtomicUsize = AtomicUsize::new(0);
static REMOVE_DIRECTORY: AtomicUsize = AtomicUsize::new(0);
static FIND_FIRST_FILE: AtomicUsize = AtomicUsize::new(0);
static GET_ATTRIBUTES: AtomicUsize = AtomicUsize::new(0);
static GET_ATTRIBUTES_A: AtomicUsize = AtomicUsize::new(0);
static GET_ATTRIBUTES_EX: AtomicUsize = AtomicUsize::new(0);
static SET_ATTRIBUTES: AtomicUsize = AtomicUsize::new(0);
static MOVE_FILE: AtomicUsize = AtomicUsize::new(0);

/// NUL-terminated UTF-16 path, including its terminator.
unsafe fn wide<'a>(path: *const u16) -> &'a [u16] {
    let len = (0..).take_while(|&i| unsafe { *path.add(i) } != 0).count();
    unsafe { std::slice::from_raw_parts(path, len + 1) }
}

/// Calls `call` with the host form of a console path, or with the title's own path.
unsafe fn with_host_path<R>(path: *const u16, call: impl FnOnce(*const u16) -> R) -> R {
    if path.is_null() {
        return call(path);
    }
    match host_path(unsafe { wide(path) }) {
        Some(host) => call(host.as_ptr()),
        None => call(path),
    }
}

unsafe fn original<T: Copy>(slot: &AtomicUsize) -> T {
    let address = slot.load(Ordering::Acquire);
    unsafe { std::mem::transmute_copy(&address) }
}

unsafe extern "system" fn create_file(
    path: *const u16,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    type F =
        unsafe extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle;
    let f: F = unsafe { original(&CREATE_FILE) };
    unsafe {
        with_host_path(path, |p| {
            f(p, access, share, security, disposition, flags, template)
        })
    }
}

unsafe extern "system" fn create_directory(path: *const u16, security: *const c_void) -> i32 {
    type F = unsafe extern "system" fn(*const u16, *const c_void) -> i32;
    let f: F = unsafe { original(&CREATE_DIRECTORY) };
    unsafe { with_host_path(path, |p| f(p, security)) }
}

unsafe extern "system" fn delete_file(path: *const u16) -> i32 {
    type F = unsafe extern "system" fn(*const u16) -> i32;
    let f: F = unsafe { original(&DELETE_FILE) };
    unsafe { with_host_path(path, |p| f(p)) }
}

unsafe extern "system" fn remove_directory(path: *const u16) -> i32 {
    type F = unsafe extern "system" fn(*const u16) -> i32;
    let f: F = unsafe { original(&REMOVE_DIRECTORY) };
    unsafe { with_host_path(path, |p| f(p)) }
}

unsafe extern "system" fn find_first_file(path: *const u16, data: *mut c_void) -> Handle {
    type F = unsafe extern "system" fn(*const u16, *mut c_void) -> Handle;
    let f: F = unsafe { original(&FIND_FIRST_FILE) };
    unsafe { with_host_path(path, |p| f(p, data)) }
}

unsafe extern "system" fn get_attributes(path: *const u16) -> u32 {
    type F = unsafe extern "system" fn(*const u16) -> u32;
    let f: F = unsafe { original(&GET_ATTRIBUTES) };
    unsafe { with_host_path(path, |p| f(p)) }
}

unsafe extern "system" fn get_attributes_a(path: *const u8) -> u32 {
    type F = unsafe extern "system" fn(*const u8) -> u32;
    let f: F = unsafe { original(&GET_ATTRIBUTES_A) };
    if path.is_null() {
        return unsafe { f(path) };
    }
    // A console drive is ASCII; other paths keep the title's code-page string.
    let text = unsafe { CStr::from_ptr(path.cast()) }.to_bytes();
    let utf16: Vec<u16> = text.iter().map(|&b| u16::from(b)).chain([0]).collect();
    match host_path(&utf16) {
        Some(host) => unsafe { get_attributes(host.as_ptr()) },
        None => unsafe { f(path) },
    }
}

unsafe extern "system" fn get_attributes_ex(
    path: *const u16,
    level: i32,
    data: *mut c_void,
) -> i32 {
    type F = unsafe extern "system" fn(*const u16, i32, *mut c_void) -> i32;
    let f: F = unsafe { original(&GET_ATTRIBUTES_EX) };
    unsafe { with_host_path(path, |p| f(p, level, data)) }
}

unsafe extern "system" fn set_attributes(path: *const u16, attributes: u32) -> i32 {
    type F = unsafe extern "system" fn(*const u16, u32) -> i32;
    let f: F = unsafe { original(&SET_ATTRIBUTES) };
    unsafe { with_host_path(path, |p| f(p, attributes)) }
}

unsafe extern "system" fn move_file(from: *const u16, to: *const u16, flags: u32) -> i32 {
    type F = unsafe extern "system" fn(*const u16, *const u16, u32) -> i32;
    let f: F = unsafe { original(&MOVE_FILE) };
    unsafe { with_host_path(from, |from| with_host_path(to, |to| f(from, to, flags))) }
}

/// Import name → (saved original, replacement).
fn hooks() -> [(&'static str, &'static AtomicUsize, usize); 10] {
    [
        (
            "CreateFileW",
            &CREATE_FILE,
            create_file as *const () as usize,
        ),
        (
            "CreateDirectoryW",
            &CREATE_DIRECTORY,
            create_directory as *const () as usize,
        ),
        (
            "DeleteFileW",
            &DELETE_FILE,
            delete_file as *const () as usize,
        ),
        (
            "RemoveDirectoryW",
            &REMOVE_DIRECTORY,
            remove_directory as *const () as usize,
        ),
        (
            "FindFirstFileW",
            &FIND_FIRST_FILE,
            find_first_file as *const () as usize,
        ),
        (
            "GetFileAttributesW",
            &GET_ATTRIBUTES,
            get_attributes as *const () as usize,
        ),
        (
            "GetFileAttributesA",
            &GET_ATTRIBUTES_A,
            get_attributes_a as *const () as usize,
        ),
        (
            "GetFileAttributesExW",
            &GET_ATTRIBUTES_EX,
            get_attributes_ex as *const () as usize,
        ),
        (
            "SetFileAttributesW",
            &SET_ATTRIBUTES,
            set_attributes as *const () as usize,
        ),
        ("MoveFileExW", &MOVE_FILE, move_file as *const () as usize),
    ]
}

/// IAT slots of the host's by-name imports: (name, slot address).
pub(super) unsafe fn named_imports(host: *const u8) -> Vec<(&'static [u8], *mut *mut c_void)> {
    let at = |offset: usize| unsafe { host.add(offset) };
    let read32 = |offset: usize| unsafe { at(offset).cast::<u32>().read_unaligned() } as usize;
    let pe = read32(0x3c);
    // PE32+ optional header: data directory 1 (imports) at +0x78 from the optional header.
    let imports = read32(pe + 24 + 0x78);
    let mut names = Vec::new();
    let mut descriptor = imports;
    while imports != 0 && read32(descriptor + 12) != 0 {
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
            if entry >> 63 == 0 {
                let name = unsafe { CStr::from_ptr(at(entry as usize + 2).cast()) }.to_bytes();
                names.push((name, at(iat + index * 8).cast_mut().cast()));
            }
        }
        descriptor += 20;
    }
    names
}

/// # Safety
/// `host` is the mapped title image with its imports bound; no title thread runs yet.
pub(super) unsafe fn install(host: *const u8) {
    let imports = unsafe { named_imports(host) };
    for (name, saved, replacement) in hooks() {
        let mut slots = imports
            .iter()
            .filter(|(import, _)| *import == name.as_bytes());
        let (Some(&(_, slot)), None) = (slots.next(), slots.next()) else {
            record(
                Severity::Warning,
                "console-paths",
                format!("{name}: expected one import"),
            );
            continue;
        };
        let current = unsafe { slot.read() };
        saved.store(current as usize, Ordering::Release);
        match unsafe { unvi_hooks::install_global_iat(slot, current, replacement as *mut c_void) } {
            Ok(_) => record(Severity::Info, "console-paths", format!("{name} hooked")),
            Err(error) => record(
                Severity::Error,
                "console-paths",
                format!("{name} hook failed: {error}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_paths_keep_ordinary_paths_and_translate_console_drives() {
        let ordinary: Vec<u16> = "C:\\x\0".encode_utf16().collect();
        let console: Vec<u16> = "G:/common.rpf\0".encode_utf16().collect();
        unsafe {
            assert!(with_host_path(ordinary.as_ptr(), |p| p == ordinary.as_ptr()));
            let translated =
                with_host_path(console.as_ptr(), |p| String::from_utf16_lossy(wide(p)));
            assert!(translated.ends_with("common.rpf\0"));
            assert!(!translated.starts_with("G:"));
        }
    }
}
