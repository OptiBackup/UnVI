//! CPU mappings of title textures that Windows places in CPU-inaccessible heaps.
//!
//! Xbox memory is unified: the title maps DEFAULT textures, or uses a texture's
//! GPU address, and keeps writing them from the CPU. Windows cannot map those
//! heaps, so each such texture owns one CPU shadow for its whole lifetime. The
//! shadows are write-watched; at each title submission, the textures whose
//! shadow the CPU wrote are copied to the native texture on the same queue
//! before the title's lists.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::sync::Mutex;

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_OUTOFMEMORY};
use windows_sys::core::HRESULT;

use super::buffers::{BufferMemory, NativeBuffer};
use super::com::OwnedInterface;
use super::commands::{ClosedComputeList, ComputeCommands, execute_compute_lists};
use super::fence::NativeFence;
use super::xbox_abi::DEVICE_VTABLE;
use unvi_xg::texture::Layout;

/// Largest single texture shadow accepted (a 16k x 16k RGBA8 surface).
const MAX_SHADOW_BYTES: usize = 1 << 30;
const PAGE_BYTES: usize = 4096;
const MEM_COMMIT_RESERVE: u32 = 0x3000;
const MEM_WRITE_WATCH: u32 = 0x20_0000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 4;
const WRITE_WATCH_FLAG_RESET: u32 = 1;
/// Windows `ID3D12Device::GetCopyableFootprints`.
const SLOT_GET_COPYABLE_FOOTPRINTS: usize = 38;
/// Windows `ID3D12GraphicsCommandList::CopyBufferRegion` and `CopyTextureRegion`.
const SLOT_COPY_BUFFER_REGION: usize = 15;
const SLOT_COPY_TEXTURE_REGION: usize = 16;
const DIMENSION_TEXTURE3D: u32 = 4;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
    fn GetWriteWatch(
        flags: u32,
        base: *mut c_void,
        size: usize,
        addresses: *mut *mut c_void,
        count: *mut usize,
        granularity: *mut u32,
    ) -> u32;
}

/// Windows `D3D12_RANGE`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct Range {
    pub begin: usize,
    pub end: usize,
}

/// Windows `D3D12_PLACED_SUBRESOURCE_FOOTPRINT`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PlacedFootprint {
    offset: u64,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
}

/// Windows `D3D12_TEXTURE_COPY_LOCATION`: a subresource index or a placed footprint.
#[repr(C)]
struct CopyLocation {
    resource: *mut c_void,
    kind: u32,
    footprint: PlacedFootprint,
}

struct Shadow {
    memory: *mut u8,
    size: usize,
    maps: usize,
    dirty: bool,
    /// Native Releases in progress; `flush` leaves the resource alone meanwhile.
    releasing: u32,
    /// The console layout the title writes in; `None`: the native copy footprints.
    title: Option<Layout>,
    /// Created by a buffer Map: uploaded with CopyBufferRegion. Texture shadows keep
    /// their footprint copies even when UnVI backs the texture with a native buffer.
    buffer: bool,
}

// SAFETY: the registry owns each allocation; the title writes through its own pointer copy.
unsafe impl Send for Shadow {}

impl Shadow {
    /// Whether the CPU wrote the shadow since the last check; the watch is reset.
    fn take_written(&self) -> Result<bool, u32> {
        let mut pages = vec![null_mut(); self.size.div_ceil(PAGE_BYTES)];
        let mut count = pages.len();
        let mut granularity = 0;
        let failed = unsafe {
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                self.memory.cast(),
                self.size,
                pages.as_mut_ptr(),
                &mut count,
                &mut granularity,
            )
        };
        if failed == 0 {
            Ok(count > 0)
        } else {
            Err(failed)
        }
    }
}

/// Copies submitted to the GPU, kept until their fence completes.
struct Flight {
    _upload: NativeBuffer,
    _list: ClosedComputeList,
    _resource: OwnedInterface,
    queue: OwnedInterface,
    fence: NativeFence,
    signal: HRESULT,
}

// SAFETY: native D3D12 objects are free-threaded; the registry serializes access.
unsafe impl Send for Flight {}

static SHADOWS: Mutex<BTreeMap<usize, Shadow>> = Mutex::new(BTreeMap::new());
static FLIGHTS: Mutex<Vec<Flight>> = Mutex::new(Vec::new());
static FLUSH: Mutex<()> = Mutex::new(());

