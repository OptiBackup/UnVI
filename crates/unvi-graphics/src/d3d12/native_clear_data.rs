//! Immutable native upload snapshots for the title's three-vertex clear.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::buffers::{BufferMemory, NativeBuffer};
use super::com::OwnedInterface;
use super::fence::NativeFence;

pub const CLEAR_BYTES: usize = 100;
// Captured serialized v1.1 root: one raw SRV, t0 space3.
pub(super) const CLEAR_ROOT: [u32; 23] = [
    0x43425844, 0xadc0dd82, 0x79bd85a1, 0xcc08c805, 0xe99aa246, 1, 92, 1, 36, 0x30535452, 48, 2, 1,
    24, 0, 48, 0, 3, 0, 36, 0, 3, 0,
];

struct Snapshot {
    _buffer: NativeBuffer,
    descriptor: Option<u64>,
    size: usize,
}
// Immutable upload data and native D3D12 COM references are thread-safe.
unsafe impl Send for Snapshot {}
unsafe impl Sync for Snapshot {}

struct Flight {
    snapshots: Vec<Arc<Snapshot>>,
    _queue: OwnedInterface,
    fence: NativeFence,
}

#[derive(Default)]
struct State {
    roots: Vec<OwnedInterface>,
    lists: BTreeMap<usize, Vec<Arc<Snapshot>>>,
    pending: Vec<Flight>,
}

// All COM reference ownership is protected by the state mutex.
unsafe impl Send for State {}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn live_uploads(state: &State) -> (usize, usize, usize, usize) {
    let mut unique = BTreeMap::new();
    let mut recording_refs = 0;
    let mut flight_refs = 0;
    for snapshot in state.lists.values().flatten() {
        unique.insert(Arc::as_ptr(snapshot), snapshot.size);
        recording_refs += 1;
    }
    for snapshot in state.pending.iter().flat_map(|flight| &flight.snapshots) {
        unique.insert(Arc::as_ptr(snapshot), snapshot.size);
        flight_refs += 1;
    }
    (
        unique.len(),
        unique.values().sum(),
        recording_refs,
        flight_refs,
    )
}

fn report_uploads(state: &State, event: &str) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("UNVI_UPLOAD_LIFETIME").is_some_and(|v| v == "1"))
    {
        return;
    }
    let (unique, bytes, recording_refs, flight_refs) = live_uploads(state);
    record(
        Severity::Info,
        "native-upload-lifetime",
        format!(
            "{event} unique={unique} buffer_bytes={bytes} recording_refs={recording_refs} flight_refs={flight_refs} lists={} flights={}",
            state.lists.len(),
            state.pending.len()
        ),
    );
}

fn retire(state: &mut State) {
    let before = state.pending.len();
    state
        .pending
        .retain(|flight| flight.fence.completed_value() != 1);
    if before != state.pending.len() {
        report_uploads(state, "retire");
    }
}

fn clear_root_blob(bytes: &[u8]) -> bool {
    bytes.len() == 92
        && bytes
            .chunks_exact(4)
            .zip(CLEAR_ROOT)
            .all(|(bytes, word)| bytes == word.to_le_bytes())
}

/// # Safety
/// root is a live root signature just created from bytes.
pub(super) unsafe fn register_root(root: *mut c_void, bytes: &[u8]) {
    if !clear_root_blob(bytes) {
        return;
    }
    let Some(root) = NonNull::new(root) else {
        return;
    };
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    // shortcut: retain the bounded set of exact clear roots until title teardown.
    if state.roots.len() < 32 && !state.roots.iter().any(|r| r.as_ptr() == root.as_ptr()) {
        state.roots.push(unsafe { OwnedInterface::retain(root) });
    }
}

pub fn recognized_root(root: usize) -> bool {
    state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .roots
        .iter()
        .any(|r| r.as_ptr() as usize == root)
}

pub fn valid_payload(bytes: &[u8; CLEAR_BYTES]) -> bool {
    bytes[..16] == [0xe3, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xe4, 14, 0, 0]
}

