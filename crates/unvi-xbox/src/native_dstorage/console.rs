//! Console DirectStorage interfaces (IDStorageFactoryX and friends) as thin
//! objects over the Windows runtime. Slot order and struct layouts are the ones
//! the title calls.
//! Reads, completion, statuses and events all come from dstorage.dll; this
//! module only translates arguments and never reads, decompresses or schedules.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use unvi_memory::xmem::PageView;
use windows_sys::Win32::Foundation::HANDLE;

use super::linear::{self, LinearRequest, NativeInterface, slot};
use super::sidecar::{COMPRESSION_BITS, Index};
use crate::com::{E_INVALIDARG, E_NOTIMPL, Guid, HRESULT, Methods, Object, add_ref, missing, put};

pub const CONSOLE_FACTORY_IID: Guid = Guid::new(
    0x62959d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const WINDOWS_FACTORY_IID: Guid = Guid::new(
    0x6924ea0c,
    0xc3cd,
    0x4826,
    [0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1],
);
const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;

// Console request options beyond the compression bits.
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
/// The console's Zlib compression value, as in `native-dstorage-offline.py`.
const ZLIB: u64 = 1;
const PAGE: usize = 64 * 1024;

/// The console request, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct ConsoleRequest {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page numbers.
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are the offset into the first page.
    page_offset: u64,
    destination_size: u32,
    /// A console file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    intermediate_size: u32,
    tag: u64,
    name: *const c_char,
}

#[repr(C)]
struct ConsoleQueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

const _: () = {
    assert!(size_of::<ConsoleRequest>() == 0x48);
    assert!(std::mem::offset_of!(ConsoleRequest, source) == 0x20);
    assert!(std::mem::offset_of!(ConsoleRequest, tag) == 0x38);
    assert!(size_of::<ConsoleQueueDesc>() == 0x20);
};

/// A console object with state: the vtable header, a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create<const N: usize>(
        area: &'static str,
        methods: &'static Methods<N>,
        state: T,
    ) -> *mut c_void {
        let instance = Instance {
            base: Object::new(area, methods),
            refs: AtomicU32::new(1),
            state,
        };
        Box::into_raw(Box::new(instance)).cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release_instance<T>(this: *mut Instance<T>) -> u32 {
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

// The factory: one per process, wrapping the Windows factory and the sidecar packs.

struct Factory {
    native: NativeInterface,
    sidecars: Option<(Index, Vec<NativeInterface>)>,
    /// Zlib ranges without a sidecar go to the custom decompression queue.
    custom_zlib: bool,
}

// SAFETY: Windows DirectStorage interfaces are free-threaded.
unsafe impl Send for Factory {}
unsafe impl Sync for Factory {}

static FACTORY: OnceLock<Result<Factory, HRESULT>> = OnceLock::new();
static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

/// `UNVI_DSTORAGE_SIDECARS` lists directories like PATH (`;`), so a new pack
/// is added beside the earlier ones instead of copying them into one bundle.
fn sidecar_dirs() -> Vec<PathBuf> {
    match std::env::var_os("UNVI_DSTORAGE_SIDECARS") {
        Some(list) => std::env::split_paths(&list).collect(),
        None => std::env::current_exe()
            .map(|exe| vec![exe.with_file_name("unvi-dstorage-sidecars")])
            .unwrap_or_default(),
    }
}

fn load_sidecars(native: *mut c_void) -> Option<(Index, Vec<NativeInterface>)> {
    let dirs = sidecar_dirs();
    let mut merged: Option<Index> = None;
    for dir in &dirs {
        let loaded = Index::load(dir).and_then(|index| match merged.as_mut() {
            Some(merged) => merged.merge(index),
            None => {
                merged = Some(index);
                Ok(())
            }
        });
        if let Err(error) = loaded {
            tracing::error!(dir = %dir.display(), %error, "DirectStorage sidecars unavailable; compressed requests will fail");
            return None;
        }
    }
    let index = merged?;
    let mut packs = Vec::new();
    for path in index.packs() {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut file = null_mut();
        let hr = unsafe { linear::open_file(native, wide.as_ptr(), &mut file) };
        if hr < 0 {
            tracing::error!(path = %path.display(), hr = format_args!("{hr:#010x}"), "DirectStorage sidecar pack did not open");
            return None;
        }
        packs.push(NativeInterface(file));
    }
    tracing::info!(
        dirs = dirs.len(),
        packs = packs.len(),
        "DirectStorage sidecars loaded"
    );
    Some((index, packs))
}

/// `DStorageGetFactory` for the console interface ID.
///
/// # Safety
/// `out` must be null or writable.
pub unsafe fn get_factory(out: *mut *mut c_void) -> HRESULT {
    let factory = FACTORY.get_or_init(|| {
        let mut native = null_mut();
        let hr = unsafe { super::get_factory(&WINDOWS_FACTORY_IID, &mut native) };
        if hr < 0 {
            return Err(hr);
        }
        let native = NativeInterface(native);
        let sidecars = load_sidecars(native.0);
        let custom_zlib = super::custom::start(native.0);
        Ok(Factory {
            native,
            sidecars,
            custom_zlib,
        })
    });
    match factory {
        Ok(_) => put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast()),
        Err(hr) => *hr,
    }
}

fn factory() -> Option<&'static Factory> {
    FACTORY.get()?.as_ref().ok()
}

