//! Native root signature serializer dispatch.

pub mod allocators;
pub mod buffers;
mod com;
pub mod commands;
mod debug;
mod dred;
pub mod fence;
pub mod native_clear_data;
pub mod native_composition;
pub mod native_constants;
pub mod native_depth_restore;
pub mod native_present;
pub mod native_present_startup;
pub mod native_rt_capture;
pub mod native_startup_gate;
pub mod native_sync;
pub mod native_timestamps;
pub mod page_mappings;
pub mod queue;
mod root_slots;
mod texture_map;
pub mod texture_upload;
pub mod xbox_abi;
mod xbox_descriptors;
pub use xbox_descriptors::{
    copy_into_title_table, create_table_composition_raw, create_table_constant,
    remember_bound_heaps, title_table_gpu_handle, valid_bound_gpu_handle,
};
mod xbox_formats;
pub use xbox_formats::view_format;
mod xbox_frames;
mod xbox_lists;
pub use xbox_lists::{mark_rectangle_pipeline, recorded_pipeline, set_topology, watch_pipeline};
mod xbox_pipelines;
mod xbox_resources;
mod xbox_samplers;
mod xbox_signatures;
mod xbox_views;
pub use xbox_views::capture_composition_raw;

#[cfg(test)]
mod command_tests;
#[cfg(test)]
mod native_depth_test;

use std::ffi::{CStr, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER, FreeLibrary};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::core::HRESULT;

use crate::{GraphicsCall, record_call};

const MODULE: &str = "d3d12.dll";
const SYMBOL: &str = "D3D12SerializeVersionedRootSignature";
type Serialize =
    unsafe extern "system" fn(*const c_void, *mut *mut c_void, *mut *mut c_void) -> HRESULT;
type CreateDevice =
    unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> HRESULT;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// IID_ID3D12Device11 from the installed Windows 10.0.26100 SDK header. The
// candidate's D3D12XboxCreateDevice callsite passes the same 16 bytes.
const IID_ID3D12_DEVICE11: Guid = Guid {
    data1: 0x5405_c344,
    data2: 0xd457,
    data3: 0x444e,
    data4: [0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39],
};
const D3D_FEATURE_LEVEL_11_0: u32 = 0xb000;

