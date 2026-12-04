//! Xbox resource creation mapped onto native committed resources.
//!
//! Xbox places resources at title-chosen GPU virtual addresses inside XMem
//! memory. Windows cannot place a resource at an arbitrary address, so each
//! request becomes a committed resource in a default heap, registered under
//! the requested address so later address-based calls can find it. CPU
//! writes to that address do not reach the GPU yet.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::E_POINTER;

use super::Guid;
use super::com::OwnedInterface;
use super::xbox_abi::{DEVICE_VTABLE, ShadowVtable};

#[path = "buffer_upload.rs"]
pub(super) mod buffer_upload;

/// Windows `ID3D12Device::CreateCommittedResource`.
const SLOT_CREATE_COMMITTED_RESOURCE: usize = 27;
/// Native `ID3D12Resource2` methods: the base interface through GetHeapProperties (14),
/// GetProtectedResourceSession (15) and GetDesc1 (16), which the runtime itself calls.
const RESOURCE_SLOTS: usize = 17;
const SLOT_RESOURCE_GET_DESC: usize = 10;

const D3D12_HEAP_TYPE_DEFAULT: u32 = 1;
const D3D12_RESOURCE_STATE_COMMON: u32 = 0;
const D3D12_RESOURCE_STATE_RENDER_TARGET: u32 = 4;
const D3D12_RESOURCE_DIMENSION_BUFFER: u32 = 1;
const D3D12_TEXTURE_LAYOUT_UNKNOWN: u32 = 0;
const D3D12_TEXTURE_LAYOUT_ROW_MAJOR: u32 = 1;
/// Resource flags defined by the Windows SDK; higher bits are Xbox-only.
const WINDOWS_RESOURCE_FLAGS: u32 = 0x3FF;
/// Heap flags defined by the Windows SDK, without `ALLOW_DISPLAY`: Xbox
/// back buffers ask for it, Windows presents through a DXGI swap chain.
const WINDOWS_HEAP_FLAGS: u32 = 0x1FFF & !0x8;

const IID_ID3D12_RESOURCE: Guid = Guid {
    data1: 0x6964_42be,
    data2: 0xa72e,
    data3: 0x4059,
    data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
};

/// Windows SDK `D3D12_RESOURCE_DESC`; the title's descriptor starts with it.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct ResourceDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

impl ResourceDesc {
    pub(super) fn format(&self) -> u32 {
        self.format
    }

    pub(super) fn dimension(&self) -> u32 {
        self.dimension
    }

    pub(super) fn array_size(&self) -> u16 {
        self.depth_or_array_size
    }

    pub(super) fn mip_levels(&self) -> u16 {
        self.mip_levels
    }

    pub(super) fn supports_shadow_srv(
        &self,
        format: u32,
        dimension: u32,
        first_mip: u32,
        mip_count: u32,
        first_slice: u32,
        slice_count: u32,
    ) -> bool {
        let slices_match = match (self.dimension, dimension) {
            (2, 2) | (3, 4) => {
                self.depth_or_array_size == 1 && first_slice == 0 && slice_count == 1
            }
            (3, 5) => {
                slice_count != 0
                    && first_slice
                        .checked_add(slice_count)
                        .is_some_and(|end| end <= u32::from(self.depth_or_array_size))
            }
            _ => false,
        };
        slices_match
            && self.sample_count == 1
            && self.format == format
            && mip_count != 0
            && first_mip
                .checked_add(mip_count)
                .is_some_and(|end| end <= u32::from(self.mip_levels))
    }

    /// Native depth-stencil resources never allow unordered access.
    pub(super) fn depth_without_unordered_access(&self) -> bool {
        self.flags & 2 != 0 && self.flags & 4 == 0
    }

    pub(super) fn rgba8_plane_size(&self) -> Option<(u32, u32)> {
        let width = u32::try_from(self.width).ok()?;
        (self.dimension == 3
            && width > 0
            && self.height > 0
            && self.depth_or_array_size == 1
            && self.mip_levels == 1
            && self.format == 28
            && self.sample_count == 1
            && self.flags & 1 != 0)
            .then_some((width, self.height))
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct HeapProperties {
    kind: u32,
    cpu_page_property: u32,
    memory_pool_preference: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
}

type CreateCommittedResource = unsafe extern "system" fn(
    *mut c_void,
    *const HeapProperties,
    u32,
    *const ResourceDesc,
    u32,
    *const c_void,
    *const Guid,
    *mut *mut c_void,
) -> i32;

type GetDesc = unsafe extern "system" fn(*mut c_void, *mut ResourceDesc) -> *mut ResourceDesc;

static RESOURCE_VTABLE: ShadowVtable = ShadowVtable::new();

/// Description of any native resource, shimmed or not.
///
/// # Safety
/// `resource` must be null or a live `ID3D12Resource`.
pub(super) unsafe fn describe_native_resource(resource: *mut c_void) -> Option<ResourceDesc> {
    if resource.is_null() {
        return None;
    }
    let method = RESOURCE_VTABLE
        .try_native_slot(resource, SLOT_RESOURCE_GET_DESC)
        .unwrap_or_else(|| unsafe {
            *(*resource.cast::<*const usize>()).add(SLOT_RESOURCE_GET_DESC)
        });
    let get_desc: GetDesc = unsafe { std::mem::transmute(method) };
    let mut desc = std::mem::MaybeUninit::<ResourceDesc>::uninit();
    unsafe { get_desc(resource, desc.as_mut_ptr()) };
    Some(unsafe { desc.assume_init() })
}

/// # Safety
/// resource must be a live interface passed by the title, not a GPU address.
pub(super) unsafe fn describe_title_resource(resource: *mut c_void) -> Option<ResourceDesc> {
    if resource.is_null() {
        return None;
    }
    let method = RESOURCE_VTABLE.try_native_slot(resource, SLOT_RESOURCE_GET_DESC)?;
    let get_desc: GetDesc = unsafe { std::mem::transmute(method) };
    let mut desc = std::mem::MaybeUninit::<ResourceDesc>::uninit();
    unsafe { get_desc(resource, desc.as_mut_ptr()) };
    Some(unsafe { desc.assume_init() })
}

struct Placement {
    base: u64,
    shadow_address: AtomicU64,
    native_buffer_address: AtomicU64,
    desc: ResourceDesc,
    initial_layout: Option<u32>,
    live: Mutex<bool>,
}

// Key by native resource identity so overlapping title addresses are not overwritten.
static PLACED: Mutex<BTreeMap<usize, Arc<Placement>>> = Mutex::new(BTreeMap::new());

fn observed_render_target_layout(desc: &ResourceDesc, layout: u32) -> Option<u32> {
    (desc.rgba8_plane_size() == Some((3840, 2160))
        && desc.sample_quality == 0
        && desc.layout == 0
        && matches!(
            (desc.flags, layout),
            (0x00300001, 6) | (0x00c00001, u32::MAX)
        ))
    .then_some(layout)
}

/// Identify only the two render targets whose original constructors produced error 538.
pub(super) fn observed_render_target(resource: usize) -> Option<u32> {
    let placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
    let placement = placed.get(&resource)?;
    observed_render_target_layout(&placement.desc, placement.initial_layout?)
}

struct DepthCompanion(OwnedInterface);
// SAFETY: native D3D12 resources are free-threaded; the registry owns their references.
unsafe impl Send for DepthCompanion {}
static DEPTH_COMPANIONS: Mutex<BTreeMap<usize, DepthCompanion>> = Mutex::new(BTreeMap::new());

pub(super) fn depth_companion(resource: *mut c_void) -> Option<OwnedInterface> {
    DEPTH_COMPANIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(resource as usize))
        .map(|entry| entry.0.clone())
}

fn placement_offset(base: u64, desc: &ResourceDesc, address: u64) -> Option<u64> {
    let offset = address.checked_sub(base)?;
    if desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        (offset < desc.width).then_some(offset)
    } else {
        // shortcut: the title's texture allocation extent is not its pixel width;
        // accept only exact addresses until texture alias layouts are established.
        (offset == 0).then_some(0)
    }
}

