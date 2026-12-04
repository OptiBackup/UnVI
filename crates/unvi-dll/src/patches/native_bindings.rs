//! Native descriptor heap binding at the title's verified callsite.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};

use super::native_shaders::allocate_thunk;
use super::native_sync::call_bytes;

const HEAPS: &str = "BA 02 00 00 00 4C 8B 08 41 FF 91 00 01 00 00 48 89 F1 C5 F8 57 C0";
const CALL_OFFSET: usize = 8;
const ALLOCATOR_CALLBACK: &str =
    "48 8D 15 ? ? ? ? 49 89 F0 49 8B 0E 48 8B 01 FF 50 48 4C 89 F1 4C 89 73 08";
const CALLBACK_OFFSET: usize = 16;
const TIMESTAMP_ALLOC: &str = "8B 4E 08 48 C1 E1 03 E8 67 56 B1 02 48 89 46 58 48 89 46 50";
const TIMESTAMP_FREE: &str = "48 8B 49 58 48 85 C9 74 27 48 83 C4 20 5E E9 3A 85 91 02";
const TIMESTAMP_WRITE: &str =
    "48 C1 E2 03 48 03 53 58 C7 44 24 20 01 00 00 00 FF 90 40 02 00 00 48 8B 8F F0 21 01 00";
const WAIT64: &str =
    "41 B8 07 00 00 00 49 89 F1 C7 44 24 20 01 00 00 00 FF 90 50 02 00 00 90 48 83 C4 30";
const GATE_PUBLISH: &str = "48 8B 0D D8 86 41 04 45 31 C0 31 F6 48 89 08 48 8D 0D E9 5E 16 05 48 89 05 92 E2 16 05 48 8B 15 BB 09 2E 06 E8 A6 3B 1A FF";
static GATE_POINTER: AtomicUsize = AtomicUsize::new(0);
static GATE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
const CLEAR_RTV: &str =
    "49 8B 06 4C 89 F1 48 C7 44 24 20 00 00 00 00 FF 90 A0 01 00 00 48 FF C3 49 39 DD";
const INDEX_VIEW: &str = "49 8B 06 48 8D 94 24 10 01 00 00 4C 89 F1 FF 90 78 01 00 00 0F BA E6 1D";
const VERTEX_VIEWS: &str =
    "49 8B 06 4C 8D 8C 24 10 01 00 00 4C 89 F1 31 D2 FF 90 80 01 00 00 0F BA E6 19";
/// D3D12_IA_VERTEX_INPUT_RESOURCE_SLOT_COUNT.
const VERTEX_SLOTS: u32 = 32;
// Root parameter helper 0x32130; Xbox slots 36/44/46/40 are Windows 32/40/42/36.
const ROOT_TABLE: &str = "4C 8B 0F 48 89 F9 4D 89 E8 41 FF 91 20 01 00 00";
const CACHED_ROOT_TABLE: &str = "48 8B 07 48 89 F9 FF 90 20 01 00 00 EB C4 8B 94 97 44";
const ROOT_SRV: &str = "48 8B 07 48 89 F9 FF 90 60 01 00 00 8A 45 59";
const ROOT_UAV: &str = "48 8B 07 48 89 F9 FF 90 70 01 00 00 8A 45 5B";
// Compute helpers 0x248c2a0/0x248c6b0; Xbox slots 33/35/43/45/39 are Windows 29/31/39/41/35.
const COMPUTE_ROOT: &str = "48 8B 07 48 89 F9 FF 90 08 01 00 00 49 8B 85 18 01 00 00";
const COMPUTE_TABLE: &str = "48 8B 07 48 89 F9 4D 89 F8 FF 90 18 01 00 00 EB 13";
const COMPUTE_SRV: &str = "48 8B 07 48 89 F9 FF 90 58 01 00 00 41 8A 85 11 01 00 00";
const COMPUTE_UAV: &str = "48 8B 07 48 89 F9 FF 90 68 01 00 00 41 8A 85 13 01 00 00";
const COMPUTE_CONSTANTS: &str = "48 8B 07 48 89 F9 C7 44 24 20 00 00 00 00 FF 90 38 01 00 00";
// Xbox queue slot 0xf8 on the title's page-pool queue (title+0xf2c470).
const PAGE_MAPPINGS: &str =
    "48 83 EC 30 4C 8B 45 F0 89 44 24 20 C7 44 24 28 00 00 00 00 41 FF 92 F8 00 00 00";
const ROOT_CONSTANTS: &str =
    "48 8B 07 48 89 F9 49 89 F1 C7 44 24 20 00 00 00 00 FF 90 40 01 00 00 90 48 83";
const PIPELINE_BIND: &str =
    "49 8B 06 4C 89 F1 FF 90 C8 00 00 00 49 8B 06 4C 89 F1 4C 89 FA FF 90 10 01 00 00";
const TOPOLOGY_BIND: &str = "49 8B 06 4C 89 F1 FF 90 A0 00 00 00 44 8B BF 80 23 01 00";
const COMPUTE_PIPELINE_BIND: &str =
    "48 8B 07 48 89 F9 FF 90 C8 00 00 00 48 B8 FF FF FD FF FF 03 00 00";
const COMPUTE_FLUSH_PIPELINE_BIND: &str =
    "48 8B 07 48 89 F9 FF 90 C8 00 00 00 49 8B 95 18 01 00 00 48 39 96 D0 1C 03 00";