fn load_d3d12_module() -> Option<*mut c_void> {
    let capacity = unsafe { GetSystemDirectoryW(null_mut(), 0) };
    if capacity == 0 {
        return None;
    }
    let mut path = vec![0; capacity as usize];
    let length = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), capacity) };
    if length == 0 || length >= capacity {
        return None;
    }
    path.truncate(length as usize);
    path.extend("\\d3d12.dll".encode_utf16().chain([0]));
    let module = unsafe { LoadLibraryExW(path.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    (!module.is_null()).then_some(module)
}

/// The address of a `d3d12.dll` export from System32. The module stays loaded
/// on success: callers cache the pointer and may hold blobs it returns.
fn d3d12_export(name: &CStr) -> Option<unsafe extern "system" fn() -> isize> {
    let module = load_d3d12_module()?;
    // SAFETY: the module is loaded and `name` is NUL-terminated.
    let address = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    if address.is_none() {
        // SAFETY: releases the reference taken by `load_d3d12_module`.
        unsafe { FreeLibrary(module) };
    }
    address
}

/// Creates the host's standard `ID3D12Device11` interface for the candidate
/// device IID. This is a native capability bridge only: it does not parse or
/// apply Xbox create-device parameters and does not proxy Xbox vtable slots.
/// It is deliberately not registered as a redirectable Xbox import.
///
/// # Safety
/// `adapter` must be null or a valid DXGI adapter pointer. `out` must point to
/// a writable COM interface slot. A successful result transfers one COM ref.
pub unsafe fn create_native_device11(adapter: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { out.write(null_mut()) };
    record_call(
        GraphicsCall::CreateNativeDevice,
        MODULE,
        "D3D12CreateDevice",
    );
    static CREATE_DEVICE: OnceLock<Option<CreateDevice>> = OnceLock::new();
    let create = CREATE_DEVICE.get_or_init(|| {
        // SAFETY: the export has the signature declared in d3d12.h.
        d3d12_export(c"D3D12CreateDevice").map(|f| unsafe { std::mem::transmute(f) })
    });
    if create.is_some() && dred::requested() {
        unsafe { dred::enable() };
    }
    let debug_enabled = create.is_some() && debug::enable();
    let hr = match create {
        // SAFETY: adapter/out are supplied by the caller; the IID and feature
        // level are fixed to the candidate's observed ID3D12Device11 request.
        Some(create) => unsafe {
            create(adapter, D3D_FEATURE_LEVEL_11_0, &IID_ID3D12_DEVICE11, out)
        },
        None => E_NOTIMPL,
    };
    if debug_enabled && hr >= 0 && !unsafe { out.read() }.is_null() {
        unsafe { debug::register(out.read()) };
    }
    hr
}

/// Records DRED's breadcrumbs and page fault for the title device, once (`UNVI_DRED=1`).
///
/// # Safety
/// Call only after the title device exists or is gone; it is not used afterwards.
pub unsafe fn report_device_removal() {
    unsafe { dred::report(native_sync::title_device()) };
}

/// Forwards `D3D12CreateRootSignatureDeserializer` to the Windows runtime.
///
/// # Safety
/// Same contract as the Windows SDK function of the same name.
pub unsafe fn create_root_signature_deserializer(
    data: *const c_void,
    size: usize,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    type Deserialize =
        unsafe extern "system" fn(*const c_void, usize, *const c_void, *mut *mut c_void) -> HRESULT;
    static DESERIALIZE: OnceLock<Option<Deserialize>> = OnceLock::new();
    let deserialize = DESERIALIZE.get_or_init(|| {
        // SAFETY: the export has the signature declared in d3d12.h.
        d3d12_export(c"D3D12CreateRootSignatureDeserializer")
            .map(|f| unsafe { std::mem::transmute(f) })
    });
    match deserialize {
        // SAFETY: forwarded from the caller.
        Some(deserialize) => unsafe { deserialize(data, size, iid, out) },
        None => E_NOTIMPL,
    }
}

/// Serializes a versioned root signature with the Windows D3D12 runtime.
///
/// # Safety
/// A non-null `desc` must conform to the Windows SDK descriptor for its version,
/// including its nested arrays. Non-null output pointers must address separate
/// writable slots. The caller owns any returned COM references.
/// `D3D12_VERSIONED_ROOT_SIGNATURE_DESC`: version, then the 1.0/1.1/1.2
/// descriptor, all of which keep `Flags` last at the same offset.
const VERSIONED_DESC_BYTES: usize = 0x30;
const ROOT_FLAGS_OFFSET: usize = 0x28;
/// Root signature flags defined by the Windows SDK; the Xbox BVH builder
/// sets bits 24 and 25, which Windows rejects.
const WINDOWS_ROOT_FLAGS: u32 = 0xFFF;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(
        skip: u32,
        count: u32,
        frames: *mut *mut c_void,
        hash: *mut u32,
    ) -> u16;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        length: usize,
        copied: *mut usize,
    ) -> i32;
}

fn root_capture_read(address: usize, bytes: &mut [u8]) -> bool {
    let mut copied = 0;
    address != 0
        && unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address as *const c_void,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut copied,
            )
        } != 0
        && copied == bytes.len()
}

fn root_capture_ranges(desc: &[u8; VERSIONED_DESC_BYTES]) -> Option<String> {
    let field = |at: usize| u32::from_le_bytes(desc[at..at + 4].try_into().unwrap());
    let version = field(0);
    let count = field(8) as usize;
    if !(1..=3).contains(&version) || count > 64 {
        return None;
    }
    let address = usize::from_le_bytes(desc[16..24].try_into().unwrap());
    let mut params = vec![0; count * 32];
    if count != 0 && !root_capture_read(address, &mut params) {
        return None;
    }
    let mut result = Vec::new();
    for (i, param) in params.chunks_exact(32).enumerate() {
        let word = |at: usize| u32::from_le_bytes(param[at..at + 4].try_into().unwrap());
        let kind = word(0);
        let visibility = word(24);
        if kind == 0 {
            let count = word(8) as usize;
            if count > 1024 {
                return None;
            }
            let stride = if version == 1 { 20 } else { 24 };
            let address = usize::from_le_bytes(param[16..24].try_into().unwrap());
            let mut ranges = vec![0; count * stride];
            if count != 0 && !root_capture_read(address, &mut ranges) {
                return None;
            }
            for range in ranges.chunks_exact(stride) {
                let r = |at: usize| u32::from_le_bytes(range[at..at + 4].try_into().unwrap());
                result.push(format!("p{i}:vis={visibility}:type={}:count={}:reg={}:space={}:flags={:#x}:offset={:#x}", r(0),r(4),r(8),r(12),if version == 1 {0} else {r(16)},r(stride-4)));
            }
        } else {
            result.push(format!(
                "p{i}:vis={visibility}:type={kind}:reg={}:space={}:extra={:#x}",
                word(8),
                word(12),
                word(16)
            ));
        }
    }
    Some(result.join(";"))
}

