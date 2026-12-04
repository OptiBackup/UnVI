//! Console graphics command list methods mapped onto the native list.
//!
//! The title's lists have the newer console layout: the
//! Windows base list up to `EndEvent` (58), then two console methods, so
//! every Windows slot from `ExecuteIndirect` on is two later, followed by
//! console methods.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use unvi_diagnostics::{Severity, record};

use super::xbox_abi::LIST_VTABLE;

/// Windows `ID3D12GraphicsCommandList` slots up to `EndEvent`, shared with
/// the console layout.
pub(super) const SHARED_LIST_SLOTS: usize = 59;

const NATIVE_RESET: usize = 10;
const NATIVE_DRAW_INSTANCED: usize = 12;
const NATIVE_DRAW_INDEXED_INSTANCED: usize = 13;
const NATIVE_DISPATCH: usize = 14;
const NATIVE_SET_TOPOLOGY: usize = 20;
const NATIVE_SET_PIPELINE_STATE: usize = 25;
const NATIVE_COPY_TEXTURE_REGION: usize = 16;
const NATIVE_COPY_RESOURCE: usize = 17;
const NATIVE_RESOURCE_BARRIER: usize = 26;
const NATIVE_EXECUTE_INDIRECT: usize = 59;
/// `ID3D12GraphicsCommandList1::OMSetDepthBounds`.
const NATIVE_SET_DEPTH_BOUNDS: usize = 62;
/// `ID3D12GraphicsCommandList6::DispatchMesh`.
const NATIVE_DISPATCH_MESH: usize = 79;

const SLOT_EXECUTE_INDIRECT: usize = 61;
const SLOT_SET_DEPTH_BOUNDS: usize = 70;
const SLOT_PIXEL_SHADER_DEPTH_ORDER: usize = 75;
const SLOT_COPY_TEXTURE_REGION_X: usize = 85;
const SLOT_COPY_RESOURCE_X: usize = 86;
const SLOT_DRIVER_HINT_X: usize = 101;
const SLOT_SHADING_RATE: usize = 126;
const SLOT_DISPATCH_MESH: usize = 129;
const SLOT_RESET_X: usize = 139;
const SLOT_STATE_FLUSH_HINT: usize = 142;
const SLOT_BARRIER_GROUPS: usize = 146;

/// `D3D12_RESOURCE_BARRIER_TYPE_UAV`.
const BARRIER_UAV: u64 = 2;

type Reset = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;
type CopyTextureRegion = unsafe extern "system" fn(
    *mut c_void,
    *const c_void,
    u32,
    u32,
    u32,
    *const c_void,
    *const c_void,
);
type CopyResource = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void);
type ResourceBarrier = unsafe extern "system" fn(*mut c_void, u32, *const [u64; 4]);
type ExecuteIndirect =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut c_void, u64, *mut c_void, u64);
type SetDepthBounds = unsafe extern "system" fn(*mut c_void, f32, f32);
type DispatchMesh = unsafe extern "system" fn(*mut c_void, u32, u32, u32);

/// The native method in `slot` of the list behind `this`.
///
/// # Safety
/// `F` must be the method's signature.
/// Lists whose current pipeline was never created: a pass whose console shaders
/// have no native replacement yet. Its draws and dispatches are skipped rather
/// than run with whatever pipeline the list held before.
static WITHOUT_PIPELINE: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

const RECTANGLE_TAG: super::Guid = super::Guid {
    data1: 0x35b28d17,
    data2: 0xf1d7,
    data3: 0x4a89,
    data4: [0xa6, 0x19, 0xd2, 0x74, 0x60, 0x71, 0x93, 0x08],
};

/// Mark only successfully adapted PSOs, using the object's own lifetime.
///
/// # Safety
/// pipeline is a live native ID3D12PipelineState.
pub unsafe fn mark_rectangle_pipeline(pipeline: *mut c_void) -> i32 {
    type Set = unsafe extern "system" fn(*mut c_void, *const super::Guid, u32, *const u32) -> i32;
    let table = unsafe { *pipeline.cast::<*const usize>() };
    let set: Set = unsafe { std::mem::transmute(*table.add(4)) };
    unsafe { set(pipeline, &RECTANGLE_TAG, 4, &1) }
}

