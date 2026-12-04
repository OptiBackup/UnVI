//! `xmem.dll`: host-backed memory compatibility. CPU reservations and
//! physical-page views use Windows memory primitives and preserve the XMem
//! address/alignment constraints where possible. Physical pages can also be
//! staged into a Windows D3D12 upload buffer for an explicit GPU copy.
//! `gpu_observer` records CPU-side changes.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard,
};

use unvi_graphics::d3d12::buffers::{BufferMemory, NativeBuffer};
use windows_sys::Win32::Foundation::{
    CloseHandle, E_INVALIDARG, ERROR_COMMITMENT_LIMIT, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER,
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEM_RESET, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile3, MemExtendedParameterAddressRequirements, PAGE_NOACCESS, PAGE_READWRITE,
    SEC_COMMIT, SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc, VirtualAlloc2, VirtualFree,
    VirtualQueryEx,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::{BOOL, HRESULT};

// Serialize mapping changes against in-flight title/DStorage writes. Writers
// take a shared gate; remaps and frees take it exclusively.
static MEMORY_MAP_GATE: RwLock<()> = RwLock::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum WriteKey {
    Physical(usize),
    Virtual(usize),
}

struct WriteLockManager {
    held: Mutex<HashSet<WriteKey>>,
    changed: Condvar,
}

static WRITE_LOCKS: OnceLock<WriteLockManager> = OnceLock::new();

fn write_lock_manager() -> &'static WriteLockManager {
    WRITE_LOCKS.get_or_init(|| WriteLockManager {
        held: Mutex::new(HashSet::new()),
        changed: Condvar::new(),
    })
}

struct WriteKeysGuard {
    keys: Vec<WriteKey>,
}

impl Drop for WriteKeysGuard {
    fn drop(&mut self) {
        let manager = write_lock_manager();
        let mut held = manager.held.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            held.remove(key);
        }
        manager.changed.notify_all();
    }
}

fn lock_write_keys(mut keys: Vec<WriteKey>) -> WriteKeysGuard {
    keys.sort_unstable();
    keys.dedup();
    let manager = write_lock_manager();
    let mut held = manager.held.lock().unwrap_or_else(|e| e.into_inner());
    while keys.iter().any(|key| held.contains(key)) {
        held = manager
            .changed
            .wait(held)
            .unwrap_or_else(|e| e.into_inner());
    }
    held.extend(keys.iter().copied());
    drop(held);
    WriteKeysGuard { keys }
}

/// Keeps a title-owned destination stable against UnVI remaps/frees and
/// serializes overlapping DStorage writers for the same virtual pages.
pub struct TitleWriteGuard {
    // Drop the observer token, then range locks, before releasing the gate.
    _observer: crate::observer::WriteGuard,
    _keys: WriteKeysGuard,
    _gate: RwLockReadGuard<'static, ()>,
}

fn title_write_guard(
    keys: Vec<WriteKey>,
    address: usize,
    len: usize,
    object: usize,
    flags: u32,
) -> TitleWriteGuard {
    let gate = MEMORY_MAP_GATE.read().unwrap_or_else(|e| e.into_inner());
    let keys = lock_write_keys(keys);
    let observer = crate::observer::begin_write(address, len, object, flags);
    TitleWriteGuard {
        _observer: observer,
        _keys: keys,
        _gate: gate,
    }
}

/// Pins a linear title destination against XMem frees/remaps and serializes
/// overlapping DStorage writes until the returned guard is dropped.
pub fn title_virtual_write(address: usize, len: usize) -> Option<TitleWriteGuard> {
    let end = address.checked_add(len)?;
    let mut keys = Vec::new();
    if len != 0 {
        let first = address & !(PAGE - 1);
        let last = (end - 1) & !(PAGE - 1);
        let mut at = first;
        loop {
            keys.push(WriteKey::Virtual(at));
            if at == last {
                break;
            }
            at = at.checked_add(PAGE)?;
        }
    }
    Some(title_write_guard(keys, address, len, 0, 0))
}

/// Pins and serializes all physical pages touched by `[offset, offset + len)`.
pub fn title_physical_write(pages: &[usize], offset: usize, len: usize) -> Option<TitleWriteGuard> {
    let touched = touched_pages(pages, offset, len)?;
    let first_page = touched.first().copied().unwrap_or(0);
    let keys = touched.iter().copied().map(WriteKey::Physical).collect();
    Some(title_write_guard(keys, 0, len, first_page, 1))
}

// These hooks are also the eventual D3D12 memory-observer boundary. Until the
// observer consumes their ranges they do not claim GPU visibility/residency.
#[allow(dead_code)]
mod gpu_observer {
    use super::*;

    pub const SOFT_BY_TITLE_CALL: u8 = 0;

    pub struct Remapping {
        _observer: crate::observer::RemappingGuard,
        _gate: RwLockWriteGuard<'static, ()>,
    }

    pub fn soft_make_real(address: usize, size: usize, source: u8) {
        crate::observer::record_soft_make_real(address, size, source as usize);
    }
    pub fn title_memory_allocated(address: usize, size: usize) {
        crate::observer::record_allocation(address, size);
    }
    pub fn title_memory_section_gone(handle: usize) {
        crate::observer::record_memory_section_gone(handle);
    }
    pub fn title_memory_section(handle: usize, size: u64, on_wine: bool) {
        crate::observer::record_memory_section(handle, size as usize, on_wine);
    }
    pub fn kernel_will_write(address: usize, size: usize) {
        crate::observer::record_kernel_write_prepared(address, size);
    }
    pub fn title_memory_written(address: usize, size: usize, flags: bool) {
        crate::observer::record_write_completed(address, size, u32::from(flags));
    }
    pub fn title_memory_remapped(address: usize, size: usize) {
        crate::observer::record_memory_remapped(address, size);
    }
    pub fn title_memory_view(address: usize, size: usize, section: usize, offset: u64) {
        crate::observer::record_memory_view(address, size, section, offset);
    }
    pub fn title_memory_unmapping(address: usize, size: usize) {
        crate::observer::record_memory_unmapping(address, size);
    }
    pub fn title_memory_splitting(address: usize, size: usize) {
        crate::observer::record_memory_splitting(address, size);
    }
    pub fn map_lock_fine_on() -> bool {
        true
    }
    pub fn title_memory_remapping_in(ranges: &[(usize, usize)]) {
        for &(address, size) in ranges {
            crate::observer::record_remapping_range(address, size);
        }
    }
    pub fn title_memory_remapping() -> Remapping {
        let gate = MEMORY_MAP_GATE.write().unwrap_or_else(|e| e.into_inner());
        let observer = crate::observer::begin_remapping();
        Remapping {
            _observer: observer,
            _gate: gate,
        }
    }
    pub mod timeline {
        pub struct Span;
        pub fn span(_: &str) -> Span {
            Span
        }
    }

    pub mod console {
        use super::*;

        pub struct Console;
        pub fn current() -> Console {
            Console
        }

        // Windows has no Xbox memory partitions. Report the host's physical
        // memory as the standard-memory ceiling and zero GPU-optimal memory.
        // This is a host budget estimate, not an Xbox console budget.
        impl Console {
            pub fn title_memory(&self) -> (usize, usize) {
                let mut info = PERFORMANCE_INFORMATION {
                    cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
                    ..Default::default()
                };
                let ok = unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0;
                if !ok {
                    return (0, 0);
                }
                let bytes = info.PhysicalTotal.saturating_mul(info.PageSize);
                (0, bytes)
            }
        }
    }
}

const MIB: usize = 1 << 20;

/// Whether we run under Wine (its ntdll exports `wine_get_version`).
pub(crate) fn on_wine() -> bool {
    static WINE: LazyLock<bool> = LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll, always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

/// The executable image is the module that owns `__XMemAllocationHooks__`.
fn main_image() -> Option<*mut c_void> {
    // SAFETY: a null module name asks Windows for the current process image.
    let image = unsafe { GetModuleHandleA(std::ptr::null()) };
    (!image.is_null()).then_some(image)
}

fn stream_log_on() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("UNVI_MEMORY_TRACE").is_some_and(|value| value != "0"));
    *ON
}

/// Standard memory the title has handed to the system.
static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

// Console additions to the host's flags.
/// 2 MiB pages; the host reads this bit as large pages, which need a
/// privilege.
const PAGES_2M: u32 = 0x2000_0000;
/// With `PAGES_2M`: 64 KiB pages; the host reads it as AWE memory.
const PAGES_64K_BIT: u32 = 0x40_0000;
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
/// The host's protection constants and `PAGE_GUARD`. Above them the console
/// adds GPU access bits (0x800-0x40000). Write-combining and uncached are
/// dropped too: our GPU side reads this memory through the CPU.
const HOST_PROTECTION: u32 = 0x1ff;
/// XMem flags of memory both processors reach: all of ours.
const GRAPHICS: u64 = 3;
/// XMem flag bit of 32-bit graphics memory.
const ADDRESS_32BIT: u64 = 4;
/// The host's write watching (not in windows-sys' memory module).
const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// The addresses XMem `flags` allow, first and last: the low 4 GiB for
/// 32-bit memory; else from 4 GiB (kept for 32-bit requests, which the
/// title's big pools would otherwise crowd out) up to 46 down to 40 bits
/// from the field at bit 12, or 40 bits without one: the console keeps
/// title memory there, and its ray-tracing structures must be (
/// the title's BVH builder refuses one above; the title asks for its GPU heap
/// with no field). Decision 0001.
fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    (1 << 32, (1 << bits) - 1)
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    if !base.is_null() {
        gpu_observer::soft_make_real(base as usize, size, gpu_observer::SOFT_BY_TITLE_CALL);
    }
    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
            2 * MIB
        } else {
            0
        },
    };
    let asked = protect;
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    // A reservation of 64 KiB pages takes physical pages later
    // (`XMemMapPhysicalPages`); on the host only a placeholder can.
    // shortcut: committing part of such a reservation later would fail
    // (the title's 23 calls never do); replace that part of the
    // placeholder then.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder {
        if kind & MEM_REPLACE_PLACEHOLDER != 0 {
            // Part of a placeholder the title split: it stays one.
            return base;
        }
        protect = PAGE_NOACCESS;
    }
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    if placeholder {
        kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // Address requirements apply to reservations at an address of our choice.
    let constrained = base.is_null();
    if constrained {
        kind |= MEM_RESERVE;
        // The GPU side copies only the pages the title wrote since its last
        // copy; placeholders cannot be
        // watched (their physical-page views are copied whole).
        if kind & MEM_RESERVE_PLACEHOLDER == 0 {
            kind |= MEM_WRITE_WATCH;
        }
    }
    // SAFETY: the title's own arguments, cleaned of console bits; the
    // parameter points at `requirements`, which outlives the call.
    let at = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            base,
            size,
            kind,
            protect,
            if constrained {
                &mut parameter
            } else {
                std::ptr::null_mut()
            },
            constrained.into(),
        )
    };
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    if !at.is_null() && !placeholder {
        gpu_observer::title_memory_allocated(at as usize, size);
    }
    // (Grand Theft Auto VI asks for its 32-bit heap with kind 0x42000,
    // without the 64 KiB page bits: not `placeholder` above, though the host
    // makes a placeholder of it all the same.)
    if !at.is_null() && constrained && kind & MEM_COMMIT == 0 && flags & ADDRESS_32BIT != 0 {
        LOW_RESERVATIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((at as usize, size));
    }
    note_protection(asked, kind, flags, at as usize, size);
    at
}

/// What the title asks its memory to be (the console's protection, with the
/// bits that say how each processor reaches it: 0x200 uncached, 0x400
/// write-combined, 0x800 and on the GPU's): said for the 1st, 2nd, 4th.. time of
/// each, with how much so far. (For placing it: memory the CPU reaches
/// uncached or write-combined is memory it does not read.)
fn note_protection(protect: u32, kind: u32, flags: u64, at: usize, size: usize) {
    type Seen = std::collections::HashMap<(u32, u32, u64), (u64, usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let (n, bytes) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen
            .get_or_insert_with(Default::default)
            .entry((protect, kind, flags))
            .or_default();
        *e = (e.0 + 1, e.1 + size);
        *e
    };
    if n.is_power_of_two() {
        tracing::info!(
            "title memory asked for as protection {protect:#x}, kind {kind:#x}, flags {flags:#x}: {n} times, {} MB, last {at:#x}+{size:#x}",
            bytes >> 20
        );
    }
}

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the
/// same), then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    host: MEMORY_BASIC_INFORMATION,
    flags: u64,
    tag_code: u32,
    tag: [u8; 4],
}

