//! Physical test of separate native depth and scalar UAV resources.
use super::{
    Guid,
    buffers::{BufferMemory, NativeBuffer},
    com::OwnedInterface,
    commands::{ComputeCommands, execute_compute_lists},
    create_native_device11,
    fence::NativeFence,
    serialize_versioned_root_signature,
};
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::core::HRESULT;

use super::native_depth_restore;

fn expected(x: usize, y: usize) -> (f32, u8) {
    match (x < 4, y < 4) {
        (true, true) => (0.125, 17),
        (false, true) => (0.375, 91),
        (true, false) => (0.625, 143),
        (false, false) => (0.75, 239),
    }
}

const RESOURCE: Guid = Guid {
    data1: 0x696442be,
    data2: 0xa72e,
    data3: 0x4059,
    data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
};
const ROOT: Guid = Guid {
    data1: 0xc54a6b66,
    data2: 0x72df,
    data3: 0x4ee8,
    data4: [0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14],
};
const PSO: Guid = Guid {
    data1: 0x765a30f3,
    data2: 0xf624,
    data3: 0x4c6f,
    data4: [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
};
const HEAP: Guid = Guid {
    data1: 0x8efb471d,
    data2: 0x616c,
    data3: 0x4f49,
    data4: [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
};
const QUEUE: Guid = Guid {
    data1: 0x0ec870a6,
    data2: 0x5d7e,
    data3: 0x4c22,
    data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
};
const CS: &[u8] = include_bytes!("../../../unvi-shaders/src/native_depth_copy.dxil");

#[repr(C)]
struct Desc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    array: u16,
    mips: u16,
    format: u32,
    samples: u32,
    quality: u32,
    layout: u32,
    flags: u32,
}
#[repr(C)]
struct Range {
    kind: u32,
    count: u32,
    register: u32,
    space: u32,
    offset: u32,
}
#[repr(C)]
struct Parameter {
    kind: u32,
    pad: u32,
    count: u32,
    ranges: *const Range,
    visibility: u32,
}
#[repr(C)]
struct RootDesc {
    version: u32,
    pad: u32,
    count: u32,
    params: *const Parameter,
    sampler_count: u32,
    samplers: *const c_void,
    flags: u32,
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
#[repr(C)]
#[derive(Clone, Copy)]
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
const _: () = assert!(
    std::mem::size_of::<Desc>() == 56
        && std::mem::size_of::<Parameter>() == 32
        && std::mem::size_of::<RootDesc>() == 48
        && std::mem::size_of::<Transition>() == 32
        && std::mem::size_of::<Location>() == 48
);

unsafe fn slot(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn variable_size_cbv_snapshot_shader_readback() {
    cbv_snapshot_shader_readback(false);
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn cbv_mirror_copy_shader_readback() {
    cbv_snapshot_shader_readback(true);
}

fn cbv_snapshot_shader_readback(copy_mirror: bool) {
    use super::native_clear_data::{after_submit, discard_list, snapshot_constant};
    let code = include_bytes!("cbv_readback_test.dxil");
    let root_code = include_bytes!("cbv_readback_test.rootsig");
    unsafe {
        let mut out = null_mut();
        let device =
            OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let queue =
            OwnedInterface::from_output(create_queue(d, &[0; 4], &QUEUE, &mut out), out).unwrap();
        let create_root: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const u8,
            usize,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 16));
        let root = OwnedInterface::from_output(
            create_root(d, 0, root_code.as_ptr(), root_code.len(), &ROOT, &mut out),
            out,
        )
        .unwrap();
        let create_pso: unsafe extern "system" fn(
            *mut c_void,
            *const u64,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 11));
        let desc = [
            root.as_ptr() as u64,
            code.as_ptr() as u64,
            code.len() as u64,
            0,
            0,
            0,
            0,
        ];
        let pso =
            OwnedInterface::from_output(create_pso(d, desc.as_ptr(), &PSO, &mut out), out).unwrap();
        let create_heap: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 14));
        let heap = OwnedInterface::from_output(
            create_heap(
                d,
                &[0, if copy_mirror { 2 } else { 1 }, 1, 0],
                &HEAP,
                &mut out,
            ),
            out,
        )
        .unwrap();
        let mirror = copy_mirror.then(|| {
            OwnedInterface::from_output(create_heap(d, &[0, 2, 0, 0], &HEAP, &mut out), out)
                .unwrap()
        });
        let handle = |heap: *mut c_void, index| {
            let get: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                std::mem::transmute(slot(heap, index));
            let mut value = 0;
            get(heap, &mut value);
            value
        };
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const Desc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 27));
        let desc = Desc {
            dimension: 1,
            alignment: 0,
            width: 32,
            height: 1,
            array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            quality: 0,
            layout: 1,
            flags: 4,
        };
        let output = OwnedInterface::from_output(
            create_resource(
                d,
                &[1, 0, 0, 1, 1],
                0,
                &desc,
                8,
                null(),
                &RESOURCE,
                &mut out,
            ),
            out,
        )
        .unwrap();
        let readback = NativeBuffer::create(d, 32, BufferMemory::Readback).unwrap();
        let mut list = ComputeCommands::create_for_kind(d, 0).unwrap();
        let l = list.as_ptr();
        let data: Vec<u8> = (0..2704usize)
            .map(|i| (i.wrapping_mul(17) ^ (i >> 4)) as u8)
            .collect();
        let cpu = handle(heap.as_ptr(), 9);
        let (address, size) = snapshot_constant(d, l, cpu, &data).unwrap();
        assert_eq!(size, 2816);
        assert!(snapshot_constant(d, l, cpu, &data).is_err());
        let create_cbv: unsafe extern "system" fn(*mut c_void, *const [u64; 2], u64) =
            std::mem::transmute(slot(d, 17));
        let mut gpu = handle(heap.as_ptr(), 10);
        if let Some(mirror) = &mirror {
            let increment: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
                std::mem::transmute(slot(d, 15));
            let increment = increment(d, 0);
            super::xbox_descriptors::test_copy_cbv_through_mirror(
                d,
                cpu,
                handle(mirror.as_ptr(), 9),
                increment,
                address,
                size,
            );
            gpu += u64::from(increment);
        } else {
            create_cbv(d, &[address, u64::from(size)], cpu);
        }
        let set_pso: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(slot(l, 25));
        let set_root: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(slot(l, 29));
        let set_heap: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
            std::mem::transmute(slot(l, 28));
        let table: unsafe extern "system" fn(*mut c_void, u32, u64) =
            std::mem::transmute(slot(l, 31));
        let uav: unsafe extern "system" fn(*mut c_void, u32, u64) =
            std::mem::transmute(slot(l, 41));
        let get_va: unsafe extern "system" fn(*mut c_void) -> u64 =
            std::mem::transmute(slot(output.as_ptr(), 11));
        let dispatch: unsafe extern "system" fn(*mut c_void, u32, u32, u32) =
            std::mem::transmute(slot(l, 14));
        set_pso(l, pso.as_ptr());
        set_root(l, root.as_ptr());
        set_heap(l, 1, &heap.as_ptr());
        table(l, 0, gpu);
        uav(l, 1, get_va(output.as_ptr()));
        dispatch(l, 1, 1, 1);
        let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
            std::mem::transmute(slot(l, 26));
        barrier(
            l,
            1,
            &Transition {
                kind: 0,
                flags: 0,
                resource: output.as_ptr(),
                subresource: u32::MAX,
                before: 8,
                after: 0x800,
            },
        );
        list.copy_buffer_region(readback.as_ptr(), 0, output.as_ptr(), 0, 32);
        let list = list.close().unwrap();
        let fence = NativeFence::create(d, 0, 0).unwrap();
        execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
        after_submit(d, queue.as_ptr(), &[l]).unwrap();
        discard_list(l as usize);
        assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fence.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fence.completed_value(), 1);
        let mut actual = [0; 32];
        readback.readback(0, &mut actual).unwrap();
        assert_eq!(&actual[..16], &data[..16]);
        assert_eq!(&actual[16..], &data[2688..]);
    }
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn shadow_texture_upload_gpu_readback() {
    use super::{texture_map, texture_upload::record_rgba8_readback};
    unsafe {
        let mut out = null_mut();
        let device =
            OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let queue =
            OwnedInterface::from_output(create_queue(d, &[0; 4], &QUEUE, &mut out), out).unwrap();
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const Desc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 27));
        let desc = Desc {
            dimension: 3,
            alignment: 0,
            width: 64,
            height: 2,
            array: 1,
            mips: 1,
            format: 28,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 0,
        };
        let texture = OwnedInterface::from_output(
            create_resource(
                d,
                &[1, 0, 0, 1, 1],
                0,
                &desc,
                0x400,
                null(),
                &RESOURCE,
                &mut out,
            ),
            out,
        )
        .unwrap();
        let resource = texture.as_ptr();
        let expected: Vec<u8> = (0..512usize).map(|i| (i ^ (i >> 3)) as u8).collect();
        let memory = texture_map::map(
            resource as usize,
            0,
            Some(texture_map::Range {
                begin: 0,
                end: expected.len(),
            }),
            None,
        )
        .unwrap();
        std::ptr::copy_nonoverlapping(expected.as_ptr(), memory.cast::<u8>(), expected.len());
        assert!(texture_map::unmap(resource as usize, 0));
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        let list = ComputeCommands::create_for_kind(d, 0).unwrap();
        let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
            std::mem::transmute(slot(list.as_ptr(), 26));
        barrier(
            list.as_ptr(),
            1,
            &Transition {
                kind: 0,
                flags: 0,
                resource,
                subresource: 0,
                before: 0x400,
                after: 0x800,
            },
        );
        let sample = record_rgba8_readback(d, list.as_ptr(), resource).unwrap();
        let list = list.close().unwrap();
        let fence = NativeFence::create(d, 0, 0).unwrap();
        execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
        assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fence.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fence.completed_value(), 1);
        let hash = expected.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(
            sample.inspect().unwrap(),
            (expected[..4].try_into().unwrap(), false, hash)
        );
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        texture_map::forget(resource as usize);
    }
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn shadow_bc_array_mips_gpu_readback() {
    use super::texture_map;
    unsafe {
        let mut out = null_mut();
        let device =
            OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let queue =
            OwnedInterface::from_output(create_queue(d, &[0; 4], &QUEUE, &mut out), out).unwrap();
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const Desc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 27));
        let footprints: unsafe extern "system" fn(
            *mut c_void,
            *const Desc,
            u32,
            u32,
            u64,
            *mut Footprint,
            *mut u32,
            *mut u64,
            *mut u64,
        ) = std::mem::transmute(slot(d, 38));
        for format in [71, 83, 98] {
            let desc = Desc {
                dimension: 3,
                alignment: 0,
                width: 8,
                height: 8,
                array: 2,
                mips: 2,
                format,
                samples: 1,
                quality: 0,
                layout: 0,
                flags: 0,
            };
            let texture = OwnedInterface::from_output(
                create_resource(
                    d,
                    &[1, 0, 0, 1, 1],
                    0,
                    &desc,
                    0x400,
                    null(),
                    &RESOURCE,
                    &mut out,
                ),
                out,
            )
            .unwrap();
            let resource = texture.as_ptr();
            let mut layouts = [Footprint {
                offset: 0,
                format: 0,
                width: 0,
                height: 0,
                depth: 0,
                pitch: 0,
            }; 4];
            let mut rows = [0u32; 4];
            let mut row_bytes = [0u64; 4];
            let mut total = 0u64;
            footprints(
                d,
                &desc,
                0,
                4,
                0,
                layouts.as_mut_ptr(),
                rows.as_mut_ptr(),
                row_bytes.as_mut_ptr(),
                &mut total,
            );
            assert!(total > 0 && total < 65536);
            let mut expected = vec![0u8; total as usize];
            let ranges: Vec<_> = layouts
                .iter()
                .zip(rows)
                .zip(row_bytes)
                .flat_map(|((layout, rows), bytes)| {
                    (0..rows as usize).map(move |row| {
                        let start = layout.offset as usize + row * layout.pitch as usize;
                        start..start + bytes as usize
                    })
                })
                .collect();
            for (index, range) in ranges.iter().enumerate() {
                for (byte, value) in expected[range.clone()].iter_mut().enumerate() {
                    *value = (format as usize + index * 31 + byte * 7) as u8;
                }
            }
            let address =
                texture_map::texture_address(resource as usize, expected.len(), None).unwrap();
            std::ptr::copy_nonoverlapping(expected.as_ptr(), address as *mut u8, expected.len());
            // Simulate a completed tracked write invisible to the local write watch.
            assert!(texture_map::reset_test_write_watch(resource as usize));
            super::memory_observer::record_write_completed(address as usize, expected.len(), 0);
            texture_map::flush(d, queue.as_ptr(), 0).unwrap();
            let readback = NativeBuffer::create(d, expected.len(), BufferMemory::Readback).unwrap();
            let commands = ComputeCommands::create_for_kind(d, 0).unwrap();
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(slot(commands.as_ptr(), 26));
            barrier(
                commands.as_ptr(),
                1,
                &Transition {
                    kind: 0,
                    flags: 0,
                    resource,
                    subresource: u32::MAX,
                    before: 0x400,
                    after: 0x800,
                },
            );
            let copy: unsafe extern "system" fn(
                *mut c_void,
                *const Location,
                u32,
                u32,
                u32,
                *const Location,
                *const c_void,
            ) = std::mem::transmute(slot(commands.as_ptr(), 16));
            for (index, layout) in layouts.iter().enumerate() {
                let source = Location {
                    resource,
                    kind: 0,
                    data: Footprint {
                        offset: index as u64,
                        ..*layout
                    },
                };
                let dest = Location {
                    resource: readback.as_ptr(),
                    kind: 1,
                    data: *layout,
                };
                copy(commands.as_ptr(), &dest, 0, 0, 0, &source, null());
            }
            let list = commands.close().unwrap();
            let fence = NativeFence::create(d, 0, 0).unwrap();
            execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
            assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while fence.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(fence.completed_value(), 1);
            let mut actual = vec![0; expected.len()];
            readback.readback(0, &mut actual).unwrap();
            for range in ranges {
                assert_eq!(&actual[range.clone()], &expected[range], "format {format}");
            }
            texture_map::flush(d, queue.as_ptr(), 0).unwrap();
            texture_map::forget(resource as usize);
        }
    }
}