extern "system" fn open_file(
    _: *const Object,
    path: *const u16,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(factory) = factory() else {
        return E_INVALIDARG;
    };
    if out.is_null() || path.is_null() {
        return E_INVALIDARG;
    }
    let mut native = null_mut();
    let hr = unsafe { linear::open_file(factory.native.0, path, &mut native) };
    let len = (0..).take_while(|&i| unsafe { *path.add(i) != 0 }).count();
    let path = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(path, len) });
    if hr < 0 {
        tracing::warn!(
            path,
            hr = format_args!("{hr:#010x}"),
            "DirectStorage file did not open"
        );
        return hr;
    }
    tracing::info!(path, "DirectStorage file opened");
    let file = File {
        native: NativeInterface(native),
        path,
    };
    put(out, Instance::create("dstorage file", &FILE_VTABLE, file))
}

extern "system" fn create_status_array(
    _: *const Object,
    capacity: u32,
    name: *const c_char,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(factory) = factory() else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let mut native = null_mut();
    let hr = unsafe { linear::create_status_array(factory.native.0, capacity, name, &mut native) };
    if hr < 0 {
        return hr;
    }
    let array = StatusArray {
        native: NativeInterface(native),
        pending: Mutex::new(HashMap::new()),
    };
    put(
        out,
        Instance::create("dstorage status array", &STATUS_VTABLE, array),
    )
}

extern "system" fn set_staging_buffer_size(_: *const Object, size: u32) -> HRESULT {
    let Some(factory) = factory() else {
        return E_INVALIDARG;
    };
    let method: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT =
        unsafe { std::mem::transmute(slot(factory.native.0, 7)) };
    unsafe { method(factory.native.0, size) }
}

extern "system" fn create_queue(
    _: *const Object,
    desc: *const ConsoleQueueDesc,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(factory) = factory() else {
        return E_INVALIDARG;
    };
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let mut native = null_mut();
    let hr = unsafe {
        linear::create_queue(
            factory.native.0,
            desc.source_type,
            desc.capacity,
            desc.priority,
            desc.name,
            &mut native,
        )
    };
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name = text(desc.name),
        unknown = desc.unknown,
        hr = format_args!("{hr:#010x}"),
        "DirectStorage queue"
    );
    if hr < 0 {
        return hr;
    }
    let queue = Queue {
        native: NativeInterface(native),
        pending: Mutex::new(Pending::default()),
        deferred: Mutex::new(Vec::new()),
        capacity: usize::from(desc.capacity),
    };
    put(
        out,
        Instance::create("dstorage queue", &QUEUE_VTABLE, queue),
    )
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),
    open_file as *const (),           // 0x20
    create_status_array as *const (), // 0x28
    missing::<6> as *const (),
    missing::<7> as *const (),
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    native: NativeInterface,
    /// The path as the title opened it, which keys the sidecar index.
    path: String,
}

