//! Native DirectStorage export tests using only an independent fixture.
use super::*;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use unvi_graphics::d3d12::{
    buffers::{BufferMemory, NativeBuffer},
    commands::{ComputeCommands, execute_compute_lists},
    create_native_device11,
};
use unvi_xbox::{com::Guid, native_dstorage::linear::LinearRequest};

struct Interface(*mut c_void);

impl Drop for Interface {
    fn drop(&mut self) {
        unsafe {
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(slot(self.0, 2));
            release(self.0);
        }
    }
}

unsafe fn slot(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}

#[track_caller]
fn check(hr: HResult) {
    assert_eq!(hr, 0, "native call failed: {hr:#010x}");
}

#[test]
#[ignore = "requires the official DirectStorage DLLs and GDeflate fixture"]
fn native_buffer_exports_roundtrip() {
    let path = std::path::PathBuf::from(
        std::env::var_os("UNVI_TEST_GDEFLATE_FIXTURE").expect("fixture path"),
    );
    let packed = std::fs::read(&path).unwrap();
    let decoded: Vec<u8> = (0..65536u32).map(|i| ((i * 31) ^ (i >> 8)) as u8).collect();
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut out = null_mut();
        check(__unvi_dstorage_DStorageGetFactory(
            &Guid::new(
                0x6924ea0c,
                0xc3cd,
                0x4826,
                [0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1],
            ),
            &mut out,
        ));
        let factory = Interface(out);
        assert_eq!(
            __unvi_dstorage_OpenWindowsFile(factory.0, [0u16].as_ptr(), &mut out),
            0x80070057u32 as i32
        );
        assert!(out.is_null());
        check(__unvi_dstorage_OpenWindowsFile(
            factory.0,
            wide.as_ptr(),
            &mut out,
        ));
        let file = Interface(out);
        check(create_native_device11(null_mut(), &mut out));
        let device = Interface(out);
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(device.0, 8));
        check(create_queue(
            device.0,
            &[2, 0, 0, 0],
            &Guid::new(
                0x0ec870a6,
                0x5d7e,
                0x4c22,
                [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            ),
            &mut out,
        ));
        let gpu_queue = Interface(out);
        let create_fence: unsafe extern "system" fn(
            *mut c_void,
            u64,
            u32,
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(device.0, 36));
        for memory in [false, true] {
            for compression in [0, 1] {
                let expected = if compression == 1 { &decoded } else { &packed };
                let offset = 4096u64;
                let gpu = NativeBuffer::create(
                    device.0,
                    offset as usize + expected.len(),
                    BufferMemory::Default,
                )
                .unwrap();
                let readback =
                    NativeBuffer::create(device.0, expected.len(), BufferMemory::Readback).unwrap();
                check(__unvi_dstorage_CreateWindowsDeviceQueue(
                    factory.0,
                    u64::from(memory),
                    128,
                    0,
                    null(),
                    device.0,
                    &mut out,
                ));
                let queue = Interface(out);
                check(__unvi_dstorage_CreateWindowsStatusArray(
                    factory.0,
                    1,
                    null(),
                    &mut out,
                ));
                let status = Interface(out);
                check(create_fence(
                    device.0,
                    0,
                    0,
                    &Guid::new(
                        0x0a753dcf,
                        0xc4d8,
                        0x4b91,
                        [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76],
                    ),
                    &mut out,
                ));
                let fence = Interface(out);
                let input = LinearRequest {
                    options: if memory { 1 << 22 } else { 0 },
                    source: if memory {
                        packed.as_ptr().cast()
                    } else {
                        file.0.cast_const()
                    },
                    file_offset: 0,
                    source_size: packed.len().try_into().unwrap(),
                    destination: gpu.as_ptr(),
                    destination_size: expected.len().try_into().unwrap(),
                    cancellation_tag: 17,
                    name: null(),
                };
                assert_eq!(
                    __unvi_dstorage_EnqueueWindowsBufferRequest(
                        queue.0,
                        &input,
                        offset + 1,
                        compression
                    ),
                    0x80070057u32 as i32
                );
                assert_eq!(
                    __unvi_dstorage_EnqueueWindowsBufferRequest(
                        queue.0,
                        &input,
                        u64::MAX,
                        compression
                    ),
                    0x80070057u32 as i32
                );
                check(__unvi_dstorage_EnqueueWindowsBufferRequest(
                    queue.0,
                    &input,
                    offset,
                    compression,
                ));
                let enqueue_status: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
                    std::mem::transmute(slot(queue.0, 4));
                let enqueue_signal: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) =
                    std::mem::transmute(slot(queue.0, 5));
                let submit: unsafe extern "system" fn(*mut c_void) =
                    std::mem::transmute(slot(queue.0, 6));
                let close: unsafe extern "system" fn(*mut c_void) =
                    std::mem::transmute(slot(queue.0, 8));
                let complete: unsafe extern "system" fn(*mut c_void, u32) -> bool =
                    std::mem::transmute(slot(status.0, 3));
                let result: unsafe extern "system" fn(*mut c_void, u32) -> HResult =
                    std::mem::transmute(slot(status.0, 4));
                let completed: unsafe extern "system" fn(*mut c_void) -> u64 =
                    std::mem::transmute(slot(fence.0, 8));
                let wait: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HResult =
                    std::mem::transmute(slot(gpu_queue.0, 15));
                let signal: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HResult =
                    std::mem::transmute(slot(gpu_queue.0, 14));
                enqueue_status(queue.0, status.0, 0);
                enqueue_signal(queue.0, fence.0, 1);
                submit(queue.0);
                let start = Instant::now();
                while (!complete(status.0, 0) || completed(fence.0) == 0)
                    && start.elapsed() < Duration::from_secs(15)
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                close(queue.0);
                assert!(complete(status.0, 0));
                assert_eq!(completed(fence.0), 1);
                check(result(status.0, 0));
                check(wait(gpu_queue.0, fence.0, 1));
                let mut commands = ComputeCommands::create(device.0).unwrap();
                commands.copy_buffer_region(
                    readback.as_ptr(),
                    0,
                    gpu.as_ptr(),
                    offset,
                    expected.len() as u64,
                );
                let commands = commands.close().unwrap();
                execute_compute_lists(gpu_queue.0, &[&commands]).unwrap();
                check(signal(gpu_queue.0, fence.0, 2));
                let start = Instant::now();
                while completed(fence.0) < 2 && start.elapsed() < Duration::from_secs(15) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(completed(fence.0), 2);
                let mut actual = vec![0; expected.len()];
                readback.readback(0, &mut actual).unwrap();
                assert_eq!(&actual, expected);
                println!(
                    "Native export buffer readback: memory={memory}, compression={compression}, offset={offset}, bytes={}",
                    actual.len()
                );
            }
        }
        let close_file: unsafe extern "system" fn(*mut c_void) =
            std::mem::transmute(slot(file.0, 3));
        close_file(file.0);
    }
}