pub unsafe fn serialize_versioned_root_signature(
    desc: *const c_void,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    for out in [blob, error] {
        if !out.is_null() {
            // SAFETY: every non-null output points to a writable slot.
            unsafe { out.write(null_mut()) };
        }
    }
    if desc.is_null() || blob.is_null() {
        return E_INVALIDARG;
    }

    record_call(GraphicsCall::SerializeRootSignature, MODULE, SYMBOL);
    // SAFETY: every versioned descriptor is at least VERSIONED_DESC_BYTES long.
    let mut native = unsafe { desc.cast::<[u8; VERSIONED_DESC_BYTES]>().read_unaligned() };
    let flags = u32::from_le_bytes(native[ROOT_FLAGS_OFFSET..][..4].try_into().unwrap());
    let capture = std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some();
    let provenance = if capture {
        root_capture_ranges(&native)
    } else {
        None
    };
    native[ROOT_FLAGS_OFFSET..][..4].copy_from_slice(&(flags & WINDOWS_ROOT_FLAGS).to_le_bytes());
    // SAFETY: the title's description and its arrays outlive this call.
    let _slots = unsafe { root_slots::extend(&mut native) };
    static SERIALIZE: OnceLock<Option<Serialize>> = OnceLock::new();
    let serializer = SERIALIZE.get_or_init(|| {
        // SAFETY: the export has the signature declared in d3d12.h.
        d3d12_export(c"D3D12SerializeVersionedRootSignature")
            .map(|f| unsafe { std::mem::transmute(f) })
    });
    let hr = match serializer {
        // SAFETY: the local copy keeps the caller's nested pointers valid.
        Some(serialize) => unsafe { serialize(native.as_ptr().cast(), blob, error) },
        None => E_NOTIMPL,
    };
    if capture {
        let mut frames = [null_mut(); 16];
        let count = unsafe {
            RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), null_mut())
        } as usize;
        let base = unsafe { GetModuleHandleW(null_mut()) } as usize;
        let mut data = null_mut();
        let mut length = 0;
        if hr >= 0 && !unsafe { *blob }.is_null() {
            let object = unsafe { *blob };
            let table = unsafe { *object.cast::<*const usize>() };
            let pointer: unsafe extern "system" fn(*mut c_void) -> *mut c_void =
                unsafe { std::mem::transmute(*table.add(3)) };
            let size: unsafe extern "system" fn(*mut c_void) -> usize =
                unsafe { std::mem::transmute(*table.add(4)) };
            data = unsafe { pointer(object) };
            length = unsafe { size(object) };
        }
        record(
            Severity::Info,
            "root-provenance",
            format!(
                "desc={desc:p} flags={flags:#x}->{:#x} blob={data:p} length={length} hr={hr:#010x} host_base={base:#x} stack={:x?} original=[{}]",
                flags & WINDOWS_ROOT_FLAGS,
                &frames[..count],
                provenance.as_deref().unwrap_or("unreadable")
            ),
        );
    }
    if hr < 0 {
        record(
            Severity::Warning,
            "graphics",
            format!("{MODULE}!{SYMBOL} returned {hr:#010x}"),
        );
    }
    hr
}

/// CPU-side journal for XMem and DirectStorage changes that a future native
/// D3D12 resource/queue layer must consume. It deliberately does not claim
/// residency, upload completion, cache coherence or fence completion.
pub mod memory_observer {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

