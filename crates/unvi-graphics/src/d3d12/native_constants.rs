//! CPU-authored constant buffers backed by native DEFAULT resources.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ops::Range;
use std::ptr::{NonNull, null_mut};
use std::sync::{Mutex, OnceLock};

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER};
use windows_sys::core::HRESULT;

use super::buffers::{BufferMemory, NativeBuffer};
use super::com::OwnedInterface;
use super::fence::NativeFence;
use super::memory_observer;
use super::xbox_abi::DEVICE_VTABLE;
use super::xbox_resources::buffer_upload::{PendingUpload, submit_on_kind};

const BLOCK: usize = 256;
const PAGE: usize = 65536;
// v376 needs 2179 pages: the constant arena spreads views over all 16 offsets within 256 bytes.
// shortcut: 64 KiB per page, up to 256 MiB of mirrors; upgrade to a block suballocator.
const MAX_PAGES: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct ConstantView {
    address: u64,
    size: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        length: usize,
        copied: *mut usize,
    ) -> i32;
}

/// The mirrored page holding a view, and the view's range in it.
///
/// Console constants may start at any 16-byte boundary, but a native CBV must start
/// at 256 bytes; a page mirrors title memory from a base sharing the view's offset
/// within 256 bytes, so the view starts on a block in the native page.
fn view_range(view: ConstantView) -> Option<(usize, Range<usize>)> {
    let address = usize::try_from(view.address).ok()?;
    let length = (view.size as usize).checked_add(BLOCK - 1)? & !(BLOCK - 1);
    if address == 0 || address % 16 != 0 || length == 0 || length > PAGE {
        return None;
    }
    let shift = address % BLOCK;
    let aligned = address - shift;
    let base = (aligned & !(PAGE - 1)) + shift;
    let start = aligned & (PAGE - 1);
    let end = start.checked_add(length)?;
    (end <= PAGE).then_some((base, start..end))
}

fn read_cpu(address: usize, bytes: &mut [u8]) -> Result<(), HRESULT> {
    let mut copied = 0;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const c_void,
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            &mut copied,
        )
    };
    if ok == 0 || copied != bytes.len() {
        Err(E_FAIL)
    } else {
        Ok(())
    }
}

struct Page {
    buffer: NativeBuffer,
    gpu: u64,
    blocks: BTreeMap<usize, Option<[u8; BLOCK]>>,
    fixed: BTreeMap<usize, [u8; BLOCK]>,
    verified: bool,
}

struct QueueProgress {
    _queue: OwnedInterface,
    fence: NativeFence,
    value: u64,
}

#[derive(Default)]
struct State {
    device: usize,
    pages: BTreeMap<usize, Page>,
    indices: BTreeMap<u64, u32>,
    queues: BTreeMap<usize, QueueProgress>,
    pending: Vec<PendingUpload>,
}

// Native D3D12 objects support concurrent interface use. All owned upload
// state and queue submission ordering are serialized by this mutex.
unsafe impl Send for State {}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

unsafe fn slot(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}

unsafe fn native_view(device: *mut c_void, view: ConstantView) -> Result<ConstantView, HRESULT> {
    let (base, range) = view_range(view).ok_or(E_INVALIDARG)?;
    // A view inside a placed buffer is mirrored from title memory: v376 measured its
    // ranges as CPU-authored (99.99% non-zero, rewritten between binds; on Windows GPU
    // writes never reach title memory). Views into any other placed resource stay refused.
    // shortcut: a range the GPU also writes would read the CPU copy; upgrade with an
    // upload owner for the placed buffer that orders CPU uploads against GPU writes.
    if super::xbox_resources::registered_address(view.address)
        && super::xbox_resources::resource_at(view.address).and_then(|placed| {
            Some(placed.offset.checked_add(view.size.into())? <= placed.buffer_size?)
        }) != Some(true)
    {
        return Err(E_NOTIMPL);
    }
    let mut probe = vec![0; range.len()];
    read_cpu(base + range.start, &mut probe)?;
    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    let page = unsafe { ensure_page(&mut state, device, base)? };
    if page.fixed.range(range.clone()).next().is_some() {
        return Err(E_NOTIMPL);
    }
    for offset in (range.start..range.end).step_by(BLOCK) {
        page.blocks.entry(offset).or_insert(None);
    }
    Ok(ConstantView {
        address: page.gpu + range.start as u64,
        size: range.len() as u32,
    })
}

