//! Native timestamp queries with persistently mapped readback results.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::sync::{Arc, Mutex, OnceLock};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use super::buffers::{BufferMemory, NativeBuffer};
use super::com::OwnedInterface;
use super::fence::NativeFence;
use super::xbox_abi::{DEVICE_VTABLE, LIST_VTABLE};

const QUERY_IID: Guid = Guid {
    data1: 0x0d96_58ae,
    data2: 0xed45,
    data3: 0x469e,
    data4: [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4],
};
const TIMESTAMP: u32 = 2;

#[repr(C)]
struct QueryDesc {
    kind: u32,
    count: u32,
    node_mask: u32,
}

struct Table {
    heap: OwnedInterface,
    buffer: NativeBuffer,
    count: u32,
}

// Native D3D12 interfaces are thread-safe; table identity is immutable.
unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Drop for Table {
    fn drop(&mut self) {
        type Unmap = unsafe extern "system" fn(*mut c_void, u32, *const usize);
        let unmap: Unmap = unsafe { std::mem::transmute(method(self.buffer.as_ptr(), 9)) };
        unsafe { unmap(self.buffer.as_ptr(), 0, [0usize, 0].as_ptr()) };
    }
}

struct Flight {
    _tables: Vec<Arc<Table>>,
    _queue: OwnedInterface,
    fence: NativeFence,
}

#[derive(Default)]
struct State {
    tables: BTreeMap<usize, Arc<Table>>,
    lists: BTreeMap<usize, Vec<Arc<Table>>>,
    pending: Vec<Flight>,
}

// All pending queue references and recording ownership are mutex-protected.
unsafe impl Send for State {}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn retire(state: &mut State) {
    state
        .pending
        .retain(|flight| flight.fence.completed_value() != 1);
}

unsafe fn method(object: *mut c_void, slot: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(slot) }
}

fn query_index(base: usize, count: u32, address: usize) -> Option<u32> {
    let offset = address.checked_sub(base)?;
    let index = u32::try_from(offset / 8).ok()?;
    (offset % 8 == 0 && index < count).then_some(index)
}

/// # Safety
/// The device is live and is the device used by the title's query lists.
pub unsafe fn allocate(device: *mut c_void, size: usize) -> Result<*mut u8, HRESULT> {
    if device.is_null() {
        return Err(E_POINTER);
    }
    if size == 0 || size % 8 != 0 || size > 8 * 1024 * 1024 {
        return Err(E_INVALIDARG);
    }
    type Create = unsafe extern "system" fn(
        *mut c_void,
        *const QueryDesc,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT;
    let create: Create = unsafe {
        std::mem::transmute(
            DEVICE_VTABLE
                .try_native_slot(device, 39)
                .unwrap_or_else(|| method(device, 39)),
        )
    };
    let count = (size / 8) as u32;
    let mut heap = null_mut();
    let desc = QueryDesc {
        kind: 1,
        count,
        node_mask: 0,
    };
    let hr = unsafe { create(device, &desc, &QUERY_IID, &mut heap) };
    let heap = unsafe { OwnedInterface::from_output(hr, heap) }?;
    let buffer = unsafe { NativeBuffer::create(device, size, BufferMemory::Readback) }?;
    type Map =
        unsafe extern "system" fn(*mut c_void, u32, *const usize, *mut *mut c_void) -> HRESULT;
    let map: Map = unsafe { std::mem::transmute(method(buffer.as_ptr(), 8)) };
    let mut cpu = null_mut();
    let range = [0usize, size];
    let hr = unsafe { map(buffer.as_ptr(), 0, range.as_ptr(), &mut cpu) };
    if hr < 0 || cpu.is_null() {
        return Err(if hr < 0 { hr } else { E_FAIL });
    }
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    retire(&mut state);
    assert!(!state.tables.contains_key(&(cpu as usize)));
    state.tables.insert(
        cpu as usize,
        Arc::new(Table {
            heap,
            buffer,
            count,
        }),
    );
    record(
        Severity::Info,
        "native-timestamps",
        format!("mapped {count} timestamp queries at {cpu:p}"),
    );
    Ok(cpu.cast())
}

/// # Safety
/// list is open on the table's device, and the title owns the query index.
pub unsafe fn timestamp(
    list: *mut c_void,
    address: usize,
    value: u64,
    flush: u32,
    flags: u32,
) -> Result<(), HRESULT> {
    if list.is_null() || value != 0 || flush != 0 || flags != 1 {
        return Err(E_INVALIDARG);
    }
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    let (&base, table) = state
        .tables
        .range(..=address)
        .next_back()
        .ok_or(E_INVALIDARG)?;
    let index = query_index(base, table.count, address).ok_or(E_INVALIDARG)?;
    let table = Arc::clone(table);
    type GetType = unsafe extern "system" fn(*mut c_void) -> u32;
    let get_type: GetType = unsafe { std::mem::transmute(method(list, 8)) };
    // The captured timestamp path records on a DIRECT list.
    if unsafe { get_type(list) } != 0 {
        return Err(E_INVALIDARG);
    }
    type End = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32);
    type Resolve =
        unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut c_void, u64);
    let end: End = unsafe {
        std::mem::transmute(
            LIST_VTABLE
                .try_native_slot(list, 53)
                .unwrap_or_else(|| method(list, 53)),
        )
    };
    let resolve: Resolve = unsafe {
        std::mem::transmute(
            LIST_VTABLE
                .try_native_slot(list, 54)
                .unwrap_or_else(|| method(list, 54)),
        )
    };
    unsafe {
        end(list, table.heap.as_ptr(), TIMESTAMP, index);
        resolve(
            list,
            table.heap.as_ptr(),
            TIMESTAMP,
            index,
            1,
            table.buffer.as_ptr(),
            u64::from(index) * 8,
        );
    }
    let references = state.lists.entry(list as usize).or_default();
    if !references
        .iter()
        .any(|existing| Arc::ptr_eq(existing, &table))
    {
        references.push(table);
    }
    record(
        Severity::Info,
        "native-timestamps",
        format!("recorded timestamp index={index} address={address:#x}"),
    );
    Ok(())
}

