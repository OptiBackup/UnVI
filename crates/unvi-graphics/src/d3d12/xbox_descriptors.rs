//! Descriptor heaps handed to the title, with C-ABI struct-return shims.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use unvi_diagnostics::{Severity, record};

use super::com::OwnedInterface;
use super::xbox_abi::{DEVICE_VTABLE, ShadowVtable};

const SLOT_CREATE_DESCRIPTOR_HEAP: usize = 14;
/// IUnknown, ID3D12Object, GetDevice and the three heap accessors.
const DESCRIPTOR_HEAP_SLOTS: usize = 11;
const SLOT_HEAP_GET_DESC: usize = 8;
const SLOT_HEAP_GET_CPU_START: usize = 9;
const SLOT_HEAP_GET_GPU_START: usize = 10;

static HEAP_VTABLE: ShadowVtable = ShadowVtable::new();

const D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV: u32 = 0;
const D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE: u32 = 1;
/// `D3D12_MAX_SHADER_VISIBLE_DESCRIPTOR_HEAP_SIZE_TIER_2`.
const MAX_SHADER_VISIBLE_DESCRIPTORS: u32 = 1_000_000;

#[derive(Clone, Copy)]
struct GpuRange {
    base: u64,
    count: u32,
    increment: u32,
}

impl GpuRange {
    fn contains(self, handle: u64) -> bool {
        self.increment != 0
            && self.base != 0
            && handle.checked_sub(self.base).is_some_and(|offset| {
                offset % u64::from(self.increment) == 0
                    && offset / u64::from(self.increment) < u64::from(self.count)
            })
    }
}

fn bound_ranges() -> &'static Mutex<BTreeMap<usize, Vec<GpuRange>>> {
    static RANGES: OnceLock<Mutex<BTreeMap<usize, Vec<GpuRange>>>> = OnceLock::new();
    RANGES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// # Safety
/// The device and heaps are live native title interfaces; the title owns them.
pub unsafe fn remember_bound_heaps(
    device: *mut c_void,
    list: usize,
    heaps: &[*mut c_void],
) -> bool {
    if device.is_null() || list == 0 || heaps.len() > 2 {
        return false;
    }
    let mut ranges = Vec::with_capacity(heaps.len());
    for &heap in heaps {
        if heap.is_null() {
            return false;
        }
        let Some(method) = HEAP_VTABLE.try_native_slot(heap, SLOT_HEAP_GET_DESC) else {
            return false;
        };
        let get: NativeGetter = unsafe { std::mem::transmute(method) };
        let mut desc = [0u32; 4];
        unsafe { get(heap, desc.as_mut_ptr().cast()) };
        if desc[0] > 1 || desc[1] == 0 || desc[2] & 1 == 0 {
            return false;
        }
        let base = handle_from(heap, SLOT_HEAP_GET_GPU_START);
        let increment = unsafe { descriptor_increment(device, desc[0]) };
        if base == 0 || increment == 0 {
            return false;
        }
        ranges.push(GpuRange {
            base,
            count: desc[1],
            increment,
        });
    }
    bound_ranges()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(list, ranges);
    true
}

pub fn valid_bound_gpu_handle(list: usize, handle: u64) -> bool {
    bound_ranges()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&list)
        .is_some_and(|ranges| ranges.iter().any(|range| range.contains(handle)))
}

/// Xbox CBV/SRV/UAV descriptors are 32 bytes in title memory.
const TITLE_DESCRIPTOR_BYTES: u64 = 32;
/// Windows `ID3D12Device::CopyDescriptorsSimple`.
const SLOT_COPY_DESCRIPTORS_SIMPLE: usize = 24;

/// Title-owned storage of a shader-visible heap. The title writes descriptors
/// there itself and derives GPU handles as `title_address + (gpu - cpu)`.
/// `mirror` is a CPU-only heap of the same size: shader-visible heaps cannot
/// be copy sources, so views created in `cpu` are also created there.
#[derive(Clone, Copy, Debug)]
struct TitleHeap {
    title: u64,
    count: u32,
    cpu: u64,
    gpu: u64,
    increment: u32,
    mirror: u64,
}

impl TitleHeap {
    fn mirror_of(self, native_cpu: u64) -> Option<u64> {
        let offset = native_cpu.checked_sub(self.cpu)?;
        let increment = u64::from(self.increment);
        (self.mirror != 0
            && increment != 0
            && offset % increment == 0
            && offset / increment < u64::from(self.count))
        .then(|| self.mirror + offset)
    }

    fn index(self, title_address: u64) -> Option<u64> {
        let offset = title_address.checked_sub(self.title)?;
        let index = offset / TITLE_DESCRIPTOR_BYTES;
        (offset % TITLE_DESCRIPTOR_BYTES == 0 && index < u64::from(self.count)).then_some(index)
    }

    fn native_gpu(self, title_gpu: u64) -> Option<u64> {
        let address = title_gpu.wrapping_sub(self.gpu.wrapping_sub(self.cpu));
        Some(self.gpu + self.index(address)? * u64::from(self.increment))
    }