fn buffer_alias_offset(placement: &Placement, address: u64) -> Option<u64> {
    let base = placement.native_buffer_address.load(Ordering::Acquire);
    (base != 0 && placement.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
        .then(|| placement_offset(base, &placement.desc, address))
        .flatten()
}

pub(super) struct ResolvedResource {
    pub resource: OwnedInterface,
    pub offset: u64,
    pub buffer_size: Option<u64>,
    pub shadow_alias: bool,
}

/// Resolve only an unambiguous address; hold a COM reference through view creation.
pub(super) fn resource_at(gpu_va: u64) -> Option<ResolvedResource> {
    let (identity, placement, offset, shadow_alias) = {
        let placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
        // shortcut: scan live placements until a title address interval index is needed.
        let mut candidate = None;
        for (&identity, placement) in placed.iter() {
            let original = placement_offset(placement.base, &placement.desc, gpu_va);
            let native = buffer_alias_offset(placement, gpu_va);
            if original.zip(native).is_some_and(|(a, b)| a != b) {
                return None;
            }
            let shadow_alias = original.is_none()
                && gpu_va != 0
                && placement.shadow_address.load(Ordering::Acquire) == gpu_va;
            let Some(offset) = original.or(native).or_else(|| shadow_alias.then_some(0)) else {
                continue;
            };
            if candidate.is_some() {
                return None;
            }
            candidate = Some((identity, Arc::clone(placement), offset, shadow_alias));
        }
        candidate?
    };
    let live = placement
        .live
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !*live {
        return None;
    }
    // The title's Release shim uses the same per-resource lock.
    let resource = unsafe { OwnedInterface::retain(NonNull::new(identity as *mut c_void)?) };
    Some(ResolvedResource {
        resource,
        offset,
        buffer_size: (placement.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
            .then_some(placement.desc.width),
        shadow_alias,
    })
}

pub(super) fn registered_address(gpu_va: u64) -> bool {
    PLACED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .any(|placement| {
            placement_offset(placement.base, &placement.desc, gpu_va).is_some()
                || (gpu_va != 0 && placement.shadow_address.load(Ordering::Acquire) == gpu_va)
                || buffer_alias_offset(placement, gpu_va).is_some()
        })
}

unsafe extern "system" fn release_resource(this: *mut c_void) -> u32 {
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(RESOURCE_VTABLE.native_slot(this, 2)) };
    let placement = PLACED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(this as usize))
        .cloned();
    let Some(placement) = placement else {
        let remaining = unsafe { super::texture_map::release_with_shadow(this, release) };
        if remaining == 0 {
            DEPTH_COMPANIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(this as usize));
        }
        return remaining;
    };
    let mut live = placement
        .live
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let remaining = unsafe { super::texture_map::release_with_shadow(this, release) };
    if remaining == 0 {
        *live = false;
        DEPTH_COMPANIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(this as usize));
        let mut placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
        if placed
            .get(&(this as usize))
            .is_some_and(|current| Arc::ptr_eq(current, &placement))
        {
            placed.remove(&(this as usize));
        }
    }
    remaining
}

/// Converts the title's descriptor to one the Windows runtime accepts.
fn windows_desc(desc: &ResourceDesc) -> ResourceDesc {
    let layout = if desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        D3D12_TEXTURE_LAYOUT_ROW_MAJOR
    } else {
        // Xbox tiling modes have no Windows equivalent; let the driver choose.
        D3D12_TEXTURE_LAYOUT_UNKNOWN
    };
    ResourceDesc {
        alignment: 0,
        layout,
        format: super::xbox_formats::resource_format(desc.format),
        flags: super::xbox_formats::resource_flags(desc.flags & WINDOWS_RESOURCE_FLAGS),
        ..*desc
    }
}

pub(super) fn depth_pair_enabled() -> bool {
    std::env::var_os("UNVI_DEPTH_PAIR_DIAGNOSTIC").is_some_and(|value| value == "1")
}

fn depth_query_frames(base: usize, frames: &[usize]) -> bool {
    let has = |rva| {
        frames
            .iter()
            .any(|&frame| frame.checked_sub(base) == Some(rva))
    };
    base != 0
        && (has(0x344188) || has(0x344145))
        && has(0x51fbdb5)
        && has(0x164dee)
        && has(0x1edb9ae)
}

/// The captured allocation originates from the depth/UAV constructor, not
/// another texture with coincidentally identical dimensions and flags.
pub(super) fn depth_query_origin() -> bool {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    let mut frames = [0usize; 24];
    let count = unsafe {
        RtlCaptureStackBackTrace(
            0,
            frames.len() as u32,
            frames.as_mut_ptr().cast(),
            std::ptr::null_mut(),
        )
    } as usize;
    depth_query_frames(base, &frames[..count])
}

/// Only the captured depth/stencil resource with a scalar UAV consumer.
pub(super) fn depth_pair_descs(desc: &ResourceDesc) -> Option<[ResourceDesc; 2]> {
    if desc.dimension != 3
        || desc.width != 2560
        || desc.height != 1440
        || desc.depth_or_array_size != 1
        || desc.mip_levels != 1
        || desc.format != 19
        || desc.sample_count != 1
        || desc.sample_quality != 0
        || desc.flags != 0x80300006
    {
        return None;
    }
    let native = windows_desc(desc);
    Some([
        ResourceDesc { flags: 2, ..native },
        ResourceDesc {
            format: 41,
            flags: 4,
            ..native
        },
    ])
}

/// The actual placed depth surface in v44 has native flags 2, not 6.
pub(super) fn depth_view_candidate(desc: &ResourceDesc) -> bool {
    desc.flags == 2
        && depth_pair_descs(&ResourceDesc {
            flags: 0x80300006,
            ..*desc
        })
        .is_some()
}