static FILE_VTABLE: Methods<3> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release_instance::<File> as *const (),
]);

// Writes and refusals waiting for a status entry to complete.

enum Write {
    Virtual {
        address: usize,
        len: usize,
    },
    Pages {
        _view: PageView,
        pages: Vec<usize>,
        offset: usize,
        len: usize,
    },
}

impl Write {
    /// Publishes under a write guard, which waits out stable scans exactly as
    /// `read_observed` and `write_physical` do; an event inside a scan aborts it.
    fn publish(self) {
        match self {
            Write::Virtual { address, len } => {
                let Some(_writing) = unvi_memory::xmem::title_virtual_write(address, len) else {
                    tracing::error!(
                        address,
                        len,
                        "DirectStorage write not published: invalid range"
                    );
                    return;
                };
                unvi_memory::observer::record_write_completed(address, len, 0)
            }
            Write::Pages {
                pages, offset, len, ..
            } => {
                let Some(_writing) = unvi_memory::xmem::title_physical_write(&pages, offset, len)
                else {
                    tracing::error!(
                        offset,
                        len,
                        "DirectStorage write not published: unknown pages"
                    );
                    return;
                };
                unvi_memory::xmem::pages_written(&pages, offset, len)
            }
        }
    }
}

#[derive(Default)]
struct Pending {
    /// The first request UnVI refused to forward since the previous status entry.
    refused: Option<HRESULT>,
    writes: Vec<Write>,
}

impl Pending {
    fn append(&mut self, other: Pending) {
        self.refused = self.refused.or(other.refused);
        self.writes.extend(other.writes);
    }
}

// Status arrays.

struct StatusArray {
    native: NativeInterface,
    pending: Mutex<HashMap<u32, Pending>>,
}

type Array = *const Instance<StatusArray>;

/// Publishes the writes behind a completed entry: only after a native success,
/// and only once. Returns the request UnVI refused, if any.
fn settle(array: &StatusArray, index: u32, native: HRESULT) -> Option<HRESULT> {
    let pending = array
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&index)?;
    if native >= 0 {
        pending.writes.into_iter().for_each(Write::publish);
    }
    pending.refused
}

fn native_result(array: &StatusArray, index: u32) -> HRESULT {
    let method: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT =
        unsafe { std::mem::transmute(slot(array.native.0, 4)) };
    unsafe { method(array.native.0, index) }
}

extern "system" fn is_complete(this: Array, index: u32) -> bool {
    let array = &unsafe { &*this }.state;
    let method: unsafe extern "system" fn(*mut c_void, u32) -> bool =
        unsafe { std::mem::transmute(slot(array.native.0, 3)) };
    let complete = unsafe { method(array.native.0, index) };
    if complete {
        // Diagnostic (UNVI_TRACING=debug): the first poll that sees this entry done.
        if lock(&array.pending).contains_key(&index) {
            tracing::debug!(
                array = format_args!("{this:p}"),
                index,
                "DirectStorage status complete"
            );
        }
        settle(array, index, native_result(array, index));
    }
    complete
}

extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    let array = &unsafe { &*this }.state;
    let hr = native_result(array, index);
    if hr == E_PENDING {
        return hr;
    }
    // A refused request fails its entry; the native runtime never saw it.
    match settle(array, index, hr) {
        Some(refused) if hr >= 0 => refused,
        _ => hr,
    }
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release_instance::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

struct Queue {
    native: NativeInterface,
    pending: Mutex<Pending>,
    /// Commands since the last Submit, in order: the console reads a request's
    /// destination pages when it runs, and the title maps them before it submits.
    deferred: Mutex<Vec<Deferred>>,
    capacity: usize,
}

enum Deferred {
    Request(ConsoleRequest),
    Status(Array, u32),
}

