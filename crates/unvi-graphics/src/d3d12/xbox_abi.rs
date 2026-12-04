//! Calling-convention bridge between the title and native D3D12 objects.
//!
//! The title calls D3D12 methods with the C ABI: a struct of up to 8 bytes
//! comes back in `rax`, a larger one through a hidden pointer in `rcx` with
//! `this` in `rdx`. The Windows runtime uses the C++ ABI: `this` in `rcx` and
//! the hidden return pointer in `rdx` for every struct. Native objects handed
//! to the title get a shadow vtable whose struct-returning slots point at
//! bridging shims and whose Xbox-only slots point at native adapters.

use std::ffi::c_void;
use std::sync::Mutex;

use unvi_diagnostics::{Severity, record};

/// Room for Xbox-only slots the title may call; unmapped slots stay null so
/// a call lands in the crash log with its return address instead of running
/// a Windows method with a different contract.
const SHADOW_SLOTS: usize = 192;

/// Shadow vtables for one interface type, one per native vtable: the
/// runtime may back the same interface with different classes (for
/// example direct and compute command lists).
pub(super) struct ShadowVtable {
    /// (native vtable, shadow vtable) pairs.
    tables: Mutex<Vec<(usize, usize)>>,
}

/// Number of leading `native` vtable entries that are methods of the module that
/// implements slot 0, at least `shared` and at most `SHADOW_SLOTS`.
///
/// # Safety
/// `native` points to a vtable with at least `shared` readable entries.
unsafe fn native_method_count(native: *const usize, shared: usize) -> usize {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
    }
    const FROM_ADDRESS: u32 = 4;
    const UNCHANGED_REFCOUNT: u32 = 2;
    let module_of = |address: usize| {
        let mut module = std::ptr::null_mut();
        let found = unsafe {
            GetModuleHandleExW(
                FROM_ADDRESS | UNCHANGED_REFCOUNT,
                address as *const u16,
                &mut module,
            )
        };
        (found != 0).then_some(module as usize)
    };
    let Some(owner) = module_of(unsafe { *native }) else {
        return shared;
    };
    let mut count = shared;
    while count < SHADOW_SLOTS {
        // The vtable lies in the module's read-only data; stop at its end or a foreign entry.
        if module_of(unsafe { native.add(count) } as usize) != Some(owner) {
            break;
        }
        let entry = unsafe { *native.add(count) };
        if entry == 0 || module_of(entry) != Some(owner) {
            break;
        }
        count += 1;
    }
    count
}

impl ShadowVtable {
    pub(super) const fn new() -> Self {
        Self {
            tables: Mutex::new(Vec::new()),
        }
    }

    /// Points `object` at the shadow of its native vtable, building it on
    /// first use from the first `shared_slots` native entries and `overrides`.
    ///
    /// # Safety
    /// `object` must be a live native COM object whose vtable has at least
    /// `shared_slots` entries.
    pub(super) unsafe fn install(
        &self,
        object: *mut c_void,
        shared_slots: usize,
        overrides: &[(usize, usize)],
    ) {
        // SAFETY: a COM object begins with its vtable pointer.
        let native = unsafe { *object.cast::<*const usize>() };
        let mut tables = self
            .tables
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let shadow = match tables.iter().find(|(known, _)| *known == native as usize) {
            Some(&(_, shadow)) => shadow,
            None => {
                let mut shadow = vec![0usize; SHADOW_SLOTS];
                // Newer interface versions extend the native vtable past the slots the title
                // shares; keep every following method of the same module so runtime calls
                // through those versions never reach an empty slot.
                // SAFETY: the caller guarantees `shared_slots` readable entries.
                let slots = unsafe { native_method_count(native, shared_slots) };
                shadow[..slots]
                    .copy_from_slice(unsafe { std::slice::from_raw_parts(native, slots) });
                for &(slot, function) in overrides {
                    shadow[slot] = function;
                }
                let shadow = Box::leak(shadow.into_boxed_slice()).as_ptr() as usize;
                tables.push((native as usize, shadow));
                shadow
            }
        };
        // SAFETY: the object is writable by its owner.
        unsafe { object.cast::<usize>().write(shadow) };
    }

    /// Hidden-pointer methods are reached by the title as `(ret, this)` and
    /// by the Windows runtime itself as `(this, ret)`. The object is the
    /// argument whose vtable pointer is one of these shadows; the other one
    /// is the caller's return buffer, readable in both cases.
    pub(super) fn this_and_ret(
        &self,
        first: *mut c_void,
        second: *mut c_void,
    ) -> (*mut c_void, *mut c_void) {
        // SAFETY: both arguments point to readable memory of at least 8 bytes.
        let first_vtable = unsafe { *first.cast::<usize>() };
        let tables = self
            .tables
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if tables.iter().any(|&(_, shadow)| shadow == first_vtable) {
            (first, second)
        } else {
            (second, first)
        }
    }

