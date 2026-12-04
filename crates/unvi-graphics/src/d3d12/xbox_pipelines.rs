//! Pipeline state streams handed to the title.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use unvi_diagnostics::{Severity, record};

use super::xbox_abi::DEVICE_VTABLE;

/// Windows `ID3D12Device2::CreatePipelineState`.
const SLOT_CREATE_PIPELINE_STATE: usize = 47;
const SLOT_GET_DEVICE_REMOVED_REASON: usize = 37;
const SLOT_CREATE_GRAPHICS_PIPELINE_STATE: usize = 10;
const SLOT_CREATE_ROOT_SIGNATURE: usize = 16;
/// Xbox `CreatePipelineState(stream, iid, out)`.
pub(super) const SLOT_CREATE_PIPELINE_STATE_X: usize = 86;

/// The console numbers amplification and mesh shaders 23 and 24; Windows
/// has view instancing at 23 and numbers them 24 and 25.
const XBOX_AMPLIFICATION_SHADER: u32 = 23;
const XBOX_MESH_SHADER: u32 = 24;

/// Windows `D3D12_PIPELINE_STATE_STREAM_DESC`, the layout the title uses too.
#[repr(C)]
pub(super) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

type CreatePipelineState = unsafe extern "system" fn(
    *mut c_void,
    *const StreamDesc,
    *const c_void,
    *mut *mut c_void,
) -> i32;
type GetDeviceRemovedReason = unsafe extern "system" fn(*mut c_void) -> i32;

type CreateGraphicsPipelineState =
    unsafe extern "system" fn(*mut c_void, *const c_void, *const c_void, *mut *mut c_void) -> i32;
type CreateRootSignature = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const c_void,
    usize,
    *const c_void,
    *mut *mut c_void,
) -> i32;

/// Keep a short record of the last native API entered if the driver crashes.
pub(super) unsafe extern "system" fn create_graphics_pipeline_state(
    this: *mut c_void,
    desc: *const c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    let sequence = LOGGED.fetch_add(1, Ordering::Relaxed);
    if sequence < 32 {
        record(
            Severity::Info,
            "d3d12",
            format!("CreateGraphicsPipelineState #{sequence} desc={desc:p} enter"),
        );
    }
    // SAFETY: the native device's slot 10 has this exact signature.
    let create: CreateGraphicsPipelineState = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_GRAPHICS_PIPELINE_STATE))
    };
    let hr = unsafe { create(this, desc, iid, out) };
    if sequence < 32 {
        record(
            Severity::Info,
            "d3d12",
            format!("CreateGraphicsPipelineState #{sequence} -> {hr:#010x}"),
        );
    }
    hr
}

pub(super) unsafe extern "system" fn create_root_signature(
    this: *mut c_void,
    node_mask: u32,
    blob: *const c_void,
    length: usize,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    let sequence = LOGGED.fetch_add(1, Ordering::Relaxed);
    if sequence < 32 {
        record(
            Severity::Info,
            "d3d12",
            format!("CreateRootSignature #{sequence} blob={blob:p} length={length} enter"),
        );
    }
    // SAFETY: the native device's slot 16 has this exact signature.
    let create: CreateRootSignature =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_ROOT_SIGNATURE)) };
    let hr = unsafe { create(this, node_mask, blob, length, iid, out) };
    if hr >= 0 && !blob.is_null() && !out.is_null() {
        let bytes = unsafe { std::slice::from_raw_parts(blob.cast::<u8>(), length) };
        remember_root_tables(unsafe { *out } as usize, bytes);
    }
    if hr >= 0 && length == 92 && !blob.is_null() && !out.is_null() {
        unsafe {
            super::native_clear_data::register_root(
                *out,
                std::slice::from_raw_parts(blob.cast(), length),
            )
        };
    }
    if hr >= 0
        && sequence < 64
        && !out.is_null()
        && !blob.is_null()
        && (32..=1024 * 1024).contains(&length)
        && std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some()
    {
        let root = unsafe { *out } as usize;
        let code = unsafe { std::slice::from_raw_parts(blob.cast::<u8>(), length) };
        let path = format!("unvi-root-{root:x}.bin");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            use std::io::Write;
            let _ = file.write_all(code);
        }
    }
    if sequence < 32 {
        record(
            Severity::Info,
            "d3d12",
            format!("CreateRootSignature #{sequence} -> {hr:#010x}"),
        );
    }
    hr
}