/// The v404 buffers: DEFAULT, UAV, mapped by the title. The shadow reaches the
/// native buffer at the next flush, byte for byte.
#[test]
#[ignore = "requires a native D3D12 adapter"]
fn shadow_buffer_upload_gpu_readback() {
    use super::texture_map;
    unsafe {
        let mut out = null_mut();
        let device =
            OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let queue =
            OwnedInterface::from_output(create_queue(d, &[0; 4], &QUEUE, &mut out), out).unwrap();
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const Desc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 27));
        let size = 27440usize;
        let desc = Desc {
            dimension: 1,
            alignment: 0,
            width: size as u64,
            height: 1,
            array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            quality: 0,
            layout: 1,
            flags: 4,
        };
        let buffer = OwnedInterface::from_output(
            create_resource(
                d,
                &[1, 0, 0, 1, 1],
                0,
                &desc,
                0,
                null(),
                &RESOURCE,
                &mut out,
            ),
            out,
        )
        .unwrap();
        let resource = buffer.as_ptr();
        let memory = texture_map::map_buffer(resource as usize, size)
            .unwrap()
            .cast::<u8>();
        let expected: Vec<u8> = (0..size).map(|i| (i * 13 ^ i >> 7) as u8).collect();
        std::ptr::copy_nonoverlapping(expected.as_ptr(), memory, size);
        assert!(texture_map::unmap(resource as usize, 0));
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        let readback = NativeBuffer::create(d, size, BufferMemory::Readback).unwrap();
        let commands = ComputeCommands::create_for_kind(d, 0).unwrap();
        let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64) =
            std::mem::transmute(slot(commands.as_ptr(), 15));
        copy(
            commands.as_ptr(),
            readback.as_ptr(),
            0,
            resource,
            0,
            size as u64,
        );
        let list = commands.close().unwrap();
        let fence = NativeFence::create(d, 0, 0).unwrap();
        execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
        assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fence.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fence.completed_value(), 1);
        let mut actual = vec![0; size];
        readback.readback(0, &mut actual).unwrap();
        assert_eq!(actual, expected);
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        texture_map::forget(resource as usize);
    }
}

