//! Narrow parameter adapter for linear Windows DirectStorage requests.
//! All objects passed here must be genuine Windows DirectStorage COM interfaces.

use std::ffi::{c_char, c_void};
use std::ptr::null_mut;

use crate::com::{E_INVALIDARG, E_NOTIMPL, Guid, HRESULT, S_OK};

const QUEUE_IID: Guid = Guid::new(
    0xcfdbd83f,
    0x9e06,
    0x4fda,
    [0x8e, 0xa5, 0x69, 0x04, 0x21, 0x37, 0xf4, 0x9b],
);
const FILE_IID: Guid = Guid::new(
    0x5de95e7b,
    0x955a,
    0x4868,
    [0xa7, 0x3c, 0x24, 0x3b, 0x29, 0xf4, 0xb8, 0xda],
);
const STATUS_IID: Guid = Guid::new(
    0x82397587,
    0x7cd5,
    0x453b,
    [0xa0, 0x2e, 0x31, 0x37, 0x9b, 0xd6, 0x46, 0x56],
);
const MEMORY_SOURCE: u64 = 1 << 22;

#[repr(C)]
struct QueueDesc {
    source: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    device: *mut c_void,
}

#[repr(C)]
struct Request {
    options: [u64; 2],
    source: [u64; 3],
    destination: [u64; 5],
    uncompressed_size: u32,
    cancellation_tag: u64,
    name: *const c_char,
}

const _: () = {
    assert!(std::mem::size_of::<QueueDesc>() == 32);
    assert!(std::mem::offset_of!(QueueDesc, device) == 24);
    assert!(std::mem::size_of::<Request>() == 104);
    assert!(std::mem::offset_of!(Request, source) == 16);
    assert!(std::mem::offset_of!(Request, destination) == 40);
    assert!(std::mem::offset_of!(Request, uncompressed_size) == 80);
    assert!(std::mem::offset_of!(Request, cancellation_tag) == 88);
    assert!(std::mem::offset_of!(Request, name) == 96);
};

/// # Safety
/// `factory` must be a live Windows IDStorageFactory. `name` and `out` must
/// satisfy the Windows CreateQueue contract. No console object is accepted.
pub unsafe fn create_queue(
    factory: *mut c_void,
    source: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { create_queue_with_device(factory, source, capacity, priority, name, null_mut(), out) }
}

/// # Safety
/// Same contract as create_queue; a non-null device must be a native ID3D12Device.
pub unsafe fn create_queue_with_device(
    factory: *mut c_void,
    source: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    device: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    unsafe { out.write(null_mut()) };
    if factory.is_null()
        || source > 1
        || !(128..=8192).contains(&capacity)
        || !(-1..=2).contains(&priority)
    {
        return E_INVALIDARG;
    }
    let desc = QueueDesc {
        source,
        capacity,
        priority,
        name,
        device,
    };
    let method: unsafe extern "system" fn(
        *mut c_void,
        *const QueueDesc,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(slot(factory, 3)) };
    unsafe { method(factory, &desc, &QUEUE_IID, out) }
}

/// # Safety
/// Factory must be a live Windows IDStorageFactory; path must be NUL-terminated.
pub unsafe fn open_file(factory: *mut c_void, path: *const u16, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    unsafe { out.write(null_mut()) };
    if factory.is_null() || path.is_null() {
        return E_INVALIDARG;
    }
    let len = (0..).take_while(|&i| unsafe { *path.add(i) != 0 }).count();
    if len == 0 {
        return E_INVALIDARG;
    }
    let wide = unsafe { std::slice::from_raw_parts(path, len + 1) };
    let mapped = crate::files::host_path(wide);
    let actual = mapped.as_deref().unwrap_or(wide);
    let method: unsafe extern "system" fn(
        *mut c_void,
        *const u16,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(slot(factory, 4)) };
    unsafe { method(factory, actual.as_ptr(), &FILE_IID, out) }
}