/// Table ranges of each live title root, by address; a reused address is overwritten.
static ROOT_TABLES: Mutex<BTreeMap<usize, String>> = Mutex::new(BTreeMap::new());

fn remember_root_tables(root: usize, blob: &[u8]) {
    let tables = unvi_shaders::root::tables(blob).map_or_else(
        || "unreadable".to_owned(),
        |tables| {
            let tables: Vec<String> = tables
                .iter()
                .map(|ranges| {
                    ranges
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .collect();
            tables.join(" | ")
        },
    );
    ROOT_TABLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(root, tables);
}

/// The registers of the root a validated stream names, by root parameter.
fn stream_root_tables(stream: &[u8]) -> String {
    let mut at = 0;
    while at < stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        let (_, size) = windows_subobject(kind).expect("stream was validated");
        if kind == 0 {
            let root = usize::from_le_bytes(stream[at + 8..at + 16].try_into().unwrap());
            let roots = ROOT_TABLES.lock().unwrap_or_else(|e| e.into_inner());
            let tables = roots.get(&root).map_or("unknown", String::as_str);
            return format!("{root:#x} {tables}");
        }
        at += size;
    }
    "none".to_owned()
}

/// The Windows type of a console subobject, and its size with the type
/// and padding; console-only types (25 on) are not
/// sized yet.
fn windows_subobject(kind: u32) -> Option<(u32, usize)> {
    let size = match kind {
        0 | 17 => 16,
        1..=6 | 12 | 19 | XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER => 24,
        7 | 15 => 40,
        8 => 336,
        10 => 48,
        11 => 56,
        21 => 64,
        22 => 32,
        9 | 13 | 14 | 16 | 18 | 20 => 8,
        _ => return None,
    };
    let kind = match kind {
        XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER => kind + 1,
        _ => kind,
    };
    Some((kind, size))
}

/// The Windows form of the title's stream, in 8-byte words, and its types.
/// An incomplete or unknown object must never reach the native driver.
fn windows_stream(stream: &[u8]) -> Result<(Vec<u64>, Vec<u32>), &'static str> {
    if stream.is_empty() || !stream.len().is_multiple_of(8) {
        return Err("invalid stream alignment");
    }
    let mut words = vec![0u64; stream.len().div_ceil(8)];
    let mut kinds = Vec::new();
    let mut at = 0;
    while at + 8 <= stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        if kinds.contains(&kind) {
            return Err("duplicate pipeline subobject");
        }
        kinds.push(kind);
        let Some((windows_kind, size)) = windows_subobject(kind) else {
            return Err("unknown pipeline subobject");
        };
        let end = at.checked_add(size).ok_or("pipeline object overflow")?;
        if end > stream.len() {
            return Err("truncated pipeline subobject");
        }
        // SAFETY: `words` holds `stream.len()` bytes, so `at..end` fits.
        let out = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>().add(at), end - at)
        };
        out.copy_from_slice(&stream[at..end]);
        out[..4].copy_from_slice(&windows_kind.to_le_bytes());
        at = end;
    }
    Ok((words, kinds))
}

