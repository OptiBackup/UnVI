//! XPackage for the title's own installation: complete, launchable, every chunk
//! ready; no other package (content, add-ons) is installed.
//!
//! Part of the approved offline-user exception (see `offline_user`): on the
//! console the running title is always its own package, while Windows sees an
//! unpackaged process (`XPackageIsPackagedProcess` false, installation monitors
//! refused with 0x89245208) and the title cannot start. The package is the folder
//! of the title's executable.

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use super::offline_user::{Guid, HRESULT, Object, finish, put, result};

pub(super) const PROVIDER: Guid = Guid(
    0xaf40_6016,
    0xe850,
    0x4aa8,
    [0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e],
);
/// As GTA VI asks for it: slots up to 0xd0 take the public API's arguments in
/// order; 0x110 uninstalls a package, 0x128/0x130 mount one with UI, 0x138
/// enumerates packages.
pub(super) const IID_2026: Guid = Guid(
    0x0b9d_556e,
    0xab70,
    0x43f4,
    [0xba, 0xa0, 0x99, 0x99, 0xac, 0x4c, 0xb0, 0x40],
);

const S_OK: HRESULT = 0;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007a_u32 as i32;
/// The documented "could not resolve an identifier for the package".
const NO_PACKAGE: HRESULT = 0x8924_5208_u32 as i32;

fn text(name: *const c_char) -> Option<String> {
    (!name.is_null()).then(|| {
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    })
}

fn install_dir() -> Option<std::path::PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

/// The installation's identifier: the title id from `MicrosoftGame.Config`, in hex.
fn identifier() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let config = install_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join("MicrosoftGame.Config")).ok());
        config
            .and_then(|text| {
                let start = text.find("<TitleId>")? + "<TitleId>".len();
                let end = start + text[start..].find("</TitleId>")?;
                Some(text[start..end].trim().to_uppercase())
            })
            .unwrap_or_else(|| "00000000".into())
    })
}

fn is_ours(id: *const c_char) -> bool {
    text(id).is_some_and(|id| id.eq_ignore_ascii_case(identifier()))
}

/// Bytes in the package folder, counted once.
fn package_bytes() -> u64 {
    fn size(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => size(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            })
            .sum()
    }
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| install_dir().map_or(0, |dir| size(&dir)))
}

type This = *const Object;

unsafe extern "system" fn add_ref(_: This) -> u32 {
    1
}
unsafe extern "system" fn missing(_: This) -> HRESULT {
    E_NOTIMPL
}

