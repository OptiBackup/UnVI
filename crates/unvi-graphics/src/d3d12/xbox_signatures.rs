//! Command signatures handed to the title.

use std::ffi::c_void;

use unvi_diagnostics::{Severity, record};

use super::xbox_abi::DEVICE_VTABLE;

/// Windows and Xbox `CreateCommandSignature`.
pub(super) const SLOT_CREATE_COMMAND_SIGNATURE: usize = 41;

const ARGUMENT_DRAW: u32 = 0;
const ARGUMENT_DRAW_INDEXED: u32 = 1;
const ARGUMENT_DISPATCH: u32 = 2;
const ARGUMENT_DISPATCH_MESH: u32 = 10;
/// The console's single-pass dispatch: the three group counts (stride 12),
/// with its flags in the signature; run as a plain dispatch.
const ARGUMENT_XBOX_DISPATCH_SINGLE: u32 = 105;

/// Windows `D3D12_COMMAND_SIGNATURE_DESC`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct CommandSignatureDesc {
    stride: u32,
    count: u32,
    /// Each a type and up to three 32-bit fields.
    arguments: *const [u32; 4],
    node_mask: u32,
}

type CreateCommandSignature = unsafe extern "system" fn(
    *mut c_void,
    *const CommandSignatureDesc,
    *mut c_void,
    *const c_void,
    *mut *mut c_void,
) -> i32;

/// The Windows form of one title argument description.
fn windows_argument(argument: [u32; 4]) -> [u32; 4] {
    match argument[0] {
        ARGUMENT_XBOX_DISPATCH_SINGLE => [ARGUMENT_DISPATCH, 0, 0, 0],
        _ => argument,
    }
}

/// Whether an argument changes no root arguments. Windows requires a null
/// root signature when every argument is such; Xbox accepts one.
fn changes_no_root_arguments(argument: &[u32; 4]) -> bool {
    matches!(
        argument[0],
        ARGUMENT_DRAW | ARGUMENT_DRAW_INDEXED | ARGUMENT_DISPATCH | ARGUMENT_DISPATCH_MESH
    )
}

/// Native `CreateCommandSignature` for the Windows form of the title's
/// arguments.
pub(super) unsafe extern "system" fn create_command_signature(
    this: *mut c_void,
    desc: *const CommandSignatureDesc,
    root_signature: *mut c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if desc.is_null() {
        return windows_sys::Win32::Foundation::E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let title = unsafe { desc.read() };
    let arguments: Vec<[u32; 4]> = if title.arguments.is_null() {
        Vec::new()
    } else {
        // SAFETY: the title passes `count` argument descriptions.
        unsafe { std::slice::from_raw_parts(title.arguments, title.count as usize) }
            .iter()
            .copied()
            .map(windows_argument)
            .collect()
    };
    let root_signature = if arguments.iter().all(changes_no_root_arguments) {
        std::ptr::null_mut()
    } else {
        root_signature
    };
    let native = CommandSignatureDesc {
        arguments: arguments.as_ptr(),
        ..title
    };
    // SAFETY: the slot holds the native CreateCommandSignature.
    let create: CreateCommandSignature = unsafe {
        std::mem::transmute(DEVICE_VTABLE.native_slot(this, SLOT_CREATE_COMMAND_SIGNATURE))
    };
    // SAFETY: `native` and `arguments` outlive the call.
    let hr = unsafe { create(this, &native, root_signature, iid, out) };
    if hr < 0 {
        record(
            Severity::Warning,
            "d3d12",
            format!(
                "CreateCommandSignature stride={} arguments={arguments:x?} -> {hr:#010x}",
                title.stride
            ),
        );
    }
    hr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pass_dispatch_becomes_a_plain_dispatch() {
        let native = windows_argument([ARGUMENT_XBOX_DISPATCH_SINGLE, 0, 0xea60, 0]);
        assert_eq!(native, [ARGUMENT_DISPATCH, 0, 0, 0]);
        assert!(changes_no_root_arguments(&native));
        assert!(!changes_no_root_arguments(&[5, 0, 0, 0]));
        assert_eq!(windows_argument([5, 1, 2, 3]), [5, 1, 2, 3]);
    }
}