const COMPUTE_DISPATCH: &str = "49 8B 06 4C 89 F1 89 DA 41 89 F8 41 89 F1 48 8B 40 70 48 83 C4 28";
const ROOT_BIND: &str = "49 8B 06 4C 89 F1 4C 89 FA FF 90 10 01 00 00 48 83 BF 60 23 01 00 FF";
const TARGET_BIND: &str = "48 8B 01 8B 94 24 DC 00 00 00 4C 8D 84 24 10 01 00 00 45 31 C9 48 89 5C 24 20 FF 90 90 01 00 00";
const DRAW_INSTANCED: &str =
    "48 8B 07 48 89 F9 44 89 F2 41 89 E8 45 89 E9 C7 44 24 20 00 00 00 00 FF 50 60";

unsafe extern "system" fn draw_instanced(
    list: *mut c_void,
    vertices: u32,
    instances: u32,
    start: u32,
) {
    if list.is_null() {
        unvi_diagnostics::abort();
    }
    let table = unsafe { *list.cast::<*const usize>() };
    let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
        unsafe { std::mem::transmute(*table.add(12)) };
    let capture = vertices == 3
        && instances == 1
        && start == 0
        && super::native_vertex_upload::active_for(list);
    if capture {
        unsafe { unvi_graphics::d3d12::native_rt_capture::capture_display_draw(list, true) };
    }
    unsafe { draw(list, vertices, instances, start, 0) };
    if capture {
        unsafe { unvi_graphics::d3d12::native_rt_capture::capture_display_draw(list, false) };
    }
    record(
        Severity::Info,
        "native-bindings",
        format!(
            "native DrawInstanced returned list={list:p} vertices={vertices} instances={instances} start={start}"
        ),
    );
}

unsafe extern "system" fn bind_targets(
    list: *mut c_void,
    count: u32,
    rtvs: *const usize,
    contiguous: i32,
    dsv: *const usize,
) {
    if list.is_null() || count > 8 || (count != 0 && rtvs.is_null()) || contiguous != 0 {
        record(
            Severity::Error,
            "native-bindings",
            "unsupported render target arguments",
        );
        unvi_diagnostics::abort();
    }
    type Bind = unsafe extern "system" fn(*mut c_void, u32, *const usize, i32, *const usize);
    let bind: Bind = unsafe {
        std::mem::transmute(unvi_graphics::d3d12::xbox_abi::native_list_method(list, 46))
    };
    let handles = if count == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(rtvs, count as usize) }
    };
    let depth = unsafe { dsv.as_ref() }.copied();
    record(
        Severity::Info,
        "native-bindings",
        format!("native OMSetRenderTargets list={list:p} rtvs={handles:x?} dsv={depth:x?}"),
    );
    unsafe { bind(list, count, rtvs, contiguous, dsv) };
    unvi_graphics::d3d12::native_rt_capture::bind_targets(list as usize, handles);
    record(
        Severity::Info,
        "native-bindings",
        "native OMSetRenderTargets returned",
    );
}

unsafe extern "system" fn bind_pipeline(list: *mut c_void, pipeline: *mut c_void) {
    type Bind = unsafe extern "system" fn(*mut c_void, *mut c_void);
    if list.is_null() {
        unvi_diagnostics::abort();
    }
    // A null pipeline (never created) is recorded by the list's SetPipelineState shim.
    unsafe { unvi_graphics::d3d12::xbox_abi::ensure_list_shims(list) };
    let table = unsafe { *list.cast::<*const usize>() };
    let bind: Bind = unsafe { std::mem::transmute(*table.add(25)) };
    unsafe { bind(list, pipeline) };
    record(
        Severity::Info,
        "native-bindings",
        format!("native SetPipelineState list={list:p} pso={pipeline:p}"),
    );
}

unsafe extern "system" fn trace_compute_pipeline(list: *mut c_void, pipeline: *mut c_void) {
    static REPORTS: AtomicUsize = AtomicUsize::new(0);
    if REPORTS.fetch_add(1, Ordering::Relaxed) < 128 {
        record(
            Severity::Info,
            "native-compute-selection",
            format!("list={list:p} selected={pipeline:p}"),
        );
    }
    // Preserve the original virtual call, including its missing-pipeline behavior.
    unsafe { unvi_graphics::d3d12::xbox_abi::ensure_list_shims(list) };
    let table = unsafe { *list.cast::<*const usize>() };
    let bind: unsafe extern "system" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(*table.add(25)) };
    unsafe { bind(list, pipeline) };
}

