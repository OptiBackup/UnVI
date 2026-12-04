//! Native buffer uploads at a caller-established CPU/GPU synchronization point.

use std::ffi::c_void;
use std::ops::Range;
use std::ptr::NonNull;

use windows_sys::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

use super::super::buffers::{BufferMemory, NativeBuffer};
use super::super::com::OwnedInterface;
use super::super::commands::{ClosedComputeList, ComputeCommands, execute_compute_lists};
use super::super::fence::NativeFence;
use super::super::memory_observer::{EventBatch, EventKind};

/// Clips completed writes to a buffer, merging overlapping and adjacent ranges.
/// A lost journal requires a complete refresh of the caller's stable snapshot.
pub(crate) fn dirty_ranges(
    base: usize,
    size: usize,
    batch: &EventBatch,
) -> Result<Vec<Range<usize>>, HRESULT> {
    let end = base.checked_add(size).ok_or(E_INVALIDARG)?;
    if size == 0 {
        return Ok(Vec::new());
    }
    if batch.requires_resync {
        return Ok(vec![0..size]);
    }
    let mut ranges = Vec::new();
    for event in &batch.events {
        if !matches!(
            event.kind,
            EventKind::WriteCompleted | EventKind::WriteEnd | EventKind::Remapped
        ) {
            continue;
        }
        let start = event.address.max(base);
        let stop = event
            .address
            .checked_add(event.size)
            .ok_or(E_INVALIDARG)?
            .min(end);
        if start < stop {
            ranges.push(start - base..stop - base);
        }
    }
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut().filter(|last| last.end >= range.start) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    Ok(merged)
}

struct Flight {
    _upload: NativeBuffer,
    _destinations: Vec<OwnedInterface>,
    _queue: OwnedInterface,
    _list: ClosedComputeList,
    fence: NativeFence,
}

/// Retains all GPU-referenced objects until the copy fence completes.
pub(crate) struct PendingUpload(Option<Flight>);

impl PendingUpload {
    pub(crate) fn completed(&self) -> Result<bool, HRESULT> {
        match self.0.as_ref().map(|flight| flight.fence.completed_value()) {
            Some(u64::MAX) => Err(0x887a0005_u32 as i32),
            Some(value) => Ok(value >= 1),
            None => Ok(true),
        }
    }

    /// # Safety
    /// queue must be native and belong to the same device.
    pub(crate) unsafe fn wait_on(&self, queue: *mut c_void) -> HRESULT {
        if let Some(flight) = &self.0 {
            if flight._queue.as_ptr() != queue {
                return unsafe { flight.fence.wait_on(queue, 1) };
            }
        }
        0
    }
}

impl Drop for PendingUpload {
    fn drop(&mut self) {
        if !matches!(self.completed(), Ok(true)) {
            // shortcut: retain unfinished GPU objects on abandoned submission, until a queue retirement owner is wired in.
            if let Some(flight) = self.0.take() {
                std::mem::forget(flight);
            }
        }
    }
}

/// Stages the given stable CPU bytes and submits copies to a native default buffer.
///
/// # Safety
/// Device and compute queue must be native, live and on the destination's device.
/// Destination must be a default buffer in COMMON state, at least `bytes.len()`
/// bytes long. The caller must synchronize other queues and CPU writes; consumers
/// must wait for completion before using the destination on another queue.
pub(crate) unsafe fn submit(
    device: *mut c_void,
    queue: *mut c_void,
    destination: *mut c_void,
    bytes: &[u8],
    ranges: &[Range<usize>],
) -> Result<PendingUpload, HRESULT> {
    unsafe { submit_on_kind(device, queue, 2, &[(destination, bytes, ranges)]) }
}