pub(super) unsafe fn is_rectangle_pipeline(pipeline: *mut c_void) -> bool {
    if pipeline.is_null() {
        return false;
    }
    type Get =
        unsafe extern "system" fn(*mut c_void, *const super::Guid, *mut u32, *mut u32) -> i32;
    let table = unsafe { *pipeline.cast::<*const usize>() };
    let get: Get = unsafe { std::mem::transmute(*table.add(3)) };
    let (mut size, mut value) = (4, 0);
    unsafe { get(pipeline, &RECTANGLE_TAG, &mut size, &mut value) >= 0 && size == 4 && value == 1 }
}

#[derive(Default)]
struct TopologyState {
    original: Option<u32>,
    applied: Option<u32>,
    rectangle: bool,
    pipeline: Option<usize>,
}

impl TopologyState {
    fn desired(&self) -> Option<u32> {
        self.original.map(|topology| {
            if topology == 17 && self.rectangle {
                4
            } else {
                topology
            }
        })
    }
}

static TOPOLOGIES: Mutex<BTreeMap<usize, TopologyState>> = Mutex::new(BTreeMap::new());

/// Last pipeline recorded by the native list shims (not a GPU completion proof).
pub fn recorded_pipeline(list: usize) -> Option<usize> {
    TOPOLOGIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&list)
        .and_then(|state| state.pipeline)
}

unsafe fn apply_topology(this: *mut c_void, before_draw: bool) {
    let mut lists = TOPOLOGIES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = lists.get_mut(&(this as usize)) else {
        return;
    };
    let Some(desired) = state.desired() else {
        return;
    };
    if desired == 17 && !before_draw {
        // IA may be set before the matching PSO. Defer the console-only value.
        return;
    }
    if state.applied == Some(desired) {
        static REUSED: AtomicU64 = AtomicU64::new(0);
        if before_draw
            && state.rectangle
            && state.original == Some(17)
            && REUSED.fetch_add(1, Ordering::Relaxed) < 64
        {
            record(
                Severity::Info,
                "native-rectangle",
                format!("IA draw list={this:p} original=17 native=4 rectangle=true reused=true"),
            );
        }
        return;
    }
    state.applied = Some(desired);
    let original = state.original;
    let rectangle = state.rectangle;
    drop(lists);
    let set: unsafe extern "system" fn(*mut c_void, u32) =
        unsafe { native(this, NATIVE_SET_TOPOLOGY) };
    unsafe { set(this, desired) };
    if rectangle || original == Some(17) {
        record(
            Severity::Info,
            "native-rectangle",
            format!(
                "IA list={this:p} original={original:?} native={desired} rectangle={rectangle}"
            ),
        );
    }
}

/// Record the title's IA selection even when the runtime restored its vtable.
///
/// # Safety
/// this must be a live title command list.
pub unsafe extern "system" fn set_topology(this: *mut c_void, topology: u32) {
    unsafe { super::xbox_abi::ensure_list_shims(this) };
    static REPORTS: AtomicU64 = AtomicU64::new(0);
    if REPORTS.fetch_add(1, Ordering::Relaxed) < 64 {
        record(
            Severity::Info,
            "native-rectangle",
            format!("IA requested list={this:p} topology={topology}"),
        );
    }
    TOPOLOGIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(this as usize)
        .or_default()
        .original = Some(topology);
    unsafe { apply_topology(this, false) };
}

/// Executed and skipped work, reported every `REPORT_EVERY` calls.
static RAN: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
const REPORT_EVERY: u64 = 5_000;

fn without_pipeline(list: *mut c_void) -> bool {
    let lists = WITHOUT_PIPELINE.lock().unwrap_or_else(|e| e.into_inner());
    let skip = !lists.is_empty() && lists.contains(&(list as usize));
    drop(lists);
    let (counter, other) = if skip {
        (&SKIPPED, &RAN)
    } else {
        (&RAN, &SKIPPED)
    };
    let mine = counter.fetch_add(1, Ordering::Relaxed) + 1;
    let theirs = other.load(Ordering::Relaxed);
    if (mine + theirs).is_multiple_of(REPORT_EVERY) {
        let (ran, skipped) = if skip { (theirs, mine) } else { (mine, theirs) };
        record(
            Severity::Info,
            "native-pipelines",
            format!("draws and dispatches: {ran} ran, {skipped} skipped for pipelines not created"),
        );
    }
    skip
}