    const EVENT_CAPACITY: usize = 4096;
    const DIRTY_RANGE_CAPACITY: usize = 4096;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EventKind {
        Allocation,
        SectionCreated,
        SectionDestroyed,
        ViewMapped,
        ViewUnmapping,
        ViewSplit,
        RemappingBegin,
        RemappingRange,
        RemappingEnd,
        Remapped,
        WriteBegin,
        WriteEnd,
        KernelWritePrepared,
        WriteCompleted,
        SoftMakeReal,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Event {
        pub sequence: u64,
        pub kind: EventKind,
        pub address: usize,
        pub size: usize,
        pub object: usize,
        pub offset: u64,
        pub flags: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct EventBatch {
        pub events: Vec<Event>,
        pub dropped_events: u64,
        pub requires_resync: bool,
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Snapshot {
        pub events_pending: usize,
        pub events_dropped: u64,
        pub last_sequence: u64,
        pub active_writes: usize,
        pub active_remappings: usize,
        pub mapping_generation: u64,
        pub dirty_ranges: usize,
        pub dirty_bytes: u64,
        pub requires_resync: bool,
    }

    #[derive(Default)]
    struct State {
        next_sequence: u64,
        next_token: u64,
        events_dropped: u64,
        events: VecDeque<Event>,
        active_writes: usize,
        active_remappings: usize,
        mapping_generation: u64,
        dirty_ranges: BTreeMap<usize, usize>,
        requires_resync: bool,
        stable_scans: usize,
    }

    fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(State::default()))
    }

    fn lock_state() -> MutexGuard<'static, State> {
        state().lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Signalled whenever a write, remapping or stable scan ends.
    fn changed() -> &'static Condvar {
        static CHANGED: Condvar = Condvar::new();
        &CHANGED
    }

    fn wait_while(
        state: MutexGuard<'static, State>,
        busy: impl FnMut(&mut State) -> bool,
    ) -> MutexGuard<'static, State> {
        changed()
            .wait_while(state, busy)
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Excludes writes and remappings while held, so CPU memory read during
    /// a GPU submission is the same memory the title published.
    pub struct StableScan(());

    impl Drop for StableScan {
        fn drop(&mut self) {
            let mut state = lock_state();
            state.stable_scans = state.stable_scans.saturating_sub(1);
            drop(state);
            changed().notify_all();
        }
    }

    /// Waits for in-flight writes and remappings, then blocks new ones until dropped.
    /// The caller must not hold a write or remapping guard itself.
    pub fn begin_stable_scan() -> StableScan {
        let mut state = wait_while(lock_state(), |s| {
            s.active_writes != 0 || s.active_remappings != 0
        });
        state.stable_scans = state.stable_scans.saturating_add(1);
        StableScan(())
    }

    fn push_locked(
        state: &mut State,
        kind: EventKind,
        address: usize,
        size: usize,
        object: usize,
        offset: u64,
        flags: u32,
    ) {
        state.next_sequence = state.next_sequence.wrapping_add(1).max(1);
        if state.events.len() == EVENT_CAPACITY {
            state.events.pop_front();
            state.events_dropped = state.events_dropped.saturating_add(1);
            state.requires_resync = true;
        }
        state.events.push_back(Event {
            sequence: state.next_sequence,
            kind,
            address,
            size,
            object,
            offset,
            flags,
        });
    }

    fn record(
        kind: EventKind,
        address: usize,
        size: usize,
        object: usize,
        offset: u64,
        flags: u32,
    ) {
        push_locked(
            &mut lock_state(),
            kind,
            address,
            size,
            object,
            offset,
            flags,
        );
    }

    fn add_dirty_range(state: &mut State, address: usize, size: usize) {
        if size == 0 {
            return;
        }
        let Some(mut end) = address.checked_add(size) else {
            state.requires_resync = true;
            return;
        };
        let mut start = address;
        let overlaps: Vec<usize> = state
            .dirty_ranges
            .iter()
            .filter_map(|(&existing_start, &existing_end)| {
                (existing_end >= start && existing_start <= end).then_some(existing_start)
            })
            .collect();
        for existing_start in overlaps {
            if let Some(existing_end) = state.dirty_ranges.remove(&existing_start) {
                start = start.min(existing_start);
                end = end.max(existing_end);
            }
        }
        state.dirty_ranges.insert(start, end);
        if state.dirty_ranges.len() > DIRTY_RANGE_CAPACITY {
            state.dirty_ranges.clear();
            state.requires_resync = true;
        }
    }

