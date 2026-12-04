//! Native same-size scalar-to-depth copy, without stencil writes.

use crate::d3d12::{Guid, com::OwnedInterface, xbox_abi::DEVICE_VTABLE};
use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};
use windows_sys::{
    Win32::Foundation::{E_INVALIDARG, E_POINTER},
    core::HRESULT,
};

const VS: &[u8] = include_bytes!("../../shaders/native_depth_restore.vs.dxil");
const PS: &[u8] = include_bytes!("../../shaders/native_depth_restore.ps.dxil");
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
const DEVICE2: Guid = Guid {
    data1: 0x30baa41e,
    data2: 0xb15b,
    data3: 0x475c,
    data4: [0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28],
};

unsafe fn slot(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}
unsafe fn device_slot(device: *mut c_void, index: usize) -> usize {
    DEVICE_VTABLE
        .try_native_slot(device, index)
        .unwrap_or_else(|| unsafe { slot(device, index) })
}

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
struct Stream {
    size: usize,
    data: *const u64,
}

unsafe fn dimensions(resource: *mut c_void, depth: bool) -> Result<(u32, u32), HRESULT> {
    let get: unsafe extern "system" fn(*mut c_void, *mut Desc) -> *mut Desc =
        unsafe { std::mem::transmute(slot(resource, 10)) };
    let mut desc = std::mem::MaybeUninit::<Desc>::uninit();
    unsafe { get(resource, desc.as_mut_ptr()) };
    let d = unsafe { desc.assume_init() };
    if d.dimension != 3
        || d.array != 1
        || d.mips != 1
        || d.samples != 1
        || d.quality != 0
        || d.width == 0
        || d.height == 0
        || d.width > 16384
        || d.height > 16384
        || if depth {
            d.format != 19 || d.flags & 2 == 0
        } else {
            d.format != 41 || d.flags & 8 != 0
        }
    {
        return Err(E_INVALIDARG);
    }
    Ok((d.width as u32, d.height))
}

/// Holds the native pipeline, descriptor heaps and both resources through GPU completion.
pub struct DepthRestoreDraw {
    _root: OwnedInterface,
    _pso: OwnedInterface,
    _srv: OwnedInterface,
    _dsv: OwnedInterface,
    _source: OwnedInterface,
    _target: OwnedInterface,
}