unsafe extern "system" fn trace_dispatch_context(
    context: u64,
    list: *mut c_void,
    x: u32,
    y: u32,
    z: u32,
) {
    type DispatchKey = (Option<u64>, u32, u32, u32);
    static REPORTS: std::sync::Mutex<std::collections::BTreeSet<DispatchKey>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let read = |offset| context.checked_add(offset).and_then(read_word);
    let owner = read(0x10);
    let report = {
        let mut reports = REPORTS.lock().unwrap_or_else(|e| e.into_inner());
        reports.len() < 128 && reports.insert((owner, x, y, z))
    };
    if report {
        let owner_read = |offset| {
            owner
                .and_then(|base| base.checked_add(offset))
                .and_then(read_word)
        };
        let dirty = read(0x12528);
        let dirty_low = read(0x12520);
        let secondary_dirty = read(0x20);
        let pso = owner_read(0x120);
        let root = owner_read(0x118);
        let flags = owner_read(0x50);
        let cached = [read(0x32148), read(0x32150), read(0x31cc8), read(0x31cd0)];
        let recorded = unvi_graphics::d3d12::recorded_pipeline(list as usize);
        let out_slot = owner.and_then(|base| base.checked_add(0x120));
        record(
            Severity::Info,
            "native-compute-dispatch-context",
            format!(
                "context={context:#x} list={list:p} dispatch={x},{y},{z} owner={owner:x?} out_slot={out_slot:x?} pso={pso:x?} root={root:x?} flags={flags:x?} dirty={dirty:x?} dirty_low={dirty_low:x?} secondary_dirty={secondary_dirty:x?} cache={cached:x?} recorded={recorded:x?}"
            ),
        );
    }
    unsafe { unvi_graphics::d3d12::xbox_abi::ensure_list_shims(list) };
}

// Both verified dispatch epilogues keep context in R15, list in R14 and
// dimensions in EBX/EDI/ESI. Replay the two displaced MOVs after the call.
#[unsafe(naked)]
unsafe extern "system" fn dispatch_context_thunk() {
    core::arch::naked_asm!(
        "sub rsp, 0x38",
        "mov rcx, r15",
        "mov rdx, r14",
        "mov r8d, ebx",
        "mov r9d, edi",
        "mov [rsp+0x20], esi",
        "call {trace}",
        "add rsp, 0x38",
        "mov rax, [r14]",
        "mov rcx, r14",
        "ret",
        trace = sym trace_dispatch_context,
    );
}