/// The v401 texture: R32_FLOAT 128x72 with 7 mips that the title writes in the
/// console's linear layout (`0x100`), mip 0 last; every mip must land in place.
#[test]
#[ignore = "requires a native D3D12 adapter"]
fn shadow_title_layout_mips_gpu_readback() {
    use super::texture_map;
    unsafe {
        let mut out = null_mut();
        let device =
            OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let queue =
            OwnedInterface::from_output(create_queue(d, &[0; 4], &QUEUE, &mut out), out).unwrap();
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const Desc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 27));
        let footprints: unsafe extern "system" fn(
            *mut c_void,
            *const Desc,
            u32,
            u32,
            u64,
            *mut Footprint,
            *mut u32,
            *mut u64,
            *mut u64,
        ) = std::mem::transmute(slot(d, 38));
        let desc = Desc {
            dimension: 3,
            alignment: 0,
            width: 128,
            height: 72,
            array: 1,
            mips: 7,
            format: 41,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 0,
        };
        let title = unvi_xg::xg::texture(&unvi_xg::ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 128,
            height: 72,
            depth_or_array: 1,
            mips: 7,
            format: 41,
            samples: 1,
            quality: 0,
            layout: 0x100,
            flags: 0,
        })
        .unwrap()
        .planes
        .remove(0)
        .layout;
        let texture = OwnedInterface::from_output(
            create_resource(
                d,
                &[1, 0, 0, 1, 1],
                0,
                &desc,
                0x400,
                null(),
                &RESOURCE,
                &mut out,
            ),
            out,
        )
        .unwrap();
        let resource = texture.as_ptr();
        let size = title.size as usize;
        let memory = texture_map::map(
            resource as usize,
            0,
            Some(texture_map::Range {
                begin: 18688,
                end: size,
            }),
            Some(title.clone()),
        )
        .unwrap()
        .cast::<u8>();
        let shadow = std::slice::from_raw_parts_mut(memory, size);
        for (index, byte) in shadow.iter_mut().enumerate() {
            *byte = (index * 7 ^ index >> 9) as u8;
        }
        assert!(texture_map::unmap(resource as usize, 0));
        let mut layouts = [Footprint {
            offset: 0,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            pitch: 0,
        }; 7];
        let mut rows = [0u32; 7];
        let mut row_bytes = [0u64; 7];
        let mut total = 0u64;
        footprints(
            d,
            &desc,
            0,
            7,
            0,
            layouts.as_mut_ptr(),
            rows.as_mut_ptr(),
            row_bytes.as_mut_ptr(),
            &mut total,
        );
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        let readback = NativeBuffer::create(d, total as usize, BufferMemory::Readback).unwrap();
        let commands = ComputeCommands::create_for_kind(d, 0).unwrap();
        let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
            std::mem::transmute(slot(commands.as_ptr(), 26));
        barrier(
            commands.as_ptr(),
            1,
            &Transition {
                kind: 0,
                flags: 0,
                resource,
                subresource: u32::MAX,
                before: 0x400,
                after: 0x800,
            },
        );
        let copy: unsafe extern "system" fn(
            *mut c_void,
            *const Location,
            u32,
            u32,
            u32,
            *const Location,
            *const c_void,
        ) = std::mem::transmute(slot(commands.as_ptr(), 16));
        for (index, layout) in layouts.iter().enumerate() {
            let source = Location {
                resource,
                kind: 0,
                data: Footprint {
                    offset: index as u64,
                    ..*layout
                },
            };
            let dest = Location {
                resource: readback.as_ptr(),
                kind: 1,
                data: *layout,
            };
            copy(commands.as_ptr(), &dest, 0, 0, 0, &source, null());
        }
        let list = commands.close().unwrap();
        let fence = NativeFence::create(d, 0, 0).unwrap();
        execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
        assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fence.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fence.completed_value(), 1);
        let mut actual = vec![0; total as usize];
        readback.readback(0, &mut actual).unwrap();
        for (mip, ((layout, rows), bytes)) in layouts.iter().zip(rows).zip(row_bytes).enumerate() {
            let console = &title.mips[mip];
            for row in 0..rows as usize {
                let native = layout.offset as usize + row * layout.pitch as usize;
                let source = console.offset as usize + row * console.pitch as usize * 4;
                assert_eq!(
                    &actual[native..native + bytes as usize],
                    &shadow[source..source + bytes as usize],
                    "mip {mip} row {row}"
                );
            }
        }
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        texture_map::forget(resource as usize);
    }
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn observed_render_target_transition_and_upload_readback() {
    observed_render_target_readback(6, 0x00300001);
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn observed_discard_render_target_readback() {
    observed_render_target_readback(u32::MAX, 0x00c00001);
}

fn observed_render_target_readback(initial_layout: u32, flags: u32) {
    use super::{texture_map, texture_upload::record_rgba8_readback, xbox_lists, xbox_resources};
    unsafe {
        let mut out = null_mut();
        let device =
            OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let queue =
            OwnedInterface::from_output(create_queue(d, &[0; 4], &QUEUE, &mut out), out).unwrap();
        let create_heap: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 14));
        let heap = OwnedInterface::from_output(create_heap(d, &[2, 1, 0, 0], &HEAP, &mut out), out)
            .unwrap();
        let cpu: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
            std::mem::transmute(slot(heap.as_ptr(), 9));
        let mut handle = 0u64;
        cpu(heap.as_ptr(), &mut handle);
        let create_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
            std::mem::transmute(slot(d, 20));
        super::xbox_abi::install_device_shims(d);
        let desc = Desc {
            dimension: 3,
            alignment: 0,
            width: 3840,
            height: 2160,
            array: 1,
            mips: 1,
            format: 28,
            samples: 1,
            quality: 0,
            layout: 0,
            flags,
        };
        let texture = OwnedInterface::from_output(
            xbox_resources::create_placed_resource_x(
                d,
                0x12340000,
                (&raw const desc).cast(),
                initial_layout,
                null(),
                null(),
                &mut out,
            ),
            out,
        )
        .unwrap();
        let resource = texture.as_ptr();
        assert_eq!(
            xbox_resources::observed_render_target(resource as usize),
            Some(initial_layout)
        );
        create_rtv(d, resource, null(), handle);
        let size = 3840 * 2160 * 4;
        let shadow = texture_map::map(
            resource as usize,
            0,
            Some(texture_map::Range {
                begin: 0,
                end: size,
            }),
            None,
        )
        .unwrap();
        std::ptr::write_bytes(shadow.cast::<u8>(), 0x5a, size);
        assert!(texture_map::unmap(resource as usize, 0));
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        let list = ComputeCommands::create_for_kind(d, 0).unwrap();
        let l = list.as_ptr();
        super::xbox_abi::ensure_list_shims(l);
        let barrier: unsafe extern "system" fn(*mut c_void, u32, *const [u64; 4]) =
            std::mem::transmute(slot(l, 26));
        let clear: unsafe extern "system" fn(
            *mut c_void,
            u64,
            *const [f32; 4],
            u32,
            *const c_void,
        ) = std::mem::transmute(slot(l, 48));
        let capture = || {
            barrier(
                l,
                1,
                &xbox_lists::legacy_transition(resource as usize, 0, 0x800),
            );
            let sample = record_rgba8_readback(d, l, resource).unwrap();
            barrier(
                l,
                1,
                &xbox_lists::legacy_transition(resource as usize, 0x800, 0),
            );
            sample
        };
        let uploaded = capture();
        let mut words = [
            0x1000,
            0x40,
            0x80,
            8,
            6,
            2,
            resource as usize as u32,
            ((resource as usize) >> 32) as u32,
            u32::MAX,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let groups = [1u64 | (1u64 << 32), words.as_ptr() as u64];
        if initial_layout == u32::MAX {
            words[..6].copy_from_slice(&[0, 0x40, 0x80000000, 8, u32::MAX, 2]);
            words[14] = 1;
            xbox_lists::barrier_groups(l, 1, groups.as_ptr().cast());
            clear(l, handle, &[0., 1., 0., 1.], 0, null());
            words[..6].copy_from_slice(&[0x40, 0x1000, 8, 0x80, 2, 6]);
            words[14] = 0;
            xbox_lists::barrier_groups(l, 1, groups.as_ptr().cast());
            words[..6].copy_from_slice(&[0x1000, 0x40, 0x80, 8, 6, 2]);
        }
        xbox_lists::barrier_groups(l, 1, groups.as_ptr().cast());
        clear(l, handle, &[1., 0., 0., 1.], 0, null());
        words[..6].copy_from_slice(&[0x40, 0x1000, 8, 0x80, 2, 6]);
        xbox_lists::barrier_groups(l, 1, groups.as_ptr().cast());
        let rendered = capture();
        let list = list.close().unwrap();
        let fence = NativeFence::create(d, 0, 0).unwrap();
        execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
        assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while fence.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fence.completed_value(), 1);
        let (pixel, uniform, _) = uploaded.inspect().unwrap();
        assert_eq!((pixel, uniform), ([0x5a; 4], true));
        let (pixel, uniform, _) = rendered.inspect().unwrap();
        assert_eq!((pixel, uniform), ([255, 0, 0, 255], true));
        texture_map::flush(d, queue.as_ptr(), 0).unwrap();
        let errors: Vec<_> = unvi_diagnostics::snapshot()
            .into_iter()
            .filter(|event| {
                event.subsystem == "d3d12-debug"
                    && event.severity == unvi_diagnostics::Severity::Error
            })
            .collect();
        assert!(
            errors.is_empty(),
            "unexpected D3D12 validation errors: {errors:?}"
        );
    }
}