/// Writes through a kernel or another mapped alias need not trigger GetWriteWatch.
pub(super) fn note_written(address: usize, size: usize) {
    let Some(end) = address.checked_add(size).filter(|_| size != 0) else {
        return;
    };
    let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
    for shadow in shadows.values_mut() {
        let start = shadow.memory as usize;
        if start < end
            && start
                .checked_add(shadow.size)
                .is_some_and(|stop| address < stop)
        {
            shadow.dirty = true;
        }
    }
}

/// Map shadows are on unless `UNVI_TEXTURE_MAP_SHADOW=0` disables them for diagnosis.
pub(super) fn shadows_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("UNVI_TEXTURE_MAP_SHADOW").is_none_or(|v| v != "0"))
}

/// CPU base of `resource`'s shadow, created on the first map. `range.end`
/// is the extent the title reads or writes in its own layout, `title`.
pub(super) fn map(
    resource: usize,
    subresource: u32,
    range: Option<Range>,
    title: Option<Layout>,
) -> Result<*mut c_void, HRESULT> {
    // shortcut: the observed callers map subresource 0 of single-mip textures; other
    // subresources need the title's per-subresource XG offsets before sharing a shadow.
    let Some(range) = range.filter(|r| subresource == 0 && r.begin <= r.end) else {
        return Err(E_INVALIDARG);
    };
    let whole = title.as_ref().map_or(0, |layout| layout.size as usize);
    let memory = shadow(resource, range.end.max(whole), title)?;
    let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
    let shadow = shadows.get_mut(&resource).ok_or(E_INVALIDARG)?;
    shadow.maps = shadow.maps.checked_add(1).ok_or(E_INVALIDARG)?;
    Ok(memory.cast())
}

/// CPU base of a whole-buffer shadow for a buffer Windows cannot map.
pub(super) fn map_buffer(resource: usize, size: usize) -> Result<*mut c_void, HRESULT> {
    let memory = map(
        resource,
        0,
        Some(Range {
            begin: 0,
            end: size,
        }),
        None,
    )?;
    let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
    shadows.get_mut(&resource).ok_or(E_INVALIDARG)?.buffer = true;
    Ok(memory)
}

/// Pair only successful shadow Maps; a texture address alone is not a Map.
pub(super) fn unmap(resource: usize, subresource: u32) -> bool {
    if subresource != 0 {
        return false;
    }
    let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
    let Some(shadow) = shadows.get_mut(&resource) else {
        return false;
    };
    if shadow.maps == 0 {
        return false;
    }
    shadow.maps -= 1;
    true
}

/// Address of `resource`'s texture memory: Xbox textures live in unified memory,
/// so their GPU address is also where the title writes them from the CPU.
pub(super) fn texture_address(
    resource: usize,
    size: usize,
    title: Option<Layout>,
) -> Result<u64, HRESULT> {
    shadow(resource, size, title).map(|memory| memory as u64)
}

/// The persistent shadow of `resource`, created with at least `size` bytes.
fn shadow(resource: usize, size: usize, title: Option<Layout>) -> Result<*mut u8, HRESULT> {
    let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(shadow) = shadows.get(&resource) {
        // A larger later request cannot move memory the title already holds pointers to.
        return if size <= shadow.size {
            Ok(shadow.memory)
        } else {
            Err(E_INVALIDARG)
        };
    }
    if size == 0 || size > MAX_SHADOW_BYTES {
        return Err(E_INVALIDARG);
    }
    // Zeroed, 64 KiB aligned and write-watched.
    let memory = unsafe {
        VirtualAlloc(
            null_mut(),
            size,
            MEM_COMMIT_RESERVE | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        )
    }
    .cast::<u8>();
    if memory.is_null() {
        return Err(E_OUTOFMEMORY);
    }
    shadows.insert(
        resource,
        Shadow {
            memory,
            size,
            maps: 0,
            dirty: false,
            releasing: 0,
            title,
            buffer: false,
        },
    );
    record(
        Severity::Info,
        "native-texture-map",
        format!("CPU shadow resource={resource:#x} bytes={size}"),
    );
    Ok(memory)
}

