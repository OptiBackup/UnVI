//! Native copies for the descriptor tables the title assembles in its own memory.
//!
//! The title copier 0x4d9efc0 copies 32-byte descriptors with CPU stores into
//! title-owned shader-visible storage. Windows descriptors are opaque, so the
//! same copies are repeated with `CopyDescriptorsSimple` into the native heap.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};

use super::native_shaders::{allocate_thunk, read_capture};
use super::native_sync::call_bytes;

const TABLE_COPY: &str = "48 89 F1 4C 89 E2 4D 89 ? E8 ? ? ? ? 4C 03";
const CALL_OFFSET: usize = 9;
const COPIER: usize = 0x4d9efc0;
const CB_PRODUCER_CALL: usize = 0x4d9f1da;
const CB_PRODUCER: usize = 0x4d9f500;
/// Copier body prologue: counts at +0xb, entries at +0x18, context bias 0x12780.
const COPIER_BODY: usize = 0x4d9efe0;
const COPIER_BODY_BYTES: [u8; 24] = [
    0x80, 0x7A, 0x0B, 0x00, 0x4C, 0x89, 0xC6, 0x48, 0x89, 0xD7, 0x48, 0x89, 0xCB, 0x4C, 0x8D, 0xB1,
    0x80, 0xD8, 0xFE, 0xFF, 0x4C, 0x8D, 0x62, 0x18,
];
/// Null descriptors used for unbound slots of each table section.
const DEFAULT_SRV: usize = 0x75e7540;
const DEFAULT_UAV: usize = 0x75e7570;
const DEFAULT_CBV: usize = 0x75e7598;
static HOST: AtomicUsize = AtomicUsize::new(0);

struct Constant {
    context: usize,
    index: usize,
    owner: usize,
    source: u64,
    bytes: Vec<u8>,
}

thread_local! {
    static CONSTANTS: RefCell<Option<Vec<Constant>>> = const { RefCell::new(None) };
}

fn word(address: usize) -> Option<usize> {
    let mut bytes = [0; 8];
    read_capture(address, &mut bytes).then(|| usize::from_le_bytes(bytes))
}

fn byte(address: usize) -> Option<u8> {
    let mut value = [0; 1];
    read_capture(address, &mut value).then_some(value[0])
}

fn entry(address: usize) -> Option<u32> {
    let mut bytes = [0; 4];
    read_capture(address, &mut bytes).then(|| u32::from_le_bytes(bytes))
}

fn constant_owner(context: usize, index: usize) -> Option<usize> {
    context
        .checked_add(0x7440)?
        .checked_add(index.checked_mul(64)?)
}

fn valid_constant_size(size: usize) -> bool {
    (16..=65536).contains(&size) && size.is_multiple_of(16)
}

fn published_constant(
    host: usize,
    context: usize,
    index: usize,
    owner: usize,
    source: u64,
) -> Option<Constant> {
    if constant_owner(context, index) != Some(owner)
        || entry(owner + 0xc)? & 0xfff != 0x10
        || word(owner + 0x20)? != 0
        || source == 0
        || word(owner + 0x38)? as u64 != source
    {
        return None;
    }
    let size = (entry(owner + 8)? as usize).checked_mul(16)?;
    if !valid_constant_size(size) {
        return None;
    }
    // 0x6b10 publishes the allocation at context+0xdb40[index].
    let cpu = word(
        context
            .checked_add(0xdb40)?
            .checked_add(index.checked_mul(8)?)?,
    )?;
    let base = word(host + 0x75df1b8)?;
    if cpu == 0 || cpu.wrapping_sub(base) as u32 != entry(owner + 0x14)? {
        return None;
    }
    let mut bytes = vec![0; size];
    if !read_capture(cpu, &mut bytes) {
        return None;
    }
    Some(Constant {
        context,
        index,
        owner,
        source,
        bytes,
    })
}

