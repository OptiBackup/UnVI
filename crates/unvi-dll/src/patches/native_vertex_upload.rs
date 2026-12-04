//! Snapshot the original three vertices of the two observed transient draws.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_graphics::d3d12::{native_clear_data, native_sync};
use unvi_hooks::patch::{Patch, make_call};

use super::native_shaders::{allocate_thunk, read_capture};

const DRAW_TARGET: usize = 0x2aacf0;
const DRAW_CALLS: [(usize, [u8; 15]); 2] = [
    (
        0x124a75,
        [
            0xc5, 0xf8, 0x13, 0x72, 0x40, 0xe8, 0x76, 0x62, 0x18, 0, 0x48, 0x8d, 0x4c, 0x24, 0x50,
        ],
    ),
    (
        0x1263eb,
        [
            0xc5, 0xf8, 0x13, 0x4a, 0x40, 0xe8, 0x00, 0x49, 0x18, 0, 0x8b, 0x05, 0x36, 0x27, 0xce,
        ],
    ),
];
static HOST: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct Vertices {
    list: usize,
    address: u64,
    bytes: [u8; 72],
}

thread_local! {
    static SCOPE: Cell<Option<Option<Vertices>>> = const { Cell::new(None) };
}

fn read<const N: usize>(base: usize, offset: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    read_capture(base.checked_add(offset)?, &mut bytes).then_some(bytes)
}

fn word(base: usize, offset: usize) -> Option<usize> {
    Some(usize::from_le_bytes(read(base, offset)?))
}

fn dword(base: usize, offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(read(base, offset)?))
}

fn original_address(cpu: usize, base: u32, gpu: u64) -> Option<u64> {
    gpu.checked_add(u64::from((cpu as u32).wrapping_sub(base)))
}

fn capture(ctx: usize, host: usize) -> Option<Vertices> {
    let index = dword(ctx, 0x12190)? as usize;
    // The three adjacent original arrays each contain twelve DWORDs.
    if index >= 12
        || dword(host, 0x9ab3b80 + index * 4)? != 1
        || dword(host, 0x9ab3be0 + index * 4)? != 3
        || dword(host, 0x9ab3bb0 + index * 4)? != 0
        || dword(ctx, 0x126a0)? != 170
        || dword(ctx, 0x126d8)? != 24
        || dword(ctx, 0x126dc)? != 3
        || dword(ctx, 0x12530)? != 1
        || word(ctx, 0x12538)? != 24
        || word(ctx, 0x12420)? != ctx.checked_add(0x12698)?
    {
        return None;
    }
    let cpu = word(ctx, 0x126b0)?;
    let address = word(ctx, 0x126d0)? as u64;
    let list = word(ctx, 0x127c8)?;
    if cpu == 0
        || list == 0
        || address == 0
        || word(host, 0x9ab3c10 + index * 8)? != cpu.checked_add(72)?
        || original_address(cpu, dword(host, 0x75df1b8)?, word(host, 0x75df138)? as u64)? != address
    {
        return None;
    }
    let bytes = read(cpu, 0)?;
    if std::env::var_os("UNVI_CAPTURE_COMPOSITION_SRV").is_some() {
        static CAPTURED: std::sync::Mutex<std::collections::BTreeSet<u64>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let hash = unvi_shaders::fingerprint(&bytes).fnv1a64;
        let mut seen = CAPTURED.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() < 16 && seen.insert(hash) {
            record(
                Severity::Info,
                "composition-vertices",
                format!("fnv={hash:016x} bytes={bytes:02x?}"),
            );
        }
    }
    record(
        Severity::Info,
        "native-vertex-upload",
        format!(
            "verified producer context={ctx:#x} cpu={cpu:#x} title={address:#x} bytes=72 fnv={:016x}",
            unvi_shaders::fingerprint(&bytes).fnv1a64
        ),
    );
    Some(Vertices {
        list,
        address,
        bytes,
    })
}

unsafe extern "system" fn draw(context: *mut c_void) {
    let host = HOST.load(Ordering::Acquire);
    let original: unsafe extern "system" fn(*mut c_void) =
        unsafe { std::mem::transmute(host + DRAW_TARGET) };
    let captured = capture(context as usize, host);
    if captured.is_none() {
        record(
            Severity::Warning,
            "native-vertex-upload",
            "transient vertex producer contract did not match",
        );
    }
    let previous = SCOPE.with(|scope| scope.replace(Some(captured)));
    unsafe { original(context) };
    SCOPE.with(|scope| scope.set(previous));
}

/// Only the exact producer's view can use the immutable upload snapshot.
pub(super) fn active_for(list: *mut c_void) -> bool {
    SCOPE
        .with(Cell::get)
        .flatten()
        .is_some_and(|vertices| vertices.list == list as usize)
}

/// Only the exact producer's view can use the immutable upload snapshot.
pub(super) fn snapshot(
    list: *mut c_void,
    start: u32,
    count: u32,
    address: u64,
    size: u32,
    stride: u32,
) -> Result<Option<u64>, ()> {
    let Some(captured) = SCOPE.with(Cell::get) else {
        return Ok(None);
    };
    let captured = captured.ok_or(())?;
    if captured.list != list as usize
        || captured.address != address
        || start != 0
        || count != 1
        || size != 4080
        || stride != 24
    {
        return Err(());
    }
    let gpu = unsafe {
        native_clear_data::snapshot_vertices(native_sync::title_device(), list, &captured.bytes)
    }
    .map_err(|hr| {
        record(
            Severity::Error,
            "native-vertex-upload",
            format!("snapshot failed {hr:#010x}"),
        );
    })?;
    record(
        Severity::Info,
        "native-vertex-upload",
        format!(
            "bound immutable CPU-authored vertices title={address:#x} gpu={gpu:#x} written=72 view={size}"
        ),
    );
    Ok(Some(gpu))
}

/// # Safety
/// The title image is mapped and no title thread is executing.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let base = host as usize;
    if DRAW_CALLS
        .iter()
        .any(|(site, bytes)| read::<15>(base, site - 5) != Some(*bytes))
    {
        return Vec::new();
    }
    let mut prepared = Vec::new();
    for (offset, _) in DRAW_CALLS {
        let site = base + offset;
        let Some(thunk) = (unsafe { allocate_thunk(site, draw as *const () as usize) }) else {
            return Vec::new();
        };
        prepared.push((site, thunk));
    }
    HOST.store(base, Ordering::Release);
    let mut patches = Vec::new();
    for (site, thunk) in prepared {
        match unsafe { make_call(site, thunk) } {
            Ok(patch) => patches.push(patch),
            Err(error) => {
                record(
                    Severity::Error,
                    "native-vertex-upload",
                    format!("producer hook: {error}"),
                );
                for patch in patches.into_iter().rev() {
                    if unsafe { patch.restore() }.is_err() {
                        unvi_diagnostics::abort();
                    }
                }
                return Vec::new();
            }
        }
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_verified_calls_target_the_same_draw() {
        for (site, bytes) in DRAW_CALLS {
            assert_eq!(bytes[5], 0xe8);
            let displacement = i32::from_le_bytes(bytes[6..10].try_into().unwrap());
            assert_eq!(
                (site + 5).checked_add_signed(displacement as isize),
                Some(DRAW_TARGET)
            );
        }
    }
    #[test]
    fn title_address_uses_original_32_bit_offset() {
        assert_eq!(original_address(0x1100, 0x1000, 0x4000), Some(0x4100));
        assert_eq!(
            original_address(0x100000100, 0x200, 0x4000),
            Some(0x100003f00)
        );
    }
}