unsafe fn ensure_page(
    state: &mut State,
    device: *mut c_void,
    base: usize,
) -> Result<&mut Page, HRESULT> {
    if state.device != 0 && state.device != device as usize {
        return Err(E_NOTIMPL);
    }
    if !state.pages.contains_key(&base) {
        if state.pages.len() >= MAX_PAGES {
            return Err(E_OUTOFMEMORY);
        }
        let buffer = unsafe { NativeBuffer::create(device, PAGE, BufferMemory::Default) }?;
        type GpuAddress = unsafe extern "system" fn(*mut c_void) -> u64;
        let address: GpuAddress = unsafe { std::mem::transmute(slot(buffer.as_ptr(), 11)) };
        let gpu = unsafe { address(buffer.as_ptr()) };
        if gpu == 0 {
            return Err(E_FAIL);
        }
        state.device = device as usize;
        state.pages.insert(
            base,
            Page {
                buffer,
                gpu,
                blocks: BTreeMap::new(),
                fixed: BTreeMap::new(),
                verified: false,
            },
        );
        record(
            Severity::Info,
            "native-constants",
            format!("CPU page {base:#x} -> DEFAULT GPU VA {gpu:#x}"),
        );
    }
    Ok(state.pages.get_mut(&base).unwrap())
}

fn index_pattern(bytes: &[u8], count: u32) -> bool {
    let (triangles, fan) = match count {
        3072 => (1024, false),
        378 => (126, true),
        _ => return false,
    };
    bytes.len() == triangles * 6
        && bytes.chunks_exact(6).enumerate().all(|(i, triangle)| {
            let i = i as u16;
            let expected = if fan {
                [0, i + 1, i + 2]
            } else {
                let base = (i / 2) * 4;
                if i % 2 == 0 {
                    [base, base + 1, base + 2]
                } else {
                    [base, base + 2, base + 3]
                }
            };
            triangle
                .chunks_exact(2)
                .zip(expected)
                .all(|(value, expected)| u16::from_le_bytes(value.try_into().unwrap()) == expected)
        })
}

/// # Safety
/// Called only for the two verified title constructors of static index tables.
/// Their global owners retain the data for the title lifetime.
pub(super) unsafe fn static_index_view(
    device: *mut c_void,
    address: u64,
    count: u32,
) -> Result<(OwnedInterface, u64), HRESULT> {
    if !matches!(count, 3072 | 378) || super::xbox_resources::registered_address(address) {
        return Err(E_NOTIMPL);
    }
    let size = count * 2;
    let (base, range) = view_range(ConstantView { address, size }).ok_or(E_INVALIDARG)?;
    let mut bytes = vec![0; range.len()];
    read_cpu(address as usize, &mut bytes[..size as usize])?;
    if !index_pattern(&bytes[..size as usize], count) {
        return Err(E_INVALIDARG);
    }
    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    let page = unsafe { ensure_page(&mut state, device, base)? };
    for (offset, block) in (range.start..range.end)
        .step_by(BLOCK)
        .zip(bytes.chunks_exact(BLOCK))
    {
        if page.blocks.contains_key(&offset)
            && page
                .fixed
                .get(&offset)
                .is_none_or(|fixed| fixed.as_slice() != block)
        {
            return Err(E_NOTIMPL);
        }
    }
    for (offset, block) in (range.start..range.end)
        .step_by(BLOCK)
        .zip(bytes.chunks_exact(BLOCK))
    {
        if !page.fixed.contains_key(&offset) {
            page.verified = false;
        }
        page.fixed.insert(offset, block.try_into().unwrap());
        page.blocks.entry(offset).or_insert(None);
    }
    let resource =
        unsafe { OwnedInterface::retain(NonNull::new(page.buffer.as_ptr()).ok_or(E_POINTER)?) };
    let native = page.gpu + range.start as u64;
    state.indices.insert(address, size);
    record(
        Severity::Info,
        "native-constants",
        format!(
            "verified static R16_UINT table {address:#x} count={count} bytes={size} native={:#x}",
            native
        ),
    );
    Ok((resource, (range.start / 2) as u64))
}

/// Translate only the exact index buffers already owned by the upload path.
pub fn static_index_gpu_address(address: u64, size: u32, format: u32) -> Option<u64> {
    if format != 57 || size == 0 {
        return None;
    }
    let state = state().lock().unwrap_or_else(|error| error.into_inner());
    if state.indices.get(&address).copied() != Some(size) {
        return None;
    }
    let (base, range) = view_range(ConstantView { address, size })?;
    state.pages.get(&base)?.gpu.checked_add(range.start as u64)
}