    /// The original native entry for `slot` of `this`, an object previously
    /// passed to [`ShadowVtable::install`].
    pub(super) fn native_slot(&self, this: *mut c_void, slot: usize) -> usize {
        self.try_native_slot(this, slot)
            .expect("object uses a shadow vtable from this set")
    }

    /// Returns the original method only for an object with a known shadow.
    pub(super) fn try_native_slot(&self, this: *mut c_void, slot: usize) -> Option<usize> {
        // SAFETY: `this` is a live object whose vtable pointer is a shadow.
        let shadow = unsafe { *this.cast::<usize>() };
        let tables = self
            .tables
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let &(native, _) = tables.iter().find(|(_, known)| *known == shadow)?;
        // SAFETY: callers only name slots that exist in the native vtable.
        Some(unsafe { *(native as *const usize).add(slot) })
    }
}

/// Device slots whose Xbox meaning matches Windows; slot 48 is the first
/// known divergence.
const SHARED_DEVICE_SLOTS: usize = 48;

const SLOT_CREATE_COMMAND_LIST: usize = 12;
const SLOT_CREATE_DESCRIPTOR_HEAP: usize = 14;
const SLOT_GET_RESOURCE_ALLOCATION_INFO: usize = 25;
const SLOT_GET_CUSTOM_HEAP_PROPERTIES: usize = 26;
const SLOT_GET_ADAPTER_LUID: usize = 43;
/// Xbox `CreateCommandQueueX`; Windows has `OpenExistingHeapFromAddress` here.
const SLOT_CREATE_COMMAND_QUEUE_X: usize = 48;
/// Xbox address-based `CreateShaderResourceView`; Windows has
/// `CheckDriverMatchingIdentifier` here.
const SLOT_CREATE_SHADER_RESOURCE_VIEW_X: usize = 70;
/// Windows `CreateComputePipelineState`.
const SLOT_CREATE_COMPUTE_PIPELINE_STATE: usize = 11;
/// Xbox `CreateComputePipelineStateX(desc, extension_count, extensions,
/// iid, out)`.
const SLOT_CREATE_COMPUTE_PIPELINE_STATE_X: usize = 62;
/// Xbox address-based `CreateUnorderedAccessView`.
const SLOT_CREATE_UNORDERED_ACCESS_VIEW_X: usize = 71;
/// Xbox `CreateCommittedResourceX`.
const SLOT_CREATE_COMMITTED_RESOURCE_X: usize = 76;
/// Enhanced-barrier `CreateCommittedResource3`, at its Xbox position.
const SLOT_CREATE_COMMITTED_RESOURCE3: usize = 127;
/// Xbox `CreateCommandListX`; Windows has `CreateProtectedResourceSession1` here.
const SLOT_CREATE_COMMAND_LIST_X: usize = 73;
/// Xbox `SetFrameIntervalX(output, interval_us, intervals_to_wait, flags)`,
/// first called with 33333 us (30 Hz).
const SLOT_SET_FRAME_INTERVAL_X: usize = 78;
/// Probably Xbox `ScheduleFrameEventX`, first called as `(2, 0, 0, 0)`;
/// Windows has `CreateShaderCacheSession` here.
const SLOT_SCHEDULE_FRAME_EVENT_X: usize = 79;
/// Xbox `CreatePlacedResourceX`.
const SLOT_CREATE_PLACED_RESOURCE_X: usize = 133;

/// Xbox explicit cache-flush slots, called with a whole-range size.
pub(super) const SLOT_LIST_FLUSH_A: usize = 131;
pub(super) const SLOT_LIST_FLUSH_B: usize = 132;

pub(super) static DEVICE_VTABLE: ShadowVtable = ShadowVtable::new();
pub(super) static LIST_VTABLE: ShadowVtable = ShadowVtable::new();

type CreateCommandList = unsafe extern "system" fn(
    *mut c_void,
    u32,
    u32,
    *mut c_void,
    *mut c_void,
    *const super::Guid,
    *mut *mut c_void,
) -> i32;
type GetResourceAllocationInfo =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, *const c_void) -> *mut c_void;
type GetCustomHeapProperties =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32) -> *mut c_void;
type GetAdapterLuid = unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64;

/// Mirrors the 16-byte descriptor the title passes to `CreateCommandListX`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct XboxCommandListDesc {
    kind: u32,
    flags: u32,
    node: u32,
    reserved: u32,
}