/// Allocate the independent scalar only when a verified depth UAV constructor
/// actually requests it. The caller must establish the constructor provenance.
/// # Safety
/// Both interfaces are live and belong to the same native device.
pub(super) unsafe fn create_depth_companion_for_view(
    device: *mut c_void,
    resource: *mut c_void,
) -> Result<OwnedInterface, i32> {
    let desc = unsafe { describe_title_resource(resource) }
        .ok_or(windows_sys::Win32::Foundation::E_INVALIDARG)?;
    if !depth_view_candidate(&desc) {
        return Err(windows_sys::Win32::Foundation::E_INVALIDARG);
    }
    let scalar_desc = depth_pair_descs(&ResourceDesc {
        flags: 0x80300006,
        ..desc
    })
    .unwrap()[1];
    let mut companions = DEPTH_COMPANIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = companions.get(&(resource as usize)) {
        return Ok(existing.0.clone());
    }
    let heap = HeapProperties {
        kind: D3D12_HEAP_TYPE_DEFAULT,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    };
    let create: CreateCommittedResource = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(device, SLOT_CREATE_COMMITTED_RESOURCE))
    };
    let mut out = std::ptr::null_mut();
    let hr = unsafe {
        create(
            device,
            &heap,
            0,
            &scalar_desc,
            D3D12_RESOURCE_STATE_COMMON,
            std::ptr::null(),
            &IID_ID3D12_RESOURCE,
            &mut out,
        )
    };
    let scalar = unsafe { OwnedInterface::from_output(hr, out) }?;
    record(
        Severity::Info,
        "native-depth",
        format!(
            "allocated native depth pair primary={resource:p} scalar={:p}",
            scalar.as_ptr()
        ),
    );
    companions.insert(resource as usize, DepthCompanion(scalar.clone()));
    Ok(scalar)
}

fn display_initial_state(
    heap: &HeapProperties,
    heap_flags: u32,
    desc: &ResourceDesc,
    layout: u32,
) -> u32 {
    // The observed title display surfaces are first used as RTVs. This is
    // not a numeric Xbox-to-Windows enhanced layout conversion.
    if heap.kind == D3D12_HEAP_TYPE_DEFAULT
        && heap_flags & 8 != 0
        && layout == 3
        && desc.dimension == 3
        && desc.format == 28
        && desc.depth_or_array_size == 1
        && desc.mip_levels == 1
        && desc.sample_count == 1
        && desc.flags & 5 == 5
        && desc.flags & 2 == 0
    {
        D3D12_RESOURCE_STATE_RENDER_TARGET
    } else {
        D3D12_RESOURCE_STATE_COMMON
    }
}

/// Windows allocation queries preserve the title's explicit small texture alignment.
///
/// shortcut: assumes the title's array stride is the 56-byte Windows layout, verify when a caller passes more than one descriptor.
///
/// # Safety
/// `descs` must point to `count` descriptors.
pub(super) unsafe fn windows_descs(descs: *const ResourceDesc, count: u32) -> Vec<ResourceDesc> {
    // SAFETY: forwarded from the caller.
    unsafe { std::slice::from_raw_parts(descs, count as usize) }
        .iter()
        .map(|desc| {
            let mut native = windows_desc(desc);
            if desc.alignment == 0x1000 && desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER {
                native.alignment = desc.alignment;
            }
            native
        })
        .collect()
}

/// Creates a native committed resource for a title descriptor and hands it
/// to the title behind the resource shadow vtable.
///
/// # Safety
/// `this` must be the native device and `out` a writable interface slot.
unsafe fn create_committed(
    this: *mut c_void,
    heap: &HeapProperties,
    heap_flags: u32,
    desc: &ResourceDesc,
    initial_state: u32,
    clear: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    let native = windows_desc(desc);
    // Optimized clear values are only valid for render targets and depth.
    let clear = if desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        std::ptr::null()
    } else {
        clear
    };
    // `D3D12_CLEAR_VALUE` is 20 bytes and starts with its format.
    let native_clear = unsafe { super::xbox_formats::translated::<20>(clear.cast()) };
    let clear = native_clear
        .as_ref()
        .map_or(clear, |value| value.as_ptr().cast());
    // SAFETY: slot 27 of the native device is CreateCommittedResource.
    let create: CreateCommittedResource = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_COMMITTED_RESOURCE))
    };
    // SAFETY: every pointer argument references valid local or title data.
    let hr = unsafe {
        create(
            this,
            heap,
            heap_flags & WINDOWS_HEAP_FLAGS,
            &native,
            initial_state,
            clear,
            &IID_ID3D12_RESOURCE,
            out,
        )
    };
    if hr >= 0 {
        // SAFETY: success stored a live native resource.
        unsafe { install_resource_shims(*out) };
    }
    hr
}

/// Xbox `CreatePlacedResourceX(gpu_va, desc, initial_layout, clear, iid, out)`.
///
/// shortcut: backs every request with a new committed resource and drops `gpu_va`, map XMem ranges to resources once CPU data must reach the GPU.
pub(super) unsafe extern "system" fn create_placed_resource_x(
    this: *mut c_void,
    gpu_va: u64,
    desc: *const ResourceDesc,
    initial_layout: u32,
    clear: *const c_void,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if desc.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the title passes a descriptor that starts with D3D12_RESOURCE_DESC.
    let desc = unsafe { desc.read() };
    let heap = HeapProperties {
        kind: D3D12_HEAP_TYPE_DEFAULT,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 0,
        visible_node_mask: 0,
    };
    // SAFETY: forwarded from the caller.
    let hr = unsafe {
        create_committed(
            this,
            &heap,
            0,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            clear,
            out,
        )
    };
    let resource = if hr >= 0 {
        unsafe { *out }
    } else {
        std::ptr::null_mut()
    };
    record(
        Severity::Info,
        "d3d12",
        format!(
            "CreatePlacedResourceX va={gpu_va:#x} layout={initial_layout:#x} state=0x0 {desc:?} -> {hr:#010x} resource={resource:p}"
        ),
    );
    if hr >= 0 {
        PLACED
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            // SAFETY: success stored a live native resource.
            .insert(
                unsafe { *out } as usize,
                Arc::new(Placement {
                    base: gpu_va,
                    shadow_address: AtomicU64::new(0),
                    native_buffer_address: AtomicU64::new(0),
                    desc,
                    initial_layout: Some(initial_layout),
                    live: Mutex::new(true),
                }),
            );
    }
    hr
}

/// Reads the title's heap properties and descriptor for the committed paths.
///
/// # Safety
/// Non-null pointers must reference the Windows-compatible layouts.
unsafe fn read_committed_args(
    heap: *const HeapProperties,
    desc: *const ResourceDesc,
    out: *mut *mut c_void,
) -> Option<(HeapProperties, ResourceDesc)> {
    if heap.is_null() || desc.is_null() || out.is_null() {
        return None;
    }
    // SAFETY: checked non-null; Xbox shares the Windows layouts here.
    Some(unsafe { (heap.read(), desc.read()) })
}