    pub struct WriteGuard {
        token: u64,
        address: usize,
        size: usize,
        object: usize,
        flags: u32,
    }

    impl Drop for WriteGuard {
        fn drop(&mut self) {
            let mut state = lock_state();
            state.active_writes = state.active_writes.saturating_sub(1);
            push_locked(
                &mut state,
                EventKind::WriteEnd,
                self.address,
                self.size,
                self.token as usize,
                self.object as u64,
                self.flags,
            );
            drop(state);
            changed().notify_all();
        }
    }

    pub fn begin_write(address: usize, size: usize, object: usize, flags: u32) -> WriteGuard {
        let mut state = wait_while(lock_state(), |s| s.stable_scans != 0);
        state.next_token = state.next_token.wrapping_add(1).max(1);
        let token = state.next_token;
        state.active_writes = state.active_writes.saturating_add(1);
        push_locked(
            &mut state,
            EventKind::WriteBegin,
            address,
            size,
            token as usize,
            object as u64,
            flags,
        );
        WriteGuard {
            token,
            address,
            size,
            object,
            flags,
        }
    }

    pub struct RemappingGuard {
        token: u64,
    }

    impl Drop for RemappingGuard {
        fn drop(&mut self) {
            let mut state = lock_state();
            state.active_remappings = state.active_remappings.saturating_sub(1);
            state.mapping_generation = state.mapping_generation.saturating_add(1);
            let generation = state.mapping_generation;
            push_locked(
                &mut state,
                EventKind::RemappingEnd,
                0,
                0,
                self.token as usize,
                generation,
                0,
            );
            drop(state);
            changed().notify_all();
        }
    }

    pub fn begin_remapping() -> RemappingGuard {
        let mut state = wait_while(lock_state(), |s| s.stable_scans != 0);
        state.next_token = state.next_token.wrapping_add(1).max(1);
        let token = state.next_token;
        state.active_remappings = state.active_remappings.saturating_add(1);
        let generation = state.mapping_generation;
        push_locked(
            &mut state,
            EventKind::RemappingBegin,
            0,
            0,
            token as usize,
            generation,
            0,
        );
        RemappingGuard { token }
    }

    pub fn record_allocation(address: usize, size: usize) {
        record(EventKind::Allocation, address, size, 0, 0, 0);
    }

    pub fn record_memory_section(handle: usize, size: usize, on_wine: bool) {
        record(
            EventKind::SectionCreated,
            0,
            size,
            handle,
            0,
            u32::from(on_wine),
        );
    }

    pub fn record_memory_section_gone(handle: usize) {
        record(EventKind::SectionDestroyed, 0, 0, handle, 0, 0);
    }

    pub fn record_memory_view(address: usize, size: usize, section: usize, offset: u64) {
        let mut state = lock_state();
        state.mapping_generation = state.mapping_generation.saturating_add(1);
        push_locked(
            &mut state,
            EventKind::ViewMapped,
            address,
            size,
            section,
            offset,
            0,
        );
    }

    pub fn record_memory_unmapping(address: usize, size: usize) {
        let mut state = lock_state();
        state.mapping_generation = state.mapping_generation.saturating_add(1);
        let generation = state.mapping_generation;
        push_locked(
            &mut state,
            EventKind::ViewUnmapping,
            address,
            size,
            0,
            generation,
            0,
        );
    }

    pub fn record_memory_splitting(address: usize, size: usize) {
        let mut state = lock_state();
        state.mapping_generation = state.mapping_generation.saturating_add(1);
        let generation = state.mapping_generation;
        push_locked(
            &mut state,
            EventKind::ViewSplit,
            address,
            size,
            0,
            generation,
            0,
        );
    }

    pub fn record_remapping_range(address: usize, size: usize) {
        record(EventKind::RemappingRange, address, size, 0, 0, 0);
    }

    pub fn record_memory_remapped(address: usize, size: usize) {
        let mut state = lock_state();
        state.mapping_generation = state.mapping_generation.saturating_add(1);
        let generation = state.mapping_generation;
        push_locked(
            &mut state,
            EventKind::Remapped,
            address,
            size,
            0,
            generation,
            0,
        );
    }