    fn native_cpu(self, title_address: u64) -> Option<u64> {
        Some(self.cpu + self.index(title_address)? * u64::from(self.increment))
    }
}

static TITLE_HEAPS: Mutex<Vec<TitleHeap>> = Mutex::new(Vec::new());

struct HeapLifetime {
    cpu: u64,
    count: u32,
    increment: u32,
    mirror: u64,
    _mirror_owner: Option<OwnedInterface>,
}

// D3D12 descriptor heaps are free-threaded COM objects.
unsafe impl Send for HeapLifetime {}

static HEAP_LIFETIMES: Mutex<BTreeMap<usize, HeapLifetime>> = Mutex::new(BTreeMap::new());

// Bounded provenance for the two source slots observed in the composition table.
static COMPOSITION_CPU_HEAPS: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());

fn slot_index(base: u64, increment: u32, count: u32, handle: u64) -> Option<u64> {
    let offset = handle.checked_sub(base)?;
    let increment = u64::from(increment);
    (increment != 0 && offset % increment == 0 && offset / increment < u64::from(count))
        .then(|| offset / increment)
}

pub(super) fn composition_slot(handle: u64) -> Option<&'static str> {
    if std::env::var_os("UNVI_CAPTURE_COMPOSITION_SRV").is_none() {
        return None;
    }
    if TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|heap| {
            [heap.cpu, heap.mirror].into_iter().any(|base| {
                base != 0 && slot_index(base, heap.increment, heap.count, handle) == Some(98)
            })
        })
    {
        return Some("texture98");
    }
    COMPOSITION_CPU_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|&(base, increment)| slot_index(base, increment, 3128, handle) == Some(690))
        .then_some("raw690")
}

/// Native CPU handles holding a CBV UnVI wrote (a view shim, a table constant or a copy
/// of one). Console code may also write descriptor bits by hand, which Windows would
/// read as an arbitrary address; those never enter this set.
static CONSTANT_VIEWS: Mutex<std::collections::BTreeSet<u64>> =
    Mutex::new(std::collections::BTreeSet::new());

fn set_constant_view(handle: u64, constant: bool) {
    let mut views = CONSTANT_VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if constant {
        views.insert(handle);
    } else {
        views.remove(&handle);
    }
}

/// Mirror handles that received a view; copies from any other mirror slot are reported.
static MIRRORED: Mutex<std::collections::BTreeSet<u64>> =
    Mutex::new(std::collections::BTreeSet::new());

/// CPU-only twin of a view destination; lookup does not imply initialization.
fn mirror_handle(dest: u64) -> Option<u64> {
    TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find_map(|heap| heap.mirror_of(dest))
}

fn set_mirror_written(mirror: u64, written: bool) {
    let mut mirrored = MIRRORED.lock().unwrap_or_else(|e| e.into_inner());
    if written {
        mirrored.insert(mirror);
    } else {
        mirrored.remove(&mirror);
    }
}

pub(super) fn trace_view(dest: u64, event: &str, detail: impl std::fmt::Display) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some()) {
        return;
    }
    let slot = TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find_map(|heap| {
            Some((
                heap.cpu,
                slot_index(heap.cpu, heap.increment, heap.count, dest)?,
            ))
        });
    if let Some((heap, slot)) = slot {
        record(
            Severity::Info,
            "native-view-provenance",
            format!("{event} heap={heap:#x} slot={slot} dest={dest:#x} {detail}"),
        );
    }
}

/// A rejected producer must not leave the previous view classified as current.
pub(super) fn reject_view(dest: u64) {
    note_local_view(dest, false);
    trace_view(dest, "rejected", "no native write");
}

/// Publish provenance only after both native writes have returned.
pub(super) fn write_view_pair(dest: u64, constant: bool, mut write: impl FnMut(u64)) {
    write(dest);
    if let Some(mirror) = mirror_handle(dest) {
        write(mirror);
        set_constant_view(mirror, constant);
        set_mirror_written(mirror, true);
    }
    set_constant_view(dest, constant);
    trace_view(dest, "written", format_args!("cbv={constant}"));
}

/// A recording-list snapshot is not a reusable descriptor source.
fn note_local_view(dest: u64, constant: bool) {
    set_constant_view(dest, constant);
    if let Some(mirror) = mirror_handle(dest) {
        set_constant_view(mirror, false);
        set_mirror_written(mirror, false);
    }
}

/// Windows `CreateShaderResourceView`, also created in the CPU mirror.
pub(super) unsafe extern "system" fn create_shader_resource_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    type Create = unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64);
    let create: Create = unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, 18)) };
    // `D3D12_SHADER_RESOURCE_VIEW_DESC` is 40 bytes and starts with its format.
    let native = unsafe { super::xbox_formats::translated::<40>(desc.cast()) };
    let desc = native.as_ref().map_or(desc, |view| view.as_ptr().cast());
    let shape = (!desc.is_null()).then(|| unsafe { *desc.cast::<[u32; 2]>() });
    trace_view(
        dest,
        "SRV",
        format_args!("resource={resource:p} format_dimension={shape:?}"),
    );
    if let Some(slot) = composition_slot(dest) {
        static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
            let resource_desc = if resource.is_null() {
                None
            } else {
                unsafe { super::xbox_resources::describe_native_resource(resource) }
            };
            let view = if desc.is_null() {
                None
            } else {
                Some(unsafe { *desc.cast::<[u32; 10]>() })
            };
            record(
                Severity::Info,
                "composition-srv",
                format!(
                    "native {slot} dest={dest:#x} resource={resource:p} desc={resource_desc:?} view={view:x?}"
                ),
            );
        }
    }
    write_view_pair(dest, false, |handle| unsafe {
        create(this, resource, desc, handle)
    });
}