unsafe extern "system" fn get_resource_allocation_info(
    first: *mut c_void,
    second: *mut c_void,
    visible_mask: u32,
    count: u32,
    descs: *const c_void,
) -> *mut c_void {
    let (this, ret) = DEVICE_VTABLE.this_and_ret(first, second);
    // SAFETY: the slot holds the native method with this signature.
    let original: GetResourceAllocationInfo = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_GET_RESOURCE_ALLOCATION_INFO))
    };
    if descs.is_null() {
        // SAFETY: arguments are forwarded with the Windows register order.
        return unsafe { original(this, ret, visible_mask, count, descs) };
    }
    if count == 1
        && let Some(pair) = super::xbox_resources::depth_pair_descs(unsafe { &*descs.cast() })
    {
        let original_constructor = super::xbox_resources::depth_query_origin();
        if original_constructor || super::xbox_resources::depth_pair_enabled() {
            let mut scalar = [0u64; 2];
            unsafe {
                original(
                    this,
                    scalar.as_mut_ptr().cast(),
                    visible_mask,
                    1,
                    (&raw const pair[1]).cast(),
                )
            };
            let result =
                unsafe { original(this, ret, visible_mask, 1, (&raw const pair[0]).cast()) };
            if scalar[0] == u64::MAX || scalar[0] == 0 {
                unsafe { ret.cast::<u64>().write(u64::MAX) };
            }
            // The scalar has its own committed allocation, not a title VA alias.
            record(
                Severity::Info,
                "native-depth",
                format!(
                    "depth allocation primary={:?} companion={scalar:?} constructor={original_constructor}",
                    unsafe { &*ret.cast::<[u64; 2]>() }
                ),
            );
            return result;
        }
    }
    if count == 1
        && !ret.is_null()
        && let Some(console) = super::xbox_resources::console_allocation(unsafe { &*descs.cast() })
    {
        // SAFETY: the caller passes room for `[size, alignment]`.
        unsafe { ret.cast::<[u64; 2]>().write(console) };
        return ret;
    }
    // SAFETY: the caller passes `count` descriptors.
    let native = unsafe { super::xbox_resources::windows_descs(descs.cast(), count) };
    // SAFETY: arguments are forwarded with the Windows register order.
    let result = unsafe { original(this, ret, visible_mask, count, native.as_ptr().cast()) };
    if !ret.is_null() && unsafe { ret.cast::<u64>().read() } == u64::MAX {
        record(
            Severity::Error,
            "native-allocation",
            format!(
                "allocation rejected: original={:?} native={native:?}",
                unsafe {
                    std::slice::from_raw_parts(
                        descs.cast::<super::xbox_resources::ResourceDesc>(),
                        count as usize,
                    )
                }
            ),
        );
    }
    result
}

/// Xbox `GetResourceAllocationInfo2(visible_mask, count, descs1, each)`.
const SLOT_GET_RESOURCE_ALLOCATION_INFO2: usize = 108;

/// Windows `D3D12_RESOURCE_DESC1`: the plain description and a sampler
/// feedback region.
#[repr(C)]
struct ResourceDesc1 {
    desc: super::xbox_resources::ResourceDesc,
    sampler_feedback_mip_region: [u32; 3],
}

/// Windows `D3D12_RESOURCE_ALLOCATION_INFO1`.
#[repr(C)]
struct AllocationInfo1 {
    offset: u64,
    alignment: u64,
    size: u64,
}

/// Placement of each resource is computed from the native per-resource
/// sizes, placed one after another as Windows documents it.
unsafe extern "system" fn get_resource_allocation_info2(
    first: *mut c_void,
    second: *mut c_void,
    visible_mask: u32,
    count: u32,
    descs: *const ResourceDesc1,
    each: *mut AllocationInfo1,
) -> *mut [u64; 2] {
    let (this, ret) = DEVICE_VTABLE.this_and_ret(first, second);
    let ret = ret.cast::<[u64; 2]>();
    // SAFETY: the slot holds the native method with this signature.
    let original: GetResourceAllocationInfo = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_GET_RESOURCE_ALLOCATION_INFO))
    };
    let descs = if descs.is_null() {
        &[][..]
    } else {
        // SAFETY: the caller passes `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
    };
    let (mut end, mut alignment) = (0u64, 0u64);
    for (index, desc) in descs.iter().enumerate() {
        // SAFETY: one description, forwarded in the Windows register order.
        let native = unsafe { super::xbox_resources::windows_descs(&desc.desc, 1) };
        let mut info = [0u64; 2];
        // SAFETY: `info` has room for the result.
        unsafe {
            original(
                this,
                (&raw mut info).cast(),
                visible_mask,
                1,
                native.as_ptr().cast(),
            )
        };
        let [size, align] = info;
        let Some((offset, next)) = allocation_end(end, size, align) else {
            // Preserve the native invalid-size sentinel instead of overflowing.
            unsafe { ret.write([u64::MAX, align]) };
            record(
                Severity::Error,
                "native-allocation",
                format!("allocation info2 rejected descriptor {index}: {native:?}"),
            );
            return ret;
        };
        if !each.is_null() {
            // SAFETY: the caller passes room for `count` entries.
            unsafe {
                each.add(index).write(AllocationInfo1 {
                    offset,
                    alignment: align,
                    size,
                })
            };
        }
        end = next;
        alignment = alignment.max(align);
    }
    // SAFETY: the caller passes room for the result.
    let total = if alignment == 0 {
        end
    } else {
        end.checked_next_multiple_of(alignment).unwrap_or(u64::MAX)
    };
    unsafe { ret.write([total, alignment]) };
    ret
}