/// Xbox `CreateCommittedResourceX`: the Windows arguments, whose descriptor
/// adds DCC options the Windows runtime has no use for.
pub(super) unsafe extern "system" fn create_committed_resource_x(
    this: *mut c_void,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    // SAFETY: forwarded from the caller.
    let Some((heap, desc)) = (unsafe { read_committed_args(heap, desc, out) }) else {
        return E_POINTER;
    };
    // SAFETY: forwarded from the caller.
    let hr = unsafe {
        create_committed(
            this,
            &heap,
            heap_flags,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            clear,
            out,
        )
    };
    let resource = if hr >= 0 {
        unsafe { *out }
    } else {
        std::ptr::null_mut()
    };
    record(
        Severity::Info,
        "d3d12",
        format!(
            "CreateCommittedResourceX {heap:?} flags={heap_flags:#x} original_state={state:#x} state=0x0 {desc:?} -> {hr:#010x} resource={resource:p}"
        ),
    );
    hr
}

/// Enhanced-barrier `CreateCommittedResource3(heap, heap_flags, desc1,
/// initial_layout, clear, protected_session, castable_count, castable,
/// iid, out)`.
#[allow(clippy::too_many_arguments)] // the method's own arguments
pub(super) unsafe extern "system" fn create_committed_resource3(
    this: *mut c_void,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    initial_layout: u32,
    clear: *const c_void,
    _protected: *mut c_void,
    _castable_count: u32,
    _castable: *const u32,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    // SAFETY: forwarded from the caller; desc1 starts with the Windows desc.
    let Some((heap, desc)) = (unsafe { read_committed_args(heap, desc, out) }) else {
        return E_POINTER;
    };
    // SAFETY: forwarded from the caller.
    let initial_state = display_initial_state(&heap, heap_flags, &desc, initial_layout);
    let hr = unsafe { create_committed(this, &heap, heap_flags, &desc, initial_state, clear, out) };
    let resource = if hr >= 0 {
        unsafe { *out }
    } else {
        std::ptr::null_mut()
    };
    if initial_state == D3D12_RESOURCE_STATE_RENDER_TARGET && hr >= 0 {
        super::native_present_startup::display(resource as usize);
    }
    record(
        Severity::Info,
        "d3d12",
        format!(
            "CreateCommittedResource3 {heap:?} flags={heap_flags:#x} layout={initial_layout:#x} state={initial_state:#x} {desc:?} -> {hr:#010x} resource={resource:p}"
        ),
    );
    hr
}

/// Trace the existing native RTV creation without altering the descriptor.
pub(super) unsafe extern "system" fn trace_create_rtv(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    handle: usize,
) {
    type Create = unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, usize);
    let create: Create = unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, 20)) };
    unsafe { create(this, resource, desc, handle) };
    super::native_present_startup::rtv(resource as usize, handle);
    static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 128 {
        record(
            Severity::Info,
            "native-present",
            format!(
                "native CreateRenderTargetView resource={resource:p} handle={handle:#x} desc={desc:p}"
            ),
        );
    }
}

/// `D3D12_RESOURCE_DESC` is 56 bytes: hidden pointer in `rcx`.
unsafe extern "system" fn get_desc(first: *mut c_void, second: *mut c_void) -> *mut ResourceDesc {
    let (this, ret) = RESOURCE_VTABLE.this_and_ret(first, second);
    let ret = ret.cast::<ResourceDesc>();
    // SAFETY: slot 10 of the native resource vtable is GetDesc.
    let original: GetDesc =
        unsafe { std::mem::transmute(RESOURCE_VTABLE.native_slot(this, SLOT_RESOURCE_GET_DESC)) };
    // SAFETY: arguments are forwarded with the Windows register order.
    unsafe { original(this, ret) }
}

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

