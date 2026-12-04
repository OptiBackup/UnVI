//! Native upload of explicitly linear RGBA8 texture subresources.

use std::ffi::c_void;
use std::ptr::NonNull;

use windows_sys::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use super::allocators::create_native_allocator;
use super::buffers::{BufferMemory, NativeBuffer};
use super::com::OwnedInterface;
use super::commands::GRAPHICS_LIST_IID;
use super::fence::NativeFence;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Footprint {
    offset: u64,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
}

#[repr(C)]
struct TextureDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    array_size: u16,
    mips: u16,
    format: u32,
    samples: u32,
    quality: u32,
    layout: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct HeapProperties {
    kind: u32,
    cpu_page_property: u32,
    memory_pool_preference: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
}

/// Reads the actual native resource descriptor, never a title layout.
unsafe fn native_desc(resource: *mut c_void) -> TextureDesc {
    type GetDesc = unsafe extern "system" fn(*mut c_void, *mut TextureDesc) -> *mut TextureDesc;
    let table = unsafe { *resource.cast::<*const usize>() };
    let get: GetDesc = unsafe { std::mem::transmute(*table.add(10)) };
    let mut desc = std::mem::MaybeUninit::<TextureDesc>::uninit();
    unsafe { get(resource, desc.as_mut_ptr()) };
    unsafe { desc.assume_init() }
}

unsafe fn validate_destination(
    resource: *mut c_void,
    width: u32,
    height: u32,
    mips: u16,
    array_size: u16,
) -> Result<TextureDesc, HRESULT> {
    let desc = unsafe { native_desc(resource) };
    if desc.dimension != 3
        || desc.format != 28
        || desc.samples != 1
        || desc.quality != 0
        || desc.width != u64::from(width)
        || desc.height != height
        || desc.mips != mips
        || desc.array_size != array_size
        || desc.layout != 0
    {
        return Err(E_INVALIDARG);
    }
    type GetHeapProperties =
        unsafe extern "system" fn(*mut c_void, *mut HeapProperties, *mut u32) -> HRESULT;
    let table = unsafe { *resource.cast::<*const usize>() };
    let get: GetHeapProperties = unsafe { std::mem::transmute(*table.add(14)) };
    let mut heap = HeapProperties::default();
    let mut flags = 0;
    let hr = unsafe { get(resource, &mut heap, &mut flags) };
    if hr < 0 {
        return Err(hr);
    }
    if heap.kind != 1 {
        return Err(E_INVALIDARG);
    }
    Ok(desc)
}

#[repr(C)]
union LocationData {
    footprint: Footprint,
    subresource: u32,
}

#[repr(C)]
struct Location {
    resource: *mut c_void,
    kind: u32,
    data: LocationData,
}

const _: () = assert!(std::mem::size_of::<Footprint>() == 32);
const _: () = assert!(std::mem::size_of::<TextureDesc>() == 56);
const _: () = assert!(std::mem::size_of::<Location>() == 48);

type Footprints = unsafe extern "system" fn(
    *mut c_void,
    *const TextureDesc,
    u32,
    u32,
    u64,
    *mut Footprint,
    *mut u32,
    *mut u64,
    *mut u64,
);
type CopyTexture = unsafe extern "system" fn(
    *mut c_void,
    *const Location,
    u32,
    u32,
    u32,
    *const Location,
    *const c_void,
);

pub(super) struct Rgba8Readback {
    buffer: NativeBuffer,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
}

