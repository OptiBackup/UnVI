//! Redirect the title's graphics stream builder to hand-written PC shaders.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, make_call, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};

#[path = "native_root.rs"]
mod native_root;

const BUILD_CALL: &str = "48 83 EC 20 48 8D 7D 80 4C 8D 85 30 02 00 00 48 89 F2 48 89 F9 E8 3B 56 3F FE 48 83 C4 20 48 8B 0D ? ? ? ? 48 8D 95 30 06 00 00 48 C7 02 B0 02 00 00 48 89 7A 08 48 8B 01 48 83 EC 20 4C 8D 05 ? ? ? ? 4C 8D 8D 58 06 00 00 FF 90 B0 02 00 00";
const CALL_OFFSET: usize = 21;
const CREATE_OFFSET: usize = 76;
const STREAM_SIZE: usize = 0x2b0;
const VS_OFFSET: usize = 0x10;
const PS_OFFSET: usize = 0x28;
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static REPLACED: AtomicUsize = AtomicUsize::new(0);

type BuildStream = unsafe extern "system" fn(*mut u8, *const c_void, *const c_void) -> usize;

#[repr(C)]
struct PipelineStream {
    size: usize,
    data: *const u8,
}

type CreatePipeline = unsafe extern "system" fn(
    *mut c_void,
    *const PipelineStream,
    *const c_void,
    *mut *mut c_void,
) -> i32;

/// # Safety
/// Shader pointers in the stream must refer to readable bytecode.
unsafe fn is_native_stream(bytes: &[u8]) -> bool {
    if bytes.len() != STREAM_SIZE {
        return false;
    }
    let word = |at: usize| usize::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    for (at, kind) in [
        (0, 0),
        (0x10, 1),
        (0x28, 2),
        (0x40, 3),
        (0x58, 4),
        (0x70, 5),
        (0x88, 8),
        (0x1d8, 9),
        (0x1e0, 10),
        (0x210, 21),
        (0x250, 17),
        (0x260, 12),
        (0x278, 14),
        (0x280, 15),
        (0x2a8, 16),
    ] {
        if word(at) as u32 != kind {
            return false;
        }
    }
    if ![0x40, 0x58, 0x70]
        .into_iter()
        .all(|at| word(at + 8) == 0 && word(at + 16) == 0)
    {
        return false;
    }
    let mut programs = [&[][..]; 2];
    for (index, at) in [VS_OFFSET, PS_OFFSET].into_iter().enumerate() {
        let (pointer, length) = (word(at + 8), word(at + 16));
        if pointer == 0 || !(32..=16 * 1024 * 1024).contains(&length) {
            return false;
        }
        // SAFETY: the title supplies readable shader bytecode. Comparing
        // contents avoids relying on cross-crate literal addresses.
        programs[index] = unsafe { std::slice::from_raw_parts(pointer as *const u8, length) };
    }
    unvi_shaders::is_program_pair(programs[0], programs[1])
}

/// The recognized pass uses the standard Windows stream layout and native
/// DXIL. Call ID3D12Device2::CreatePipelineState directly from the title.
/// fnv1a64 of the pixel shader in a native stream, to tell replacement PSOs apart in logs.
unsafe fn stream_pixel_fnv(desc: *const PipelineStream) -> u64 {
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return 0;
    };
    let bytes = unsafe { std::slice::from_raw_parts(desc.data, desc.size) };
    let word = |at: usize| usize::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let (code, length) = (word(PS_OFFSET + 8), word(PS_OFFSET + 16));
    if code == 0 || length == 0 {
        return 0;
    }
    unvi_shaders::fingerprint(unsafe { std::slice::from_raw_parts(code as *const u8, length) })
        .fnv1a64
}