fn forget_pipeline_state(list: usize) {
    WITHOUT_PIPELINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&list);
    TOPOLOGIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&list);
}

/// Diagnostic: pipelines whose draws are logged, and the lists currently using one.
static WATCHED: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
static WATCHED_LISTS: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

/// Logs the draws made with `pipeline` (diagnostic).
pub fn watch_pipeline(pipeline: *mut c_void) {
    WATCHED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pipeline as usize);
}

fn report_watched(list: *mut c_void, what: String) {
    static REPORTS: AtomicU64 = AtomicU64::new(0);
    let watched = WATCHED_LISTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(list as usize));
    if watched && REPORTS.fetch_add(1, Ordering::Relaxed) < 64 {
        record(
            Severity::Warning,
            "watched-draw",
            format!("list={list:p} {what}"),
        );
    }
}

unsafe extern "system" fn set_pipeline_state(this: *mut c_void, pipeline: *mut c_void) {
    let rectangle = unsafe { is_rectangle_pipeline(pipeline) };
    {
        let mut lists = TOPOLOGIES.lock().unwrap_or_else(|e| e.into_inner());
        let state = lists.entry(this as usize).or_default();
        state.rectangle = rectangle;
        state.pipeline = Some(pipeline as usize);
    }
    {
        let watched = WATCHED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(pipeline as usize));
        let mut lists = WATCHED_LISTS.lock().unwrap_or_else(|e| e.into_inner());
        if watched {
            lists.insert(this as usize);
        } else {
            lists.remove(&(this as usize));
        }
    }
    let mut lists = WITHOUT_PIPELINE.lock().unwrap_or_else(|e| e.into_inner());
    if pipeline.is_null() {
        lists.insert(this as usize);
        return;
    }
    lists.remove(&(this as usize));
    drop(lists);
    let set: unsafe extern "system" fn(*mut c_void, *mut c_void) =
        unsafe { native(this, NATIVE_SET_PIPELINE_STATE) };
    unsafe { set(this, pipeline) };
    unsafe { apply_topology(this, false) };
}

unsafe extern "system" fn draw_instanced(
    this: *mut c_void,
    vertices: u32,
    instances: u32,
    first: u32,
    first_instance: u32,
) {
    if without_pipeline(this) {
        return;
    }
    unsafe { apply_topology(this, true) };
    report_watched(
        this,
        format!("DrawInstanced vertices={vertices} instances={instances} first={first}"),
    );
    let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
        unsafe { native(this, NATIVE_DRAW_INSTANCED) };
    unsafe { draw(this, vertices, instances, first, first_instance) };
}

unsafe extern "system" fn draw_indexed_instanced(
    this: *mut c_void,
    indices: u32,
    instances: u32,
    first: u32,
    base: i32,
    first_instance: u32,
) {
    if without_pipeline(this) {
        return;
    }
    unsafe { apply_topology(this, true) };
    report_watched(
        this,
        format!(
            "DrawIndexedInstanced indices={indices} instances={instances} first={first} base={base}"
        ),
    );
    let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, i32, u32) =
        unsafe { native(this, NATIVE_DRAW_INDEXED_INSTANCED) };
    unsafe { draw(this, indices, instances, first, base, first_instance) };
}

unsafe extern "system" fn dispatch(this: *mut c_void, x: u32, y: u32, z: u32) {
    if without_pipeline(this) {
        return;
    }
    let dispatch: unsafe extern "system" fn(*mut c_void, u32, u32, u32) =
        unsafe { native(this, NATIVE_DISPATCH) };
    unsafe { dispatch(this, x, y, z) };
}

unsafe fn native<F: Copy>(this: *mut c_void, slot: usize) -> F {
    let method = LIST_VTABLE.native_slot(this, slot);
    // SAFETY: forwarded from the caller; `F` is a function pointer.
    unsafe { std::mem::transmute_copy(&method) }
}

