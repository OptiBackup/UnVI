//! Native fullscreen RGBA8 copy and linear scaling.

use super::{Guid, com::OwnedInterface, xbox_abi::DEVICE_VTABLE};
use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};
use windows_sys::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows_sys::core::HRESULT;

const VS: &[u8] = include_bytes!("../../shaders/native_composition.vs.dxil");
const PS: &[u8] = include_bytes!("../../shaders/native_composition.ps.dxil");
const ROOT_IID: Guid = Guid {
    data1: 0xc54a6b66,
    data2: 0x72df,
    data3: 0x4ee8,
    data4: [0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14],
};
const PSO_IID: Guid = Guid {
    data1: 0x765a30f3,
    data2: 0xf624,
    data3: 0x4c6f,
    data4: [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
};
const HEAP_IID: Guid = Guid {
    data1: 0x8efb471d,
    data2: 0x616c,
    data3: 0x4f49,
    data4: [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
};

unsafe fn method(object: *mut c_void, slot: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(slot) }
}
unsafe fn device_method(device: *mut c_void, slot: usize) -> usize {
    DEVICE_VTABLE
        .try_native_slot(device, slot)
        .unwrap_or_else(|| unsafe { method(device, slot) })
}

#[repr(C)]
struct ResourceDesc {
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
const _: () = assert!(std::mem::size_of::<ResourceDesc>() == 56);

pub(super) unsafe fn dimensions(
    resource: *mut c_void,
    target: bool,
) -> Result<(u32, u32), HRESULT> {
    let get: unsafe extern "system" fn(*mut c_void, *mut ResourceDesc) -> *mut ResourceDesc =
        unsafe { std::mem::transmute(method(resource, 10)) };
    let mut desc = std::mem::MaybeUninit::<ResourceDesc>::uninit();
    unsafe { get(resource, desc.as_mut_ptr()) };
    let d = unsafe { desc.assume_init() };
    if d.dimension != 3
        || d.format != 28
        || d.array != 1
        || d.mips != 1
        || d.samples != 1
        || d.quality != 0
        || d.width == 0
        || d.height == 0
        || d.width > 16384
        || d.height > 16384
        || (target && d.flags & 1 == 0)
        || (!target && d.flags & 8 != 0)
    {
        return Err(E_INVALIDARG);
    }
    Ok((d.width as u32, d.height))
}

#[repr(C)]
struct StreamDesc {
    size: usize,
    data: *const u64,
}

fn pipeline_stream(root: *mut c_void) -> Vec<u64> {
    let mut words = vec![0, root as u64];
    words.extend([
        1,
        VS.as_ptr() as u64,
        VS.len() as u64,
        2,
        PS.as_ptr() as u64,
        PS.len() as u64,
    ]);
    // SDK stream subobjects: enum at +0, scalar payload at +4, pointer payload at +8.
    // Blend disabled, valid enum defaults, RGBA write mask on all targets.
    let blend = words.len();
    words.resize(blend + 42, 0);
    let mut bytes = vec![0u32; 84];
    bytes[0] = 8;
    for i in 0..8 {
        bytes[3 + i * 10..13 + i * 10].copy_from_slice(&[0, 0, 2, 1, 1, 2, 1, 1, 4, 15]);
    }
    for (slot, pair) in words[blend..].iter_mut().zip(bytes.chunks_exact(2)) {
        *slot = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
    }
    words.push(9 | (u64::from(u32::MAX) << 32));
    // Solid, no culling, depth clip enabled.
    words.extend([10 | (3u64 << 32), 1, 0, 1u64 << 32, 0, 0]);
    // Depth/stencil disabled, valid comparison and stencil enums.
    words.extend([
        11,
        8u64 << 32,
        0xffffu64 << 32,
        1 | (1u64 << 32),
        1 | (8u64 << 32),
        1 | (1u64 << 32),
        1 | (8u64 << 32),
    ]);
    words.push(14 | (3u64 << 32));
    words.extend([15 | (28u64 << 32), 0, 0, 0, 1u64 << 32]);
    words.extend([17 | (1u64 << 32), 0]);
    words
}

/// Immutable native root signature and graphics PSO; reusable across draws.
pub struct NativeComposition {
    root: OwnedInterface,
    pipeline: OwnedInterface,
    device: OwnedInterface,
}

/// Retains all objects referenced by the recorded draw. Keep until its fence completes.
pub struct CompositionDraw {
    _source: OwnedInterface,
    _target: OwnedInterface,
    _srv: OwnedInterface,
    _rtv: OwnedInterface,
    _root: OwnedInterface,
    _pipeline: OwnedInterface,
}

impl NativeComposition {
    /// # Safety
    /// Device must be a live native ID3D12Device interface.
    pub unsafe fn create(device: *mut c_void) -> Result<Self, HRESULT> {
        let device = NonNull::new(device).ok_or(E_POINTER)?;
        unsafe {
            const DEVICE2: Guid = Guid {
                data1: 0x30baa41e,
                data2: 0xb15b,
                data3: 0x475c,
                data4: [0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28],
            };
            let query: unsafe extern "system" fn(
                *mut c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(device.as_ptr(), 0));
            let mut out = null_mut();
            let hr = query(device.as_ptr(), &DEVICE2, &mut out);
            let device = OwnedInterface::from_output(hr, out)?;
            let create: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const u8,
                usize,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device.as_ptr(), 16));
            let mut out = null_mut();
            let hr = create(
                device.as_ptr(),
                0,
                VS.as_ptr(),
                VS.len(),
                &ROOT_IID,
                &mut out,
            );
            let root = OwnedInterface::from_output(hr, out)?;
            let words = pipeline_stream(root.as_ptr());
            let stream = StreamDesc {
                size: words.len() * 8,
                data: words.as_ptr(),
            };
            let create: unsafe extern "system" fn(
                *mut c_void,
                *const StreamDesc,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device.as_ptr(), 47));
            let hr = create(device.as_ptr(), &stream, &PSO_IID, &mut out);
            let pipeline = OwnedInterface::from_output(hr, out)?;
            Ok(Self {
                root,
                pipeline,
                device,
            })
        }
    }

    /// Records one fullscreen draw with linear clamp sampling, no blending.
    /// # Safety
    /// Source/target must be distinct live native single-mip RGBA8
    /// resources on this device, in PIXEL_SHADER_RESOURCE and RENDER_TARGET
    /// respectively. List must be an open native DIRECT list on this device.
    /// Caller synchronizes queues, retains the result through GPU completion,
    /// and restores any subsequently needed command-list state.
    pub unsafe fn record(
        &self,
        list: *mut c_void,
        source: *mut c_void,
        target: *mut c_void,
    ) -> Result<CompositionDraw, HRESULT> {
        if list.is_null() {
            return Err(E_POINTER);
        }
        let source = NonNull::new(source).ok_or(E_POINTER)?;
        let target = NonNull::new(target).ok_or(E_POINTER)?;
        if source == target {
            return Err(E_INVALIDARG);
        }
        unsafe {
            dimensions(source.as_ptr(), false)?;
            let (width, height) = dimensions(target.as_ptr(), true)?;
            let device = self.device.as_ptr();
            let create: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device, 14));
            let mut out = null_mut();
            let hr = create(device, &[0, 1, 1, 0], &HEAP_IID, &mut out);
            let srv = OwnedInterface::from_output(hr, out)?;
            let hr = create(device, &[2, 1, 0, 0], &HEAP_IID, &mut out);
            let rtv = OwnedInterface::from_output(hr, out)?;
            let start = |heap: &OwnedInterface, slot| {
                let get: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                    std::mem::transmute(method(heap.as_ptr(), slot));
                let mut handle = 0;
                get(heap.as_ptr(), &mut handle);
                handle
            };
            let cpu = start(&srv, 9);
            let gpu = start(&srv, 10);
            let rtv_handle = start(&rtv, 9);
            let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
                std::mem::transmute(device_method(device, 18));
            view(device, source.as_ptr(), null(), cpu);
            let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
                std::mem::transmute(device_method(device, 20));
            view(device, target.as_ptr(), null(), rtv_handle);
            let set_pso: unsafe extern "system" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(method(list, 25));
            let set_root: unsafe extern "system" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(method(list, 30));
            let heaps: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
                std::mem::transmute(method(list, 28));
            let table: unsafe extern "system" fn(*mut c_void, u32, u64) =
                std::mem::transmute(method(list, 32));
            let viewport: unsafe extern "system" fn(*mut c_void, u32, *const [f32; 6]) =
                std::mem::transmute(method(list, 21));
            let scissor: unsafe extern "system" fn(*mut c_void, u32, *const [i32; 4]) =
                std::mem::transmute(method(list, 22));
            let topology: unsafe extern "system" fn(*mut c_void, u32) =
                std::mem::transmute(method(list, 20));
            let targets: unsafe extern "system" fn(*mut c_void, u32, *const u64, i32, *const u64) =
                std::mem::transmute(method(list, 46));
            let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
                std::mem::transmute(method(list, 12));
            set_pso(list, self.pipeline.as_ptr());
            set_root(list, self.root.as_ptr());
            heaps(list, 1, &srv.as_ptr());
            table(list, 0, gpu);
            viewport(list, 1, &[0., 0., width as f32, height as f32, 0., 1.]);
            scissor(list, 1, &[0, 0, width as i32, height as i32]);
            topology(list, 4);
            targets(list, 1, &rtv_handle, 0, null());
            draw(list, 3, 1, 0, 0);
            Ok(CompositionDraw {
                _source: OwnedInterface::retain(source),
                _target: OwnedInterface::retain(target),
                _srv: srv,
                _rtv: rtv,
                _root: self.root.clone(),
                _pipeline: self.pipeline.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        commands::{ComputeCommands, execute_compute_lists},
        create_native_device11,
        fence::NativeFence,
        texture_upload::{LinearSubresource, record_rgba8_readback, submit_rgba8},
    };
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "requires a native D3D12 adapter and generated shaders in UNVI_SHADERS_DIR"]
    fn rectangle_geometry_rasterizes_both_triangles() {
        use super::super::buffers::{BufferMemory, NativeBuffer};
        let root_code = include_bytes!("rectangle_readback_test.rootsig");
        let shaders = std::path::PathBuf::from(std::env::var_os("UNVI_SHADERS_DIR").unwrap());
        let color_vs = std::fs::read(shaders.join("vs_ef8133df4c21a0b9.dxil")).unwrap();
        let uv_vs = std::fs::read(shaders.join("vs_1461cd5f39e39a28.dxil")).unwrap();
        unsafe {
            let mut out = null_mut();
            let device =
                OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out)
                    .unwrap();
            let d = device.as_ptr();
            let create_root: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const u8,
                usize,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(d, 16));
            let root = OwnedInterface::from_output(
                create_root(
                    d,
                    0,
                    root_code.as_ptr(),
                    root_code.len(),
                    &ROOT_IID,
                    &mut out,
                ),
                out,
            )
            .unwrap();
            let queue_iid = Guid {
                data1: 0x0ec870a6,
                data2: 0x5d7e,
                data3: 0x4c22,
                data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            };
            let create_queue: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(d, 8));
            let queue =
                OwnedInterface::from_output(create_queue(d, &[0; 4], &queue_iid, &mut out), out)
                    .unwrap();
            let create_heap: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(d, 14));
            let heap = OwnedInterface::from_output(
                create_heap(d, &[2, 2, 0, 0], &HEAP_IID, &mut out),
                out,
            )
            .unwrap();
            let get_cpu: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                std::mem::transmute(method(heap.as_ptr(), 9));
            let increment: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
                std::mem::transmute(device_method(d, 15));
            let mut handle = 0;
            get_cpu(heap.as_ptr(), &mut handle);
            let stride = u64::from(increment(d, 2));
            let resource_iid = Guid {
                data1: 0x696442be,
                data2: 0xa72e,
                data3: 0x4059,
                data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
            };
            let create_resource: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 5],
                u32,
                *const ResourceDesc,
                u32,
                *const c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(d, 27));
            let create_rtv: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const c_void,
                u64,
            ) = std::mem::transmute(device_method(d, 20));
            let create_pso: unsafe extern "system" fn(
                *mut c_void,
                *const StreamDesc,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(d, 47));
            let list = ComputeCommands::create_for_kind(d, 0).unwrap();
            let l = list.as_ptr();
            let set_root: unsafe extern "system" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(method(l, 30));
            let viewport: unsafe extern "system" fn(*mut c_void, u32, *const [f32; 6]) =
                std::mem::transmute(method(l, 21));
            let scissor: unsafe extern "system" fn(*mut c_void, u32, *const [i32; 4]) =
                std::mem::transmute(method(l, 22));
            let targets: unsafe extern "system" fn(*mut c_void, u32, *const u64, i32, *const u64) =
                std::mem::transmute(method(l, 46));
            let bind: unsafe extern "system" fn(*mut c_void, u32, u32, *const [u64; 2]) =
                std::mem::transmute(method(l, 44));
            let mut vb = NativeBuffer::create(d, 72, BufferMemory::Upload).unwrap();
            let mut data = Vec::new();
            for (x, y, u, v) in [
                (-1.0f32, 1.0f32, 0.0f32, 0.0f32),
                (-1., -1., 0., 1.),
                (1., 1., 1., 0.),
            ] {
                for f in [x, y, 0.] {
                    data.extend(f.to_le_bytes());
                }
                data.extend([128, 0, 0, 255]);
                for f in [u, v] {
                    data.extend(f.to_le_bytes());
                }
            }
            vb.fill_upload(0, data.len(), |bytes| {
                bytes.copy_from_slice(&data);
                Ok(())
            })
            .unwrap();
            let va: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(method(vb.as_ptr(), 11));
            #[repr(C)]
            struct Input {
                name: *const u8,
                index: u32,
                format: u32,
                slot: u32,
                offset: u32,
                class: u32,
                step: u32,
            }
            let elements = [
                Input {
                    name: c"POSITION".as_ptr().cast(),
                    index: 0,
                    format: 6,
                    slot: 0,
                    offset: 0,
                    class: 0,
                    step: 0,
                },
                Input {
                    name: c"COLOR".as_ptr().cast(),
                    index: 0,
                    format: 28,
                    slot: 0,
                    offset: 12,
                    class: 0,
                    step: 0,
                },
                Input {
                    name: c"TEXCOORD".as_ptr().cast(),
                    index: 0,
                    format: 16,
                    slot: 0,
                    offset: 16,
                    class: 0,
                    step: 0,
                },
            ];
            #[repr(C)]
            struct Transition {
                kind: u32,
                flags: u32,
                resource: *mut c_void,
                subresource: u32,
                before: u32,
                after: u32,
            }
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(method(l, 26));
            let clear: unsafe extern "system" fn(
                *mut c_void,
                u64,
                *const [f32; 4],
                u32,
                *const c_void,
            ) = std::mem::transmute(method(l, 48));
            let mut retained = Vec::new();
            for (i, (vs, ps)) in [
                (
                    color_vs.as_slice(),
                    include_bytes!("rectangle_readback_test.color.dxil").as_slice(),
                ),
                (
                    uv_vs.as_slice(),
                    include_bytes!("rectangle_readback_test.uv.dxil").as_slice(),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let gs = unvi_shaders::native_rectangle_geometry::replacement(vs).unwrap();
                let mut words = pipeline_stream(root.as_ptr());
                words[3] = vs.as_ptr() as u64;
                words[4] = vs.len() as u64;
                words[6] = ps.as_ptr() as u64;
                words[7] = ps.len() as u64;
                words.extend([5, gs.as_ptr() as u64, gs.len() as u64]);
                if i == 0 {
                    words.extend([12, elements.as_ptr() as u64, 3]);
                }
                let pso = OwnedInterface::from_output(
                    create_pso(
                        d,
                        &StreamDesc {
                            size: words.len() * 8,
                            data: words.as_ptr(),
                        },
                        &PSO_IID,
                        &mut out,
                    ),
                    out,
                )
                .unwrap();
                assert!(!super::super::xbox_lists::is_rectangle_pipeline(
                    pso.as_ptr()
                ));
                assert_eq!(
                    super::super::xbox_lists::mark_rectangle_pipeline(pso.as_ptr()),
                    0
                );
                assert!(super::super::xbox_lists::is_rectangle_pipeline(
                    pso.as_ptr()
                ));
                let desc = ResourceDesc {
                    dimension: 3,
                    alignment: 0,
                    width: 4,
                    height: 4,
                    array: 1,
                    mips: 1,
                    format: 28,
                    samples: 1,
                    quality: 0,
                    layout: 0,
                    flags: 1,
                };
                let target = OwnedInterface::from_output(
                    create_resource(
                        d,
                        &[1, 0, 0, 1, 1],
                        0,
                        &desc,
                        4,
                        null(),
                        &resource_iid,
                        &mut out,
                    ),
                    out,
                )
                .unwrap();
                let rtv = handle + stride * i as u64;
                create_rtv(d, target.as_ptr(), null(), rtv);
                clear(l, rtv, &[0., 0., 0., 0.], 0, null());
                super::super::xbox_lists::set_topology(l, 4);
                super::super::xbox_lists::set_topology(l, 17);
                let adapted_set: unsafe extern "system" fn(*mut c_void, *mut c_void) =
                    std::mem::transmute(method(l, 25));
                adapted_set(l, pso.as_ptr());
                set_root(l, root.as_ptr());
                viewport(l, 1, &[0., 0., 4., 4., 0., 1.]);
                scissor(l, 1, &[0, 0, 4, 4]);
                if i == 0 {
                    bind(l, 0, 1, &[va(vb.as_ptr()), 72 | (24u64 << 32)]);
                }
                targets(l, 1, &rtv, 0, null());
                let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
                    std::mem::transmute(method(l, 12));
                draw(l, 3, 1, 0, 0);
                barrier(
                    l,
                    1,
                    &Transition {
                        kind: 0,
                        flags: 0,
                        resource: target.as_ptr(),
                        subresource: 0,
                        before: 4,
                        after: 0x800,
                    },
                );
                let readback = record_rgba8_readback(d, l, target.as_ptr()).unwrap();
                retained.push((pso, target, readback));
            }
            let list = list.close().unwrap();
            let fence = NativeFence::create(d, 0, 0).unwrap();
            execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
            assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while fence.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(fence.completed_value(), 1);
            for (i, (_, _, readback)) in retained.iter().enumerate() {
                let blue = if i == 0 { 128 } else { 0 };
                let expected: Vec<u8> = [32, 96, 159, 223]
                    .into_iter()
                    .flat_map(|y| {
                        [32, 96, 159, 223]
                            .into_iter()
                            .flat_map(move |x| [x, y, blue, 255])
                    })
                    .collect();
                let hash = expected.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
                    (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                });
                assert_eq!(
                    readback.inspect().unwrap(),
                    ([32, 32, blue, 255], false, hash),
                    "rectangle variant {i}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a native D3D12 adapter"]
    fn clear_shader_snapshots_render_distinct_colors() {
        use super::super::native_clear_data::{self, CLEAR_BYTES, CLEAR_ROOT};
        unsafe {
            let mut out = null_mut();
            let device =
                OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out)
                    .unwrap();
            let root_bytes: Vec<_> = CLEAR_ROOT.into_iter().flat_map(u32::to_le_bytes).collect();
            let create_root: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const u8,
                usize,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device.as_ptr(), 16));
            let root = OwnedInterface::from_output(
                create_root(
                    device.as_ptr(),
                    0,
                    root_bytes.as_ptr(),
                    root_bytes.len(),
                    &ROOT_IID,
                    &mut out,
                ),
                out,
            )
            .unwrap();
            native_clear_data::register_root(root.as_ptr(), &root_bytes);
            let (vs, ps) = unvi_shaders::native_clear::programs();
            let mut words = pipeline_stream(root.as_ptr());
            words[3] = vs.as_ptr() as u64;
            words[4] = vs.len() as u64;
            words[6] = ps.as_ptr() as u64;
            words[7] = ps.len() as u64;
            let stream = StreamDesc {
                size: words.len() * 8,
                data: words.as_ptr(),
            };
            let create_pso: unsafe extern "system" fn(
                *mut c_void,
                *const StreamDesc,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device.as_ptr(), 47));
            let pipeline = OwnedInterface::from_output(
                create_pso(device.as_ptr(), &stream, &PSO_IID, &mut out),
                out,
            )
            .unwrap();
            let queue_iid = Guid {
                data1: 0x0ec870a6,
                data2: 0x5d7e,
                data3: 0x4c22,
                data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            };
            let create_queue: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(device.as_ptr(), 8));
            let queue = OwnedInterface::from_output(
                create_queue(device.as_ptr(), &[0; 4], &queue_iid, &mut out),
                out,
            )
            .unwrap();
            let create_heap: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device.as_ptr(), 14));
            let heap = OwnedInterface::from_output(
                create_heap(device.as_ptr(), &[2, 2, 0, 0], &HEAP_IID, &mut out),
                out,
            )
            .unwrap();
            let get_cpu: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                std::mem::transmute(method(heap.as_ptr(), 9));
            let increment: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
                std::mem::transmute(device_method(device.as_ptr(), 15));
            let mut handle = 0;
            get_cpu(heap.as_ptr(), &mut handle);
            let stride = u64::from(increment(device.as_ptr(), 2));
            let resource_iid = Guid {
                data1: 0x696442be,
                data2: 0xa72e,
                data3: 0x4059,
                data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
            };
            let create_resource: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 5],
                u32,
                *const ResourceDesc,
                u32,
                *const c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(device_method(device.as_ptr(), 27));
            let create_rtv: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const c_void,
                u64,
            ) = std::mem::transmute(device_method(device.as_ptr(), 20));
            let list = ComputeCommands::create_for_kind(device.as_ptr(), 0).unwrap();
            let ptr = list.as_ptr();
            let set_pso: unsafe extern "system" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(method(ptr, 25));
            let set_root: unsafe extern "system" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(method(ptr, 30));
            let viewport: unsafe extern "system" fn(*mut c_void, u32, *const [f32; 6]) =
                std::mem::transmute(method(ptr, 21));
            let scissor: unsafe extern "system" fn(*mut c_void, u32, *const [i32; 4]) =
                std::mem::transmute(method(ptr, 22));
            let topology: unsafe extern "system" fn(*mut c_void, u32) =
                std::mem::transmute(method(ptr, 20));
            let targets: unsafe extern "system" fn(*mut c_void, u32, *const u64, i32, *const u64) =
                std::mem::transmute(method(ptr, 46));
            let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
                std::mem::transmute(method(ptr, 12));
            #[repr(C)]
            struct Transition {
                kind: u32,
                flags: u32,
                resource: *mut c_void,
                subresource: u32,
                before: u32,
                after: u32,
            }
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(method(ptr, 26));
            set_pso(ptr, pipeline.as_ptr());
            set_root(ptr, root.as_ptr());
            viewport(ptr, 1, &[0., 0., 2., 2., 0., 1.]);
            scissor(ptr, 1, &[0, 0, 2, 2]);
            topology(ptr, 4);
            let mut results = Vec::new();
            let mut addresses = Vec::new();
            for (index, color) in [[1.0f32, 0., 0., 1.], [0., 1., 0., 1.]]
                .into_iter()
                .enumerate()
            {
                let desc = ResourceDesc {
                    dimension: 3,
                    alignment: 0,
                    width: 2,
                    height: 2,
                    array: 1,
                    mips: 1,
                    format: 28,
                    samples: 1,
                    quality: 0,
                    layout: 0,
                    flags: 1,
                };
                let target = OwnedInterface::from_output(
                    create_resource(
                        device.as_ptr(),
                        &[1, 0, 0, 1, 1],
                        0,
                        &desc,
                        4,
                        null(),
                        &resource_iid,
                        &mut out,
                    ),
                    out,
                )
                .unwrap();
                let rtv = handle + stride * index as u64;
                create_rtv(device.as_ptr(), target.as_ptr(), null(), rtv);
                let mut data = [0u8; CLEAR_BYTES];
                data[..4].copy_from_slice(&0x8e3u32.to_le_bytes());
                data[12..16].copy_from_slice(&0xee4u32.to_le_bytes());
                for (vertex, xy) in [[-1.0f32, -1.], [-1., 3.], [3., -1.]]
                    .into_iter()
                    .enumerate()
                {
                    for (word, value) in [xy[0], xy[1], 0., color[0], color[1], color[2], color[3]]
                        .into_iter()
                        .enumerate()
                    {
                        let offset = 16 + vertex * 28 + word * 4;
                        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
                    }
                }
                addresses.push(
                    native_clear_data::bind(device.as_ptr(), ptr, root.as_ptr() as usize, &data)
                        .unwrap(),
                );
                targets(ptr, 1, &rtv, 0, null());
                draw(ptr, 3, 1, 0, 0);
                barrier(
                    ptr,
                    1,
                    &Transition {
                        kind: 0,
                        flags: 0,
                        resource: target.as_ptr(),
                        subresource: 0,
                        before: 4,
                        after: 0x800,
                    },
                );
                let readback =
                    record_rgba8_readback(device.as_ptr(), ptr, target.as_ptr()).unwrap();
                results.push((target, readback));
            }
            assert_ne!(addresses[0], addresses[1]);
            let list = list.close().unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
            native_clear_data::after_submit(device.as_ptr(), queue.as_ptr(), &[ptr]).unwrap();
            native_clear_data::discard_list(ptr as usize);
            assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while fence.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(fence.completed_value(), 1);
            for ((_, readback), expected) in
                results.iter().zip([[255, 0, 0, 255], [0, 255, 0, 255]])
            {
                let (first, uniform, _) = readback.inspect().unwrap();
                assert_eq!(first, expected);
                assert!(uniform);
            }
            native_clear_data::discard_list(ptr as usize);
        }
    }

    #[test]
    #[ignore = "requires a native D3D12 adapter"]
    fn fullscreen_scale_readback() {
        unsafe {
            let mut out = null_mut();
            let hr = create_native_device11(null_mut(), &mut out);
            let device = OwnedInterface::from_output(hr, out).unwrap();
            let pass = NativeComposition::create(device.as_ptr()).expect("native composition PSO");
            let queue_iid = Guid {
                data1: 0x0ec870a6,
                data2: 0x5d7e,
                data3: 0x4c22,
                data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            };
            let queue_create: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(device.as_ptr(), 8));
            let hr = queue_create(device.as_ptr(), &[0, 0, 0, 0], &queue_iid, &mut out);
            let queue = OwnedInterface::from_output(hr, out).unwrap();
            let resource_iid = Guid {
                data1: 0x696442be,
                data2: 0xa72e,
                data3: 0x4059,
                data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
            };
            let create: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 5],
                u32,
                *const ResourceDesc,
                u32,
                *const c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(device.as_ptr(), 27));
            let texture = |width, height, flags, state| {
                let desc = ResourceDesc {
                    dimension: 3,
                    alignment: 0,
                    width,
                    height,
                    array: 1,
                    mips: 1,
                    format: 28,
                    samples: 1,
                    quality: 0,
                    layout: 0,
                    flags,
                };
                let mut out = null_mut();
                let hr = create(
                    device.as_ptr(),
                    &[1, 0, 0, 1, 1],
                    0,
                    &desc,
                    state,
                    null(),
                    &resource_iid,
                    &mut out,
                );
                OwnedInterface::from_output(hr, out).unwrap()
            };
            let source = texture(2, 2, 0, 0x400);
            let target = texture(4, 4, 1, 4);
            let color = [0u8, 0, 0, 255];
            let bytes = [
                0, 0, 0, 255, 128, 0, 0, 255, 0, 128, 0, 255, 128, 128, 0, 255,
            ];
            let mut pending = submit_rgba8(
                device.as_ptr(),
                queue.as_ptr(),
                source.as_ptr(),
                2,
                2,
                1,
                1,
                &[LinearSubresource {
                    index: 0,
                    bytes: &bytes,
                }],
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pending.retire().unwrap() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(pending.retire().unwrap());
            let list = ComputeCommands::create_for_kind(device.as_ptr(), 0).unwrap();
            #[repr(C)]
            struct Transition {
                kind: u32,
                flags: u32,
                resource: *mut c_void,
                subresource: u32,
                before: u32,
                after: u32,
            }
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(method(list.as_ptr(), 26));
            barrier(
                list.as_ptr(),
                1,
                &Transition {
                    kind: 0,
                    flags: 0,
                    resource: source.as_ptr(),
                    subresource: 0,
                    before: 0x400,
                    after: 0x80,
                },
            );
            let draw = pass
                .record(list.as_ptr(), source.as_ptr(), target.as_ptr())
                .unwrap();
            barrier(
                list.as_ptr(),
                1,
                &Transition {
                    kind: 0,
                    flags: 0,
                    resource: target.as_ptr(),
                    subresource: 0,
                    before: 4,
                    after: 0x800,
                },
            );
            let readback =
                record_rgba8_readback(device.as_ptr(), list.as_ptr(), target.as_ptr()).unwrap();
            let list = list.close().unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            let live = std::mem::ManuallyDrop::new((
                device, queue, source, target, draw, readback, list, fence, pass,
            ));
            execute_compute_lists(live.1.as_ptr(), &[&live.6]).unwrap();
            assert_eq!(live.7.signal_on(live.1.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while live.7.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(live.7.completed_value(), 1);
            let live = std::mem::ManuallyDrop::into_inner(live);
            let (first, uniform, hash) = live.5.inspect().unwrap();
            assert_eq!(first, color);
            assert!(!uniform);
            let levels = [0u8, 32, 96, 128];
            let mut expected = 0xcbf29ce484222325u64;
            for g in levels {
                for r in levels {
                    for byte in [r, g, 0, 255] {
                        expected = (expected ^ u64::from(byte)).wrapping_mul(0x100000001b3);
                    }
                }
            }
            assert_eq!(hash, expected);
        }
    }

    #[test]
    #[ignore = "requires a native D3D12 adapter and desktop window"]
    fn present_repeated_rgba8_and_resize() {
        use super::super::native_present::NativePresent;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateWindowExW(
                ex_style: u32,
                class: *const u16,
                name: *const u16,
                style: u32,
                x: i32,
                y: i32,
                width: i32,
                height: i32,
                parent: *mut c_void,
                menu: *mut c_void,
                instance: *mut c_void,
                param: *mut c_void,
            ) -> *mut c_void;
            fn DestroyWindow(window: *mut c_void) -> i32;
        }
        struct Window(*mut c_void);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    DestroyWindow(self.0);
                }
            }
        }
        unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let window = Window(CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0x80000000,
                0,
                0,
                32,
                32,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            ));
            assert!(!window.0.is_null());
            let mut out = null_mut();
            let device =
                OwnedInterface::from_output(create_native_device11(null_mut(), &mut out), out)
                    .unwrap();
            let queue_iid = Guid {
                data1: 0x0ec870a6,
                data2: 0x5d7e,
                data3: 0x4c22,
                data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
            };
            let queue_create: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 4],
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(device.as_ptr(), 8));
            let queue = OwnedInterface::from_output(
                queue_create(device.as_ptr(), &[0; 4], &queue_iid, &mut out),
                out,
            )
            .unwrap();
            let resource_iid = Guid {
                data1: 0x696442be,
                data2: 0xa72e,
                data3: 0x4059,
                data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
            };
            let create: unsafe extern "system" fn(
                *mut c_void,
                *const [u32; 5],
                u32,
                *const ResourceDesc,
                u32,
                *const c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(method(device.as_ptr(), 27));
            let desc = ResourceDesc {
                dimension: 3,
                alignment: 0,
                width: 2,
                height: 2,
                array: 1,
                mips: 1,
                format: 28,
                samples: 1,
                quality: 0,
                layout: 0,
                flags: 1,
            };
            let source = OwnedInterface::from_output(
                create(
                    device.as_ptr(),
                    &[1, 0, 0, 1, 1],
                    0,
                    &desc,
                    0x400,
                    null(),
                    &resource_iid,
                    &mut out,
                ),
                out,
            )
            .unwrap();
            let bytes = [
                0, 0, 0, 255, 128, 0, 0, 255, 0, 128, 0, 255, 128, 128, 0, 255,
            ];
            let mut upload = submit_rgba8(
                device.as_ptr(),
                queue.as_ptr(),
                source.as_ptr(),
                2,
                2,
                1,
                1,
                &[LinearSubresource {
                    index: 0,
                    bytes: &bytes,
                }],
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !upload.retire().unwrap() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(upload.retire().unwrap());
            let list = ComputeCommands::create_for_kind(device.as_ptr(), 0).unwrap();
            #[repr(C)]
            struct Transition {
                kind: u32,
                flags: u32,
                resource: *mut c_void,
                subresource: u32,
                before: u32,
                after: u32,
            }
            let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
                std::mem::transmute(method(list.as_ptr(), 26));
            barrier(
                list.as_ptr(),
                1,
                &Transition {
                    kind: 0,
                    flags: 0,
                    resource: source.as_ptr(),
                    subresource: 0,
                    before: 0x400,
                    after: 4,
                },
            );
            let list = list.close().unwrap();
            let fence = NativeFence::create(device.as_ptr(), 0, 0).unwrap();
            execute_compute_lists(queue.as_ptr(), &[&list]).unwrap();
            assert_eq!(fence.signal_on(queue.as_ptr(), 1), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while fence.completed_value() == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(fence.completed_value(), 1);
            let mut chain = NativePresent::create(window.0, queue.as_ptr(), 2, 2).unwrap();
            let (hr, sample) = chain.present_verified_rgba8(source.as_ptr(), true).unwrap();
            assert!(hr >= 0);
            let (first, uniform, original_hash) = sample.unwrap();
            assert_eq!(first, [0, 0, 0, 255]);
            assert!(!uniform);
            assert!(unvi_diagnostics::snapshot().iter().any(|event| {
                event.subsystem == "native-present"
                    && event.message.contains(&format!(
                        "source GPU readback first=[0, 0, 0, 255] uniform=false fnv1a={original_hash:016x}"
                    ))
            }));
            for _ in 0..3 {
                assert!(
                    chain
                        .present_verified_rgba8(source.as_ptr(), false)
                        .unwrap()
                        .0
                        >= 0
                );
            }
            chain.resize(4, 4).unwrap();
            let (hr, sample) = chain.present_verified_rgba8(source.as_ptr(), true).unwrap();
            assert!(hr >= 0);
            let (first, uniform, scaled_hash) = sample.unwrap();
            assert_eq!(first, [0, 0, 0, 255]);
            assert!(!uniform);
            assert_ne!(original_hash, scaled_hash);
            let (hr, sample) = chain.present_verified_rgba8(source.as_ptr(), true).unwrap();
            assert!(hr >= 0);
            assert_eq!(sample.unwrap().2, scaled_hash);
        }
    }
}