unsafe extern "system" fn capture_constant(
    context: *mut c_void,
    index: usize,
    input: *const u8,
    size: usize,
) -> usize {
    let host = HOST.load(Ordering::Acquire);
    let original: unsafe extern "system" fn(*mut c_void, usize, *const u8, usize) -> usize =
        unsafe { std::mem::transmute(host + CB_PRODUCER) };
    let original_bytes = if valid_constant_size(size) {
        let mut bytes = vec![0; size];
        read_capture(input as usize, &mut bytes).then_some(bytes)
    } else {
        None
    };
    let owner = unsafe { original(context, index, input, size) };
    if !valid_constant_size(size) || constant_owner(context as usize, index) != Some(owner) {
        record(
            Severity::Warning,
            "native-table-cbv",
            format!(
                "producer ABI mismatch context={context:p} index={index} owner={owner:#x} size={size} expected={:x?}",
                constant_owner(context as usize, index)
            ),
        );
        return owner;
    }
    let capture = || -> Option<Constant> {
        if entry(owner + 8)? as usize * 16 != size {
            return None;
        }
        let cpu = word(context as usize + 0xdb40 + index * 8)?;
        let base = word(host + 0x75df1b8)?;
        if cpu == 0 || cpu.wrapping_sub(base) as u32 != entry(owner + 0x14)? {
            return None;
        }
        let source = word(owner + 0x38)? as u64;
        let mut bytes = vec![0; size];
        if source == 0 || !read_capture(cpu, &mut bytes) || original_bytes.as_ref() != Some(&bytes)
        {
            return None;
        }
        record(
            Severity::Info,
            "native-table-cbv",
            format!(
                "producer owner={owner:#x} index={index} cpu={cpu:#x} source={source:#x} bytes={size} fnv={:016x}",
                unvi_shaders::fingerprint(&bytes).fnv1a64
            ),
        );
        Some(Constant {
            context: context as usize,
            index,
            owner,
            source,
            bytes,
        })
    };
    if let Some(captured) = capture() {
        CONSTANTS.with(|scope| {
            if let Some(values) = scope.borrow_mut().as_mut() {
                values.push(captured);
            }
        });
    } else {
        record(
            Severity::Warning,
            "native-table-cbv",
            format!(
                "producer mismatch context={context:p} index={index} owner={owner:#x} size={size} input={input:p} owner_size={:?} cpu={:x?} base={:x?} offset={:x?}",
                entry(owner + 8),
                word(context as usize + 0xdb40 + index * 8),
                word(host + 0x75df1b8),
                entry(owner + 0x14)
            ),
        );
    }
    owner
}

/// Offset of an entry's descriptor inside the table, as the copier computes it.
fn table_offset(entry: u32) -> u32 {
    (entry >> 11) & 0x7fe0
}

/// Null-descriptor slot for an unbound SRV/UAV entry (`bextr 12,2`; negative word selects 4).
fn default_slot(entry: u32) -> usize {
    if (entry as u16 as i16) < 0 {
        4
    } else {
        ((entry >> 12) & 3) as usize
    }
}

/// The (table offset, native source handle) pairs the copier just stored.
fn table_copies(
    host: usize,
    context: usize,
    desc: usize,
    captured: &mut Vec<Constant>,
) -> Option<(Vec<(u32, u64, bool)>, Vec<(u32, usize)>)> {
    let sections = [
        (byte(desc + 0xb)?, 0x40, 0x18, Some(DEFAULT_SRV)),
        (byte(desc + 0xd)?, 0x39c0, 0x18, Some(DEFAULT_UAV)),
        (byte(desc + 0xf)?, 0x5540, 0x38, None),
    ];
    let mut copies = Vec::new();
    let mut constants = Vec::new();
    static COMPOSITION_REPORTS: AtomicUsize = AtomicUsize::new(0);
    let composition = std::env::var_os("UNVI_CAPTURE_COMPOSITION_SRV").is_some()
        && word(desc) == Some(0x2e0a5ae1acb637ad)
        && sections[0].0 == 2
        && sections[1].0 == 0
        && sections[2].0 == 1
        && COMPOSITION_REPORTS.fetch_add(1, Ordering::Relaxed) < 2;
    let mut cursor = desc + 0x18;
    for (count, objects, field, defaults) in sections {
        for _ in 0..count {
            let value = entry(cursor)?;
            cursor += 4;
            let object = word(context + objects + (value & 0x7ff) as usize * 8)?;
            let pointer = match (object, defaults) {
                (0, Some(table)) => host + table + default_slot(value) * 8,
                (0, None) => host + DEFAULT_CBV,
                (object, _) => object + field,
            };
            let source = word(pointer)? as u64;
            if composition {
                let mut bytes = [0u8; 64];
                let data = (object != 0 && read_capture(object, &mut bytes)).then_some(bytes);
                record(
                    Severity::Info,
                    "composition-table",
                    format!(
                        "entry={value:#x} offset={:#x} object={object:#x} source={source:#x} fields={data:02x?}",
                        table_offset(value)
                    ),
                );
            }
            // A constant produced during this copy gets its own native CBV; one produced
            // earlier already has a source descriptor created through the CBV shim.
            let mut produced = (defaults.is_none()
                && object != 0
                && constant_owner(context, (value & 0x7ff) as usize) == Some(object)
                && (1..=4096).contains(&entry(object + 8)?))
            .then(|| {
                captured.iter().position(|constant| {
                    constant.context == context
                        && constant.index == (value & 0x7ff) as usize
                        && constant.owner == object
                        && constant.source == source
                })
            })
            .flatten();
            if produced.is_none() && defaults.is_none() && object != 0 {
                if let Some(constant) =
                    published_constant(host, context, (value & 0x7ff) as usize, object, source)
                {
                    static REPORTS: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    if REPORTS.fetch_add(1, Ordering::Relaxed) < 32 {
                        record(
                            Severity::Info,
                            "native-table-cbv",
                            format!(
                                "published owner={object:#x} source={source:#x} bytes={} fnv={:016x}",
                                constant.bytes.len(),
                                unvi_shaders::fingerprint(&constant.bytes).fnv1a64
                            ),
                        );
                    }
                    produced = Some(captured.len());
                    captured.push(constant);
                }
            }
            if let Some(index) = produced {
                if std::env::var_os("UNVI_CAPTURE_COMPOSITION_SRV").is_some()
                    && word(desc) == Some(0xe19be3337416afc1)
                    && captured[index].bytes.len() == 96
                {
                    static SEEN: std::sync::Mutex<std::collections::BTreeSet<u64>> =
                        std::sync::Mutex::new(std::collections::BTreeSet::new());
                    let hash = unvi_shaders::fingerprint(&captured[index].bytes).fnv1a64;
                    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                    if seen.len() < 16 && seen.insert(hash) {
                        record(
                            Severity::Info,
                            "composition-color",
                            format!("fnv={hash:016x} bytes={:02x?}", captured[index].bytes),
                        );
                    }
                }
                if composition && captured[index].bytes.len() == 480 {
                    record(
                        Severity::Info,
                        "composition-table",
                        format!(
                            "CBV transform bytes352..416={:02x?}",
                            &captured[index].bytes[352..416]
                        ),
                    );
                }
                constants.push((table_offset(value), index));
            } else {
                copies.push((table_offset(value), source, defaults.is_none()));
            }
        }
    }
    Some((copies, constants))
}