unsafe extern "system" fn execute_indirect(
    this: *mut c_void,
    signature: *mut c_void,
    max: u32,
    arguments: *mut c_void,
    offset: u64,
    count: *mut c_void,
    count_offset: u64,
) {
    // Diagnostic: how much work arrives as indirect draws and dispatches.
    static INDIRECT: AtomicU64 = AtomicU64::new(0);
    let calls = INDIRECT.fetch_add(1, Ordering::Relaxed) + 1;
    if calls.is_power_of_two() {
        record(
            Severity::Info,
            "native-indirect",
            format!(
                "ExecuteIndirect call {calls}: list={this:p} max={max} pipeline_missing={}",
                without_pipeline(this)
            ),
        );
    }
    // SAFETY: the Windows signature of ExecuteIndirect.
    let execute: ExecuteIndirect = unsafe { native(this, NATIVE_EXECUTE_INDIRECT) };
    // SAFETY: the title's arguments, in the Windows order.
    unsafe { execute(this, signature, max, arguments, offset, count, count_offset) };
}

unsafe extern "system" fn set_depth_bounds(this: *mut c_void, min: f32, max: f32) {
    // SAFETY: the Windows signature of OMSetDepthBounds.
    let set: SetDepthBounds = unsafe { native(this, NATIVE_SET_DEPTH_BOUNDS) };
    // SAFETY: plain values.
    unsafe { set(this, min, max) };
}

/// `CopyTextureRegion` with console flags, which the native copy has no use for.
unsafe extern "system" fn copy_texture_region_x(
    this: *mut c_void,
    dst: *const c_void,
    x: u32,
    y: u32,
    z: u32,
    src: *const c_void,
    source_box: *const c_void,
    _flags: u32,
) {
    // SAFETY: the Windows signature of CopyTextureRegion.
    let copy: CopyTextureRegion = unsafe { native(this, NATIVE_COPY_TEXTURE_REGION) };
    // SAFETY: the title's copy locations have the Windows layout.
    unsafe { copy(this, dst, x, y, z, src, source_box) };
}

unsafe extern "system" fn copy_resource_x(
    this: *mut c_void,
    dst: *mut c_void,
    src: *mut c_void,
    _flags: u32,
) {
    // SAFETY: the Windows signature of CopyResource.
    let copy: CopyResource = unsafe { native(this, NATIVE_COPY_RESOURCE) };
    // SAFETY: native resources behind the title's handles.
    unsafe { copy(this, dst, src) };
}

/// No hints for the native driver.
unsafe extern "system" fn driver_hint_x(_this: *mut c_void, _feature: u64, _value: u64) -> u64 {
    0
}

/// Console-only state with no Windows counterpart.
unsafe extern "system" fn ignored_state() {}

unsafe extern "system" fn dispatch_mesh(this: *mut c_void, x: u32, y: u32, z: u32) {
    // SAFETY: the Windows signature of DispatchMesh.
    let dispatch: DispatchMesh = unsafe { native(this, NATIVE_DISPATCH_MESH) };
    // SAFETY: plain values.
    unsafe { dispatch(this, x, y, z) };
}

/// `Reset(allocator, pipeline, flags)`; the flags only tune console
/// command memory.
unsafe extern "system" fn reset_x(
    this: *mut c_void,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    _flags: u32,
) -> i32 {
    unsafe { reset_native(this, allocator, pipeline) }
}

unsafe extern "system" fn reset_native(
    this: *mut c_void,
    allocator: *mut c_void,
    pipeline: *mut c_void,
) -> i32 {
    // SAFETY: the Windows signature of Reset.
    let reset: Reset = unsafe { native(this, NATIVE_RESET) };
    // SAFETY: native allocator and pipeline behind the title's handles.
    let hr = unsafe { reset(this, allocator, pipeline) };
    if hr >= 0 {
        super::native_startup_gate::discard_list(this as usize);
        super::native_timestamps::discard_list(this as usize);
        super::native_clear_data::discard_list(this as usize);
        super::native_rt_capture::discard_list(this as usize);
        super::xbox_descriptors::discard_list(this as usize);
        forget_pipeline_state(this as usize);
        let mut lists = TOPOLOGIES.lock().unwrap_or_else(|e| e.into_inner());
        let state = lists.entry(this as usize).or_default();
        state.rectangle = unsafe { is_rectangle_pipeline(pipeline) };
        state.pipeline = Some(pipeline as usize);
    }
    hr
}