/// Windows `CreateDepthStencilView` with Xbox-only depth formats translated.
pub(super) unsafe extern "system" fn create_depth_stencil_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    type Create = unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64);
    let create: Create = unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, 21)) };
    // `D3D12_DEPTH_STENCIL_VIEW_DESC` is 24 bytes and starts with its format.
    let native = unsafe { super::xbox_formats::translated::<24>(desc.cast()) };
    let desc = native.as_ref().map_or(desc, |view| view.as_ptr().cast());
    unsafe { create(this, resource, desc, dest) };
}

/// Windows `CopyDescriptorsSimple`; shader-visible sources read their mirror.
type CopySimple = unsafe extern "system" fn(*mut c_void, u32, u64, u64, u32);

fn constant_view(handle: u64) -> bool {
    CONSTANT_VIEWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&handle)
}

unsafe fn copy_view_pair(device: *mut c_void, copy: CopySimple, dest: u64, source: u64) {
    let (source, proven) = readable_source(source);
    let constant = proven && constant_view(source);
    unsafe {
        copy(
            device,
            1,
            dest,
            source,
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        )
    };
    set_constant_view(dest, constant);
    if let Some(mirror) = mirror_handle(dest) {
        if proven {
            unsafe {
                copy(
                    device,
                    1,
                    mirror,
                    source,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                )
            };
        }
        set_constant_view(mirror, constant);
        set_mirror_written(mirror, proven);
    }
}

fn descriptor_handles(start: u64, count: u32, increment: u32) -> impl Iterator<Item = u64> {
    (0..u64::from(count)).map(move |index| start + index * u64::from(increment))
}

unsafe fn native_increment(device: *mut c_void, kind: u32) -> u32 {
    let increment: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(device, 15)) };
    unsafe { increment(device, kind) }
}

pub(super) unsafe extern "system" fn copy_descriptors_simple(
    this: *mut c_void,
    count: u32,
    dest: u64,
    source: u64,
    kind: u32,
) {
    let copy: CopySimple = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_COPY_DESCRIPTORS_SIMPLE))
    };
    if kind != D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV {
        unsafe { copy(this, count, dest, source, kind) };
        return;
    }
    let increment = unsafe { native_increment(this, kind) };
    if increment == 0 {
        return;
    }
    for (dest, source) in
        descriptor_handles(dest, count, increment).zip(descriptor_handles(source, count, increment))
    {
        unsafe { copy_view_pair(this, copy, dest, source) };
    }
}

/// Windows `CopyDescriptors`; shader-visible sources read their mirror.
pub(super) unsafe extern "system" fn copy_descriptors(
    this: *mut c_void,
    dest_count: u32,
    dest_starts: *const u64,
    dest_sizes: *const u32,
    source_count: u32,
    source_starts: *const u64,
    source_sizes: *const u32,
    kind: u32,
) {
    type Copy = unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const u64,
        *const u32,
        u32,
        *const u64,
        *const u32,
        u32,
    );
    let copy: Copy = unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, 23)) };
    if kind != D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        || dest_starts.is_null()
        || source_starts.is_null()
    {
        unsafe {
            copy(
                this,
                dest_count,
                dest_starts,
                dest_sizes,
                source_count,
                source_starts,
                source_sizes,
                kind,
            )
        };
        return;
    }
    let dests = unsafe { std::slice::from_raw_parts(dest_starts, dest_count as usize) };
    let sources = unsafe { std::slice::from_raw_parts(source_starts, source_count as usize) };
    // A null size array means every range holds one descriptor.
    let size = |sizes: *const u32, i: usize| {
        if sizes.is_null() {
            1
        } else {
            unsafe { *sizes.add(i) }
        }
    };
    let total = |sizes, count| (0..count).map(|i| u64::from(size(sizes, i))).sum::<u64>();
    if total(dest_sizes, dests.len()) != total(source_sizes, sources.len()) {
        record(
            Severity::Error,
            "native-descriptors",
            "CopyDescriptors source and destination counts differ",
        );
        return;
    }
    let increment = unsafe { native_increment(this, kind) };
    if increment == 0 {
        return;
    }
    let copy: CopySimple = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_COPY_DESCRIPTORS_SIMPLE))
    };
    let dests = dests
        .iter()
        .enumerate()
        .flat_map(|(i, &start)| descriptor_handles(start, size(dest_sizes, i), increment));
    let sources = sources
        .iter()
        .enumerate()
        .flat_map(|(i, &start)| descriptor_handles(start, size(source_sizes, i), increment));
    for (dest, source) in dests.zip(sources) {
        unsafe { copy_view_pair(this, copy, dest, source) };
    }
}