/// Xbox DXIL containers carry `XDAT` instead of the host's LLVM bitcode at
/// the standard bitcode position. Forwarding one can remove the host device.
pub(super) fn has_xbox_shader_container(code: &[u8]) -> bool {
    if code.len() < 32 || &code[..4] != b"DXBC" {
        return false;
    }
    let total = u32::from_le_bytes(code[24..28].try_into().unwrap()) as usize;
    let parts = u32::from_le_bytes(code[28..32].try_into().unwrap()) as usize;
    if total != code.len() || parts > (code.len() - 32) / 4 {
        return false;
    }
    (0..parts).any(|part| {
        let at =
            u32::from_le_bytes(code[32 + part * 4..36 + part * 4].try_into().unwrap()) as usize;
        if at.checked_add(8).is_none_or(|end| end > code.len()) {
            return false;
        }
        let size = u32::from_le_bytes(code[at + 4..at + 8].try_into().unwrap()) as usize;
        if &code[at..at + 4] != b"DXIL"
            || size < 28
            || at.checked_add(8 + size).is_none_or(|end| end > code.len())
        {
            return false;
        }
        &code[at + 8 + 24..at + 8 + 28] == b"XDAT"
    })
}

/// Returns the stage of the first non-Windows Xbox shader in the stream.
fn incompatible_shader_stage(stream: &[u8]) -> Option<u32> {
    let mut at = 0;
    while at + 8 <= stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        let (_, size) = windows_subobject(kind)?;
        if at.checked_add(size).is_none_or(|end| end > stream.len()) {
            return None;
        }
        if (1..=6).contains(&kind) || matches!(kind, XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER) {
            let code = usize::from_le_bytes(stream[at + 8..at + 16].try_into().unwrap());
            let length = usize::from_le_bytes(stream[at + 16..at + 24].try_into().unwrap());
            if code != 0 && (32..=16 * 1024 * 1024).contains(&length) {
                // SAFETY: the title supplies a readable shader pointer and its byte count.
                let shader = unsafe { std::slice::from_raw_parts(code as *const u8, length) };
                if has_xbox_shader_container(shader) {
                    return Some(kind);
                }
            }
        }
        at += size;
    }
    None
}

/// Capture the shader bytecode the title puts in its first graphics stream.
/// This is opt-in because Xbox drivers can reject the container abruptly.
fn dump_first_stream_shaders(stream: &[u8]) {
    if std::env::var_os("UNVI_DUMP_FIRST_GRAPHICS").is_none() {
        return;
    }
    static DUMPED: AtomicU32 = AtomicU32::new(0);
    if DUMPED.fetch_add(1, Ordering::Relaxed) != 0 {
        return;
    }
    let mut at = 0;
    while at + 24 <= stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        let Some((_, size)) = windows_subobject(kind) else {
            break;
        };
        if at + size > stream.len() {
            break;
        }
        if (1..=6).contains(&kind) || matches!(kind, XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER) {
            let code = usize::from_le_bytes(stream[at + 8..at + 16].try_into().unwrap());
            let length = usize::from_le_bytes(stream[at + 16..at + 24].try_into().unwrap());
            if code != 0 && (4..=16 * 1024 * 1024).contains(&length) {
                // SAFETY: a shader subobject provides a valid code pointer and byte count.
                let bytes = unsafe { std::slice::from_raw_parts(code as *const u8, length) };
                let dumped =
                    std::fs::write(format!("unvi-first-graphics-stage-{kind}.dxbc"), bytes).is_ok();
                record(
                    Severity::Info,
                    "d3d12",
                    format!("graphics stage {kind}, size {length}, captured={dumped}"),
                );
            }
        }
        at += size;
    }
}

fn capture_native_pass(stream: &[u8]) {
    if !unvi_shaders::capture::enabled() {
        return;
    }
    let mut at = 0;
    while at < stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        let (_, size) = windows_subobject(kind).expect("stream was validated");
        if (1..=6).contains(&kind) || matches!(kind, XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER) {
            let code = usize::from_le_bytes(stream[at + 8..at + 16].try_into().unwrap());
            let length = usize::from_le_bytes(stream[at + 16..at + 24].try_into().unwrap());
            if code != 0 && (32..=16 * 1024 * 1024).contains(&length) {
                // SAFETY: the validated stream describes title-owned shader bytecode.
                let bytes = unsafe { std::slice::from_raw_parts(code as *const u8, length) };
                if let Err(error) = unvi_shaders::capture::shader(kind, bytes) {
                    record(
                        Severity::Warning,
                        "native-shaders",
                        format!("capture failed: {error}"),
                    );
                }
            }
        }
        at += size;
    }
}