// shortcut: every committed page reports graphics memory and no tag: the
// title's BVH builder, the only caller, throws on anything
// else; remember the flags of `XMemVirtualAlloc` regions if a caller ever
// tells CPU-only memory apart.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    gpu_observer::soft_make_real(address as usize, 1, gpu_observer::SOFT_BY_TITLE_CALL);
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: the title passes room for the whole structure; the host
    // fails on a null one.
    unsafe {
        if VirtualQueryEx(process, address, out.cast(), size) == 0 {
            return 0;
        }
        let info = &mut *out;
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

// `XMemAlloc` attributes: alignment as log2 (5 bits at 24, 4 bytes and up
// from 2), then the memory type, then bit 33: a 32-bit address.
const ALIGNMENT_SHIFT: u64 = 24;
const ALLOC_32BIT: u64 = 1 << 33;
/// Our block header: the block's size and alignment, just below the
/// pointer handed out.
const HEADER: usize = 2 * size_of::<usize>();

fn layout(size: usize, attributes: u64) -> Option<Layout> {
    // An alignment of at least 16 leaves room for the header.
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "system" fn(*mut c_void, u64);

/// The allocation and free routines the title's exe exports as
/// `__XMemAllocationHooks__` (the title does): `XMemAlloc` and
/// `XMemFree` call them, for the title's own calls and its middleware's;
/// the `…Default` exports do not.
fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        // Looked up once the title is mapped, which is before it runs.
        None => match main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                // SAFETY: a mapped image and a NUL-terminated name.
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: the export is two routine pointers.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The title's general allocator, for middleware too: its hook if it has
/// one, else [`XMemAllocDefault`].
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    }
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if attributes & ALLOC_32BIT != 0 {
        return XMemVirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ADDRESS_32BIT,
            PAGE_READWRITE,
        );
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    // shortcut: the host heap's addresses lie above 2^40, unlike the
    // console's; nothing seen builds ray-tracing structures in this memory
    // (the title uses its GPU heap). Sub-allocate from a
    // reservation below 2^40 if one does.
    // SAFETY: the layout has a non-zero size.
    let block = unsafe { alloc(layout) };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    // SAFETY: the block holds the alignment (at least the header) and then
    // `size` bytes.
    unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<[usize; 2]>()
            .write([layout.size(), layout.align()]);
        user.cast()
    }
}

/// Frees what [`XMemAllocDefault`] returned, given the same attributes.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    if address.is_null() {
        return;
    }
    let _changing = gpu_observer::title_memory_remapping();
    // SAFETY: the address came from `XMemAlloc` with these attributes: a
    // whole reservation, or a header-prefixed block.
    unsafe {
        if attributes & ALLOC_32BIT != 0 {
            VirtualFree(address, 0, MEM_RELEASE);
            return;
        }
        let user = address.cast::<u8>();
        let [size, align] = user.sub(HEADER).cast::<[usize; 2]>().read();
        dealloc(
            user.sub(align),
            Layout::from_size_align_unchecked(size, align),
        );
    }
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    // The candidate asserts that this capability is present before querying
    // its working set. The PC port exposes an empty tools partition: the
    // reported tools_limit/tools_used remain zero and no tools bytes are
    // fabricated or transferred. Non-empty tools transfers remain rejected.
    1
}

// Physical pages: on the console, 64 KiB frames a title maps into its own
// reservations, at more than one address if it likes. Here each allocation
// is a pagefile-backed section, its pages are 64 KiB slices of it, and a
// mapping is a view of consecutive slices in place of a host placeholder.

const PAGE: usize = 64 << 10;

struct Section {
    handle: HANDLE,
    pages: usize,
    /// A view of the whole section, kept ([`Section::window`]); 0 if the
    /// host gave none.
    window: std::sync::OnceLock<usize>,
    /// A bit per page: committed, as far as [`Section::window`] asked.
    committed: Box<[std::sync::atomic::AtomicU64]>,
}

impl Section {
    /// Where bytes of `n` pages from page `index` on can be written,
    /// whether or not the pages are mapped anywhere, committed.
    ///
    /// Every DirectStorage write mapped a view of its pages, committed it,
    /// faulted each of its 4 KiB pages in and unmapped it again, all of it
    /// under the process's one address-space lock, with 24 workers, the
    /// title's own mapping calls (about 100,000 views of one page) and our
    /// guards asking for the same lock. One view of the section, kept,
    /// costs that once per page.
    /// `UNVI_SECTION_WINDOW=0`: a view for each write, as before.
    fn window(&self, index: usize, n: usize) -> Option<usize> {
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        static ON: LazyLock<bool> =
            LazyLock::new(|| std::env::var_os("UNVI_SECTION_WINDOW").is_none_or(|v| v != "0"));
        if !*ON || index + n > self.pages {
            return None;
        }
        let base = *self.window.get_or_init(|| {
            // SAFETY: the whole of a section we own.
            unsafe { MapViewOfFile(self.handle, FILE_MAP_WRITE, 0, 0, self.pages * PAGE) }.Value
                as usize
        });
        if base == 0 {
            return None;
        }
        let missing =
            |page: usize| self.committed[page / 64].load(Ordering::Acquire) >> (page % 64) & 1 == 0;
        let mut page = index;
        while page < index + n {
            if !missing(page) {
                page += 1;
                continue;
            }
            let run = (page..index + n).take_while(|&p| missing(p)).count();
            if run == 0 {
                continue; // another worker committed it meanwhile
            }
            if !commit(base + page * PAGE, run * PAGE) {
                return None;
            }
            for p in page..page + run {
                self.committed[p / 64].fetch_or(1 << (p % 64), Ordering::AcqRel);
            }
            page += run;
        }
        Some(base + index * PAGE)
    }
}

impl Section {
    /// Commits the pages from `index` on that a view at `base` shows, unless
    /// all of them are ([`lean`]): committed for one view is for all.
    fn commit_shown(&self, index: usize, base: usize, len: usize) -> bool {
        use std::sync::atomic::Ordering;
        let pages = index..(index + len / PAGE).min(self.pages);
        let bit = |p: usize| (&self.committed[p / 64], 1 << (p % 64));
        let done = || {
            pages.clone().all(|p| {
                let (word, bit) = bit(p);
                word.load(Ordering::Acquire) & bit != 0
            })
        };
        if lean() && done() {
            return true;
        }
        if !counted(Call::Commit, || commit(base, len)) {
            return false;
        }
        for p in pages {
            let (word, bit) = bit(p);
            word.fetch_or(bit, Ordering::AcqRel);
        }
        true
    }
}

// SAFETY: a section handle may be used from any thread.
unsafe impl Send for Section {}
// SAFETY: as above.
unsafe impl Sync for Section {}

impl Drop for Section {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        if let Some(&base) = self.window.get()
            && base != 0
        {
            // SAFETY: our view; whoever writes through it holds the section.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: base as *mut c_void,
                })
            };
        }
        gpu_observer::title_memory_section_gone(self.handle as usize);
        // SAFETY: our handle; views keep the section alive on their own.
        unsafe { CloseHandle(self.handle) };
    }
}

/// Where a page lives, or what a view starts with: a section and a page
/// index in it.
#[derive(Clone)]
struct Slice {
    section: Arc<Section>,
    index: usize,
}

#[derive(Default)]
struct Physical {
    /// Mapped views by address: their length and what they show.
    views: BTreeMap<usize, (usize, Slice)>,
    /// Placeholders that are some view's own, left by its unmapping: address
    /// and length. The title may have joined one with others since.
    holes: HashMap<usize, usize>,
}

impl Physical {
    /// What the page at `at` shows.
    fn slice_at(&self, at: usize) -> Option<Slice> {
        self.views
            .range(..=at)
            .next_back()
            .filter(|(base, (size, _))| at < *base + size)
            .map(|(base, (_, s))| Slice {
                index: s.index + (at - base) / PAGE,
                section: s.section.clone(),
            })
    }
}

/// The title's pages by number.
struct Pages {
    next_page: usize,
    pages: HashMap<usize, Slice>,
}

/// Where the title sees its pages: [`Physical::views`] the other way.
/// Locked apart from them, and only for a moment ([`PAGES`]).
#[derive(Default)]
struct Shown {
    /// The addresses that show a page, by the page's section and index.
    /// Views of more than [`SHORT`] pages are in `long`.
    pages: HashMap<(usize, usize), Vec<usize>>,
    /// Address, bytes, section, first page.
    long: Vec<(usize, usize, usize, usize)>,
}

/// Pages of a view noted page by page in [`Shown::pages`].
const SHORT: usize = 64;

/// Taken after [`PHYSICAL`] where both are.
static SHOWN: LazyLock<RwLock<Shown>> = LazyLock::new(Default::default);

fn shown_mut() -> RwLockWriteGuard<'static, Shown> {
    SHOWN.write().unwrap_or_else(|e| e.into_inner())
}

impl Shown {
    fn note(&mut self, base: usize, len: usize, slice: &Slice) {
        let section = Arc::as_ptr(&slice.section) as usize;
        if len / PAGE > SHORT {
            self.long.push((base, len, section, slice.index));
            return;
        }
        for k in 0..len / PAGE {
            self.pages
                .entry((section, slice.index + k))
                .or_default()
                .push(base + k * PAGE);
        }
    }

    fn forget(&mut self, base: usize, len: usize, slice: &Slice) {
        if len / PAGE > SHORT {
            self.long.retain(|view| view.0 != base);
            return;
        }
        let section = Arc::as_ptr(&slice.section) as usize;
        for k in 0..len / PAGE {
            let key = (section, slice.index + k);
            if let Some(at) = self.pages.get_mut(&key) {
                at.retain(|&at| at != base + k * PAGE);
                if at.is_empty() {
                    self.pages.remove(&key);
                }
            }
        }
    }

    /// Where the title sees the page at `slice`: addresses and bytes.
    fn at(&self, slice: &Slice) -> Vec<(usize, usize)> {
        let section = Arc::as_ptr(&slice.section) as usize;
        let mut out: Vec<(usize, usize)> = self
            .pages
            .get(&(section, slice.index))
            .into_iter()
            .flatten()
            .map(|&at| (at, PAGE))
            .collect();
        for &(base, len, of, index) in &self.long {
            if of == section && (index..index + len / PAGE).contains(&slice.index) {
                out.push((base + (slice.index - index) * PAGE, PAGE));
            }
        }
        out
    }
}

/// See [`pages_written`].
pub fn stream_notice() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("UNVI_STREAM_NOTICE").is_none_or(|v| v != "0"));
    *ON
}

/// The views, changed by the title's mapping calls; held for as long as
/// those take (the host maps, commits and unmaps under it).
static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(Default::default);

fn physical() -> MutexGuard<'static, Physical> {
    PHYSICAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's pages. Apart from the views: DirectStorage looks pages up at
/// every request, from 24 workers, and used to wait there for the title's
/// mapping calls (12,000 waits of 1 to 170 ms in a load of 90 s). Written
/// only where the title allocates or frees pages. Taken after [`PHYSICAL`]
/// where both are.
static PAGES: LazyLock<RwLock<Pages>> = LazyLock::new(|| {
    RwLock::new(Pages {
        // Page numbers are opaque to titles; 0 stays unused.
        next_page: 0x10_0000,
        pages: HashMap::new(),
    })
});

fn page_table() -> RwLockReadGuard<'static, Pages> {
    PAGES.read().unwrap_or_else(|e| e.into_inner())
}

fn page_table_mut() -> RwLockWriteGuard<'static, Pages> {
    PAGES.write().unwrap_or_else(|e| e.into_inner())
}

