use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
use windows_sys::core::HRESULT;

use super::com::{IUnknownVtable, OwnedInterface};
use super::{Guid, load_d3d12_module};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(
        skip: u32,
        count: u32,
        frames: *mut *mut c_void,
        hash: *mut u32,
    ) -> u16;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

const DEBUG_IID: Guid = Guid {
    data1: 0x344488b7,
    data2: 0x6846,
    data3: 0x474b,
    data4: [0xb9, 0x89, 0xf0, 0x27, 0x44, 0x82, 0x45, 0xe0],
};
const INFO_QUEUE1_IID: Guid = Guid {
    data1: 0x2852dd88,
    data2: 0xb484,
    data3: 0x4c0c,
    data4: [0xb6, 0xb1, 0x67, 0x16, 0x85, 0, 0xe6, 0],
};

#[repr(C)]
struct DebugVtable {
    unknown: IUnknownVtable,
    enable: unsafe extern "system" fn(*mut c_void),
}

type Callback = unsafe extern "system" fn(i32, i32, i32, *const c_char, *mut c_void);

#[repr(C)]
struct InfoQueue1Vtable {
    inherited: [usize; 38],
    register:
        unsafe extern "system" fn(*mut c_void, Callback, u32, *mut c_void, *mut u32) -> HRESULT,
}

pub(super) fn enable() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        if std::env::var("UNVI_D3D12_DEBUG").as_deref() != Ok("1") {
            return false;
        }
        let enabled = unsafe { enable_layer() };
        record(
            if enabled {
                Severity::Info
            } else {
                Severity::Warning
            },
            "d3d12-debug",
            if enabled {
                "D3D12 debug layer enabled"
            } else {
                "D3D12 debug layer unavailable; continuing without it"
            },
        );
        enabled
    })
}

unsafe fn enable_layer() -> bool {
    type GetDebug = unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> HRESULT;
    let Some(module) = load_d3d12_module() else {
        return false;
    };
    let enabled = unsafe {
        GetProcAddress(module, c"D3D12GetDebugInterface".as_ptr().cast()).is_some_and(|address| {
            let get: GetDebug = std::mem::transmute(address);
            let mut out = null_mut();
            let hr = get(&DEBUG_IID, &mut out);
            let Ok(debug) = OwnedInterface::from_output(hr, out) else {
                return false;
            };
            (debug.vtable::<DebugVtable>().enable)(debug.as_ptr());
            true
        })
    };
    unsafe { FreeLibrary(module) };
    enabled
}

pub(super) unsafe fn register(device: *mut c_void) {
    let mut out = null_mut();
    let hr = unsafe {
        let table = &*device.cast::<*const IUnknownVtable>().read();
        (table.query_interface)(device, &INFO_QUEUE1_IID, &mut out)
    };
    let Ok(queue) = (unsafe { OwnedInterface::from_output(hr, out) }) else {
        record(
            Severity::Warning,
            "d3d12-debug",
            format!("ID3D12InfoQueue1 unavailable: {hr:#010x}"),
        );
        return;
    };
    let mut cookie = 0;
    // The callback has no context and remains valid for the lifetime of the device.
    let hr = unsafe {
        (queue.vtable::<InfoQueue1Vtable>().register)(
            queue.as_ptr(),
            message,
            0,
            null_mut(),
            &mut cookie,
        )
    };
    record(
        if hr < 0 {
            Severity::Warning
        } else {
            Severity::Info
        },
        "d3d12-debug",
        format!("RegisterMessageCallback: {hr:#010x}, cookie={cookie}"),
    );
}

unsafe extern "system" fn message(
    category: i32,
    severity: i32,
    id: i32,
    description: *const c_char,
    _: *mut c_void,
) {
    let severity = match severity {
        0 | 1 => Severity::Error,
        2 => Severity::Warning,
        _ => return,
    };
    if description.is_null() {
        return;
    }
    let description = unsafe { CStr::from_ptr(description) }.to_string_lossy();
    record(
        severity,
        "d3d12-debug",
        format!("category={category} id={id}: {description}"),
    );
    if description.contains("CreateUnorderedAccessView") && description.contains("PlaneSlice") {
        static REPORTS: AtomicUsize = AtomicUsize::new(0);
        if REPORTS.fetch_add(1, Ordering::Relaxed) < 4 {
            let mut frames = [null_mut(); 24];
            let count = unsafe {
                RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), null_mut())
            };
            let frames: Vec<String> = frames[..count as usize]
                .iter()
                .map(|&frame| module_offset(frame))
                .collect();
            record(
                Severity::Info,
                "d3d12-debug",
                format!("UAV plane caller stack: {frames:?}"),
            );
        }
    }
    if description.contains("SetGraphicsRootDescriptorTable")
        || description.contains("SetComputeRootDescriptorTable")
    {
        static REPORTS: AtomicUsize = AtomicUsize::new(0);
        if REPORTS.fetch_add(1, Ordering::Relaxed) < 8 {
            let mut frames = [null_mut(); 24];
            let count = unsafe {
                RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), null_mut())
            };
            let base = unsafe { GetModuleHandleW(null_mut()) } as usize;
            let frames: Vec<_> = frames[..count as usize]
                .iter()
                .map(|p| (*p as usize).wrapping_sub(base))
                .collect();
            record(
                Severity::Info,
                "d3d12-debug",
                format!("descriptor stack relative to title base {base:#x}: {frames:x?}"),
            );
        }
    }
}

/// `module.dll+0xoffset` for a code address.
fn module_offset(address: *mut c_void) -> String {
    const FROM_ADDRESS: u32 = 4;
    const UNCHANGED_REFCOUNT: u32 = 2;
    let mut module = null_mut();
    let found = unsafe {
        GetModuleHandleExW(
            FROM_ADDRESS | UNCHANGED_REFCOUNT,
            address.cast(),
            &mut module,
        )
    };
    if found == 0 {
        return format!("{address:p}");
    }
    let mut name = [0u16; 260];
    let len = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&name[..len]);
    let file = path.rsplit('\\').next().unwrap_or(&path).to_owned();
    format!("{file}+{:#x}", address as usize - module as usize)
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
    fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_records_native_error_details() {
        unsafe { message(4, 1, 678, c"native test error".as_ptr(), null_mut()) };
        assert!(unvi_diagnostics::snapshot().iter().any(|event| {
            event.subsystem == "d3d12-debug"
                && event.severity == Severity::Error
                && event.message == "category=4 id=678: native test error"
        }));
    }
}