/// # Safety
/// The caller owns an open DIRECT list and its exact clear root is active.
pub unsafe fn bind(
    device: *mut c_void,
    list: *mut c_void,
    root: usize,
    bytes: &[u8; CLEAR_BYTES],
) -> Result<u64, HRESULT> {
    if list.is_null() || !valid_payload(bytes) || !recognized_root(root) {
        return Err(E_INVALIDARG);
    }
    let table = unsafe { *list.cast::<*const usize>() };
    let get_type: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(*table.add(8)) };
    if unsafe { get_type(list) } != 0 {
        return Err(E_INVALIDARG);
    }
    let (gpu, _) = unsafe { snapshot_upload(device, list, CLEAR_BYTES, bytes, None)? };
    let set_srv: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(*table.add(40)) };
    unsafe { set_srv(list, 0, gpu) };
    record(
        Severity::Info,
        "native-clear-data",
        format!(
            "SetGraphicsRootShaderResourceView list={list:p} root=0 gpu={gpu:#x} bytes={CLEAR_BYTES}"
        ),
    );
    Ok(gpu)
}

/// # Safety
/// The caller has verified the title's 4080-byte transient vertex allocation
/// and its three initialized, 24-byte vertices at offset zero.
pub unsafe fn snapshot_vertices(
    device: *mut c_void,
    list: *mut c_void,
    bytes: &[u8; 72],
) -> Result<u64, HRESULT> {
    if list.is_null() {
        return Err(E_POINTER);
    }
    let table = unsafe { *list.cast::<*const usize>() };
    let get_type: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(*table.add(8)) };
    if unsafe { get_type(list) } != 0 {
        return Err(E_INVALIDARG);
    }
    // Only the original three vertices are initialized; the original view
    // extent is retained and no other vertices may consume this snapshot.
    unsafe { snapshot_upload(device, list, 4080, bytes, None) }.map(|(gpu, _)| gpu)
}

/// Immutable UPLOAD copy of CPU-authored title data (vertices, indices) that one
/// recording list reads; it is retired with that list's submission fence.
///
/// # Safety
/// `device` is the title device and `list` the live recording list.
pub unsafe fn snapshot_transient(
    device: *mut c_void,
    list: *mut c_void,
    bytes: &[u8],
) -> Result<u64, HRESULT> {
    if list.is_null() || bytes.is_empty() {
        return Err(E_INVALIDARG);
    }
    unsafe { snapshot_upload(device, list, bytes.len().next_multiple_of(256), bytes, None) }
        .map(|(gpu, _)| gpu)
}

/// # Safety
/// The caller owns the recording list and has verified the original CB producer.
pub(super) unsafe fn snapshot_constant(
    device: *mut c_void,
    list: *mut c_void,
    descriptor: u64,
    bytes: &[u8],
) -> Result<(u64, u32), HRESULT> {
    if list.is_null()
        || descriptor == 0
        || !(16..=65536).contains(&bytes.len())
        || !bytes.len().is_multiple_of(16)
    {
        return Err(E_INVALIDARG);
    }
    let table = unsafe { *list.cast::<*const usize>() };
    let get_type: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(*table.add(8)) };
    if unsafe { get_type(list) } != 0 {
        return Err(E_INVALIDARG);
    }
    let size = bytes.len().next_multiple_of(256);
    let mut padded = vec![0; size];
    padded[..bytes.len()].copy_from_slice(bytes);
    let (gpu, _) = unsafe { snapshot_upload(device, list, size, &padded, Some(descriptor))? };
    if gpu % 256 != 0 {
        return Err(E_FAIL);
    }
    Ok((gpu, size as u32))
}

/// The verified composition raw view reads 32 DWORDs from a CPU-authored allocation.
pub(super) unsafe fn snapshot_composition_raw(
    device: *mut c_void,
    list: *mut c_void,
    descriptor: u64,
    bytes: &[u8; 128],
) -> Result<(u64, *mut c_void), HRESULT> {
    if list.is_null() || descriptor == 0 {
        return Err(E_INVALIDARG);
    }
    let table = unsafe { *list.cast::<*const usize>() };
    let get_type: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(*table.add(8)) };
    if unsafe { get_type(list) } != 0 {
        return Err(E_INVALIDARG);
    }
    unsafe { snapshot_upload(device, list, bytes.len(), bytes, Some(descriptor)) }
}

