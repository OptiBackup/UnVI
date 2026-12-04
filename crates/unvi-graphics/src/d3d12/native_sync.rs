//! GPU progress markers backed by a native D3D12 readback buffer.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use super::buffers::{BufferMemory, NativeBuffer};
use super::com::OwnedInterface;
use super::xbox_abi::LIST_VTABLE;

const TABLE_BYTES: usize = 0xd8;
const LIST2_IID: Guid = Guid {
    data1: 0x38c3_e585,
    data2: 0xff17,
    data3: 0x412c,
    data4: [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
};
const MARKER_OUT: u32 = 2;

static DEVICE: AtomicUsize = AtomicUsize::new(0);
static SUPPORT: AtomicUsize = AtomicUsize::new(0);
static TABLE: OnceLock<Result<MarkerTable, HRESULT>> = OnceLock::new();

/// The title's device is published before its query memory is allocated.
pub fn title_device() -> *mut c_void {
    DEVICE.load(Ordering::Acquire) as *mut c_void
}

#[repr(C)]
struct Immediate {
    destination: u64,
    value: u32,
    padding: u32,
}

#[derive(Clone, Copy)]
struct MarkerTable {
    cpu: usize,
    gpu: u64,
}

impl MarkerTable {
    fn address(self, cpu: u64) -> Option<u64> {
        let offset = cpu.checked_sub(self.cpu as u64)?;
        if offset % 4 != 0 || offset > (TABLE_BYTES - 4) as u64 {
            return None;
        }
        self.gpu.checked_add(offset)
    }
}

/// # Safety
/// device must remain live throughout title execution.
pub unsafe fn set_device(device: *mut c_void) {
    if device.is_null() {
        return;
    }
    type Check = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> HRESULT;
    // D3D12_FEATURE_DATA_D3D12_OPTIONS3: five 32-bit fields, support at index 2.
    let mut options = [0u32; 5];
    let check: Check = unsafe { std::mem::transmute(slot(device, 13)) };
    let hr = unsafe { check(device, 21, options.as_mut_ptr().cast(), 20) };
    SUPPORT.store(
        if hr >= 0 { options[2] as usize } else { 0 },
        Ordering::Release,
    );
    DEVICE.store(device as usize, Ordering::Release);
    record(
        Severity::Info,
        "native-sync",
        format!(
            "WriteBufferImmediate support={:#x} hr={hr:#010x}",
            options[2]
        ),
    );
}

unsafe fn slot(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}

/// Replaces the title's 216-byte CPU marker table with the mapped address of
/// a native COPY_DEST readback buffer. The title still initializes its bytes.
///
/// # Safety
/// Called once during graphics initialization; the device remains live.
pub unsafe fn allocate_table(size: usize, alignment: usize) -> Result<*mut u8, HRESULT> {
    if size != TABLE_BYTES || alignment != 4 {
        return Err(E_INVALIDARG);
    }
    let device = DEVICE.load(Ordering::Acquire) as *mut c_void;
    if device.is_null() {
        return Err(E_POINTER);
    }
    let table = TABLE.get_or_init(|| unsafe { create_table(device) });
    table.map(|table| table.cpu as *mut u8)
}

unsafe fn create_table(device: *mut c_void) -> Result<MarkerTable, HRESULT> {
    let buffer = unsafe { NativeBuffer::create(device, TABLE_BYTES, BufferMemory::Readback) }?;
    let resource = buffer.as_ptr();
    type Map =
        unsafe extern "system" fn(*mut c_void, u32, *const usize, *mut *mut c_void) -> HRESULT;
    type GpuAddress = unsafe extern "system" fn(*mut c_void) -> u64;
    let map: Map = unsafe { std::mem::transmute(slot(resource, 8)) };
    let gpu_address: GpuAddress = unsafe { std::mem::transmute(slot(resource, 11)) };
    let gpu = unsafe { gpu_address(resource) };
    if gpu == 0 {
        return Err(E_FAIL);
    }
    let mut cpu = std::ptr::null_mut();
    let range = [0usize, TABLE_BYTES];
    let hr = unsafe { map(resource, 0, range.as_ptr(), &mut cpu) };
    if hr < 0 || cpu.is_null() {
        return Err(if hr < 0 { hr } else { E_FAIL });
    }
    // shortcut: the title owns the mapped table for its full process lifetime; add an explicit shutdown hook if the engine recreates its device.
    std::mem::forget(buffer);
    record(
        Severity::Info,
        "native-sync",
        format!("mapped marker table cpu={cpu:p} gpu={gpu:#x} bytes={TABLE_BYTES}"),
    );
    Ok(MarkerTable {
        cpu: cpu as usize,
        gpu,
    })
}

/// Record an ordered GPU marker for the title's mapped synchronization table.
///
/// # Safety
/// list is an open command list; the table and list must use the same device.
pub unsafe fn write_marker(
    list: *mut c_void,
    address: u64,
    value: u32,
    flush: u32,
    flags: u32,
) -> Result<(), HRESULT> {
    if list.is_null() || flush != 0 || flags != 0 {
        return Err(E_INVALIDARG);
    }
    let table = TABLE.get().ok_or(E_FAIL)?.as_ref().map_err(|hr| *hr)?;
    let destination = table.address(address).ok_or(E_INVALIDARG)?;
    type GetType = unsafe extern "system" fn(*mut c_void) -> u32;
    let get_type: GetType = unsafe { std::mem::transmute(slot(list, 8)) };
    let kind = unsafe { get_type(list) };
    if kind >= usize::BITS || SUPPORT.load(Ordering::Acquire) & (1usize << kind) == 0 {
        return Err(E_NOTIMPL);
    }
    unsafe { record_immediate(list, destination, value) }
}

unsafe fn record_immediate(list: *mut c_void, destination: u64, value: u32) -> Result<(), HRESULT> {
    type Query = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT;
    type Write = unsafe extern "system" fn(*mut c_void, u32, *const Immediate, *const u32);
    let query: Query = unsafe { std::mem::transmute(slot(list, 0)) };
    let mut list2 = std::ptr::null_mut();
    let hr = unsafe { query(list, &LIST2_IID, &mut list2) };
    let list2 = unsafe { OwnedInterface::from_output(hr, list2) }?;
    let list = list2.as_ptr();
    // QueryInterface may return the same interface whose vtable was replaced
    // by the legacy adapter. Call its original Windows slot in that case.
    let address = LIST_VTABLE
        .try_native_slot(list, 66)
        .unwrap_or_else(|| unsafe { slot(list, 66) });
    let write: Write = unsafe { std::mem::transmute(address) };
    let param = Immediate {
        destination,
        value,
        padding: 0,
    };
    unsafe { write(list, 1, &param, &MARKER_OUT) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_addresses_stay_inside_the_native_table() {
        let table = MarkerTable {
            cpu: 0x1000,
            gpu: 0x2000,
        };
        assert_eq!(table.address(0x1000), Some(0x2000));
        assert_eq!(table.address(0x10d4), Some(0x20d4));
        assert_eq!(table.address(0x10d8), None);
        assert_eq!(table.address(0xffc), None);
        assert_eq!(table.address(0x1001), None);
        assert_eq!(std::mem::size_of::<Immediate>(), 16);
    }
}