impl Rgba8Readback {
    /// # Safety
    /// The recorded copy must have completed before exporting its actual pixels.
    pub(super) unsafe fn export_pixels(&self, path: &std::path::Path) -> Result<(), HRESULT> {
        use std::io::Write;
        use windows_sys::Win32::Foundation::E_FAIL;
        let mut bytes = vec![0; self.pitch * self.rows];
        unsafe { self.buffer.readback(0, &mut bytes)? };
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| E_FAIL)?;
        let mut out = std::io::BufWriter::new(file);
        let mut rgb_nonzero = 0usize;
        let mut alpha_nonzero = 0usize;
        let mut rgba_different = 0usize;
        let first = &bytes[..4];
        for row in bytes.chunks_exact(self.pitch) {
            let row = &row[..self.row_bytes];
            out.write_all(row).map_err(|_| E_FAIL)?;
            for pixel in row.chunks_exact(4) {
                rgb_nonzero += usize::from(pixel[..3] != [0, 0, 0]);
                alpha_nonzero += usize::from(pixel[3] != 0);
                rgba_different += usize::from(pixel != first);
            }
        }
        out.flush().map_err(|_| E_FAIL)?;
        unvi_diagnostics::record(
            unvi_diagnostics::Severity::Info,
            "native-frame-export",
            format!(
                "path={} width={} height={} rgb_nonzero={rgb_nonzero} alpha_nonzero={alpha_nonzero} rgba_different={rgba_different}",
                path.display(),
                self.row_bytes / 4,
                self.rows
            ),
        );
        Ok(())
    }

    /// # Safety
    /// The fence for the recorded copy must have completed.
    pub(super) unsafe fn inspect(&self) -> Result<([u8; 4], bool, u64), HRESULT> {
        let mut bytes = vec![0; self.pitch * self.rows];
        unsafe { self.buffer.readback(0, &mut bytes)? };
        let first: [u8; 4] = bytes[..4].try_into().unwrap();
        let mut uniform = true;
        let mut hash = 0xcbf29ce484222325u64;
        for row in bytes.chunks_exact(self.pitch) {
            for pixel in row[..self.row_bytes].chunks_exact(4) {
                uniform &= pixel == first;
                for &byte in pixel {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
                }
            }
        }
        Ok((first, uniform, hash))
    }
}

/// Records a diagnostic copy from a native single-subresource RGBA8 texture.
/// # Safety
/// Source is a live native (unshimmed) resource in COPY_SOURCE; the open
/// DIRECT list and device match it. Retain the result through fence completion.
pub(super) unsafe fn record_rgba8_readback(
    device: *mut c_void,
    list: *mut c_void,
    source: *mut c_void,
) -> Result<Rgba8Readback, HRESULT> {
    if device.is_null() || list.is_null() || source.is_null() {
        return Err(E_POINTER);
    }
    let desc = unsafe { native_desc(source) };
    if desc.dimension != 3
        || desc.format != 28
        || desc.array_size != 1
        || desc.mips != 1
        || desc.samples != 1
        || desc.quality != 0
        || desc.width == 0
        || desc.height == 0
    {
        return Err(E_INVALIDARG);
    }
    let table = unsafe { *device.cast::<*const usize>() };
    let get: Footprints = unsafe {
        std::mem::transmute(
            super::xbox_abi::DEVICE_VTABLE
                .try_native_slot(device, 38)
                .unwrap_or(*table.add(38)),
        )
    };
    let mut footprint = Footprint::default();
    let mut rows = 0;
    let mut row_bytes = 0;
    let mut size = 0;
    unsafe {
        get(
            device,
            &desc,
            0,
            1,
            0,
            &mut footprint,
            &mut rows,
            &mut row_bytes,
            &mut size,
        )
    };
    let pitch = u64::from(footprint.row_pitch);
    let allocated = pitch.checked_mul(u64::from(rows)).ok_or(E_INVALIDARG)?;
    if size == u64::MAX
        || size == 0
        || allocated < size
        || allocated > 64 * 1024 * 1024
        || footprint.offset != 0
        || footprint.format != 28
        || u64::from(footprint.width) != desc.width
        || footprint.height != desc.height
        || footprint.depth != 1
        || rows != desc.height
        || row_bytes != desc.width.checked_mul(4).ok_or(E_INVALIDARG)?
        || pitch < row_bytes
        || pitch % 256 != 0
    {
        return Err(E_INVALIDARG);
    }
    let buffer =
        unsafe { NativeBuffer::create(device, allocated as usize, BufferMemory::Readback)? };
    let dst = Location {
        resource: buffer.as_ptr(),
        kind: 1,
        data: LocationData { footprint },
    };
    let src = Location {
        resource: source,
        kind: 0,
        data: LocationData { subresource: 0 },
    };
    let table = unsafe { *list.cast::<*const usize>() };
    let copy: CopyTexture = unsafe { std::mem::transmute(*table.add(16)) };
    unsafe { copy(list, &dst, 0, 0, 0, &src, std::ptr::null()) };
    Ok(Rgba8Readback {
        buffer,
        pitch: pitch as usize,
        row_bytes: row_bytes as usize,
        rows: rows as usize,
    })
}