unsafe fn snapshot_upload(
    device: *mut c_void,
    list: *mut c_void,
    size: usize,
    bytes: &[u8],
    descriptor: Option<u64>,
) -> Result<(u64, *mut c_void), HRESULT> {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    retire(&mut state);
    if let Some(descriptor) = descriptor {
        if state
            .lists
            .values()
            .flatten()
            .chain(state.pending.iter().flat_map(|f| &f.snapshots))
            .any(|snapshot| snapshot.descriptor == Some(descriptor))
        {
            // A recorded or in-flight list can still read this descriptor.
            return Err(E_INVALIDARG);
        }
    }
    // Recording and in-flight lists can share snapshots; the native allocation
    // is the authority on available memory, not a global count of references.
    // shortcut: one committed buffer per snapshot, pool allocations when profiling warrants it.
    let mut buffer = unsafe { NativeBuffer::create(device, size, BufferMemory::Upload) }
        .inspect_err(|_| report_uploads(&state, "allocation-failed"))?;
    unsafe {
        buffer.fill_upload(0, bytes.len(), |out| {
            out.copy_from_slice(bytes);
            Ok(())
        })?
    };
    let resource = buffer.as_ptr();
    let address: unsafe extern "system" fn(*mut c_void) -> u64 =
        unsafe { std::mem::transmute(*(*resource.cast::<*const usize>()).add(11)) };
    let gpu = unsafe { address(resource) };
    if gpu == 0 || gpu % 4 != 0 {
        return Err(E_FAIL);
    }
    state
        .lists
        .entry(list as usize)
        .or_default()
        .push(Arc::new(Snapshot {
            _buffer: buffer,
            descriptor,
            size,
        }));
    Ok((gpu, resource))
}

pub(super) fn discard_list(list: usize) {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    if state.lists.remove(&list).is_some() {
        report_uploads(&state, "discard-list");
    }
    retire(&mut state);
}