unsafe extern "system" fn create_pipeline(
    device: *mut c_void,
    desc: *const PipelineStream,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    // SAFETY: the original call supplied the live device and stream.
    let native = unsafe { desc.as_ref() }.is_some_and(|desc| {
        desc.size == STREAM_SIZE
            && !desc.data.is_null()
            && unsafe { is_native_stream(std::slice::from_raw_parts(desc.data, desc.size)) }
    });
    // Slot 47 is the Windows device method, retained in the live vtable.
    // Unrecognized passes retain their previous path during migration.
    let slot = if native { 47 } else { 86 };
    let table = unsafe { *device.cast::<*const usize>() };
    let create: CreatePipeline = unsafe { std::mem::transmute(*table.add(slot)) };
    let mut rectangle_words = [0u64; STREAM_SIZE / 8];
    let mut rectangle = false;
    let mut formats = false;
    if native {
        let original = unsafe { &*desc };
        let bytes = unsafe { std::slice::from_raw_parts(original.data, original.size) };
        let copy = unsafe {
            std::slice::from_raw_parts_mut(rectangle_words.as_mut_ptr().cast::<u8>(), STREAM_SIZE)
        };
        copy.copy_from_slice(bytes);
        rectangle = unsafe { adapt_rectangle(copy) };
        formats = windows_target_formats(copy);
    }
    let adapted = PipelineStream {
        size: STREAM_SIZE,
        data: rectangle_words.as_ptr().cast(),
    };
    let changed = rectangle || formats;
    let hr = unsafe { create(device, if changed { &adapted } else { desc }, iid, out) };
    if rectangle {
        if hr >= 0 && !out.is_null() && !unsafe { *out }.is_null() {
            let tag = unsafe { unvi_graphics::d3d12::mark_rectangle_pipeline(*out) };
            if tag < 0 {
                record(
                    Severity::Error,
                    "native-rectangle",
                    format!("PSO tag failed: {tag:#010x}"),
                );
            }
        }
        record(
            Severity::Info,
            "native-rectangle",
            format!(
                "geometry PSO -> {hr:#010x} pso={:p}",
                unsafe { out.as_ref() }
                    .copied()
                    .unwrap_or(std::ptr::null_mut())
            ),
        );
    }
    if native {
        let pixel = unsafe { stream_pixel_fnv(desc) };
        if std::env::var_os("UNVI_CAPTURE_COMPOSITION_SRV").is_some()
            && matches!(
                pixel,
                0xac71e6e892f789dd | 0x0beedf931320899f | 0xc62d7cc1f1c5d63e
            )
        {
            static REPORTS: AtomicUsize = AtomicUsize::new(0);
            if REPORTS.fetch_add(1, Ordering::Relaxed) < 32 {
                let stream = unsafe { &*desc };
                let bytes = unsafe { std::slice::from_raw_parts(stream.data, stream.size) };
                record(
                    Severity::Info,
                    "composition-pso",
                    format!(
                        "pso={:p} ps={pixel:016x} blend={:02x?} raster={:02x?} depth={:02x?} topology={:02x?}",
                        unsafe { out.as_ref() }
                            .copied()
                            .unwrap_or(std::ptr::null_mut()),
                        &bytes[0x8c..0x1d4],
                        &bytes[0x1e4..0x210],
                        &bytes[0x214..0x250],
                        &bytes[0x27c..0x280]
                    ),
                );
            }
        }
        let watched = std::env::var("UNVI_WATCH_PS_DXIL")
            .ok()
            .and_then(|text| u64::from_str_radix(&text, 16).ok());
        if hr >= 0 && watched.is_some() && watched == Some(unsafe { stream_pixel_fnv(desc) }) {
            unvi_graphics::d3d12::watch_pipeline(unsafe { *out });
        }
        record(
            Severity::Info,
            "native-shaders",
            format!(
                "native D3D12 CreatePipelineState (hand-written) -> {hr:#010x} pso={:p} ps_dxil={:016x}",
                unsafe { out.as_ref() }
                    .copied()
                    .unwrap_or(std::ptr::null_mut()),
                unsafe { stream_pixel_fnv(desc) }
            ),
        );
        if hr < 0 && std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some() {
            let desc = unsafe { &*desc };
            let bytes = unsafe { std::slice::from_raw_parts(desc.data, desc.size) };
            let word = |at: usize| usize::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
            let root = word(8);
            let input = word(0x268);
            let count = word(0x270) as u32;
            let vs_len = word(VS_OFFSET + 16);
            let ps_len = word(PS_OFFSET + 16);
            record(
                Severity::Info,
                "native-pso-contract",
                format!(
                    "root={root:#x} input={input:#x} count={count} vs_len={vs_len} ps_len={ps_len} topology={} rt_count={} rt_formats={:x?} depth_format={}",
                    u32::from_le_bytes(bytes[0x27c..0x280].try_into().unwrap()),
                    u32::from_le_bytes(bytes[0x2a4..0x2a8].try_into().unwrap()),
                    &bytes[0x284..0x2a4],
                    u32::from_le_bytes(bytes[0x2ac..0x2b0].try_into().unwrap()),
                ),
            );
        }
    }
    hr
}

/// Render target (0x284, eight) and depth (0x2ac) formats as Windows knows them: the
/// console's D16S8 family becomes D24S8, as resources and views already do. Returns
/// whether any changed.
fn windows_target_formats(bytes: &mut [u8]) -> bool {
    let mut changed = false;
    for at in (0x284..0x2a4).step_by(4).chain([0x2ac]) {
        let format = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let native = unvi_graphics::d3d12::view_format(format);
        if native != format {
            bytes[at..at + 4].copy_from_slice(&native.to_le_bytes());
            changed = true;
        }
    }
    changed
}