/// # Safety
/// Factory must be a live Windows IDStorageFactory; name and output follow the SDK.
pub unsafe fn create_status_array(
    factory: *mut c_void,
    capacity: u32,
    name: *const c_char,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    unsafe { out.write(null_mut()) };
    if factory.is_null() || capacity == 0 {
        return E_INVALIDARG;
    }
    let method: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_char,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(slot(factory, 5)) };
    unsafe { method(factory, capacity, name, &STATUS_IID, out) }
}

/// Parameters from the documented linear request contract, not a foreign COM object.
#[repr(C)]
pub struct LinearRequest {
    pub options: u64,
    pub source: *const c_void,
    pub file_offset: u64,
    pub source_size: u32,
    pub destination: *mut c_void,
    pub destination_size: u32,
    pub cancellation_tag: u64,
    pub name: *const c_char,
}

/// `format` is the Windows compression format: 0 none, 1 GDeflate, 0x80 and up custom.
fn translate(input: &LinearRequest, format: u8) -> Result<Request, HRESULT> {
    // Compression, swizzle and physical page arrays have no proven mapping here.
    if input.options & !MEMORY_SOURCE != 0 {
        return Err(E_NOTIMPL);
    }
    if input.source.is_null()
        || input.destination.is_null()
        || input.source_size == 0
        || input.destination_size == 0
        || (format == 0 && input.source_size != input.destination_size)
    {
        return Err(E_INVALIDARG);
    }
    let memory = input.options == MEMORY_SOURCE;
    if !memory
        && input
            .file_offset
            .checked_add(u64::from(input.source_size))
            .is_none()
    {
        return Err(E_INVALIDARG);
    }
    let source = if memory {
        [input.source as u64, u64::from(input.source_size), 0]
    } else {
        [
            input.source as u64,
            input.file_offset,
            u64::from(input.source_size),
        ]
    };
    Ok(Request {
        options: [u64::from(format), u64::from(memory)],
        source,
        destination: [
            input.destination as u64,
            u64::from(input.destination_size),
            0,
            0,
            0,
        ],
        uncompressed_size: input.destination_size,
        cancellation_tag: input.cancellation_tag,
        name: input.name,
    })
}

/// # Safety
/// `queue` must be a live Windows IDStorageQueue for the requested source type.
/// File sources must be real IDStorageFile pointers; memory, name and destination
/// must remain valid until the official queue completes the request.
/// S_OK means enqueued, not completed. The native status reports completion.
pub unsafe fn enqueue(queue: *mut c_void, input: &LinearRequest) -> HRESULT {
    unsafe { enqueue_native(queue, input, 0) }
}

/// # Safety
/// Same contract as enqueue; the source must already be valid Windows GDeflate.
/// Never use this for Zlib or BCPack input or infer compression from console flags.
pub unsafe fn enqueue_gdeflate(queue: *mut c_void, input: &LinearRequest) -> HRESULT {
    unsafe { enqueue_native(queue, input, 1) }
}

/// # Safety
/// Same contract as enqueue; the source must be one Zlib stream, which the
/// workers of `custom` inflate when dstorage.dll hands it over.
pub unsafe fn enqueue_custom_zlib(queue: *mut c_void, input: &LinearRequest) -> HRESULT {
    unsafe { enqueue_native(queue, input, super::custom::ZLIB_FORMAT) }
}

unsafe fn enqueue_native(queue: *mut c_void, input: &LinearRequest, format: u8) -> HRESULT {
    if queue.is_null() {
        return E_INVALIDARG;
    }
    let request = match translate(input, format) {
        Ok(request) => request,
        Err(hr) => return hr,
    };
    unsafe { enqueue_request(queue, &request) }
}