unsafe extern "system" fn trace_map(
    resource: *mut c_void,
    subresource: u32,
    range: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    type Map = unsafe extern "system" fn(*mut c_void, u32, *const c_void, *mut *mut c_void) -> i32;
    let map: Map = unsafe { std::mem::transmute(RESOURCE_VTABLE.native_slot(resource, 8)) };
    if let Some(desc) = unsafe { describe_title_resource(resource) }
        .filter(|d| d.dimension != D3D12_RESOURCE_DIMENSION_BUFFER)
    {
        static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
            let mut frames = [std::ptr::null_mut(); 16];
            let count = unsafe {
                RtlCaptureStackBackTrace(
                    0,
                    frames.len() as u32,
                    frames.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            } as usize;
            let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
            record(
                Severity::Info,
                "native-map-contract",
                format!(
                    "texture Map resource={resource:p} subresource={subresource} range={range:p} out={out:p} desc={desc:?} host={base:#x} frames={:x?}",
                    &frames[..count]
                ),
            );
        }
        if !out.is_null() && unsafe { cpu_inaccessible(resource) } {
            let requested = unsafe { range.cast::<super::texture_map::Range>().as_ref() }.copied();
            record(
                Severity::Info,
                "native-map-contract",
                format!(
                    "CPU-inaccessible texture resource={resource:p} requested={requested:?}; native Map result preserved"
                ),
            );
        }
        // Xbox textures are CPU-writable unified memory; Windows DEFAULT heaps are not.
        if !out.is_null()
            && super::texture_map::shadows_enabled()
            && unsafe { cpu_inaccessible(resource) }
        {
            let range = unsafe { range.cast::<super::texture_map::Range>().as_ref() }.copied();
            let title = console_layout(resource);
            return match super::texture_map::map(resource as usize, subresource, range, title) {
                Ok(memory) => {
                    unsafe { out.write(memory) };
                    0
                }
                Err(hr) => {
                    record(
                        Severity::Error,
                        "native-texture-map",
                        format!(
                            "texture Map resource={resource:p} subresource={subresource} range={range:?} rejected: {hr:#010x}"
                        ),
                    );
                    hr
                }
            };
        }
    }
    // Placed buffers are unified memory on Xbox too; a DEFAULT one gets the same
    // write-watched shadow, covering the whole buffer, copied at the next submission.
    // shortcut: the shadow starts zeroed and is copied whole, so a buffer the GPU also
    // writes (or the CPU reads back) needs a readback into the shadow before that use.
    if !out.is_null()
        && subresource == 0
        && super::texture_map::shadows_enabled()
        && let Some(desc) = unsafe { describe_title_resource(resource) }
            .filter(|d| d.dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
        && unsafe { cpu_inaccessible(resource) }
    {
        let mapped = usize::try_from(desc.width)
            .map_err(|_| windows_sys::Win32::Foundation::E_INVALIDARG)
            .and_then(|size| super::texture_map::map_buffer(resource as usize, size));
        return match mapped {
            Ok(memory) => {
                unsafe { out.write(memory) };
                0
            }
            Err(hr) => {
                record(
                    Severity::Error,
                    "native-texture-map",
                    format!("buffer Map resource={resource:p} {desc:?} rejected: {hr:#010x}"),
                );
                hr
            }
        };
    }
    let hr = unsafe { map(resource, subresource, range, out) };
    if hr < 0 {
        // The title does not check every Map; a failed one surfaces later as a null write.
        let requested = unsafe { range.cast::<super::texture_map::Range>().as_ref() }.copied();
        let placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
        let title = placed
            .get(&(resource as usize))
            .map(|placement| placement.desc);
        drop(placed);
        record(
            Severity::Error,
            "native-map-contract",
            format!(
                "native Map resource={resource:p} subresource={subresource} range={requested:?} failed: {hr:#010x} native={:?} title={title:?}",
                unsafe { describe_title_resource(resource) }
            ),
        );
    }
    hr
}

unsafe extern "system" fn unmap_resource(
    resource: *mut c_void,
    subresource: u32,
    range: *const c_void,
) {
    if super::texture_map::unmap(resource as usize, subresource) {
        // The persistent shadow is write-watched and uploaded at submission.
        return;
    }
    type Unmap = unsafe extern "system" fn(*mut c_void, u32, *const c_void);
    let unmap: Unmap = unsafe { std::mem::transmute(RESOURCE_VTABLE.native_slot(resource, 9)) };
    unsafe { unmap(resource, subresource, range) };
}

const SLOT_RESOURCE_GET_GPU_VIRTUAL_ADDRESS: usize = 11;
/// Windows `ID3D12Device::GetCopyableFootprints`.
const SLOT_GET_COPYABLE_FOOTPRINTS: usize = 38;
const D3D12_RESOURCE_DIMENSION_TEXTURE3D: u32 = 4;

/// The console layout of a texture the title placed with `CreatePlacedResourceX`;
/// the native resource's own description no longer carries it.
fn console_layout(resource: *mut c_void) -> Option<unvi_xg::texture::Layout> {
    let placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
    let desc = placed.get(&(resource as usize))?.desc;
    drop(placed);
    title_layout(&desc)
}

/// The console layout of a texture whose description names one (`0x100 | swizzle`
/// or row major): where the title's CPU writes land. `None` for "pick one" (0),
/// which the title resolves before it creates the resource, and for depth-stencil
/// formats, whose second plane the shadow does not carry.
pub(super) fn title_layout(desc: &ResourceDesc) -> Option<unvi_xg::texture::Layout> {
    if desc.layout == 0 {
        return None;
    }
    let texture = unvi_xg::xg::texture(&unvi_xg::ResourceDesc {
        dimension: desc.dimension,
        alignment: desc.alignment,
        width: desc.width,
        height: desc.height,
        depth_or_array: desc.depth_or_array_size,
        mips: desc.mip_levels,
        format: desc.format,
        samples: desc.sample_count,
        quality: desc.sample_quality,
        layout: desc.layout,
        flags: desc.flags,
    })?;
    let [plane] = <[_; 1]>::try_from(texture.planes).ok()?;
    // shortcut: swizzles unvi-xg cannot address keep the native footprints (the old
    // behaviour) instead of failing every flush; add their addressing when one is seen.
    plane.layout.addressable().then_some(plane.layout)
}

/// `[size, alignment]` the console reports for one sampled texture: the title sizes
/// its streamed reads from it, so a Windows footprint splits compressed file chunks.
/// Native resources are committed apart, so only the title's own bookkeeping sees it.
///
/// shortcut: render targets and depth keep the Windows answer because unvi-xg
/// omits their metadata planes; cover them once their console size is verified.
pub(super) fn console_allocation(desc: &ResourceDesc) -> Option<[u64; 2]> {
    if desc.flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        return None;
    }
    let texture = unvi_xg::xg::texture(&unvi_xg::ResourceDesc {
        dimension: desc.dimension,
        alignment: desc.alignment,
        width: desc.width,
        height: desc.height,
        depth_or_array: desc.depth_or_array_size,
        mips: desc.mip_levels,
        format: desc.format,
        samples: desc.sample_count,
        quality: desc.sample_quality,
        layout: desc.layout,
        flags: desc.flags,
    })?;
    Some([texture.size, texture.alignment])
}

const ALLOW_RENDER_TARGET: u32 = 1;
const ALLOW_DEPTH_STENCIL: u32 = 2;

/// Bytes of every subresource of a texture in its linear copy layout.
unsafe fn texture_bytes(desc: &ResourceDesc) -> Option<usize> {
    type Footprints = unsafe extern "system" fn(
        *mut c_void,
        *const ResourceDesc,
        u32,
        u32,
        u64,
        *mut c_void,
        *mut u32,
        *mut u64,
        *mut u64,
    );
    let device = super::native_sync::title_device();
    if device.is_null() {
        return None;
    }
    let slices = if desc.dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(desc.depth_or_array_size)
    };
    // shortcut: counts the first plane only; planar depth-stencil formats need their stencil plane added when the title writes it.
    let count = u32::from(desc.mip_levels.max(1)) * slices;
    let footprints: Footprints = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(device, SLOT_GET_COPYABLE_FOOTPRINTS))
    };
    let mut total = 0u64;
    let null = std::ptr::null_mut();
    unsafe {
        footprints(
            device,
            desc,
            0,
            count,
            0,
            null,
            null.cast(),
            null.cast(),
            &mut total,
        )
    };
    (total != u64::MAX && total != 0).then_some(total as usize)
}

/// Windows returns no GPU address for textures; the title treats a texture's
/// address as unified memory it can also write from the CPU.
unsafe extern "system" fn get_gpu_virtual_address(this: *mut c_void) -> u64 {
    type Address = unsafe extern "system" fn(*mut c_void) -> u64;
    let native: Address = unsafe {
        std::mem::transmute(
            RESOURCE_VTABLE.native_slot(this, SLOT_RESOURCE_GET_GPU_VIRTUAL_ADDRESS),
        )
    };
    let address = unsafe { native(this) };
    if address != 0 {
        let placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(placement) = placed.get(&(this as usize))
            && placement.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER
            && placement.base != address
            && placement
                .native_buffer_address
                .swap(address, Ordering::AcqRel)
                != address
        {
            record(
                Severity::Info,
                "native-buffer-address",
                format!(
                    "resource={this:p} original={:#x} native={address:#x} bytes={}",
                    placement.base, placement.desc.width
                ),
            );
        }
        return address;
    }
    let Some(desc) = (unsafe { describe_title_resource(this) })
        .filter(|desc| desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER)
    else {
        return 0;
    };
    let title = console_layout(this);
    let size = match &title {
        Some(layout) => usize::try_from(layout.size).ok(),
        None => unsafe { texture_bytes(&desc) },
    };
    let shadow = size
        .ok_or(windows_sys::Win32::Foundation::E_INVALIDARG)
        .and_then(|size| super::texture_map::texture_address(this as usize, size, title));
    match shadow {
        Ok(address) => {
            register_texture_shadow(this as usize, desc, address);
            address
        }
        Err(hr) => {
            record(
                Severity::Error,
                "native-texture-map",
                format!("texture address for {this:p} {desc:?} unavailable: {hr:#010x}"),
            );
            0
        }
    }
}