unsafe extern "system" fn bind_root(list: *mut c_void, root: *mut c_void) {
    type Bind = unsafe extern "system" fn(*mut c_void, *mut c_void);
    if list.is_null() || root.is_null() {
        unvi_diagnostics::abort();
    }
    let bind: Bind = unsafe {
        std::mem::transmute(unvi_graphics::d3d12::xbox_abi::native_list_method(list, 30))
    };
    unsafe { bind(list, root) };
    record(
        Severity::Info,
        "native-bindings",
        format!("native SetGraphicsRootSignature list={list:p} root={root:p}"),
    );
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

unsafe extern "system" fn bind_index(list: *mut c_void, view: *const IndexView) {
    if list.is_null() {
        unvi_diagnostics::abort();
    }
    let native = if view.is_null() {
        None
    } else {
        let mut view = unsafe { view.read() };
        let Some(address) = unvi_graphics::d3d12::native_constants::static_index_gpu_address(
            view.address,
            view.size,
            view.format,
        )
        .or_else(|| {
            unvi_graphics::d3d12::native_constants::placed_buffer_gpu_address(
                view.address,
                view.size,
            )
        })
        .or_else(|| transient_snapshot(list, view.address, view.size)) else {
            // shortcut: other title index allocations require an established native upload owner.
            record(
                Severity::Error,
                "native-bindings",
                format!(
                    "unresolved IA index view list={list:p} address={:#x} size={} format={}",
                    view.address, view.size, view.format
                ),
            );
            unvi_diagnostics::abort();
        };
        record(
            Severity::Info,
            "native-bindings",
            format!(
                "native IASetIndexBuffer list={list:p} title={:#x} native={address:#x} size={}",
                view.address, view.size
            ),
        );
        view.address = address;
        Some(view)
    };
    let bind: unsafe extern "system" fn(*mut c_void, *const IndexView) = unsafe {
        std::mem::transmute(unvi_graphics::d3d12::xbox_abi::native_list_method(list, 43))
    };
    unsafe { bind(list, native.as_ref().map_or(std::ptr::null(), |view| view)) };
}

/// Windows `D3D12_VERTEX_BUFFER_VIEW`; the title builds the same 16-byte records.
#[repr(C)]
#[derive(Clone, Copy)]
struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

/// CPU-authored transient data a view reads: an immutable snapshot owned by the
/// recording list.
/// shortcut: assumes the title finished writing the range before binding it, as its
/// transient allocators do; data written after the bind would need a later copy.
fn transient_snapshot(list: *mut c_void, address: u64, size: u32) -> Option<u64> {
    let mut bytes = vec![0u8; size as usize];
    if size == 0 || !super::native_shaders::read_capture(address as usize, &mut bytes) {
        return None;
    }
    let device = unvi_graphics::d3d12::native_sync::title_device();
    unsafe { unvi_graphics::d3d12::native_clear_data::snapshot_transient(device, list, &bytes) }
        .map_err(|hr| {
            record(
                Severity::Error,
                "native-bindings",
                format!("transient snapshot {address:#x}+{size} failed: {hr:#010x}"),
            );
        })
        .ok()
}

unsafe extern "system" fn bind_vertices(
    list: *mut c_void,
    start: u32,
    count: u32,
    views: *const VertexView,
) {
    if list.is_null()
        || views.is_null()
        || count == 0
        || start
            .checked_add(count)
            .is_none_or(|end| end > VERTEX_SLOTS)
    {
        record(
            Severity::Error,
            "native-bindings",
            format!("invalid IA vertex arguments list={list:p} start={start} count={count}"),
        );
        unvi_diagnostics::abort();
    }
    let mut native = unsafe { std::slice::from_raw_parts(views, count as usize) }.to_vec();
    for view in &mut native {
        let snapshot = super::native_vertex_upload::snapshot(
            list,
            start,
            count,
            view.address,
            view.size,
            view.stride,
        )
        .unwrap_or_else(|()| {
            record(
                Severity::Error,
                "native-vertex-upload",
                "producer and IA view do not match",
            );
            unvi_diagnostics::abort();
        });
        let Some(address) = snapshot
            .or_else(|| {
                unvi_graphics::d3d12::native_constants::placed_buffer_gpu_address(
                    view.address,
                    view.size,
                )
            })
            .or_else(|| transient_snapshot(list, view.address, view.size))
        else {
            // shortcut: only ranges inside a live placed buffer are resolved; CPU-authored
            // vertex data needs an established native upload owner.
            record(
                Severity::Error,
                "native-bindings",
                format!(
                    "unresolved IA vertex view list={list:p} address={:#x} size={} stride={}",
                    view.address, view.size, view.stride
                ),
            );
            unvi_diagnostics::abort();
        };
        record(
            Severity::Info,
            "native-bindings",
            format!(
                "native IASetVertexBuffers list={list:p} title={:#x} native={address:#x} size={} stride={}",
                view.address, view.size, view.stride
            ),
        );
        view.address = address;
    }
    let bind: unsafe extern "system" fn(*mut c_void, u32, u32, *const VertexView) = unsafe {
        std::mem::transmute(unvi_graphics::d3d12::xbox_abi::native_list_method(list, 44))
    };
    unsafe { bind(list, start, count, native.as_ptr()) };
}

/// D3D12 root signatures hold at most 64 DWORDs.
const MAX_ROOT_DWORDS: u32 = 64;
static ROOT_REPORTS: AtomicUsize = AtomicUsize::new(0);

fn report_root(message: impl FnOnce() -> String) {
    if ROOT_REPORTS.fetch_add(1, Ordering::Relaxed) < 256 {
        record(Severity::Info, "native-bindings", message());
    }
}

fn native_method(list: *mut c_void, slot: usize) -> usize {
    if list.is_null() {
        record(Severity::Error, "native-bindings", "null command list");
        unvi_diagnostics::abort();
    }
    // The title also calls Xbox-only list methods directly; every list it binds through
    // here must carry them.
    unsafe { unvi_graphics::d3d12::xbox_abi::native_list_method(list, slot) }
}

/// Windows command-list slots of one pipeline's root setters.
struct RootSlots {
    table: usize,
    srv: usize,
    uav: usize,
    constants: usize,
    name: &'static str,
}

const GRAPHICS: RootSlots = RootSlots {
    table: 32,
    srv: 40,
    uav: 42,
    constants: 36,
    name: "Graphics",
};
const COMPUTE: RootSlots = RootSlots {
    table: 31,
    srv: 39,
    uav: 41,
    constants: 35,
    name: "Compute",
};

unsafe fn bind_table(slots: &RootSlots, list: *mut c_void, root: u32, handle: u64) {
    let bind: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(native_method(list, slots.table)) };
    let title = handle;
    let handle = unvi_graphics::d3d12::title_table_gpu_handle(title).unwrap_or(title);
    if !unvi_graphics::d3d12::valid_bound_gpu_handle(list as usize, handle) {
        record(
            Severity::Error,
            "native-bindings",
            format!(
                "root table handle outside bound native heaps list={list:p} root={root} handle={handle:#x}"
            ),
        );
        unvi_diagnostics::abort();
    }
    report_root(|| {
        format!(
            "native Set{}RootDescriptorTable list={list:p} root={root} title={title:#x} gpu={handle:#x}",
            slots.name
        )
    });
    unsafe { bind(list, root, handle) };
}

/// Root SRV/UAV addresses are title GPU addresses; only placed buffers are translated.
fn native_root_address(list: *mut c_void, root: u32, address: u64, kind: &str) -> u64 {
    let Some(native) =
        unvi_graphics::d3d12::native_constants::placed_buffer_gpu_address(address, 0)
    else {
        // shortcut: CPU-authored root buffers need an established native upload owner.
        record(
            Severity::Error,
            "native-bindings",
            format!("unresolved root {kind} list={list:p} root={root} address={address:#x}"),
        );
        unvi_diagnostics::abort();
    };
    report_root(|| {
        format!(
            "native root {kind} list={list:p} root={root} title={address:#x} native={native:#x}"
        )
    });
    native
}

unsafe fn bind_address(slot: usize, kind: &str, list: *mut c_void, root: u32, address: u64) {
    let bind: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(native_method(list, slot)) };
    unsafe { bind(list, root, native_root_address(list, root, address, kind)) };
}

unsafe fn bind_constants(
    slots: &RootSlots,
    list: *mut c_void,
    root: u32,
    count: u32,
    values: *const u32,
    offset: u32,
) {
    let bind: unsafe extern "system" fn(*mut c_void, u32, u32, *const u32, u32) =
        unsafe { std::mem::transmute(native_method(list, slots.constants)) };
    if values.is_null()
        || count == 0
        || offset
            .checked_add(count)
            .is_none_or(|end| end > MAX_ROOT_DWORDS)
    {
        record(
            Severity::Error,
            "native-bindings",
            format!(
                "invalid root constants list={list:p} root={root} count={count} offset={offset}"
            ),
        );
        unvi_diagnostics::abort();
    }
    report_root(|| {
        format!(
            "native Set{}Root32BitConstants list={list:p} root={root} count={count}",
            slots.name
        )
    });
    unsafe { bind(list, root, count, values, offset) };
}