/// `stage-length-fnv` of each shader in a validated stream, as capture files are named.
fn stage_keys(stream: &[u8]) -> String {
    let mut keys = Vec::new();
    let mut at = 0;
    while at < stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        let (_, size) = windows_subobject(kind).expect("stream was validated");
        if (1..=6).contains(&kind) || matches!(kind, XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER) {
            let code = usize::from_le_bytes(stream[at + 8..at + 16].try_into().unwrap());
            let length = usize::from_le_bytes(stream[at + 16..at + 24].try_into().unwrap());
            if code != 0 && (32..=16 * 1024 * 1024).contains(&length) {
                // SAFETY: the validated stream describes title-owned shader bytecode.
                let bytes = unsafe { std::slice::from_raw_parts(code as *const u8, length) };
                keys.push(format!(
                    "{kind}-{length}-{:016x}",
                    unvi_shaders::fingerprint(bytes).fnv1a64
                ));
            }
        }
        at += size;
    }
    keys.join(" ")
}

/// The caller has validated every subobject and holds the shader bytecode
/// alive. Replace only complete, recognized vertex/pixel pairs.
unsafe fn replace_native_pair(stream: &mut [u8]) -> bool {
    let mut stages = [None; 2];
    let mut at = 0;
    while at < stream.len() {
        let kind = u32::from_le_bytes(stream[at..at + 4].try_into().unwrap());
        let (_, size) = windows_subobject(kind).expect("stream was validated");
        if (1..=6).contains(&kind) || matches!(kind, XBOX_AMPLIFICATION_SHADER | XBOX_MESH_SHADER) {
            let address = usize::from_le_bytes(stream[at + 8..at + 16].try_into().unwrap());
            let length = usize::from_le_bytes(stream[at + 16..at + 24].try_into().unwrap());
            if matches!(kind, 1 | 2) && address != 0 && (32..=16 * 1024 * 1024).contains(&length) {
                stages[(kind - 1) as usize] = Some((at, address, length));
            } else if address != 0 || length != 0 {
                return false;
            }
        }
        at += size;
    }
    let [Some((vo, va, vl)), Some((po, pa, pl))] = stages else {
        return false;
    };
    let vs = unsafe { std::slice::from_raw_parts(va as *const u8, vl) };
    let ps = unsafe { std::slice::from_raw_parts(pa as *const u8, pl) };
    let Some((vs, ps)) = unvi_shaders::replacement(vs, ps) else {
        return false;
    };
    for (offset, code) in [(vo, vs), (po, ps)] {
        stream[offset + 8..offset + 16].copy_from_slice(&(code.as_ptr() as usize).to_le_bytes());
        stream[offset + 16..offset + 24].copy_from_slice(&code.len().to_le_bytes());
    }
    true
}

