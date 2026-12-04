//! Windows DirectStorage runtime entry point. The console factory IID goes to
//! the console adapter; every other IID goes to the Windows runtime unchanged.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

use crate::com::{E_INVALIDARG, Guid, HRESULT};

pub mod console;
pub mod custom;
pub mod linear;
pub mod sidecar;

type GetFactory = unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> HRESULT;
static FACTORY: OnceLock<Result<GetFactory, HRESULT>> = OnceLock::new();

fn win32_error() -> HRESULT {
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(1);
    (0x8007_0000 | (code as u32 & 0xffff)) as HRESULT
}

fn load(path: &Path) -> Result<GetFactory, HRESULT> {
    if !path.is_absolute() {
        return Err(E_INVALIDARG);
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(win32_error());
    }
    let Some(proc) = (unsafe { GetProcAddress(module, c"DStorageGetFactory".as_ptr().cast()) })
    else {
        return Err(win32_error());
    };
    // Keep the runtime loaded for the lifetime of all native COM interfaces.
    tracing::info!(path = %path.display(), "Windows DirectStorage runtime loaded");
    Ok(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, GetFactory>(proc) })
}

/// # Safety
/// The caller must provide a readable interface ID and writable output pointer.
pub unsafe fn get_factory(iid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    unsafe { out.write(std::ptr::null_mut()) };
    if iid.is_null() {
        return E_INVALIDARG;
    }
    tracing::info!(iid = %unsafe { &*iid }, "DStorageGetFactory");
    if unsafe { *iid } == console::CONSOLE_FACTORY_IID {
        return unsafe { console::get_factory(out) };
    }
    let factory = FACTORY.get_or_init(|| {
        let exe = std::env::current_exe().map_err(|_| E_INVALIDARG)?;
        let path = exe.with_file_name("dstorage.dll");
        load(&path)
    });
    let hr = match factory {
        Ok(native) => unsafe { native(iid, out) },
        Err(hr) => *hr,
    };
    if hr < 0 {
        tracing::error!(iid = %unsafe { &*iid }, hr = format_args!("{hr:#010x}"), "Windows DirectStorage factory unavailable; no legacy fallback");
    }
    hr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_factory_arguments_are_rejected() {
        let mut out = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            unsafe { get_factory(std::ptr::null(), &mut out) },
            E_INVALIDARG
        );
        assert!(out.is_null());
        assert_eq!(
            unsafe { get_factory(std::ptr::null(), std::ptr::null_mut()) },
            E_INVALIDARG
        );
        assert_eq!(load(Path::new("dstorage.dll")).err(), Some(E_INVALIDARG));
    }

    #[test]
    #[ignore = "requires the official DirectStorage SDK runtime"]
    fn native_factory_reports_actual_interface_support() {
        let windows = Guid::new(
            0x6924ea0c,
            0xc3cd,
            0x4826,
            [0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1],
        );
        let console = Guid::new(
            0x62959d11,
            0xd45f,
            0x4884,
            [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
        );
        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = get_factory(&windows, &mut out);
            assert_eq!(hr, 0, "Windows factory: {hr:#010x}");
            assert!(!out.is_null());
            let table = *out.cast::<*const usize>();
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*table.add(2));
            release(out);
            out = std::ptr::null_mut();
            // The console IID is served by the console adapter, not the Windows runtime.
            let hr = get_factory(&console, &mut out);
            assert_eq!(hr, 0, "Console factory: {hr:#010x}");
            assert!(!out.is_null());
        }
    }
}