/// Drop the shadow of a resource whose last reference was released.
#[cfg(test)]
pub(super) fn forget(resource: usize) {
    let shadow = SHADOWS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&resource);
    if let Some(shadow) = shadow {
        // SAFETY: allocated by VirtualAlloc in `shadow` and removed from the registry.
        unsafe { VirtualFree(shadow.memory.cast(), 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
pub(super) fn reset_test_write_watch(resource: usize) -> bool {
    SHADOWS
        .lock()
        .unwrap()
        .get(&resource)
        .unwrap()
        .take_written()
        .unwrap()
}

/// Serialize final Release with acquiring a reference for a shadow upload.
pub(super) unsafe fn release_with_shadow(
    resource: *mut c_void,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
) -> u32 {
    let key = resource as usize;
    // Marked while releasing so `flush` never retains a resource that may be dying.
    let marked = SHADOWS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get_mut(&key)
        .map(|shadow| {
            shadow.releasing += 1;
            shadow.memory
        });
    // Never hold SHADOWS across a native Release: the debug layer's destruction
    // callbacks take its own lock and then call back in here (lock-order deadlock).
    let remaining = unsafe { release(resource) };
    let Some(memory) = marked else {
        return remaining;
    };
    let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
    // The address may already belong to a new resource with a shadow of its own.
    let ours = match shadows.get_mut(&key) {
        Some(shadow) if shadow.memory == memory => {
            shadow.releasing -= 1;
            true
        }
        _ => false,
    };
    let shadow = (ours && remaining == 0)
        .then(|| shadows.remove(&key))
        .flatten();
    drop(shadows);
    if let Some(shadow) = shadow {
        unsafe { VirtualFree(shadow.memory.cast(), 0, MEM_RELEASE) };
    }
    remaining
}

/// Copies every CPU-written shadow to its native texture on `queue`, ahead of the
/// title lists submitted next on it.
///
/// A shadow in a console layout is detiled into the native copy footprints; one
/// without is copied as those footprints. The copy relies on the texture's
/// COMMON-state promotion.
///
/// # Safety
/// `device` is the title device and `queue` its live queue of `kind` (0 or 2).
pub unsafe fn flush(device: *mut c_void, queue: *mut c_void, kind: u32) -> Result<(), HRESULT> {
    if device.is_null() || queue.is_null() || !matches!(kind, 0 | 2) {
        return Ok(());
    }
    let _flush = FLUSH.lock().unwrap_or_else(|error| error.into_inner());
    let _scan = super::memory_observer::begin_stable_scan();
    {
        let mut flights = FLIGHTS.lock().unwrap_or_else(|error| error.into_inner());
        flights.retain(|flight| flight.fence.completed_value() != 1);
        for flight in flights.iter() {
            if flight.signal < 0 {
                return Err(flight.signal);
            }
            if flight.fence.completed_value() == u64::MAX {
                return Err(0x887a0005u32 as i32);
            }
            if flight.queue.as_ptr() != queue {
                let hr = unsafe { flight.fence.wait_on(queue, 1) };
                if hr < 0 {
                    return Err(hr);
                }
            }
        }
    }
    let written: Vec<(OwnedInterface, *const u8, usize, Option<Layout>, bool)> = {
        let mut shadows = SHADOWS.lock().unwrap_or_else(|error| error.into_inner());
        // Preserve every dirty flag before retaining resources; a failed watch cannot
        // be interpreted as a clean texture or drop COM references under this lock.
        for (&resource, shadow) in shadows.iter_mut() {
            match shadow.take_written() {
                Ok(written) => shadow.dirty |= written,
                Err(status) => {
                    shadow.dirty = true;
                    record(
                        Severity::Error,
                        "native-texture-map",
                        format!("GetWriteWatch resource={resource:#x} status={status:#x}"),
                    );
                    return Err(E_FAIL);
                }
            }
        }
        shadows
            .iter()
            .filter_map(|(&resource, shadow)| {
                if !shadow.dirty || shadow.releasing != 0 {
                    return None;
                }
                let resource =
                    unsafe { OwnedInterface::retain(NonNull::new(resource as *mut c_void)?) };
                Some((
                    resource,
                    shadow.memory.cast_const(),
                    shadow.size,
                    shadow.title.clone(),
                    shadow.buffer,
                ))
            })
            .collect()
    };
    for (resource, memory, size, title, buffer) in written {
        let identity = resource.as_ptr() as usize;
        let uploaded = unsafe {
            upload(
                device,
                queue,
                kind,
                resource,
                memory,
                size,
                title.as_ref(),
                buffer,
            )
        };
        if let Err(hr) = uploaded {
            record(
                Severity::Error,
                "native-texture-map",
                format!("upload of shadow resource={identity:#x} failed: {hr:#010x}"),
            );
            return Err(hr);
        }
        if let Some(shadow) = SHADOWS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(&identity)
        {
            shadow.dirty = false;
        }
    }
    Ok(())
}

unsafe fn upload(
    device: *mut c_void,
    queue: *mut c_void,
    kind: u32,
    resource: OwnedInterface,
    memory: *const u8,
    size: usize,
    title: Option<&Layout>,
    buffer_shadow: bool,
) -> Result<(), HRESULT> {
    type Footprints = unsafe extern "system" fn(
        *mut c_void,
        *const super::xbox_resources::ResourceDesc,
        u32,
        u32,
        u64,
        *mut PlacedFootprint,
        *mut u32,
        *mut u64,
        *mut u64,
    );
    type CopyRegion = unsafe extern "system" fn(
        *mut c_void,
        *const CopyLocation,
        u32,
        u32,
        u32,
        *const CopyLocation,
        *const c_void,
    );
    let desc = unsafe { super::xbox_resources::describe_native_resource(resource.as_ptr()) }
        .ok_or(E_INVALIDARG)?;
    let slices = if desc.dimension() == DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(desc.array_size())
    };
    let count = u32::from(desc.mip_levels().max(1)) * slices;
    let mut layouts = vec![PlacedFootprint::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0u64;
    let footprints: Footprints = unsafe {
        std::mem::transmute(
            DEVICE_VTABLE
                .try_native_slot(device, SLOT_GET_COPYABLE_FOOTPRINTS)
                .unwrap_or_else(|| {
                    *(*device.cast::<*const usize>()).add(SLOT_GET_COPYABLE_FOOTPRINTS)
                }),
        )
    };
    unsafe {
        footprints(
            device,
            &desc,
            0,
            count,
            0,
            layouts.as_mut_ptr(),
            rows.as_mut_ptr(),
            null_mut(),
            &mut total,
        )
    };
    let total = usize::try_from(total).map_err(|_| E_INVALIDARG)?;
    let mips = title.map_or(0, |layout| layout.mips.len() as u32);
    if total == 0
        || (title.is_none() && total > size)
        || title.is_some_and(|_| mips * slices != count)
    {
        return Err(E_INVALIDARG);
    }
    let mut buffer = unsafe { NativeBuffer::create(device, total, BufferMemory::Upload)? };
    unsafe {
        buffer.fill_upload(0, total, |out| {
            let Some(layout) = title else {
                out.copy_from_slice(std::slice::from_raw_parts(memory, total));
                return Ok(());
            };
            // The title wrote its console layout; each subresource goes to its footprint.
            let shadow = std::slice::from_raw_parts(memory, size);
            for (index, (footprint, &rows)) in layouts.iter().zip(&rows).enumerate() {
                let pitch = footprint.row_pitch as usize;
                let (mip, slice) = (index as u32 % mips, index as u32 / mips);
                layout
                    .detile(
                        shadow,
                        mip,
                        slice,
                        &mut out[footprint.offset as usize..],
                        pitch,
                        pitch * rows as usize,
                    )
                    .map_err(|_| E_INVALIDARG)?;
            }
            Ok(())
        })?
    };
    let commands = unsafe { ComputeCommands::create_for_kind(device, kind)? };
    // This target's verified render passes return to COMMON, including before
    // the next shadow upload. COPY_DEST writes on DIRECT/COMPUTE do not decay.
    let observed_target =
        super::xbox_resources::observed_render_target(resource.as_ptr() as usize).is_some();
    let transition: unsafe extern "system" fn(*mut c_void, u32, *const [u64; 4]) =
        unsafe { std::mem::transmute(*(*commands.as_ptr().cast::<*const usize>()).add(26)) };
    if observed_target {
        unsafe {
            transition(
                commands.as_ptr(),
                1,
                &super::xbox_lists::legacy_transition(resource.as_ptr() as usize, 0, 0x400),
            )
        };
    }
    let copy: CopyRegion = unsafe {
        std::mem::transmute(
            *(*commands.as_ptr().cast::<*const usize>()).add(SLOT_COPY_TEXTURE_REGION),
        )
    };
    if buffer_shadow {
        // A buffer's one footprint is the buffer itself.
        type CopyBuffer =
            unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64);
        let copy_buffer: CopyBuffer = unsafe {
            std::mem::transmute(
                *(*commands.as_ptr().cast::<*const usize>()).add(SLOT_COPY_BUFFER_REGION),
            )
        };
        unsafe {
            copy_buffer(
                commands.as_ptr(),
                resource.as_ptr(),
                0,
                buffer.as_ptr(),
                0,
                total as u64,
            )
        };
    }
    for (index, layout) in layouts.iter().enumerate().filter(|_| !buffer_shadow) {
        let destination = CopyLocation {
            resource: resource.as_ptr(),
            kind: 0,
            footprint: PlacedFootprint {
                offset: index as u64,
                ..PlacedFootprint::default()
            },
        };
        let source = CopyLocation {
            resource: buffer.as_ptr(),
            kind: 1,
            footprint: *layout,
        };
        unsafe {
            copy(
                commands.as_ptr(),
                &destination,
                0,
                0,
                0,
                &source,
                null_mut(),
            )
        };
    }
    if observed_target {
        unsafe {
            transition(
                commands.as_ptr(),
                1,
                &super::xbox_lists::legacy_transition(resource.as_ptr() as usize, 0x400, 0),
            )
        };
    }
    let list = commands.close()?;
    let fence = unsafe { NativeFence::create(device, 0, 0)? };
    let queue_ref = unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_INVALIDARG)?) };
    unsafe { execute_compute_lists(queue, &[&list])? };
    let hr = unsafe { fence.signal_on(queue, 1) };
    let identity = resource.as_ptr();
    FLIGHTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(Flight {
            _upload: buffer,
            _list: list,
            _resource: resource,
            queue: queue_ref,
            fence,
            signal: hr,
        });
    if hr < 0 {
        return Err(hr);
    }
    record(
        Severity::Info,
        "native-texture-map",
        format!(
            "submitted shadow resource={identity:p} bytes={total} subresources={count} queue={queue:p} signal={hr:#010x}"
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_persists_rejects_growth_and_watches_writes() {
        let resource = 0x1234_5670;
        let first = map(
            resource,
            0,
            Some(Range {
                begin: 0,
                end: 4096,
            }),
            None,
        )
        .unwrap();
        let again = texture_address(resource, 4096, None).unwrap();
        assert_eq!(first as u64, again);
        assert_eq!(first as usize % 0x1_0000, 0);
        assert!(texture_address(resource, 0x1_0000, None).is_err());
        assert!(map(resource, 1, Some(Range { begin: 0, end: 16 }), None).is_err());
        let shadows = SHADOWS.lock().unwrap();
        let shadow = shadows.get(&resource).unwrap();
        assert_eq!(shadow.take_written(), Ok(false));
        unsafe { first.cast::<u8>().write(7) };
        assert_eq!(shadow.take_written(), Ok(true));
        assert_eq!(shadow.take_written(), Ok(false));
        drop(shadows);
        assert!(!unmap(resource, 1));
        assert!(unmap(resource, 0));
        assert!(!unmap(resource, 0));
        forget(resource);
        assert!(SHADOWS.lock().unwrap().get(&resource).is_none());
    }

    #[test]
    fn non_write_watched_memory_is_an_error_not_a_clean_shadow() {
        let memory =
            unsafe { VirtualAlloc(null_mut(), PAGE_BYTES, MEM_COMMIT_RESERVE, PAGE_READWRITE) }
                .cast::<u8>();
        assert!(!memory.is_null());
        let shadow = Shadow {
            memory,
            size: PAGE_BYTES,
            maps: 0,
            dirty: false,
            releasing: 0,
            title: None,
            buffer: false,
        };
        let result = shadow.take_written();
        unsafe { VirtualFree(memory.cast(), 0, MEM_RELEASE) };
        assert!(result.is_err());
    }

    #[test]
    fn observed_kernel_writes_dirty_only_overlapping_shadows() {
        let resource = 0x1234_5690;
        let other = 0x1234_56a0;
        let address = texture_address(resource, PAGE_BYTES, None).unwrap() as usize;
        let second = texture_address(other, PAGE_BYTES, None).unwrap() as usize;
        assert_ne!(address, second);
        note_written(address, 0);
        note_written(usize::MAX, 2);
        assert!(!SHADOWS.lock().unwrap().get(&resource).unwrap().dirty);
        note_written(address + PAGE_BYTES - 1, 1);
        let shadows = SHADOWS.lock().unwrap();
        assert!(shadows.get(&resource).unwrap().dirty);
        assert_eq!(shadows.get(&resource).unwrap().take_written(), Ok(false));
        assert!(!shadows.get(&other).unwrap().dirty);
        drop(shadows);
        forget(resource);
        forget(other);
    }
}