    pub fn record_kernel_write_prepared(address: usize, size: usize) {
        let mut state = lock_state();
        add_dirty_range(&mut state, address, size);
        push_locked(
            &mut state,
            EventKind::KernelWritePrepared,
            address,
            size,
            0,
            0,
            0,
        );
        drop(state);
        super::texture_map::note_written(address, size);
    }

    pub fn record_write_completed(address: usize, size: usize, flags: u32) {
        let mut state = lock_state();
        add_dirty_range(&mut state, address, size);
        push_locked(
            &mut state,
            EventKind::WriteCompleted,
            address,
            size,
            0,
            0,
            flags,
        );
        drop(state);
        super::texture_map::note_written(address, size);
    }

    pub fn record_soft_make_real(address: usize, size: usize, source: usize) {
        record(EventKind::SoftMakeReal, address, size, source, 0, 0);
    }

    pub fn snapshot() -> Snapshot {
        let state = lock_state();
        let dirty_bytes = state.dirty_ranges.iter().fold(0u64, |sum, (&start, &end)| {
            sum.saturating_add(end.saturating_sub(start) as u64)
        });
        Snapshot {
            events_pending: state.events.len(),
            events_dropped: state.events_dropped,
            last_sequence: state.next_sequence,
            active_writes: state.active_writes,
            active_remappings: state.active_remappings,
            mapping_generation: state.mapping_generation,
            dirty_ranges: state.dirty_ranges.len(),
            dirty_bytes,
            requires_resync: state.requires_resync,
        }
    }

    /// Drains the diagnostic journal. Dirty ranges remain pending because no
    /// D3D12 upload/fence consumer exists yet.
    pub fn take_events() -> EventBatch {
        let mut state = lock_state();
        EventBatch {
            events: state.events.drain(..).collect(),
            dropped_events: state.events_dropped,
            requires_resync: state.requires_resync,
        }
    }