/// A complete tightly packed RGBA8 mip/array subresource, in native order.
pub struct LinearSubresource<'a> {
    pub index: u32,
    pub bytes: &'a [u8],
}

struct Flight {
    _upload: NativeBuffer,
    _destination: OwnedInterface,
    _queue: OwnedInterface,
    _allocator: OwnedInterface,
    _list: OwnedInterface,
    fence: NativeFence,
}

/// Owns the staging allocation, destination, queue, list and allocator.
pub struct PendingTextureUpload(Option<Flight>);

impl PendingTextureUpload {
    /// Retires references only when the GPU has finished the copy.
    pub fn retire(&mut self) -> Result<bool, HRESULT> {
        if let Some(flight) = &self.0 {
            match flight.fence.completed_value() {
                u64::MAX => return Err(0x887a0005_u32 as i32),
                0 => return Ok(false),
                _ => self.0 = None,
            }
        }
        Ok(true)
    }
}

impl Drop for PendingTextureUpload {
    fn drop(&mut self) {
        if !matches!(self.retire(), Ok(true)) {
            // An abandoned in-flight upload cannot release GPU references safely.
            if let Some(flight) = self.0.take() {
                std::mem::forget(flight);
            }
        }
    }
}

fn copy_rows(
    dst: &mut [u8],
    src: &[u8],
    rows: usize,
    row_bytes: usize,
    pitch: usize,
) -> Result<(), HRESULT> {
    let end = rows
        .checked_sub(1)
        .and_then(|n| n.checked_mul(pitch))
        .and_then(|n| n.checked_add(row_bytes));
    if row_bytes == 0
        || pitch < row_bytes
        || rows.checked_mul(row_bytes) != Some(src.len())
        || !end.is_some_and(|n| n <= dst.len())
    {
        return Err(E_INVALIDARG);
    }
    for (i, row) in src.chunks_exact(row_bytes).enumerate() {
        dst[i * pitch..i * pitch + row_bytes].copy_from_slice(row);
    }
    Ok(())
}