fn register_texture_shadow(identity: usize, desc: ResourceDesc, address: u64) {
    let mut placed = PLACED.lock().unwrap_or_else(|error| error.into_inner());
    let placement = placed.entry(identity).or_insert_with(|| {
        Arc::new(Placement {
            base: address,
            shadow_address: AtomicU64::new(0),
            native_buffer_address: AtomicU64::new(0),
            desc,
            initial_layout: None,
            live: Mutex::new(true),
        })
    });
    if placement.base != address
        && placement.shadow_address.swap(address, Ordering::AcqRel) != address
    {
        record(
            Severity::Info,
            "native-texture-map",
            format!(
                "shadow alias resource={identity:#x} original={:#x} shadow={address:#x}",
                placement.base
            ),
        );
    }
}

const D3D12_HEAP_TYPE_CUSTOM: u32 = 4;
const D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE: u32 = 1;
const SLOT_RESOURCE_GET_HEAP_PROPERTIES: usize = 14;

/// Committed DEFAULT (or CPU-less custom) heaps, which Windows cannot map.
unsafe fn cpu_inaccessible(resource: *mut c_void) -> bool {
    type GetHeapProperties =
        unsafe extern "system" fn(*mut c_void, *mut HeapProperties, *mut u32) -> i32;
    let get: GetHeapProperties = unsafe {
        std::mem::transmute(
            RESOURCE_VTABLE.native_slot(resource, SLOT_RESOURCE_GET_HEAP_PROPERTIES),
        )
    };
    let mut properties = std::mem::MaybeUninit::<HeapProperties>::uninit();
    let mut flags = 0;
    if unsafe { get(resource, properties.as_mut_ptr(), &mut flags) } < 0 {
        return false;
    }
    let properties = unsafe { properties.assume_init() };
    properties.kind == D3D12_HEAP_TYPE_DEFAULT
        || (properties.kind == D3D12_HEAP_TYPE_CUSTOM
            && properties.cpu_page_property == D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE)
}

/// # Safety
/// `resource` must be a live Windows `ID3D12Resource`.
unsafe fn install_resource_shims(resource: *mut c_void) {
    // SAFETY: forwarded from the caller.
    unsafe {
        RESOURCE_VTABLE.install(
            resource,
            RESOURCE_SLOTS,
            &[
                (SLOT_RESOURCE_GET_DESC, get_desc as usize),
                (2, release_resource as *const () as usize),
                (8, trace_map as *const () as usize),
                (9, unmap_resource as *const () as usize),
                (
                    SLOT_RESOURCE_GET_GPU_VIRTUAL_ADDRESS,
                    get_gpu_virtual_address as *const () as usize,
                ),
            ],
        )
    };
}

/// Xbox `RegisterPagePoolX(address, pages, handle)`.
pub(super) const SLOT_REGISTER_PAGE_POOL_X: usize = 74;
/// Xbox `UnregisterPagePoolX(handle)`.
pub(super) const SLOT_UNREGISTER_PAGE_POOL_X: usize = 75;
const PAGE_POOL_ALIGNMENT: u64 = 0x1_0000;

/// Registered page pools (64 KiB pages the title maps into tiled resources
/// by page index): first address and page count. A handle is an index plus
/// one; a removed pool leaves `None`.
static PAGE_POOLS: Mutex<Vec<Option<(u64, u32)>>> = Mutex::new(Vec::new());

/// shortcut: pools are only recorded, no tiled resource maps their pages yet; back them with native heaps when the title maps tiles.
pub(super) unsafe extern "system" fn register_page_pool_x(
    _this: *mut c_void,
    address: u64,
    pages: u32,
    out: *mut usize,
) -> i32 {
    if out.is_null()
        || pages == 0
        || !address.is_multiple_of(PAGE_POOL_ALIGNMENT)
        || address
            .checked_add(u64::from(pages) * PAGE_POOL_ALIGNMENT)
            .is_none()
    {
        return windows_sys::Win32::Foundation::E_INVALIDARG;
    }
    record(
        Severity::Info,
        "d3d12",
        format!("RegisterPagePoolX {address:#x} pages={pages}"),
    );
    let mut pools = PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    pools.push(Some((address, pages)));
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(pools.len()) };
    0
}

/// Whether `pages` pages from `address` lie inside one live registered pool.
pub(super) fn registered_pool(address: u64, pages: u32) -> bool {
    with_registered_pool(address, pages, || ()).is_some()
}

fn pool_contains(pools: &[Option<(u64, u32)>], address: u64, pages: u32) -> bool {
    pools.iter().flatten().any(|&(start, count)| {
        address.checked_sub(start).is_some_and(|offset| {
            offset.is_multiple_of(PAGE_POOL_ALIGNMENT)
                && offset / PAGE_POOL_ALIGNMENT + u64::from(pages) <= u64::from(count)
        })
    })
}

pub(super) fn with_registered_pool<T>(
    address: u64,
    pages: u32,
    apply: impl FnOnce() -> T,
) -> Option<T> {
    let pools = PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    pool_contains(&pools, address, pages).then(apply)
}

