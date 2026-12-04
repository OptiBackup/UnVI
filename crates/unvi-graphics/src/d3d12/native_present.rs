use std::ffi::c_void;
use std::ptr::NonNull;
use std::ptr::null_mut;

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_INVALIDARG, E_POINTER, HWND};
use windows_sys::core::HRESULT;

use super::Guid;
use super::com::{IUnknownVtable, OwnedInterface};
use super::commands::{ClosedComputeList, ComputeCommands, execute_compute_lists};
use super::fence::NativeFence;
use super::native_composition::{CompositionDraw, NativeComposition};
use super::texture_upload::Rgba8Readback;
use super::xbox_abi::DEVICE_VTABLE;

const DEVICE_IID: Guid = Guid {
    data1: 0x1898_19f1,
    data2: 0x1db6,
    data3: 0x4b57,
    data4: [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
};
const RTV_HEAP_IID: Guid = Guid {
    data1: 0x8efb_471d,
    data2: 0x616c,
    data3: 0x4f49,
    data4: [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
};
const BUFFER_COUNT: u32 = 2;
const FORMAT: u32 = 28;

#[repr(C)]
struct Plane {
    token: u64,
    count: u32,
    resources: *const *mut c_void,
    source_rects: *const c_void,
    destination: *const c_void,
    color_space: u32,
    options: [u32; 7],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        length: usize,
        copied: *mut usize,
    ) -> i32;
}

fn plane_rect_words(address: *const c_void) -> Option<[u32; 4]> {
    if address.is_null() {
        return None;
    }
    let mut words = [0u32; 4];
    let mut copied = 0;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address,
            words.as_mut_ptr().cast(),
            16,
            &mut copied,
        )
    };
    (ok != 0 && copied == 16).then_some(words)
}

/// Identifies only the observed single-plane startup presentation contract.
/// # Safety
/// The title's descriptor and resource must remain live for this call.
pub unsafe fn take_startup_plane(
    queue: *mut c_void,
    count: u32,
    planes: *const c_void,
) -> Option<(*mut c_void, u32, u32)> {
    if count != 1 || planes.is_null() || queue.is_null() {
        record(
            Severity::Warning,
            "native-present",
            "startup plane count or pointers rejected",
        );
        return None;
    }
    let plane = unsafe { &*planes.cast::<Plane>() };
    if plane.count != 1
        || plane.resources.is_null()
        || plane.color_space != 0
        || plane.options != [0; 7]
    {
        record(
            Severity::Warning,
            "native-present",
            "startup plane format or options rejected",
        );
        return None;
    }
    let resource = unsafe { plane.resources.read() };
    let (width, height) =
        unsafe { super::xbox_resources::describe_title_resource(resource) }?.rgba8_plane_size()?;
    if plane_rect_words(plane.source_rects) != Some([0, 0, width, height])
        || plane_rect_words(plane.destination) != Some([0, 0, 1.0f32.to_bits(), 1.0f32.to_bits()])
    {
        record(
            Severity::Warning,
            "native-present",
            "startup plane rectangles rejected",
        );
        return None;
    }
    super::native_present_startup::take(resource as usize, queue as usize, plane.token)
        .then_some((resource, width, height))
}

/// The title's single full-frame RGBA8 plane of a present, if that is its shape.
/// # Safety
/// planes must point to `count` live 72-byte plane descriptors.
pub unsafe fn title_frame_plane(count: u32, planes: *const c_void) -> Option<*mut c_void> {
    if count != 1 || planes.is_null() {
        return None;
    }
    let plane = unsafe { &*planes.cast::<Plane>() };
    if plane.count != 1
        || plane.resources.is_null()
        || plane.color_space != 0
        || plane.options != [0; 7]
    {
        return None;
    }
    let resource = unsafe { plane.resources.read() };
    let (width, height) =
        unsafe { super::xbox_resources::describe_title_resource(resource) }?.rgba8_plane_size()?;
    full_frame_rects(
        plane_rect_words(plane.source_rects),
        plane_rect_words(plane.destination),
        width,
        height,
    )
    .then_some(resource)
}

