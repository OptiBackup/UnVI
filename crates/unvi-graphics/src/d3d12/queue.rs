//! Xbox queue descriptor mapped onto the native queue descriptor.

use std::ffi::c_void;
use std::ptr::null_mut;

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_NOTIMPL, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use crate::{GraphicsCall, record_call};

pub(super) const COMPUTE: u32 = 2;
const COMMAND_QUEUE_IID: Guid = Guid {
    data1: 0x0ec8_70a6,
    data2: 0x5d7e,
    data3: 0x4c22,
    data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
};

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct XboxQueueDesc {
    pub kind: u32,
    pub flags: u32,
    pub engine_or_pipe: u32,
    pub queue: u32,
}

#[repr(C)]
struct CommandQueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    node_mask: u32,
}

#[repr(C)]
struct DeviceQueueVtable {
    preceding_methods: [*const c_void; 8],
    create_command_queue: unsafe extern "system" fn(
        *mut c_void,
        *const CommandQueueDesc,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT,
}

/// Creates a separate Windows compute queue for each observed Xbox pipe request.
/// Windows chooses the hardware engine and provides a Windows COM interface.
///
/// # Safety
/// Non-null `device` must be a live Windows `ID3D12Device` interface. Non-null
/// `out` must point to a writable COM slot. Success transfers one COM reference.
pub unsafe fn create_native_queue_x(
    device: *mut c_void,
    desc: XboxQueueDesc,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: out points to writable storage, regardless of the result below.
    unsafe { out.write(null_mut()) };
    if device.is_null() {
        return E_POINTER;
    }
    if desc.kind != COMPUTE
        || desc.flags != 0
        || !matches!((desc.engine_or_pipe, desc.queue), (1..=3, 0) | (0, 1))
    {
        record(
            Severity::Warning,
            "graphics",
            format!("unsupported Xbox queue descriptor {desc:?}"),
        );
        return E_NOTIMPL;
    }

    let native = CommandQueueDesc {
        kind: COMPUTE,
        priority: 0,
        flags: 0,
        node_mask: 0,
    };
    record_call(
        GraphicsCall::CreateCommandQueue,
        "ID3D12Device",
        "CreateCommandQueue",
    );
    // SAFETY: the native device's vtable and the descriptor follow the Windows SDK.
    unsafe {
        let vtable = device.cast::<*const DeviceQueueVtable>().read();
        ((*vtable).create_command_queue)(device, &native, &COMMAND_QUEUE_IID, out)
    }
}