/// # Safety
/// Lists have just been submitted and cannot reset before the hook returns.
pub unsafe fn after_submit(
    device: *mut c_void,
    queue: *mut c_void,
    lists: &[*mut c_void],
) -> Result<(), HRESULT> {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    retire(&mut state);
    let snapshots: Vec<_> = lists
        .iter()
        .filter_map(|list| state.lists.get(&(*list as usize)))
        .flatten()
        .cloned()
        .collect();
    if snapshots.is_empty() {
        return Ok(());
    }
    let queue_ref = unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_POINTER)?) };
    let fence = unsafe { NativeFence::create(device, 0, 0)? };
    let hr = unsafe { fence.signal_on(queue, 1) };
    record(
        Severity::Info,
        "native-clear-data",
        format!(
            "submitted {} snapshots, retirement signal={hr:#010x}",
            snapshots.len()
        ),
    );
    state.pending.push(Flight {
        snapshots,
        _queue: queue_ref,
        fence,
    });
    report_uploads(&state, "submit");
    if hr < 0 { Err(hr) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a native D3D12 adapter"]
    fn transient_snapshots_support_dense_recording_lists() {
        use super::super::{commands::ComputeCommands, create_native_device11};

        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = create_native_device11(std::ptr::null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let list = ComputeCommands::create_for_kind(device.as_ptr(), 0).unwrap();
            let ptr = list.as_ptr();
            let mut addresses = std::collections::BTreeSet::new();
            for index in 0..300u32 {
                let result = snapshot_transient(device.as_ptr(), ptr, &index.to_le_bytes());
                if result.is_err() {
                    discard_list(ptr as usize);
                }
                assert!(addresses.insert(result.unwrap()));
            }
            discard_list(ptr as usize);
        }
    }

    #[test]
    #[ignore = "requires a native D3D12 adapter"]
    fn transient_vertex_snapshot_gpu_readback() {
        use super::super::{
            Guid,
            commands::{ComputeCommands, execute_compute_lists},
            create_native_device11,
        };
        use std::{
            ptr::null_mut,
            time::{Duration, Instant},
        };

        unsafe {
            let mut out = null_mut();
            let hr = create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let queue_iid = Guid {
                data1: 0x0ec870a6,
                data2: 0x5d7e,
                data3: 0x4c22,
                data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            };
            let create_queue: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*(*device.as_ptr().cast::<*const usize>()).add(8));
            let hr = create_queue(device.as_ptr(), &[0; 4], &queue_iid, &mut out);
            let queue = OwnedInterface::from_output(hr, out).unwrap();
            let mut list = ComputeCommands::create_for_kind(device.as_ptr(), 0).unwrap();
            let ptr = list.as_ptr();
            let bytes = std::array::from_fn::<_, 72, _>(|i| (i * 7) as u8);
            let second = std::array::from_fn::<_, 72, _>(|i| (i * 11 + 19) as u8);
            let first_va = snapshot_vertices(device.as_ptr(), ptr, &bytes).unwrap();
            let second_va = snapshot_vertices(device.as_ptr(), ptr, &second).unwrap();
            let raw = std::array::from_fn::<_, 128, _>(|i| (i * 13 + 7) as u8);
            let (raw_va, raw_resource) =
                snapshot_composition_raw(device.as_ptr(), ptr, 1, &raw).unwrap();
            assert_ne!(raw_va, 0);
            assert!(snapshot_composition_raw(device.as_ptr(), ptr, 1, &raw).is_err());
            assert_ne!(first_va, 0);
            assert_ne!(second_va, 0);
            assert_ne!(first_va, second_va);
            let (sources, weak) = {
                let state = state().lock().unwrap();
                let uploads = &state.lists[&(ptr as usize)];
                assert_eq!(uploads.len(), 3);
                (
                    [uploads[0]._buffer.as_ptr(), uploads[1]._buffer.as_ptr()],
                    uploads.iter().map(Arc::downgrade).collect::<Vec<_>>(),
                )
            };
            let readback = NativeBuffer::create(
                device.as_ptr(),
                bytes.len() + second.len() + raw.len(),
                BufferMemory::Readback,
            )
            .unwrap();
            list.copy_buffer_region(readback.as_ptr(), 0, sources[0], 0, bytes.len() as u64);
            list.copy_buffer_region(
                readback.as_ptr(),
                bytes.len() as u64,
                sources[1],
                0,
                second.len() as u64,
            );
            list.copy_buffer_region(readback.as_ptr(), 144, raw_resource, 0, 128);
            let list = list.close().unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            let gate = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            assert_eq!(gate.wait_on(queue.as_ptr(), 1), 0);
            execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
            after_submit(device.as_ptr(), queue.as_ptr(), &[ptr]).unwrap();
            discard_list(ptr as usize);
            let retained = weak.iter().all(|snapshot| snapshot.strong_count() == 1);
            assert_eq!(gate.signal_cpu(1), 0);
            assert!(retained);
            assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while fence.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(fence.completed_value(), 1);
            let mut actual = [0; 272];
            readback.readback(0, &mut actual).unwrap();
            assert_eq!(actual[..72], bytes);
            assert_eq!(actual[72..144], second);
            assert_eq!(actual[144..], raw);
            discard_list(ptr as usize);
            assert!(weak.iter().all(|snapshot| snapshot.strong_count() == 0));
        }
    }

    #[test]
    fn clear_contract_matches_only_captured_layout() {
        let mut root: Vec<_> = CLEAR_ROOT.into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(clear_root_blob(&root));
        root[84] = 2;
        assert!(!clear_root_blob(&root));
        let mut bytes = [0; CLEAR_BYTES];
        bytes[..4].copy_from_slice(&0x8e3u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&0xee4u32.to_le_bytes());
        assert!(valid_payload(&bytes));
        bytes[12] ^= 1;
        assert!(!valid_payload(&bytes));
    }
}