/// `count` is in and out (pages wanted, pages given); all or nothing here.
pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    // A pagefile-backed section of `size` bytes, its pages committed when
    // first mapped or written (`commit`): the title asks for 6.1
    // GiB at once, which a busy host often cannot commit (error 1450).
    // SAFETY: plain section creation.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            // Under Wine a committed section is a sparse file, free until
            // touched, and committing a reserved one page by page costs a
            // wineserver request each that scans every range committed so
            // far: commit it whole there.
            PAGE_READWRITE | if on_wine() { SEC_COMMIT } else { SEC_RESERVE },
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        tracing::warn!(n, %error, "XMemAllocatePhysicalPages failed");
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
        return 0;
    }
    tracing::debug!(
        n,
        flags = format_args!("{flags:#x}"),
        "XMemAllocatePhysicalPages"
    );
    // For the GPU side's in-place census: only a committed section can be
    // opened as a host heap.
    gpu_observer::title_memory_section(handle as usize, size as u64, on_wine());
    let section = Arc::new(Section {
        handle,
        pages: n,
        window: std::sync::OnceLock::new(),
        committed: (0..n.div_ceil(64))
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect(),
    });
    let mut table = page_table_mut();
    let first = table.next_page;
    table.next_page += n * FRAMES;
    for index in 0..n {
        let slice = Slice {
            section: section.clone(),
            index,
        };
        table.pages.insert(first + index * FRAMES, slice);
    }
    // Title memory is touched without our locks: a fault there may wait for
    // a mapping call, which takes them.
    drop(table);
    for index in 0..n {
        // SAFETY: the title passes room for `n` page numbers.
        unsafe { pages.add(index).write(first + index * FRAMES) };
    }
    1
}

/// Page numbers count 4 KiB frames, so a 64 KiB page's is a multiple of
/// 16: the title keeps them as 21-bit `number >> 4` and rebuilds
/// them with `<< 4` (128 GiB of pages at most).
const FRAMES: usize = PAGE >> 12;

/// Pages still mapped stay readable through their views until unmapped.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    // SAFETY: the title passes `n` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) }.to_vec();
    let _changing = gpu_observer::title_memory_remapping();
    let mut table = page_table_mut();
    // Dropped without the lock: the last page of a section unmaps its window.
    let gone: Vec<Slice> = numbers
        .iter()
        .filter_map(|number| table.pages.remove(number))
        .collect();
    drop(table);
    // Let Windows immediately discard freed physical RAM pages without
    // pagefile writeback I/O during scene transitions (ported from RAZDA4A-XEN 7e9c3b90).
    if !gone.is_empty() && !on_wine() {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        for slice in &gone {
            if let Some(&base) = slice.section.window.get()
                && base != 0
                && shown.at(slice).is_empty()
                && (slice.section.committed[slice.index / 64].load(Ordering::Acquire)
                    >> (slice.index % 64)
                    & 1)
                    != 0
            {
                // SAFETY: removed from `table.pages` and not present in `SHOWN`;
                // MEM_RESET allows Windows to reclaim RAM without pagefile I/O.
                unsafe {
                    VirtualAlloc(
                        (base + slice.index * PAGE) as *const c_void,
                        PAGE,
                        MEM_RESET,
                        PAGE_READWRITE,
                    );
                }
            }
        }
    }
    drop(gone);
    1
}

/// A view of our own on consecutive slices of one section, committed and
/// writable, unmapped when dropped.
struct View {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl View {
    /// Maps `n` slices from `slice` on.
    fn map(slice: &Slice, n: usize) -> Option<View> {
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        let (offset, len) = ((slice.index * PAGE) as u64, n * PAGE);
        // SAFETY: slices of a section we own; the view is ours until dropped.
        let at = unsafe {
            MapViewOfFile(
                slice.section.handle,
                FILE_MAP_WRITE,
                (offset >> 32) as u32,
                offset as u32,
                len,
            )
        };
        if at.Value.is_null() {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "failed to map physical pages");
            return None;
        }
        let view = View { at, len };
        if !commit(at.Value as usize, len) {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "failed to commit physical pages");
            return None;
        }
        Some(view)
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the view holds `len` committed read-write bytes, ours
        // alone while `self` lives (other views of the slices only alias
        // them, as the console's do).
        unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // SAFETY: our view.
        unsafe { UnmapViewOfFile(self.at) };
    }
}

/// Runs of several sections mapped back to back into one placeholder: the
/// title's scattered physical pages as one contiguous range of the same
/// memory, with no copy. Each piece is unmapped (or released) when dropped.
struct Stitched {
    at: usize,
    /// Address, length and whether it is a mapped view (else a placeholder).
    pieces: Vec<(usize, usize, bool)>,
}

impl Stitched {
    fn map(runs: &[(Slice, usize)]) -> Option<Self> {
        let total = runs.iter().map(|(_, n)| n * PAGE).sum::<usize>();
        // SAFETY: a fresh placeholder reservation of our own.
        let at = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                total,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            )
        } as usize;
        if at == 0 {
            tracing::warn!(error = %std::io::Error::last_os_error(), total, "failed to reserve a stitched view");
            return None;
        }
        let mut stitched = Stitched {
            at,
            pieces: vec![(at, total, false)],
        };
        for (slice, n) in runs {
            let len = n * PAGE;
            let (start, rest, _) = stitched.pieces.pop()?;
            // SAFETY: splits the remaining placeholder of our reservation.
            if rest > len
                && unsafe {
                    VirtualFree(
                        start as *mut c_void,
                        len,
                        MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
                    )
                } == 0
            {
                stitched.pieces.push((start, rest, false));
                tracing::warn!(error = %std::io::Error::last_os_error(), "failed to split a stitched placeholder");
                return None;
            }
            stitched.pieces.push((start, len, false));
            if rest > len {
                stitched.pieces.push((start + len, rest - len, false));
            }
            let offset = (slice.index * PAGE) as u64;
            // SAFETY: slices of a section we own, into a placeholder piece of our own.
            let view = unsafe {
                MapViewOfFile3(
                    slice.section.handle,
                    GetCurrentProcess(),
                    start as *const c_void,
                    offset,
                    len,
                    MEM_REPLACE_PLACEHOLDER,
                    PAGE_READWRITE,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if view.Value.is_null() {
                tracing::warn!(error = %std::io::Error::last_os_error(), n, "failed to map stitched physical pages");
                return None;
            }
            let piece = stitched.pieces.len() - 1 - usize::from(rest > len);
            stitched.pieces[piece].2 = true;
            if !commit(start, len) {
                tracing::warn!(error = %std::io::Error::last_os_error(), n, "failed to commit stitched physical pages");
                return None;
            }
        }
        Some(stitched)
    }
}

impl Drop for Stitched {
    fn drop(&mut self) {
        for &(at, _, mapped) in &self.pieces {
            // SAFETY: pieces of our own reservation, each a view or a placeholder.
            unsafe {
                if mapped {
                    UnmapViewOfFile2(
                        GetCurrentProcess(),
                        MEMORY_MAPPED_VIEW_ADDRESS {
                            Value: at as *mut c_void,
                        },
                        0,
                    );
                } else {
                    VirtualFree(at as *mut c_void, 0, MEM_RELEASE);
                }
            }
        }
    }
}

fn touched_pages(pages: &[usize], offset: usize, len: usize) -> Option<&[usize]> {
    if len == 0 {
        return Some(&[]);
    }
    let end = offset.checked_add(len)?;
    pages.get(offset / PAGE..end.div_ceil(PAGE))
}

/// The pages behind bytes `[offset, offset + len)` of `pages` (64 KiB
/// each), as runs of consecutive slices of one section: each run's first
/// slice and its length in pages. One look at the page table. `None`
/// if a page is unknown or `pages` ends early.
fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let table = page_table();
    let mut runs: Vec<(Slice, usize)> = Vec::new();
    for page in pages {
        let Some(slice) = table.pages.get(page) else {
            tracing::warn!(
                page,
                offset,
                len,
                "a physical page the title does not own (any more)"
            );
            return None;
        };
        match runs.last_mut() {
            Some((first, n))
                if Arc::ptr_eq(&first.section, &slice.section)
                    && slice.index == first.index + *n =>
            {
                *n += 1;
            }
            _ => runs.push((slice.clone(), 1)),
        }
    }
    Some(runs)
}

/// Whether the title owns every page under bytes `[offset, offset + len)`.
pub fn pages_known(pages: &[usize], offset: usize, len: usize) -> bool {
    let table = page_table();
    pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .is_some_and(|pages| pages.iter().all(|page| table.pages.contains_key(page)))
}

/// Where the title sees the pages under bytes `[offset, offset + len)` now,
/// in order (for the streaming trace: whether that changed while a request
/// wrote them).
pub fn pages_shown(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let numbers = pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .unwrap_or_default();
    let slices: Vec<Slice> = {
        let table = page_table();
        numbers
            .iter()
            .filter_map(|n| table.pages.get(n))
            .cloned()
            .collect()
    };
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let mut at: Vec<(usize, usize)> = slices.iter().flat_map(|slice| shown.at(slice)).collect();
    at.sort_unstable();
    at
}

struct MappedSegment {
    window: Window,
    within: usize,
    data_offset: usize,
    len: usize,
}

// Map every run before copying so a later failure leaves the destination intact.
fn mapped_segments(pages: &[usize], offset: usize, len: usize) -> Option<Vec<MappedSegment>> {
    let runs = runs(pages, offset, len)?;
    let mut segments = Vec::with_capacity(runs.len());
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in &runs {
        let count = (n * PAGE - within).min(len - done);
        segments.push(MappedSegment {
            window: Window::map(slice, *n)?,
            within,
            data_offset: done,
            len: count,
        });
        (within, done) = (0, done + count);
    }
    (done == len).then_some(segments)
}

/// Copies `data` into physical pages, from `offset` bytes into the first,
/// whether or not they are mapped anywhere (DirectStorage destinations).
/// One view per run of consecutive pages, not one per page: each view
/// costs a map, a commit and an unmap (which flushes every core's TLB).
/// False if a page is unknown or the host fails.
pub fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(_writing) = title_physical_write(pages, offset, data.len()) else {
        return false;
    };
    let Some(segments) = mapped_segments(pages, offset, data.len()) else {
        return false;
    };
    for segment in &segments {
        // SAFETY: the page write guard prevents overlapping UnVI writers and
        // the map gate keeps each physical section/view alive until copied.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr().add(segment.data_offset),
                (segment.window.address() + segment.within) as *mut u8,
                segment.len,
            )
        };
    }
    std::sync::atomic::fence(Ordering::Release);
    pages_written(pages, offset, data.len());
    true
}

/// Copies a range of title physical pages into `out`. A failed mapping leaves
/// `out` untouched.
///
/// # Safety
/// The caller must exclude writes that bypass the physical-page locks,
/// including writes through title virtual aliases.
/// `out` must not alias the physical page data.
pub unsafe fn read_physical(pages: &[usize], offset: usize, out: &mut [u8]) -> bool {
    let Some(touched) = touched_pages(pages, offset, out.len()) else {
        return false;
    };
    if touched.is_empty() {
        return true;
    }
    let _gate = MEMORY_MAP_GATE.read().unwrap_or_else(|e| e.into_inner());
    let _keys = lock_write_keys(touched.iter().copied().map(WriteKey::Physical).collect());
    let Some(segments) = mapped_segments(pages, offset, out.len()) else {
        return false;
    };
    for segment in &segments {
        // SAFETY: all views are live and stable, and the caller excludes other aliases.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (segment.window.address() + segment.within) as *const u8,
                out.as_mut_ptr().add(segment.data_offset),
                segment.len,
            )
        };
    }
    true
}

/// Stages a snapshot of physical pages in a native D3D12 upload buffer. The
/// caller submits the copy and keeps the buffer live through GPU completion.
///
/// # Safety
/// A non-null `device` must be a live Windows `ID3D12Device`. The caller must
/// exclude writes that bypass the physical-page locks.
pub unsafe fn stage_physical_upload(
    device: *mut c_void,
    pages: &[usize],
    offset: usize,
    len: usize,
) -> Result<NativeBuffer, HRESULT> {
    touched_pages(pages, offset, len).ok_or(E_INVALIDARG)?;
    // SAFETY: the caller supplies a native device and excludes untracked page writes.
    unsafe {
        let mut upload = NativeBuffer::create(device, len, BufferMemory::Upload)?;
        upload.fill_upload(0, len, |out| {
            read_physical(pages, offset, out)
                .then_some(())
                .ok_or(E_INVALIDARG)
        })?;
        Ok(upload)
    }
}