/// Submits complete selected subresources, leaving their states unchanged.
///
/// # Safety
/// Native device, DIRECT queue and unshimmed destination must be live and share a device.
/// Destination must be a default-heap, non-MSAA RGBA8_UNORM 2D texture with
/// the supplied actual dimensions/mip count/array size. Selected subresources
/// must already be in COPY_DEST (0x400); the caller synchronizes other queues,
/// transitions before and after copying and retains the returned upload until
/// retirement. CPU slices must contain stable, tightly packed linear pixels.
pub unsafe fn submit_rgba8(
    device: *mut c_void,
    queue: *mut c_void,
    destination: *mut c_void,
    width: u32,
    height: u32,
    mips: u16,
    array_size: u16,
    updates: &[LinearSubresource<'_>],
) -> Result<PendingTextureUpload, HRESULT> {
    let device = NonNull::new(device).ok_or(E_POINTER)?;
    let queue = NonNull::new(queue).ok_or(E_POINTER)?;
    let destination = NonNull::new(destination).ok_or(E_POINTER)?;
    if width == 0
        || height == 0
        || mips == 0
        || array_size == 0
        || u32::from(mips) > 32 - width.max(height).leading_zeros()
    {
        return Err(E_INVALIDARG);
    }
    let desc =
        unsafe { validate_destination(destination.as_ptr(), width, height, mips, array_size)? };
    if updates.is_empty() {
        return Ok(PendingTextureUpload(None));
    }
    // SAFETY: the supplied native device exposes GetCopyableFootprints at slot 38.
    let get: Footprints = unsafe {
        let table = device.as_ptr().cast::<*const usize>().read();
        std::mem::transmute(
            super::xbox_abi::DEVICE_VTABLE
                .try_native_slot(device.as_ptr(), 38)
                .unwrap_or(*table.add(38)),
        )
    };
    let mut layouts = Vec::with_capacity(updates.len());
    let mut total = 0u64;
    for update in updates {
        if update.index >= u32::from(mips) * u32::from(array_size)
            || layouts
                .iter()
                .any(|(index, _, _, _)| *index == update.index)
        {
            return Err(E_INVALIDARG);
        }
        let mip = update.index % u32::from(mips);
        let w = (width >> mip).max(1);
        let h = (height >> mip).max(1);
        let row_bytes = u64::from(w) * 4;
        let expected = row_bytes.checked_mul(u64::from(h)).ok_or(E_INVALIDARG)?;
        if expected != update.bytes.len() as u64 {
            return Err(E_INVALIDARG);
        }
        let mut footprint = Footprint::default();
        let mut rows = 0;
        let mut row_size = 0;
        let mut required = 0;
        let base = total.checked_add(511).ok_or(E_INVALIDARG)? & !511;
        // SAFETY: all output pointers hold one footprint, row count and size.
        unsafe {
            get(
                device.as_ptr(),
                &desc,
                update.index,
                1,
                base,
                &mut footprint,
                &mut rows,
                &mut row_size,
                &mut required,
            )
        };
        if required == u64::MAX
            || footprint.offset != base
            || footprint.format != 28
            || footprint.width != w
            || footprint.height != h
            || footprint.depth != 1
            || rows != h
            || row_size != row_bytes
            || u64::from(footprint.row_pitch) < row_bytes
            || footprint.row_pitch % 256 != 0
        {
            return Err(E_INVALIDARG);
        }
        total = base
            .checked_add(
                u64::from(footprint.row_pitch)
                    .checked_mul(u64::from(rows))
                    .ok_or(E_INVALIDARG)?,
            )
            .ok_or(E_INVALIDARG)?;
        layouts.push((update.index, footprint, rows as usize, row_bytes as usize));
    }
    let size = usize::try_from(total).map_err(|_| E_INVALIDARG)?;
    // SAFETY: caller guarantees native objects and COPY_DEST state.
    unsafe {
        let mut upload = NativeBuffer::create(device.as_ptr(), size, BufferMemory::Upload)?;
        upload.fill_upload(0, size, |mapping| {
            for (update, (_, footprint, rows, row_bytes)) in updates.iter().zip(&layouts) {
                copy_rows(
                    &mut mapping[footprint.offset as usize..],
                    update.bytes,
                    *rows,
                    *row_bytes,
                    footprint.row_pitch as usize,
                )?;
            }
            Ok(())
        })?;
        let allocator = create_native_allocator(device.as_ptr(), 0)?;
        type CreateList = unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut c_void,
            *mut c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT;
        let table = device.as_ptr().cast::<*const usize>().read();
        let create: CreateList = std::mem::transmute(
            super::xbox_abi::DEVICE_VTABLE
                .try_native_slot(device.as_ptr(), 12)
                .unwrap_or(*table.add(12)),
        );
        let mut out = std::ptr::null_mut();
        let hr = create(
            device.as_ptr(),
            0,
            0,
            allocator.as_ptr(),
            std::ptr::null_mut(),
            &GRAPHICS_LIST_IID,
            &mut out,
        );
        let list = OwnedInterface::from_output(hr, out)?;
        let table = list.as_ptr().cast::<*const usize>().read();
        let copy: CopyTexture = std::mem::transmute(*table.add(16));
        for (index, footprint, _, _) in layouts {
            let dst = Location {
                resource: destination.as_ptr(),
                kind: 0,
                data: LocationData { subresource: index },
            };
            let src = Location {
                resource: upload.as_ptr(),
                kind: 1,
                data: LocationData { footprint },
            };
            copy(list.as_ptr(), &dst, 0, 0, 0, &src, std::ptr::null());
        }
        let close: unsafe extern "system" fn(*mut c_void) -> HRESULT =
            std::mem::transmute(*table.add(9));
        let hr = close(list.as_ptr());
        if hr < 0 {
            return Err(hr);
        }
        let flight = Flight {
            _upload: upload,
            _destination: OwnedInterface::retain(destination),
            _queue: OwnedInterface::retain(queue),
            _allocator: allocator,
            _list: list,
            fence: NativeFence::create(device.as_ptr(), 0, 0)?,
        };
        let table = queue.as_ptr().cast::<*const usize>().read();
        let execute: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
            std::mem::transmute(*table.add(10));
        execute(queue.as_ptr(), 1, &flight._list.as_ptr());
        let hr = flight.fence.signal_on(queue.as_ptr(), 1);
        if hr < 0 {
            std::mem::forget(flight);
            return Err(hr);
        }
        Ok(PendingTextureUpload(Some(flight)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_padding_preserves_pixels() {
        let mut dst = [0u8; 264];
        let src = [7u8; 16];
        copy_rows(&mut dst, &src, 2, 8, 256).unwrap();
        assert_eq!(&dst[..8], &[7; 8]);
        assert_eq!(&dst[8..256], &[0; 248]);
        assert_eq!(&dst[256..], &[7; 8]);
        assert!(copy_rows(&mut dst, &src, 2, 8, 4).is_err());
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter and driver"]
    fn rgba8_mip_upload_readback() {
        use std::ptr::null_mut;
        use std::time::{Duration, Instant};

        #[repr(C)]
        struct QueueDesc {
            kind: u32,
            priority: i32,
            flags: u32,
            node_mask: u32,
        }
        #[repr(C)]
        struct Heap {
            kind: u32,
            cpu: u32,
            pool: u32,
            creation: u32,
            visible: u32,
        }
        const QUEUE_IID: Guid = Guid {
            data1: 0x0ec870a6,
            data2: 0x5d7e,
            data3: 0x4c22,
            data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        };
        const RESOURCE_IID: Guid = Guid {
            data1: 0x696442be,
            data2: 0xa72e,
            data3: 0x4059,
            data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
        };
        // SAFETY: the fixture owns all native interfaces and waits for each submission.
        unsafe {
            let mut out = null_mut();
            let hr = super::super::create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let table = device.as_ptr().cast::<*const usize>().read();
            let queue_create: unsafe extern "system" fn(
                *mut c_void,
                *const QueueDesc,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*table.add(8));
            let hr = queue_create(
                device.as_ptr(),
                &QueueDesc {
                    kind: 0,
                    priority: 0,
                    flags: 0,
                    node_mask: 0,
                },
                &QUEUE_IID,
                &mut out,
            );
            let queue = OwnedInterface::from_output(hr, out).unwrap();
            let desc = TextureDesc {
                dimension: 3,
                alignment: 0,
                width: 3,
                height: 2,
                array_size: 1,
                mips: 2,
                format: 28,
                samples: 1,
                quality: 0,
                layout: 0,
                flags: 0,
            };
            let create: unsafe extern "system" fn(
                *mut c_void,
                *const Heap,
                u32,
                *const TextureDesc,
                u32,
                *const c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*table.add(27));
            let hr = create(
                device.as_ptr(),
                &Heap {
                    kind: 1,
                    cpu: 0,
                    pool: 0,
                    creation: 1,
                    visible: 1,
                },
                0,
                &desc,
                0x400,
                std::ptr::null(),
                &RESOURCE_IID,
                &mut out,
            );
            let texture = OwnedInterface::from_output(hr, out).unwrap();
            let initial: Vec<u8> = (0..24).collect();
            let first = [0x11; 4];
            let second = [0x77; 4];
            let update = [LinearSubresource {
                index: 0,
                bytes: &initial,
            }];
            for (width, height, mips, array_size) in
                [(4, 2, 2, 1), (3, 3, 2, 1), (3, 2, 1, 1), (3, 2, 2, 2)]
            {
                assert_eq!(
                    submit_rgba8(
                        device.as_ptr(),
                        queue.as_ptr(),
                        texture.as_ptr(),
                        width,
                        height,
                        mips,
                        array_size,
                        &update
                    )
                    .err(),
                    Some(E_INVALIDARG)
                );
            }
            let buffer = NativeBuffer::create(device.as_ptr(), 24, BufferMemory::Upload).unwrap();
            assert_eq!(
                submit_rgba8(
                    device.as_ptr(),
                    queue.as_ptr(),
                    buffer.as_ptr(),
                    3,
                    2,
                    2,
                    1,
                    &update
                )
                .err(),
                Some(E_INVALIDARG)
            );
            let other_desc = TextureDesc { format: 87, ..desc };
            let hr = create(
                device.as_ptr(),
                &Heap {
                    kind: 1,
                    cpu: 0,
                    pool: 0,
                    creation: 1,
                    visible: 1,
                },
                0,
                &other_desc,
                0x400,
                std::ptr::null(),
                &RESOURCE_IID,
                &mut out,
            );
            let other = OwnedInterface::from_output(hr, out).unwrap();
            assert_eq!(
                submit_rgba8(
                    device.as_ptr(),
                    queue.as_ptr(),
                    other.as_ptr(),
                    3,
                    2,
                    2,
                    1,
                    &update
                )
                .err(),
                Some(E_INVALIDARG)
            );
            let wait = |mut pending: PendingTextureUpload| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !pending.retire().unwrap() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(pending.retire().unwrap());
            };
            wait(
                submit_rgba8(
                    device.as_ptr(),
                    queue.as_ptr(),
                    texture.as_ptr(),
                    3,
                    2,
                    2,
                    1,
                    &[
                        LinearSubresource {
                            index: 0,
                            bytes: &initial,
                        },
                        LinearSubresource {
                            index: 1,
                            bytes: &first,
                        },
                    ],
                )
                .unwrap(),
            );
            wait(
                submit_rgba8(
                    device.as_ptr(),
                    queue.as_ptr(),
                    texture.as_ptr(),
                    3,
                    2,
                    2,
                    1,
                    &[LinearSubresource {
                        index: 1,
                        bytes: &second,
                    }],
                )
                .unwrap(),
            );
            let mut footprints = [Footprint::default(); 2];
            let mut total = 0;
            let get: Footprints = std::mem::transmute(*table.add(38));
            get(
                device.as_ptr(),
                &desc,
                0,
                2,
                0,
                footprints.as_mut_ptr(),
                null_mut(),
                null_mut(),
                &mut total,
            );
            let readback =
                NativeBuffer::create(device.as_ptr(), total as usize, BufferMemory::Readback)
                    .unwrap();
            let allocator = create_native_allocator(device.as_ptr(), 0).unwrap();
            let create_list: unsafe extern "system" fn(
                *mut c_void,
                u32,
                u32,
                *mut c_void,
                *mut c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*table.add(12));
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
            let table = list.as_ptr().cast::<*const usize>().read();
            #[repr(C)]
            struct Transition {
                kind: u32,
                flags: u32,
                resource: *mut c_void,
                subresource: u32,
                before: u32,
                after: u32,
            }
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(*table.add(26));
            barrier(
                list.as_ptr(),
                1,
                &Transition {
                    kind: 0,
                    flags: 0,
                    resource: texture.as_ptr(),
                    subresource: u32::MAX,
                    before: 0x400,
                    after: 0x800,
                },
            );
            let copy: CopyTexture = std::mem::transmute(*table.add(16));
            for (index, footprint) in footprints.iter().copied().enumerate() {
                let src = Location {
                    resource: texture.as_ptr(),
                    kind: 0,
                    data: LocationData {
                        subresource: index as u32,
                    },
                };
                let dst = Location {
                    resource: readback.as_ptr(),
                    kind: 1,
                    data: LocationData { footprint },
                };
                copy(list.as_ptr(), &dst, 0, 0, 0, &src, std::ptr::null());
            }
            let close: unsafe extern "system" fn(*mut c_void) -> HRESULT =
                std::mem::transmute(*table.add(9));
            assert_eq!(close(list.as_ptr()), 0);
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            let table = queue.as_ptr().cast::<*const usize>().read();
            let execute: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
                std::mem::transmute(*table.add(10));
            let live = std::mem::ManuallyDrop::new((
                device, queue, texture, readback, allocator, list, fence,
            ));
            execute(live.1.as_ptr(), 1, &live.5.as_ptr());
            assert_eq!(live.6.signal_on(live.1.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while live.6.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(live.6.completed_value(), 1);
            let live = std::mem::ManuallyDrop::into_inner(live);
            let mut actual = [0; 12];
            for row in 0..2 {
                live.3
                    .readback(
                        footprints[0].offset as usize + row * footprints[0].row_pitch as usize,
                        &mut actual,
                    )
                    .unwrap();
                assert_eq!(actual, initial[row * 12..row * 12 + 12]);
            }
            let mut actual = [0; 4];
            live.3
                .readback(footprints[1].offset as usize, &mut actual)
                .unwrap();
            assert_eq!(actual, second);
        }
    }
}