// The title keeps files, sources, page lists and status arrays alive until completion.
unsafe impl Send for Deferred {}

type QueueRef = *const Instance<Queue>;

/// The Windows request for a console request, its Windows compression format,
/// and the write to publish once it completes.
fn translate(
    factory: &Factory,
    request: &ConsoleRequest,
) -> Result<(LinearRequest, u8, Write), (HRESULT, &'static str)> {
    let options = request.options;
    if options & !(COMPRESSION_BITS | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err((E_NOTIMPL, "unsupported request options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err((E_INVALIDARG, "no source or destination"));
    }
    let compressed = options & COMPRESSION_BITS != 0;
    let len = if compressed {
        request.destination_size
    } else if request.source_size <= request.destination_size {
        request.source_size
    } else {
        return Err((E_INVALIDARG, "source larger than destination"));
    };
    let memory = options & MEMORY_SOURCE != 0;
    let zlib = options & COMPRESSION_BITS == ZLIB;
    let sidecar = (compressed && !memory)
        .then(|| {
            let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
            let (index, packs) = factory.sidecars.as_ref()?;
            let range = index.find(
                &file.path,
                request.offset,
                request.source_size,
                request.destination_size,
                options,
            )?;
            Some((packs[range.pack].0.cast_const(), range.offset, range.size))
        })
        .flatten();
    let format = match (compressed, sidecar.is_some()) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) if zlib && factory.custom_zlib => {
            let path = (!memory).then(|| {
                unsafe { &*request.source.cast::<Instance<File>>() }
                    .state
                    .path
                    .clone()
            });
            // Logged so the range can be converted to a sidecar offline later.
            tracing::warn!(
                path,
                offset = request.offset,
                source_size = request.source_size,
                destination_size = request.destination_size,
                "Zlib range has no sidecar; inflating on the CPU custom queue"
            );
            super::custom::ZLIB_FORMAT
        }
        (true, false) if memory => {
            return Err((E_NOTIMPL, "compressed memory source has no sidecar"));
        }
        (true, false) => return Err((E_NOTIMPL, "compressed range has no sidecar")),
    };
    let (source, file_offset, source_size) = match (sidecar, memory) {
        (Some(range), _) => range,
        (None, true) => (request.source, 0, request.source_size),
        (None, false) => {
            let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
            (
                file.native.0.cast_const(),
                request.offset,
                request.source_size,
            )
        }
    };
    let (destination, write) = if options & PAGE_DESTINATION != 0 {
        let offset = (request.page_offset & 0xffff) as usize;
        let count = (offset + len as usize).div_ceil(PAGE);
        let pages =
            unsafe { std::slice::from_raw_parts(request.destination.cast::<usize>(), count) }
                .to_vec();
        // Scattered pages are stitched into one view of the same memory; a copy after
        // completion would be emulation.
        let view = unvi_memory::xmem::page_view(&pages, offset, len as usize).ok_or((
            E_NOTIMPL,
            "destination pages could not be mapped as one view",
        ))?;
        let destination = view.as_mut_ptr().cast();
        let write = Write::Pages {
            _view: view,
            pages,
            offset,
            len: len as usize,
        };
        (destination, write)
    } else {
        let write = Write::Virtual {
            address: request.destination as usize,
            len: len as usize,
        };
        (request.destination, write)
    };
    let linear = LinearRequest {
        options: if memory { MEMORY_SOURCE } else { 0 },
        source,
        file_offset,
        source_size,
        destination,
        destination_size: len,
        cancellation_tag: request.tag,
        name: request.name,
    };
    Ok((linear, format, write))
}

extern "system" fn enqueue_request(this: QueueRef, request: *const ConsoleRequest) {
    if let Some(request) = unsafe { request.as_ref() } {
        defer(this, Deferred::Request(*request));
    }
}

