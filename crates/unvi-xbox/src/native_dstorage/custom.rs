//! Zlib ranges without a GDeflate sidecar, through the official Windows
//! IDStorageCustomDecompressionQueue: dstorage.dll reads, schedules and completes
//! the request; UnVI only inflates the buffer it is handed (user decision, v399).

use std::ffi::c_void;
use std::ptr::null_mut;

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::linear::{NativeInterface, slot};
use crate::com::{E_INVALIDARG, Guid, HRESULT, S_OK};

/// `DSTORAGE_CUSTOM_COMPRESSION_0`, the format UnVI gives console Zlib ranges.
pub const ZLIB_FORMAT: u8 = 0x80;
const QUEUE_IID: Guid = Guid::new(
    0x97179b2f,
    0x2c21,
    0x49ca,
    [0x82, 0x91, 0x4e, 0x1b, 0xf4, 0xa1, 0x60, 0xdf],
);
const UPLOAD_HEAP: u32 = 1;
const BATCH: usize = 64;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;

#[repr(C)]
struct Request {
    id: u64,
    format: u8,
    reserved: [u8; 3],
    flags: u32,
    source_size: u64,
    source: *const u8,
    destination_size: u64,
    destination: *mut u8,
}

#[repr(C)]
struct RequestResult {
    id: u64,
    result: HRESULT,
}

const _: () = {
    assert!(size_of::<Request>() == 48);
    assert!(size_of::<RequestResult>() == 16);
};

/// Starts the workers on the factory's custom decompression queue; false if
/// the runtime has none, and Zlib ranges without a sidecar stay refused.
pub fn start(factory: *mut c_void) -> bool {
    let query: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(slot(factory, 0)) };
    let mut out = null_mut();
    let hr = unsafe { query(factory, &QUEUE_IID, &mut out) };
    if hr < 0 {
        tracing::error!(
            hr = format_args!("{hr:#010x}"),
            "DirectStorage custom decompression queue unavailable"
        );
        return false;
    }
    let queue = NativeInterface(out);
    let get_event: unsafe extern "system" fn(*mut c_void) -> HANDLE =
        unsafe { std::mem::transmute(slot(queue.0, 3)) };
    let event = unsafe { get_event(queue.0) } as usize;
    let address = queue.0 as usize;
    // The queue lives as long as the process, like the factory that owns it.
    std::mem::forget(queue);
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    for worker in 0..workers {
        let spawned = std::thread::Builder::new()
            .name(format!("unvi-dstorage-zlib-{worker}"))
            .spawn(move || serve(address as *mut c_void, event as HANDLE));
        if let Err(error) = spawned {
            tracing::error!(%error, "DirectStorage Zlib worker did not start");
            return worker > 0;
        }
    }
    tracing::info!(workers, "DirectStorage custom Zlib decompression started");
    true
}

fn serve(queue: *mut c_void, event: HANDLE) {
    let get_requests: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *mut Request,
        *mut u32,
    ) -> HRESULT = unsafe { std::mem::transmute(slot(queue, 4)) };
    let set_results: unsafe extern "system" fn(*mut c_void, u32, *const RequestResult) -> HRESULT =
        unsafe { std::mem::transmute(slot(queue, 5)) };
    let mut requests: Vec<Request> = Vec::with_capacity(BATCH);
    loop {
        // The timeout only covers a signal another worker consumed first.
        unsafe { WaitForSingleObject(event, 100) };
        loop {
            let mut count = 0;
            let hr =
                unsafe { get_requests(queue, BATCH as u32, requests.as_mut_ptr(), &mut count) };
            if hr < 0 || count == 0 {
                break;
            }
            unsafe { requests.set_len(count as usize) };
            let results: Vec<RequestResult> = requests
                .iter()
                .map(|request| RequestResult {
                    id: request.id,
                    result: inflate_request(request),
                })
                .collect();
            unsafe { requests.set_len(0) };
            unsafe { set_results(queue, count, results.as_ptr()) };
        }
    }
}

fn inflate_request(request: &Request) -> HRESULT {
    if request.format != ZLIB_FORMAT || request.source.is_null() || request.destination.is_null() {
        return E_INVALIDARG;
    }
    let (Ok(source_size), Ok(destination_size)) = (
        usize::try_from(request.source_size),
        usize::try_from(request.destination_size),
    ) else {
        return E_INVALIDARG;
    };
    let source = unsafe { std::slice::from_raw_parts(request.source, source_size) };
    let written = if request.flags & UPLOAD_HEAP != 0 {
        // Inflate reads back its own output; write-combined memory is written once.
        let mut staging = vec![0; destination_size];
        let written = inflate(source, &mut staging);
        if let Ok(len) = written {
            unsafe { std::ptr::copy_nonoverlapping(staging.as_ptr(), request.destination, len) };
        }
        written
    } else {
        inflate(source, unsafe {
            std::slice::from_raw_parts_mut(request.destination, destination_size)
        })
    };
    match written {
        Ok(len) if len == destination_size => S_OK,
        Ok(len) => {
            tracing::warn!(
                len,
                destination_size,
                "DirectStorage Zlib range decoded short of its destination"
            );
            S_OK
        }
        Err(status) => {
            tracing::error!(
                ?status,
                source_size,
                destination_size,
                "DirectStorage Zlib range did not inflate"
            );
            E_FAIL
        }
    }
}

/// Inflates one complete Zlib stream, Adler-32 checked; the decoded length.
fn inflate(source: &[u8], destination: &mut [u8]) -> Result<usize, TINFLStatus> {
    let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
        | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
    let mut state = Box::<DecompressorOxide>::default();
    match decompress(&mut state, source, destination, 0, flags) {
        (TINFLStatus::Done, _, written) => Ok(written),
        (status, ..) => Err(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflate_accepts_only_complete_checked_streams() {
        let plain: Vec<u8> = (0..20_000u32).map(|i| (i * 7 ^ i >> 5) as u8).collect();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let mut out = vec![0; plain.len()];
        assert_eq!(inflate(&packed, &mut out), Ok(plain.len()));
        assert_eq!(out, plain);
        let mut small = vec![0; plain.len() - 1];
        assert!(inflate(&packed, &mut small).is_err());
        let mut corrupt = packed.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert_eq!(
            inflate(&corrupt, &mut out),
            Err(TINFLStatus::Adler32Mismatch)
        );
        assert!(inflate(&packed[..packed.len() / 2], &mut out).is_err());
    }
}