unsafe extern "system" fn bind_root_table(list: *mut c_void, root: u32, handle: u64) {
    unsafe { bind_table(&GRAPHICS, list, root, handle) }
}

unsafe extern "system" fn bind_root_srv(list: *mut c_void, root: u32, address: u64) {
    unsafe { bind_address(GRAPHICS.srv, "SRV", list, root, address) }
}

unsafe extern "system" fn bind_root_uav(list: *mut c_void, root: u32, address: u64) {
    unsafe { bind_address(GRAPHICS.uav, "UAV", list, root, address) }
}

unsafe extern "system" fn bind_root_constants(
    list: *mut c_void,
    root: u32,
    count: u32,
    values: *const u32,
    offset: u32,
) {
    unsafe { bind_constants(&GRAPHICS, list, root, count, values, offset) }
}

unsafe extern "system" fn bind_compute_root(list: *mut c_void, root: *mut c_void) {
    if root.is_null() {
        record(
            Severity::Error,
            "native-bindings",
            "null compute root signature",
        );
        unvi_diagnostics::abort();
    }
    let bind: unsafe extern "system" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(native_method(list, 29)) };
    report_root(|| format!("native SetComputeRootSignature list={list:p} root={root:p}"));
    unsafe { bind(list, root) };
}

unsafe extern "system" fn bind_compute_table(list: *mut c_void, root: u32, handle: u64) {
    unsafe { bind_table(&COMPUTE, list, root, handle) }
}

unsafe extern "system" fn bind_compute_srv(list: *mut c_void, root: u32, address: u64) {
    unsafe { bind_address(COMPUTE.srv, "compute SRV", list, root, address) }
}

unsafe extern "system" fn bind_compute_uav(list: *mut c_void, root: u32, address: u64) {
    unsafe { bind_address(COMPUTE.uav, "compute UAV", list, root, address) }
}

unsafe extern "system" fn bind_compute_constants(
    list: *mut c_void,
    root: u32,
    count: u32,
    values: *const u32,
    offset: u32,
) {
    unsafe { bind_constants(&COMPUTE, list, root, count, values, offset) }
}

/// Xbox `CopyPageMappingsBatchX(count, batches, pool, pool pages, flags)`.
unsafe extern "system" fn copy_page_mappings(
    _queue: *mut c_void,
    count: u32,
    batches: *const unvi_graphics::d3d12::page_mappings::PageBatch,
    pool: u64,
    pool_pages: u32,
    flags: u32,
) -> i32 {
    unsafe {
        unvi_graphics::d3d12::page_mappings::copy_page_mappings_batch(
            count, batches, pool, pool_pages, flags,
        )
    }
}

unsafe extern "system" fn clear_rtv(
    list: *mut c_void,
    handle: usize,
    color: *const f32,
    count: u32,
    rects: *const c_void,
) {
    if list.is_null() || handle == 0 || color.is_null() || (count != 0 && rects.is_null()) {
        record(
            Severity::Error,
            "native-bindings",
            "invalid RTV clear arguments",
        );
        unvi_diagnostics::abort();
    }
    type Clear = unsafe extern "system" fn(*mut c_void, usize, *const f32, u32, *const c_void);
    let clear: Clear = unsafe {
        std::mem::transmute(unvi_graphics::d3d12::xbox_abi::native_list_method(list, 48))
    };
    unsafe { clear(list, handle, color, count, rects) };
    unvi_graphics::d3d12::native_present_startup::clear(list as usize, handle, count);
    record(
        Severity::Info,
        "native-bindings",
        format!("native ClearRenderTargetView list={list:p} handle={handle:#x} count={count}"),
    );
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn RtlCaptureStackBackTrace(
        skip: u32,
        count: u32,
        frames: *mut *mut c_void,
        hash: *mut u32,
    ) -> u16;
}

fn read_word(address: u64) -> Option<u64> {
    let mut value = 0u64;
    let mut read = 0;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const c_void,
            (&raw mut value).cast(),
            8,
            &mut read,
        )
    };
    (ok != 0 && read == 8).then_some(value)
}

unsafe extern "system" fn publish_gate(first: *mut c_void, second: *mut c_void, kind: u32) -> u32 {
    type Original = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> u32;
    let address = read_word(GATE_POINTER.load(Ordering::Acquire) as u64).unwrap_or(0);
    let observed = read_word(address).unwrap_or(0);
    let device = unvi_graphics::d3d12::native_sync::title_device();
    if let Err(hr) =
        unsafe { unvi_graphics::d3d12::native_startup_gate::publish(device, address, observed) }
    {
        record(
            Severity::Error,
            "native-wait",
            format!(
                "startup gate publish failed: {hr:#010x} address={address:#x} observed={observed}"
            ),
        );
        unvi_diagnostics::abort();
    }
    record(
        Severity::Info,
        "native-wait",
        format!("CPU startup gate published address={address:#x} value={observed}"),
    );
    let original: Original = unsafe { std::mem::transmute(GATE_ORIGINAL.load(Ordering::Acquire)) };
    unsafe { original(first, second, kind) }
}