/// Translate a title buffer range only when it lies inside one live placed buffer.
pub fn placed_buffer_gpu_address(address: u64, size: u32) -> Option<u64> {
    let binding = super::xbox_resources::resource_at(address)?;
    if binding.offset.checked_add(u64::from(size))? > binding.buffer_size? {
        return None;
    }
    type GpuAddress = unsafe extern "system" fn(*mut c_void) -> u64;
    let gpu_address: GpuAddress =
        unsafe { std::mem::transmute(slot(binding.resource.as_ptr(), 11)) };
    let base = unsafe { gpu_address(binding.resource.as_ptr()) };
    if base == 0 {
        return None;
    }
    base.checked_add(binding.offset)
}

pub(super) unsafe extern "system" fn create_constant_buffer_view(
    device: *mut c_void,
    desc: *const ConstantView,
    dest: usize,
) {
    type Create = unsafe extern "system" fn(*mut c_void, *const ConstantView, usize);
    let native: Create = unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(device, 17)) };
    let create = |device, desc, dest: usize| {
        super::xbox_descriptors::write_view_pair(dest as u64, true, |handle| unsafe {
            native(device, desc, handle as usize);
        });
    };
    if desc.is_null() {
        create(device, desc, dest);
        return;
    }
    let view = unsafe { desc.read() };
    super::xbox_descriptors::trace_view(
        dest as u64,
        "CBV",
        format_args!("address={:#x} size={}", view.address, view.size),
    );
    if view.address == 0 && view.size == 0 {
        create(device, null_mut(), dest);
        return;
    }
    match unsafe { native_view(device, view) } {
        Ok(native) => create(device, &native, dest),
        Err(hr) => {
            // A descriptor left unwritten keeps old bits the GPU would follow as an
            // address; a null view reads as zeros.
            // shortcut: views no page can mirror (crossing a page, unreadable) read as
            // zeros; upgrade by splitting them across two pages.
            create(device, null_mut(), dest);
            // Diagnostic: title memory holds only CPU writes on Windows (GPU writes land in
            // the native resource), so non-zero, changing bytes here are CPU-authored constants.
            let mut bytes = vec![0u8; view.size as usize];
            let cpu = match read_cpu(view.address as usize, &mut bytes) {
                Ok(()) => format!(
                    "nonzero={} fnv={:016x}",
                    bytes.iter().filter(|b| **b != 0).count(),
                    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
                    })
                ),
                Err(_) => "unreadable".into(),
            };
            record(
                Severity::Warning,
                "native-constants",
                format!(
                    "CBV {:#x} size={} dest={dest:#x} bound as null: {hr:#010x} cpu {cpu}",
                    view.address, view.size
                ),
            );
        }
    }
}

fn append_range(ranges: &mut Vec<Range<usize>>, offset: usize) {
    if let Some(last) = ranges.last_mut().filter(|r| r.end == offset) {
        last.end += BLOCK;
    } else {
        ranges.push(offset..offset + BLOCK);
    }
}

/// Snapshot only the referenced blocks and copy those whose bytes changed.
/// The page snapshot is empty when no block changed.
fn changed_blocks(base: usize, page: &Page) -> Result<(Vec<u8>, Vec<Range<usize>>), HRESULT> {
    // Thousands of mirrored pages are scanned per submission: reuse one buffer, and read
    // each run of adjacent title blocks with one call instead of one call per block.
    thread_local!(static SCRATCH: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; PAGE]));
    SCRATCH.with_borrow_mut(|bytes| {
        let read = |run: Range<usize>, bytes: &mut [u8]| {
            read_cpu(base + run.start, &mut bytes[run.clone()]).inspect_err(|_| {
                record(
                    Severity::Error,
                    "native-constants",
                    format!(
                        "constant blocks {:#x}+{} unreadable",
                        base + run.start,
                        run.len()
                    ),
                );
            })
        };
        let mut run: Option<Range<usize>> = None;
        for &offset in page.blocks.keys() {
            if let Some(fixed) = page.fixed.get(&offset) {
                bytes[offset..offset + BLOCK].copy_from_slice(fixed);
            } else if let Some(open) = run.as_mut().filter(|open| open.end == offset) {
                open.end += BLOCK;
            } else if let Some(done) = run.replace(offset..offset + BLOCK) {
                read(done, bytes)?;
            }
        }
        if let Some(done) = run {
            read(done, bytes)?;
        }
        let mut ranges = Vec::new();
        for (&offset, previous) in &page.blocks {
            if previous
                .as_ref()
                .is_none_or(|old| old.as_slice() != &bytes[offset..offset + BLOCK])
            {
                append_range(&mut ranges, offset);
            }
        }
        Ok((
            if ranges.is_empty() {
                Vec::new()
            } else {
                bytes.clone()
            },
            ranges,
        ))
    })
}

