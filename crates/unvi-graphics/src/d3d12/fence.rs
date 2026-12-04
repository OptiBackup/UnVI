//! Windows D3D12 fence ownership and GPU queue synchronization.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::Guid;
use super::com::OwnedInterface;
use crate::{GraphicsCall, record_call};

const FENCE_IID: Guid = Guid {
    data1: 0x0a75_3dcf,
    data2: 0xc4d8,
    data3: 0x4b91,
    data4: [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76],
};

#[repr(C)]
struct DeviceFenceVtable {
    preceding_methods: [*const c_void; 36],
    create_fence:
        unsafe extern "system" fn(*mut c_void, u64, u32, *const Guid, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct FenceVtable {
    preceding_methods: [*const c_void; 8],
    get_completed_value: unsafe extern "system" fn(*mut c_void) -> u64,
    set_event_on_completion: unsafe extern "system" fn(*mut c_void, u64, *mut c_void) -> HRESULT,
    signal: unsafe extern "system" fn(*mut c_void, u64) -> HRESULT,
}

type QueueFenceMethod = unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT;

const TITLE_FENCE_HALF_RANGE: u64 = 1 << 55;

fn nonwrapping_title_completion(completed: u64, target: u64) -> Result<bool, HRESULT> {
    if completed == u64::MAX {
        return Err(E_FAIL);
    }
    if completed >= TITLE_FENCE_HALF_RANGE || target >= TITLE_FENCE_HALF_RANGE {
        return Err(E_INVALIDARG);
    }
    Ok(completed >= target)
}

/// Wait on a native fence at the verified title CPU-wait boundary.
/// # Safety
/// The caller owns a live ID3D12Fence throughout the wait. Its producer must
/// signal monotonically without wrapping the title's 56-bit counter.
pub unsafe fn wait_title_cpu(fence: *mut c_void, target: u64) -> Result<(u64, u64), HRESULT> {
    if fence.is_null() {
        return Err(E_POINTER);
    }
    let vtable = unsafe { &**fence.cast::<*const FenceVtable>() };
    let before = unsafe { (vtable.get_completed_value)(fence) };
    if !nonwrapping_title_completion(before, target)? {
        // A null event makes SetEventOnCompletion block the original CPU waiter.
        let hr = unsafe { (vtable.set_event_on_completion)(fence, target, null_mut()) };
        if hr < 0 {
            return Err(hr);
        }
    }
    let after = unsafe { (vtable.get_completed_value)(fence) };
    if !nonwrapping_title_completion(after, target)? {
        return Err(E_FAIL);
    }
    Ok((before, after))
}

#[repr(C)]
struct QueueFenceVtable {
    preceding_methods: [*const c_void; 14],
    signal: QueueFenceMethod,
    wait: QueueFenceMethod,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn title_cpu_wait_rejects_wrapping_and_removed_device() {
        assert_eq!(nonwrapping_title_completion(1, 2), Ok(false));
        assert_eq!(nonwrapping_title_completion(2, 2), Ok(true));
        assert_eq!(nonwrapping_title_completion(3, 2), Ok(true));
        assert_eq!(nonwrapping_title_completion(u64::MAX, 2), Err(E_FAIL));
        assert_eq!(nonwrapping_title_completion(1 << 55, 2), Err(E_INVALIDARG));
        assert_eq!(nonwrapping_title_completion(0, 1 << 55), Err(E_INVALIDARG));
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter"]
    fn title_cpu_wait_observes_native_queue_signal() {
        use super::super::queue::{XboxQueueDesc, create_native_queue_x};
        unsafe {
            let mut out = null_mut();
            let hr = super::super::create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let hr = create_native_queue_x(
                device.as_ptr(),
                XboxQueueDesc {
                    kind: 2,
                    flags: 0,
                    engine_or_pipe: 1,
                    queue: 0,
                },
                &mut out,
            );
            let queue = OwnedInterface::from_output(hr, out).unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            assert_eq!(fence.completed_value(), 0);
            assert_eq!(fence.signal_on(queue.as_ptr(), 2), 0);
            let (_, after) = wait_title_cpu(fence.0.as_ptr(), 2).unwrap();
            assert_eq!(after, 2);
        }
    }
}

/// Owns one reference to the host's `ID3D12Fence`.
pub struct NativeFence(OwnedInterface);

impl NativeFence {
    /// Creates a native fence with Windows `D3D12_FENCE_FLAGS`.
    ///
    /// # Safety
    /// A non-null `device` must point to a live Windows `ID3D12Device` interface.
    pub unsafe fn create(
        device: *mut c_void,
        initial_value: u64,
        flags: u32,
    ) -> Result<Self, HRESULT> {
        if device.is_null() {
            return Err(E_POINTER);
        }
        let mut fence = null_mut();
        record_call(GraphicsCall::CreateFence, "ID3D12Device", "CreateFence");
        // SAFETY: the caller provides a native device and the output is a writable COM slot.
        unsafe {
            let vtable = device.cast::<*const DeviceFenceVtable>().read();
            let hr = ((*vtable).create_fence)(device, initial_value, flags, &FENCE_IID, &mut fence);
            OwnedInterface::from_output(hr, fence).map(Self)
        }
    }

    /// Returns the GPU's completed fence value, or `u64::MAX` after device removal.
    pub fn completed_value(&self) -> u64 {
        // SAFETY: self owns a live native fence reference.
        unsafe { (self.0.vtable::<FenceVtable>().get_completed_value)(self.0.as_ptr()) }
    }

    /// Publishes a CPU-produced value to a native fence.
    pub fn signal_cpu(&self, value: u64) -> HRESULT {
        unsafe { (self.0.vtable::<FenceVtable>().signal)(self.0.as_ptr(), value) }
    }

    /// Enqueues a signal on a Windows command queue.
    ///
    /// # Safety
    /// A non-null `queue` must point to a live Windows `ID3D12CommandQueue`
    /// from the device that created this fence. Keep both references alive
    /// until the queue reaches the signal.
    pub unsafe fn signal_on(&self, queue: *mut c_void, value: u64) -> HRESULT {
        if queue.is_null() {
            return E_POINTER;
        }
        record_call(GraphicsCall::SignalFence, "ID3D12CommandQueue", "Signal");
        // SAFETY: queue and self are native interfaces held by the caller.
        unsafe {
            let vtable = queue.cast::<*const QueueFenceVtable>().read();
            ((*vtable).signal)(queue, self.0.as_ptr(), value)
        }
    }

    /// Enqueues a GPU-side wait on a Windows command queue.
    ///
    /// # Safety
    /// A non-null `queue` must point to a live Windows `ID3D12CommandQueue`
    /// from the device that created this fence. Keep both references alive
    /// until the queue passes the wait.
    pub unsafe fn wait_on(&self, queue: *mut c_void, value: u64) -> HRESULT {
        if queue.is_null() {
            return E_POINTER;
        }
        record_call(GraphicsCall::WaitFence, "ID3D12CommandQueue", "Wait");
        // SAFETY: queue and self are native interfaces held by the caller.
        unsafe {
            let vtable = queue.cast::<*const QueueFenceVtable>().read();
            ((*vtable).wait)(queue, self.0.as_ptr(), value)
        }
    }
}