#[repr(C)]
struct ResourceDesc {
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

const _: () = assert!(std::mem::size_of::<ResourceDesc>() == 56);

/// # Safety
/// Resource must expose the unmodified Windows ID3D12Resource ABI.
unsafe fn resource_desc(resource: *mut c_void) -> ResourceDesc {
    let get_desc: unsafe extern "system" fn(*mut c_void, *mut ResourceDesc) -> *mut ResourceDesc =
        unsafe { std::mem::transmute(slot(resource, 10)) };
    let mut desc = std::mem::MaybeUninit::<ResourceDesc>::uninit();
    unsafe { get_desc(resource, desc.as_mut_ptr()) };
    unsafe { desc.assume_init() }
}

fn buffer_destination(request: &mut Request, desc: &ResourceDesc, offset: u64) -> HRESULT {
    if desc.dimension != 1
        || !offset
            .checked_add(u64::from(request.uncompressed_size))
            .is_some_and(|end| end <= desc.width)
    {
        return E_INVALIDARG;
    }
    request.options[1] |= 2; // DSTORAGE_REQUEST_DESTINATION_BUFFER
    request.destination[2] = request.destination[1];
    request.destination[1] = offset;
    S_OK
}

/// # Safety
/// Like enqueue, except destination must be a live native ID3D12Resource buffer
/// on the queue's device in COMMON state. Keep all objects alive until completion.
/// The caller must supply valid NONE or Windows GDeflate data and synchronize GPU access.
pub unsafe fn enqueue_buffer(
    queue: *mut c_void,
    input: &LinearRequest,
    offset: u64,
    gdeflate: bool,
) -> HRESULT {
    if queue.is_null() {
        return E_INVALIDARG;
    }
    let mut request = match translate(input, u8::from(gdeflate)) {
        Ok(request) => request,
        Err(hr) => return hr,
    };
    let desc = unsafe { resource_desc(input.destination) };
    let hr = buffer_destination(&mut request, &desc, offset);
    if hr != S_OK {
        return hr;
    }
    unsafe { enqueue_request(queue, &request) }
}

/// # Safety
/// All interfaces must be unmodified Windows COM objects on the same device.
/// The selected subresources must be in COMMON. The source must contain the
/// exact native copyable footprints for the selected range, including padding.
/// Keep all objects and source memory live until completion.
pub unsafe fn enqueue_texture_range(
    queue: *mut c_void,
    device: *mut c_void,
    input: &LinearRequest,
    first: u32,
    count: u32,
    gdeflate: bool,
) -> HRESULT {
    if queue.is_null() || device.is_null() {
        return E_INVALIDARG;
    }
    let mut request = match translate(input, u8::from(gdeflate)) {
        Ok(request) => request,
        Err(hr) => return hr,
    };
    let desc = unsafe { resource_desc(input.destination) };
    // Only single-plane RGBA8 and the validated BC formats are supported.
    if desc.dimension != 3
        || !matches!(desc.format, 28 | 71 | 83 | 98)
        || desc.sample_count != 1
        || desc.sample_quality != 0
        || desc.layout != 0
        || count == 0
        || !first.checked_add(count).is_some_and(|end| {
            end <= u32::from(desc.mip_levels) * u32::from(desc.depth_or_array_size)
        })
    {
        return E_INVALIDARG;
    }
    let footprints: unsafe extern "system" fn(
        *mut c_void,
        *const ResourceDesc,
        u32,
        u32,
        u64,
        *mut c_void,
        *mut u32,
        *mut u64,
        *mut u64,
    ) = unsafe { std::mem::transmute(slot(device, 38)) };
    let mut required = 0;
    unsafe {
        footprints(
            device,
            &desc,
            first,
            count,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut required,
        );
    }
    if required == 0 || required != u64::from(input.destination_size) {
        return E_INVALIDARG;
    }
    request.options[1] |= 5 << 1;
    request.destination = [
        input.destination as u64,
        u64::from(first) | (u64::from(count) << 32),
        0,
        0,
        0,
    ];
    unsafe { enqueue_request(queue, &request) }
}

unsafe fn enqueue_request(queue: *mut c_void, request: &Request) -> HRESULT {
    let method: unsafe extern "system" fn(*mut c_void, *const Request) =
        unsafe { std::mem::transmute(slot(queue, 3)) };
    unsafe { method(queue, request) };
    S_OK
}

pub(super) struct NativeInterface(pub(super) *mut c_void);

impl Drop for NativeInterface {
    fn drop(&mut self) {
        unsafe {
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(slot(self.0, 2));
            release(self.0);
        }
    }
}

/// Reads one uncancellable request on a private native queue. The destination
/// is published only after successful native completion.
///
/// # Safety
/// The caller owns the destination and source through the entire call, and
/// must not hold a stable scan. All supplied COM interfaces must be native.
/// No other writer may access the destination until the call returns.
pub unsafe fn read_observed(
    factory: *mut c_void,
    input: &LinearRequest,
    gdeflate: bool,
    timeout_ms: u32,
) -> HRESULT {
    use windows_sys::Win32::Foundation::{CloseHandle, E_OUTOFMEMORY, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    const QUEUE1_IID: Guid = Guid::new(
        0xdd2f482c,
        0x5eff,
        0x41e8,
        [0x9c, 0x9e, 0xd2, 0x37, 0x4b, 0x27, 0x81, 0x28],
    );
    let mut request = match translate(input, u8::from(gdeflate)) {
        Ok(request) => request,
        Err(hr) => return hr,
    };
    let size = input.destination_size as usize;
    if factory.is_null() || (input.destination as usize).checked_add(size).is_none() {
        return E_INVALIDARG;
    }
    let Ok(staging) = unvi_memory::Allocation::new(size) else {
        return E_OUTOFMEMORY;
    };
    request.destination[0] = staging.as_ptr() as u64;
    let mut out = null_mut();
    let hr = unsafe { create_status_array(factory, 1, std::ptr::null(), &mut out) };
    if hr < 0 {
        return hr;
    }
    let status = NativeInterface(out);
    let hr = unsafe {
        create_queue(
            factory,
            u64::from(input.options == MEMORY_SOURCE),
            128,
            0,
            std::ptr::null(),
            &mut out,
        )
    };
    if hr < 0 {
        return hr;
    }
    let queue = NativeInterface(out);
    let close: unsafe extern "system" fn(*mut c_void) =
        unsafe { std::mem::transmute(slot(queue.0, 8)) };
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if event.is_null() {
        let hr = super::win32_error();
        unsafe { close(queue.0) };
        return hr;
    }
    let hr = (|| {
        let query: unsafe extern "system" fn(
            *mut c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(slot(queue.0, 0)) };
        let mut out = null_mut();
        let hr = unsafe { query(queue.0, &QUEUE1_IID, &mut out) };
        if hr < 0 {
            return hr;
        }
        let queue1 = NativeInterface(out);
        let enqueue_status: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
            unsafe { std::mem::transmute(slot(queue.0, 4)) };
        let enqueue_event: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(slot(queue1.0, 12)) };
        let submit: unsafe extern "system" fn(*mut c_void) =
            unsafe { std::mem::transmute(slot(queue.0, 6)) };
        let result: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT =
            unsafe { std::mem::transmute(slot(status.0, 4)) };
        unsafe {
            enqueue_request(queue.0, &request);
            enqueue_status(queue.0, status.0, 0);
            enqueue_event(queue1.0, event);
            submit(queue.0);
        }
        match unsafe { WaitForSingleObject(event, timeout_ms) } {
            WAIT_OBJECT_0 => unsafe { result(status.0, 0) },
            WAIT_TIMEOUT => 0x800705b4u32 as i32,
            _ => super::win32_error(),
        }
    })();
    // Stop using the event and staging allocation before either is freed.
    unsafe {
        close(queue.0);
        CloseHandle(event);
    }
    if hr != S_OK {
        return hr;
    }
    let Some(_write) = unvi_memory::xmem::title_virtual_write(input.destination as usize, size)
    else {
        return E_INVALIDARG;
    };
    unsafe {
        std::ptr::copy_nonoverlapping(staging.as_ptr(), input.destination.cast::<u8>(), size)
    };
    unvi_memory::observer::record_write_completed(input.destination as usize, size, 0);
    S_OK
}

pub(super) unsafe fn slot(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACTORY_IID: Guid = Guid::new(
        0x6924ea0c,
        0xc3cd,
        0x4826,
        [0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1],
    );

    struct Interface(*mut c_void);

    impl Drop for Interface {
        fn drop(&mut self) {
            unsafe {
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(slot(self.0, 2));
                release(self.0);
            }
        }
    }

    #[test]
    #[ignore = "requires the official DirectStorage DLLs beside this executable"]
    fn native_linear_requests_roundtrip() {
        let expected: Vec<u8> = (65536..131072u32)
            .map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8)
            .collect();
        roundtrip(&expected, &expected, 0);
    }