fn full_frame_rects(
    source: Option<[u32; 4]>,
    destination: Option<[u32; 4]>,
    width: u32,
    height: u32,
) -> bool {
    source == Some([0, 0, width, height])
        && destination == Some([0, 0, 1.0f32.to_bits(), 1.0f32.to_bits()])
}

/// Read the original frame token only from a single plane descriptor.
/// # Safety
/// planes must point to a live Plane.
pub unsafe fn title_frame_token(planes: *const c_void) -> u64 {
    unsafe { (*planes.cast::<Plane>()).token }
}

/// # Safety
/// planes must point to the title's live 72-byte plane descriptors.
pub unsafe fn inspect_planes(count: u32, planes: *const c_void) {
    if planes.is_null() || !(1..=4).contains(&count) {
        return;
    }
    let planes = unsafe { std::slice::from_raw_parts(planes.cast::<Plane>(), count as usize) };
    for plane in planes {
        let resource = if plane.count == 1 && !plane.resources.is_null() {
            unsafe { plane.resources.read() }
        } else {
            null_mut()
        };
        let desc = unsafe { super::xbox_resources::describe_title_resource(resource) };
        record(
            Severity::Info,
            "native-present",
            format!(
                "plane token={:#x} count={} resource={resource:p} desc={desc:?} source_rects={:p} source_words={:?} destination={:p} destination_words={:?} color_space={} options={:?}",
                plane.token,
                plane.count,
                plane.source_rects,
                plane_rect_words(plane.source_rects),
                plane.destination,
                plane_rect_words(plane.destination),
                plane.color_space,
                plane.options
            ),
        );
    }
}

#[repr(C)]
struct HeapDesc {
    kind: u32,
    count: u32,
    flags: u32,
    node_mask: u32,
}

unsafe fn method(object: *mut c_void, index: usize) -> usize {
    unsafe { *(*object.cast::<*const usize>()).add(index) }
}

unsafe fn device_method(device: *mut c_void, index: usize) -> usize {
    DEVICE_VTABLE
        .try_native_slot(device, index)
        .unwrap_or_else(|| unsafe { method(device, index) })
}

struct BackBuffers {
    _heap: OwnedInterface,
    _resources: Vec<OwnedInterface>,
    _rtvs: Vec<usize>,
}

impl BackBuffers {
    unsafe fn create(chain: &NativePresent) -> Result<Self, HRESULT> {
        type CreateHeap = unsafe extern "system" fn(
            *mut c_void,
            *const HeapDesc,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT;
        type Increment = unsafe extern "system" fn(*mut c_void, u32) -> u32;
        type Start = unsafe extern "system" fn(*mut c_void, *mut usize) -> *mut usize;
        type CreateRtv = unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, usize);
        let device = chain.device.as_ptr();
        let create: CreateHeap = unsafe { std::mem::transmute(device_method(device, 14)) };
        let increment: Increment = unsafe { std::mem::transmute(device_method(device, 15)) };
        let create_rtv: CreateRtv = unsafe { std::mem::transmute(device_method(device, 20)) };
        let mut heap = null_mut();
        let desc = HeapDesc {
            kind: 2,
            count: BUFFER_COUNT,
            flags: 0,
            node_mask: 0,
        };
        let hr = unsafe { create(device, &desc, &RTV_HEAP_IID, &mut heap) };
        let heap = unsafe { OwnedInterface::from_output(hr, heap) }?;
        let start: Start = unsafe { std::mem::transmute(method(heap.as_ptr(), 9)) };
        let mut base = 0usize;
        unsafe { start(heap.as_ptr(), &mut base) };
        let stride = unsafe { increment(device, 2) } as usize;
        if base == 0 || stride == 0 {
            return Err(E_INVALIDARG);
        }
        let mut resources = Vec::new();
        let mut rtvs = Vec::new();
        for i in 0..BUFFER_COUNT {
            let mut resource = null_mut();
            let hr = unsafe { chain.get_buffer(i, &mut resource) };
            let resource = unsafe { OwnedInterface::from_output(hr, resource) }?;
            let handle = base.checked_add(i as usize * stride).ok_or(E_INVALIDARG)?;
            unsafe { create_rtv(device, resource.as_ptr(), null_mut(), handle) };
            resources.push(resource);
            rtvs.push(handle);
        }
        record(
            Severity::Info,
            "native-present",
            format!("acquired {} DXGI back buffers and RTVs", resources.len()),
        );
        Ok(Self {
            _heap: heap,
            _resources: resources,
            _rtvs: rtvs,
        })
    }
}