unsafe extern "system" fn copy_table(context: *mut c_void, desc: *const c_void, table: u64) {
    let host = HOST.load(Ordering::Acquire);
    let original: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host + COPIER) };
    let previous = CONSTANTS.with(|scope| scope.replace(Some(Vec::new())));
    let list = word(context as usize + 0x127c8).unwrap_or(0) as *mut c_void;
    let layout = desc as usize;
    let composition = super::native_vertex_upload::active_for(list)
        && word(layout) == Some(0x2e0a5ae1acb637ad)
        && byte(layout + 0xb) == Some(2)
        && byte(layout + 0xd) == Some(0)
        && byte(layout + 0xf) == Some(1)
        && entry(layout + 0x18).is_some_and(|e| e & 0x7fffff == 0x811a);
    let raw = if composition {
        unvi_graphics::d3d12::capture_composition_raw(|| unsafe { original(context, desc, table) })
    } else {
        unsafe { original(context, desc, table) };
        Vec::new()
    };
    let mut captured = CONSTANTS
        .with(|scope| scope.replace(previous))
        .unwrap_or_default();
    let Some((mut copies, constants)) =
        table_copies(host, context as usize, desc as usize, &mut captured)
    else {
        record(
            Severity::Error,
            "native-descriptor-tables",
            format!("unreadable table layout context={context:p} desc={desc:p}"),
        );
        unvi_diagnostics::abort();
    };
    let device = unvi_graphics::d3d12::native_sync::title_device();
    if composition {
        let matches = raw
            .iter()
            .filter(|view| copies.contains(&(0, view.source, false)));
        let mut matches = matches.peekable();
        if let Some(view) = matches.next().filter(|_| matches.peek().is_none()) {
            match unsafe {
                unvi_graphics::d3d12::create_table_composition_raw(device, list, table, view)
            } {
                Ok(()) => copies.retain(|copy| *copy != (0, view.source, false)),
                Err(hr) => record(
                    Severity::Warning,
                    "composition-raw-upload",
                    format!("snapshot rejected: {hr:#x}"),
                ),
            }
        }
    }
    for (offset, index) in constants {
        let list = word(context as usize + 0x127c8).unwrap_or(0) as *mut c_void;
        if let Err(hr) = unsafe {
            unvi_graphics::d3d12::create_table_constant(
                device,
                list,
                table,
                offset,
                &captured[index].bytes,
            )
        } {
            // shortcut: the slot keeps its previous view for this table, so one draw may read
            // stale constants; upgrade once every producing list's heap binding is resolved.
            static FAILED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if FAILED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                record(
                    Severity::Error,
                    "native-table-cbv",
                    format!(
                        "table constant failed: {hr:#010x} list={list:p} table={table:#x} offset={offset:#x}"
                    ),
                );
            }
        }
    }
    if let Err(title) =
        unsafe { unvi_graphics::d3d12::copy_into_title_table(device, table, &copies) }
    {
        record(
            Severity::Error,
            "native-descriptor-tables",
            format!(
                "descriptor {title:#x} outside title heaps table={table:#x} copies={copies:x?}"
            ),
        );
        unvi_diagnostics::abort();
    }
}

