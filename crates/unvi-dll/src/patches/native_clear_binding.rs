//! Bind the verified title clear producer to its native raw root SRV.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_graphics::d3d12::{native_clear_data, native_sync};
use unvi_hooks::patch::{Patch, make_call};

use super::native_shaders::{allocate_thunk, read_capture};

const DRAW_CALL: usize = 0x122a6c;
const DRAW_TARGET: usize = 0x517acc0;
const ROOT_CALL: usize = 0x33468;
const ROOT_TARGET: usize = 0x32130;
const SRV_DIRTY: u64 = 1 << 36;
static HOST: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct Clear {
    context: usize,
    cpu: usize,
    address: u64,
    bytes: [u8; native_clear_data::CLEAR_BYTES],
}

thread_local! {
    static CLEAR: Cell<Option<Clear>> = const { Cell::new(None) };
}

fn read<const N: usize>(address: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    read_capture(address, &mut bytes).then_some(bytes)
}

fn word(base: usize, offset: usize) -> Option<usize> {
    Some(usize::from_le_bytes(read(base.checked_add(offset)?)?))
}

fn title_address(
    cpu: usize,
    base: u32,
    gpu: u64,
    range: u64,
    size: u64,
    mapped: u64,
) -> Option<u64> {
    // The constructor computes a 32-bit offset before the setter's range conversion.
    let address = gpu.checked_add(u64::from((cpu as u32).wrapping_sub(base)))?;
    if address >= range && address < range.checked_add(size)? {
        mapped.checked_add(address - range)
    } else {
        Some(address)
    }
}

fn capture(context: usize, host: usize) -> Option<Clear> {
    let cpu = word(context, 0x47a00)?;
    let address = word(context, 0xda40)? as u64;
    if cpu == 0 || cpu % 16 != 0 || word(context, 0xda60)? != native_clear_data::CLEAR_BYTES {
        return None;
    }
    let converted = title_address(
        cpu,
        u32::from_le_bytes(read(host.checked_add(0x75df1b8)?)?),
        word(host, 0x75df138)? as u64,
        word(host, 0x9e1dac0)? as u64,
        word(host, 0x9e1dac8)? as u64,
        word(host, 0x9e1dad0)? as u64,
    )?;
    if address == 0 || address != converted {
        return None;
    }
    let bytes = read(cpu)?;
    native_clear_data::valid_payload(&bytes).then_some(Clear {
        context,
        cpu,
        address,
        bytes,
    })
}

fn trace_tables(ctx: usize, dirty: u64) {
    if std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_none() {
        return;
    }
    let Some(owner) = word(ctx, 0x12328) else {
        return;
    };
    let Some(slots) = owner.checked_add(0x50).and_then(read::<4>) else {
        return;
    };
    for (group, root) in slots.into_iter().enumerate() {
        if root == 0xff {
            continue;
        }
        let Some(desc) = word(owner, 0x30 + group * 8) else {
            continue;
        };
        let Some(header) = read::<28>(desc) else {
            continue;
        };
        let counts = [header[0xb], header[0xd], header[0xf]];
        if counts == [0, 0, 1] {
            let entry = u32::from_le_bytes(header[0x18..0x1c].try_into().unwrap());
            // The +0xf loop reads the constant-buffer owner and its descriptor at +0x38.
            let object = word(ctx, 0x5540 + (entry as usize & 0x7ff) * 8);
            let source = object.and_then(|p| word(p, 0x38));
            record(
                Severity::Info,
                "native-table-contract",
                format!(
                    "context={ctx:#x} owner={owner:#x} root_object={:x?} group={group} root_index={root} dirty={dirty:#x} desc={desc:#x} header={header:02x?} entry={entry:#x} source_object={object:x?} source_descriptor={source:x?} cached_title={:x?}",
                    word(owner, 0x80),
                    word(ctx, 0x32160 + group * 8)
                ),
            );
        } else {
            record(
                Severity::Info,
                "native-table-contract",
                format!(
                    "context={ctx:#x} group={group} root={root} counts={counts:?} header={header:02x?} dirty={dirty:#x}"
                ),
            );
        }
    }
}

unsafe extern "system" fn draw_clear(context: *mut c_void, count: u32, start: u32) {
    let host = HOST.load(Ordering::Acquire);
    let original: unsafe extern "system" fn(*mut c_void, u32, u32) =
        unsafe { std::mem::transmute(host + DRAW_TARGET) };
    let clear = if count == 3 && start == 0 {
        capture(context as usize, host)
    } else {
        None
    };
    record(
        Severity::Info,
        "native-clear-data",
        format!(
            "title clear capture context={context:p} count={count} start={start} cpu={:x?} title_va={:x?}",
            clear.map(|c| c.cpu),
            clear.map(|c| c.address)
        ),
    );
    let previous = CLEAR.with(|scope| scope.replace(clear));
    unsafe { original(context, count, start) };
    CLEAR.with(|scope| scope.set(previous));
}