/// Records a fullscreen depth-only pass from R32_FLOAT to D32_FLOAT_S8X24_UINT.
/// # Safety
/// Device, resources and open DIRECT list must be native and share a device.
/// Source must be in PIXEL_SHADER_RESOURCE and both destination planes in
/// DEPTH_WRITE. The caller synchronizes queues and retains the result until
/// its submission fence completes. The pass replaces command-list bindings.
pub unsafe fn record(
    device: *mut c_void,
    list: *mut c_void,
    source: *mut c_void,
    target: *mut c_void,
) -> Result<DepthRestoreDraw, HRESULT> {
    if device.is_null() || list.is_null() {
        return Err(E_POINTER);
    }
    let source = NonNull::new(source).ok_or(E_POINTER)?;
    let target = NonNull::new(target).ok_or(E_POINTER)?;
    if source == target {
        return Err(E_INVALIDARG);
    }
    unsafe {
        let (w, h) = dimensions(source.as_ptr(), false)?;
        if dimensions(target.as_ptr(), true)? != (w, h) {
            return Err(E_INVALIDARG);
        }
        let mut out = null_mut();
        let query: unsafe extern "system" fn(
            *mut c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(slot(device, 0));
        let hr = query(device, &DEVICE2, &mut out);
        let device = OwnedInterface::from_output(hr, out)?;
        let d = device.as_ptr();
        let create_root: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const u8,
            usize,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(device_slot(d, 16));
        let hr = create_root(d, 0, VS.as_ptr(), VS.len(), &ROOT, &mut out);
        let root = OwnedInterface::from_output(hr, out)?;
        // SDK stream: VS/PS, sample mask, solid/no-cull rasterizer, depth ALWAYS/write ALL,
        // stencil disabled, triangle topology, no RTVs, D32_FLOAT_S8X24_UINT DSV.
        let words = [
            0,
            root.as_ptr() as u64,
            1,
            VS.as_ptr() as u64,
            VS.len() as u64,
            2,
            PS.as_ptr() as u64,
            PS.len() as u64,
            9 | (u64::from(u32::MAX) << 32),
            10 | (3u64 << 32),
            1,
            0,
            1u64 << 32,
            0,
            0,
            11 | (1u64 << 32),
            1 | (8u64 << 32),
            0xffffu64 << 32,
            1 | (1u64 << 32),
            1 | (8u64 << 32),
            1 | (1u64 << 32),
            1 | (8u64 << 32),
            14 | (3u64 << 32),
            16 | (20u64 << 32),
            17 | (1u64 << 32),
            0,
        ];
        let stream = Stream {
            size: std::mem::size_of_val(&words),
            data: words.as_ptr(),
        };
        let create_pso: unsafe extern "system" fn(
            *mut c_void,
            *const Stream,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(device_slot(d, 47));
        let hr = create_pso(d, &stream, &PSO, &mut out);
        let pso = OwnedInterface::from_output(hr, out)?;
        let create_heap: unsafe extern "system" fn(
            *mut c_void,
            *const [u32; 4],
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(device_slot(d, 14));
        let hr = create_heap(d, &[0, 1, 1, 0], &HEAP, &mut out);
        let srv = OwnedInterface::from_output(hr, out)?;
        let hr = create_heap(d, &[3, 1, 0, 0], &HEAP, &mut out);
        let dsv = OwnedInterface::from_output(hr, out)?;
        let handle = |heap: &OwnedInterface, index| {
            let get: unsafe extern "system" fn(*mut c_void, *mut u64) -> *mut u64 =
                std::mem::transmute(slot(heap.as_ptr(), index));
            let mut value = 0;
            get(heap.as_ptr(), &mut value);
            value
        };
        let cpu = handle(&srv, 9);
        let gpu = handle(&srv, 10);
        let depth = handle(&dsv, 9);
        let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
            std::mem::transmute(device_slot(d, 18));
        view(d, source.as_ptr(), null(), cpu);
        let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [u32; 6], u64) =
            std::mem::transmute(device_slot(d, 21));
        view(d, target.as_ptr(), &[20, 3, 0, 0, 0, 0], depth);
        let set: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(slot(list, 25));
        set(list, pso.as_ptr());
        let set: unsafe extern "system" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(slot(list, 30));
        set(list, root.as_ptr());
        let heaps: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
            std::mem::transmute(slot(list, 28));
        heaps(list, 1, &srv.as_ptr());
        let table: unsafe extern "system" fn(*mut c_void, u32, u64) =
            std::mem::transmute(slot(list, 32));
        table(list, 0, gpu);
        let viewport: unsafe extern "system" fn(*mut c_void, u32, *const [f32; 6]) =
            std::mem::transmute(slot(list, 21));
        viewport(list, 1, &[0., 0., w as f32, h as f32, 0., 1.]);
        let scissor: unsafe extern "system" fn(*mut c_void, u32, *const [i32; 4]) =
            std::mem::transmute(slot(list, 22));
        scissor(list, 1, &[0, 0, w as i32, h as i32]);
        let topology: unsafe extern "system" fn(*mut c_void, u32) =
            std::mem::transmute(slot(list, 20));
        topology(list, 4);
        let targets: unsafe extern "system" fn(*mut c_void, u32, *const u64, i32, *const u64) =
            std::mem::transmute(slot(list, 46));
        targets(list, 0, null(), 0, &depth);
        let draw: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
            std::mem::transmute(slot(list, 12));
        draw(list, 3, 1, 0, 0);
        Ok(DepthRestoreDraw {
            _root: root,
            _pso: pso,
            _srv: srv,
            _dsv: dsv,
            _source: OwnedInterface::retain(source),
            _target: OwnedInterface::retain(target),
        })
    }
}