/// Bytes `[offset, offset + len)` of physical pages, writable in place
/// until dropped: DirectStorage decodes into it instead of a buffer it
/// would then copy.
pub struct PageWindow {
    view: Window,
    within: usize,
    len: usize,
    _writing: TitleWriteGuard,
}

enum Window {
    /// In the section's own view, which the section holds.
    Kept(
        usize,
        #[expect(dead_code, reason = "held for the view")] Arc<Section>,
    ),
    Own(View),
    Stitched(Stitched),
}

impl Window {
    fn map(slice: &Slice, n: usize) -> Option<Self> {
        match slice.section.window(slice.index, n) {
            Some(at) => Some(Self::Kept(at, slice.section.clone())),
            None => View::map(slice, n).map(Self::Own),
        }
    }

    fn address(&self) -> usize {
        match self {
            Self::Kept(at, _) => *at,
            Self::Own(view) => view.at.Value as usize,
            Self::Stitched(stitched) => stitched.at,
        }
    }
}

impl PageWindow {
    pub fn bytes(&mut self) -> &mut [u8] {
        let (within, len) = (self.within, self.len);
        match &mut self.view {
            // SAFETY: committed bytes of the section's view, ours alone as
            // far as the runtime goes (other views alias them, as the
            // console's do).
            Window::Kept(at, _) => unsafe {
                std::slice::from_raw_parts_mut((*at + within) as *mut u8, len)
            },
            Window::Own(view) => &mut view.bytes()[within..within + len],
            // SAFETY: committed bytes of our stitched views, aliasing the pages as above.
            Window::Stitched(stitched) => unsafe {
                std::slice::from_raw_parts_mut((stitched.at + within) as *mut u8, len)
            },
        }
    }
}

/// A window on bytes `[offset, offset + len)` of `pages` when they are
/// consecutive pages of one allocation (how titles usually hand them out);
/// `None` otherwise (pages of several allocations, out of order, or
/// unknown, or a host failure), which `write_physical` then handles or
/// reports.
pub fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let writing = title_physical_write(pages, offset, len)?;
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    let view = Window::map(slice, *n)?;
    Some(PageWindow {
        view,
        within: offset % PAGE,
        len,
        _writing: writing,
    })
}

/// A [`page_window`] without its write guard, for writers that finish after
/// the call returns (Windows DirectStorage) and so cannot hold page locks
/// across title calls. The view stays mapped until this is dropped.
pub struct PageView {
    view: Window,
    within: usize,
}

impl PageView {
    pub fn as_mut_ptr(&self) -> *mut u8 {
        (self.view.address() + self.within) as *mut u8
    }
}

/// Pages of several allocations are stitched into one contiguous view of the same memory.
pub fn page_view(pages: &[usize], offset: usize, len: usize) -> Option<PageView> {
    if let Some(PageWindow { view, within, .. }) = page_window(pages, offset, len) {
        return Some(PageView { view, within });
    }
    let _writing = title_physical_write(pages, offset, len)?;
    let view = Window::Stitched(Stitched::map(&runs(pages, offset, len)?)?);
    Some(PageView {
        view,
        within: offset % PAGE,
    })
}

/// The title addresses that show bytes `[offset, offset + len)` of `pages`
/// now, byte for byte, as runs (address, bytes) in address order: a write
/// to the pages through a view of our own ([`page_window`],
/// [`write_physical`]) lands there too, and nothing that watches those
/// addresses sees it. Empty if no view shows them. Byte for byte, not by
/// whole pages: the title packs several small textures into one page and
/// fills each with a request of its own.
pub fn shown_at(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let Some(end) = offset.checked_add(len) else {
        return Vec::new();
    };
    let first = offset / PAGE;
    let Some(touched) = pages.get(first..end.div_ceil(PAGE)) else {
        return Vec::new();
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        touched
            .iter()
            .map(|page| table.pages.get(page).cloned())
            .collect()
    };
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        for (i, slice) in slices.iter().enumerate() {
            let Some(slice) = slice else { continue };
            // The bytes of this page that the write covers.
            let lo = if i == 0 { offset % PAGE } else { 0 };
            let hi = (end - (first + i) * PAGE).min(PAGE);
            pieces.extend(
                shown
                    .at(slice)
                    .into_iter()
                    .map(|(at, _)| (at + lo, hi - lo)),
            );
        }
    }
    pieces.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, bytes) in pieces {
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += bytes,
            _ => runs.push((at, bytes)),
        }
    }
    runs
}

/// DirectStorage has put bytes `[offset, offset + len)` of `pages` into
/// memory, through a view of our own: the GPU side is told where the title
/// sees them, so that what it copied there before they arrived (a texture
/// uploaded when its view was written holds whatever the pages held then)
/// is copied again. Call when the bytes are there.
/// `UNVI_STREAM_NOTICE=0`: not told; what is then done is
/// `UNVI_PAGE_WRITES`' to say (`gpu_observer::title_memory_written`).
pub fn pages_written(pages: &[usize], offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    for (at, bytes) in shown_at(pages, offset, len) {
        if stream_notice() {
            gpu_observer::kernel_will_write(at, bytes);
        } else {
            gpu_observer::title_memory_written(at, bytes, true);
        }
    }
}

/// What the title's mapping calls cost since the last asking, for the
/// streaming log, counted only while that log is on: calls, pages,
/// milliseconds in all, the longest one's and waiting for the lock; the same
/// of the GPU's page-mapping copies ([`map_alias`]; calls and milliseconds);
/// and by system call (unmap, split, map, commit) how many and their
/// milliseconds.
static MAPPING: [std::sync::atomic::AtomicU64; 15] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 15];

pub fn map_costs() -> Option<String> {
    let n: [u64; 15] = std::array::from_fn(|i| MAPPING[i].swap(0, Ordering::Relaxed));
    let time = |i: usize| matches!(i, 2 | 3 | 4 | 6 | 8 | 10 | 12 | 14);
    (n[0] + n[5] > 0).then(|| {
        let all: Vec<String> = n
            .iter()
            .enumerate()
            .map(|(i, &n)| if time(i) { n / 1_000_000 } else { n })
            .map(|n| n.to_string())
            .collect();
        all.join("\t")
    })
}

/// The system calls that change a mapping, as [`MAPPING`] counts them.
#[derive(Clone, Copy)]
enum Call {
    Unmap = 7,
    Split = 9,
    Map = 11,
    Commit = 13,
}

/// Runs `f`, a system call, and counts it while the streaming log is on.
fn counted<T>(call: Call, f: impl FnOnce() -> T) -> T {
    if !stream_log_on() {
        return f();
    }
    let started = std::time::Instant::now();
    let done = f();
    MAPPING[call as usize].fetch_add(1, Ordering::Relaxed);
    MAPPING[call as usize + 1].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    done
}

/// Counts a mapping call when dropped.
struct Costed {
    started: std::time::Instant,
    /// `None`: a copy of mappings.
    pages: Option<usize>,
    waited: u64,
}

impl Costed {
    fn begin(pages: Option<usize>) -> Option<Costed> {
        stream_log_on().then(|| Costed {
            started: std::time::Instant::now(),
            pages,
            waited: 0,
        })
    }
}

impl Drop for Costed {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos() as u64;
        let Some(pages) = self.pages else {
            MAPPING[5].fetch_add(1, Ordering::Relaxed);
            MAPPING[6].fetch_add(ns, Ordering::Relaxed);
            return;
        };
        for (i, n) in [1, pages as u64, ns].into_iter().enumerate() {
            MAPPING[i].fetch_add(n, Ordering::Relaxed);
        }
        MAPPING[3].fetch_max(ns, Ordering::Relaxed);
        MAPPING[4].fetch_add(self.waited, Ordering::Relaxed);
    }
}

/// Whether a mapping change asks the host only for what it needs: no split
/// of a placeholder that is already the view's own, no commit of section
/// pages that are committed (`UNVI_MAP_LEAN=0`: both every time, as
/// before).
///
/// All of the title's streaming goes through one thread, which maps the
/// pages of a batch and then submits it. Each call waits for the process's
/// one address-space lock, behind the guards' and the driver's: 200 to 400
/// us a page in the world against 10 in a menu, 2 to 4 s of every 5 s of
/// that thread (runs stream-1 and -2; all six stacks taken of it in the
/// opening were in these calls), so that models came as fast as their pages
/// could be mapped. A page took up to four calls (unmap, split, map,
/// commit), twice: the title maps a page into its pool and then has the GPU
/// map it into its tiled heap.
fn lean() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("UNVI_MAP_LEAN").is_none_or(|v| v != "0"));
    *ON
}

/// The title's streaming thread runs below normal priority, as do sixteen
/// workers of ours when pipelines are made; on the console nothing else
/// wants its core. Called where that thread maps and submits: lifts a
/// thread that is below normal to above it (`UNVI_STREAM_PRIORITY=0`:
/// left as the title set it).
pub(crate) fn lift_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("UNVI_STREAM_PRIORITY").is_none_or(|v| v != "0"));
    if !*ON {
        return;
    }
    // SAFETY: plain calls on this thread.
    unsafe {
        let thread = GetCurrentThread();
        if matches!(GetThreadPriority(thread), -2..0) {
            SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// Renderer port 1 (`UNVI_PORT_CONSTANTS=1`): read here for xmem's part,
/// [`arrange`].
fn port_on() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var("UNVI_PORT_CONSTANTS").is_ok_and(|v| v.trim() == "1"));
    *ON
}

/// The title's reservations of 64 KiB pages for 32-bit graphics memory:
/// base and bytes (one, of 185 MB, in Grand Theft Auto VI).
static LOW_RESERVATIONS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Pages given another place in their section so far by [`arrange`], and
/// the times it found a page that was not fresh.
static ARRANGED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Before `pages` are mapped at `base`: if `base` lies in a 32-bit graphics
/// reservation ([`LOW_RESERVATIONS`]) whose pages are all one section of
/// the same size, the page numbers are given the slices of that section in
/// the reservation's address order (each page at its offset in the
/// reservation), so that the reservation becomes one stretch of the section
/// and the GPU side can open it as one heap.
///
/// Grand Theft Auto VI takes all the pages of its 185 MB heap in one call
/// and maps its five pieces in another order than their addresses (run
/// port1-1: "Scattered"). Only fresh slices are exchanged: never mapped,
/// never written (no commit bit), so every page still reads as zeros and
/// which slice a number names is not observable by the title.
fn arrange(base: usize, pages: &[usize]) {
    let Some((first, bytes)) = LOW_RESERVATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|&(at, len)| at <= base && base + pages.len() * PAGE <= at + len)
    else {
        return;
    };
    let mut table = page_table_mut();
    let Some(section) = pages
        .first()
        .and_then(|p| table.pages.get(p))
        .map(|s| s.section.clone())
    else {
        return;
    };
    if section.pages * PAGE < bytes
        || !pages.iter().all(|p| {
            table
                .pages
                .get(p)
                .is_some_and(|s| Arc::ptr_eq(&s.section, &section))
        })
    {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 4 {
            tracing::warn!(
                at = format_args!("{base:#x}"),
                pages = pages.len(),
                section_pages = section.pages,
                reservation = bytes / PAGE,
                "renderer port 1: pages mapped into the 32-bit heap are not of one section as big as it: left where they are"
            );
        }
        return;
    }
    let fresh = |index: usize| {
        section.committed[index / 64].load(Ordering::Acquire) >> (index % 64) & 1 == 0
    };
    // Which number has which slice of the section.
    let mut owner: HashMap<usize, usize> = table
        .pages
        .iter()
        .filter(|(_, s)| Arc::ptr_eq(&s.section, &section))
        .map(|(&number, s)| (s.index, number))
        .collect();
    let mut moved = 0u64;
    for (i, number) in pages.iter().enumerate() {
        let want = (base - first) / PAGE + i;
        let Some(have) = table.pages.get(number).map(|s| s.index) else {
            continue;
        };
        if have == want {
            continue;
        }
        if !fresh(have) || !fresh(want) {
            ARRANGED[1].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(other) = owner.get(&want).copied()
            && let Some(slice) = table.pages.get_mut(&other)
        {
            slice.index = have;
            owner.insert(have, other);
        }
        if let Some(slice) = table.pages.get_mut(number) {
            slice.index = want;
        }
        owner.insert(want, *number);
        moved += 1;
    }
    if moved > 0 {
        let all = ARRANGED[0].fetch_add(moved, Ordering::Relaxed) + moved;
        tracing::info!(
            at = format_args!("{base:#x}"),
            pages = pages.len(),
            moved,
            all,
            not_fresh = ARRANGED[1].load(Ordering::Relaxed),
            "renderer port 1: the title's 32-bit graphics pages given their section's slices in address order"
        );
    }
}

