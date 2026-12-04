//! Keep the TTPF source footprint separate from the Windows allocation footprint.

use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};
use unvi_xg::texture::{Dimension, Swizzle, Texture, TextureDesc};

use super::{native_shaders::allocate_thunk, native_sync::call_bytes};

const SITE: &str = "48 8D 9C 24 94 00 00 00 4C 8D B4 24 90 00 00 00 BA 08 00 00 00 49 89 D8 4D 89 F1 E8 6D 04 00 00 45 8B 0E 44 8B 03";
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

fn source_footprint(first: u64, second: u64) -> Option<(u32, u32)> {
    let w0 = first as u32;
    let w1 = (first >> 32) as u32;
    // The audited implicit-region contract: one resident mip, 2D, one slice.
    if w0 >> 28 != 1
        || w1 & 7 != 0
        || (w1 >> 10) & 0x7ff != 0
        || (w1 >> 21) & 3 != 1
        || (w1 >> 24) & 0xf != 1
        || second & 0x7ffffffe00000 != 0
    {
        return None;
    }
    let format = (w1 >> 3) & 0x7f;
    if unvi_xg::texture::format(format)?.stencil {
        return None;
    }
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width: (w0 & 0x3fff) + 1,
        height: ((w0 >> 14) & 0x3fff) + 1,
        depth_or_array: 1,
        mips: 1,
        format,
        samples: 1,
        swizzle: Swizzle::SW_4KB_S,
    })
    .ok()?;
    Some((
        u32::try_from(texture.size).ok()?,
        u32::try_from(texture.alignment).ok()?,
    ))
}

type Layout = unsafe extern "system" fn(*const u8, u32, *mut u32, *mut u32) -> u32;

unsafe extern "system" fn archive_layout(
    desc: *const u8,
    flags: u32,
    size: *mut u32,
    alignment: *mut u32,
    first: u64,
    second: u64,
) -> u32 {
    let original: Layout = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let mode = unsafe { original(desc, flags, size, alignment) };
    if mode == 5
        && let Some((bytes, align)) = source_footprint(first, second)
    {
        let native = unsafe { (*size, *alignment) };
        if native.0 != 0 && native.0 != u32::MAX && native.1 != 0 && native != (bytes, align) {
            unsafe {
                size.write(bytes);
                alignment.write(align);
            }
            record(
                Severity::Info,
                "native-streaming-layout",
                format!(
                    "ETPF shape={first:#018x} source={bytes:#x}/{align:#x} native={:#x}/{:#x}",
                    native.0, native.1
                ),
            );
        }
    }
    mode
}

// The verified callsite holds the original ETPF words in [rsp+0x78] and RBP.
#[unsafe(naked)]
unsafe extern "system" fn archive_layout_thunk() {
    core::arch::naked_asm!(
        "mov rax, [rsp+0x80]",
        "sub rsp, 0x38",
        "mov [rsp+0x20], rax",
        "mov [rsp+0x28], rbp",
        "call {layout}",
        "add rsp, 0x38",
        "ret",
        layout = sym archive_layout,
    );
}

pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let pattern = Pattern::parse(SITE).expect("built-in archive layout pattern");
    let Ok(matches) = (unsafe { pattern.find_in_module(host) }) else {
        return Vec::new();
    };
    let [start] = matches[..] else {
        record(
            Severity::Warning,
            "native-streaming-layout",
            format!("expected one callsite, got {}", matches.len()),
        );
        return Vec::new();
    };
    let call = start + 27;
    let original = unsafe { rip_relative_target(call, 1, 5) };
    if original.checked_sub(host as usize) != Some(0x51fbd80) {
        return Vec::new();
    }
    let Some(bytes) = (unsafe { allocate_thunk(call, archive_layout_thunk as *const () as usize) })
        .and_then(|thunk| call_bytes(call, thunk, 5))
    else {
        return Vec::new();
    };
    ORIGINAL.store(original, Ordering::Release);
    match unsafe { write_bytes(call, &bytes) } {
        Ok(patch) => {
            record(
                Severity::Info,
                "native-streaming-layout",
                format!("archive footprint hook at {call:#x}"),
            );
            vec![patch]
        }
        Err(error) => {
            record(
                Severity::Error,
                "native-streaming-layout",
                format!("archive footprint hook: {error}"),
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_etpf_implicit_regions() {
        assert_eq!(
            source_footprint(0x012000e01003c01f, 0xb8e),
            Some((4096, 4096))
        );
        assert_eq!(
            source_footprint(0x012000581000c07f, 0xe3a20),
            Some((16384, 4096))
        );
        assert_eq!(source_footprint(0x012000e01003c01f, 0x200000), None);
        assert_eq!(source_footprint(0x012000e02003c01f, 0xb8e), None);
    }
}