unsafe extern "system" fn release_list(this: *mut c_void) -> u32 {
    let release: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { native(this, 2) };
    let remaining = unsafe { release(this) };
    if remaining == 0 {
        forget_pipeline_state(this as usize);
        super::native_startup_gate::discard_list(this as usize);
        super::native_timestamps::discard_list(this as usize);
        super::native_clear_data::discard_list(this as usize);
        super::native_rt_capture::discard_list(this as usize);
        super::xbox_descriptors::discard_list(this as usize);
    }
    remaining
}

/// The observed layout-6 target uses COMMON for read promotion and shadow uploads.
/// Explicit RTV transitions return to COMMON before the next independent access.
pub(super) fn legacy_transition(resource: usize, before: u32, after: u32) -> [u64; 4] {
    [
        0,
        resource as u64,
        u64::from(u32::MAX) | (u64::from(before) << 32),
        u64::from(after),
    ]
}

fn observed_texture_transition(words: &[u32; 16]) -> Option<(u32, u32)> {
    if words[8] != u32::MAX || words[9..].iter().any(|&word| word != 0) {
        return None;
    }
    match words[..6] {
        [0x1000, 0x40, 0x80, 8, 6, 2] => Some((0, 4)),
        [0x40, 0x1000, 8, 0x80, 2, 6] => Some((4, 0)),
        _ => None,
    }
}

fn observed_discard_transition(words: &[u32; 16], layout: u32) -> bool {
    layout == u32::MAX
        && words[..6] == [0, 0x40, 0x80000000, 8, u32::MAX, 2]
        && words[8..] == [u32::MAX, 0, 0, 0, 0, 0, 1, 0]
}