fn allocation_end(end: u64, size: u64, alignment: u64) -> Option<(u64, u64)> {
    if size == u64::MAX || size == 0 || !alignment.is_power_of_two() {
        return None;
    }
    let offset = end.checked_next_multiple_of(alignment)?;
    Some((offset, offset.checked_add(size)?))
}

#[cfg(test)]
#[test]
fn allocation_offsets_reject_invalid_native_sizes() {
    assert_eq!(allocation_end(65, 64, 64), Some((128, 192)));
    assert_eq!(allocation_end(0, u64::MAX, 65536), None);
    assert_eq!(allocation_end(u64::MAX - 1, 64, 64), None);
    assert_eq!(allocation_end(0, 64, 0), None);
}

unsafe extern "system" fn get_custom_heap_properties(
    first: *mut c_void,
    second: *mut c_void,
    node_mask: u32,
    heap_type: u32,
) -> *mut c_void {
    let (this, ret) = DEVICE_VTABLE.this_and_ret(first, second);
    // SAFETY: the slot holds the native method with this signature.
    let original: GetCustomHeapProperties = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_GET_CUSTOM_HEAP_PROPERTIES))
    };
    // SAFETY: arguments are forwarded with the Windows register order.
    unsafe { original(this, ret, node_mask, heap_type) }
}

/// `LUID` is 8 bytes, so the title expects it in `rax`.
unsafe extern "system" fn get_adapter_luid(this: *mut c_void) -> u64 {
    // SAFETY: the slot holds the native method with this signature.
    let original: GetAdapterLuid =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_GET_ADAPTER_LUID)) };
    let mut luid = 0;
    // SAFETY: `luid` is a writable 8-byte return slot.
    unsafe { original(this, &mut luid) };
    luid
}

unsafe extern "system" fn create_command_queue_x(
    this: *mut c_void,
    desc: *const super::queue::XboxQueueDesc,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if desc.is_null() {
        return windows_sys::Win32::Foundation::E_POINTER;
    }
    // SAFETY: the title passes a 16-byte Xbox queue descriptor.
    let desc = unsafe { desc.read() };
    record(
        Severity::Info,
        "d3d12",
        format!("CreateCommandQueueX {desc:?}"),
    );
    // SAFETY: `this` is the live native device behind the shadow vtable.
    unsafe { super::queue::create_native_queue_x(this, desc, out) }
}

/// Windows `D3D12_COMPUTE_PIPELINE_STATE_DESC`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ComputePipelineStateDesc {
    root_signature: *mut c_void,
    shader: *const u8,
    shader_length: usize,
    node_mask: u32,
    cached: *const c_void,
    cached_length: usize,
    flags: u32,
}

type CreateComputePipelineState = unsafe extern "system" fn(
    *mut c_void,
    *const ComputePipelineStateDesc,
    *const c_void,
    *mut *mut c_void,
) -> i32;

/// Does nothing and binds nothing, so it fits every root signature
/// (`shaders/null_cs.hlsl`, built with the Windows SDK `dxc -T cs_6_0`).
static NULL_COMPUTE_SHADER: &[u8] = include_bytes!("../../shaders/null_cs.dxil");

/// Title compute pipelines whose shaders Windows rejected and that run the
/// null shader instead.
static NULL_COMPUTE_PIPELINES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn is_xbox_bvh_shader(shader: &[u8]) -> bool {
    shader.starts_with(b"DXBC")
        && shader
            .windows(b"XboxBvhBuilder".len())
            .any(|name| name == b"XboxBvhBuilder")
}

fn null_compute_desc(title: ComputePipelineStateDesc) -> ComputePipelineStateDesc {
    ComputePipelineStateDesc {
        shader: NULL_COMPUTE_SHADER.as_ptr(),
        shader_length: NULL_COMPUTE_SHADER.len(),
        cached: std::ptr::null(),
        cached_length: 0,
        ..title
    }
}