/// Copy source for `source`: its mirror when it lies in a shader-visible heap.
fn readable_source(source: u64) -> (u64, bool) {
    let Some(mirror) = mirror_handle(source) else {
        return (source, true);
    };
    let proven = MIRRORED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&mirror);
    if !proven {
        record(
            Severity::Warning,
            "native-descriptors",
            format!("shader-visible source {source:#x} was not created through a view shim"),
        );
    }
    (mirror, proven)
}

/// Native GPU handle of a table the title addressed in its own descriptor storage.
pub fn title_table_gpu_handle(handle: u64) -> Option<u64> {
    TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find_map(|heap| heap.native_gpu(handle))
}

/// Create a CBV directly at the original table slot, without copying an
/// uninitialized source descriptor or reusing an in-flight upload.
///
/// # Safety
/// The caller owns the recording list and has verified the title CB bytes.
pub unsafe fn create_table_constant(
    device: *mut c_void,
    list: *mut c_void,
    table: u64,
    offset: u32,
    bytes: &[u8],
) -> Result<u64, i32> {
    use windows_sys::Win32::Foundation::E_INVALIDARG;
    let title = table.checked_add(u64::from(offset)).ok_or(E_INVALIDARG)?;
    let heap = TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|heap| heap.index(table).is_some())
        .ok_or(E_INVALIDARG)?;
    let dest = heap.native_cpu(title).ok_or(E_INVALIDARG)?;
    let gpu_handle = heap
        .gpu
        .checked_add(heap.index(title).ok_or(E_INVALIDARG)? * u64::from(heap.increment))
        .ok_or(E_INVALIDARG)?;
    if !valid_bound_gpu_handle(list as usize, gpu_handle) {
        record(
            Severity::Warning,
            "native-table-cbv",
            format!("list={list:p} has no heap holding {gpu_handle:#x} bound"),
        );
        return Err(E_INVALIDARG);
    }
    let (gpu, size) =
        unsafe { super::native_clear_data::snapshot_constant(device, list, dest, bytes) }
            .inspect_err(|hr| {
                record(
                    Severity::Warning,
                    "native-table-cbv",
                    format!(
                        "snapshot of {} bytes for list={list:p} failed: {hr:#010x}",
                        bytes.len()
                    ),
                )
            })?;
    #[repr(C)]
    struct ConstantView {
        address: u64,
        size: u32,
    }
    let desc = ConstantView { address: gpu, size };
    type Create = unsafe extern "system" fn(*mut c_void, *const ConstantView, u64);
    let create: Create = unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(device, 17)) };
    unsafe { create(device, &desc, dest) };
    note_local_view(dest, true);
    record(
        Severity::Info,
        "native-table-cbv",
        format!(
            "list={list:p} title={title:#x} gpu_handle={gpu_handle:#x} buffer={gpu:#x} bytes={} aligned={size}",
            bytes.len()
        ),
    );
    Ok(gpu_handle)
}

/// Create a table-local raw SRV from the original composition allocation.
///
/// # Safety
/// The caller owns the recording list and verified the source view and bytes.
pub unsafe fn create_table_composition_raw(
    device: *mut c_void,
    list: *mut c_void,
    table: u64,
    raw: &super::xbox_views::CompositionRaw,
) -> Result<(), i32> {
    use windows_sys::Win32::Foundation::E_INVALIDARG;
    let heap = TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|heap| heap.index(table).is_some())
        .ok_or(E_INVALIDARG)?;
    let dest = heap.native_cpu(table).ok_or(E_INVALIDARG)?;
    let gpu_handle = heap
        .gpu
        .checked_add(heap.index(table).ok_or(E_INVALIDARG)? * u64::from(heap.increment))
        .ok_or(E_INVALIDARG)?;
    if !valid_bound_gpu_handle(list as usize, gpu_handle) {
        return Err(E_INVALIDARG);
    }
    let (gpu, resource) = unsafe {
        super::native_clear_data::snapshot_composition_raw(device, list, dest, &raw.bytes)?
    };
    unsafe { super::xbox_views::write_composition_raw(device, resource, dest) };
    note_local_view(dest, false);
    record(
        Severity::Info,
        "composition-raw-upload",
        format!(
            "list={list:p} table={table:#x} source={:#x} original={:#x} gpu={gpu:#x} bytes=128",
            raw.source, raw.address
        ),
    );
    Ok(())
}