/// shortcut: retain the original global UAV fallback for unverified barrier contracts.
pub(super) unsafe extern "system" fn barrier_groups(
    this: *mut c_void,
    count: u32,
    groups: *const c_void,
) {
    if count == 0 {
        return;
    }
    static REPORTS: AtomicU64 = AtomicU64::new(0);
    let report = REPORTS.fetch_add(1, Ordering::Relaxed) < 256;
    if report {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn ReadProcessMemory(
                process: *mut c_void,
                address: *const c_void,
                out: *mut c_void,
                size: usize,
                copied: *mut usize,
            ) -> i32;
            fn RtlCaptureStackBackTrace(
                skip: u32,
                count: u32,
                frames: *mut *mut c_void,
                hash: *mut u32,
            ) -> u16;
        }
        let mut header = [0u8; 16];
        let mut copied = 0;
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                groups,
                header.as_mut_ptr().cast(),
                header.len(),
                &mut copied,
            )
        } != 0;
        if ok && copied == header.len() {
            let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
            let records = u32::from_le_bytes(header[4..8].try_into().unwrap());
            let address = usize::from_le_bytes(header[8..].try_into().unwrap());
            if kind == 1 {
                // The title producer at 0x97f0 emits 64-byte texture records.
                // shortcut: capture the first eight; layout enum mapping is not established.
                for index in 0..records.min(8) as usize {
                    let Some(pointer) = address.checked_add(index * 64) else {
                        break;
                    };
                    let mut payload = [0u8; 64];
                    let mut read = 0;
                    if unsafe {
                        ReadProcessMemory(
                            GetCurrentProcess(),
                            pointer as *const c_void,
                            payload.as_mut_ptr().cast(),
                            payload.len(),
                            &mut read,
                        )
                    } != 0
                        && read == payload.len()
                    {
                        let words: Vec<u32> = payload
                            .chunks_exact(4)
                            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
                            .collect();
                        let resource = u64::from_le_bytes(payload[24..32].try_into().unwrap());
                        record(
                            Severity::Info,
                            "native-barrier-payload",
                            format!("list={this:p} resource={resource:#x} words={words:x?}"),
                        );
                    }
                }
            }
        }
        let mut frames = [std::ptr::null_mut(); 8];
        let captured =
            unsafe { RtlCaptureStackBackTrace(0, 8, frames.as_mut_ptr(), std::ptr::null_mut()) };
        record(
            Severity::Info,
            "native-barrier-contract",
            format!(
                "list={this:p} count={count} groups={groups:p} header={:02x?} stack={:x?}",
                if ok && copied == header.len() {
                    Some(header)
                } else {
                    None
                },
                &frames[..captured as usize],
            ),
        );
    }
    // SAFETY: the Windows signature of ResourceBarrier.
    let barrier: ResourceBarrier = unsafe { native(this, NATIVE_RESOURCE_BARRIER) };
    let uav = [BARRIER_UAV, 0, 0, 0];
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn ReadProcessMemory(
            process: *mut c_void,
            address: *const c_void,
            out: *mut c_void,
            size: usize,
            copied: *mut usize,
        ) -> i32;
    }
    fn read<const N: usize>(address: usize) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        let mut copied = 0;
        let ok = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address as *const c_void,
                bytes.as_mut_ptr().cast(),
                N,
                &mut copied,
            )
        };
        (ok != 0 && copied == N).then_some(bytes)
    }
    static TARGET_REPORTS: AtomicU64 = AtomicU64::new(0);
    static SECOND_REPORTS: AtomicU64 = AtomicU64::new(0);
    let get_type: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { native(this, 8) };
    let direct = unsafe { get_type(this) } == 0;
    let mut pending_uav = false;
    if count > 4096 {
        unsafe { barrier(this, 1, &uav) };
        return;
    }
    for index in 0..count as usize {
        let Some(header) = (groups as usize)
            .checked_add(index * 16)
            .and_then(read::<16>)
        else {
            pending_uav = true;
            break;
        };
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let records = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let address = usize::from_le_bytes(header[8..].try_into().unwrap());
        if kind != 1 || records > 4096 {
            pending_uav = true;
            continue;
        }
        for i in 0..records as usize {
            let Some(payload) = address.checked_add(i * 64).and_then(read::<64>) else {
                pending_uav = true;
                break;
            };
            let words: [u32; 16] = std::array::from_fn(|n| {
                u32::from_le_bytes(payload[n * 4..n * 4 + 4].try_into().unwrap())
            });
            let resource = usize::from_le_bytes(payload[24..32].try_into().unwrap());
            let layout = super::xbox_resources::observed_render_target(resource);
            if layout == Some(u32::MAX) && SECOND_REPORTS.fetch_add(1, Ordering::Relaxed) < 64 {
                record(
                    Severity::Info,
                    "native-barrier-second-target",
                    format!(
                        "list={this:p} resource={resource:#x} direct={direct} words={words:x?}"
                    ),
                );
            }
            if direct && let Some(layout) = layout {
                let discard = observed_discard_transition(&words, layout);
                if let Some((before, after)) = if discard {
                    Some((0, 4))
                } else {
                    observed_texture_transition(&words)
                } {
                    if pending_uav {
                        unsafe { barrier(this, 1, &uav) };
                        pending_uav = false;
                    }
                    if !discard && before == 0 {
                        unsafe { super::native_rt_capture::capture(this, resource, layout, true) };
                    }
                    unsafe { barrier(this, 1, &legacy_transition(resource, before, after)) };
                    if after == 0 {
                        unsafe { super::native_rt_capture::capture(this, resource, layout, false) };
                    }
                    if discard {
                        let discard_resource: unsafe extern "system" fn(
                            *mut c_void,
                            *mut c_void,
                            *const c_void,
                        ) = unsafe { native(this, 51) };
                        unsafe {
                            discard_resource(this, resource as *mut c_void, std::ptr::null())
                        };
                        record(
                            Severity::Info,
                            "native-barrier-discard",
                            format!(
                                "list={this:p} resource={resource:#x} undefined->RTV all subresources"
                            ),
                        );
                    }
                    if TARGET_REPORTS.fetch_add(1, Ordering::Relaxed) < 64 {
                        record(
                            Severity::Info,
                            "native-barrier-transition",
                            format!(
                                "list={this:p} resource={resource:#x} native={before:#x}->{after:#x} original={}->{}",
                                words[4], words[5]
                            ),
                        );
                    }
                    continue;
                }
            }
            pending_uav = true;
        }
    }
    if pending_uav {
        unsafe { barrier(this, 1, &uav) };
    }
}