/// shortcut: only the existing BVH startup fallback remains while RT is disabled; other console compute passes require native HLSL.
unsafe extern "system" fn create_compute_pipeline_state_x(
    this: *mut c_void,
    desc: *const ComputePipelineStateDesc,
    extension_count: u32,
    _extensions: *const c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if desc.is_null() {
        return windows_sys::Win32::Foundation::E_INVALIDARG;
    }
    // SAFETY: the slot holds the native CreateComputePipelineState.
    let create: CreateComputePipelineState = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_COMPUTE_PIPELINE_STATE))
    };
    static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let sequence = LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if sequence < 32 {
        // SAFETY: the descriptor pointer was checked above.
        let incoming = unsafe { &*desc };
        record(
            Severity::Info,
            "d3d12",
            format!(
                "CreateComputePipelineStateX #{sequence} code={:p} length={} enter",
                incoming.shader, incoming.shader_length
            ),
        );
        if sequence == 0
            && std::env::var_os("UNVI_DUMP_FIRST_COMPUTE").is_some()
            && !incoming.shader.is_null()
            && incoming.shader_length <= 16 * 1024 * 1024
        {
            // SAFETY: the title supplies the shader bytes for this pipeline.
            let bytes =
                unsafe { std::slice::from_raw_parts(incoming.shader, incoming.shader_length) };
            let dumped = std::fs::write("unvi-first-compute.dxbc", bytes).is_ok();
            record(
                Severity::Info,
                "d3d12",
                format!("first compute shader dumped: {dumped}"),
            );
        }
    }
    // SAFETY: the descriptor pointer was checked above.
    let title = unsafe { desc.read() };
    if !title.shader.is_null() && title.shader_length <= 16 * 1024 * 1024 {
        // SAFETY: the title supplies this many readable shader bytes.
        let bytes = unsafe { std::slice::from_raw_parts(title.shader, title.shader_length) };
        if is_xbox_bvh_shader(bytes) {
            // shortcut: retain the existing RT-disabled startup fallback until the title's raster-only path is established.
            let fallback = null_compute_desc(title);
            let hr = unsafe { create(this, &fallback, iid, out) };
            let count =
                NULL_COMPUTE_PIPELINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            record(
                Severity::Warning,
                "d3d12",
                format!("XboxBvhBuilder shader #{count} replaced with null compute -> {hr:#010x}"),
            );
            return hr;
        }
        if super::xbox_pipelines::has_xbox_shader_container(bytes) {
            if let Some(code) = unvi_shaders::generated::compute(bytes) {
                // The generated native program, under the title's root signature.
                let native = ComputePipelineStateDesc {
                    shader: code.as_ptr(),
                    shader_length: code.len(),
                    cached: std::ptr::null(),
                    cached_length: 0,
                    ..title
                };
                return unsafe { create(this, &native, iid, out) };
            }
            if !out.is_null() {
                unsafe { out.write(std::ptr::null_mut()) };
            }
            let id = unvi_shaders::fingerprint(bytes);
            let _ = unvi_shaders::capture::shader(6, bytes);
            if std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some() {
                record(
                    Severity::Info,
                    "native-pso-contract",
                    format!(
                        "compute {:016x}/{} root={:p} node={} flags={:#x} extensions={extension_count} out={out:p} code={:p} desc={desc:p}",
                        id.fnv1a64,
                        id.length,
                        title.root_signature,
                        title.node_mask,
                        title.flags,
                        title.shader
                    ),
                );
            }
            record(
                Severity::Warning,
                "d3d12",
                format!(
                    "compute shader {:016x}/{} requires native HLSL; rejected before driver",
                    id.fnv1a64, id.length,
                ),
            );
            return windows_sys::Win32::Foundation::E_NOTIMPL;
        }
    }
    // SAFETY: the description starts with the Windows compute layout.
    let hr = unsafe { create(this, desc, iid, out) };
    if sequence < 32 {
        record(
            Severity::Info,
            "d3d12",
            format!("CreateComputePipelineStateX #{sequence} -> {hr:#010x}"),
        );
    }
    if hr >= 0 {
        return hr;
    }
    dump_rejected_shader(title.shader, title.shader_length, hr);
    record(
        Severity::Warning,
        "d3d12",
        format!(
            "CreateComputePipelineStateX extensions={extension_count} rejected ({hr:#010x}); no replacement"
        ),
    );
    hr
}

#[cfg(test)]
mod xbox_shader_tests {
    use super::is_xbox_bvh_shader;

    #[test]
    fn only_xbox_bvh_builder_bytecode_is_suppressed() {
        assert!(is_xbox_bvh_shader(
            b"DXBC\0XboxBvhBuilder\\InitPartitionedHeaders"
        ));
        assert!(!is_xbox_bvh_shader(b"DXBC\0other_compute_shader"));
        assert!(!is_xbox_bvh_shader(b"other\0XboxBvhBuilder"));
    }
}