/// The caller has verified the stream layout, empty geometry stage and shader pointers.
unsafe fn adapt_rectangle(bytes: &mut [u8]) -> bool {
    if bytes.len() != STREAM_SIZE
        || u32::from_le_bytes(bytes[0x27c..0x280].try_into().unwrap()) != 19
    {
        return false;
    }
    let pointer = usize::from_le_bytes(bytes[VS_OFFSET + 8..VS_OFFSET + 16].try_into().unwrap());
    let length = usize::from_le_bytes(bytes[VS_OFFSET + 16..VS_OFFSET + 24].try_into().unwrap());
    let vertex = unsafe { std::slice::from_raw_parts(pointer as *const u8, length) };
    let Some(geometry) = unvi_shaders::native_rectangle_geometry::replacement(vertex) else {
        return false;
    };
    bytes[0x78..0x80].copy_from_slice(&(geometry.as_ptr() as usize).to_le_bytes());
    bytes[0x80..0x88].copy_from_slice(&geometry.len().to_le_bytes());
    bytes[0x27c..0x280].copy_from_slice(&3u32.to_le_bytes());
    true
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protection: u32) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        length: usize,
        copied: *mut usize,
    ) -> i32;
    fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
}

pub(super) fn read_capture(address: usize, bytes: &mut [u8]) -> bool {
    let mut copied = 0;
    address != 0
        && unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address as *const c_void,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut copied,
            ) != 0
        }
        && copied == bytes.len()
}

fn input_layout_details(address: usize, count: u32) -> Option<String> {
    if count > 32 {
        return None;
    }
    let mut elements = vec![0u8; count as usize * 32];
    if count != 0 && !read_capture(address, &mut elements) {
        return None;
    }
    let mut details = Vec::with_capacity(count as usize);
    for element in elements.chunks_exact(32) {
        let name = usize::from_le_bytes(element[..8].try_into().unwrap());
        let mut semantic = Vec::new();
        for i in 0..128 {
            let mut byte = [0];
            if !read_capture(name.checked_add(i)?, &mut byte) {
                return None;
            }
            if byte[0] == 0 {
                break;
            }
            semantic.push(byte[0]);
        }
        if semantic.len() == 128 {
            return None;
        }
        let field = |at: usize| u32::from_le_bytes(element[at..at + 4].try_into().unwrap());
        details.push(format!(
            "{:?} index={} format={} slot={} offset={:#x} class={} step={}",
            String::from_utf8_lossy(&semantic),
            field(8),
            field(12),
            field(16),
            field(20),
            field(24),
            field(28)
        ));
    }
    Some(details.join("; "))
}

/// The original function builds a 688-byte graphics pipeline stream on the
/// caller's stack. Replace both stages only for recognized native passes.
unsafe extern "system" fn build_stream(
    stream: *mut u8,
    pipeline: *const c_void,
    state: *const c_void,
) -> usize {
    // SAFETY: installation saves the target of the verified original CALL.
    let original: BuildStream = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let result = unsafe { original(stream, pipeline, state) };
    if stream.is_null() {
        return result;
    }
    // SAFETY: the original builder writes a complete stream of this size.
    let bytes = unsafe { std::slice::from_raw_parts_mut(stream, STREAM_SIZE) };
    if let Some((vs, ps)) = unsafe { native_pair(bytes) } {
        if std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some() {
            let mut object = [0u8; 8];
            let mut root = [0u8; 8];
            if (pipeline as usize)
                .checked_add(8)
                .is_some_and(|address| read_capture(address, &mut object))
            {
                let owner = usize::from_le_bytes(object);
                if owner
                    .checked_add(0x80)
                    .is_some_and(|address| read_capture(address, &mut root))
                {
                    record(
                        Severity::Info,
                        "root-provenance",
                        format!(
                            "graphics pipeline={pipeline:p} owner={owner:#x} owner_root={:#x} stream_root={:#x} state={state:p}",
                            usize::from_le_bytes(root),
                            usize::from_le_bytes(bytes[8..16].try_into().unwrap())
                        ),
                    );
                }
            }
        }
        for (offset, shader) in [(VS_OFFSET, vs), (PS_OFFSET, ps)] {
            bytes[offset + 8..offset + 16]
                .copy_from_slice(&(shader.as_ptr() as usize).to_le_bytes());
            bytes[offset + 16..offset + 24].copy_from_slice(&shader.len().to_le_bytes());
        }
        let count = REPLACED.fetch_add(1, Ordering::Relaxed);
        if count < 8 {
            record(
                Severity::Info,
                "native-shaders",
                format!("native pass #{count}: native VS/PS installed in title stream"),
            );
        }
    }
    result
}