/// Read back only the immutable blocks after their upload on the same queue.
/// shortcut: synchronous opt-in startup diagnostic, not a per-frame readback.
unsafe fn verify_static_blocks(
    device: *mut c_void,
    queue: *mut c_void,
    kind: u32,
    page: &mut Page,
) -> Result<(), HRESULT> {
    if page.verified || page.fixed.is_empty() {
        return Ok(());
    }
    use super::commands::{ComputeCommands, execute_compute_lists};
    let length = page.fixed.len() * BLOCK;
    let readback = unsafe { NativeBuffer::create(device, length, BufferMemory::Readback)? };
    let mut commands = unsafe { ComputeCommands::create_for_kind(device, kind)? };
    for (index, &offset) in page.fixed.keys().enumerate() {
        unsafe {
            commands.copy_buffer_region(
                readback.as_ptr(),
                (index * BLOCK) as u64,
                page.buffer.as_ptr(),
                offset as u64,
                BLOCK as u64,
            )
        };
    }
    let list = commands.close()?;
    let fence = unsafe { NativeFence::create(device, 0, 0)? };
    let source =
        unsafe { OwnedInterface::retain(NonNull::new(page.buffer.as_ptr()).ok_or(E_POINTER)?) };
    let retained_queue = unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_POINTER)?) };
    let live = std::mem::ManuallyDrop::new((readback, list, fence, source, retained_queue));
    unsafe { execute_compute_lists(queue, &[&live.1])? };
    let hr = unsafe { live.2.signal_on(queue, 1) };
    if hr < 0 {
        return Err(hr);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match live.2.completed_value() {
            u64::MAX => return Err(0x887a0005u32 as i32),
            1.. => break,
            _ if std::time::Instant::now() >= deadline => return Err(0x800705b4u32 as i32),
            _ => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
    let live = std::mem::ManuallyDrop::into_inner(live);
    let mut actual = vec![0; length];
    unsafe { live.0.readback(0, &mut actual)? };
    if !page
        .fixed
        .values()
        .zip(actual.chunks_exact(BLOCK))
        .all(|(expected, actual)| expected.as_slice() == actual)
    {
        return Err(E_FAIL);
    }
    page.verified = true;
    record(
        Severity::Info,
        "native-constants",
        format!(
            "static index GPU readback verified {length} bytes on DEFAULT page {:#x}",
            page.gpu
        ),
    );
    Ok(())
}

/// Submit the engine's lists after uploading CPU-authored constants on the
/// same native queue. No CPU wait is used for ordinary submissions.
///
/// # Safety
/// All pointers must be live native interfaces, lists must be closed, and the
/// title must have finished authoring their constants before submission.
pub unsafe fn submit_title_lists(
    queue: *mut c_void,
    kind: u32,
    count: u32,
    lists: *const *mut c_void,
) -> Result<(), HRESULT> {
    type Execute = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);
    if queue.is_null() || lists.is_null() {
        return Err(E_POINTER);
    }
    let execute: Execute = unsafe { std::mem::transmute(slot(queue, 10)) };
    // CPU-written texture shadows reach their textures before the lists that read them.
    unsafe { super::texture_map::flush(super::native_sync::title_device(), queue, kind)? };
    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    if state.pages.is_empty() || kind == 3 {
        unsafe { execute(queue, count, lists) };
        return Ok(());
    }
    if !matches!(kind, 0 | 2) {
        return Err(E_NOTIMPL);
    }
    let device = state.device as *mut c_void;
    let _scan = memory_observer::begin_stable_scan();
    let before = memory_observer::snapshot();
    if before.active_writes != 0 || before.active_remappings != 0 {
        record(
            Severity::Error,
            "native-constants",
            format!(
                "submit while XMem is busy: writes={} remaps={}",
                before.active_writes, before.active_remappings
            ),
        );
        return Err(E_FAIL);
    }
    // Unguarded XMem events (allocations, kernel I/O) can land mid-scan: rescan until
    // one pass sees no event, so a racing write is never uploaded half-read.
    let mut before = before;
    let mut attempts = 0;
    let (changed, after) = loop {
        let mut changed = Vec::new();
        for (&base, page) in &state.pages {
            let (bytes, ranges) = changed_blocks(base, page)?;
            if !ranges.is_empty() {
                changed.push((base, bytes, ranges));
            }
        }
        let after = memory_observer::snapshot();
        attempts += 1;
        if before.last_sequence == after.last_sequence || attempts == 4 {
            break (changed, after);
        }
        before = after;
    };
    if before.last_sequence != after.last_sequence
        || before.mapping_generation != after.mapping_generation
        || after.active_writes != 0
        || after.active_remappings != 0
    {
        record(
            Severity::Error,
            "native-constants",
            format!("XMem changed during constant scan: before={before:?} after={after:?}"),
        );
        return Err(E_FAIL);
    }
    // shortcut: arbitrary title stores are not observed; the engine's normal
    // submit boundary must keep these CPU-authored constant ranges stable.
    let mut index = 0;
    while index < state.pending.len() {
        let upload = &state.pending[index];
        if upload.completed()? {
            state.pending.swap_remove(index);
        } else {
            let hr = unsafe { upload.wait_on(queue) };
            if hr < 0 {
                return Err(hr);
            }
            index += 1;
        }
    }
    if !changed.is_empty() {
        // shortcut: wait on all other tracked readers until per-list binding
        // ownership identifies exactly which queues use each constant page.
        for (&other, progress) in &state.queues {
            if other != queue as usize && progress.value != 0 {
                let hr = unsafe { progress.fence.wait_on(queue, progress.value) };
                if hr < 0 {
                    return Err(hr);
                }
            }
        }
        // One staged upload, list and fence for every changed page of this submission.
        let copies: Vec<_> = changed
            .iter()
            .map(|(base, bytes, ranges)| {
                (
                    state.pages[base].buffer.as_ptr(),
                    bytes.as_slice(),
                    ranges.as_slice(),
                )
            })
            .collect();
        let flight = unsafe { submit_on_kind(device, queue, kind, &copies) }?;
        drop(copies);
        state.pending.push(flight);
        let mut uploaded = 0usize;
        for (base, bytes, ranges) in changed {
            let page = state.pages.get_mut(&base).unwrap();
            for range in ranges {
                uploaded += range.len();
                for offset in (range.start..range.end).step_by(BLOCK) {
                    page.blocks.insert(
                        offset,
                        Some(bytes[offset..offset + BLOCK].try_into().unwrap()),
                    );
                }
            }
        }
        record(
            Severity::Info,
            "native-constants",
            format!("queued {uploaded} changed constant/index bytes on queue {queue:p}"),
        );
    }
    if std::env::var_os("UNVI_VERIFY_STATIC_INDICES").is_some_and(|value| value == "1") {
        for page in state.pages.values_mut() {
            unsafe { verify_static_blocks(device, queue, kind, page)? };
        }
    }
    if !state.queues.contains_key(&(queue as usize)) {
        let fence = unsafe { NativeFence::create(device, 0, 0) }?;
        let retained = unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_POINTER)?) };
        state.queues.insert(
            queue as usize,
            QueueProgress {
                _queue: retained,
                fence,
                value: 0,
            },
        );
    }
    let progress = state.queues.get_mut(&(queue as usize)).unwrap();
    let next = progress.value.checked_add(1).ok_or(E_FAIL)?;
    unsafe { execute(queue, count, lists) };
    let hr = unsafe { progress.fence.signal_on(queue, next) };
    if hr < 0 {
        return Err(hr);
    }
    progress.value = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_views_are_aligned_without_crossing_pages() {
        assert_eq!(
            view_range(ConstantView {
                address: 0x10100,
                size: 128
            }),
            Some((0x10000, 256..512))
        );
        assert_eq!(
            view_range(ConstantView {
                address: 0x1ff00,
                size: 257
            }),
            None
        );
        // An unaligned console view gets a page shifted by its offset within a block.
        assert_eq!(
            view_range(ConstantView {
                address: 0x10180,
                size: 128
            }),
            Some((0x10080, 256..512))
        );
        assert_eq!(
            view_range(ConstantView {
                address: 0x10188,
                size: 128
            }),
            None
        );
        let mut ranges = Vec::new();
        for offset in [0, 256, 768] {
            append_range(&mut ranges, offset);
        }
        assert_eq!(ranges, [0..512, 768..1024]);
    }

    #[test]
    fn static_index_tables_require_every_index() {
        let mut fan: Vec<u8> = (1u16..=126)
            .flat_map(|i| [0, i, i + 1])
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(index_pattern(&fan, 378));
        fan[750] ^= 1;
        assert!(!index_pattern(&fan, 378));
        let quads: Vec<u8> = (0u16..512)
            .flat_map(|i| {
                let n = i * 4;
                [n, n + 1, n + 2, n, n + 2, n + 3]
            })
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(index_pattern(&quads, 3072));
        assert!(!index_pattern(&quads[..6142], 3072));
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter and driver"]
    fn title_submission_uploads_changed_constant_blocks() {
        use super::super::commands::ComputeCommands;
        use super::super::queue::{XboxQueueDesc, create_native_queue_x};
        let layout = std::alloc::Layout::from_size_align(PAGE, PAGE).unwrap();
        let cpu = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!cpu.is_null());
        unsafe { std::ptr::write_bytes(cpu, 0x17, BLOCK * 2) };
        let fan: Vec<u8> = (1u16..=126)
            .flat_map(|i| [0, i, i + 1])
            .flat_map(u16::to_le_bytes)
            .collect();
        unsafe { std::ptr::copy_nonoverlapping(fan.as_ptr(), cpu.add(0x1800), fan.len()) };
        unsafe {
            let mut out = null_mut();
            let hr = super::super::create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let hr = create_native_queue_x(
                device.as_ptr(),
                XboxQueueDesc {
                    kind: 2,
                    flags: 0,
                    engine_or_pipe: 1,
                    queue: 0,
                },
                &mut out,
            );
            let queue = OwnedInterface::from_output(hr, out).unwrap();
            let view = native_view(
                device.as_ptr(),
                ConstantView {
                    address: cpu as u64,
                    size: (BLOCK * 2) as u32,
                },
            )
            .unwrap();
            assert_ne!(view.address, 0);
            let (indices, first) =
                static_index_view(device.as_ptr(), cpu.add(0x1800) as u64, 378).unwrap();
            assert_eq!(first, 0xc00);
            assert_eq!(
                static_index_gpu_address(cpu.add(0x1800) as u64, 756, 57),
                Some(view.address + 0x1800)
            );
            assert_eq!(
                static_index_gpu_address(cpu.add(0x1800) as u64, 758, 57),
                None
            );
            assert_eq!(
                static_index_gpu_address(cpu.add(0x1800) as u64, 756, 42),
                None
            );
            let source = state().lock().unwrap().pages[&(cpu as usize)]
                .buffer
                .as_ptr();
            assert_eq!(source, indices.as_ptr());
            let readback = NativeBuffer::create(
                device.as_ptr(),
                BLOCK * 2 + fan.len(),
                BufferMemory::Readback,
            )
            .unwrap();
            for pass in 0..2 {
                if pass == 1 {
                    std::ptr::write_bytes(cpu.add(BLOCK), 0x42, BLOCK);
                }
                let mut commands = ComputeCommands::create(device.as_ptr()).unwrap();
                commands.copy_buffer_region(readback.as_ptr(), 0, source, 0, (BLOCK * 2) as u64);
                commands.copy_buffer_region(
                    readback.as_ptr(),
                    (BLOCK * 2) as u64,
                    source,
                    first * 2,
                    fan.len() as u64,
                );
                let list = commands.close().unwrap();
                let pointer = list.as_ptr();
                submit_title_lists(queue.as_ptr(), 2, 1, &pointer).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let guard = state().lock().unwrap();
                    let progress = &guard.queues[&(queue.as_ptr() as usize)];
                    if progress.fence.completed_value() == progress.value {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline);
                    drop(guard);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let mut data = [0; BLOCK * 2];
                readback.readback(0, &mut data).unwrap();
                assert_eq!(&data[..BLOCK], &[0x17; BLOCK]);
                assert_eq!(
                    &data[BLOCK..],
                    &[if pass == 0 { 0x17 } else { 0x42 }; BLOCK]
                );
                let mut index_data = vec![0; fan.len()];
                readback.readback(BLOCK * 2, &mut index_data).unwrap();
                assert_eq!(index_data, fan);
            }
            *state().lock().unwrap() = State::default();
            std::alloc::dealloc(cpu, layout);
        }
    }
}