/// Writes a shader Windows rejected to `unvi-rejected-<n>.dxbc` in the
/// working directory, for offline inspection.
fn dump_rejected_shader(code: *const u8, length: usize, hr: i32) {
    use std::sync::atomic::{AtomicU32, Ordering};
    const MAX_DUMPS: u32 = 8;
    static DUMPS: AtomicU32 = AtomicU32::new(0);
    let index = DUMPS.fetch_add(1, Ordering::Relaxed);
    if code.is_null() || index >= MAX_DUMPS {
        return;
    }
    // SAFETY: the title passes `length` readable bytecode bytes.
    let bytes = unsafe { std::slice::from_raw_parts(code, length) };
    let path = format!("unvi-rejected-{index}.dxbc");
    let written = std::fs::write(&path, bytes).is_ok();
    record(
        Severity::Warning,
        "d3d12",
        format!("rejected shader ({length} bytes, {hr:#010x}) dumped to {path}: {written}"),
    );
}

/// shortcut: Windows drivers keep caches coherent, so Xbox flushes are dropped; add UAV/aliasing barriers if GPU results show stale data.
pub(super) unsafe extern "system" fn list_flush(
    _this: *mut c_void,
    flags: u32,
    extra: u32,
    _start: u64,
    _size: u64,
) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        record(
            Severity::Info,
            "d3d12",
            format!(
                "Xbox list flush dropped (flags {flags:#x}, {extra:#x}); further ones are silent"
            ),
        );
    }
}

/// Xbox pipeline creators of unknown description, `(desc, iid, out)`; the
/// title goes without the pipeline when they fail.
const SLOT_UNKNOWN_PIPELINE_A: usize = 57;
const SLOT_UNKNOWN_PIPELINE_B: usize = 67;
/// Xbox debug error filter setting.
const SLOT_SET_DEBUG_ERROR_FILTER_X: usize = 69;

const LIFETIME_TRACKER_IID: super::Guid = super::Guid {
    data1: 0x3fd0_3d36,
    data2: 0x4eb1,
    data3: 0x424a,
    data4: [0xa5, 0x82, 0x49, 0x4e, 0xcb, 0x8b, 0xa8, 0x13],
};

/// DXGI asks the same device for a Windows lifetime tracker at slot 57.
unsafe extern "system" fn lifetime_tracker_or_pipeline(
    this: *mut c_void,
    desc: *const c_void,
    iid: *const super::Guid,
    out: *mut *mut c_void,
) -> i32 {
    if !iid.is_null() && unsafe { iid.read_unaligned() } == LIFETIME_TRACKER_IID {
        type Create = unsafe extern "system" fn(
            *mut c_void,
            *const c_void,
            *const super::Guid,
            *mut *mut c_void,
        ) -> i32;
        let create: Create = unsafe {
            std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_UNKNOWN_PIPELINE_A))
        };
        let hr = unsafe { create(this, desc, iid, out) };
        record(
            Severity::Info,
            "native-present",
            format!("native CreateLifetimeTracker -> {hr:#010x}"),
        );
        return hr;
    }
    unsafe { unknown_pipeline(this, desc, iid.cast(), out) }
}

/// shortcut: fails without a pipeline; decode the description when a missing pass shows.
unsafe extern "system" fn unknown_pipeline(
    _this: *mut c_void,
    desc: *const c_void,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    record(
        Severity::Warning,
        "d3d12",
        format!("unknown pipeline creator desc={desc:p} (not created)"),
    );
    // Diagnostic: the first descriptions' leading words and the interface asked for.
    static DUMPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if !desc.is_null() && DUMPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
        // SAFETY: the title passes a readable description of at least these words.
        let words = unsafe { desc.cast::<[u64; 4]>().read_unaligned() };
        let iid = (!_iid.is_null()).then(|| unsafe { _iid.cast::<super::Guid>().read_unaligned() });
        // SAFETY: words 1 and 3 are title pointers in every observed description.
        let at = |word: u64| unsafe { (word as *const [u8; 32]).read_unaligned() };
        record(
            Severity::Info,
            "d3d12",
            format!(
                "unknown pipeline desc words={words:x?} iid={iid:x?} at1={:02x?} at3={:02x?}",
                at(words[1]),
                at(words[3])
            ),
        );
    }
    windows_sys::Win32::Foundation::E_NOTIMPL
}

unsafe extern "system" fn set_debug_error_filter_x() -> i32 {
    0
}

/// shortcut: frame pacing is accepted without effect, drive it from the DXGI present path once it exists.
unsafe extern "system" fn set_frame_interval_x(
    _this: *mut c_void,
    output: *mut c_void,
    interval_us: u32,
    intervals_to_wait: u32,
    flags: u32,
) -> i32 {
    super::xbox_frames::set_interval(interval_us);
    record(
        Severity::Info,
        "d3d12",
        format!(
            "SetFrameIntervalX output={output:p} interval={interval_us}us wait={intervals_to_wait} flags={flags:#x}"
        ),
    );
    0
}

