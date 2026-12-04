//! Device Removed Extended Data: opt-in (`UNVI_DRED=1`) breadcrumbs and page-fault
//! records, reported once after the device is removed.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
use windows_sys::core::HRESULT;

use super::com::{IUnknownVtable, OwnedInterface};
use super::{Guid, load_d3d12_module};

const SETTINGS_IID: Guid = Guid {
    data1: 0x82bc481c,
    data2: 0x6b9b,
    data3: 0x4030,
    data4: [0xae, 0xdb, 0x7e, 0xe3, 0xd1, 0xdf, 0x1e, 0x63],
};
const DATA_IID: Guid = Guid {
    data1: 0x98931d33,
    data2: 0x5ae8,
    data3: 0x4791,
    data4: [0xaa, 0x3c, 0x1a, 0x73, 0xa2, 0x93, 0x4e, 0x71],
};
/// `D3D12_DRED_ENABLEMENT_FORCED_ON`.
const FORCED_ON: u32 = 2;

#[repr(C)]
struct SettingsVtable {
    unknown: IUnknownVtable,
    set_auto_breadcrumbs: unsafe extern "system" fn(*mut c_void, u32),
    set_page_fault: unsafe extern "system" fn(*mut c_void, u32),
}

#[repr(C)]
struct DataVtable {
    unknown: IUnknownVtable,
    get_breadcrumbs: unsafe extern "system" fn(*mut c_void, *mut *const Breadcrumb) -> HRESULT,
    get_page_fault: unsafe extern "system" fn(*mut c_void, *mut PageFault) -> HRESULT,
}

/// `D3D12_AUTO_BREADCRUMB_NODE`.
#[repr(C)]
struct Breadcrumb {
    list_name: *const c_char,
    list_name_w: *const u16,
    queue_name: *const c_char,
    queue_name_w: *const u16,
    list: *mut c_void,
    queue: *mut c_void,
    count: u32,
    last: *const u32,
    history: *const u32,
    next: *const Breadcrumb,
}

/// `D3D12_DRED_PAGE_FAULT_OUTPUT`.
#[repr(C)]
struct PageFault {
    address: u64,
    existing: *const Allocation,
    freed: *const Allocation,
}

/// `D3D12_DRED_ALLOCATION_NODE`.
#[repr(C)]
struct Allocation {
    name: *const c_char,
    name_w: *const u16,
    kind: u32,
    next: *const Allocation,
}

pub(super) fn requested() -> bool {
    std::env::var_os("UNVI_DRED").is_some()
}

/// Must run before the device is created.
pub(super) unsafe fn enable() {
    type GetDebug = unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> HRESULT;
    let Some(module) = load_d3d12_module() else {
        return;
    };
    let enabled = unsafe {
        GetProcAddress(module, c"D3D12GetDebugInterface".as_ptr().cast()).is_some_and(|address| {
            let get: GetDebug = std::mem::transmute(address);
            let mut out = null_mut();
            let hr = get(&SETTINGS_IID, &mut out);
            let Ok(settings) = OwnedInterface::from_output(hr, out) else {
                return false;
            };
            let table = settings.vtable::<SettingsVtable>();
            (table.set_auto_breadcrumbs)(settings.as_ptr(), FORCED_ON);
            (table.set_page_fault)(settings.as_ptr(), FORCED_ON);
            true
        })
    };
    unsafe { FreeLibrary(module) };
    record(
        Severity::Info,
        "dred",
        format!("DRED breadcrumbs and page faults enabled={enabled}"),
    );
}

unsafe fn text(name: *const c_char) -> String {
    if name.is_null() {
        "-".into()
    } else {
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Records the breadcrumbs of unfinished lists and the page fault, once.
///
/// # Safety
/// `device` is null or the live native title device.
pub unsafe fn report(device: *mut c_void) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if device.is_null() || !requested() || REPORTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut out = null_mut();
    let hr = unsafe {
        let table = &*device.cast::<*const IUnknownVtable>().read();
        (table.query_interface)(device, &DATA_IID, &mut out)
    };
    let Ok(data) = (unsafe { OwnedInterface::from_output(hr, out) }) else {
        record(
            Severity::Warning,
            "dred",
            format!("DRED data unavailable: {hr:#010x}"),
        );
        return;
    };
    let table = unsafe { data.vtable::<DataVtable>() };
    let mut fault = PageFault {
        address: 0,
        existing: null_mut(),
        freed: null_mut(),
    };
    let hr = unsafe { (table.get_page_fault)(data.as_ptr(), &mut fault) };
    record(
        Severity::Error,
        "dred",
        format!("page fault {hr:#010x} va={:#x}", fault.address),
    );
    for (label, mut node) in [("existing", fault.existing), ("freed", fault.freed)] {
        while let Some(allocation) = unsafe { node.as_ref() } {
            record(
                Severity::Error,
                "dred",
                format!(
                    "  {label} allocation kind={} name={}",
                    allocation.kind,
                    unsafe { text(allocation.name) }
                ),
            );
            node = allocation.next;
        }
    }
    let mut head = null_mut::<Breadcrumb>().cast_const();
    let hr = unsafe { (table.get_breadcrumbs)(data.as_ptr(), &mut head) };
    record(Severity::Error, "dred", format!("breadcrumbs {hr:#010x}"));
    let mut node = head;
    while let Some(crumb) = unsafe { node.as_ref() } {
        let last = unsafe { crumb.last.as_ref() }.copied().unwrap_or(0);
        if last < crumb.count && !crumb.history.is_null() {
            // An unfinished list: the operations around the last one completed.
            let history =
                unsafe { std::slice::from_raw_parts(crumb.history, crumb.count as usize) };
            let from = last.saturating_sub(8) as usize;
            let to = (last as usize + 4).min(history.len());
            record(
                Severity::Error,
                "dred",
                format!(
                    "  list={:p} queue={:p} completed {last}/{} ops[{from}..{to}]={:?}",
                    crumb.list,
                    crumb.queue,
                    crumb.count,
                    &history[from..to]
                ),
            );
        }
        node = crumb.next;
    }
}