/// Mirror the title's descriptor copies into the native heap. Each copy is the
/// byte offset inside the table at `table` and the native source CPU handle.
///
/// # Safety
/// `device` is the live native title device; sources are live CPU descriptors.
/// `copies`: byte offset in the table, native source CPU handle, and whether the
/// entry is a constant buffer view.
pub unsafe fn copy_into_title_table(
    device: *mut c_void,
    table: u64,
    copies: &[(u32, u64, bool)],
) -> Result<(), u64> {
    let heap = TITLE_HEAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|heap| heap.index(table).is_some())
        .ok_or(table)?;
    let copy: CopySimple = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(device, SLOT_COPY_DESCRIPTORS_SIMPLE))
    };
    for &(offset, source, constant) in copies {
        let title = table + u64::from(offset);
        let dest = heap.native_cpu(title).ok_or(title)?;
        if source == 0 {
            return Err(title);
        }
        let known = constant_view(source);
        if constant && !known {
            // shortcut: a CBV the console wrote by hand (or copied in a multi-descriptor
            // range) reads as zeros; upgrade by rebuilding it from its constant data.
            type Create = unsafe extern "system" fn(*mut c_void, *const c_void, u64);
            let create: Create =
                unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(device, 17)) };
            unsafe { create(device, std::ptr::null(), dest) };
            note_local_view(dest, false);
            static NULLED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if NULLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
                record(
                    Severity::Warning,
                    "native-descriptors",
                    format!(
                        "table CBV title={title:#x} source={source:#x} not written by UnVI; bound as null"
                    ),
                );
            }
            continue;
        }
        if let Some(slot) = composition_slot(source) {
            static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                record(
                    Severity::Info,
                    "composition-srv",
                    format!(
                        "table {slot} source={source:#x} title={title:#x} dest={dest:#x} offset={offset:#x}"
                    ),
                );
            }
        }
        static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
            record(
                Severity::Info,
                "native-descriptors",
                format!("table copy title={title:#x} dest={dest:#x} source={source:#x}"),
            );
        }
        unsafe { copy_view_pair(device, copy, dest, source) };
    }
    Ok(())
}

pub(super) fn discard_list(list: usize) {
    bound_ranges()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&list);
}