/// # Safety
/// The supplied stream must come from the verified title builder, and its
/// shader bytecode pointers must be readable for their declared lengths.
unsafe fn native_pair(bytes: &[u8]) -> Option<(&'static [u8], &'static [u8])> {
    if bytes.len() != STREAM_SIZE {
        return None;
    }
    let word = |at: usize| usize::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    if word(VS_OFFSET) as u32 != 1 || word(PS_OFFSET) as u32 != 2 {
        return None;
    }
    for offset in [0x40, 0x58, 0x70] {
        if word(offset + 8) != 0 || word(offset + 16) != 0 {
            return None;
        }
    }
    let (vs, vs_len) = (word(VS_OFFSET + 8), word(VS_OFFSET + 16));
    let (ps, ps_len) = (word(PS_OFFSET + 8), word(PS_OFFSET + 16));
    if vs == 0
        || ps == 0
        || !(32..=16 * 1024 * 1024).contains(&vs_len)
        || !(32..=16 * 1024 * 1024).contains(&ps_len)
    {
        return None;
    }
    // SAFETY: the title builder supplies the shader pointers and lengths.
    let vertex = unsafe { std::slice::from_raw_parts(vs as *const u8, vs_len) };
    let pixel = unsafe { std::slice::from_raw_parts(ps as *const u8, ps_len) };
    let replacement = unvi_shaders::replacement(vertex, pixel);
    if replacement.is_some() && std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some() {
        let vs_id = unvi_shaders::fingerprint(vertex);
        let ps_id = unvi_shaders::fingerprint(pixel);
        let input = word(0x268);
        let count = word(0x270) as u32;
        let layout =
            input_layout_details(input, count).unwrap_or_else(|| "unreadable or invalid".into());
        record(
            Severity::Info,
            "native-pso-contract",
            format!(
                "original root={:#x} input={:#x} vs={:016x}/{} ps={:016x}/{} count={count} layout=[{layout}]",
                word(8),
                word(0x268),
                vs_id.fnv1a64,
                vs_id.length,
                ps_id.fnv1a64,
                ps_id.length,
            ),
        );
    }
    replacement
}

/// A near executable thunk lets the original rel32 CALL retain its size.
/// The thunk tail-jumps to Rust without changing arguments or the stack.
pub(super) unsafe fn allocate_thunk(call: usize, target: usize) -> Option<usize> {
    const RESERVE_COMMIT: u32 = 0x3000;
    const RELEASE: u32 = 0x8000;
    const EXECUTE_READ: u32 = 0x20;
    let aligned = call & !0xffff;
    for delta in (0x100_0000..0x7f00_0000).step_by(0x100_0000) {
        for address in [aligned.checked_add(delta), aligned.checked_sub(delta)]
            .into_iter()
            .flatten()
        {
            // SAFETY: VirtualAlloc reserves only a free range, never an existing allocation.
            let thunk = unsafe {
                VirtualAlloc(
                    address as *mut c_void,
                    0x1000,
                    RESERVE_COMMIT,
                    unvi_memory::PAGE_READWRITE,
                )
            };
            if thunk.is_null() {
                continue;
            }
            let mut jump = [0u8; 14];
            jump[..6].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
            jump[6..].copy_from_slice(&target.to_le_bytes());
            // SAFETY: the newly allocated page is writable and large enough.
            unsafe { std::ptr::copy_nonoverlapping(jump.as_ptr(), thunk.cast(), jump.len()) };
            if unsafe { unvi_memory::protect(thunk, 0x1000, EXECUTE_READ) }.is_ok()
                && unsafe { FlushInstructionCache(GetCurrentProcess(), thunk, jump.len()) } != 0
            {
                return Some(thunk as usize);
            }
            unsafe { VirtualFree(thunk, 0, RELEASE) };
        }
    }
    None
}