    #[cfg(test)]
    fn reset_for_tests() {
        *lock_state() = State::default();
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        static TEST_LOCK: Mutex<()> = Mutex::new(());

        #[test]
        fn write_and_remap_guards_balance_and_advance_generation() {
            let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            reset_for_tests();
            let remapping = begin_remapping();
            let writing = begin_write(0x1000, 0x2000, 0, 0);
            let active = snapshot();
            assert_eq!(active.active_remappings, 1);
            assert_eq!(active.active_writes, 1);
            drop(writing);
            drop(remapping);
            let complete = snapshot();
            assert_eq!(complete.active_remappings, 0);
            assert_eq!(complete.active_writes, 0);
            assert_eq!(complete.mapping_generation, 1);
        }

        #[test]
        fn stable_scan_excludes_remapping_both_ways() {
            use std::sync::mpsc::channel;
            use std::time::Duration;
            let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            reset_for_tests();
            let remapping = begin_remapping();
            let (sender, scanned) = channel();
            let scanner = std::thread::spawn(move || {
                let scan = begin_stable_scan();
                sender.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                drop(scan);
            });
            assert!(scanned.recv_timeout(Duration::from_millis(50)).is_err());
            drop(remapping);
            scanned.recv_timeout(Duration::from_secs(5)).unwrap();
            let next = begin_remapping();
            assert_eq!(lock_state().stable_scans, 0);
            drop(next);
            scanner.join().unwrap();
        }

        #[test]
        fn completed_writes_coalesce_adjacent_dirty_ranges() {
            let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            reset_for_tests();
            record_write_completed(0x1000, 0x1000, 1);
            record_write_completed(0x2000, 0x1000, 1);
            let current = snapshot();
            assert_eq!(current.dirty_ranges, 1);
            assert_eq!(current.dirty_bytes, 0x2000);
        }

        #[test]
        fn kernel_write_preparation_marks_the_destination_dirty() {
            let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            reset_for_tests();
            record_kernel_write_prepared(0x4000, 0x1000);
            let current = snapshot();
            assert_eq!(current.dirty_ranges, 1);
            assert_eq!(current.dirty_bytes, 0x1000);
        }

        #[test]
        fn journal_overflow_requires_a_full_resync() {
            let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            reset_for_tests();
            for index in 0..=EVENT_CAPACITY {
                record_allocation(index * 0x1000, 0x1000);
            }
            let current = snapshot();
            assert_eq!(current.events_pending, EVENT_CAPACITY);
            assert_eq!(current.events_dropped, 1);
            assert!(current.requires_resync);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fence::NativeFence;
    use super::queue::{XboxQueueDesc, create_native_queue_x};
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn root_capture_preserves_original_registers() {
        let ranges = [0u32, 1, 260, 1, 0, 0, 1, 1, 51, 1, 0, 1];
        let mut param = [0u8; 32];
        param[8..12].copy_from_slice(&2u32.to_le_bytes());
        param[16..24].copy_from_slice(&(ranges.as_ptr() as usize).to_le_bytes());
        let mut desc = [0u8; VERSIONED_DESC_BYTES];
        desc[..4].copy_from_slice(&2u32.to_le_bytes());
        desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&(param.as_ptr() as usize).to_le_bytes());
        let details = root_capture_ranges(&desc).unwrap();
        assert!(details.contains("type=0:count=1:reg=260:space=1"));
        assert!(details.contains("type=1:count=1:reg=51:space=1"));
        desc[16..24].fill(0);
        assert!(root_capture_ranges(&desc).is_none());
    }

    #[test]
    fn candidate_device_iid_matches_windows_sdk_id3d12device11() {
        assert_eq!(IID_ID3D12_DEVICE11.data1, 0x5405_c344);
        assert_eq!(IID_ID3D12_DEVICE11.data2, 0xd457);
        assert_eq!(IID_ID3D12_DEVICE11.data3, 0x444e);
        assert_eq!(
            IID_ID3D12_DEVICE11.data4,
            [0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39]
        );
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter and driver"]
    fn host_d3d12_creates_candidate_startup_queues() {
        let mut device = null_mut();
        let hr = unsafe { create_native_device11(null_mut(), &mut device) };
        assert!(hr >= 0, "D3D12CreateDevice failed: {hr:#010x}");
        assert!(!device.is_null());

        let mut queues = [null_mut(); 4];
        let routes = [(1, 0), (2, 0), (3, 0), (0, 1)];
        for (queue, (engine_or_pipe, index)) in queues.iter_mut().zip(routes) {
            let desc = XboxQueueDesc {
                kind: 2,
                flags: 0,
                engine_or_pipe,
                queue: index,
            };
            // SAFETY: device owns a live Windows COM reference and queue is writable.
            let hr = unsafe { create_native_queue_x(device, desc, queue) };
            assert!(
                hr >= 0,
                "CreateCommandQueue failed for {desc:?}: {hr:#010x}"
            );
            assert!(!queue.is_null());
        }
        for (index, queue) in queues.iter().enumerate() {
            assert!(!queues[..index].contains(queue));
        }

        let mut rejected = queues[0];
        let unsupported = XboxQueueDesc {
            kind: 2,
            flags: 0,
            engine_or_pipe: 1,
            queue: 1,
        };
        // SAFETY: device is live and rejected is a separate writable output slot.
        let hr = unsafe { create_native_queue_x(device, unsupported, &mut rejected) };
        assert_eq!(hr, E_NOTIMPL);
        assert!(rejected.is_null());

        // SAFETY: the device and both command queues are live Windows interfaces.
        let (ready, done, completed_before_signal) = unsafe {
            let ready = NativeFence::create(device, 0, 1).expect("startup fence");
            let done = NativeFence::create(device, 0, 1).expect("completion fence");
            assert_eq!(ready.completed_value(), 0);
            assert_eq!(done.completed_value(), 0);
            assert_eq!(ready.wait_on(queues[1], 1), 0);
            assert_eq!(done.signal_on(queues[1], 1), 0);
            let completed_before_signal = done.completed_value();
            assert_eq!(ready.signal_on(queues[0], 1), 0);
            (ready, done, completed_before_signal)
        };
        assert_eq!(completed_before_signal, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while done.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(ready.completed_value(), 1);
        assert_eq!(done.completed_value(), 1);
        drop((ready, done));

        for interface in queues.into_iter().chain([device]) {
            // SAFETY: each pointer owns a COM interface reference; slot 2 is Release.
            unsafe {
                let vtable = interface.cast::<*const *const c_void>().read();
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtable.add(2));
                release(interface);
            }
        }
    }
}