/// One staged upload, list and fence for every `(destination, bytes, ranges)` copy.
///
/// # Safety
/// Same contract as submit for each destination, with an explicit DIRECT or COMPUTE queue kind.
pub(crate) unsafe fn submit_on_kind(
    device: *mut c_void,
    queue: *mut c_void,
    kind: u32,
    copies: &[(*mut c_void, &[u8], &[Range<usize>])],
) -> Result<PendingUpload, HRESULT> {
    let queue = NonNull::new(queue).ok_or(E_POINTER)?;
    let mut destinations = Vec::with_capacity(copies.len());
    let mut total = 0usize;
    for &(destination, bytes, ranges) in copies {
        destinations.push(NonNull::new(destination).ok_or(E_POINTER)?);
        for range in ranges {
            if range.start >= range.end || range.end > bytes.len() {
                return Err(E_INVALIDARG);
            }
            total = total.checked_add(range.len()).ok_or(E_INVALIDARG)?;
        }
    }
    if total == 0 {
        return Ok(PendingUpload(None));
    }
    // SAFETY: the caller supplies live native interfaces and stable CPU snapshots.
    unsafe {
        let mut upload = NativeBuffer::create(device, total, BufferMemory::Upload)?;
        upload.fill_upload(0, total, |mapping| {
            let mut offset = 0;
            for &(_, bytes, ranges) in copies {
                for range in ranges {
                    mapping[offset..offset + range.len()].copy_from_slice(&bytes[range.clone()]);
                    offset += range.len();
                }
            }
            Ok(())
        })?;
        let mut commands = ComputeCommands::create_for_kind(device, kind)?;
        let mut offset = 0;
        for (&(_, _, ranges), destination) in copies.iter().zip(&destinations) {
            for range in ranges {
                commands.copy_buffer_region(
                    destination.as_ptr(),
                    range.start as u64,
                    upload.as_ptr(),
                    offset,
                    range.len() as u64,
                );
                offset += range.len() as u64;
            }
        }
        let flight = Flight {
            _upload: upload,
            _destinations: destinations
                .into_iter()
                .map(|destination| OwnedInterface::retain(destination))
                .collect(),
            _queue: OwnedInterface::retain(queue),
            _list: commands.close()?,
            fence: NativeFence::create(device, 0, 0)?,
        };
        execute_compute_lists(queue.as_ptr(), &[&flight._list])?;
        let hr = flight.fence.signal_on(queue.as_ptr(), 1);
        if hr < 0 {
            // Submission may already be executing; no retirement fence is available.
            std::mem::forget(flight);
            return Err(hr);
        }
        Ok(PendingUpload(Some(flight)))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::memory_observer::Event;
    use super::*;

    #[test]
    fn clips_and_merges_dirty_writes() {
        let event = |address, size, kind| Event {
            sequence: 1,
            kind,
            address,
            size,
            object: 0,
            offset: 0,
            flags: 0,
        };
        let mut batch = EventBatch {
            events: vec![
                event(90, 15, EventKind::WriteCompleted),
                event(105, 5, EventKind::WriteEnd),
                event(118, 10, EventKind::WriteCompleted),
                event(110, 8, EventKind::WriteBegin),
            ],
            dropped_events: 0,
            requires_resync: false,
        };
        assert_eq!(dirty_ranges(100, 20, &batch).unwrap(), vec![0..10, 18..20]);
        batch.requires_resync = true;
        assert_eq!(dirty_ranges(100, 20, &batch).unwrap(), vec![0..20]);
        assert!(dirty_ranges(usize::MAX, 2, &batch).is_err());
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter and driver"]
    fn copies_dirty_bytes_into_default_buffer() {
        use super::super::super::{
            create_native_device11,
            queue::{XboxQueueDesc, create_native_queue_x},
        };
        use std::ptr::null_mut;
        use std::time::{Duration, Instant};

        // SAFETY: all interfaces are owned and the queue is synchronized between copies.
        unsafe {
            let mut out = null_mut();
            let hr = create_native_device11(null_mut(), &mut out);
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
            let destination =
                NativeBuffer::create(device.as_ptr(), 16, BufferMemory::Default).unwrap();
            let readback =
                NativeBuffer::create(device.as_ptr(), 16, BufferMemory::Readback).unwrap();
            let wait = |pending: &PendingUpload| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !pending.completed().unwrap() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(pending.completed().unwrap());
            };
            let initial = [0x11; 16];
            let pending = submit(
                device.as_ptr(),
                queue.as_ptr(),
                destination.as_ptr(),
                &initial,
                &[0..16],
            )
            .unwrap();
            wait(&pending);
            drop(pending);
            // Two copies batched into one staging buffer, list and fence.
            let (updated, other) = ([0x77; 16], [0x55; 16]);
            let pending = submit_on_kind(
                device.as_ptr(),
                queue.as_ptr(),
                2,
                &[
                    (destination.as_ptr(), &updated[..], &[2..5][..]),
                    (destination.as_ptr(), &other[..], &[11..13][..]),
                ],
            )
            .unwrap();
            wait(&pending);
            drop(pending);
            let mut commands = ComputeCommands::create(device.as_ptr()).unwrap();
            commands.copy_buffer_region(readback.as_ptr(), 0, destination.as_ptr(), 0, 16);
            let list = commands.close().unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            let live =
                std::mem::ManuallyDrop::new((device, queue, destination, readback, list, fence));
            execute_compute_lists(live.1.as_ptr(), &[&live.4]).unwrap();
            assert_eq!(live.5.signal_on(live.1.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while live.5.completed_value() < 1 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(live.5.completed_value(), 1);
            let live = std::mem::ManuallyDrop::into_inner(live);
            let mut actual = [0; 16];
            live.3.readback(0, &mut actual).unwrap();
            let mut expected = initial;
            expected[2..5].fill(0x77);
            expected[11..13].fill(0x55);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    #[ignore = "requires a working local D3D12 adapter and driver"]
    fn upload_fence_orders_cross_queue_reader() {
        use super::super::super::{
            create_native_device11,
            queue::{XboxQueueDesc, create_native_queue_x},
        };
        use std::ptr::null_mut;
        use std::time::{Duration, Instant};

        unsafe {
            let mut out = null_mut();
            let hr = create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let make_queue = |pipe| {
                let mut out = null_mut();
                let hr = create_native_queue_x(
                    device.as_ptr(),
                    XboxQueueDesc {
                        kind: 2,
                        flags: 0,
                        engine_or_pipe: pipe,
                        queue: 0,
                    },
                    &mut out,
                );
                OwnedInterface::from_output(hr, out).unwrap()
            };
            let producer = make_queue(1);
            let consumer = make_queue(2);
            let destination =
                NativeBuffer::create(device.as_ptr(), 32, BufferMemory::Default).unwrap();
            let readback =
                NativeBuffer::create(device.as_ptr(), 32, BufferMemory::Readback).unwrap();
            let expected = [0x53; 32];
            let upload = submit(
                device.as_ptr(),
                producer.as_ptr(),
                destination.as_ptr(),
                &expected,
                &[0..32],
            )
            .unwrap();
            assert_eq!(upload.wait_on(consumer.as_ptr()), 0);
            let mut commands = ComputeCommands::create(device.as_ptr()).unwrap();
            commands.copy_buffer_region(readback.as_ptr(), 0, destination.as_ptr(), 0, 32);
            let list = commands.close().unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            let live = std::mem::ManuallyDrop::new((
                device,
                producer,
                consumer,
                destination,
                readback,
                upload,
                list,
                fence,
            ));
            execute_compute_lists(live.2.as_ptr(), &[&live.6]).unwrap();
            assert_eq!(live.7.signal_on(live.2.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while live.7.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(live.7.completed_value(), 1);
            let live = std::mem::ManuallyDrop::into_inner(live);
            assert!(live.5.completed().unwrap());
            let mut actual = [0; 32];
            live.4.readback(0, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
    }
}
