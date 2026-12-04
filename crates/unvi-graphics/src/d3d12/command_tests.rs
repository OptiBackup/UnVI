use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::{NonNull, null_mut};
use std::time::{Duration, Instant};

use windows_sys::core::HRESULT;

use super::allocators::XboxCommandAllocator;
use super::buffers::{BufferMemory, NativeBuffer};
use super::com::{IUNKNOWN_IID, OwnedInterface};
use super::commands::{ClosedComputeList, ComputeCommands, execute_compute_lists};
use super::fence::NativeFence;
use super::queue::{XboxQueueDesc, create_native_queue_x};
use super::{Guid, create_native_device11};

const BUFFER_SIZE: usize = 64;

#[repr(C)]
struct AllocatorVtable {
    preceding_methods: [*const c_void; 7],
    get_device: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

unsafe fn submit_and_wait(
    queue: &OwnedInterface,
    list: &ClosedComputeList,
    fence: &NativeFence,
    value: u64,
) {
    // SAFETY: callers hold the native queue, closed list and resources through completion.
    unsafe {
        execute_compute_lists(queue.as_ptr(), &[list]).expect("submit list");
        assert_eq!(fence.signal_on(queue.as_ptr(), value), 0);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while fence.completed_value() < value && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fence.completed_value(), value);
}

fn assert_readback(readback: &NativeBuffer, offset: usize, expected: &[u8]) {
    let mut copied = vec![0; expected.len()];
    // SAFETY: callers wait for the fence and the test data fits the native readback buffer.
    unsafe { readback.readback(offset, &mut copied) }.expect("map readback buffer");
    assert_eq!(copied, expected);
}

#[test]
#[ignore = "requires a working local D3D12 adapter and driver"]
fn host_compute_commands_copy_upload_bytes_to_readback() {
    let mut output = null_mut();
    // SAFETY: outputs are writable and each successful call transfers a native COM reference.
    let (device, queue) = unsafe {
        let hr = create_native_device11(null_mut(), &mut output);
        let device = OwnedInterface::from_output(hr, output).expect("create device");
        let queue_desc = XboxQueueDesc {
            kind: 2,
            flags: 0,
            engine_or_pipe: 1,
            queue: 0,
        };
        let hr = create_native_queue_x(device.as_ptr(), queue_desc, &mut output);
        let queue = OwnedInterface::from_output(hr, output).expect("create queue");
        (device, queue)
    };
    // SAFETY: device is a live Windows ID3D12Device11.
    let (mut upload, readback) = unsafe {
        (
            NativeBuffer::create(device.as_ptr(), BUFFER_SIZE, BufferMemory::Upload)
                .expect("create upload buffer"),
            NativeBuffer::create(device.as_ptr(), BUFFER_SIZE, BufferMemory::Readback)
                .expect("create readback buffer"),
        )
    };
    // SAFETY: in the fixture the native device also supplies the COM parent identity.
    let allocator = unsafe { XboxCommandAllocator::create(device.as_ptr(), device.as_ptr(), 2) }
        .expect("create Xbox allocator");
    // SAFETY: the proxy remains live throughout the identity query.
    let allocator_ref =
        unsafe { OwnedInterface::retain(NonNull::new(allocator.as_ptr()).unwrap()) };
    let identity = allocator_ref
        .query(&IUNKNOWN_IID)
        .expect("allocator IUnknown");
    assert_eq!(identity.as_ptr(), allocator.as_ptr());
    drop(identity);
    let expected_parent = device.query(&IUNKNOWN_IID).expect("device IUnknown");
    // SAFETY: the live proxy exposes the standard allocator vtable.
    let allocator_vtable = unsafe { allocator_ref.vtable::<AllocatorVtable>() };
    // SAFETY: both slots are valid and the successful call transfers a reference.
    let parent = unsafe {
        let hr = (allocator_vtable.get_device)(allocator_ref.as_ptr(), &IUNKNOWN_IID, &mut output);
        OwnedInterface::from_output(hr, output).expect("allocator parent")
    };
    assert_eq!(parent.as_ptr(), expected_parent.as_ptr());
    drop((parent, expected_parent));
    let bytes = b"UnVI GPU copy";
    let upload_offset = 3;
    let readback_offset = 7;
    // SAFETY: the upload buffer is unused by the GPU until the list is submitted.
    unsafe {
        upload.fill_upload(upload_offset, bytes.len(), |mapping| {
            mapping.copy_from_slice(bytes);
            Ok(())
        })
    }
    .expect("fill upload buffer");

    // SAFETY: the resources and command list share a live native device.
    let (closed, fence) = unsafe {
        let mut commands = ComputeCommands::create_with_allocator(&allocator).expect("create list");
        commands.copy_buffer_region(
            readback.as_ptr(),
            readback_offset as u64,
            upload.as_ptr(),
            upload_offset as u64,
            bytes.len() as u64,
        );
        let closed = commands.close().expect("close list");
        let fence = NativeFence::create(device.as_ptr(), 0, 1).expect("create fence");
        (closed, fence)
    };
    // A failed fence check must leave the objects live until the test process exits.
    let in_flight = ManuallyDrop::new((device, queue, upload, readback, closed, fence, allocator));
    let (_, queue, _, _, closed, fence, _) = &*in_flight;
    // SAFETY: the native submission's objects stay live through fence completion.
    unsafe { submit_and_wait(queue, closed, fence, 1) };
    let (device, queue, upload, readback, closed, fence, allocator) =
        ManuallyDrop::into_inner(in_flight);
    assert_readback(&readback, readback_offset, bytes);

    let second_offset = 32;
    let identity = closed.as_ptr();
    // SAFETY: the first execution retired and both resources remain live on the same device.
    let closed = unsafe {
        assert_eq!((allocator_vtable.reset)(allocator_ref.as_ptr()), 0);
        let mut reopened = closed.reopen().expect("reopen the original list");
        reopened.copy_buffer_region(
            readback.as_ptr(),
            second_offset as u64,
            upload.as_ptr(),
            (upload_offset + 1) as u64,
            (bytes.len() - 1) as u64,
        );
        reopened.close().expect("close the reopened list")
    };
    assert_eq!(closed.as_ptr(), identity);
    let in_flight = ManuallyDrop::new((device, queue, upload, readback, closed, fence, allocator));
    let (_, queue, _, _, closed, fence, _) = &*in_flight;
    // SAFETY: the reopened list and all native objects stay live through completion.
    unsafe { submit_and_wait(queue, closed, fence, 2) };
    let resources = ManuallyDrop::into_inner(in_flight);
    assert_readback(&resources.3, second_offset, &bytes[1..]);
}
