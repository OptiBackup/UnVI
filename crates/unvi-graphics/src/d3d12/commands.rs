//! Native D3D12 compute list recording and submission.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use super::allocators::{XboxCommandAllocator, create_native_allocator};
use super::com::OwnedInterface;
use super::queue::COMPUTE;
use crate::{GraphicsCall, record_call};

pub(super) const GRAPHICS_LIST_IID: Guid = Guid {
    data1: 0x5b16_0d0f,
    data2: 0xac1b,
    data3: 0x4185,
    data4: [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
};

#[repr(C)]
struct DeviceCommandVtable {
    preceding_list: [*const c_void; 12],
    create_command_list: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        *mut c_void,
        *mut c_void,
        *const Guid,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct CommandListVtable {
    preceding_close: [*const c_void; 9],
    close: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    reset: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
    preceding_copy: [*const c_void; 4],
    copy_buffer_region:
        unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64),
}

#[repr(C)]
struct QueueExecutionVtable {
    preceding_methods: [*const c_void; 10],
    execute_command_lists: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void),
}

/// An open Windows compute list and a reference to its command allocator.
pub struct ComputeCommands {
    list: OwnedInterface,
    allocator: OwnedInterface,
}

/// A closed Windows compute list, holding its allocator for asynchronous execution.
pub struct ClosedComputeList(ComputeCommands);

impl ComputeCommands {
    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.list.as_ptr()
    }

    /// Creates an open compute list on the native device.
    ///
    /// # Safety
    /// A non-null `device` must be a live Windows `ID3D12Device` interface.
    pub unsafe fn create(device: *mut c_void) -> Result<Self, HRESULT> {
        unsafe { Self::create_for_kind(device, COMPUTE) }
    }

    /// # Safety
    /// device must be live; kind must identify a DIRECT or COMPUTE queue.
    pub(super) unsafe fn create_for_kind(device: *mut c_void, kind: u32) -> Result<Self, HRESULT> {
        if device.is_null() {
            return Err(E_POINTER);
        }
        if !matches!(kind, 0 | COMPUTE) {
            return Err(E_INVALIDARG);
        }
        // SAFETY: the caller supplies a live native device.
        unsafe {
            let allocator = create_native_allocator(device, kind)?;
            Self::open_native(device, allocator, kind)
        }
    }

    /// Opens a compute list using the Windows allocator owned by the Xbox proxy.
    ///
    /// # Safety
    /// The allocator must not have another recording list. The caller must
    /// exclude concurrent reset or recording operations on it.
    pub unsafe fn create_with_allocator(allocator: &XboxCommandAllocator) -> Result<Self, HRESULT> {
        let (device, native) = allocator.compute_target()?;
        // SAFETY: the proxy keeps its device live and supplies a native compute allocator.
        unsafe { Self::open_native(device, native, COMPUTE) }
    }

    unsafe fn open_native(
        device: *mut c_void,
        allocator: OwnedInterface,
        kind: u32,
    ) -> Result<Self, HRESULT> {
        record_call(
            GraphicsCall::CreateCommandList,
            "ID3D12Device",
            "CreateCommandList",
        );
        // SAFETY: the device and allocator are native and the output receives one reference.
        unsafe {
            let vtable = &*device.cast::<*const DeviceCommandVtable>().read();
            let create = super::xbox_abi::DEVICE_VTABLE
                .try_native_slot(device, 12)
                .map(|method| {
                    std::mem::transmute::<
                        usize,
                        unsafe extern "system" fn(
                            *mut c_void,
                            u32,
                            u32,
                            *mut c_void,
                            *mut c_void,
                            *const Guid,
                            *mut *mut c_void,
                        ) -> HRESULT,
                    >(method)
                })
                .unwrap_or(vtable.create_command_list);
            let mut list = null_mut();
            let hr = create(
                device,
                0,
                kind,
                allocator.as_ptr(),
                null_mut(),
                &GRAPHICS_LIST_IID,
                &mut list,
            );
            let list = OwnedInterface::from_output(hr, list)?;
            Ok(Self { list, allocator })
        }
    }

    /// Records a native buffer copy.
    ///
    /// # Safety
    /// Both buffers must be live native resources on the list's device, with
    /// valid copy states and non-overlapping ranges covering `size` bytes.
    /// Keep the resources alive until the GPU finishes the copy.
    pub unsafe fn copy_buffer_region(
        &mut self,
        destination: *mut c_void,
        destination_offset: u64,
        source: *mut c_void,
        source_offset: u64,
        size: u64,
    ) {
        // SAFETY: self owns the open native list and the caller supplies the buffers.
        unsafe {
            (self.list.vtable::<CommandListVtable>().copy_buffer_region)(
                self.list.as_ptr(),
                destination,
                destination_offset,
                source,
                source_offset,
                size,
            )
        };
    }

    /// Closes the list and returns it for submission.
    pub fn close(self) -> Result<ClosedComputeList, HRESULT> {
        // SAFETY: self owns an open native graphics command list.
        let hr = unsafe { (self.list.vtable::<CommandListVtable>().close)(self.list.as_ptr()) };
        if hr < 0 {
            return Err(hr);
        }
        Ok(ClosedComputeList(self))
    }
}

impl ClosedComputeList {
    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.0.list.as_ptr()
    }

    /// Reopens the same native list with its original allocator and no initial PSO.
    ///
    /// # Safety
    /// Any GPU execution using this list must have completed. The caller must
    /// exclude other recording and reset operations on the allocator.
    pub unsafe fn reopen(self) -> Result<ComputeCommands, HRESULT> {
        let commands = self.0;
        record_call(
            GraphicsCall::ResetCommandList,
            "ID3D12GraphicsCommandList",
            "Reset",
        );
        // SAFETY: the closed list retains its original native allocator.
        let hr = unsafe {
            (commands.list.vtable::<CommandListVtable>().reset)(
                commands.list.as_ptr(),
                commands.allocator.as_ptr(),
                null_mut(),
            )
        };
        if hr < 0 {
            return Err(hr);
        }
        Ok(commands)
    }
}

/// Submits closed native lists. GPU completion is tracked by a queue fence.
///
/// # Safety
/// A non-null `queue` must be a live Windows compute queue on the lists' device.
/// Keep the queue, lists and their referenced resources alive through GPU execution.
/// Prior executions of the same lists must have finished.
pub unsafe fn execute_compute_lists(
    queue: *mut c_void,
    lists: &[&ClosedComputeList],
) -> Result<(), HRESULT> {
    if queue.is_null() {
        return Err(E_POINTER);
    }
    if lists.is_empty() {
        return Ok(());
    }
    let count = u32::try_from(lists.len()).map_err(|_| E_INVALIDARG)?;
    let pointers: Vec<_> = lists.iter().map(|list| list.as_ptr()).collect();
    record_call(
        GraphicsCall::ExecuteCommandLists,
        "ID3D12CommandQueue",
        "ExecuteCommandLists",
    );
    // SAFETY: the caller supplies a native queue and the slice holds live closed lists.
    unsafe {
        let vtable = queue.cast::<*const QueueExecutionVtable>().read();
        ((*vtable).execute_command_lists)(queue, count, pointers.as_ptr());
    }
    Ok(())
}
