//! Address-based Xbox view creation mapped onto native resource views.
//!
//! Xbox can build a view from a resource description plus a GPU address,
//! without a resource object. Windows needs the `ID3D12Resource`, so the
//! address is resolved through the placed-resource registry.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use unvi_diagnostics::{Severity, record};

use super::com::OwnedInterface;
use super::xbox_abi::DEVICE_VTABLE;
use super::xbox_resources::resource_at;

/// Windows `ID3D12Device::CreateShaderResourceView`.
const SLOT_CREATE_SHADER_RESOURCE_VIEW: usize = 18;
/// Windows `ID3D12Device::CreateUnorderedAccessView`, same slot on Xbox.
pub(super) const SLOT_CREATE_UNORDERED_ACCESS_VIEW: usize = 19;
/// Buffer dimension and raw flag share their values in SRV and UAV descs.
const DIMENSION_BUFFER: u32 = 1;
const BUFFER_FLAG_RAW: u32 = 1;
const RAW_ELEMENT_BYTES: u64 = 4;
const MAX_REPORTS: u32 = 32;

/// Windows `D3D12_SHADER_RESOURCE_VIEW_DESC` with the buffer union member.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ShaderResourceViewDesc {
    format: u32,
    view_dimension: u32,
    component_mapping: u32,
    first_element: u64,
    num_elements: u32,
    structure_byte_stride: u32,
    flags: u32,
    reserved: u32,
}

/// The title's view descriptor: the Windows descriptor plus the GPU address
/// of the viewed resource.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct XboxShaderResourceViewDesc {
    view: ShaderResourceViewDesc,
    gpu_va: u64,
}

/// Windows `D3D12_UNORDERED_ACCESS_VIEW_DESC` with the buffer union member.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UnorderedAccessViewDesc {
    format: u32,
    view_dimension: u32,
    first_element: u64,
    num_elements: u32,
    structure_byte_stride: u32,
    counter_offset: u64,
    flags: u32,
    reserved: u32,
}

/// The title's UAV descriptor, laid out like the SRV one.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct XboxUnorderedAccessViewDesc {
    view: UnorderedAccessViewDesc,
    gpu_va: u64,
}

type CreateUnorderedAccessView =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *const [u32; 10], u64);
type CreateShaderResourceView =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *const ShaderResourceViewDesc, u64);

static REPORTS: AtomicU32 = AtomicU32::new(0);

pub struct CompositionRaw {
    pub source: u64,
    pub address: u64,
    pub bytes: [u8; 128],
}

thread_local! {
    static COMPOSITION_RAW: RefCell<Option<Vec<CompositionRaw>>> = const { RefCell::new(None) };
}

/// Observe only views created inside the verified composition table producer.
pub fn capture_composition_raw(produce: impl FnOnce()) -> Vec<CompositionRaw> {
    let previous = COMPOSITION_RAW.with(|scope| scope.replace(Some(Vec::new())));
    produce();
    COMPOSITION_RAW
        .with(|scope| scope.replace(previous))
        .unwrap_or_default()
}

fn composition_raw_contract(view: ShaderResourceViewDesc) -> bool {
    view.format == 39
        && view.view_dimension == DIMENSION_BUFFER
        && view.component_mapping == 5768
        && view.first_element == 0
        && view.num_elements == 32
        && view.structure_byte_stride == 0
        && view.flags == BUFFER_FLAG_RAW
}

pub(super) unsafe fn write_composition_raw(device: *mut c_void, resource: *mut c_void, dest: u64) {
    let view = ShaderResourceViewDesc {
        format: 39,
        view_dimension: DIMENSION_BUFFER,
        component_mapping: 5768,
        first_element: 0,
        num_elements: 32,
        structure_byte_stride: 0,
        flags: BUFFER_FLAG_RAW,
        reserved: 0,
    };
    let create: CreateShaderResourceView = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(device, SLOT_CREATE_SHADER_RESOURCE_VIEW))
    };
    unsafe { create(device, resource, &view, dest) };
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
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