/// The console list methods mapped so far, by slot.
pub(super) fn overrides() -> [(usize, usize); 20] {
    [
        (NATIVE_DRAW_INSTANCED, draw_instanced as *const () as usize),
        (
            NATIVE_DRAW_INDEXED_INSTANCED,
            draw_indexed_instanced as *const () as usize,
        ),
        (NATIVE_DISPATCH, dispatch as *const () as usize),
        (NATIVE_SET_TOPOLOGY, set_topology as *const () as usize),
        (
            NATIVE_SET_PIPELINE_STATE,
            set_pipeline_state as *const () as usize,
        ),
        (2, release_list as *const () as usize),
        (NATIVE_RESET, reset_native as *const () as usize),
        (SLOT_EXECUTE_INDIRECT, execute_indirect as usize),
        (SLOT_SET_DEPTH_BOUNDS, set_depth_bounds as usize),
        (SLOT_PIXEL_SHADER_DEPTH_ORDER, ignored_state as usize),
        (SLOT_COPY_TEXTURE_REGION_X, copy_texture_region_x as usize),
        (SLOT_COPY_RESOURCE_X, copy_resource_x as usize),
        (SLOT_DRIVER_HINT_X, driver_hint_x as usize),
        (SLOT_SHADING_RATE, ignored_state as usize),
        (SLOT_DISPATCH_MESH, dispatch_mesh as usize),
        (SLOT_RESET_X, reset_x as usize),
        (SLOT_STATE_FLUSH_HINT, ignored_state as usize),
        (SLOT_BARRIER_GROUPS, barrier_groups as usize),
        (
            super::xbox_abi::SLOT_LIST_FLUSH_A,
            super::xbox_abi::list_flush as usize,
        ),
        (
            super::xbox_abi::SLOT_LIST_FLUSH_B,
            super::xbox_abi::list_flush as usize,
        ),
    ]
}

#[cfg(test)]
mod topology_tests {
    use super::*;

    #[test]
    fn only_tagged_rectangles_adapt_console_topology() {
        let mut state = TopologyState {
            original: Some(17),
            ..Default::default()
        };
        assert_eq!(state.desired(), Some(17));
        state.rectangle = true;
        assert_eq!(state.desired(), Some(4));
        for topology in [1, 2, 3, 4, 5, 6, 10, 13, 19, 33] {
            state.original = Some(topology);
            assert_eq!(state.desired(), Some(topology));
        }
    }

    #[test]
    fn observed_barrier_requires_exact_masks_and_all_subresources() {
        let mut words = [
            0x1000,
            0x40,
            0x80,
            8,
            6,
            2,
            1,
            0,
            u32::MAX,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        assert_eq!(observed_texture_transition(&words), Some((0, 4)));
        words[..6].copy_from_slice(&[0x40, 0x1000, 8, 0x80, 2, 6]);
        assert_eq!(observed_texture_transition(&words), Some((4, 0)));
        words[14] = 1;
        assert_eq!(observed_texture_transition(&words), None);
        words[14] = 0;
        words[8] = 0;
        assert_eq!(observed_texture_transition(&words), None);
        assert_eq!(legacy_transition(0x1234, 4, 0), [0, 0x1234, 0x4ffffffff, 0]);
    }

    #[test]
    fn discard_requires_exact_initial_layout_and_flags() {
        let mut words = [
            0,
            0x40,
            0x80000000,
            8,
            u32::MAX,
            2,
            1,
            0,
            u32::MAX,
            0,
            0,
            0,
            0,
            0,
            1,
            0,
        ];
        assert!(observed_discard_transition(&words, u32::MAX));
        assert!(!observed_discard_transition(&words, 6));
        words[14] = 0;
        assert!(!observed_discard_transition(&words, u32::MAX));
    }
}