/// Holds a command until Submit, or submits once half the queue is enqueued, as the
/// console does: the title's streaming relies on that and may not submit for seconds.
fn defer(this: QueueRef, command: Deferred) {
    let queue = &unsafe { &*this }.state;
    let mut deferred = lock(&queue.deferred);
    deferred.push(command);
    if deferred.len() >= (queue.capacity / 2).max(1) {
        drop(deferred);
        submit(this);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn forward_request(queue: &Queue, request: &ConsoleRequest) {
    let result = factory()
        .ok_or((E_INVALIDARG, "no factory"))
        .and_then(|factory| translate(factory, request))
        .and_then(|(linear, format, write)| {
            let hr = unsafe {
                match format {
                    0 => linear::enqueue(queue.native.0, &linear),
                    1 => linear::enqueue_gdeflate(queue.native.0, &linear),
                    _ => linear::enqueue_custom_zlib(queue.native.0, &linear),
                }
            };
            if hr < 0 {
                Err((hr, "Windows request rejected"))
            } else {
                // Diagnostic (UNVI_TRACING=debug): which file ranges feed which destinations.
                if tracing::enabled!(tracing::Level::DEBUG) && request.options & MEMORY_SOURCE == 0
                {
                    let file = unsafe { &*request.source.cast::<Instance<File>>() };
                    tracing::debug!(
                        path = file.state.path.as_str(),
                        offset = request.offset,
                        source_size = request.source_size,
                        destination_size = request.destination_size,
                        format,
                        destination = format_args!("{:p}", request.destination),
                        "DirectStorage request"
                    );
                }
                Ok(write)
            }
        });
    let mut pending = queue.pending.lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Ok(write) => pending.writes.push(write),
        Err((hr, why)) => {
            let path =
                (request.options & MEMORY_SOURCE == 0 && !request.source.is_null()).then(|| {
                    unsafe { &*request.source.cast::<Instance<File>>() }
                        .state
                        .path
                        .clone()
                });
            tracing::error!(
                why,
                hr = format_args!("{hr:#010x}"),
                options = format_args!("{:#x}", request.options),
                path,
                offset = request.offset,
                source_size = request.source_size,
                destination_size = request.destination_size,
                "DirectStorage request refused"
            );
            // Diagnostic: where the title enqueues refused requests, as offsets in its image.
            static TRACED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if TRACED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                unsafe extern "system" {
                    fn RtlCaptureStackBackTrace(
                        skip: u32,
                        count: u32,
                        frames: *mut *mut c_void,
                        hash: *mut u32,
                    ) -> u16;
                    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
                }
                let mut frames = [std::ptr::null_mut(); 12];
                let n = unsafe {
                    RtlCaptureStackBackTrace(0, 12, frames.as_mut_ptr(), std::ptr::null_mut())
                };
                let image = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
                let offsets: Vec<String> = frames[..n as usize]
                    .iter()
                    .map(|&frame| format!("{:#x}", (frame as usize).wrapping_sub(image)))
                    .collect();
                // The title's pool tables behind this destination (globals of this build:
                // T1 flags at +0x71bfb08, T2 pages at +0x71bfb10, packed pages at +0x71bfcc0).
                let pools = if request.options & PAGE_DESTINATION != 0 {
                    let global =
                        |rva: usize| unsafe { ((image + rva) as *const usize).read_unaligned() };
                    let (t1, t2, packed) =
                        (global(0x71bf_b08), global(0x71bf_b10), global(0x71bf_cc0));
                    let at = request.destination as usize;
                    if t1 != 0 && t2 != 0 && at >= t2 && (at - t2) % 8 == 0 {
                        let idx = (at - t2) / 8;
                        let flags = unsafe { (t1 as *const u64).add(idx).read_unaligned() };
                        let n = (flags >> 20) & 0x1f_ffff;
                        let word = if packed != 0 {
                            unsafe { (packed as *const u64).add(n as usize / 3).read_unaligned() }
                        } else {
                            0
                        };
                        format!(
                            "idx={idx} t1={flags:#x} n={n} packed_word={word:#x} t2_value={:#x}",
                            unsafe { (at as *const u64).read_unaligned() }
                        )
                    } else {
                        format!("t1={t1:#x} t2={t2:#x} destination outside t2")
                    }
                } else {
                    String::new()
                };
                tracing::error!(
                    page_offset = format_args!("{:#x}", request.page_offset),
                    destination = format_args!("{:p}", request.destination),
                    stack = offsets.join(" "),
                    pools,
                    "refused request origin (offsets from the title image)"
                );
            }
            pending.refused.get_or_insert(hr);
        }
    }
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    defer(this, Deferred::Status(array, index));
}