#[test]
#[ignore = "requires official DirectStorage DLLs and fixture"]
fn native_observed_memory_completion() {
    use unvi_graphics::d3d12::memory_observer::{EventKind, take_events};
    let path = std::path::PathBuf::from(
        std::env::var_os("UNVI_TEST_GDEFLATE_FIXTURE").expect("fixture path"),
    );
    let packed = std::fs::read(&path).unwrap();
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let expected: Vec<u8> = (0..65536u32).map(|i| ((i * 31) ^ (i >> 8)) as u8).collect();
    let mut actual = vec![0xA5; expected.len()];
    let address = actual.as_mut_ptr() as usize;
    unsafe {
        let mut out = null_mut();
        check(__unvi_dstorage_DStorageGetFactory(
            &Guid::new(
                0x6924ea0c,
                0xc3cd,
                0x4826,
                [0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1],
            ),
            &mut out,
        ));
        let factory = Interface(out);
        check(__unvi_dstorage_OpenWindowsFile(
            factory.0,
            wide.as_ptr(),
            &mut out,
        ));
        let file = Interface(out);
        let mut request = LinearRequest {
            options: 0,
            source: file.0.cast_const(),
            file_offset: packed.len() as u64 + 4096,
            source_size: packed.len() as u32,
            destination: actual.as_mut_ptr().cast(),
            destination_size: expected.len() as u32,
            cancellation_tag: 19,
            name: null(),
        };
        take_events();
        let failure = __unvi_dstorage_ReadWindowsObservedMemory(factory.0, &request, 1, 15000);
        assert!(failure < 0, "invalid file range unexpectedly succeeded");
        assert!(actual.iter().all(|&byte| byte == 0xA5));
        assert!(
            !take_events()
                .events
                .iter()
                .any(|e| e.address == address && e.kind == EventKind::WriteCompleted)
        );
        request.file_offset = 0;
        check(__unvi_dstorage_ReadWindowsObservedMemory(
            factory.0, &request, 1, 15000,
        ));
        assert_eq!(actual, expected);
        let events = take_events().events;
        let writes: Vec<_> = events
            .iter()
            .filter(|e| e.address == address && e.size == expected.len())
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            writes,
            [
                EventKind::WriteBegin,
                EventKind::WriteCompleted,
                EventKind::WriteEnd
            ]
        );
        let close: unsafe extern "system" fn(*mut c_void) = std::mem::transmute(slot(file.0, 3));
        close(file.0);
        println!(
            "Native observed memory: failure={failure:#010x}, destination preserved; {} bytes published after success",
            actual.len()
        );
    }
}