fn capture_bytes(address: usize, bytes: &mut [u8]) -> bool {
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

fn static_index_constructor(desc: *const c_void, view: ShaderResourceViewDesc) -> bool {
    if view.view_dimension != DIMENSION_BUFFER
        || view.format != 57
        || view.first_element != 0
        || view.structure_byte_stride != 0
        || view.flags != 0
        || view.component_mapping != 5768
    {
        return false;
    }
    let (width, caller) = match view.num_elements {
        3072 => (6144u64, 0x1f772fdusize),
        378 => (768, 0x1f773a3),
        _ => return false,
    };
    let mut bytes = [0u8; 56];
    if !capture_bytes(desc as usize, &mut bytes) {
        return false;
    }
    let field = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    if field(0) != 1
        || u64::from_le_bytes(bytes[16..24].try_into().unwrap()) != width
        || field(24) != 1
        || field(28) != 0x00010001
        || field(32) != 0
        || field(36) != 1
        || field(40) != 0
        || field(44) != 1
        || field(48) != 0
    {
        return false;
    }
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    let mut frames = [std::ptr::null_mut(); 20];
    let count = unsafe {
        RtlCaptureStackBackTrace(
            0,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    } as usize;
    let has = |rva| {
        frames[..count]
            .iter()
            .any(|frame| (*frame as usize).checked_sub(base) == Some(rva))
    };
    base != 0 && has(caller) && has(0x4ecc821) && has(0x15e6d72)
}

fn trace_missing_buffer(desc: *const c_void, address: u64, view: ShaderResourceViewDesc) {
    if !std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some()
        || view.view_dimension != DIMENSION_BUFFER
    {
        return;
    }
    static CAPTURES: AtomicU32 = AtomicU32::new(0);
    if CAPTURES.fetch_add(1, Ordering::Relaxed) >= 16 {
        return;
    }
    let mut descriptor = [0u8; 56];
    let mut bytes = [0u8; 64];
    let read_descriptor = capture_bytes(desc as usize, &mut descriptor);
    let read_source = capture_bytes(address as usize, &mut bytes);
    let mut frames = [std::ptr::null_mut(); 12];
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
        "native-buffer-contract",
        format!(
            "address={address:#x} view={view:?} original_desc={:?} first_bytes={:?} host_base={base:#x} stack={:x?}",
            read_descriptor.then_some(descriptor),
            read_source.then_some(bytes),
            &frames[..count]
        ),
    );
}

fn report(message: String) {
    if REPORTS.fetch_add(1, Ordering::Relaxed) < MAX_REPORTS {
        record(Severity::Warning, "d3d12", message);
    }
}

/// Bytes per buffer element, when the view format alone does not need a table.
fn buffer_element_bytes(format: u32, flags: u32, stride: u32) -> Option<u64> {
    match (format, flags, stride) {
        (39, BUFFER_FLAG_RAW, 0) => Some(RAW_ELEMENT_BYTES), // R32_TYPELESS
        (0, 0, stride) if stride != 0 && stride % 4 == 0 => Some(stride.into()),
        (2..=4, 0, 0) => Some(16), // R32G32B32A32
        (6..=8, 0, 0) => Some(12), // R32G32B32
        (10..=14 | 16..=18, 0, 0) => Some(8),
        (24..=26 | 28..=32 | 34..=38 | 41..=43, 0, 0) => Some(4),
        (49..=52 | 54 | 56..=59, 0, 0) => Some(2),
        (61..=64, 0, 0) => Some(1),
        // shortcut: other typed formats require explicit format support.
        _ => None,
    }
}

/// First element of a buffer view rebased onto the start of the native
/// resource, which begins `offset` bytes before the title's address.
fn rebased_first_element(
    first: u64,
    format: u32,
    flags: u32,
    stride: u32,
    offset: u64,
    count: u32,
    buffer_size: u64,
) -> Option<u64> {
    let element = buffer_element_bytes(format, flags, stride)?;
    if offset % element != 0 || count == 0 {
        return None;
    }
    let first = first.checked_add(offset / element)?;
    let end = first.checked_add(u64::from(count))?.checked_mul(element)?;
    (end <= buffer_size).then_some(first)
}

/// The native resource behind a view at `gpu_va`, and the view's first
/// element rebased onto that resource when it is a buffer view.
fn resolve_view(
    kind: &str,
    gpu_va: u64,
    dimension: u32,
    format: u32,
    first: u64,
    count: u32,
    flags: u32,
    stride: u32,
) -> Option<(OwnedInterface, u64)> {
    let Some(binding) = resource_at(gpu_va) else {
        report(format!(
            "{kind} at unregistered or ambiguous address {gpu_va:#x}, dimension={dimension} format={format} first={first} count={count} stride={stride} flags={flags:#x}"
        ));
        return None;
    };
    let offset = binding.offset;
    if binding.shadow_alias {
        // shortcut: a shadow identifies the same resource, not an arbitrary format reinterpretation;
        // extend to other subresources only with a verified native view contract.
        let slices = match dimension {
            2 | 4 if count == 0 => Some((0, 1)),
            5 if flags == 0 => Some((count, stride)),
            _ => None,
        };
        let compatible = kind == "SRV"
            && unsafe {
                super::xbox_resources::describe_native_resource(binding.resource.as_ptr())
            }
            .is_some_and(|desc| {
                slices.is_some_and(|(first_slice, slice_count)| {
                    desc.supports_shadow_srv(
                        super::xbox_formats::view_format(format),
                        dimension,
                        first as u32,
                        (first >> 32) as u32,
                        first_slice,
                        slice_count,
                    )
                })
            });
        if !compatible {
            record(
                Severity::Warning,
                "native-texture-map",
                format!(
                    "shadow alias view not verified address={gpu_va:#x} kind={kind} format={format} dimension={dimension}"
                ),
            );
            return None;
        }
    }
    if dimension == DIMENSION_BUFFER {
        let rebased = binding.buffer_size.and_then(|size| {
            rebased_first_element(first, format, flags, stride, offset, count, size)
        });
        if rebased.is_none() {
            report(format!(
                "unsupported buffer {kind}: flags {flags:#x}, stride {stride}, offset {offset:#x}"
            ));
        }
        rebased.map(|first| (binding.resource, first))
    } else if offset == 0 && binding.buffer_size.is_none() {
        Some((binding.resource, first))
    } else {
        report(format!("texture {kind} inside a resource at +{offset:#x}"));
        None
    }
}

/// Xbox address-based `CreateShaderResourceView(resource_desc, view, dest)`.
pub(super) unsafe extern "system" fn create_shader_resource_view_x(
    this: *mut c_void,
    resource_desc: *const c_void,
    desc: *const XboxShaderResourceViewDesc,
    dest: u64,
) {
    if desc.is_null() {
        super::xbox_descriptors::reject_view(dest);
        return;
    }
    // SAFETY: the title passes the extended view descriptor.
    let XboxShaderResourceViewDesc { view, gpu_va } = unsafe { desc.read() };
    super::xbox_descriptors::trace_view(
        dest,
        "SRV-X",
        format_args!("address={gpu_va:#x} view={view:?}"),
    );
    let watched = super::xbox_descriptors::composition_slot(dest);
    let binding = if static_index_constructor(resource_desc, view) {
        match unsafe { super::native_constants::static_index_view(this, gpu_va, view.num_elements) }
        {
            Ok(binding) => Some(binding),
            Err(hr) => {
                report(format!(
                    "static index table {gpu_va:#x} rejected: {hr:#010x}"
                ));
                None
            }
        }
    } else {
        resolve_view(
            "SRV",
            gpu_va,
            view.view_dimension,
            view.format,
            view.first_element,
            view.num_elements,
            view.flags,
            view.structure_byte_stride,
        )
    };
    let Some((resource, first_element)) = binding else {
        if let Some(slot) = watched {
            record(
                Severity::Warning,
                "composition-srv",
                format!("unresolved {slot} dest={dest:#x} va={gpu_va:#x} view={view:?}"),
            );
        }
        trace_missing_buffer(resource_desc, gpu_va, view);
        super::xbox_descriptors::reject_view(dest);
        return;
    };
    if composition_raw_contract(view) {
        COMPOSITION_RAW.with(|scope| {
            if let Some(views) = scope.borrow_mut().as_mut() {
                let mut bytes = [0; 128];
                if capture_bytes(gpu_va as usize, &mut bytes) {
                    views.push(CompositionRaw {
                        source: dest,
                        address: gpu_va,
                        bytes,
                    });
                }
            }
        });
    }
    if let Some(slot) = watched {
        static REPORTS: AtomicU32 = AtomicU32::new(0);
        if REPORTS.fetch_add(1, Ordering::Relaxed) < 32 {
            let native_desc =
                unsafe { super::xbox_resources::describe_native_resource(resource.as_ptr()) };
            let mut bytes = [0u8; 64];
            let cpu = (view.view_dimension == DIMENSION_BUFFER
                && capture_bytes(gpu_va as usize, &mut bytes))
            .then_some(bytes);
            record(
                Severity::Info,
                "composition-srv",
                format!(
                    "X {slot} dest={dest:#x} va={gpu_va:#x} resource={:p} desc={native_desc:?} view={view:?} first64={cpu:02x?}",
                    resource.as_ptr()
                ),
            );
        }
    }
    let view = ShaderResourceViewDesc {
        first_element,
        format: super::xbox_formats::view_format(view.format),
        ..view
    };
    // SAFETY: slot 18 of the native device is CreateShaderResourceView.
    let create: CreateShaderResourceView = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_SHADER_RESOURCE_VIEW))
    };
    // SAFETY: `resource` is live and `dest` comes from a native heap start.
    super::xbox_descriptors::write_view_pair(dest, false, |handle| unsafe {
        create(this, resource.as_ptr(), &view, handle);
    });
}