/// shortcut: frame events are accepted without effect, signal them from the DXGI present path once it exists.
unsafe extern "system" fn schedule_frame_event_x(
    _this: *mut c_void,
    kind: u32,
    period_offset: u64,
    bitmap: u64,
    flags: u32,
) -> i32 {
    record(
        Severity::Warning,
        "d3d12",
        format!(
            "ScheduleFrameEventX kind={kind} offset={period_offset:#x} bitmap={bitmap:#x} flags={flags:#x} (no effect)"
        ),
    );
    0
}

unsafe extern "system" fn create_command_list_x(
    this: *mut c_void,
    desc: *const XboxCommandListDesc,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if desc.is_null() || out.is_null() {
        return windows_sys::Win32::Foundation::E_POINTER;
    }
    // SAFETY: the title passes a 16-byte descriptor.
    let desc = unsafe { desc.read() };
    // SAFETY: slot 12 of the native device is CreateCommandList.
    let create: CreateCommandList =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_COMMAND_LIST)) };
    // SAFETY: the allocator was created by the native device with a matching type.
    let hr = unsafe {
        create(
            this,
            0,
            desc.kind,
            allocator,
            pipeline,
            &super::commands::GRAPHICS_LIST_IID,
            out,
        )
    };
    record(
        Severity::Info,
        "d3d12",
        format!("CreateCommandListX {desc:?} -> {hr:#010x}"),
    );
    if hr >= 0 {
        // SAFETY: success stored a live native command list.
        unsafe { install_list_shims(*out) };
    }
    hr
}

/// Both Xbox `CreateCommandListX` and the inherited native `CreateCommandList`
/// must return a list with the Xbox vtable. The title calls console-only
/// methods on lists created through either entry point.
/// Gives a command list the Xbox vtable if it was created through an entry point
/// that does not install it; lists that already have it are left unchanged.
///
/// # Safety
/// `list` is null or a live native graphics command list.
/// The native (Windows-numbered) method `slot` of a title command list, bypassing the
/// console-layout shadow the title itself calls through.
///
/// # Safety
/// `list` is a live native list given to the title.
pub unsafe fn native_list_method(list: *mut c_void, slot: usize) -> usize {
    unsafe { ensure_list_shims(list) };
    LIST_VTABLE.native_slot(list, slot)
}

pub unsafe fn ensure_list_shims(list: *mut c_void) {
    if !list.is_null() && LIST_VTABLE.try_native_slot(list, 0).is_none() {
        // The runtime restores its own vtable on some list transitions, so this recurs.
        static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            record(
                Severity::Info,
                "d3d12",
                format!("Xbox list methods installed late on {list:p}"),
            );
        }
        unsafe { install_list_shims(list) };
    }
}

unsafe fn install_list_shims(list: *mut c_void) {
    // SAFETY: the caller provides a live native graphics command list.
    unsafe {
        LIST_VTABLE.install(
            list,
            super::xbox_lists::SHARED_LIST_SLOTS,
            &super::xbox_lists::overrides(),
        )
    };
}

unsafe extern "system" fn create_command_list_inherited(
    this: *mut c_void,
    node_mask: u32,
    kind: u32,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    _iid: *const super::Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return windows_sys::Win32::Foundation::E_POINTER;
    }
    // SAFETY: device slot 12 is the inherited Windows CreateCommandList.
    let create: CreateCommandList =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_COMMAND_LIST)) };
    // SAFETY: the native interface has the same argument order; request a
    // Windows command list and install the Xbox methods before returning it.
    let hr = unsafe {
        create(
            this,
            node_mask,
            kind,
            allocator,
            pipeline,
            &super::commands::GRAPHICS_LIST_IID,
            out,
        )
    };
    if hr >= 0 {
        // SAFETY: the call wrote a valid native list on success.
        unsafe { install_list_shims(*out) };
    }
    static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
        record(
            Severity::Info,
            "d3d12",
            format!("inherited CreateCommandList kind={kind} -> {hr:#010x}"),
        );
    }
    hr
}