#[repr(C)]
struct TextureDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    layers: u16,
    mips: u16,
    format: u32,
    samples: u32,
    quality: u32,
    layout: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Footprint {
    offset: u64,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    pitch: u32,
}

#[repr(C)]
struct Location {
    resource: *mut c_void,
    kind: u32,
    data: Footprint,
}

#[repr(C)]
struct Transition {
    kind: u32,
    flags: u32,
    resource: *mut c_void,
    subresource: u32,
    before: u32,
    after: u32,
}

#[test]
#[ignore = "requires DirectStorage DLLs and a native D3D12 adapter"]
fn native_texture_ranges_roundtrip() {
    unsafe {
        let mut out = null_mut();
        check(__unvi_dstorage_DStorageGetFactory(
            &Guid::new(
                0x6924ea0c,
                0xc3cd,
                0x4826,
                [0xb1, 0x0a, 0xf6, 0x4f, 0x4e, 0xd9, 0x27, 0xc1],
            ),
            &mut out,
        ));
        let factory = Interface(out);
        check(create_native_device11(null_mut(), &mut out));
        let device = Interface(out);
        let d = device.0;
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(d, 8));
        check(create_queue(
            d,
            &[0; 4],
            &Guid::new(
                0x0ec870a6,
                0x5d7e,
                0x4c22,
                [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            ),
            &mut out,
        ));
        let gpu_queue = Interface(out);
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const TextureDesc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(d, 27));
        let footprints: unsafe extern "system" fn(
            *mut c_void,
            *const TextureDesc,
            u32,
            u32,
            u64,
            *mut Footprint,
            *mut u32,
            *mut u64,
            *mut u64,
        ) = std::mem::transmute(slot(d, 38));
        let create_allocator: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(d, 9));
        let create_list: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut c_void,
            *mut c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(d, 12));
        let create_fence: unsafe extern "system" fn(
            *mut c_void,
            u64,
            u32,
            *const Guid,
            *mut *mut c_void,
        ) -> HResult = std::mem::transmute(slot(d, 36));
        let packed =
            std::fs::read(std::env::var_os("UNVI_TEST_GDEFLATE_FIXTURE").expect("fixture path"))
                .unwrap();
        for format in [28, 71, 83, 98] {
            let compressed = format == 28;
            let (width, height, layers, mips, first, count) = if compressed {
                (64, 256, 1, 1, 0, 1)
            } else {
                (8, 8, 2, 2, 1, 3)
            };
            let desc = TextureDesc {
                dimension: 3,
                alignment: 0,
                width,
                height,
                layers,
                mips,
                format,
                samples: 1,
                quality: 0,
                layout: 0,
                flags: 0,
            };
            check(create_resource(
                d,
                &[1, 0, 0, 1, 1],
                0,
                &desc,
                0,
                null(),
                &Guid::new(
                    0x696442be,
                    0xa72e,
                    0x4059,
                    [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
                ),
                &mut out,
            ));
            let texture = Interface(out);
            let mut layouts = vec![Footprint::default(); count as usize];
            let mut rows = vec![0u32; count as usize];
            let mut row_bytes = vec![0u64; count as usize];
            let mut total = 0u64;
            footprints(
                d,
                &desc,
                first,
                count,
                0,
                layouts.as_mut_ptr(),
                rows.as_mut_ptr(),
                row_bytes.as_mut_ptr(),
                &mut total,
            );
            assert!(total > 0 && total <= 65536);
            let expected: Vec<u8> = (0..total as u32)
                .map(|i| ((i * 31) ^ (i >> 8)) as u8)
                .collect();
            let payload = if compressed { &packed } else { &expected };
            let readback = NativeBuffer::create(d, total as usize, BufferMemory::Readback).unwrap();
            check(__unvi_dstorage_CreateWindowsDeviceQueue(
                factory.0,
                1,
                128,
                0,
                null(),
                d,
                &mut out,
            ));
            let queue = Interface(out);
            check(__unvi_dstorage_CreateWindowsStatusArray(
                factory.0,
                1,
                null(),
                &mut out,
            ));
            let status = Interface(out);
            check(create_fence(
                d,
                0,
                0,
                &Guid::new(
                    0x0a753dcf,
                    0xc4d8,
                    0x4b91,
                    [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76],
                ),
                &mut out,
            ));
            let fence = Interface(out);
            let mut input = LinearRequest {
                options: 1 << 22,
                source: payload.as_ptr().cast(),
                file_offset: 0,
                source_size: payload.len() as u32,
                destination: texture.0,
                destination_size: total as u32,
                cancellation_tag: 17,
                name: null(),
            };
            let compression = u32::from(compressed);
            assert_eq!(
                __unvi_dstorage_EnqueueWindowsTextureRange(
                    queue.0,
                    d,
                    &input,
                    first,
                    count + 1,
                    compression
                ),
                0x80070057u32 as i32
            );
            input.destination_size -= 1;
            assert_eq!(
                __unvi_dstorage_EnqueueWindowsTextureRange(
                    queue.0,
                    d,
                    &input,
                    first,
                    count,
                    compression
                ),
                0x80070057u32 as i32
            );
            input.destination_size += 1;
            check(__unvi_dstorage_EnqueueWindowsTextureRange(
                queue.0,
                d,
                &input,
                first,
                count,
                compression,
            ));
            let enqueue_status: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
                std::mem::transmute(slot(queue.0, 4));
            let enqueue_signal: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) =
                std::mem::transmute(slot(queue.0, 5));
            let submit: unsafe extern "system" fn(*mut c_void) =
                std::mem::transmute(slot(queue.0, 6));
            let close: unsafe extern "system" fn(*mut c_void) =
                std::mem::transmute(slot(queue.0, 8));
            let result: unsafe extern "system" fn(*mut c_void, u32) -> HResult =
                std::mem::transmute(slot(status.0, 4));
            let completed: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(slot(fence.0, 8));
            let wait: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HResult =
                std::mem::transmute(slot(gpu_queue.0, 15));
            let signal: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HResult =
                std::mem::transmute(slot(gpu_queue.0, 14));
            enqueue_status(queue.0, status.0, 0);
            enqueue_signal(queue.0, fence.0, 1);
            submit(queue.0);
            let start = Instant::now();
            while completed(fence.0) == 0 && start.elapsed() < Duration::from_secs(15) {
                std::thread::sleep(Duration::from_millis(1));
            }
            close(queue.0);
            assert_eq!(completed(fence.0), 1);
            check(result(status.0, 0));
            check(wait(gpu_queue.0, fence.0, 1));
            check(create_allocator(
                d,
                0,
                &Guid::new(
                    0x6102dee4,
                    0xaf59,
                    0x4b09,
                    [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
                ),
                &mut out,
            ));
            let allocator = Interface(out);
            check(create_list(
                d,
                0,
                0,
                allocator.0,
                null_mut(),
                &Guid::new(
                    0x5b160d0f,
                    0xac1b,
                    0x4185,
                    [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
                ),
                &mut out,
            ));
            let list = Interface(out);
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(slot(list.0, 26));
            let copy: unsafe extern "system" fn(
                *mut c_void,
                *const Location,
                u32,
                u32,
                u32,
                *const Location,
                *const c_void,
            ) = std::mem::transmute(slot(list.0, 16));
            for (index, layout) in layouts.iter().enumerate() {
                barrier(
                    list.0,
                    1,
                    &Transition {
                        kind: 0,
                        flags: 0,
                        resource: texture.0,
                        subresource: first + index as u32,
                        before: 0,
                        after: 0x800,
                    },
                );
                copy(
                    list.0,
                    &Location {
                        resource: readback.as_ptr(),
                        kind: 1,
                        data: *layout,
                    },
                    0,
                    0,
                    0,
                    &Location {
                        resource: texture.0,
                        kind: 0,
                        data: Footprint {
                            offset: u64::from(first) + index as u64,
                            ..Footprint::default()
                        },
                    },
                    null(),
                );
            }
            let close_list: unsafe extern "system" fn(*mut c_void) -> HResult =
                std::mem::transmute(slot(list.0, 9));
            check(close_list(list.0));
            let execute: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
                std::mem::transmute(slot(gpu_queue.0, 10));
            execute(gpu_queue.0, 1, &list.0);
            check(signal(gpu_queue.0, fence.0, 2));
            let start = Instant::now();
            while completed(fence.0) < 2 && start.elapsed() < Duration::from_secs(15) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(completed(fence.0), 2);
            let mut actual = vec![0; expected.len()];
            readback.readback(0, &mut actual).unwrap();
            let mut verified = 0;
            for ((layout, rows), bytes) in layouts.iter().zip(rows).zip(row_bytes) {
                for row in 0..rows as usize {
                    let start = layout.offset as usize + row * layout.pitch as usize;
                    let end = start + bytes as usize;
                    assert_eq!(
                        &actual[start..end],
                        &expected[start..end],
                        "format={format} offset={start}"
                    );
                    verified += bytes;
                }
            }
            println!(
                "Native texture: format={format}, first={first}, count={count}, GDeflate={compressed}, footprint={total}, verified={verified}"
            );
        }
    }
}