/// Maps `n` pages at `address`, in place of what is mapped there; null
/// `pages` unmaps. Returns `address`, or null if a page or the host fails.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    let base = address as usize;
    // Read before any lock is taken: a fault in title memory may wait for
    // the mapping call that holds them.
    // SAFETY: the title passes `n` page numbers, or null.
    let pages =
        (!pages.is_null()).then(|| unsafe { std::slice::from_raw_parts(pages, n) }.to_vec());
    if port_on()
        && let Some(pages) = &pages
    {
        arrange(base, pages);
    }
    let mut costed = Costed::begin(Some(n));
    let _called = gpu_observer::timeline::span("the title's XMemMapPhysicalPages");
    let _busy = Busy::begin();
    let mut physical = physical();
    if let Some(costed) = &mut costed {
        costed.waited = costed.started.elapsed().as_nanos() as u64;
    }
    // Until the pages are mapped again: `unmap` takes whole views away and
    // maps what stays of them again, and a mapped view is a reservation
    // until it is committed. A read of title memory in place must not fall
    // into that gap (`gpu_observer::title_memory_remapping`).
    let _changing = remapping_for(|| vec![affected(&physical, base, n * PAGE)]);
    unmap(&mut physical, base, n * PAGE);
    let Some(pages) = pages else {
        return address;
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        pages
            .iter()
            .map(|page| table.pages.get(page).cloned())
            .collect()
    };
    let mut i = 0;
    while i < n {
        let Some(first) = slices[i].clone() else {
            tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page");
            return std::ptr::null_mut();
        };
        // One view per run of consecutive slices of one section.
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(slice, k)| {
                slice.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k
                })
            })
            .count();
        if !map(&mut physical, base + i * PAGE, run * PAGE, first) {
            return std::ptr::null_mut();
        }
        i += run;
    }
    address
}

/// One page at each address; null `pages`, or a page number 0, unmaps
/// (the title passes 0 for addresses to clear).
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    lift_thread();
    if side_by_side() > 1 && n > 1 && !deferred_views::on() {
        // Read before any lock is taken, as in `XMemMapPhysicalPages`.
        let wanted: Vec<(usize, usize)> = (0..n)
            // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
            .map(|i| unsafe {
                (
                    *addresses.add(i) as usize,
                    if pages.is_null() { 0 } else { *pages.add(i) },
                )
            })
            .collect();
        if wanted.iter().all(|w| w.0 % PAGE == 0) {
            return scatter(&wanted).into();
        }
    }
    for i in 0..n {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

// Stage 1 of Soft Views: verify the actual mapped GPU alias against the
// existing lasting section window. No placeholder-only pages are exposed.
fn soft_verify_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("UNVI_SOFT_VIEWS").is_some_and(|v| v == "verify"))
}
static SOFT_VERIFY: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];
fn verify_alias_range(physical: &Physical, base: usize, len: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    if len == 0 || base % PAGE != 0 || len % PAGE != 0 {
        return;
    }
    let mut here = vec![0u8; PAGE];
    let mut there = vec![0u8; PAGE];
    let read = |at: usize, out: &mut [u8]| {
        let mut got = 0;
        // Kernel-checked reads: never fault directly from the verification.
        unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                at as *const c_void,
                out.as_mut_ptr().cast(),
                out.len(),
                &mut got,
            ) != 0
                && got == out.len()
        }
    };
    for at in (base..base.saturating_add(len)).step_by(PAGE) {
        let Some(slice) = physical.slice_at(at) else {
            continue;
        };
        let result =
            match slice.section.window(slice.index, 1) {
                Some(window) if read(at, &mut here) && read(window, &mut there) => {
                    if here == there { 0 } else { 1 }
                }
                _ => 2,
            };
        let n = SOFT_VERIFY[result].fetch_add(1, Ordering::Relaxed) + 1;
        if result != 0 && n.is_power_of_two() {
            tracing::warn!(
                at,
                result,
                n,
                "soft views verification mismatch or unavailable (concurrent writes possible)"
            );
        }
    }
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let total = SOFT_VERIFY
        .iter()
        .map(|n| n.load(Ordering::Relaxed))
        .sum::<u64>();
    let last = LAST.load(Ordering::Relaxed);
    if total >= last + 1024
        && LAST
            .compare_exchange(last, total, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let [same, different, unavailable] =
            SOFT_VERIFY.each_ref().map(|n| n.load(Ordering::Relaxed));
        tracing::info!(
            same,
            different,
            unavailable,
            "soft views verification (real mappings retained)"
        );
    }
}

// Avoid real mapping churn only for an exact existing one-page alias.
// This is independent of deferred Soft Views: every address remains mapped.
fn alias_reuse_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("UNVI_ALIAS_REUSE").is_some_and(|v| v == "1"))
}
static ALIAS_REUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn exact_live_alias(physical: &Physical, at: usize, wanted: &Slice) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_MAPPED, VirtualQuery};
    if at % PAGE != 0 {
        return false;
    }
    let Some((size, existing)) = physical.views.get(&at) else {
        return false;
    };
    if *size != PAGE
        || existing.index != wanted.index
        || !Arc::ptr_eq(&existing.section, &wanted.section)
    {
        return false;
    }
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // Require the exact live view and ordinary writable protection.
    // Guarded, split, inaccessible or externally changed views fall back.
    let n = unsafe {
        VirtualQuery(
            at as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    n == size_of::<MEMORY_BASIC_INFORMATION>()
        && info.State == MEM_COMMIT
        && info.Type == MEM_MAPPED
        && info.Protect == PAGE_READWRITE
        && info.BaseAddress as usize == at
        && info.AllocationBase as usize == at
        && info.RegionSize == PAGE
}
fn reuse_alias(at: usize, wanted: &Slice) {
    // Preserve the logical remap notification, readback ticket invalidation
    // and GPU-side view census, even though the host mapping did not move.
    gpu_observer::title_memory_remapped(at, PAGE);
    gpu_observer::title_memory_view(
        at,
        PAGE,
        wanted.section.handle as usize,
        (wanted.index * PAGE) as u64,
    );
    let n = ALIAS_REUSED.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(1024) {
        tracing::info!(
            pages = n,
            avoided_map_calls = n,
            avoided_unmap_calls = n,
            "exact GPU alias mappings reused"
        );
    }
}

fn reuse_alias_range(physical: &Physical, to: usize, from: usize, len: usize) -> bool {
    if from == 0 || len == 0 || to % PAGE != 0 || from % PAGE != 0 || len % PAGE != 0 {
        return false;
    }
    let (Some(end), Some(source_end)) = (to.checked_add(len), from.checked_add(len)) else {
        return false;
    };
    // Original serial path removes the destination before resolving source.
    // Never alter the behaviour of overlapping or self-copy requests.
    if to < source_end && from < end {
        return false;
    }
    let mut slices = Vec::with_capacity(len / PAGE);
    for k in (0..len).step_by(PAGE) {
        let Some(slice) = physical.slice_at(from + k) else {
            return false;
        };
        if !exact_live_alias(physical, to + k, &slice) {
            return false;
        }
        slices.push(slice);
    }
    for (k, slice) in slices.iter().enumerate() {
        reuse_alias(to + k * PAGE, slice);
    }
    true
}

// Deferred GPU alias views. CPU maps still use the ordinary path.
mod deferred_views {
    use super::{Physical, Slice};

    // Deferred soft views need a GPU fault handler. UnVI does not install
    // one, so always use committed Windows views.
    pub(super) fn on() -> bool {
        false
    }

    pub(super) fn keep(_: &mut Physical, _: usize, _: &Slice) -> bool {
        false
    }

    pub(super) fn take(_: usize) -> bool {
        false
    }

    pub(super) fn line() {}
}
/// Maps the physical pages shown at `[from, from + len)` at `to` as well,
/// in place of what `to` shows; `from` 0 unmaps. The GPU's page-mapping
/// copies (queue `CopyPageMappingsBatchX`):
/// the title maps pages into a pool view, then has the GPU map them into its tiled
/// heap. Page by page; false if a source page is not mapped physical memory.
pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let (to, from, len) = (to as usize, from as usize, len as usize);
    let _costed = Costed::begin(None);
    let _busy = Busy::begin();
    let mut physical = physical();
    // As in `XMemMapPhysicalPages`: no read in place meets the gap.
    let _changing = remapping_for(|| vec![affected(&physical, to, len)]);
    if alias_reuse_on() && reuse_alias_range(&physical, to, from, len) {
        return true;
    }
    unmap(&mut physical, to, len);
    for k in (0..len).step_by(PAGE) {
        if from == 0 {
            break;
        }
        let at = from + k;
        let Some(slice) = physical.slice_at(at) else {
            return false;
        };
        if deferred_views::keep(&mut physical, to + k, &slice) {
            continue;
        }
        if !map(&mut physical, to + k, PAGE, slice) {
            return false;
        }
    }
    if soft_verify_on() {
        verify_alias_range(&physical, to, len);
    }
    if deferred_views::on() {
        deferred_views::line();
    }
    true
}

/// [`map_alias`] of many ranges, in order.
pub fn map_aliases(ranges: &[(u64, u64, u64)]) -> bool {
    let _costed = Costed::begin(None);
    lift_thread();
    if side_by_side() <= 1 || deferred_views::on() {
        return ranges
            .iter()
            .all(|&(to, from, len)| map_alias(to, from, len));
    }
    // By the page: the address, and the one whose page it is to show.
    let pages: Vec<(usize, Option<usize>)> = ranges
        .iter()
        .flat_map(|&(to, from, len)| {
            (0..len as usize)
                .step_by(PAGE)
                .map(move |k| (to as usize + k, (from != 0).then_some(from as usize + k)))
        })
        .collect();
    if pages
        .iter()
        .any(|p| p.0 % PAGE != 0 || p.1.is_some_and(|from| from % PAGE != 0))
    {
        return ranges
            .iter()
            .all(|&(to, from, len)| map_alias(to, from, len));
    }
    let mut ok = true;
    let mut at = 0;
    while at < pages.len() {
        let _busy = Busy::begin();
        let mut physical = physical();
        let mut ops: Vec<Op> = Vec::new();
        let mut touched = std::collections::HashSet::new();
        for &(to, from) in &pages[at..] {
            // A page the group changes already, or one it would be mapped
            // from: after it.
            if ops.len() == GROUP
                || touched.contains(&to)
                || from.is_some_and(|from| touched.contains(&from))
            {
                break;
            }
            let slice = from.map(|from| physical.slice_at(from));
            ok &= !matches!(slice, Some(None));
            touched.insert(to);
            ops.push(Op::new(to, slice.flatten()));
            at += 1;
        }
        let _changing = remapping_for(|| affected_ops(&physical, &ops));
        let verify = soft_verify_on().then(|| {
            ops.iter()
                .filter(|op| op.slice.is_some())
                .map(|op| op.at)
                .collect::<Vec<_>>()
        });
        if alias_reuse_on() {
            // A grouped op may have resolved its source through another
            // destination. The original group already captured its Slice.
            // Only exact one-page views can be retained; other operations
            // cannot temporarily split or remove those pages.
            ops.retain(|op| {
                if let Some(slice) = &op.slice
                    && exact_live_alias(&physical, op.at, slice)
                {
                    reuse_alias(op.at, slice);
                    false
                } else {
                    true
                }
            });
        }
        let done = if ops.is_empty() {
            true
        } else {
            change(&mut physical, ops)
        };
        if done && let Some(addresses) = verify {
            for at in addresses {
                verify_alias_range(&physical, at, PAGE);
            }
        }
        ok &= done;
    }
    ok
}