    #[test]
    #[ignore = "requires official DirectStorage and the compressed probe fixture"]
    fn native_gdeflate_requests_roundtrip() {
        let path =
            std::env::var_os("UNVI_TEST_GDEFLATE_FIXTURE").expect("compressed probe fixture path");
        let packed = std::fs::read(path).unwrap();
        let expected: Vec<u8> = (0..65536u32).map(|i| ((i * 31) ^ (i >> 8)) as u8).collect();
        roundtrip(&packed, &expected, 1);
    }

    #[test]
    #[ignore = "requires the official DirectStorage DLLs beside this executable"]
    fn native_custom_zlib_requests_roundtrip() {
        let expected: Vec<u8> = (0..200_000u32).map(|i| (i % 251 ^ i >> 9) as u8).collect();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&expected, 6);
        let mut out = null_mut();
        assert_eq!(
            unsafe { super::super::get_factory(&FACTORY_IID, &mut out) },
            S_OK
        );
        let factory = Interface(out);
        assert!(super::super::custom::start(factory.0));
        roundtrip(&packed, &expected, super::super::custom::ZLIB_FORMAT);
    }

    fn roundtrip(packed: &[u8], expected: &[u8], format: u8) {
        use std::os::windows::ffi::OsStrExt;
        use std::time::{Duration, Instant};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("linear-fixture.bin");
        let mut payload = vec![0xA5; 65536];
        payload.extend_from_slice(packed);
        std::fs::write(&path, &payload).unwrap();
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            let mut out = null_mut();
            assert_eq!(super::super::get_factory(&FACTORY_IID, &mut out), S_OK);
            let factory = Interface(out);
            out = null_mut();
            assert_eq!(open_file(factory.0, wide.as_ptr(), &mut out), S_OK);
            let file = Interface(out);
            out = null_mut();
            assert_eq!(
                create_status_array(factory.0, 2, std::ptr::null(), &mut out),
                S_OK
            );
            let status = Interface(out);
            let complete: unsafe extern "system" fn(*mut c_void, u32) -> bool =
                std::mem::transmute(slot(status.0, 3));
            let result: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT =
                std::mem::transmute(slot(status.0, 4));
            for memory in [false, true] {
                out = null_mut();
                assert_eq!(
                    create_queue(
                        factory.0,
                        u64::from(memory),
                        128,
                        0,
                        std::ptr::null(),
                        &mut out
                    ),
                    S_OK
                );
                let queue = Interface(out);
                let mut actual = vec![0u8; expected.len()];
                let input = LinearRequest {
                    options: if memory { MEMORY_SOURCE } else { 0 },
                    source: if memory {
                        payload.as_ptr().add(65536).cast()
                    } else {
                        file.0.cast_const()
                    },
                    file_offset: 65536,
                    source_size: u32::try_from(packed.len()).unwrap(),
                    destination: actual.as_mut_ptr().cast(),
                    destination_size: u32::try_from(expected.len()).unwrap(),
                    cancellation_tag: 17,
                    name: std::ptr::null(),
                };
                let mut unsupported = input;
                unsupported.options |= 1;
                assert_eq!(enqueue(queue.0, &unsupported), E_NOTIMPL);
                assert_eq!(enqueue_gdeflate(queue.0, &unsupported), E_NOTIMPL);
                unsupported.options &= !1;
                let submit_result = enqueue_native(queue.0, &unsupported, format);
                assert_eq!(submit_result, S_OK);
                let enqueue_status: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
                    std::mem::transmute(slot(queue.0, 4));
                let submit: unsafe extern "system" fn(*mut c_void) =
                    std::mem::transmute(slot(queue.0, 6));
                let close: unsafe extern "system" fn(*mut c_void) =
                    std::mem::transmute(slot(queue.0, 8));
                let index = u32::from(memory);
                enqueue_status(queue.0, status.0, index);
                submit(queue.0);
                let start = Instant::now();
                while !complete(status.0, index) && start.elapsed() < Duration::from_secs(15) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let done = complete(status.0, index);
                close(queue.0);
                assert!(done, "native queue timeout");
                assert_eq!(result(status.0, index), S_OK);
                assert_eq!(actual, expected);
                println!(
                    "Native {} request: {} bytes verified, format={format:#x}",
                    if memory { "memory" } else { "file offset" },
                    expected.len()
                );
            }
        }
    }

    fn fixture() -> LinearRequest {
        LinearRequest {
            options: 0,
            source: std::ptr::dangling::<c_void>(),
            file_offset: 4096,
            source_size: 64,
            destination: std::ptr::dangling_mut::<c_void>(),
            destination_size: 64,
            cancellation_tag: 17,
            name: std::ptr::null(),
        }
    }

    #[test]
    fn buffer_destination_checks_dimension_and_range() {
        let input = fixture();
        let mut request = translate(&input, 0).unwrap();
        let mut desc: ResourceDesc = unsafe { std::mem::zeroed() };
        desc.dimension = 3;
        desc.width = 128;
        assert_eq!(buffer_destination(&mut request, &desc, 64), E_INVALIDARG);
        desc.dimension = 1;
        assert_eq!(buffer_destination(&mut request, &desc, 65), E_INVALIDARG);
        assert_eq!(
            buffer_destination(&mut request, &desc, u64::MAX),
            E_INVALIDARG
        );
        assert_eq!(buffer_destination(&mut request, &desc, 64), S_OK);
        assert_eq!(request.options, [0, 2]);
        assert_eq!(
            request.destination,
            [input.destination as u64, 64, 64, 0, 0]
        );
        assert_eq!(request.uncompressed_size, 64);
    }

    #[test]
    fn linear_parameters_preserve_offsets_sizes_and_cancellation() {
        let mut input = fixture();
        let native = translate(&input, 0).unwrap();
        assert_eq!(native.options, [0, 0]);
        assert_eq!(native.source, [input.source as u64, 4096, 64]);
        assert_eq!(native.destination[..2], [input.destination as u64, 64]);
        assert_eq!(native.cancellation_tag, 17);
        input.options = MEMORY_SOURCE;
        let native = translate(&input, 0).unwrap();
        assert_eq!(native.options, [0, 1]);
        assert_eq!(native.source, [input.source as u64, 64, 0]);
        for options in [1, 2, 1 << 5, 1 << 21, 1 << 23, 1 << 63] {
            input.options = options;
            assert_eq!(translate(&input, 0).err(), Some(E_NOTIMPL));
            assert_eq!(translate(&input, 1).err(), Some(E_NOTIMPL));
        }
        input.options = 0;
        input.file_offset = u64::MAX;
        assert_eq!(translate(&input, 0).err(), Some(E_INVALIDARG));
        input.file_offset = 0;
        input.destination_size = 63;
        assert_eq!(translate(&input, 0).err(), Some(E_INVALIDARG));
        let compressed = translate(&input, 1).unwrap();
        assert_eq!(compressed.options, [1, 0]);
        assert_eq!(compressed.uncompressed_size, 63);
    }
}