/// The identifier and its NUL into `size` bytes.
unsafe extern "system" fn current_identifier(_: This, size: usize, buffer: *mut u8) -> HRESULT {
    let id = identifier();
    if buffer.is_null() || size < id.len() + 1 {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    unsafe {
        buffer.copy_from_nonoverlapping(id.as_ptr(), id.len());
        buffer.add(id.len()).write(0);
    }
    S_OK
}

unsafe extern "system" fn is_packaged(_: This) -> bool {
    true
}

/// Installation monitors all watch the same finished installation.
static MONITOR: u8 = 0;
fn monitor() -> *const c_void {
    (&raw const MONITOR).cast()
}

unsafe extern "system" fn create_monitor(
    _: This,
    id: *const c_char,
    _selector_count: u32,
    _selectors: *const c_void,
    _interval_ms: u32,
    _queue: *const c_void,
    out: *mut *const c_void,
) -> HRESULT {
    if id.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    put(out, monitor())
}
unsafe extern "system" fn close_monitor(_: This, _: *const c_void) {}

/// `XPackageInstallationProgress`.
#[repr(C)]
struct Progress {
    total_bytes: u64,
    installed_bytes: u64,
    launch_bytes: u64,
    launchable: bool,
    completed: bool,
}

unsafe extern "system" fn progress(_: This, _: *const c_void, out: *mut Progress) {
    let bytes = package_bytes();
    let _ = put(
        out,
        Progress {
            total_bytes: bytes,
            installed_bytes: bytes,
            launch_bytes: bytes,
            launchable: true,
            completed: true,
        },
    );
}

/// The installation is complete, so progress never changes and the callback never runs.
unsafe extern "system" fn register_progress(
    _: This,
    _monitor: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    put(out, NEXT.fetch_add(1, Ordering::Relaxed))
}
unsafe extern "system" fn unregister_progress(
    _: This,
    _monitor: *const c_void,
    _token: u64,
    _wait: bool,
) -> bool {
    true
}

/// 0: ready. shortcut: every selector counts as installed, including ones the
/// layout lacks (the console answers those with an invalid-selector error); GTA VI
/// asks only about its own chunks, which a full install has.
unsafe extern "system" fn find_availability(
    _: This,
    id: *const c_char,
    _selector_count: u32,
    _selectors: *const c_void,
    out: *mut u32,
) -> HRESULT {
    if id.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    put(out, 0)
}

unsafe extern "system" fn change_order(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
) -> HRESULT {
    if id.is_null() {
        return E_INVALIDARG;
    }
    if is_ours(id) { S_OK } else { NO_PACKAGE }
}

static INSTALL: u8 = 0;

/// Everything is installed: done at once, the result is a monitor.
unsafe extern "system" fn install_chunks_async(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
    _interval_ms: u32,
    _suppress_confirmation: bool,
    block: *mut c_void,
) -> HRESULT {
    let outcome = if is_ours(id) {
        Ok((monitor() as usize).to_le_bytes().to_vec())
    } else {
        Err(NO_PACKAGE)
    };
    unsafe { finish(block, &INSTALL, outcome) }
}
unsafe extern "system" fn install_chunks_result(
    _: This,
    block: *mut c_void,
    out: *mut *const c_void,
) -> HRESULT {
    unsafe {
        result(
            block,
            &INSTALL,
            size_of::<*const c_void>(),
            out.cast(),
            std::ptr::null_mut(),
        )
    }
}

/// Nothing to download.
unsafe extern "system" fn estimate_download(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
    bytes: *mut u64,
    confirm: *mut bool,
) -> HRESULT {
    if id.is_null() || bytes.is_null() {
        return E_INVALIDARG;
    }
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    if !confirm.is_null() {
        unsafe { confirm.write(false) };
    }
    put(bytes, 0)
}

/// shortcut: accepted but nothing is removed (the package folder is the user's),
/// so the chunks stay ready.
unsafe extern "system" fn uninstall_chunks(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
) -> HRESULT {
    if id.is_null() {
        return E_INVALIDARG;
    }
    if is_ours(id) { S_OK } else { NO_PACKAGE }
}

/// Mount handles only come from mounting another package, and there is none.
unsafe extern "system" fn mount_path(_: This, _: *const c_void, _: usize, _: *mut u8) -> HRESULT {
    E_INVALIDARG
}
unsafe extern "system" fn close_mount(_: This, _: *const c_void) {}

/// Only other packages are uninstalled this way, and none is installed.
unsafe extern "system" fn uninstall_package(_: This, _id: *const c_char) -> bool {
    false
}

static MOUNT: u8 = 0;

unsafe extern "system" fn mount_async(_: This, _id: *const c_char, block: *mut c_void) -> HRESULT {
    unsafe { finish(block, &MOUNT, Err(NO_PACKAGE)) }
}
unsafe extern "system" fn mount_result(
    _: This,
    block: *mut c_void,
    out: *mut *const c_void,
) -> HRESULT {
    unsafe {
        result(
            block,
            &MOUNT,
            size_of::<*const c_void>(),
            out.cast(),
            std::ptr::null_mut(),
        )
    }
}

/// Titles enumerate content packages (kind 1); there are none.
unsafe extern "system" fn enumerate(
    _: This,
    _kind: u32,
    _scope: u32,
    _context: *mut c_void,
    _callback: *const c_void,
) -> HRESULT {
    S_OK
}

struct Methods([*const (); 40]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static VTABLE: Methods = Methods([
    missing as *const (),               // 0x00 QueryInterface
    add_ref as *const (),               // 0x08 AddRef
    add_ref as *const (),               // 0x10 Release: the object is static
    current_identifier as *const (),    // 0x18
    is_packaged as *const (),           // 0x20
    create_monitor as *const (),        // 0x28
    close_monitor as *const (),         // 0x30
    progress as *const (),              // 0x38
    missing as *const (),               // 0x40 update a monitor
    register_progress as *const (),     // 0x48
    unregister_progress as *const (),   // 0x50
    missing as *const (),               // 0x58 user locale
    find_availability as *const (),     // 0x60
    missing as *const (),               // 0x68 enumerate chunk availability
    change_order as *const (),          // 0x70
    missing as *const (),               // 0x78 install chunks
    install_chunks_async as *const (),  // 0x80
    install_chunks_result as *const (), // 0x88
    estimate_download as *const (),     // 0x90
    uninstall_chunks as *const (),      // 0x98
    missing as *const (),               // 0xa0
    missing as *const (),               // 0xa8
    missing as *const (),               // 0xb0
    missing as *const (),               // 0xb8 mount (deprecated)
    missing as *const (),               // 0xc0 mount path size
    mount_path as *const (),            // 0xc8
    close_mount as *const (),           // 0xd0
    missing as *const (),               // 0xd8
    missing as *const (),               // 0xe0 enumerate packages (older)
    missing as *const (),               // 0xe8
    missing as *const (),               // 0xf0
    missing as *const (),               // 0xf8
    missing as *const (),               // 0x100
    missing as *const (),               // 0x108
    uninstall_package as *const (),     // 0x110
    missing as *const (),               // 0x118
    missing as *const (),               // 0x120
    mount_async as *const (),           // 0x128
    mount_result as *const (),          // 0x130
    enumerate as *const (),             // 0x138
]);

static OBJECT: Object = Object {
    vtable: VTABLE.0.as_ptr(),
};

pub(super) fn object() -> &'static Object {
    &OBJECT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installation_is_complete_and_ours_only() {
        let id = std::ffi::CString::new(identifier()).unwrap();
        let other = c"OTHER";
        let mut handle = std::ptr::null();
        unsafe {
            assert_eq!(
                create_monitor(
                    &OBJECT,
                    id.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut handle
                ),
                S_OK
            );
            assert_eq!(
                create_monitor(
                    &OBJECT,
                    other.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut handle
                ),
                NO_PACKAGE
            );
            let mut state = 9;
            assert_eq!(
                find_availability(&OBJECT, id.as_ptr(), 0, std::ptr::null(), &mut state),
                S_OK
            );
            assert_eq!(state, 0);
            let mut buffer = [0u8; 4];
            assert_eq!(
                current_identifier(&OBJECT, buffer.len(), buffer.as_mut_ptr()),
                if identifier().len() < 4 {
                    S_OK
                } else {
                    E_NOT_SUFFICIENT_BUFFER
                }
            );
        }
    }
}