fn forward_status(queue: &Queue, array: Array, index: u32) {
    tracing::debug!(
        array = format_args!("{array:p}"),
        index,
        "DirectStorage status enqueued"
    );
    let array = &unsafe { &*array }.state;
    let batch = std::mem::take(&mut *queue.pending.lock().unwrap_or_else(|e| e.into_inner()));
    array
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(index)
        .or_default()
        .append(batch);
    let method: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
        unsafe { std::mem::transmute(slot(queue.native.0, 4)) };
    unsafe { method(queue.native.0, array.native.0, index) };
}

extern "system" fn submit(this: QueueRef) {
    let queue = &unsafe { &*this }.state;
    let deferred = std::mem::take(&mut *lock(&queue.deferred));
    for command in &deferred {
        match *command {
            Deferred::Request(ref request) => forward_request(queue, request),
            Deferred::Status(array, index) => forward_status(queue, array, index),
        }
    }
    let method: unsafe extern "system" fn(*mut c_void) =
        unsafe { std::mem::transmute(slot(queue.native.0, 6)) };
    unsafe { method(queue.native.0) };
}

/// The console's Close waits for submitted requests; Windows' Close abandons
/// them. So this waits on a native event first, then closes.
extern "system" fn close(this: QueueRef) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    const QUEUE1_IID: Guid = Guid::new(
        0xdd2f482c,
        0x5eff,
        0x41e8,
        [0x9c, 0x9e, 0xd2, 0x37, 0x4b, 0x27, 0x81, 0x28],
    );
    let queue = &unsafe { &*this }.state;
    let native = queue.native.0;
    let query: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(slot(native, 0)) };
    let mut queue1 = null_mut();
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if !event.is_null() && unsafe { query(native, &QUEUE1_IID, &mut queue1) } >= 0 {
        let queue1 = NativeInterface(queue1);
        let enqueue_event: unsafe extern "system" fn(*mut c_void, HANDLE) =
            unsafe { std::mem::transmute(slot(queue1.0, 12)) };
        unsafe {
            enqueue_event(queue1.0, event);
            submit(this);
            WaitForSingleObject(event, INFINITE);
        }
    } else {
        tracing::error!("DirectStorage queue closed without waiting: no native completion event");
    }
    if !event.is_null() {
        unsafe { CloseHandle(event) };
    }
    let left = std::mem::take(&mut *queue.pending.lock().unwrap_or_else(|e| e.into_inner()));
    if !left.writes.is_empty() || left.refused.is_some() {
        tracing::warn!(
            writes = left.writes.len(),
            "DirectStorage queue closed with requests no status entry covered"
        );
    }
    let method: unsafe extern "system" fn(*mut c_void) =
        unsafe { std::mem::transmute(slot(native, 8)) };
    unsafe { method(native) };
}

extern "system" fn get_error_event(this: QueueRef) -> HANDLE {
    let queue = &unsafe { &*this }.state;
    let method: unsafe extern "system" fn(*mut c_void) -> HANDLE =
        unsafe { std::mem::transmute(slot(queue.native.0, 9)) };
    unsafe { method(queue.native.0) }
}

static QUEUE_VTABLE: Methods<12> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release_instance::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),
    submit as *const (), // 0x30
    missing::<7> as *const (),
    close as *const (),           // 0x40
    get_error_event as *const (), // 0x48
    // The console error record layout differs from Windows; the title does not read it.
    missing::<10> as *const (),
    missing::<11> as *const (),
]);

#[cfg(test)]
mod tests {
    use std::mem::ManuallyDrop;

