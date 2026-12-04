//! Byte patches applied to the host executable at load time, grouped by
//! subsystem. Every patch is located by byte pattern so it survives build
//! changes.

mod console_paths;
mod d3d12;
// Superseded by `console_paths`; kept until its removal is confirmed.
#[allow(dead_code)]
mod filesystem;
mod input_census;
mod keyboard_pad;
mod native_bindings;
mod native_clear_binding;
mod native_descriptor_tables;
mod native_pointer_trace;
mod native_present;
mod native_queue;
mod native_shaders;
mod native_streaming_layout;
mod native_sync;
mod native_title_fence;
mod native_vertex_upload;
// Approved exception to the native-only rule: see the module docs.
mod offline_package;
mod offline_saves;
mod offline_user;
mod title_debug_output;

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::Pattern;

pub struct GamePatch {
    pub name: &'static str,
    pub signature: &'static str,
    /// Offset of the patched bytes from the start of the match.
    pub offset: usize,
    pub bytes: &'static [u8],
}

// The title keeps its `G:/` package root: `g:` paths select fiDeviceDirectStorage, whose
// port resolves console drives. Rewriting the root sent every RPF to the local device.
const GROUPS: &[&[GamePatch]] = &[d3d12::PATCHES];

/// Applies every patch whose signature matches exactly once. Returned
/// patches keep the original bytes for restoration.
///
/// # Safety
/// `host` must be the base of the loaded game image and no game thread may
/// be running yet.
pub unsafe fn apply(host: *const u8) -> Vec<Patch> {
    let mut applied = Vec::new();
    for patch in GROUPS.iter().copied().flatten() {
        let pattern = Pattern::parse(patch.signature).expect("built-in signature is valid");
        // SAFETY: `host` is the mapped game image.
        let matches = match unsafe { pattern.find_in_module(host) } {
            Ok(matches) => matches,
            Err(error) => {
                record(Severity::Error, "patch", format!("{}: {error}", patch.name));
                continue;
            }
        };
        let [address] = matches[..] else {
            record(
                Severity::Warning,
                "patch",
                format!("{}: expected 1 match, found {}", patch.name, matches.len()),
            );
            continue;
        };
        let target = address + patch.offset;
        // SAFETY: the target lies inside the matched bytes of the host image.
        match unsafe { write_bytes(target, patch.bytes) } {
            Ok(written) => {
                record(
                    Severity::Info,
                    "patch",
                    format!(
                        "{} at {}",
                        patch.name,
                        crate::crash::describe_address(target)
                    ),
                );
                applied.push(written);
            }
            Err(error) => record(Severity::Error, "patch", format!("{}: {error}", patch.name)),
        }
    }
    // SAFETY: the title has not started executing yet.
    unsafe { console_paths::install(host) };
    if std::env::var_os("UNVI_NATIVE_AUTH").is_some_and(|value| value == "1") {
        record(
            Severity::Info,
            "auth",
            "Native Xbox sign-in selected; QueryApiImpl is not intercepted",
        );
    } else {
        unsafe { offline_user::install(host) };
        unsafe { title_debug_output::install(host) };
        unsafe { input_census::install(host) };
    }
    applied.extend(unsafe { native_shaders::install(host) });
    applied.extend(unsafe { native_streaming_layout::install(host) });
    applied.extend(unsafe { native_sync::install(host) });
    applied.extend(unsafe { native_queue::install(host) });
    applied.extend(unsafe { native_bindings::install(host) });
    applied.extend(unsafe { native_clear_binding::install(host) });
    applied.extend(unsafe { native_descriptor_tables::install(host) });
    applied.extend(unsafe { native_pointer_trace::install(host) });
    applied.extend(unsafe { native_vertex_upload::install(host) });
    applied.extend(unsafe { native_present::install(host) });
    applied.extend(unsafe { native_title_fence::install(host) });
    applied
}