pub(super) unsafe extern "system" fn unregister_page_pool_x(
    _this: *mut c_void,
    handle: usize,
) -> i32 {
    let mut pools = PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    match pools.get_mut(handle.wrapping_sub(1)) {
        Some(pool @ Some(_)) => {
            *pool = None;
            super::page_mappings::retire_unregistered_pages(|source| {
                pool_contains(&pools, source, 1)
            });
            0
        }
        _ => windows_sys::Win32::Foundation::E_INVALIDARG,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_target_contract_requires_exact_constructor() {
        let desc = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 3840,
            height: 2160,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 28,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags: 0x00300001,
        };
        assert_eq!(observed_render_target_layout(&desc, 6), Some(6));
        assert_eq!(observed_render_target_layout(&desc, u32::MAX), None);
        assert_eq!(
            observed_render_target_layout(
                &ResourceDesc {
                    flags: 0x00c00001,
                    ..desc
                },
                u32::MAX
            ),
            Some(u32::MAX)
        );
        assert_eq!(
            observed_render_target_layout(
                &ResourceDesc {
                    width: 1920,
                    ..desc
                },
                6
            ),
            None
        );
    }

    #[test]
    fn console_allocation_matches_streamed_chunk() {
        // ttdb_vfx.ttpf streams this BC4 texture as one 0x3000-byte chunk.
        let desc = ResourceDesc {
            dimension: 3,
            alignment: 0x1000,
            width: 64,
            height: 128,
            depth_or_array_size: 1,
            mip_levels: 5,
            format: 80,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags: 0,
        };
        assert_eq!(console_allocation(&desc), Some([0x3000, 0x1000]));
        let target = ResourceDesc { flags: 1, ..desc };
        assert_eq!(console_allocation(&target), None);
        let buffer = ResourceDesc {
            dimension: 1,
            ..desc
        };
        assert_eq!(console_allocation(&buffer), None);
    }

    #[test]
    fn depth_pair_is_limited_to_captured_contract() {
        let desc = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 2560,
            height: 1440,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 19,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags: 0x80300006,
        };
        let [depth, scalar] = depth_pair_descs(&desc).unwrap();
        assert_eq!(
            (depth.format, depth.flags, scalar.format, scalar.flags),
            (19, 2, 41, 4)
        );
        assert!(
            depth_pair_descs(&ResourceDesc {
                width: 1920,
                ..desc
            })
            .is_none()
        );
        assert!(
            depth_pair_descs(&ResourceDesc {
                sample_count: 2,
                ..desc
            })
            .is_none()
        );
        assert!(depth_pair_descs(&ResourceDesc { flags: 6, ..desc }).is_none());
    }

    #[test]
    fn depth_query_requires_original_constructor_chain() {
        let base = 0x100000000;
        let frames = [
            base + 0x344188,
            base + 0x51fbdb5,
            base + 0x164dee,
            base + 0x1edb9ae,
        ];
        assert!(depth_query_frames(base, &frames));
        assert!(!depth_query_frames(base, &frames[..3]));
        assert!(!depth_query_frames(base + 1, &frames));
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter"]
    fn observed_depth_companion_allocation_and_identity() {
        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = super::super::create_native_device11(std::ptr::null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            super::super::xbox_abi::install_device_shims(device.as_ptr());
            let desc = ResourceDesc {
                dimension: 3,
                alignment: 0,
                width: 2560,
                height: 1440,
                depth_or_array_size: 1,
                mip_levels: 1,
                format: 19,
                sample_count: 1,
                sample_quality: 0,
                layout: 0,
                flags: 0x04800002,
            };
            let hr = create_placed_resource_x(
                device.as_ptr(),
                0x100000,
                &desc,
                6,
                std::ptr::null(),
                std::ptr::null(),
                &mut out,
            );
            let primary = OwnedInterface::from_output(hr, out).unwrap();
            let identity = primary.as_ptr();
            // Exercise the public shadow, as the D3D12 debug layer does.
            type GetHeapProperties =
                unsafe extern "system" fn(*mut c_void, *mut HeapProperties, *mut u32) -> i32;
            let table = *identity.cast::<*const usize>();
            assert_ne!(*table.add(14), 0);
            let get_heap: GetHeapProperties = std::mem::transmute(*table.add(14));
            let mut heap = std::mem::MaybeUninit::<HeapProperties>::uninit();
            assert!(get_heap(identity, heap.as_mut_ptr(), std::ptr::null_mut()) >= 0);
            assert_eq!(heap.assume_init().kind, D3D12_HEAP_TYPE_DEFAULT);
            let scalar = create_depth_companion_for_view(device.as_ptr(), identity).unwrap();
            assert_ne!(scalar.as_ptr(), identity);
            let same = create_depth_companion_for_view(device.as_ptr(), identity).unwrap();
            assert_eq!(same.as_ptr(), scalar.as_ptr());
            drop(same);
            drop(scalar);
            drop(primary);
            assert!(depth_companion(identity).is_none());
        }
    }

    #[test]
    fn only_observed_display_contract_starts_as_render_target() {
        let heap = HeapProperties {
            kind: 1,
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        };
        let desc = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 3840,
            height: 2160,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 28,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags: 3145733,
        };
        assert_eq!(
            display_initial_state(&heap, 8, &desc, 3),
            D3D12_RESOURCE_STATE_RENDER_TARGET
        );
        assert_eq!(
            display_initial_state(&heap, 0, &desc, 3),
            D3D12_RESOURCE_STATE_COMMON
        );
        assert_eq!(
            display_initial_state(&heap, 8, &desc, 6),
            D3D12_RESOURCE_STATE_COMMON
        );
        assert_eq!(
            display_initial_state(&heap, 8, &ResourceDesc { flags: 4, ..desc }, 3),
            D3D12_RESOURCE_STATE_COMMON
        );
    }

    #[test]
    fn windows_desc_strips_xbox_flags_and_layouts() {
        let buffer = ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            alignment: 0x1_0000,
            width: 0x2000,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 7,
            flags: 0x20004,
        };
        let native = windows_desc(&buffer);
        assert_eq!(native.flags, 0x4);
        assert_eq!(native.layout, D3D12_TEXTURE_LAYOUT_ROW_MAJOR);
        assert_eq!(native.alignment, 0);
        let texture = windows_desc(&ResourceDesc {
            dimension: 3,
            ..buffer
        });
        assert_eq!(texture.layout, D3D12_TEXTURE_LAYOUT_UNKNOWN);
        assert_eq!(std::mem::size_of::<ResourceDesc>(), 56);
        assert_eq!(placement_offset(0x1000, &buffer, 0x2fff), Some(0x1fff));
        assert_eq!(placement_offset(0x1000, &buffer, 0x3000), None);
        assert_eq!(placement_offset(0x1000, &texture, 0x1000), Some(0));
        assert_eq!(placement_offset(0x1000, &texture, 0x1001), None);
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter"]
    fn native_small_texture_allocation_preserves_requested_alignment() {
        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = super::super::create_native_device11(std::ptr::null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            super::super::xbox_abi::install_device_shims(device.as_ptr());
            let desc = ResourceDesc {
                dimension: 3,
                alignment: 0x1000,
                width: 32,
                height: 16,
                depth_or_array_size: 1,
                mip_levels: 1,
                format: 28,
                sample_count: 1,
                sample_quality: 0,
                layout: 0,
                flags: 0,
            };
            let table = *device.as_ptr().cast::<*const usize>();
            let query: unsafe extern "system" fn(
                *mut [u64; 2],
                *mut c_void,
                u32,
                u32,
                *const ResourceDesc,
            ) -> *mut [u64; 2] = std::mem::transmute(*table.add(25));
            let mut info = [0u64; 2];
            query(&mut info, device.as_ptr(), 1, 1, &desc);
            assert_eq!(info, [0x1000, 0x1000]);
        }
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter"]
    fn placed_buffer_aliases_retire_with_native_references() {
        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = super::super::create_native_device11(std::ptr::null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            super::super::xbox_abi::install_device_shims(device.as_ptr());
            let desc = ResourceDesc {
                dimension: 1,
                alignment: 0,
                width: 4096,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format: 0,
                sample_count: 1,
                sample_quality: 0,
                layout: 1,
                flags: 0,
            };
            let create = |address| {
                let mut resource = std::ptr::null_mut();
                let hr = create_placed_resource_x(
                    device.as_ptr(),
                    address,
                    &desc,
                    u32::MAX,
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut resource,
                );
                OwnedInterface::from_output(hr, resource).unwrap()
            };
            let first = create(0x100000);
            let second = create(0x100800);
            let native = get_gpu_virtual_address(first.as_ptr());
            assert_ne!(native, 0);
            assert_ne!(native, 0x100000);
            let native_alias = resource_at(native + 64).unwrap();
            assert_eq!(native_alias.resource.as_ptr(), first.as_ptr());
            assert_eq!(native_alias.offset, 64);
            assert!(!native_alias.shadow_alias);
            assert_eq!(
                super::super::native_constants::placed_buffer_gpu_address(native + 64, 32),
                Some(native + 64)
            );
            assert!(
                super::super::native_constants::placed_buffer_gpu_address(native + 64, 4096)
                    .is_none()
            );
            assert!(resource_at(native + 4096).is_none());
            assert!(resource_at(0x100900).is_none());
            assert!(registered_address(0x100900));
            drop(second);
            let resolved = resource_at(0x100900).unwrap();
            assert_eq!(resolved.resource.as_ptr(), first.as_ptr());
            assert_eq!(resolved.offset, 0x900);
            assert_eq!(resolved.buffer_size, Some(4096));
            drop(first);
            assert!(registered_address(0x100900));
            drop(resolved);
            assert!(registered_address(native));
            drop(native_alias);
            assert!(!registered_address(0x100900));
            assert!(!registered_address(native));
        }
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter; run in isolation"]
    fn placed_texture_shadow_preserves_both_addresses_until_final_release() {
        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = super::super::create_native_device11(std::ptr::null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            super::super::xbox_abi::install_device_shims(device.as_ptr());
            super::super::native_sync::set_device(device.as_ptr());
            let desc = ResourceDesc {
                dimension: 3,
                alignment: 0,
                width: 64,
                height: 2,
                depth_or_array_size: 1,
                mip_levels: 1,
                format: 28,
                sample_count: 1,
                sample_quality: 0,
                layout: 0,
                flags: 0,
            };
            let base = 0x7780_0000;
            let hr = create_placed_resource_x(
                device.as_ptr(),
                base,
                &desc,
                3,
                std::ptr::null(),
                std::ptr::null(),
                &mut out,
            );
            let texture = OwnedInterface::from_output(hr, out).unwrap();
            let identity = texture.as_ptr();
            let shadow = get_gpu_virtual_address(identity);
            assert_ne!(shadow, 0);
            assert_ne!(shadow, base);
            assert_eq!(get_gpu_virtual_address(identity), shadow);
            let original = resource_at(base).unwrap();
            let alias = resource_at(shadow).unwrap();
            assert_eq!(original.resource.as_ptr(), identity);
            assert_eq!(alias.resource.as_ptr(), identity);
            assert!(!original.shadow_alias && alias.shadow_alias);
            assert!(registered_address(base) && registered_address(shadow));
            assert!(resource_at(shadow + 1).is_none());
            let native = describe_native_resource(identity).unwrap();
            assert!(native.supports_shadow_srv(28, 4, 0, 1, 0, 1));
            assert!(!native.supports_shadow_srv(67, 4, 0, 1, 0, 1));
            assert!(!native.supports_shadow_srv(28, 2, 0, 1, 0, 1));
            assert!(!native.supports_shadow_srv(28, 4, 0, 2, 0, 1));
            assert!(!native.supports_shadow_srv(28, 4, 1, 1, 0, 1));
            drop(texture);
            drop(original);
            assert!(registered_address(shadow));
            drop(alias);
            assert!(!registered_address(base) && !registered_address(shadow));
        }
    }

    #[test]
    #[ignore = "requires native D3D12 with the debug layer; run in isolation"]
    fn observed_shadow_srv_shapes_use_native_views() {
        use super::super::xbox_views::create_shader_resource_view_x;

        assert!(super::super::debug::enable());
        unsafe {
            let mut out = std::ptr::null_mut();
            let hr = super::super::create_native_device11(std::ptr::null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            super::super::xbox_abi::install_device_shims(device.as_ptr());
            super::super::native_sync::set_device(device.as_ptr());
            let heap_iid = Guid {
                data1: 0x8efb471d,
                data2: 0x616c,
                data3: 0x4f49,
                data4: [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
            };
            let create_heap: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(DEVICE_VTABLE.native_slot(device.as_ptr(), 14));
            out = std::ptr::null_mut();
            let hr = create_heap(device.as_ptr(), &[0, 5, 0, 0], &heap_iid, &mut out);
            let heap = OwnedInterface::from_output(hr, out).unwrap();
            let table = *heap.as_ptr().cast::<*const usize>();
            let get_cpu: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                std::mem::transmute(*table.add(9));
            let mut cpu = 0u64;
            get_cpu(heap.as_ptr(), &mut cpu);
            let increment: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
                std::mem::transmute(DEVICE_VTABLE.native_slot(device.as_ptr(), 15));
            let increment = u64::from(increment(device.as_ptr(), 0));
            for (index, (dimension, view_dimension, format, width, height, mips, slices)) in [
                (3, 4, 41, 128, 72, 7, 1),
                (2, 2, 61, 128, 1, 1, 1),
                (3, 5, 71, 256, 256, 9, 64),
                (3, 5, 83, 256, 256, 9, 8),
                (3, 5, 98, 512, 512, 10, 32),
            ]
            .into_iter()
            .enumerate()
            {
                let desc = ResourceDesc {
                    dimension,
                    alignment: 4096,
                    width,
                    height,
                    depth_or_array_size: slices,
                    mip_levels: mips,
                    format,
                    sample_count: 1,
                    sample_quality: 0,
                    layout: 0,
                    flags: 0,
                };
                out = std::ptr::null_mut();
                let hr = create_placed_resource_x(
                    device.as_ptr(),
                    0x7790_0000 + index as u64 * 0x10000,
                    &desc,
                    3,
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut out,
                );
                let texture = OwnedInterface::from_output(hr, out).unwrap();
                let shadow = get_gpu_virtual_address(texture.as_ptr());
                assert_ne!(shadow, 0);
                let native = describe_native_resource(texture.as_ptr()).unwrap();
                assert!(native.supports_shadow_srv(
                    format,
                    view_dimension,
                    0,
                    u32::from(mips),
                    0,
                    u32::from(slices)
                ));
                assert!(!native.supports_shadow_srv(
                    format,
                    view_dimension,
                    0,
                    u32::from(mips) + 1,
                    0,
                    u32::from(slices)
                ));
                assert!(!native.supports_shadow_srv(
                    format,
                    view_dimension,
                    0,
                    u32::from(mips),
                    1,
                    u32::from(slices)
                ));
                // Windows SRV descriptor followed by the title's exact address.
                let view = [
                    u64::from(format) | (u64::from(view_dimension) << 32),
                    5768,
                    u64::from(mips) << 32,
                    if view_dimension == 5 {
                        u64::from(slices) << 32
                    } else {
                        0
                    },
                    0,
                    shadow,
                ];
                create_shader_resource_view_x(
                    device.as_ptr(),
                    (&raw const desc).cast(),
                    view.as_ptr().cast(),
                    cpu + index as u64 * increment,
                );
            }
            let errors: Vec<_> = unvi_diagnostics::snapshot()
                .into_iter()
                .filter(|event| {
                    event.subsystem == "d3d12-debug" && event.severity == Severity::Error
                })
                .collect();
            assert!(errors.is_empty(), "native validation errors: {errors:?}");
        }
    }
}