unsafe extern "system" fn wait64(
    list: *mut c_void,
    address: u64,
    comparison: u32,
    reference: u64,
    flags: u32,
) {
    let observed = read_word(address);
    let mut refused = None;
    if let Some(value) = observed {
        match unvi_graphics::d3d12::native_startup_gate::record_wait(
            list as usize,
            address,
            comparison,
            reference,
            flags,
            value,
        ) {
            Ok(()) => {
                record(
                    Severity::Info,
                    "native-wait",
                    format!("startup gate recorded list={list:p} address={address:#x}"),
                );
                return;
            }
            Err(hr) => refused = Some(hr),
        }
    }
    let mut frames = [std::ptr::null_mut(); 24];
    let count = unsafe {
        RtlCaptureStackBackTrace(
            0,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    let stack: Vec<_> = frames[..count as usize]
        .iter()
        .map(|p| crate::crash::describe_address(*p as usize))
        .collect();
    // shortcut: do not move an in-list memory wait to a queue boundary until
    // the producer, comparison semantics and preceding list work are verified.
    record(
        Severity::Error,
        "native-wait",
        format!(
            "unresolved wait64 list={list:p} address={address:#x} comparison={comparison} reference={reference:#x} flags={flags} observed={observed:x?} gate={refused:x?} stack={stack:?}"
        ),
    );
    unvi_diagnostics::abort();
}

unsafe extern "system" fn allocate_timestamp(size: usize) -> *mut u8 {
    let device = unvi_graphics::d3d12::native_sync::title_device();
    match unsafe { unvi_graphics::d3d12::native_timestamps::allocate(device, size) } {
        Ok(address) => address,
        Err(hr) => {
            record(
                Severity::Error,
                "native-timestamps",
                format!("allocate failed: {hr:#010x}"),
            );
            unvi_diagnostics::abort();
        }
    }
}

unsafe extern "system" fn release_timestamp(address: usize) {
    if let Err(hr) = unsafe { unvi_graphics::d3d12::native_timestamps::release(address) } {
        record(
            Severity::Error,
            "native-timestamps",
            format!("release failed: {hr:#010x}"),
        );
        unvi_diagnostics::abort();
    }
}

unsafe extern "system" fn timestamp(
    list: *mut c_void,
    address: usize,
    value: u64,
    flush: u32,
    flags: u32,
) {
    if let Err(hr) = unsafe {
        unvi_graphics::d3d12::native_timestamps::timestamp(list, address, value, flush, flags)
    } {
        record(
            Severity::Error,
            "native-timestamps",
            format!("record failed: {hr:#010x} address={address:#x} flags={flags}"),
        );
        unvi_diagnostics::abort();
    }
}

unsafe extern "system" fn native_allocator_memory(
    allocator: *mut c_void,
    callback: *const c_void,
    context: *mut c_void,
) {
    // Windows allocators own their command memory. The title's callback
    // allocates Xbox command pages, not Windows command allocator storage.
    // shortcut: the title's command-page accounting is not updated by the
    // Windows allocator; replace its accounting consumer if it relies on it.
    record(
        Severity::Info,
        "native-bindings",
        format!(
            "native allocator {allocator:p} owns command memory; title callback={callback:p} context={context:p}"
        ),
    );
}

unsafe extern "system" fn bind_heaps(list: *mut c_void, count: u32, heaps: *const *mut c_void) {
    if list.is_null() || heaps.is_null() || count != 2 {
        record(Severity::Error, "native-bindings", "invalid heap arguments");
        unvi_diagnostics::abort();
    }
    let values = unsafe { std::slice::from_raw_parts(heaps, count as usize) };
    if values.iter().any(|p| p.is_null()) || values[0] == values[1] {
        record(
            Severity::Error,
            "native-bindings",
            "invalid heap identities",
        );
        unvi_diagnostics::abort();
    }
    if !unsafe {
        unvi_graphics::d3d12::remember_bound_heaps(
            unvi_graphics::d3d12::native_sync::title_device(),
            list as usize,
            values,
        )
    } {
        record(
            Severity::Error,
            "native-bindings",
            "could not identify native shader-visible heaps",
        );
        unvi_diagnostics::abort();
    }
    type Bind = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);
    unsafe { unvi_graphics::d3d12::xbox_abi::ensure_list_shims(list) };
    let bind: Bind = unsafe {
        std::mem::transmute(unvi_graphics::d3d12::xbox_abi::native_list_method(list, 28))
    };
    record(
        Severity::Info,
        "native-bindings",
        format!("SetDescriptorHeaps list={list:p} heaps={values:?}"),
    );
    unsafe { bind(list, count, heaps) };
}

/// # Safety
/// The title is mapped and has not reached this callsite.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let mut prepared = Vec::new();
    for (signature, offset, len, expected, target) in [
        (HEAPS, CALL_OFFSET, 7, 1, bind_heaps as *const () as usize),
        (
            ALLOCATOR_CALLBACK,
            CALLBACK_OFFSET,
            3,
            2,
            native_allocator_memory as *const () as usize,
        ),
        (
            TIMESTAMP_ALLOC,
            7,
            5,
            1,
            allocate_timestamp as *const () as usize,
        ),
        (
            TIMESTAMP_FREE,
            14,
            5,
            1,
            release_timestamp as *const () as usize,
        ),
        (TIMESTAMP_WRITE, 16, 6, 1, timestamp as *const () as usize),
        (GATE_PUBLISH, 36, 5, 1, publish_gate as *const () as usize),
        (WAIT64, 17, 6, 1, wait64 as *const () as usize),
        (CLEAR_RTV, 15, 6, 1, clear_rtv as *const () as usize),
        (INDEX_VIEW, 14, 6, 1, bind_index as *const () as usize),
        (VERTEX_VIEWS, 16, 6, 1, bind_vertices as *const () as usize),
        (ROOT_TABLE, 9, 7, 1, bind_root_table as *const () as usize),
        (
            CACHED_ROOT_TABLE,
            6,
            6,
            1,
            bind_root_table as *const () as usize,
        ),
        (ROOT_SRV, 6, 6, 1, bind_root_srv as *const () as usize),
        (
            COMPUTE_ROOT,
            6,
            6,
            2,
            bind_compute_root as *const () as usize,
        ),
        (
            COMPUTE_TABLE,
            9,
            6,
            2,
            bind_compute_table as *const () as usize,
        ),
        (COMPUTE_SRV, 6, 6, 2, bind_compute_srv as *const () as usize),
        (COMPUTE_UAV, 6, 6, 2, bind_compute_uav as *const () as usize),
        (
            COMPUTE_CONSTANTS,
            14,
            6,
            2,
            bind_compute_constants as *const () as usize,
        ),
        (
            PAGE_MAPPINGS,
            20,
            7,
            1,
            copy_page_mappings as *const () as usize,
        ),
        (ROOT_UAV, 6, 6, 1, bind_root_uav as *const () as usize),
        (
            ROOT_CONSTANTS,
            17,
            6,
            1,
            bind_root_constants as *const () as usize,
        ),
        (PIPELINE_BIND, 6, 6, 1, bind_pipeline as *const () as usize),
        (
            TOPOLOGY_BIND,
            6,
            6,
            1,
            unvi_graphics::d3d12::set_topology as *const () as usize,
        ),
        (
            COMPUTE_PIPELINE_BIND,
            6,
            6,
            1,
            trace_compute_pipeline as *const () as usize,
        ),
        (
            COMPUTE_FLUSH_PIPELINE_BIND,
            6,
            6,
            1,
            trace_compute_pipeline as *const () as usize,
        ),
        (
            COMPUTE_DISPATCH,
            0,
            6,
            2,
            dispatch_context_thunk as *const () as usize,
        ),
        (ROOT_BIND, 9, 6, 1, bind_root as *const () as usize),
        (TARGET_BIND, 26, 6, 1, bind_targets as *const () as usize),
        (
            DRAW_INSTANCED,
            15,
            11,
            1,
            draw_instanced as *const () as usize,
        ),
    ] {
        let pattern = Pattern::parse(signature).expect("built-in descriptor binding pattern");
        let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
            return Vec::new();
        };
        if matches.len() != expected {
            record(
                Severity::Warning,
                "native-bindings",
                format!("expected {expected} binding calls, got {}", matches.len()),
            );
            return Vec::new();
        }
        for start in matches {
            if signature == GATE_PUBLISH {
                GATE_POINTER.store(
                    unsafe { rip_relative_target(start + 22, 3, 7) },
                    Ordering::Release,
                );
                GATE_ORIGINAL.store(
                    unsafe { rip_relative_target(start + offset, 1, 5) },
                    Ordering::Release,
                );
            }
            // The allocator CALL is only three bytes; include the preceding MOV
            // which loaded its now-unused vtable pointer.
            let (call, len) = if len == 3 {
                (start + offset - 3, 6)
            } else {
                (start + offset, len)
            };
            let Some(thunk) = (unsafe { allocate_thunk(call, target) }) else {
                return Vec::new();
            };
            let Some(mut bytes) = call_bytes(call, thunk, len) else {
                return Vec::new();
            };
            if signature == TIMESTAMP_FREE {
                bytes[0] = 0xe9;
            }
            prepared.push((call, bytes));
        }
    }
    let mut patches = Vec::new();
    for (call, bytes) in prepared {
        match unsafe { write_bytes(call, &bytes) } {
            Ok(patch) => {
                record(
                    Severity::Info,
                    "native-bindings",
                    format!("installed native binding at {call:#x}"),
                );
                patches.push(patch);
            }
            Err(error) => {
                record(
                    Severity::Error,
                    "native-bindings",
                    format!("heap binding hook: {error}"),
                );
                for patch in patches.into_iter().rev() {
                    if unsafe { patch.restore() }.is_err() {
                        unvi_diagnostics::abort();
                    }
                }
                return Vec::new();
            }
        }
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn draw_instanced_preserves_native_arguments() {
        #[repr(C)]
        struct List {
            table: *const usize,
            args: [u32; 4],
        }
        unsafe extern "system" fn draw(list: *mut c_void, a: u32, b: u32, c: u32, d: u32) {
            unsafe { (*list.cast::<List>()).args = [a, b, c, d] };
        }
        let mut table = [0usize; 13];
        table[12] = draw as *const () as usize;
        let mut list = List {
            table: table.as_ptr(),
            args: [0; 4],
        };
        unsafe { draw_instanced((&raw mut list).cast(), 3, 2, 7) };
        assert_eq!(list.args, [3, 2, 7, 0]);
    }
    #[test]
    fn render_target_binding_forwards_native_abi() {
        #[repr(C)]
        struct List {
            vtable: *const usize,
            called: bool,
        }
        unsafe extern "system" fn bind(
            list: *mut c_void,
            count: u32,
            rtvs: *const usize,
            contiguous: i32,
            dsv: *const usize,
        ) {
            assert_eq!(count, 1);
            assert_eq!(contiguous, 0);
            assert_eq!(unsafe { *rtvs }, 0x1000);
            assert_eq!(unsafe { *dsv }, 0x2000);
            unsafe {
                (*list.cast::<List>()).called = true;
            }
        }
        let mut table = [0usize; 51];
        table[46] = bind as *const () as usize;
        let mut list = List {
            vtable: table.as_ptr(),
            called: false,
        };
        unsafe { bind_targets((&raw mut list).cast(), 1, &0x1000, 0, &0x2000) };
        assert!(list.called);
    }
    #[test]
    fn heap_call_signature() {
        let tokens: Vec<_> = HEAPS.split_whitespace().collect();
        assert_eq!(
            &tokens[CALL_OFFSET..CALL_OFFSET + 7],
            &["41", "FF", "91", "00", "01", "00", "00"]
        );
        let tokens: Vec<_> = ALLOCATOR_CALLBACK.split_whitespace().collect();
        assert_eq!(
            &tokens[CALLBACK_OFFSET - 3..CALLBACK_OFFSET + 3],
            &["48", "8B", "01", "FF", "50", "48"]
        );
        assert_eq!(TIMESTAMP_ALLOC.split_whitespace().nth(7), Some("E8"));
        assert_eq!(TIMESTAMP_FREE.split_whitespace().nth(14), Some("E9"));
        let tokens: Vec<_> = TIMESTAMP_WRITE.split_whitespace().collect();
        assert_eq!(&tokens[16..22], &["FF", "90", "40", "02", "00", "00"]);
        let tokens: Vec<_> = WAIT64.split_whitespace().collect();
        assert_eq!(&tokens[17..23], &["FF", "90", "50", "02", "00", "00"]);
        let tokens: Vec<_> = GATE_PUBLISH.split_whitespace().collect();
        assert_eq!(&tokens[22..25], &["48", "89", "05"]);
        assert_eq!(tokens[36], "E8");
        let tokens: Vec<_> = CLEAR_RTV.split_whitespace().collect();
        assert_eq!(&tokens[15..21], &["FF", "90", "A0", "01", "00", "00"]);
        let tokens: Vec<_> = INDEX_VIEW.split_whitespace().collect();
        assert_eq!(&tokens[14..20], &["FF", "90", "78", "01", "00", "00"]);
        assert_eq!(std::mem::size_of::<IndexView>(), 16);
        let tokens: Vec<_> = VERTEX_VIEWS.split_whitespace().collect();
        assert_eq!(&tokens[16..22], &["FF", "90", "80", "01", "00", "00"]);
        assert_eq!(std::mem::size_of::<VertexView>(), 16);
        for (signature, offset, call) in [
            (
                ROOT_TABLE,
                9,
                &["41", "FF", "91", "20", "01", "00", "00"][..],
            ),
            (CACHED_ROOT_TABLE, 6, &["FF", "90", "20", "01", "00", "00"]),
            (ROOT_SRV, 6, &["FF", "90", "60", "01", "00", "00"]),
            (ROOT_UAV, 6, &["FF", "90", "70", "01", "00", "00"]),
            (ROOT_CONSTANTS, 17, &["FF", "90", "40", "01", "00", "00"]),
            (
                PAGE_MAPPINGS,
                20,
                &["41", "FF", "92", "F8", "00", "00", "00"],
            ),
            (COMPUTE_ROOT, 6, &["FF", "90", "08", "01", "00", "00"]),
            (COMPUTE_TABLE, 9, &["FF", "90", "18", "01", "00", "00"]),
            (COMPUTE_SRV, 6, &["FF", "90", "58", "01", "00", "00"]),
            (COMPUTE_UAV, 6, &["FF", "90", "68", "01", "00", "00"]),
            (COMPUTE_CONSTANTS, 14, &["FF", "90", "38", "01", "00", "00"]),
        ] {
            let tokens: Vec<_> = signature.split_whitespace().collect();
            assert_eq!(&tokens[offset..offset + call.len()], call);
        }
        let tokens: Vec<_> = PIPELINE_BIND.split_whitespace().collect();
        assert_eq!(&tokens[6..12], &["FF", "90", "C8", "00", "00", "00"]);
        let tokens: Vec<_> = ROOT_BIND.split_whitespace().collect();
        assert_eq!(&tokens[9..15], &["FF", "90", "10", "01", "00", "00"]);
        let tokens: Vec<_> = TARGET_BIND.split_whitespace().collect();
        assert_eq!(&tokens[26..32], &["FF", "90", "90", "01", "00", "00"]);
        let tokens: Vec<_> = DRAW_INSTANCED.split_whitespace().collect();
        assert_eq!(
            &tokens[15..26],
            &[
                "C7", "44", "24", "20", "00", "00", "00", "00", "FF", "50", "60"
            ]
        );
    }
}