/// # Safety
/// The known title image is mapped and no title thread is running.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let base = host as usize;
    let mut body = [0; COPIER_BODY_BYTES.len()];
    if !read_capture(base + COPIER_BODY, &mut body) || body != COPIER_BODY_BYTES {
        record(
            Severity::Warning,
            "native-descriptor-tables",
            "descriptor copier did not match",
        );
        return Vec::new();
    }
    let pattern = Pattern::parse(TABLE_COPY).expect("built-in table copy pattern");
    let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
        return Vec::new();
    };
    let mut prepared = Vec::new();
    for start in matches {
        let call = start + CALL_OFFSET;
        if unsafe { rip_relative_target(call, 1, 5) } != base + COPIER {
            continue;
        }
        let thunk = unsafe { allocate_thunk(call, copy_table as *const () as usize) };
        let Some(bytes) = thunk.and_then(|thunk| call_bytes(call, thunk, 5)) else {
            return Vec::new();
        };
        prepared.push((call, bytes));
    }
    if prepared.len() != 2 {
        record(
            Severity::Warning,
            "native-descriptor-tables",
            format!("expected 2 table copies, got {}", prepared.len()),
        );
        return Vec::new();
    }
    let call = base + CB_PRODUCER_CALL;
    let mut signature = [0; 10];
    if !read_capture(call - 3, &mut signature)
        || signature != [0xc5, 0xf8, 0x77, 0xe8, 0x21, 0x03, 0, 0, 0x4a, 0x89]
    {
        return Vec::new();
    }
    let thunk = unsafe { allocate_thunk(call, capture_constant as *const () as usize) };
    let Some(bytes) = thunk.and_then(|thunk| call_bytes(call, thunk, 5)) else {
        return Vec::new();
    };
    prepared.push((call, bytes));
    HOST.store(base, Ordering::Release);
    let mut patches = Vec::new();
    for (call, bytes) in prepared {
        match unsafe { write_bytes(call, &bytes) } {
            Ok(patch) => patches.push(patch),
            Err(error) => {
                record(
                    Severity::Error,
                    "native-descriptor-tables",
                    format!("table copy hook: {error}"),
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
    record(
        Severity::Info,
        "native-descriptor-tables",
        "native descriptor table copies installed",
    );
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn producer_sizes_respect_native_cbv_limit_and_title_units() {
        for size in [16, 96, 128, 160, 480, 1536, 2704, 65536] {
            assert!(valid_constant_size(size));
        }
        for size in [0, 15, 17, 65537, usize::MAX] {
            assert!(!valid_constant_size(size));
        }
    }

    #[test]
    fn cached_constant_requires_the_published_cpu_allocation() {
        let index = 15;
        let mut context = vec![0u8; 0xdc00];
        let ctx = context.as_mut_ptr() as usize;
        let owner = constant_owner(ctx, index).unwrap();
        let offset = owner - ctx;
        let bytes = [0xabu8; 96];
        let cpu = bytes.as_ptr() as usize;
        let base = cpu - 0x120;
        let host = (&base as *const usize as usize) - 0x75df1b8;
        context[offset + 8..offset + 12].copy_from_slice(&6u32.to_le_bytes());
        context[offset + 0xc..offset + 0x10].copy_from_slice(&0x10u32.to_le_bytes());
        context[offset + 0x14..offset + 0x18].copy_from_slice(&0x120u32.to_le_bytes());
        context[offset + 0x38..offset + 0x40].copy_from_slice(&0x1234u64.to_le_bytes());
        let publication = 0xdb40 + index * 8;
        context[publication..publication + 8].copy_from_slice(&cpu.to_le_bytes());
        assert_eq!(
            published_constant(host, ctx, index, owner, 0x1234)
                .unwrap()
                .bytes,
            bytes
        );
        assert!(published_constant(host, ctx, index, owner, 0x1235).is_none());
        context[offset + 0x14] = 0;
        assert!(published_constant(host, ctx, index, owner, 0x1234).is_none());
    }

    #[test]
    fn entry_decoding_matches_copier() {
        assert_eq!(TABLE_COPY.split_whitespace().nth(CALL_OFFSET), Some("E8"));
        // Descriptor 3 of the table: bits 16.. hold the 32-byte slot.
        assert_eq!(table_offset(3 << 16), 0x60);
        assert_eq!(table_offset(0xffff_ffff), 0x7fe0 & (0xffff_ffff >> 11));
        assert_eq!(default_slot(0x2000), 2);
        assert_eq!(default_slot(0x8000), 4);
        assert_eq!(constant_owner(0xd041d4300, 15), Some(0xd041dbb00));
    }
}