unsafe extern "system" fn bind_clear_root(context: *mut c_void, dirty: u64) {
    let host = HOST.load(Ordering::Acquire);
    let original: unsafe extern "system" fn(*mut c_void, u64) =
        unsafe { std::mem::transmute(host + ROOT_TARGET) };
    let ctx = context as usize;
    let matching = CLEAR.with(|scope| scope.get()).filter(|clear| {
        clear.context == ctx
            && dirty & SRV_DIRTY != 0
            && word(ctx, 0xda40) == Some(clear.address as usize)
            && word(ctx, 0xda60) == Some(native_clear_data::CLEAR_BYTES)
            && word(ctx, 0x47a00) == Some(clear.cpu)
    });
    if let Some(clear) = matching {
        let owner = word(ctx, 0x12328).unwrap_or(0);
        let slots = owner.checked_add(0x58).and_then(read::<2>);
        let root = word(owner, 0x80).unwrap_or(0);
        let list = word(ctx, 0x127c8).unwrap_or(0);
        if slots == Some([0, 1]) && list != 0 && native_clear_data::recognized_root(root) {
            // Only this one proven binding is replaced; all other dirty groups retain their original path.
            unsafe { original(context, dirty & !SRV_DIRTY) };
            match unsafe {
                native_clear_data::bind(
                    native_sync::title_device(),
                    list as *mut c_void,
                    root,
                    &clear.bytes,
                )
            } {
                Ok(_) => return,
                Err(hr) => {
                    record(
                        Severity::Error,
                        "native-clear-data",
                        format!("clear root bind failed {hr:#010x}"),
                    );
                    unvi_diagnostics::abort();
                }
            }
        }
        record(
            Severity::Warning,
            "native-clear-data",
            format!("unrecognized clear root={root:#x} slots={slots:?} list={list:#x}"),
        );
    }
    trace_tables(ctx, dirty);
    unsafe { original(context, dirty) };
}

/// # Safety
/// The known title image is mapped and no title thread is running.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let base = host as usize;
    let draw = base + DRAW_CALL;
    let root = base + ROOT_CALL;
    if read::<10>(draw - 3) != Some([0xc5, 0xf8, 0x77, 0xe8, 0x4f, 0x82, 0x05, 0x05, 0x48, 0x8b])
        || read::<12>(root - 6)
            != Some([
                0x48, 0x89, 0xf9, 0x48, 0x89, 0xf2, 0xe8, 0xc3, 0xec, 0xff, 0xff, 0x90,
            ])
        || read::<14>(base + DRAW_TARGET)
            != Some([
                0x45, 0x89, 0xc1, 0x41, 0xb8, 1, 0, 0, 0, 0xe9, 0xa2, 0x4d, 0xf4, 0xfa,
            ])
    {
        record(
            Severity::Warning,
            "native-clear-data",
            "clear callsites did not match",
        );
        return Vec::new();
    }
    let Some(draw_thunk) = (unsafe { allocate_thunk(draw, draw_clear as *const () as usize) })
    else {
        return Vec::new();
    };
    let Some(root_thunk) = (unsafe { allocate_thunk(root, bind_clear_root as *const () as usize) })
    else {
        return Vec::new();
    };
    HOST.store(base, Ordering::Release);
    let Ok(first) = (unsafe { make_call(draw, draw_thunk) }) else {
        return Vec::new();
    };
    match unsafe { make_call(root, root_thunk) } {
        Ok(second) => {
            record(
                Severity::Info,
                "native-clear-data",
                "verified clear producer and root binding hooks installed",
            );
            vec![first, second]
        }
        Err(error) => {
            if unsafe { first.restore() }.is_err() {
                unvi_diagnostics::abort();
            }
            record(
                Severity::Error,
                "native-clear-data",
                format!("root hook failed: {error}"),
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_conversion_preserves_title_offset_and_range() {
        assert_eq!(
            title_address(0x1100, 0x1000, 0x3000, 0x3000, 0x200, 0x5000),
            Some(0x5100)
        );
        assert_eq!(
            title_address(0x1200, 0x1000, 0x3000, 0x3000, 0x200, 0x5000),
            Some(0x3200)
        );
        assert_eq!(
            title_address(0x100, 0x200, 0x1000, 0, 0, 0),
            Some(0x100000f00)
        );
    }
}