#[test]
#[ignore = "requires a native D3D12 adapter"]
fn depth_plane_copy_readback() {
    // SAFETY: the test owns native interfaces and retains all GPU objects until fence completion.
    unsafe {
        let mut out = null_mut();
        let hr = create_native_device11(null_mut(), &mut out);
        let device = OwnedInterface::from_output(hr, out).unwrap();
        let d = device.as_ptr();
        let create_queue: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 8));
        let hr = create_queue(d, &[0, 0, 0, 0], &QUEUE, &mut out);
        let queue = OwnedInterface::from_output(hr, out).unwrap();
        let create_resource: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 5],
            u32,
            *const Desc,
            u32,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 27));
        let make_texture = |format, flags, state| {
            let desc = Desc {
                dimension: 3,
                alignment: 0,
                width: 8,
                height: 8,
                array: 1,
                mips: 1,
                format,
                samples: 1,
                quality: 0,
                layout: 0,
                flags,
            };
            let mut out = null_mut();
            let hr = create_resource(
                d,
                &[1, 0, 0, 1, 1],
                0,
                &desc,
                state,
                null(),
                &RESOURCE,
                &mut out,
            );
            OwnedInterface::from_output(hr, out).expect("native texture")
        };
        let depth = make_texture(19, 2, 0x10);
        let scalar = make_texture(41, 4, 8);
        let create_heap: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 14));
        let hr = create_heap(d, &[3, 1, 0, 0], &HEAP, &mut out);
        let dsv = OwnedInterface::from_output(hr, out).unwrap();
        let hr = create_heap(d, &[0, 2, 1, 0], &HEAP, &mut out);
        let views = OwnedInterface::from_output(hr, out).unwrap();
        let handle = |heap: &OwnedInterface, index| {
            let get: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                std::mem::transmute(slot(heap.as_ptr(), index));
            let mut value = 0;
            get(heap.as_ptr(), &mut value);
            value
        };
        let cpu = handle(&views, 9);
        let gpu = handle(&views, 10);
        let dsv_cpu = handle(&dsv, 9);
        let increment: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
            std::mem::transmute(slot(d, 15));
        let stride = u64::from(increment(d, 0));
        let create_dsv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [u32; 6], u64) =
            std::mem::transmute(slot(d, 21));
        create_dsv(d, depth.as_ptr(), &[20, 3, 0, 0, 0, 0], dsv_cpu);
        let create_srv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [u32; 10], u64) =
            std::mem::transmute(slot(d, 18));
        create_srv(
            d,
            depth.as_ptr(),
            &[21, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0],
            cpu,
        );
        let create_uav: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *const [u32; 8],
            u64,
        ) = std::mem::transmute(slot(d, 19));
        create_uav(
            d,
            scalar.as_ptr(),
            null_mut(),
            &[41, 4, 0, 0, 0, 0, 0, 0],
            cpu + stride,
        );
        let ranges = [
            Range {
                kind: 0,
                count: 1,
                register: 260,
                space: 1,
                offset: 0,
            },
            Range {
                kind: 1,
                count: 1,
                register: 51,
                space: 1,
                offset: 1,
            },
        ];
        // D3D12_ROOT_PARAMETER union is 16 bytes aligned to 8; table count at +8.
        let param = Parameter {
            kind: 0,
            pad: 0,
            count: 2,
            ranges: ranges.as_ptr(),
            visibility: 0,
        };
        let root_desc = RootDesc {
            version: 1,
            pad: 0,
            count: 1,
            params: &param,
            sampler_count: 0,
            samplers: null(),
            flags: 0,
        };
        let mut error = null_mut();
        let hr = serialize_versioned_root_signature(
            (&root_desc as *const RootDesc).cast(),
            &mut out,
            &mut error,
        );
        assert!(hr >= 0, "serialize root {hr:#x}");
        let blob = OwnedInterface::from_output(hr, out).unwrap();
        let ptr: unsafe extern "system" fn(*mut c_void) -> *const c_void =
            std::mem::transmute(slot(blob.as_ptr(), 3));
        let len: unsafe extern "system" fn(*mut c_void) -> usize =
            std::mem::transmute(slot(blob.as_ptr(), 4));
        let create_root: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const c_void,
            usize,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 16));
        let hr = create_root(
            d,
            0,
            ptr(blob.as_ptr()),
            len(blob.as_ptr()),
            &ROOT,
            &mut out,
        );
        let root = OwnedInterface::from_output(hr, out).unwrap();
        let pso_desc = [
            root.as_ptr() as u64,
            CS.as_ptr() as u64,
            CS.len() as u64,
            0,
            0,
            0,
            0,
        ];
        let create_pso: unsafe extern "system" fn(
            *mut c_void,
            *const u64,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(d, 11));
        let hr = create_pso(d, pso_desc.as_ptr(), &PSO, &mut out);
        let pso = OwnedInterface::from_output(hr, out).expect("depth copy compute PSO");
        let list = ComputeCommands::create_for_kind(d, 0).unwrap();
        let l = list.as_ptr();
        let clear: unsafe extern "system" fn(*mut c_void, u64, u32, f32, u8, u32, *const c_void) =
            std::mem::transmute(slot(l, 47));
        for y in [0, 4] {
            for x in [0, 4] {
                let (depth, stencil) = expected(x, y);
                let rect = [x as i32, y as i32, x as i32 + 4, y as i32 + 4];
                clear(l, dsv_cpu, 3, depth, stencil, 1, rect.as_ptr().cast());
            }
        }
        let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
            std::mem::transmute(slot(l, 26));
        barrier(
            l,
            1,
            &Transition {
                kind: 0,
                flags: 0,
                resource: depth.as_ptr(),
                subresource: 0,
                before: 0x10,
                after: 0x40,
            },
        );
        let set: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(slot(l, 25));
        set(l, pso.as_ptr());
        let set: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(slot(l, 29));
        set(l, root.as_ptr());
        let heaps: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
            std::mem::transmute(slot(l, 28));
        heaps(l, 1, &views.as_ptr());
        let table: unsafe extern "system" fn(*mut c_void, u32, u64) =
            std::mem::transmute(slot(l, 31));
        table(l, 0, gpu);
        let dispatch: unsafe extern "system" fn(*mut c_void, u32, u32, u32) =
            std::mem::transmute(slot(l, 14));
        dispatch(l, 1, 1, 1);
        barrier(
            l,
            1,
            &Transition {
                kind: 0,
                flags: 0,
                resource: scalar.as_ptr(),
                subresource: 0,
                before: 8,
                after: 0x800,
            },
        );
        let readback = NativeBuffer::create(d, 2048, BufferMemory::Readback).unwrap();
        let dst = Location {
            resource: readback.as_ptr(),
            kind: 1,
            data: Footprint {
                offset: 0,
                format: 41,
                width: 8,
                height: 8,
                depth: 1,
                pitch: 256,
            },
        };
        let src = Location {
            resource: scalar.as_ptr(),
            kind: 0,
            data: Footprint {
                offset: 0,
                format: 0,
                width: 0,
                height: 0,
                depth: 0,
                pitch: 0,
            },
        };
        let copy: unsafe extern "system" fn(
            *mut c_void,
            *const Location,
            u32,
            u32,
            u32,
            *const Location,
            *const c_void,
        ) = std::mem::transmute(slot(l, 16));
        copy(l, &dst, 0, 0, 0, &src, null());
        let transition = |resource, subresource, before, after| Transition {
            kind: 0,
            flags: 0,
            resource,
            subresource,
            before,
            after,
        };
        let before = [
            transition(depth.as_ptr(), 0, 0x40, 0x10),
            transition(scalar.as_ptr(), 0, 0x800, 0x80),
        ];
        barrier(l, 2, before.as_ptr());
        // Destroy the original depth while leaving the stencil unchanged.
        clear(l, dsv_cpu, 1, 0.875, 0, 0, null());
        let restore = native_depth_restore::record(d, l, scalar.as_ptr(), depth.as_ptr())
            .expect("depth restore draw");
        let after = [
            transition(depth.as_ptr(), 0, 0x10, 0x800),
            transition(depth.as_ptr(), 1, 0x10, 0x800),
        ];
        barrier(l, 2, after.as_ptr());
        let desc = Desc {
            dimension: 3,
            alignment: 0,
            width: 8,
            height: 8,
            array: 1,
            mips: 1,
            format: 19,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 2,
        };
        let get: unsafe extern "system" fn(
            *mut c_void,
            *const Desc,
            u32,
            u32,
            u64,
            *mut Footprint,
            *mut u32,
            *mut u64,
            *mut u64,
        ) = std::mem::transmute(slot(d, 38));
        let mut footprints: [Footprint; 2] = std::mem::zeroed();
        let mut rows = [0u32; 2];
        let mut row_sizes = [0u64; 2];
        let mut total = 0;
        get(
            d,
            &desc,
            0,
            2,
            0,
            footprints.as_mut_ptr(),
            rows.as_mut_ptr(),
            row_sizes.as_mut_ptr(),
            &mut total,
        );
        assert_ne!(total, u64::MAX);
        assert_eq!(rows, [8, 8]);
        let restored = NativeBuffer::create(d, total as usize, BufferMemory::Readback).unwrap();
        for (plane, footprint) in footprints.into_iter().enumerate() {
            let dst = Location {
                resource: restored.as_ptr(),
                kind: 1,
                data: footprint,
            };
            let src = Location {
                resource: depth.as_ptr(),
                kind: 0,
                data: Footprint {
                    offset: plane as u64,
                    format: 0,
                    width: 0,
                    height: 0,
                    depth: 0,
                    pitch: 0,
                },
            };
            copy(l, &dst, 0, 0, 0, &src, null());
        }
        let list = list.close().unwrap();
        let fence = NativeFence::create(d, 0, 0).unwrap();
        let live = std::mem::ManuallyDrop::new((
            device, queue, depth, scalar, dsv, views, root, pso, list, fence, readback, restore,
            restored,
        ));
        execute_compute_lists(live.1.as_ptr(), &[&live.8]).unwrap();
        assert_eq!(live.9.signal_on(live.1.as_ptr(), 1), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while live.9.completed_value() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(live.9.completed_value(), 1);
        let live = std::mem::ManuallyDrop::into_inner(live);
        let mut row = [0u8; 32];
        for y in 0..8 {
            live.10.readback(y * 256, &mut row).unwrap();
            for (x, value) in row.chunks_exact(4).enumerate() {
                assert_eq!(
                    f32::from_le_bytes(value.try_into().unwrap()),
                    expected(x, y).0
                );
            }
        }
        for (plane, footprint) in footprints.iter().enumerate() {
            let mut row = vec![0; row_sizes[plane] as usize];
            for y in 0..8 {
                live.12
                    .readback(
                        footprint.offset as usize + y * footprint.pitch as usize,
                        &mut row,
                    )
                    .unwrap();
                if plane == 0 {
                    for (x, value) in row.chunks_exact(4).enumerate() {
                        assert_eq!(
                            f32::from_le_bytes(value.try_into().unwrap()),
                            expected(x, y).0
                        );
                    }
                } else {
                    for (x, &value) in row.iter().enumerate() {
                        assert_eq!(value, expected(x, y).1);
                    }
                }
            }
        }
        if std::env::var("UNVI_D3D12_DEBUG").as_deref() == Ok("1") {
            let events = unvi_diagnostics::snapshot();
            let debug: Vec<_> = events
                .iter()
                .filter(|e| e.subsystem == "d3d12-debug")
                .collect();
            for event in &debug {
                eprintln!("D3D12 debug: {:?}: {}", event.severity, event.message);
            }
            assert!(
                debug
                    .iter()
                    .any(|e| e.message == "D3D12 debug layer enabled")
            );
            assert!(
                debug
                    .iter()
                    .any(|e| e.message.starts_with("RegisterMessageCallback: 0x00000000"))
            );
            // Multiple deliberately different clear values preclude one optimized clear value.
            assert!(!debug.iter().any(|e| {
                match e.severity {
                    unvi_diagnostics::Severity::Error => true,
                    unvi_diagnostics::Severity::Warning => !e.message.starts_with(
                        "category=9 id=821: ID3D12CommandList::ClearDepthStencilView:",
                    ),
                    _ => false,
                }
            }));
        }
        eprintln!(
            "Depth roundtrip: 64 scalar, 64 restored depth, 64 preserved stencil pixels matched four quadrants"
        );
    }
}