/// Maps (page number not 0) or unmaps each address; false if a page is not
/// the title's or the host refuses one.
fn scatter(wanted: &[(usize, usize)]) -> bool {
    let mut ok = true;
    let mut at = 0;
    while at < wanted.len() {
        let _busy = Busy::begin();
        let mut costed = Costed::begin(None);
        let mut ops: Vec<Op> = Vec::new();
        let mut physical = physical();
        if let Some(costed) = &mut costed {
            costed.waited = costed.started.elapsed().as_nanos() as u64;
        }
        {
            let table = page_table();
            let mut touched = std::collections::HashSet::new();
            for &(to, page) in &wanted[at..] {
                if ops.len() == GROUP || !touched.insert(to) {
                    break;
                }
                let slice = table.pages.get(&page).cloned();
                if page != 0 && slice.is_none() {
                    tracing::warn!(page, "XMemMapPhysicalPagesScatter: unknown page");
                    ok = false;
                }
                ops.push(Op::new(to, slice));
                at += 1;
            }
        }
        if let Some(costed) = &mut costed {
            costed.pages = Some(ops.len());
        }
        let _changing = remapping_for(|| affected_ops(&physical, &ops));
        ok &= change(&mut physical, ops);
    }
    ok
}

/// Pages changed under the locks at once.
const GROUP: usize = 64;

/// How many threads map a group of pages side by side (`UNVI_MAP_THREADS`;
/// 8 unless set; 1: the caller alone, a page after the other; `auto`: 1 while
/// mapping takes little of the time, [`WIDE`] while the title streams as fast
/// as its pages are mapped, [`Busy`]).
///
/// shortcut: `auto` is not the default. The intro's diner was there in time
/// with it (one run, textures-d3), but in the dorm, where each call takes 0.3
/// ms of something that only one at a time gets (until a step of the mission,
/// after which it takes 0.01), 16 threads map no more pages than one, and the
/// groups hold the mapping lock: 260 ms a frame against 125 (textures-d4, -d2).
///
/// Mapping and unmapping a view wait for a lock that every protection change
/// of a view takes too, and our guards make 100,000 of those a second, from
/// many threads, in the world: 0.2 to 4 ms a page. One thread stands in that
/// queue once at a time. In a bench (60,000 views, five threads changing
/// protections) one thread mapped 1,500 pages a second, eight 30,000.
fn side_by_side() -> usize {
    match asked_threads() {
        Some(n) => n,
        None if BUSY.2.load(Ordering::Relaxed) => WIDE,
        None => 1,
    }
}

/// Threads while the title streams fast: they stand in the host's queue side
/// by side, each for a millisecond or two a page in the world's first seconds.
const WIDE: usize = 16;

/// `UNVI_MAP_THREADS` as a number; `None`: by how much there is to map.
fn asked_threads() -> Option<usize> {
    static ASKED: LazyLock<Option<usize>> =
        LazyLock::new(|| match std::env::var("UNVI_MAP_THREADS") {
            Ok(v) if v.trim() == "auto" => None,
            v => Some(
                v.ok()
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(8)
                    .clamp(1, 32),
            ),
        });
    *ASKED
}

/// Of the window under way: when it began, the nanoseconds spent mapping in
/// it; and whether the last one was busy.
static BUSY: (
    Mutex<Option<std::time::Instant>>,
    AtomicU64,
    std::sync::atomic::AtomicBool,
) = (
    Mutex::new(None),
    AtomicU64::new(0),
    std::sync::atomic::AtomicBool::new(false),
);

/// Counts the time a mapping call of the title's takes, as long as it lives.
/// More than a quarter of a window, and the calls are what loading waits for
/// (one thread of the title's makes them); less than a twentieth, they are
/// not any more.
struct Busy(std::time::Instant);

impl Busy {
    fn begin() -> Busy {
        Busy(std::time::Instant::now())
    }
}

/// Whether mapping is busy after a window of `window` with `spent` in it.
fn busy_after(was: bool, spent: std::time::Duration, window: std::time::Duration) -> bool {
    spent * if was { 20 } else { 4 } > window
}

impl Drop for Busy {
    fn drop(&mut self) {
        const WINDOW: std::time::Duration = std::time::Duration::from_millis(250);
        let now = std::time::Instant::now();
        let all = BUSY
            .1
            .fetch_add((now - self.0).as_nanos() as u64, Ordering::Relaxed)
            + (now - self.0).as_nanos() as u64;
        let mut began = BUSY.0.lock().unwrap_or_else(|e| e.into_inner());
        let window = now - *began.get_or_insert(self.0);
        if window < WINDOW {
            return;
        }
        *began = Some(now);
        BUSY.1.store(0, Ordering::Relaxed);
        let was = BUSY.2.load(Ordering::Relaxed);
        let is = busy_after(was, std::time::Duration::from_nanos(all), window);
        if was != is {
            BUSY.2.store(is, Ordering::Relaxed);
            static SAID: AtomicU64 = AtomicU64::new(0);
            if asked_threads().is_none() && SAID.fetch_add(1, Ordering::Relaxed) < 200 {
                tracing::info!(
                    "title pages are mapped by {} (UNVI_MAP_THREADS): {:.0} ms of the last {:.0} ms went into mapping calls",
                    if is {
                        "several threads"
                    } else {
                        "the caller alone"
                    },
                    all as f64 / 1e6,
                    window.as_secs_f64() * 1e3
                );
            }
        }
    }
}

/// A page of address space to unmap and, with a slice, map anew.
struct Op {
    at: usize,
    slice: Option<Slice>,
    /// A view of this page alone is there, to be unmapped.
    had: bool,
    /// The placeholder is the page's own (or will be, after the unmapping).
    own: bool,
}

impl Op {
    fn new(at: usize, slice: Option<Slice>) -> Op {
        Op {
            at,
            slice,
            had: false,
            own: false,
        }
    }

    /// The system calls; whether the host did as asked.
    fn run(&self) -> bool {
        if self.had {
            // SAFETY: a view we mapped; it becomes a placeholder again.
            let gone = counted(Call::Unmap, || unsafe {
                UnmapViewOfFile2(
                    GetCurrentProcess(),
                    MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.at as *mut c_void,
                    },
                    MEM_PRESERVE_PLACEHOLDER,
                )
            });
            if gone == 0 {
                return false;
            }
        }
        let Some(slice) = &self.slice else {
            return true;
        };
        show(self.at, PAGE, slice, self.own)
    }
}

/// Does `ops`, each of another page, side by side: first what is noted of
/// the pages goes, then the system calls, then what is there now is noted.
/// With [`PHYSICAL`] and the change of mapping (`title_memory_remapping`)
/// held.
fn change(physical: &mut Physical, mut ops: Vec<Op>) -> bool {
    for op in &mut ops {
        let there = physical
            .views
            .range(..=op.at)
            .next_back()
            .filter(|(base, view)| op.at < **base + view.0)
            .map(|(base, view)| (*base, view.0));
        match there {
            Some((base, PAGE)) if base == op.at => {
                if let Some((size, slice)) = physical.views.remove(&op.at) {
                    shown_mut().forget(op.at, size, &slice);
                }
                gpu_observer::title_memory_unmapping(op.at, PAGE);
                physical.holes.remove(&op.at);
                (op.had, op.own) = (true, lean());
            }
            // Part of a larger view.
            Some(_) => {
                unmap(physical, op.at, PAGE);
            }
            None => {}
        }
        if op.had {
            continue;
        }
        op.own = physical.holes.remove(&op.at) == Some(PAGE) && lean();
        if op.slice.is_some() && !op.own {
            // Cut out of a larger placeholder here, not side by side: a
            // thread that maps a piece while others cut the same one can
            // fail.
            split(op.at, PAGE);
            op.own = true;
        }
    }
    let done = pool::all(ops);
    let mut ok = true;
    for (op, done) in done {
        match op.slice {
            Some(slice) if done => {
                // As in `map`.
                shown_mut().note(op.at, PAGE, &slice);
                gpu_observer::title_memory_remapped(op.at, PAGE);
                gpu_observer::title_memory_view(
                    op.at,
                    PAGE,
                    slice.section.handle as usize,
                    (slice.index * PAGE) as u64,
                );
                physical.views.insert(op.at, (PAGE, slice));
            }
            None if op.had && done => {
                physical.holes.insert(op.at, PAGE);
            }
            _ => ok &= done,
        }
    }
    ok
}

/// The threads that do the system calls of [`change`].
mod pool {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    use super::{Op, side_by_side};

    struct Batch {
        ops: Vec<(Op, AtomicBool)>,
        next: AtomicUsize,
        /// Ops not done yet.
        left: AtomicUsize,
        over: (Mutex<bool>, Condvar),
    }

    impl Batch {
        /// Does ops until none is left to begin.
        fn work(&self) {
            loop {
                let i = self.next.fetch_add(1, Ordering::Relaxed);
                let Some((op, done)) = self.ops.get(i) else {
                    return;
                };
                done.store(op.run(), Ordering::Release);
                if self.left.fetch_sub(1, Ordering::AcqRel) == 1 {
                    *self.over.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    self.over.1.notify_all();
                }
            }
        }
    }

    struct Pool {
        batches: Mutex<VecDeque<Arc<Batch>>>,
        more: Condvar,
    }

    fn pool() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        static STARTED: std::sync::Once = std::sync::Once::new();
        let pool = POOL.get_or_init(|| Pool {
            batches: Mutex::default(),
            more: Condvar::new(),
        });
        STARTED.call_once(|| {
            let started = (1..super::asked_threads()
                .unwrap_or(super::WIDE)
                .max(side_by_side()))
                .filter(|i| {
                    std::thread::Builder::new()
                        .name(format!("mapping {i}"))
                        .spawn(|| serve(pool))
                        .is_ok()
                })
                .count();
            tracing::info!(
                started,
                "threads that map pages side by side (UNVI_MAP_THREADS=1: none)"
            );
        });
        pool
    }

    fn serve(pool: &Pool) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        // SAFETY: a plain call on our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        let mut batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(batch) = batches.front().cloned() else {
                batches = pool.more.wait(batches).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            if batch.next.load(Ordering::Relaxed) >= batch.ops.len() {
                // All begun: nobody needs to see it any more.
                if batches.front().is_some_and(|b| Arc::ptr_eq(b, &batch)) {
                    batches.pop_front();
                }
                continue;
            }
            drop(batches);
            batch.work();
            batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Runs `ops`; each with whether the host did it.
    pub(super) fn all(ops: Vec<Op>) -> Vec<(Op, bool)> {
        // Waking the others takes longer than a few quick calls.
        if ops.len() < 3 {
            return ops
                .into_iter()
                .map(|op| {
                    let done = op.run();
                    (op, done)
                })
                .collect();
        }
        let n = ops.len();
        let batch = Arc::new(Batch {
            ops: ops
                .into_iter()
                .map(|op| (op, AtomicBool::new(false)))
                .collect(),
            next: AtomicUsize::new(0),
            left: AtomicUsize::new(n),
            over: Default::default(),
        });
        let pool = pool();
        pool.batches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(batch.clone());
        if n > side_by_side() {
            pool.more.notify_all();
        } else {
            (1..n).for_each(|_| pool.more.notify_one());
        }
        batch.work();
        let mut over = batch.over.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*over {
            over = batch.over.1.wait(over).unwrap_or_else(|e| e.into_inner());
        }
        drop(over);
        // No worker changes it any more (one may still hold it for a moment).
        batch
            .ops
            .iter()
            .map(|(op, done)| {
                let op = Op {
                    at: op.at,
                    slice: op.slice.clone(),
                    had: op.had,
                    own: op.own,
                };
                (op, done.load(Ordering::Acquire))
            })
            .collect()
    }
}

/// Maps `slice` and the slices after it over `[base, base + len)`, which
/// must lie in one placeholder.
fn map(physical: &mut Physical, base: usize, len: usize, slice: Slice) -> bool {
    let own = physical.holes.remove(&base) == Some(len) && lean();
    if !show(base, len, &slice, own) {
        return false;
    }
    // Noted before the GPU side is told: bytes DirectStorage put in earlier,
    // without notice at these addresses ([`pages_written`]), are there by
    // the time the copies of them go.
    shown_mut().note(base, len, &slice);
    // New contents, read-write: the GPU side's copies no longer guard it.
    gpu_observer::title_memory_remapped(base, len);
    // What the range shows now, for the GPU side's in-place census.
    gpu_observer::title_memory_view(
        base,
        len,
        slice.section.handle as usize,
        (slice.index * PAGE) as u64,
    );
    physical.views.insert(base, (len, slice));
    true
}