#[cfg(test)]
pub(super) unsafe fn test_copy_cbv_through_mirror(
    device: *mut c_void,
    cpu: u64,
    mirror: u64,
    increment: u32,
    address: u64,
    size: u32,
) {
    let heap = TitleHeap {
        title: 0,
        cpu,
        gpu: 0,
        mirror,
        count: 2,
        increment,
    };
    TITLE_HEAPS.lock().unwrap().push(heap);
    let table = unsafe { *device.cast::<*const usize>() };
    let create: unsafe extern "system" fn(*mut c_void, *const [u64; 2], u64) =
        unsafe { std::mem::transmute(*table.add(17)) };
    let copy: CopySimple = unsafe { std::mem::transmute(*table.add(24)) };
    write_view_pair(cpu, true, |handle| unsafe {
        create(device, &[address, u64::from(size)], handle);
    });
    let dest = cpu + u64::from(increment);
    unsafe { copy_view_pair(device, copy, dest, cpu) };
    let valid = constant_view(dest) && readable_source(dest).1;
    TITLE_HEAPS.lock().unwrap().retain(|entry| entry.cpu != cpu);
    for handle in [cpu, dest, mirror, mirror + u64::from(increment)] {
        set_constant_view(handle, false);
        set_mirror_written(handle, false);
    }
    assert!(valid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a native D3D12 adapter"]
    fn descriptor_heap_provenance_retires_on_final_release() {
        use super::super::{Guid, create_native_device11, xbox_abi::install_device_shims};
        let iid = Guid {
            data1: 0x8efb471d,
            data2: 0x616c,
            data3: 0x4f49,
            data4: [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
        };
        unsafe {
            let mut out = std::ptr::null_mut();
            let device = OwnedInterface::from_output(
                create_native_device11(std::ptr::null_mut(), &mut out),
                out,
            )
            .unwrap();
            install_device_shims(device.as_ptr());
            let desc = XboxDescriptorHeapDesc {
                kind: 0,
                count: 4,
                flags: 1,
                node_mask: 0,
                cpu_address: 0x7780_0000,
                size: 128,
            };
            out = std::ptr::null_mut();
            let hr =
                create_descriptor_heap(device.as_ptr(), &desc, (&raw const iid).cast(), &mut out);
            let heap = OwnedInterface::from_output(hr, out).unwrap();
            let identity = heap.as_ptr() as usize;
            let cpu = handle_from(heap.as_ptr(), SLOT_HEAP_GET_CPU_START);
            let mirror = mirror_handle(cpu).unwrap();
            let create: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
                std::mem::transmute(DEVICE_VTABLE.native_slot(device.as_ptr(), 17));
            write_view_pair(cpu, true, |handle| {
                create(device.as_ptr(), std::ptr::null(), handle)
            });
            assert!(constant_view(cpu) && constant_view(mirror));
            reject_view(cpu);
            assert!(!constant_view(cpu) && !readable_source(cpu).1);
            write_view_pair(cpu, true, |handle| {
                create(device.as_ptr(), std::ptr::null(), handle)
            });
            let held = heap.clone();
            drop(heap);
            assert!(HEAP_LIFETIMES.lock().unwrap().contains_key(&identity));
            assert!(readable_source(cpu).1);
            drop(held);
            assert!(!HEAP_LIFETIMES.lock().unwrap().contains_key(&identity));
            assert!(mirror_handle(cpu).is_none());
            assert!(!constant_view(cpu) && !constant_view(mirror));
            assert!(!MIRRORED.lock().unwrap().contains(&mirror));
        }
    }

    #[test]
    #[ignore = "requires native D3D12 with the debug layer"]
    fn explicitly_null_uavs_initialize_the_requested_view() {
        use super::super::{Guid, create_native_device11, xbox_abi::install_device_shims};
        assert!(super::super::debug::enable(), "D3D12 debug layer required");
        let iid = Guid {
            data1: 0x8efb471d,
            data2: 0x616c,
            data3: 0x4f49,
            data4: [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
        };
        unsafe {
            let mut out = std::ptr::null_mut();
            let device = OwnedInterface::from_output(
                create_native_device11(std::ptr::null_mut(), &mut out),
                out,
            )
            .unwrap();
            install_device_shims(device.as_ptr());
            let desc = XboxDescriptorHeapDesc {
                kind: 0,
                count: 5,
                flags: 1,
                node_mask: 0,
                cpu_address: 0x7781_0000,
                size: 160,
            };
            out = std::ptr::null_mut();
            let hr =
                create_descriptor_heap(device.as_ptr(), &desc, (&raw const iid).cast(), &mut out);
            let heap = OwnedInterface::from_output(hr, out).unwrap();
            let cpu = handle_from(heap.as_ptr(), SLOT_HEAP_GET_CPU_START);
            let increment = native_increment(device.as_ptr(), 0);
            for (handle, dimension) in descriptor_handles(cpu, 5, increment).zip([2, 4, 5, 8, 1]) {
                let view = [42, dimension, 0, 0, 0, 0, 0, 0, 0, 0];
                super::super::xbox_views::create_unordered_access_view(
                    device.as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &view,
                    handle,
                );
                assert!(readable_source(handle).1);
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

    #[test]
    fn mirror_provenance_follows_completed_writes_and_copies() {
        let heap = TitleHeap {
            title: 0x7770_0000,
            cpu: 0x7771_0000,
            gpu: 0x7772_0000,
            mirror: 0x7773_0000,
            count: 4,
            increment: 32,
        };
        TITLE_HEAPS.lock().unwrap().push(heap);
        let source = heap.cpu;
        let dest = source + 32;
        let ordinary = 0x7774_0000;
        let mut writes = Vec::new();
        write_view_pair(source, true, |handle| {
            assert!(!constant_view(source));
            assert!(!MIRRORED.lock().unwrap().contains(&heap.mirror));
            writes.push(handle);
        });
        assert_eq!(writes, [source, heap.mirror]);
        assert!(constant_view(source));
        assert!(constant_view(heap.mirror));

        unsafe extern "system" fn copy(
            context: *mut c_void,
            count: u32,
            dest: u64,
            source: u64,
            kind: u32,
        ) {
            assert_eq!((count, kind), (1, 0));
            unsafe { &mut *context.cast::<Vec<(u64, u64)>>() }.push((dest, source));
        }
        let mut copies: Vec<(u64, u64)> = Vec::new();
        let context = (&mut copies as *mut Vec<(u64, u64)>).cast();
        unsafe {
            copy_view_pair(context, copy, dest, source);
            copy_view_pair(context, copy, ordinary, dest);
        }
        assert_eq!(
            copies,
            [
                (dest, heap.mirror),
                (heap.mirror + 32, heap.mirror),
                (ordinary, heap.mirror + 32)
            ]
        );
        assert!(constant_view(dest));
        assert!(constant_view(ordinary));
        write_view_pair(dest, false, |_| {});
        assert!(!constant_view(dest));
        assert!(!constant_view(heap.mirror + 32));
        note_local_view(dest, true);
        assert_eq!(readable_source(dest), (heap.mirror + 32, false));

        // A local snapshot does not make its stale mirror a valid copy source.
        copies.clear();
        unsafe { copy_view_pair(context, copy, source, dest) };
        assert_eq!(copies, [(source, heap.mirror + 32)]);
        assert!(!constant_view(source));
        assert!(!readable_source(source).1);
        assert_eq!(
            descriptor_handles(100, 3, 32).collect::<Vec<_>>(),
            [100, 132, 164]
        );

        TITLE_HEAPS.lock().unwrap().retain(|h| h.cpu != heap.cpu);
        for handle in [source, dest, heap.mirror, heap.mirror + 32, ordinary] {
            set_constant_view(handle, false);
            set_mirror_written(handle, false);
        }
    }
    #[test]
    fn gpu_handle_must_be_aligned_and_inside_heap() {
        let range = GpuRange {
            base: 0x1000,
            count: 2,
            increment: 32,
        };
        assert!(range.contains(0x1000));
        assert!(range.contains(0x1020));
        assert!(!range.contains(0x1021));
        assert!(!range.contains(0x1040));
        assert!(!range.contains(0xfffffe2c14e7ef00));
    }

    #[test]
    fn provenance_slots_require_exact_aligned_heap_index() {
        assert_eq!(slot_index(0x1000, 32, 3128, 0x1000 + 690 * 32), Some(690));
        assert_eq!(slot_index(0x1000, 32, 3128, 0x1001 + 690 * 32), None);
        assert_eq!(slot_index(0x1000, 32, 3128, 0x1000 + 3128 * 32), None);
        assert_eq!(slot_index(0x1000, 0, 3128, 0x1000), None);
    }

    #[test]
    fn title_table_handles_map_onto_native_heap() {
        // Values observed in v60: title storage 0xfda0000, native cpu/gpu starts.
        let heap = TitleHeap {
            title: 0xfda0000,
            count: 1_245_184,
            cpu: 0x22d7bff0000,
            gpu: 0x100580000,
            increment: 32,
            mirror: 0x5000_0000,
        };
        assert_eq!(heap.mirror_of(0x22d7bff0c40), Some(0x5000_0c40));
        assert_eq!(heap.mirror_of(0x22d7bff0c41), None);
        assert_eq!(heap.mirror_of(0x22d7bfeffe0), None);
        assert_eq!(heap.native_gpu(0xfffffdd394e6ef00), Some(0x1010bef00));
        assert_eq!(heap.native_cpu(0x108def00), Some(0x22d7bff0000 + 0xb3ef00));
        assert_eq!(heap.native_cpu(0x108def01), None);
        assert_eq!(heap.native_cpu(0xfd9ffe0), None);
        let wider = TitleHeap {
            increment: 64,
            ..heap
        };
        assert_eq!(wider.native_cpu(0xfda0020), Some(0x22d7bff0040));
    }
}

pub(super) unsafe extern "system" fn descriptor_increment(this: *mut c_void, kind: u32) -> u32 {
    if kind >= 4 {
        // shortcut: reject non-Windows heap kinds until their title-side use is identified.
        record(
            Severity::Warning,
            "native-descriptors",
            format!("non-Windows descriptor heap kind {kind:#x}"),
        );
        return 0;
    }
    let result = unsafe { native_increment(this, kind) };
    record(
        Severity::Info,
        "native-descriptors",
        format!("heap kind={kind} increment={result}"),
    );
    result
}

/// The title's descriptor: Windows `D3D12_DESCRIPTOR_HEAP_DESC` followed by
/// the title-owned CPU address and byte size of the descriptor storage.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct XboxDescriptorHeapDesc {
    kind: u32,
    count: u32,
    flags: u32,
    node_mask: u32,
    cpu_address: u64,
    size: u64,
}

type CreateDescriptorHeap = unsafe extern "system" fn(
    *mut c_void,
    *const XboxDescriptorHeapDesc,
    *const c_void,
    *mut *mut c_void,
) -> i32;
/// Every native accessor writes through a hidden return pointer.
type NativeGetter = unsafe extern "system" fn(*mut c_void, *mut c_void) -> *mut c_void;

/// `D3D12_DESCRIPTOR_HEAP_DESC` is 16 bytes: hidden pointer in `rcx`.
unsafe extern "system" fn get_desc(first: *mut c_void, second: *mut c_void) -> *mut c_void {
    let (this, ret) = HEAP_VTABLE.this_and_ret(first, second);
    // SAFETY: the slot holds the native GetDesc.
    let original: NativeGetter =
        unsafe { std::mem::transmute(HEAP_VTABLE.native_slot(this, SLOT_HEAP_GET_DESC)) };
    // SAFETY: arguments are forwarded with the Windows register order.
    unsafe { original(this, ret) }
}

/// Descriptor handles are 8 bytes, so the title expects them in `rax`.
fn handle_from(this: *mut c_void, slot: usize) -> u64 {
    // SAFETY: `slot` holds a native handle getter.
    let original: NativeGetter =
        unsafe { std::mem::transmute(HEAP_VTABLE.native_slot(this, slot)) };
    let mut handle = 0u64;
    // SAFETY: `handle` is a writable 8-byte return slot.
    unsafe { original(this, (&raw mut handle).cast()) };
    handle
}

unsafe extern "system" fn get_cpu_start(this: *mut c_void) -> u64 {
    handle_from(this, SLOT_HEAP_GET_CPU_START)
}

unsafe extern "system" fn get_gpu_start(this: *mut c_void) -> u64 {
    handle_from(this, SLOT_HEAP_GET_GPU_START)
}

unsafe extern "system" fn release_heap(this: *mut c_void) -> u32 {
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(HEAP_VTABLE.native_slot(this, 2)) };
    let mut heaps = HEAP_LIFETIMES.lock().unwrap_or_else(|e| e.into_inner());
    let remaining = unsafe { release(this) };
    if remaining == 0
        && let Some(heap) = heaps.remove(&(this as usize))
    {
        TITLE_HEAPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|h| h.cpu != heap.cpu);
        COMPOSITION_CPU_HEAPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&(cpu, _)| cpu != heap.cpu);
        let in_heap = |handle| {
            [heap.cpu, heap.mirror].into_iter().any(|base| {
                base != 0 && slot_index(base, heap.increment, heap.count, handle).is_some()
            })
        };
        CONSTANT_VIEWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&handle| !in_heap(handle));
        MIRRORED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&handle| !in_heap(handle));
        // The owned CPU mirror is released with its final title heap reference.
    }
    remaining
}