/// Points `device` at the shared device shadow vtable.
///
/// # Safety
/// `device` must be a live Windows `ID3D12Device11` created by this process.
pub unsafe fn install_device_shims(device: *mut c_void) {
    // SAFETY: forwarded from the caller; ID3D12Device11 has 86 slots.
    unsafe {
        DEVICE_VTABLE.install(
            device,
            SHARED_DEVICE_SLOTS,
            &[
                (
                    SLOT_CREATE_COMMAND_LIST,
                    create_command_list_inherited as usize,
                ),
                (
                    10,
                    super::xbox_pipelines::create_graphics_pipeline_state as usize,
                ),
                (16, super::xbox_pipelines::create_root_signature as usize),
                (
                    20,
                    super::xbox_resources::trace_create_rtv as *const () as usize,
                ),
                (
                    17,
                    super::native_constants::create_constant_buffer_view as *const () as usize,
                ),
                (
                    SLOT_CREATE_DESCRIPTOR_HEAP,
                    super::xbox_descriptors::create_descriptor_heap as usize,
                ),
                (
                    18,
                    super::xbox_descriptors::create_shader_resource_view as *const () as usize,
                ),
                (
                    21,
                    super::xbox_descriptors::create_depth_stencil_view as *const () as usize,
                ),
                (
                    23,
                    super::xbox_descriptors::copy_descriptors as *const () as usize,
                ),
                (
                    24,
                    super::xbox_descriptors::copy_descriptors_simple as *const () as usize,
                ),
                (
                    15,
                    super::xbox_descriptors::descriptor_increment as *const () as usize,
                ),
                (
                    SLOT_GET_RESOURCE_ALLOCATION_INFO,
                    get_resource_allocation_info as usize,
                ),
                (
                    SLOT_GET_CUSTOM_HEAP_PROPERTIES,
                    get_custom_heap_properties as usize,
                ),
                // Keep the Windows ABI for DXGI's GetAdapterLuid call.
                // shortcut: any title caller of the 8-byte C return form
                // must be redirected at its verified engine callsite.
                (SLOT_CREATE_COMMAND_QUEUE_X, create_command_queue_x as usize),
                (SLOT_CREATE_COMMAND_LIST_X, create_command_list_x as usize),
                (
                    super::xbox_signatures::SLOT_CREATE_COMMAND_SIGNATURE,
                    super::xbox_signatures::create_command_signature as usize,
                ),
                (
                    super::xbox_samplers::SLOT_CREATE_SAMPLER_X,
                    super::xbox_samplers::create_sampler_x as usize,
                ),
                (
                    SLOT_CREATE_COMPUTE_PIPELINE_STATE_X,
                    create_compute_pipeline_state_x as usize,
                ),
                (
                    super::xbox_views::SLOT_CREATE_UNORDERED_ACCESS_VIEW,
                    super::xbox_views::create_unordered_access_view as usize,
                ),
                (
                    SLOT_CREATE_SHADER_RESOURCE_VIEW_X,
                    super::xbox_views::create_shader_resource_view_x as usize,
                ),
                (
                    SLOT_CREATE_UNORDERED_ACCESS_VIEW_X,
                    super::xbox_views::create_unordered_access_view_x as usize,
                ),
                (
                    SLOT_CREATE_COMMITTED_RESOURCE_X,
                    super::xbox_resources::create_committed_resource_x as usize,
                ),
                (
                    SLOT_CREATE_COMMITTED_RESOURCE3,
                    super::xbox_resources::create_committed_resource3 as usize,
                ),
                (
                    SLOT_UNKNOWN_PIPELINE_A,
                    lifetime_tracker_or_pipeline as *const () as usize,
                ),
                (SLOT_UNKNOWN_PIPELINE_B, unknown_pipeline as usize),
                (
                    SLOT_SET_DEBUG_ERROR_FILTER_X,
                    set_debug_error_filter_x as usize,
                ),
                (
                    super::xbox_resources::SLOT_REGISTER_PAGE_POOL_X,
                    super::xbox_resources::register_page_pool_x as usize,
                ),
                (
                    super::xbox_resources::SLOT_UNREGISTER_PAGE_POOL_X,
                    super::xbox_resources::unregister_page_pool_x as usize,
                ),
                (SLOT_SET_FRAME_INTERVAL_X, set_frame_interval_x as usize),
                (SLOT_SCHEDULE_FRAME_EVENT_X, schedule_frame_event_x as usize),
                (
                    super::xbox_frames::SLOT_WAIT_FRAME_EVENT_X,
                    super::xbox_frames::wait_frame_event_x as usize,
                ),
                (
                    super::xbox_frames::SLOT_GET_FRAME_STATISTICS_X,
                    super::xbox_frames::get_frame_statistics_x as usize,
                ),
                (
                    SLOT_GET_RESOURCE_ALLOCATION_INFO2,
                    get_resource_allocation_info2 as usize,
                ),
                (
                    super::xbox_pipelines::SLOT_CREATE_PIPELINE_STATE_X,
                    super::xbox_pipelines::create_pipeline_state_x as usize,
                ),
                (
                    SLOT_CREATE_PLACED_RESOURCE_X,
                    super::xbox_resources::create_placed_resource_x as usize,
                ),
            ],
        )
    };
    record(
        Severity::Info,
        "d3d12",
        format!("device {device:p} uses shadow vtable"),
    );
}