/// # Safety
/// The title must stop accessing the mapped CPU address. Recorded and
/// submitted lists keep the native table alive independently.
pub unsafe fn release(address: usize) -> Result<(), HRESULT> {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    retire(&mut state);
    state.tables.remove(&address).ok_or(E_INVALIDARG)?;
    Ok(())
}

pub(super) fn discard_list(list: usize) {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    state.lists.remove(&list);
    retire(&mut state);
}

/// # Safety
/// The title just submitted these closed lists on the live native queue,
/// and will not reset them until this hook returns.
pub unsafe fn after_submit(
    device: *mut c_void,
    queue: *mut c_void,
    lists: &[*mut c_void],
) -> Result<(), HRESULT> {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    retire(&mut state);
    let mut tables = Vec::new();
    for list in lists {
        if let Some(references) = state.lists.get(&(*list as usize)) {
            for table in references {
                if !tables.iter().any(|existing| Arc::ptr_eq(existing, table)) {
                    tables.push(Arc::clone(table));
                }
            }
        }
    }
    if tables.is_empty() {
        return Ok(());
    }
    let queue_ref = unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_POINTER)?) };
    let fence = unsafe { NativeFence::create(device, 0, 0)? };
    let hr = unsafe { fence.signal_on(queue, 1) };
    // Keep the flight even on signal failure; a missing signal is not retirement.
    state.pending.push(Flight {
        _tables: tables,
        _queue: queue_ref,
        fence,
    });
    if hr < 0 { Err(hr) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_indices_are_bounded() {
        assert_eq!(query_index(0x1000, 3, 0x1010), Some(2));
        assert_eq!(query_index(0x1000, 3, 0x1018), None);
        assert_eq!(query_index(0x1000, 3, 0xff8), None);
        assert_eq!(query_index(0x1000, 3, 0x1004), None);
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter"]
    fn native_timestamps_resolve_to_mapped_memory() {
        use super::super::allocators::create_native_allocator;
        use super::super::commands::GRAPHICS_LIST_IID;
        const QUEUE_IID: Guid = Guid {
            data1: 0x0ec8_70a6,
            data2: 0x5d7e,
            data3: 0x4c22,
            data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        };
        type CreateQueue = unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT;
        type CreateList = unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut c_void,
            *mut c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT;
        type Close = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        type Execute = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);
        unsafe {
            let mut out = null_mut();
            let hr = super::super::create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let create_queue: CreateQueue = std::mem::transmute(method(device.as_ptr(), 8));
            let hr = create_queue(device.as_ptr(), &[0; 4], &QUEUE_IID, &mut out);
            let queue = OwnedInterface::from_output(hr, out).unwrap();
            let allocator = create_native_allocator(device.as_ptr(), 0).unwrap();
            let create_list: CreateList = std::mem::transmute(method(device.as_ptr(), 12));
            let hr = create_list(
                device.as_ptr(),
                0,
                0,
                allocator.as_ptr(),
                null_mut(),
                &GRAPHICS_LIST_IID,
                &mut out,
            );
            let list = OwnedInterface::from_output(hr, out).unwrap();
            let address = allocate(device.as_ptr(), 16).unwrap();
            timestamp(list.as_ptr(), address as usize, 0, 0, 1).unwrap();
            timestamp(list.as_ptr(), address as usize + 8, 0, 0, 1).unwrap();
            let close: Close = std::mem::transmute(method(list.as_ptr(), 9));
            assert!(close(list.as_ptr()) >= 0);
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            let execute: Execute = std::mem::transmute(method(queue.as_ptr(), 10));
            execute(queue.as_ptr(), 1, &list.as_ptr());
            after_submit(device.as_ptr(), queue.as_ptr(), &[list.as_ptr()]).unwrap();
            assert!(fence.signal_on(queue.as_ptr(), 1) >= 0);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while fence.completed_value() != 1 {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let first = address.cast::<u64>().read_volatile();
            let second = address.add(8).cast::<u64>().read_volatile();
            assert!(first > 0 && second >= first, "timestamps {first}, {second}");
            release(address as usize).unwrap();
            discard_list(list.as_ptr() as usize);
            assert!(
                !state()
                    .lock()
                    .unwrap()
                    .lists
                    .contains_key(&(list.as_ptr() as usize))
            );
        }
    }
}