    use super::*;
    use crate::com::{S_OK, method};

    fn request(
        options: u64,
        source: *const c_void,
        destination: *mut c_void,
        sizes: (u32, u32),
    ) -> ConsoleRequest {
        ConsoleRequest {
            options,
            destination,
            page_offset: 0,
            destination_size: sizes.1,
            source,
            offset: 0,
            source_size: sizes.0,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    #[test]
    fn untranslatable_requests_are_refused_with_a_reason() {
        let factory = ManuallyDrop::new(Factory {
            native: NativeInterface(null_mut()),
            sidecars: None,
            custom_zlib: false,
        });
        let file = ManuallyDrop::new(Instance {
            base: Object::new("test file", &FILE_VTABLE),
            refs: AtomicU32::new(1),
            state: File {
                native: NativeInterface(null_mut()),
                path: r"G:\common.rpf".into(),
            },
        });
        let source = std::ptr::from_ref(&*file).cast::<c_void>();
        let mut out = [0u8; 16];
        let destination = out.as_mut_ptr().cast();
        for (options, source, sizes, expected) in [
            (1 << 5, source, (16, 16), E_NOTIMPL),
            (0, std::ptr::null(), (16, 16), E_INVALIDARG),
            (0, source, (17, 16), E_INVALIDARG),
            (1 | MEMORY_SOURCE, source, (8, 16), E_NOTIMPL),
            (1, source, (8, 16), E_NOTIMPL),
            (0x20000e, source, (8, 16), E_NOTIMPL),
        ] {
            let request = request(options, source, destination, sizes);
            let Err((hr, why)) = translate(&factory, &request) else {
                panic!("options {options:#x} translated");
            };
            assert_eq!(hr, expected, "{why}");
        }
        let plain = request(0, source, destination, (8, 16));
        let (linear, format, _) = translate(&factory, &plain).map_err(|e| e.1).unwrap();
        assert_eq!(format, 0);
        assert_eq!((linear.source_size, linear.destination_size), (8, 8));
        // With the custom queue, Zlib without a sidecar is inflated; BCPack stays refused.
        let factory = ManuallyDrop::new(Factory {
            native: NativeInterface(null_mut()),
            sidecars: None,
            custom_zlib: true,
        });
        for options in [1, 1 | MEMORY_SOURCE] {
            let mut zlib = request(options, source, destination, (8, 16));
            zlib.offset = 4;
            let (linear, format, _) = translate(&factory, &zlib).map_err(|e| e.1).unwrap();
            assert_eq!(format, super::super::custom::ZLIB_FORMAT);
            assert_eq!(
                (
                    linear.file_offset,
                    linear.source_size,
                    linear.destination_size
                ),
                (if options & MEMORY_SOURCE != 0 { 0 } else { 4 }, 8, 16)
            );
        }
        let bcpack = request(0x200002, source, destination, (8, 16));
        assert_eq!(
            translate(&factory, &bcpack).err().map(|e| e.0),
            Some(E_NOTIMPL)
        );
    }

    fn call<F: Copy>(object: *mut c_void, offset: usize) -> F {
        method(unsafe { &*object.cast::<Object>() }, offset)
    }

    /// Reads one uncompressed range and the first sidecar range through the
    /// console vtables, then checks the bytes against the dump and the index.
    #[test]
    #[ignore = "requires dstorage.dll beside the test, UNVI_GAME_ROOT and UNVI_DSTORAGE_SIDECARS"]
    fn console_requests_run_on_the_windows_runtime() {
        type Open =
            extern "system" fn(*mut c_void, *const u16, *const Guid, *mut *mut c_void) -> HRESULT;
        type CreateArray = extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT;
        type CreateQueue = extern "system" fn(
            *mut c_void,
            *const ConsoleQueueDesc,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT;
        type Enqueue = extern "system" fn(*mut c_void, *const ConsoleRequest);
        type Status = extern "system" fn(*mut c_void, *mut c_void, u32);
        type Plain = extern "system" fn(*mut c_void);
        type Complete = extern "system" fn(*mut c_void, u32) -> bool;
        type Result = extern "system" fn(*mut c_void, u32) -> HRESULT;
        type Release = extern "system" fn(*mut c_void) -> u32;

        let sidecars = PathBuf::from(std::env::var_os("UNVI_DSTORAGE_SIDECARS").unwrap());
        let game = PathBuf::from(std::env::var_os("UNVI_GAME_ROOT").unwrap());
        let index = std::fs::read_to_string(sidecars.join("index.tsv")).unwrap();
        let fields: Vec<&str> = index
            .lines()
            .find(|l| l.starts_with("R\t"))
            .unwrap()
            .split('\t')
            .collect();
        let (path, offset, source_size, decoded_size, compression, sha) = (
            fields[1],
            fields[2].parse::<u64>().unwrap(),
            fields[3].parse::<u32>().unwrap(),
            fields[4].parse::<u32>().unwrap(),
            fields[5].parse::<u64>().unwrap(),
            fields[9],
        );

        let mut factory = null_mut();
        assert_eq!(unsafe { get_factory(&mut factory) }, S_OK);
        // The title sets a 32 MiB staging buffer first (console slot 0x40).
        type SetSize = extern "system" fn(*mut c_void, u32) -> HRESULT;
        assert_eq!(call::<SetSize>(factory, 0x40)(factory, 32 << 20), S_OK);
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let (mut file, mut array, mut queue) = (null_mut(), null_mut(), null_mut());
        assert_eq!(
            call::<Open>(factory, 0x20)(factory, wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        assert_eq!(
            call::<CreateArray>(factory, 0x28)(
                factory,
                2,
                std::ptr::null(),
                std::ptr::null(),
                &mut array
            ),
            S_OK
        );
        let desc = ConsoleQueueDesc {
            source_type: 0,
            capacity: 8,
            priority: 0,
            name: c"unvi test".as_ptr(),
            unknown: 1,
        };
        assert_eq!(
            call::<CreateQueue>(factory, 0x50)(factory, &desc, std::ptr::null(), &mut queue),
            S_OK
        );

        let mut raw = vec![0u8; 4096];
        let mut decoded = vec![0u8; decoded_size as usize];
        let mut plain = request(0, file, raw.as_mut_ptr().cast(), (4096, 4096));
        plain.offset = offset;
        let mut packed = request(
            compression,
            file,
            decoded.as_mut_ptr().cast(),
            (source_size, decoded_size),
        );
        packed.offset = offset;
        call::<Enqueue>(queue, 0x18)(queue, &plain);
        call::<Status>(queue, 0x20)(queue, array, 0);
        call::<Enqueue>(queue, 0x18)(queue, &packed);
        // Four commands fill half of eight: the queue submits without Submit.
        call::<Status>(queue, 0x20)(queue, array, 1);
        let started = std::time::Instant::now();
        while !call::<Complete>(array, 0x18)(array, 1) {
            assert!(
                started.elapsed().as_secs() < 30,
                "native status never completed"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(call::<Result>(array, 0x20)(array, 0), S_OK);
        assert_eq!(call::<Result>(array, 0x20)(array, 1), S_OK);

        let host = game.join(path.trim_start_matches("G:\\"));
        let mut expected = vec![0u8; 4096];
        std::os::windows::fs::FileExt::seek_read(
            &std::fs::File::open(host).unwrap(),
            &mut expected,
            offset,
        )
        .unwrap();
        assert!(raw == expected, "uncompressed bytes differ from the dump");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("decoded"), &decoded).unwrap();
        let digest = super::super::sidecar::sha256_file(&dir.path().join("decoded")).unwrap();
        let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            digest, sha,
            "decoded sidecar bytes differ from the original"
        );
        println!("{path} @ {offset}: 4096 raw bytes and {decoded_size} decoded bytes verified");

        call::<Plain>(queue, 0x40)(queue);
        for object in [queue, array, file] {
            call::<Release>(object, 0x10)(object);
        }
    }
}