/// Xbox `CreatePipelineState`, created natively from the Windows form of
/// its stream.
pub(super) unsafe extern "system" fn create_pipeline_state_x(
    this: *mut c_void,
    desc: *const StreamDesc,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    // SAFETY: the title passes a stream description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return windows_sys::Win32::Foundation::E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return windows_sys::Win32::Foundation::E_INVALIDARG;
    }
    // SAFETY: the title passes `size` stream bytes.
    let stream = unsafe { std::slice::from_raw_parts(desc.stream, desc.size) };
    dump_first_stream_shaders(stream);
    let (mut words, kinds) = match windows_stream(stream) {
        Ok(stream) => stream,
        Err(reason) => {
            record(
                Severity::Warning,
                "d3d12",
                format!("Xbox pipeline stream rejected: {reason}"),
            );
            return windows_sys::Win32::Foundation::E_INVALIDARG;
        }
    };
    // The pair selector reads original type numbers. These passes have no
    // amplification/mesh stages, so validated Windows offsets are identical.
    let replaced = if kinds.iter().any(|kind| matches!(*kind, 23 | 24)) {
        false
    } else {
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), desc.size) };
        unsafe { replace_native_pair(bytes) }
    };
    if let Some(stage) = incompatible_shader_stage(stream).filter(|_| !replaced) {
        capture_native_pass(stream);
        // shortcut: unidentified console shaders need hand-written native replacements and matching bindings before this pipeline can render.
        if !out.is_null() {
            // SAFETY: the title provides the writable pipeline result slot.
            unsafe { out.write(std::ptr::null_mut()) };
        }
        record(
            Severity::Warning,
            "d3d12",
            format!(
                "Graphics shader stage {stage} needs a native HLSL replacement; pipeline not created [{}] root=[{}]",
                stage_keys(stream),
                stream_root_tables(stream)
            ),
        );
        return windows_sys::Win32::Foundation::E_NOTIMPL;
    }
    let native = StreamDesc {
        size: (words.len() * 8).min(desc.size),
        stream: words.as_ptr().cast(),
    };
    // SAFETY: the slot holds the native CreatePipelineState.
    let create: CreatePipelineState =
        unsafe { std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_PIPELINE_STATE)) };
    // SAFETY: `native` and `words` outlive the call.
    let hr = unsafe { create(this, &native, iid, out) };
    if replaced {
        record(
            Severity::Info,
            "native-shaders",
            format!("native replacement PSO -> {hr:#010x}"),
        );
    }
    if hr < 0 {
        // SAFETY: GetDeviceRemovedReason is slot 37 of a native D3D12 device.
        let reason: GetDeviceRemovedReason = unsafe {
            std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_GET_DEVICE_REMOVED_REASON))
        };
        let device_reason = unsafe { reason(this) };
        record(
            Severity::Warning,
            "d3d12",
            format!(
                "CreatePipelineState stream of {} bytes, kinds {kinds:?} -> {hr:#010x}, device_reason={device_reason:#010x}",
                desc.size
            ),
        );
    }
    hr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_shaders_take_their_windows_numbers() {
        let mut stream = vec![0u8; 24 + 16];
        stream[0] = XBOX_MESH_SHADER as u8;
        stream[8] = 0xaa;
        stream[24] = 0;
        let (words, kinds) = windows_stream(&stream).unwrap();
        assert_eq!(kinds, [XBOX_MESH_SHADER, 0]);
        assert_eq!(words.len(), 5);
        assert_eq!(words[0] as u32, XBOX_MESH_SHADER + 1);
        assert_eq!(words[1], 0xaa);
        stream[24] = 99;
        assert_eq!(windows_stream(&stream), Err("unknown pipeline subobject"));
    }

    #[test]
    fn malformed_streams_are_never_forwarded() {
        assert_eq!(windows_stream(&[0u8; 9]), Err("invalid stream alignment"));
        assert_eq!(
            windows_stream(&[8, 0, 0, 0, 0, 0, 0, 0]),
            Err("truncated pipeline subobject")
        );
        assert_eq!(
            windows_stream(&[0u8; 32]),
            Err("duplicate pipeline subobject")
        );
    }

    #[test]
    fn xbox_xdat_bitcode_is_not_windows_dxil() {
        let mut shader = vec![0u8; 80];
        shader[..4].copy_from_slice(b"DXBC");
        shader[24..28].copy_from_slice(&80u32.to_le_bytes());
        shader[28..32].copy_from_slice(&1u32.to_le_bytes());
        shader[32..36].copy_from_slice(&36u32.to_le_bytes());
        shader[36..40].copy_from_slice(b"DXIL");
        shader[40..44].copy_from_slice(&36u32.to_le_bytes());
        shader[68..72].copy_from_slice(b"XDAT");
        assert!(has_xbox_shader_container(&shader));
        shader[68..72].copy_from_slice(b"BC\xc0\xde");
        assert!(!has_xbox_shader_container(&shader));
    }
}