/// Native `CreateDescriptorHeap` whose result gets the heap shadow vtable.
pub(super) unsafe extern "system" fn create_descriptor_heap(
    this: *mut c_void,
    desc: *const XboxDescriptorHeapDesc,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if desc.is_null() {
        return windows_sys::Win32::Foundation::E_POINTER;
    }
    // SAFETY: the slot holds the native CreateDescriptorHeap.
    let create: CreateDescriptorHeap = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_DESCRIPTOR_HEAP))
    };
    // SAFETY: arguments are forwarded unchanged.
    let mut hr = unsafe { create(this, desc, iid, out) };
    // SAFETY: checked non-null above; the title passes the extended layout.
    let mut desc = unsafe { desc.read() };
    if hr < 0
        && desc.kind == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        && desc.flags & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE != 0
        && desc.count > MAX_SHADER_VISIBLE_DESCRIPTORS
    {
        // shortcut: the Xbox heap is larger than the Windows tier-2 limit, track the highest index the title uses if it ever exceeds the clamp.
        record(
            Severity::Warning,
            "d3d12",
            format!(
                "shader-visible heap of {} descriptors clamped to {MAX_SHADER_VISIBLE_DESCRIPTORS}",
                desc.count
            ),
        );
        desc.count = MAX_SHADER_VISIBLE_DESCRIPTORS;
        // SAFETY: `desc` is a valid local copy of the extended descriptor.
        hr = unsafe { create(this, &desc, iid, out) };
    }
    record(
        Severity::Info,
        "d3d12",
        format!("CreateDescriptorHeap {desc:?} -> {hr:#010x}"),
    );
    if hr >= 0 && !out.is_null() && !unsafe { *out }.is_null() {
        // SAFETY: success stored a live native descriptor heap.
        unsafe {
            HEAP_VTABLE.install(
                *out,
                DESCRIPTOR_HEAP_SLOTS,
                &[
                    (2, release_heap as *const () as usize),
                    (SLOT_HEAP_GET_DESC, get_desc as usize),
                    (SLOT_HEAP_GET_CPU_START, get_cpu_start as usize),
                    (SLOT_HEAP_GET_GPU_START, get_gpu_start as usize),
                ],
            )
        };
        let cpu = handle_from(unsafe { *out }, SLOT_HEAP_GET_CPU_START);
        let gpu = if desc.flags & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE != 0 {
            handle_from(unsafe { *out }, SLOT_HEAP_GET_GPU_START)
        } else {
            0
        };
        record(
            Severity::Info,
            "native-descriptors",
            format!(
                "heap kind={} count={} cpu={cpu:#x} gpu={gpu:#x} title_cpu={:#x}",
                desc.kind, desc.count, desc.cpu_address
            ),
        );
        if desc.kind != D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV {
            return hr;
        }
        let increment = unsafe { descriptor_increment(this, desc.kind) };
        let mut heaps = HEAP_LIFETIMES.lock().unwrap_or_else(|e| e.into_inner());
        let mut lifetime = HeapLifetime {
            cpu,
            count: desc.count,
            increment,
            mirror: 0,
            _mirror_owner: None,
        };
        if gpu == 0
            && desc.count == 3128
            && std::env::var_os("UNVI_CAPTURE_COMPOSITION_SRV").is_some()
        {
            COMPOSITION_CPU_HEAPS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((cpu, increment));
        }
        if gpu != 0 && desc.cpu_address != 0 {
            let mirror_desc = XboxDescriptorHeapDesc {
                flags: 0,
                cpu_address: 0,
                size: 0,
                ..desc
            };
            let mut mirror_heap = std::ptr::null_mut();
            let mirror_hr = unsafe { create(this, &mirror_desc, iid, &mut mirror_heap) };
            let owner = unsafe { OwnedInterface::from_output(mirror_hr, mirror_heap) }.ok();
            let mirror = if let Some(owner) = &owner {
                let mirror_heap = owner.as_ptr();
                let get: NativeGetter = unsafe {
                    std::mem::transmute(
                        *(*mirror_heap.cast::<*const usize>()).add(SLOT_HEAP_GET_CPU_START),
                    )
                };
                let mut start = 0u64;
                unsafe { get(mirror_heap, (&raw mut start).cast()) };
                start
            } else {
                0
            };
            lifetime.mirror = mirror;
            lifetime._mirror_owner = owner;
            record(
                Severity::Info,
                "native-descriptors",
                format!(
                    "CPU mirror of title heap {:#x}: {mirror_hr:#010x} cpu={mirror:#x}",
                    desc.cpu_address
                ),
            );
            TITLE_HEAPS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(TitleHeap {
                    title: desc.cpu_address,
                    count: desc.count,
                    cpu,
                    gpu,
                    increment,
                    mirror,
                });
        }
        heaps.insert(unsafe { *out } as usize, lifetime);
    }
    hr
}