const FACTORY2_IID: Guid = Guid {
    data1: 0x50c8_3a1c,
    data2: 0xe072,
    data3: 0x4c48,
    data4: [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0],
};
const SWAP_CHAIN3_IID: Guid = Guid {
    data1: 0x94d9_9bdb,
    data2: 0xf1f8,
    data3: 0x4ab0,
    data4: [0xb2, 0x36, 0x7d, 0xa0, 0x17, 0x0e, 0xda, 0xb1],
};
const RESOURCE_IID: Guid = Guid {
    data1: 0x6964_42be,
    data2: 0xa72e,
    data3: 0x4059,
    data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
};

#[repr(C)]
struct SwapChainDesc {
    width: u32,
    height: u32,
    format: u32,
    stereo: i32,
    sample_count: u32,
    sample_quality: u32,
    buffer_usage: u32,
    buffer_count: u32,
    scaling: u32,
    swap_effect: u32,
    alpha_mode: u32,
    flags: u32,
}

#[repr(C)]
struct FactoryVtable {
    preceding_methods: [*const c_void; 15],
    create_for_hwnd: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        HWND,
        *const SwapChainDesc,
        *const c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct SwapChainVtable {
    preceding_methods: [*const c_void; 8],
    present: unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT,
    get_buffer:
        unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> HRESULT,
    preceding_index: [*const c_void; 26],
    current_index: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[link(name = "dxgi")]
unsafe extern "system" {
    fn CreateDXGIFactory2(flags: u32, iid: *const Guid, out: *mut *mut c_void) -> HRESULT;
}

/// A windowed SDR flip-model swap chain. The caller owns the HWND and its
/// message loop, and must keep the window alive until this object is dropped.
pub struct NativePresent {
    swap_chain: OwnedInterface,
    device: OwnedInterface,
    queue: OwnedInterface,
    buffers: Option<BackBuffers>,
    width: u32,
    height: u32,
    composition: Option<NativeComposition>,
    flights: [Option<std::mem::ManuallyDrop<FrameFlight>>; BUFFER_COUNT as usize],
}

struct FrameFlight {
    _source: OwnedInterface,
    _back: OwnedInterface,
    list: ClosedComputeList,
    source_readback: Option<Rgba8Readback>,
    readback: Option<Rgba8Readback>,
    fence: NativeFence,
    _queue: OwnedInterface,
    _swap_chain: OwnedInterface,
    _composition: Option<CompositionDraw>,
}

type FrameSample = ([u8; 4], bool, u64);

impl Drop for NativePresent {
    fn drop(&mut self) {
        for flight in &mut self.flights {
            if flight
                .as_ref()
                .is_some_and(|flight| flight.fence.completed_value() == 1)
            {
                drop(std::mem::ManuallyDrop::into_inner(flight.take().unwrap()));
            }
            // shortcut: an unretired flight owns its resources until process
            // exit if the caller abandons the queue without retirement.
        }
    }
}

impl NativePresent {
    /// Presentation must execute on the same DIRECT queue used to create the chain.
    pub fn owns_queue(&self, queue: *mut c_void) -> bool {
        self.queue.as_ptr() == queue
    }

    /// # Safety
    /// queue must be a live native DIRECT ID3D12CommandQueue (not an Xbox
    /// interface or compute queue). hwnd must be a live desktop window.
    pub unsafe fn create(
        hwnd: HWND,
        queue: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<Self, HRESULT> {
        if hwnd.is_null() || queue.is_null() {
            return Err(E_POINTER);
        }
        if width == 0 || height == 0 {
            return Err(E_INVALIDARG);
        }
        let desc = SwapChainDesc {
            width,
            height,
            format: FORMAT,
            stereo: 0,
            sample_count: 1,
            sample_quality: 0,
            buffer_usage: 0x20, // DXGI_USAGE_RENDER_TARGET_OUTPUT
            buffer_count: BUFFER_COUNT,
            scaling: 0,     // DXGI_SCALING_STRETCH
            swap_effect: 4, // DXGI_SWAP_EFFECT_FLIP_DISCARD
            alpha_mode: 3,  // DXGI_ALPHA_MODE_IGNORE
            flags: 0,
        };
        let mut factory = null_mut();
        let hr = unsafe { CreateDXGIFactory2(0, &FACTORY2_IID, &mut factory) };
        record(
            Severity::Info,
            "native-present",
            format!("CreateDXGIFactory2 -> {hr:#010x}"),
        );
        let factory = unsafe { OwnedInterface::from_output(hr, factory)? };
        let mut swap_chain = null_mut();
        let hr = unsafe {
            (factory.vtable::<FactoryVtable>().create_for_hwnd)(
                factory.as_ptr(),
                queue,
                hwnd,
                &desc,
                null_mut(),
                null_mut(),
                &mut swap_chain,
            )
        };
        record(
            Severity::Info,
            "native-present",
            format!("CreateSwapChainForHwnd -> {hr:#010x}"),
        );
        let swap_chain = unsafe { OwnedInterface::from_output(hr, swap_chain)? };
        let mut swap_chain3 = null_mut();
        let hr = unsafe {
            (swap_chain.vtable::<IUnknownVtable>().query_interface)(
                swap_chain.as_ptr(),
                &SWAP_CHAIN3_IID,
                &mut swap_chain3,
            )
        };
        record(
            Severity::Info,
            "native-present",
            format!("QueryInterface IDXGISwapChain3 -> {hr:#010x}"),
        );
        let swap_chain = unsafe { OwnedInterface::from_output(hr, swap_chain3) }?;
        type GetDevice =
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT;
        let get_device: GetDevice = unsafe { std::mem::transmute(method(queue, 7)) };
        let mut device = null_mut();
        let hr = unsafe { get_device(queue, &DEVICE_IID, &mut device) };
        let mut chain = Self {
            swap_chain,
            device: unsafe { OwnedInterface::from_output(hr, device)? },
            queue: unsafe { OwnedInterface::retain(NonNull::new(queue).ok_or(E_POINTER)?) },
            buffers: None,
            width,
            height,
            composition: None,
            flights: std::array::from_fn(|_| None),
        };
        chain.buffers = Some(unsafe { BackBuffers::create(&chain) }?);
        Ok(chain)
    }

    /// Reacquire back buffers only after the associated DIRECT queue retires.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), HRESULT> {
        if width == 0 || height == 0 {
            return Err(E_INVALIDARG);
        }
        if (width, height) == (self.width, self.height) {
            if self.buffers.is_none() {
                self.buffers = Some(unsafe { BackBuffers::create(self) }?);
            }
            return Ok(());
        }
        for index in 0..self.flights.len() {
            self.retire_frame(index)?;
        }
        let fence = unsafe { NativeFence::create(self.device.as_ptr(), 0, 0) }?;
        let hr = unsafe { fence.signal_on(self.queue.as_ptr(), 1) };
        if hr < 0 {
            return Err(hr);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match fence.completed_value() {
                u64::MAX => return Err(0x887a0005u32 as i32),
                1.. => break,
                _ if std::time::Instant::now() >= deadline => return Err(0x800705b4u32 as i32),
                _ => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        self.buffers = None;
        type Resize = unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> HRESULT;
        let resize: Resize = unsafe { std::mem::transmute(method(self.swap_chain.as_ptr(), 13)) };
        let hr = unsafe {
            resize(
                self.swap_chain.as_ptr(),
                BUFFER_COUNT,
                width,
                height,
                FORMAT,
                0,
            )
        };
        if hr < 0 {
            // DXGI leaves the existing buffers in place on a failed resize.
            self.buffers = unsafe { BackBuffers::create(self) }.ok();
            return Err(hr);
        }
        self.width = width;
        self.height = height;
        self.buffers = Some(unsafe { BackBuffers::create(self) }?);
        Ok(())
    }

    pub fn current_index(&self) -> u32 {
        unsafe {
            (self.swap_chain.vtable::<SwapChainVtable>().current_index)(self.swap_chain.as_ptr())
        }
    }

    /// # Safety
    /// out must address a writable COM slot. Success transfers one resource
    /// reference. Release it before destroying or replacing the swap chain.
    pub unsafe fn get_buffer(&self, index: u32, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        unsafe { out.write(null_mut()) };
        if index >= 2 {
            return E_INVALIDARG;
        }
        unsafe {
            (self.swap_chain.vtable::<SwapChainVtable>().get_buffer)(
                self.swap_chain.as_ptr(),
                index,
                &RESOURCE_IID,
                out,
            )
        }
    }

    /// # Safety
    /// Caller must submit the rendered current back buffer on the associated
    /// queue in PRESENT state and coordinate buffer reuse with GPU fences.
    /// Returns DXGI's exact status, including occlusion and device removal.
    pub unsafe fn present(&mut self, sync_interval: u32) -> HRESULT {
        if sync_interval > 4 || self.buffers.is_none() {
            return E_INVALIDARG;
        }
        unsafe {
            (self.swap_chain.vtable::<SwapChainVtable>().present)(
                self.swap_chain.as_ptr(),
                sync_interval,
                0,
            )
        }
    }

    /// Diagnostic presentation of the verified startup clear only.
    /// # Safety
    /// The caller has matched the full plane to the submitted clear on this
    /// DIRECT queue. The source is still in RENDER_TARGET state; no other
    /// queue may access it during the copy or composition.
    pub unsafe fn present_startup_clear(
        &mut self,
        source: *mut c_void,
    ) -> Result<HRESULT, HRESULT> {
        let (width, height) = unsafe { super::xbox_resources::describe_title_resource(source) }
            .and_then(|desc| desc.rgba8_plane_size())
            .ok_or(E_INVALIDARG)?;
        let (hr, sample) = unsafe { self.present_verified_rgba8(source, true)? };
        record(
            Severity::Info,
            "native-present",
            format!(
                "startup DXGI Present -> {hr:#010x}; source={width}x{height} back={}x{} scaled={}",
                self.width,
                self.height,
                (width, height) != (self.width, self.height)
            ),
        );
        if let Some((first, uniform, hash)) = sample {
            record(
                Severity::Info,
                "native-present",
                format!(
                    "startup back buffer GPU readback {}x{} first={first:?} uniform={uniform} fnv1a={hash:016x}",
                    self.width, self.height
                ),
            );
        }
        Ok(hr)
    }

    fn retire_frame(&mut self, index: usize) -> Result<Option<FrameSample>, HRESULT> {
        let Some(flight) = self.flights.get(index).ok_or(E_INVALIDARG)?.as_ref() else {
            return Ok(None);
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match flight.fence.completed_value() {
                u64::MAX => return Err(0x887a0005u32 as i32),
                1.. => break,
                _ if std::time::Instant::now() >= deadline => return Err(0x800705b4u32 as i32),
                _ => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        let flight = std::mem::ManuallyDrop::into_inner(self.flights[index].take().unwrap());
        if let Some(readback) = &flight.source_readback {
            let (first, uniform, hash) = unsafe { readback.inspect()? };
            record(
                Severity::Info,
                "native-present",
                format!("source GPU readback first={first:?} uniform={uniform} fnv1a={hash:016x}"),
            );
            if !uniform && std::env::var_os("UNVI_CAPTURE_NONUNIFORM").is_some() {
                static EXPORTED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !EXPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    for (name, pixels) in [
                        ("original-frame.rgba", Some(readback)),
                        ("back-buffer-frame.rgba", flight.readback.as_ref()),
                    ] {
                        if let Some(pixels) = pixels {
                            if let Err(hr) =
                                unsafe { pixels.export_pixels(std::path::Path::new(name)) }
                            {
                                record(
                                    Severity::Warning,
                                    "native-frame-export",
                                    format!("{name} failed: {hr:#x}"),
                                );
                            }
                        }
                    }
                }
            }
        }
        flight
            .readback
            .as_ref()
            .map(|readback| unsafe { readback.inspect() })
            .transpose()
    }

    /// Presents a complete RGBA8 plane with optional diagnostic readback.
    /// # Safety
    /// Source must be a live native render target on the swap chain device,
    /// in RENDER_TARGET state, with all producers ordered before this call on
    /// the chain's DIRECT queue. The caller excludes conflicting queue access.
    /// The source is restored to RENDER_TARGET on the same queue.
    pub unsafe fn present_verified_rgba8(
        &mut self,
        source: *mut c_void,
        capture: bool,
    ) -> Result<(HRESULT, Option<FrameSample>), HRESULT> {
        let source = NonNull::new(source).ok_or(E_POINTER)?;
        let (width, height) =
            unsafe { super::native_composition::dimensions(source.as_ptr(), true)? };
        let scaled = (width, height) != (self.width, self.height);
        let index = self.current_index() as usize;
        self.retire_frame(index)?;
        let source = unsafe { OwnedInterface::retain(source) };
        let back = self
            .buffers
            .as_ref()
            .and_then(|buffers| buffers._resources.get(index))
            .ok_or(E_INVALIDARG)?
            .clone();
        if back.as_ptr() == source.as_ptr() {
            return Err(E_INVALIDARG);
        }
        let list = unsafe { ComputeCommands::create_for_kind(self.device.as_ptr(), 0)? };
        #[repr(C)]
        struct Transition {
            kind: u32,
            flags: u32,
            resource: *mut c_void,
            subresource: u32,
            before: u32,
            after: u32,
        }
        const _: () = assert!(std::mem::size_of::<Transition>() == 32);
        let transition = |resource, before, after| Transition {
            kind: 0,
            flags: 0,
            resource,
            subresource: u32::MAX,
            before,
            after,
        };
        let barrier: unsafe extern "system" fn(*mut c_void, u32, *const Transition) =
            unsafe { std::mem::transmute(method(list.as_ptr(), 26)) };
        let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(method(list.as_ptr(), 17)) };
        let source_state = if scaled { 0x80 } else { 0x800 };
        let back_state = if scaled { 4 } else { 0x400 };
        let before = [
            transition(
                source.as_ptr(),
                4,
                if capture { 0x800 } else { source_state },
            ),
            transition(back.as_ptr(), 0, back_state),
        ];
        unsafe { barrier(list.as_ptr(), 2, before.as_ptr()) };
        let source_readback = if capture {
            Some(unsafe {
                super::texture_upload::record_rgba8_readback(
                    self.device.as_ptr(),
                    list.as_ptr(),
                    source.as_ptr(),
                )?
            })
        } else {
            None
        };
        if capture && scaled {
            unsafe {
                barrier(
                    list.as_ptr(),
                    1,
                    &transition(source.as_ptr(), 0x800, source_state),
                )
            };
        }
        let composition = if scaled {
            if self.composition.is_none() {
                self.composition =
                    Some(unsafe { NativeComposition::create(self.device.as_ptr())? });
            }
            let compositor = self.composition.as_ref().unwrap();
            Some(unsafe { compositor.record(list.as_ptr(), source.as_ptr(), back.as_ptr())? })
        } else {
            unsafe { copy(list.as_ptr(), back.as_ptr(), source.as_ptr()) };
            None
        };
        let readback = if capture {
            unsafe {
                barrier(
                    list.as_ptr(),
                    1,
                    &transition(back.as_ptr(), back_state, 0x800),
                );
                Some(super::texture_upload::record_rgba8_readback(
                    self.device.as_ptr(),
                    list.as_ptr(),
                    back.as_ptr(),
                )?)
            }
        } else {
            None
        };
        let after = [
            transition(source.as_ptr(), source_state, 4),
            transition(back.as_ptr(), if capture { 0x800 } else { back_state }, 0),
        ];
        unsafe { barrier(list.as_ptr(), 2, after.as_ptr()) };
        let list = list.close()?;
        let fence = unsafe { NativeFence::create(self.device.as_ptr(), 0, 0)? };
        // All references remain live even if signaling or diagnostic retirement fails.
        let live = std::mem::ManuallyDrop::new(FrameFlight {
            _source: source,
            _back: back,
            list,
            source_readback,
            readback,
            fence,
            _queue: self.queue.clone(),
            _swap_chain: self.swap_chain.clone(),
            _composition: composition,
        });
        self.flights[index] = Some(live);
        let live = self.flights[index].as_ref().unwrap();
        unsafe { execute_compute_lists(self.queue.as_ptr(), &[&live.list])? };
        let hr = unsafe { self.present(0) };
        // Present may enqueue additional accesses to the back buffer. Retire
        // the slot only after those accesses, not just the composition list.
        let live = self.flights[index].as_ref().unwrap();
        let signal = unsafe { live.fence.signal_on(self.queue.as_ptr(), 1) };
        if signal < 0 {
            return Err(signal);
        }
        let sample = if capture {
            match self.retire_frame(index) {
                Ok(sample) => sample,
                Err(error) => {
                    record(
                        Severity::Error,
                        "native-present",
                        format!("frame readback failed: {error:#010x}"),
                    );
                    None
                }
            }
        } else {
            None
        };
        Ok((hr, sample))
    }
}

const _: () = {
    assert!(std::mem::size_of::<SwapChainDesc>() == 48);
    assert!(std::mem::size_of::<Plane>() == 72);
    assert!(std::mem::offset_of!(Plane, resources) == 16);
    assert!(
        std::mem::offset_of!(FactoryVtable, create_for_hwnd) == 15 * std::mem::size_of::<usize>()
    );
    assert!(
        std::mem::offset_of!(SwapChainVtable, current_index) == 36 * std::mem::size_of::<usize>()
    );
};

#[cfg(test)]
mod plane_tests {
    use super::*;

    #[test]
    fn full_frame_contract_rejects_crop_and_partial_destination() {
        let dest = Some([0, 0, 1.0f32.to_bits(), 1.0f32.to_bits()]);
        assert!(full_frame_rects(Some([0, 0, 3840, 2160]), dest, 3840, 2160));
        assert!(!full_frame_rects(
            Some([1, 0, 3840, 2160]),
            dest,
            3840,
            2160
        ));
        assert!(!full_frame_rects(
            Some([0, 0, 3840, 2160]),
            Some([0, 0, 0, 0]),
            3840,
            2160
        ));
        assert!(!full_frame_rects(None, dest, 3840, 2160));
    }
}
