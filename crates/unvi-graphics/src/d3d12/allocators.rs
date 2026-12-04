//! Xbox command allocator header.

use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicU32, Ordering, fence};

use windows_sys::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE, E_POINTER, S_OK};
use windows_sys::core::HRESULT;

use super::Guid;
use super::com::{IUNKNOWN_IID, IUnknownVtable, OwnedInterface};
use super::queue::COMPUTE;
use crate::{GraphicsCall, record_call};

const ALLOCATOR_IID: Guid = Guid {
    data1: 0x6102_dee4,
    data2: 0xaf59,
    data3: 0x4b09,
    data4: [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
};
const ALLOCATOR_IIDS: [Guid; 5] = [
    IUNKNOWN_IID,
    ALLOCATOR_IID,
    Guid {
        data1: 0xc4fe_c28f,
        data2: 0x7966,
        data3: 0x4e95,
        data4: [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8],
    },
    Guid {
        data1: 0x905d_b94b,
        data2: 0xa00c,
        data3: 0x4140,
        data4: [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57],
    },
    Guid {
        data1: 0x63ee_58fb,
        data2: 0x1268,
        data3: 0x4835,
        data4: [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6],
    },
];

#[repr(C)]
struct DeviceAllocatorVtable {
    preceding_methods: [*const c_void; 9],
    create_command_allocator:
        unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct AllocatorVtable {
    unknown: IUnknownVtable,
    get_private_data:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut u32, *mut c_void) -> HRESULT,
    set_private_data:
        unsafe extern "system" fn(*mut c_void, *const Guid, u32, *const c_void) -> HRESULT,
    set_private_data_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *const c_void) -> HRESULT,
    set_name: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    get_device: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct Allocator {
    vtable: &'static AllocatorVtable,
    device_bits: u32,
    refs: AtomicU32,
    kind: u32,
    native: OwnedInterface,
    native_device: OwnedInterface,
    parent: OwnedInterface,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::offset_of!(Allocator, kind) == 0x10);

static ALLOCATOR_VTABLE: AllocatorVtable = AllocatorVtable {
    unknown: IUnknownVtable {
        query_interface,
        add_ref,
        release,
    },
    get_private_data,
    set_private_data,
    set_private_data_interface,
    set_name,
    get_device,
    reset,
};

/// Owns the allocator proxy's standard COM interface.
pub struct XboxCommandAllocator(OwnedInterface);

impl XboxCommandAllocator {
    /// Creates a direct or compute allocator backed by the Windows device.
    ///
    /// # Safety
    /// Non-null pointers must name a live Windows `ID3D12Device` and its live
    /// COM parent identity that the caller expects from `GetDevice`. The parent
    /// must support calls from the threads that use the proxy.
    pub unsafe fn create(
        native_device: *mut c_void,
        parent: *mut c_void,
        kind: u32,
    ) -> Result<Self, HRESULT> {
        let native_device = NonNull::new(native_device).ok_or(E_POINTER)?;
        let parent = NonNull::new(parent).ok_or(E_POINTER)?;
        if !matches!(kind, 0 | COMPUTE) {
            return Err(E_INVALIDARG);
        }
        // SAFETY: the caller supplies live interfaces and the proxy retains its own references.
        unsafe {
            let native = create_native_allocator(native_device.as_ptr(), kind)?;
            let allocator = Box::new(Allocator {
                vtable: &ALLOCATOR_VTABLE,
                device_bits: 0,
                refs: AtomicU32::new(1),
                kind,
                native,
                native_device: OwnedInterface::retain(native_device),
                parent: OwnedInterface::retain(parent),
            });
            OwnedInterface::from_output(S_OK, Box::into_raw(allocator).cast()).map(Self)
        }
    }

    /// Borrows the standard COM prefix for the lifetime of this reference.
    /// Reset requires completed GPU work and exclusive access to the allocator.
    pub fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    pub(super) fn compute_target(&self) -> Result<(*mut c_void, OwnedInterface), HRESULT> {
        // SAFETY: self owns a proxy reference whose storage has this layout.
        let proxy = unsafe { allocator(self.as_ptr()) };
        if proxy.kind != COMPUTE {
            return Err(E_INVALIDARG);
        }
        Ok((proxy.native_device.as_ptr(), proxy.native.clone()))
    }
}

pub(super) unsafe fn create_native_allocator(
    device: *mut c_void,
    kind: u32,
) -> Result<OwnedInterface, HRESULT> {
    record_call(
        GraphicsCall::CreateCommandAllocator,
        "ID3D12Device",
        "CreateCommandAllocator",
    );
    let mut out = null_mut();
    // SAFETY: callers provide a live native device and out receives one reference.
    unsafe {
        let vtable = &*device.cast::<*const DeviceAllocatorVtable>().read();
        let hr = (vtable.create_command_allocator)(device, kind, &ALLOCATOR_IID, &mut out);
        OwnedInterface::from_output(hr, out)
    }
}

unsafe fn allocator<'a>(this: *mut c_void) -> &'a Allocator {
    // SAFETY: COM methods receive a live proxy allocated as Allocator.
    unsafe { &*this.cast() }
}

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM supplies a writable output slot and a readable IID when non-null.
    unsafe {
        out.write(null_mut());
        let Some(iid) = iid.as_ref() else {
            return E_POINTER;
        };
        if !ALLOCATOR_IIDS.contains(iid) {
            return E_NOINTERFACE;
        }
        add_ref(this);
        out.write(this);
    }
    S_OK
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: the caller holds a live COM reference.
    unsafe { allocator(this) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: the caller releases one live reference.
    let old = unsafe { allocator(this) }
        .refs
        .fetch_sub(1, Ordering::Release);
    if old == 1 {
        fence(Ordering::Acquire);
        // SAFETY: the last reference owns the allocation.
        unsafe { drop(Box::from_raw(this.cast::<Allocator>())) };
    }
    old - 1
}

unsafe extern "system" fn get_private_data(
    this: *mut c_void,
    key: *const Guid,
    size: *mut u32,
    data: *mut c_void,
) -> HRESULT {
    // SAFETY: the caller uses the standard COM ABI and the proxy owns the native allocator.
    unsafe {
        let native = &allocator(this).native;
        (native.vtable::<AllocatorVtable>().get_private_data)(native.as_ptr(), key, size, data)
    }
}

unsafe extern "system" fn set_private_data(
    this: *mut c_void,
    key: *const Guid,
    size: u32,
    data: *const c_void,
) -> HRESULT {
    // SAFETY: the caller uses the standard COM ABI and the proxy owns the native allocator.
    unsafe {
        let native = &allocator(this).native;
        (native.vtable::<AllocatorVtable>().set_private_data)(native.as_ptr(), key, size, data)
    }
}

unsafe extern "system" fn set_private_data_interface(
    this: *mut c_void,
    key: *const Guid,
    object: *const c_void,
) -> HRESULT {
    // SAFETY: the caller uses the standard COM ABI and the proxy owns the native allocator.
    unsafe {
        let native = &allocator(this).native;
        (native
            .vtable::<AllocatorVtable>()
            .set_private_data_interface)(native.as_ptr(), key, object)
    }
}

unsafe extern "system" fn set_name(this: *mut c_void, name: *const u16) -> HRESULT {
    // SAFETY: the caller uses the standard COM ABI and the proxy owns the native allocator.
    unsafe {
        let native = &allocator(this).native;
        (native.vtable::<AllocatorVtable>().set_name)(native.as_ptr(), name)
    }
}

unsafe extern "system" fn get_device(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the output is writable and the proxy owns a reference to its parent.
    unsafe {
        out.write(null_mut());
        if iid.is_null() {
            return E_POINTER;
        }
        let parent = &allocator(this).parent;
        (parent.vtable::<IUnknownVtable>().query_interface)(parent.as_ptr(), iid, out)
    }
}

unsafe extern "system" fn reset(this: *mut c_void) -> HRESULT {
    // SAFETY: the caller guarantees there is no recording or GPU work using this allocator.
    unsafe {
        let native = &allocator(this).native;
        (native.vtable::<AllocatorVtable>().reset)(native.as_ptr())
    }
}