/// Xbox address-based `CreateUnorderedAccessView(resource_desc, view, dest)`.
pub(super) unsafe extern "system" fn create_unordered_access_view_x(
    this: *mut c_void,
    _resource_desc: *const c_void,
    desc: *const XboxUnorderedAccessViewDesc,
    dest: u64,
) {
    if desc.is_null() {
        super::xbox_descriptors::reject_view(dest);
        return;
    }
    // SAFETY: the title passes the extended view descriptor.
    let XboxUnorderedAccessViewDesc { view, gpu_va } = unsafe { desc.read() };
    super::xbox_descriptors::trace_view(
        dest,
        "UAV-X",
        format_args!("address={gpu_va:#x} view={view:?}"),
    );
    let Some((resource, first_element)) = resolve_view(
        "UAV",
        gpu_va,
        view.view_dimension,
        view.format,
        view.first_element,
        view.num_elements,
        view.flags,
        view.structure_byte_stride,
    ) else {
        super::xbox_descriptors::reject_view(dest);
        return;
    };
    let view = UnorderedAccessViewDesc {
        first_element,
        ..view
    };
    // SAFETY: slot 19 of the native device is CreateUnorderedAccessView.
    // SAFETY: use the same native view path for both resource identities.
    unsafe {
        create_unordered_access_view(
            this,
            resource.as_ptr(),
            std::ptr::null_mut(),
            (&raw const view).cast(),
            dest,
        )
    };
}