/// Cuts `[base, base + len)` out of the placeholder it is in (which fails
/// harmlessly when the range is the whole placeholder).
fn split(base: usize, len: usize) {
    // SAFETY: acts only on a placeholder.
    counted(Call::Split, || unsafe {
        VirtualFree(
            base as *mut c_void,
            len,
            MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        )
    });
}

/// The system calls of [`map`]; `own`: the placeholder at `base` is `len`
/// long already.
fn show(base: usize, len: usize, slice: &Slice, own: bool) -> bool {
    let map_view = || {
        // SAFETY: maps the section over a placeholder; acts only on one.
        counted(Call::Map, || unsafe {
            MapViewOfFile3(
                slice.section.handle,
                GetCurrentProcess(),
                base as *const c_void,
                (slice.index * PAGE) as u64,
                len,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        })
    };
    let mut view = if own {
        map_view()
    } else {
        MEMORY_MAPPED_VIEW_ADDRESS {
            Value: std::ptr::null_mut(),
        }
    };
    if view.Value as usize != base {
        split(base, len);
        view = map_view();
    }
    if view.Value as usize != base {
        tracing::warn!(
            address = format_args!("{base:#x}"),
            len,
            error = %std::io::Error::last_os_error(),
            "mapping physical pages failed (not a placeholder?)"
        );
        return false;
    }
    if !slice.section.commit_shown(slice.index, base, len) {
        // SAFETY: the view just mapped, back to a placeholder.
        unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
        return false;
    }
    true
}

/// Commits the section pages a view shows (once per page, whichever view).
fn commit(base: usize, len: usize) -> bool {
    if on_wine() {
        return true; // sections are committed whole there
    }
    // SAFETY: `[base, base + len)` is a view of a reserved section.
    if !unsafe { VirtualAlloc(base as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
        return true;
    }
    commit_refused(len, "physical pages", std::io::Error::last_os_error());
    false
}

/// Reports memory the host would not give: at the Windows commit limit to
/// `crashes.log`, since the title usually faults soon after on the null it
/// gets; otherwise as a warning.
fn commit_refused(len: usize, what: &str, error: std::io::Error) {
    if error.raw_os_error() == Some(ERROR_COMMITMENT_LIMIT as i32) {
        let mut info = PERFORMANCE_INFORMATION {
            cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        // SAFETY: the buffer and size describe a writable PERFORMANCE_INFORMATION.
        let queried = unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0;
        unvi_diagnostics::record(
            unvi_diagnostics::Severity::Error,
            "memory",
            commit_limit_message(len, what, &error, queried.then_some(&info)),
        );
    } else {
        tracing::warn!(len, %error, "committing {what} failed");
    }
}

fn commit_limit_message(
    len: usize,
    what: &str,
    error: &std::io::Error,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    let mut message = format!(
        "UnVI: Windows commit limit reached while committing {len} bytes of {what}: {error}.\n"
    );
    if let Some(info) = info {
        use std::fmt::Write;

        let committed = info.CommitTotal * info.PageSize / MIB;
        let limit = info.CommitLimit * info.PageSize / MIB;
        let _ = writeln!(
            message,
            "System commit: {committed} MiB of {limit} MiB in use."
        );
    }
    message.push_str(
        "Close other applications or increase the Windows paging file size, then retry.\n",
    );
    message
}

/// Returns `[base, base + len)` to placeholders; views reaching past it
/// are mapped again outside it.
// Include every whole view temporarily removed by unmap, including
// neighbours that are immediately mapped back.
fn remapping_for(ranges: impl FnOnce() -> Vec<(usize, usize)>) -> gpu_observer::Remapping {
    let changing = gpu_observer::title_memory_remapping();
    if gpu_observer::map_lock_fine_on() {
        gpu_observer::title_memory_remapping_in(&ranges());
    }
    changing
}
fn affected(physical: &Physical, base: usize, len: usize) -> (usize, usize) {
    let end = base.saturating_add(len);
    let (mut lo, mut hi) = (base, end);
    if let Some((&at, (size, _))) = physical.views.range(..=base).next_back()
        && at.saturating_add(*size) > base
    {
        lo = lo.min(at);
        hi = hi.max(at.saturating_add(*size));
    }
    for (&at, (size, _)) in physical.views.range(base..end) {
        hi = hi.max(at.saturating_add(*size));
    }
    (lo, hi)
}
fn affected_ops(physical: &Physical, ops: &[Op]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<_> = ops
        .iter()
        .map(|op| affected(physical, op.at, PAGE))
        .collect();
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (lo, hi) in ranges {
        if let Some(last) = out.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else {
            out.push((lo, hi));
        }
    }
    out
}
fn unmap(physical: &mut Physical, base: usize, len: usize) {
    // No bytes: no view to return. The search below would still find the
    // view holding `base` and cut it in two there, and its range of views
    // starting inside would run backwards (which `BTreeMap` panics on).
    if len == 0 {
        return;
    }
    let end = base + len;
    // Views do not overlap: the one holding `base`, then those starting
    // inside (the GPU's page mappings make one view per page).
    let first = physical
        .views
        .range(..=base)
        .next_back()
        .filter(|(at, (size, _))| *at + size > base)
        .map(|(at, _)| *at);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(physical.views.range(base + 1..end).map(|(at, _)| *at))
        .collect();
    for at in hit {
        let Some((size, slice)) = physical.views.remove(&at) else {
            continue;
        };
        shown_mut().forget(at, size, &slice);
        if at < base || at + size > end {
            // Parts of it stay, and are mapped again below.
            gpu_observer::title_memory_splitting(at, size);
        }
        let soft = deferred_views::take(at);
        gpu_observer::title_memory_unmapping(at, size);
        if soft {
            physical.holes.insert(at, size);
            continue;
        }
        // SAFETY: a view we mapped; it becomes a placeholder again.
        let gone = counted(Call::Unmap, || unsafe {
            UnmapViewOfFile2(
                GetCurrentProcess(),
                MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: at as *mut c_void,
                },
                MEM_PRESERVE_PLACEHOLDER,
            )
        });
        if gone != 0 && at >= base && at + size <= end {
            physical.holes.insert(at, size);
        }
        if at < base {
            map(physical, at, base - at, slice.clone());
        }
        if at + size > end {
            let index = slice.index + (end - at) / PAGE;
            map(physical, end, at + size - end, Slice { index, ..slice });
        }
    }
}

/// The oldest layout we know; newer titles pass other flag values (Minecraft
/// 0x20000001) and read the same leading fields.
#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

/// The title's budget and our process's commit as what it uses. No tools
/// memory: a retail console.
// shortcut: all fields are filled whatever the flags ask for, and use is
// not split by bandwidth class (GPU-optimal use reads 0); track
// allocations per class if a title budgets from that field.
pub extern "system" fn XMemGetWorkingSetStatistics(_which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    let (gpu_optimal, standard) = gpu_observer::console::current().title_memory();
    let stats = WorkingSet {
        title_limit: gpu_optimal + standard - TRANSFERRED.load(Ordering::Relaxed),
        title_used: counters.PagefileUsage,
        gpu_optimal_limit: gpu_optimal,
        ..Default::default()
    };
    // What the title is told, logged at the first asking and at every
    // 1,024th: "used" is all the process has committed, the layer's own
    // memory and the card's included (27 GB in run 60's gameplay against a
    // limit of 13.5 GB). A title that budgets its streaming from these two
    // figures believes it is far over its limit.
    // shortcut: the figure is not yet the title's own memory alone (its
    // heaps and the pages it mapped); count those if this line shows the
    // title asking.
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, Ordering::Relaxed);
    if asked.is_multiple_of(1024) {
        tracing::info!(
            asked = asked + 1,
            which = _which,
            limit_mb = stats.title_limit >> 20,
            used_mb = stats.title_used >> 20,
            "the title asks how much memory it uses"
        );
    }
    // SAFETY: checked non-null; the title passes room for the structure.
    unsafe { out.write(stats) };
    1
}

/// Hands title memory (standard, in 2 MiB pages) to the system. The other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = gpu_observer::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allocate_pages(count: usize) -> Vec<usize> {
        let mut actual = count;
        let mut pages = vec![0usize; count];
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut actual, pages.as_mut_ptr()),
            1
        );
        assert_eq!(actual, count);
        assert!(pages.iter().all(|page| *page != 0));
        pages
    }

    fn reserve_pages(count: usize) -> *mut c_void {
        XMemVirtualAlloc(
            std::ptr::null_mut(),
            count * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        )
    }

    fn release_reservation(base: *mut c_void) {
        // SAFETY: `base` is the complete placeholder reservation created by
        // `reserve_pages`, and all mapped views have already been removed.
        assert_ne!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn xmem_working_set_layout_matches_the_ported_contract() {
        assert_eq!(size_of::<WorkingSet>(), 0x50);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
        assert_eq!(size_of::<BasicInformation>(), 0x40);
    }

    #[test]
    fn tools_memory_capability_matches_the_candidate_assertion() {
        assert_eq!(XMemIsToolsMemAvailable(), 1);
    }

    #[test]
    fn zero_length_memory_transfer_is_a_noop_for_all_kinds() {
        assert_eq!(XMemTransferMemory(0, 0), 1);
        assert_eq!(XMemTransferMemory(1, 0), 1);
        assert_eq!(XMemTransferMemory(2, 0), 1);
    }

    #[test]
    fn nonzero_unsupported_tools_transfer_is_rejected() {
        assert_eq!(XMemTransferMemory(1, MIB), 0);
        assert_eq!(XMemTransferMemory(2, MIB), 0);
    }

    #[test]
    fn default_allocations_honor_xmem_alignment_and_free() {
        for (field, alignment) in [(0, 16), (4, 16), (0x0c, 4096), (0x10, PAGE)] {
            let attributes = (field as u64) << ALIGNMENT_SHIFT | (1 << 29);
            let address = XMemAllocDefault(4096, attributes);
            assert!(!address.is_null());
            assert_eq!(address as usize % alignment, 0, "field {field:#x}");
            // SAFETY: the allocator returned 4096 writable bytes.
            unsafe { address.cast::<u8>().write_bytes(0xA5, 4096) };
            XMemFreeDefault(address, attributes);
        }

        let low = XMemAllocDefault(4096, ALLOC_32BIT);
        assert!(!low.is_null() && (low as usize) < (1usize << 32));
        XMemFreeDefault(low, ALLOC_32BIT);
    }

    #[test]
    fn virtual_alloc_honors_large_page_alignment_and_address_range() {
        const GPU_READ_WRITE: u32 = 0x2000;
        let address = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * MIB,
            PAGES_2M | MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | (7 << 12),
            PAGE_READWRITE | GPU_READ_WRITE,
        );
        assert!(!address.is_null());
        assert_eq!(address as usize % (2 * MIB), 0);
        assert!((address as usize) < (1usize << 40));
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: the pseudo process handle needs no closing.
        assert_eq!(
            XMemVirtualQuery(unsafe { GetCurrentProcess() }, address, &mut info),
            1
        );
        assert_eq!(info.host.State, MEM_COMMIT);
        assert_eq!(info.host.Protect, PAGE_READWRITE);
        assert_eq!(info.flags, GRAPHICS);
        // SAFETY: `address` is the base of our complete VirtualAlloc2 region.
        assert_ne!(unsafe { VirtualFree(address, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn physical_pages_are_shared_by_multiple_virtual_views() {
        let pages = allocate_pages(2);
        let base = reserve_pages(2);
        let alias = reserve_pages(1);
        assert!(!base.is_null() && !alias.is_null());
        assert_eq!(XMemMapPhysicalPages(base, 2, pages.as_ptr()), base);
        assert_eq!(XMemMapPhysicalPages(alias, 1, pages[1..].as_ptr()), alias);

        // SAFETY: both addresses are mapped read/write views of the same page.
        unsafe {
            base.cast::<u8>().add(PAGE + 17).write(0x5A);
            assert_eq!(alias.cast::<u8>().add(17).read(), 0x5A);
        }

        assert_eq!(XMemMapPhysicalPages(base, 2, std::ptr::null()), base);
        assert_eq!(XMemMapPhysicalPages(alias, 1, std::ptr::null()), alias);
        release_reservation(base);
        release_reservation(alias);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    fn overlapping_physical_writers_are_serialized_by_page_id() {
        let pages = allocate_pages(1);
        let held = title_physical_write(&pages, 0, 0x100).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let worker_barrier = barrier.clone();
        let worker_pages = pages.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            let _write = title_physical_write(&worker_pages, 0, 0x100).unwrap();
            sent.send(()).unwrap();
        });
        barrier.wait();
        assert!(
            received
                .recv_timeout(std::time::Duration::from_millis(25))
                .is_err()
        );
        drop(held);
        received
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        worker.join().unwrap();
        assert_eq!(XMemFreePhysicalPages(1, pages.as_ptr()), 1);
    }

    #[test]
    fn freeing_physical_pages_waits_for_a_live_page_window() {
        let pages = allocate_pages(1);
        let window = page_window(&pages, 0, 0x100).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let worker_barrier = barrier.clone();
        let worker_pages = pages.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            let result = XMemFreePhysicalPages(1, worker_pages.as_ptr());
            sent.send(result).unwrap();
        });
        barrier.wait();
        assert!(
            received
                .recv_timeout(std::time::Duration::from_millis(25))
                .is_err()
        );
        drop(window);
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            1
        );
        worker.join().unwrap();
    }

    #[test]
    fn physical_write_preflights_all_runs_before_copying() {
        let pages = allocate_pages(1);
        let base = reserve_pages(1);
        assert!(!base.is_null());
        assert_eq!(XMemMapPhysicalPages(base, 1, pages.as_ptr()), base);
        // SAFETY: the mapped page is writable and owned by this test.
        unsafe { base.cast::<u8>().write_bytes(0x5a, 0x100) };

        let unknown = [pages[0], usize::MAX];
        let data = vec![0xa5; PAGE * 2];
        assert!(!write_physical(&unknown, 0, &data));
        // SAFETY: the first page remains mapped and the preflight failed
        // before any segment was copied.
        unsafe {
            assert!(
                std::slice::from_raw_parts(base.cast::<u8>(), 0x100)
                    .iter()
                    .all(|byte| *byte == 0x5a)
            );
        }

        assert_eq!(XMemMapPhysicalPages(base, 1, std::ptr::null()), base);
        release_reservation(base);
        assert_eq!(XMemFreePhysicalPages(1, pages.as_ptr()), 1);
    }

    #[test]
    fn page_view_stitches_pages_of_separate_sections_without_a_copy() {
        let first = allocate_pages(1)[0];
        let second = allocate_pages(1)[0];
        // Out of allocation order, across the page boundary.
        let pages = [second, first];
        let offset = PAGE - 3;
        let source = b"UnVI stitched";
        {
            let view = page_view(&pages, offset, source.len()).unwrap();
            // SAFETY: the view maps `source.len()` writable bytes of pages the test owns.
            unsafe {
                std::ptr::copy_nonoverlapping(source.as_ptr(), view.as_mut_ptr(), source.len())
            };
        }
        let mut result = [0; 13];
        // SAFETY: the test exclusively owns the physical pages.
        assert!(unsafe { read_physical(&pages, offset, &mut result) });
        assert_eq!(&result, source);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    fn physical_read_spans_separate_sections_and_rejects_unknown_pages() {
        let first = allocate_pages(1)[0];
        let second = allocate_pages(1)[0];
        let pages = [first, second];
        let offset = PAGE - 3;
        let source = b"UnVI snapshot";
        assert!(write_physical(&pages, offset, source));

        let mut result = [0; 13];
        // SAFETY: the test exclusively owns the physical pages.
        assert!(unsafe { read_physical(&pages, offset, &mut result) });
        assert_eq!(&result, source);
        result.fill(0x5a);
        // SAFETY: both valid pages are exclusively owned.
        unsafe {
            assert!(!read_physical(&[first, usize::MAX], offset, &mut result));
            assert!(!read_physical(&[first], offset, &mut result));
            assert!(!read_physical(&pages, usize::MAX, &mut result));
        }
        assert_eq!(result, [0x5a; 13]);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter and driver"]
    fn xmem_physical_pages_copy_to_a_native_d3d12_buffer() {
        use std::mem::ManuallyDrop;
        use std::time::{Duration, Instant};
        use unvi_graphics::d3d12::buffers::{BufferMemory, NativeBuffer};
        use unvi_graphics::d3d12::commands::{ComputeCommands, execute_compute_lists};
        use unvi_graphics::d3d12::create_native_device11;
        use unvi_graphics::d3d12::fence::NativeFence;
        use unvi_graphics::d3d12::queue::{XboxQueueDesc, create_native_queue_x};

        let pages = [allocate_pages(1)[0], allocate_pages(1)[0]];
        let offset = PAGE - 4;
        let source = b"XMem to D3D12";
        assert!(write_physical(&pages, offset, source));

        let mut device = std::ptr::null_mut();
        let mut queue = std::ptr::null_mut();
        // SAFETY: outputs are writable and the test keeps the native device live.
        let (upload, buffer, readback, fence) = unsafe {
            assert!(create_native_device11(std::ptr::null_mut(), &mut device) >= 0);
            let desc = XboxQueueDesc {
                kind: 2,
                flags: 0,
                engine_or_pipe: 1,
                queue: 0,
            };
            assert!(create_native_queue_x(device, desc, &mut queue) >= 0);
            let upload =
                stage_physical_upload(device, &pages, offset, source.len()).expect("stage pages");
            let buffer = NativeBuffer::create(device, source.len(), BufferMemory::Default)
                .expect("create device buffer");
            let readback = NativeBuffer::create(device, source.len(), BufferMemory::Readback)
                .expect("create readback");
            let fence = NativeFence::create(device, 0, 0).expect("create fence");
            (upload, buffer, readback, fence)
        };
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);

        // Keep GPU objects live on failure until this test process exits.
        let resources = ManuallyDrop::new((upload, buffer, readback, fence));
        for (from, to, value) in [
            (resources.0.as_ptr(), resources.1.as_ptr(), 1),
            (resources.1.as_ptr(), resources.2.as_ptr(), 2),
        ] {
            // SAFETY: all buffers and queues belong to the same live Windows device.
            let list = unsafe {
                let mut list = ComputeCommands::create(device).expect("create copy list");
                list.copy_buffer_region(to, 0, from, 0, source.len() as u64);
                ManuallyDrop::new(list.close().expect("close copy list"))
            };
            // SAFETY: the closed list and all resources remain live through fence completion.
            unsafe {
                execute_compute_lists(queue, &[&list]).expect("submit copy");
                assert_eq!(resources.3.signal_on(queue, value), 0);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while resources.3.completed_value() < value && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(resources.3.completed_value(), value);
            drop(ManuallyDrop::into_inner(list));
        }
        let resources = ManuallyDrop::into_inner(resources);
        let mut copied = [0; 13];
        // SAFETY: the second submission completed before CPU access to the readback buffer.
        unsafe { resources.2.readback(0, &mut copied) }.expect("read GPU data");
        assert_eq!(&copied, source);
        drop(resources);
        for interface in [queue, device] {
            // SAFETY: the test owns one reference to each native interface.
            unsafe {
                let vtable = interface.cast::<*const *const c_void>().read();
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtable.add(2));
                release(interface);
            }
        }
    }

    #[test]
    fn freeing_linear_title_memory_waits_for_an_in_flight_writer() {
        let address = XMemAllocDefault(PAGE, ALLOC_32BIT);
        assert!(!address.is_null());
        let held = title_virtual_write(address as usize, PAGE).unwrap();
        let worker_address = address as usize;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let worker_barrier = barrier.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            XMemFreeDefault(worker_address as *mut c_void, ALLOC_32BIT);
            sent.send(()).unwrap();
        });
        barrier.wait();
        assert!(
            received
                .recv_timeout(std::time::Duration::from_millis(25))
                .is_err()
        );
        drop(held);
        received
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn freeing_page_numbers_does_not_invalidate_a_live_mapped_view() {
        let pages = allocate_pages(1);
        let base = reserve_pages(1);
        assert!(!base.is_null());
        assert_eq!(XMemMapPhysicalPages(base, 1, pages.as_ptr()), base);
        // SAFETY: the page is mapped read/write.
        unsafe { base.cast::<u8>().write(0x6D) };
        assert_eq!(XMemFreePhysicalPages(1, pages.as_ptr()), 1);
        // The view retains its section ownership until it is unmapped.
        assert_eq!(unsafe { base.cast::<u8>().read() }, 0x6D);
        assert_eq!(XMemMapPhysicalPages(base, 1, std::ptr::null()), base);
        release_reservation(base);
    }

    #[test]
    fn disjoint_physical_mapping_calls_are_serialized_safely() {
        let pages_a = allocate_pages(1);
        let pages_b = allocate_pages(1);
        let address_a = reserve_pages(1) as usize;
        let address_b = reserve_pages(1) as usize;
        assert_ne!(address_a, 0);
        assert_ne!(address_b, 0);

        let worker_a = std::thread::spawn(move || {
            let address = address_a as *mut c_void;
            assert_eq!(XMemMapPhysicalPages(address, 1, &pages_a[0]), address);
            // SAFETY: this worker owns the mapped view for this test.
            unsafe { address.cast::<u8>().write(0xA1) };
            (address_a, pages_a)
        });
        let worker_b = std::thread::spawn(move || {
            let address = address_b as *mut c_void;
            assert_eq!(XMemMapPhysicalPages(address, 1, &pages_b[0]), address);
            // SAFETY: this worker owns the mapped view for this test.
            unsafe { address.cast::<u8>().write(0xB2) };
            (address_b, pages_b)
        });

        let (address_a, pages_a) = worker_a.join().unwrap();
        let (address_b, pages_b) = worker_b.join().unwrap();
        // SAFETY: both workers completed and the mapped views remain live.
        unsafe {
            assert_eq!((address_a as *const u8).read(), 0xA1);
            assert_eq!((address_b as *const u8).read(), 0xB2);
        }
        let (address_a, address_b) = (address_a as *mut c_void, address_b as *mut c_void);
        assert_eq!(
            XMemMapPhysicalPages(address_a, 1, std::ptr::null()),
            address_a
        );
        assert_eq!(
            XMemMapPhysicalPages(address_b, 1, std::ptr::null()),
            address_b
        );
        release_reservation(address_a);
        release_reservation(address_b);
        assert_eq!(XMemFreePhysicalPages(1, pages_a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, pages_b.as_ptr()), 1);
    }

    #[test]
    fn scatter_mapping_preserves_requested_page_order_and_unmaps() {
        let pages = allocate_pages(2);
        let source = reserve_pages(2);
        let base = reserve_pages(2);
        assert!(!source.is_null() && !base.is_null());
        assert_eq!(XMemMapPhysicalPages(source, 2, pages.as_ptr()), source);
        // SAFETY: both source pages are mapped read/write.
        unsafe {
            source.cast::<u8>().write(0x31);
            source.cast::<u8>().add(PAGE).write(0x42);
        }
        let addresses = [base, base.wrapping_byte_add(PAGE)];
        let order = [pages[1], pages[0]];
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, order.as_ptr()),
            1
        );

        // SAFETY: both scatter destinations are mapped read/write aliases.
        unsafe {
            assert_eq!(addresses[0].cast::<u8>().read(), 0x42);
            assert_eq!(addresses[1].cast::<u8>().read(), 0x31);
        }
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, std::ptr::null()),
            1
        );
        assert_eq!(XMemMapPhysicalPages(source, 2, std::ptr::null()), source);
        release_reservation(base);
        release_reservation(source);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    fn candidate_tools_memory_probe_uses_an_empty_supported_partition() {
        let mut stats = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_000A, &mut stats), 1);
        assert_eq!(stats.tools_limit, 0);
        assert_eq!(stats.tools_used, 0);
        assert_eq!(
            XMemTransferMemory(1, stats.tools_limit - stats.tools_used),
            1
        );
    }

    #[test]
    fn title_to_system_transfer_updates_the_reported_budget_in_two_mib_pages() {
        let mut before = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut before), 1);
        assert_eq!(XMemTransferMemory(0, 1), 1);
        let mut after = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut after), 1);
        assert_eq!(before.title_limit - after.title_limit, 2 * MIB);
    }
}