/// # Safety
/// The host image must be mapped, with no title threads executing yet.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let pattern = Pattern::parse(BUILD_CALL).expect("built-in pattern");
    let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
        return Vec::new();
    };
    let [address] = matches[..] else {
        record(
            Severity::Warning,
            "native-shaders",
            format!(
                "stream-builder hook expected one match, found {}",
                matches.len()
            ),
        );
        return Vec::new();
    };
    let call = address + CALL_OFFSET;
    let original = unsafe { rip_relative_target(call, 1, 5) };
    let Some(thunk) = (unsafe { allocate_thunk(call, build_stream as *const () as usize) }) else {
        record(
            Severity::Warning,
            "native-shaders",
            "could not allocate stream-builder call thunk",
        );
        return Vec::new();
    };
    ORIGINAL.store(original, Ordering::Release);
    // SAFETY: the verified CALL is five bytes and the new thunk is nearby.
    let mut patches = Vec::new();
    match unsafe { make_call(call, thunk) } {
        Ok(patch) => {
            record(
                Severity::Info,
                "native-shaders",
                format!("title stream-builder hook installed at {call:#x}"),
            );
            patches.push(patch);
        }
        Err(error) => {
            record(
                Severity::Error,
                "native-shaders",
                format!("stream-builder hook: {error}"),
            );
            return patches;
        }
    }
    let create_call = address + CREATE_OFFSET;
    if let Some(thunk) =
        unsafe { allocate_thunk(create_call, create_pipeline as *const () as usize) }
    {
        if let Some(bytes) = direct_call_bytes(create_call, thunk) {
            // SAFETY: the signature verifies the original six-byte indirect CALL.
            match unsafe { write_bytes(create_call, &bytes) } {
                Ok(patch) => {
                    patches.push(patch);
                    record(
                        Severity::Info,
                        "native-shaders",
                        format!("title native PSO hook installed at {create_call:#x}"),
                    );
                    if let Some(patch) = unsafe { native_root::install(host) } {
                        patches.push(patch);
                    }
                }
                Err(error) => record(
                    Severity::Error,
                    "native-shaders",
                    format!("native PSO hook: {error}"),
                ),
            }
        }
    }
    patches
}

fn direct_call_bytes(call: usize, target: usize) -> Option<[u8; 6]> {
    let rel = i32::try_from(target as i64 - (call + 5) as i64).ok()?;
    let mut bytes = [0xe8, 0, 0, 0, 0, 0x90];
    bytes[1..5].copy_from_slice(&rel.to_le_bytes());
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_layout_capture_reads_native_fields() {
        let mut element = [0u8; 32];
        element[..8].copy_from_slice(&(c"POSITION".as_ptr() as usize).to_le_bytes());
        for (i, value) in [0u32, 16, 1, 12, 0, 0].into_iter().enumerate() {
            element[8 + i * 4..12 + i * 4].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            input_layout_details(element.as_ptr() as usize, 1).as_deref(),
            Some("\"POSITION\" index=0 format=16 slot=1 offset=0xc class=0 step=0")
        );
        assert!(input_layout_details(0, 1).is_none());
        assert!(input_layout_details(1, 33).is_none());
        assert_eq!(input_layout_details(0, 0).as_deref(), Some(""));
    }

    #[test]
    fn console_depth_stencil_targets_become_windows_formats() {
        let mut stream = [0u8; STREAM_SIZE];
        stream[0x284..0x288].copy_from_slice(&10u32.to_le_bytes());
        stream[0x2ac..0x2b0].copy_from_slice(&118u32.to_le_bytes());
        assert!(windows_target_formats(&mut stream));
        assert_eq!(
            u32::from_le_bytes(stream[0x2ac..0x2b0].try_into().unwrap()),
            45
        );
        assert_eq!(
            u32::from_le_bytes(stream[0x284..0x288].try_into().unwrap()),
            10
        );
        assert!(!windows_target_formats(&mut stream));
    }

    #[test]
    fn wrong_stream_shape_is_rejected_before_dereferencing() {
        assert!(unsafe { native_pair(&[]) }.is_none());
        assert!(unsafe { native_pair(&[0; STREAM_SIZE]) }.is_none());
        let mut stream = [0u8; STREAM_SIZE];
        stream[VS_OFFSET] = 1;
        stream[PS_OFFSET] = 2;
        assert!(unsafe { native_pair(&stream) }.is_none());
    }

    #[test]
    fn verified_call_offsets_and_rewrite() {
        let tokens: Vec<_> = BUILD_CALL.split_whitespace().collect();
        assert_eq!(tokens[CALL_OFFSET], "E8");
        assert_eq!(
            &tokens[CREATE_OFFSET..CREATE_OFFSET + 6],
            &["FF", "90", "B0", "02", "00", "00"]
        );
        assert_eq!(
            direct_call_bytes(0x1000, 0x2000),
            Some([0xe8, 0xfb, 0x0f, 0, 0, 0x90])
        );
        assert!(direct_call_bytes(0x1000, 0x1_0000_0000).is_none());
    }
}