fn depth_uav_constructor() -> bool {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    let mut frames = [std::ptr::null_mut(); 24];
    let count = unsafe {
        RtlCaptureStackBackTrace(
            0,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    } as usize;
    let has = |rva| {
        frames[..count]
            .iter()
            .any(|frame| (*frame as usize).checked_sub(base) == Some(rva))
    };
    base != 0 && has(0x1647616) && has(0x1647536) && has(0x1edb9e5)
}

/// Native `CreateUnorderedAccessView`, including explicitly requested null views.
pub(super) unsafe extern "system" fn create_unordered_access_view(
    this: *mut c_void,
    resource: *mut c_void,
    counter: *mut c_void,
    desc: *const [u32; 10],
    dest: u64,
) {
    let observed = !desc.is_null()
        && unsafe { desc.cast::<[u32; 2]>().read() } == [41, 4]
        && depth_uav_constructor();
    if observed {
        let fields = (!desc.is_null()).then(|| unsafe { desc.cast::<[u32; 4]>().read() });
        record(
            Severity::Info,
            "native-depth",
            format!(
                "original depth UAV constructor resource={resource:p} view={fields:?} handle={dest:#x}"
            ),
        );
    }
    if resource.is_null() && (desc.is_null() || !counter.is_null()) {
        report(format!(
            "UAV with null resource and invalid arguments: desc={desc:p} counter={counter:p}"
        ));
        super::xbox_descriptors::reject_view(dest);
        return;
    }
    // SAFETY: slot 19 of the native device is CreateUnorderedAccessView.
    let create: CreateUnorderedAccessView = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_UNORDERED_ACCESS_VIEW))
    };
    let view = (!desc.is_null()).then(|| unsafe { desc.cast::<[u32; 4]>().read() });
    let companion = super::xbox_resources::depth_companion(resource);
    let companion =
        if companion.is_none() && observed && counter.is_null() && view == Some([41, 4, 0, 0]) {
            match unsafe { super::xbox_resources::create_depth_companion_for_view(this, resource) }
            {
                Ok(value) => Some(value),
                Err(hr) => {
                    record(
                        Severity::Error,
                        "native-depth",
                        format!("depth companion creation rejected: {hr:#010x}"),
                    );
                    unvi_diagnostics::abort();
                }
            }
        } else {
            companion
        };
    if let Some(companion) = companion {
        if counter.is_null() && view.is_some_and(|v| v[..4] == [41, 4, 0, 0]) {
            unsafe { create(this, companion.as_ptr(), counter, desc, dest) };
            record(
                Severity::Info,
                "native-depth",
                format!(
                    "native scalar UAV created primary={resource:p} scalar={:p} handle={dest:#x}",
                    companion.as_ptr()
                ),
            );
        }
        // shortcut: stop before a title pass can use
        // the pair, until its producer, barriers and reverse copy are connected.
        record(
            Severity::Error,
            "native-depth",
            format!("depth pair consumer not connected; stopping before use, view={view:?}"),
        );
        unvi_diagnostics::abort();
    }
    // Windows depth-stencil resources cannot allow UAVs; the view is a defined null
    // descriptor rather than an invalid call, which would remove the device.
    let depth_only = unsafe { super::xbox_resources::describe_native_resource(resource) }
        .is_some_and(|resource| resource.depth_without_unordered_access());
    let (resource, counter) = if depth_only && !desc.is_null() {
        static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
            record(
                Severity::Warning,
                "d3d12",
                format!(
                    "UAV of depth-stencil resource {resource:p} view={view:?} is a null descriptor"
                ),
            );
        }
        (std::ptr::null_mut(), std::ptr::null_mut())
    } else {
        (resource, counter)
    };
    // A null descriptor has no resource planes: its plane follows the view format.
    let native_desc = (!desc.is_null()).then(|| {
        let view = unsafe { desc.read() };
        let format = unsafe { super::xbox_resources::describe_native_resource(resource) }
            .map_or(view[0], |resource| resource.format());
        super::xbox_formats::native_uav_desc(view, format)
    });
    let desc = native_desc
        .as_ref()
        .map_or(desc, |native| native as *const [u32; 10]);
    let shape = (!desc.is_null()).then(|| unsafe { *desc.cast::<[u32; 2]>() });
    super::xbox_descriptors::trace_view(
        dest,
        "UAV",
        format_args!("resource={resource:p} format_dimension={shape:?}"),
    );
    // SAFETY: arguments are forwarded unchanged apart from the plane slice.
    super::xbox_descriptors::write_view_pair(dest, false, |handle| unsafe {
        create(this, resource, counter, desc, handle);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebases_raw_and_structured_buffer_views() {
        assert_eq!(
            rebased_first_element(2, 39, BUFFER_FLAG_RAW, 0, 0x100, 1, 0x200),
            Some(2 + 0x40)
        );
        assert_eq!(rebased_first_element(0, 0, 0, 48, 96, 1, 144), Some(2));
        assert_eq!(rebased_first_element(0, 0, 0, 48, 50, 1, 144), None);
        assert_eq!(rebased_first_element(0, 0, 0, 0, 0, 1, 144), None);
        assert_eq!(rebased_first_element(1, 41, 0, 0, 8, 2, 20), Some(3));
        assert_eq!(rebased_first_element(1, 41, 0, 0, 8, 3, 20), None);
        assert_eq!(
            rebased_first_element(u64::MAX, 41, 0, 0, 8, 1, u64::MAX),
            None
        );
        assert_eq!(std::mem::size_of::<ShaderResourceViewDesc>(), 0x28);
        assert_eq!(std::mem::size_of::<UnorderedAccessViewDesc>(), 0x28);
        assert_eq!(std::mem::size_of::<XboxUnorderedAccessViewDesc>(), 0x30);
    }
}
