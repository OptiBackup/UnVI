use std::ffi::c_void;
use std::ptr::NonNull;

use windows_sys::Win32::Foundation::E_FAIL;
use windows_sys::core::HRESULT;

use super::Guid;

pub(super) const IUNKNOWN_IID: Guid = Guid {
    data1: 0,
    data2: 0,
    data3: 0,
    data4: [0xc0, 0, 0, 0, 0, 0, 0, 0x46],
};

#[repr(C)]
pub(super) struct IUnknownVtable {
    pub(super) query_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    pub(super) add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    pub(super) release: unsafe extern "system" fn(*mut c_void) -> u32,
}

pub(super) struct OwnedInterface(NonNull<c_void>);

impl OwnedInterface {
    /// `pointer` must name a live COM interface for the duration of the retain.
    pub(super) unsafe fn retain(pointer: NonNull<c_void>) -> Self {
        let interface = Self(pointer);
        // SAFETY: the live interface begins with IUnknown.
        unsafe { (interface.vtable::<IUnknownVtable>().add_ref)(pointer.as_ptr()) };
        interface
    }

    /// On success, `out` must be null or a COM interface transferring one reference.
    pub(super) unsafe fn from_output(hr: HRESULT, out: *mut c_void) -> Result<Self, HRESULT> {
        if hr < 0 {
            return Err(hr);
        }
        NonNull::new(out).map(Self).ok_or(E_FAIL)
    }

    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    #[cfg(test)]
    pub(super) fn query(&self, iid: &Guid) -> Result<Self, HRESULT> {
        let mut out = std::ptr::null_mut();
        // SAFETY: self is live and both arguments match QueryInterface's ABI.
        unsafe {
            let hr =
                (self.vtable::<IUnknownVtable>().query_interface)(self.as_ptr(), iid, &mut out);
            Self::from_output(hr, out)
        }
    }

    /// `T` must match the initial slots of this interface's native vtable.
    pub(super) unsafe fn vtable<T>(&self) -> &T {
        // SAFETY: a live native COM interface begins with its vtable pointer.
        unsafe { &*self.as_ptr().cast::<*const T>().read() }
    }
}

impl Drop for OwnedInterface {
    fn drop(&mut self) {
        // SAFETY: the owned reference is live and every COM vtable begins with IUnknown.
        unsafe { (self.vtable::<IUnknownVtable>().release)(self.as_ptr()) };
    }
}

impl Clone for OwnedInterface {
    fn clone(&self) -> Self {
        // SAFETY: self already owns a live reference.
        unsafe { Self::retain(self.0) }
    }
}
