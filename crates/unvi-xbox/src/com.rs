//! Minimal COM-style object ABI shared by Xbox/GDK interfaces ported into UnVI.

pub type HResult = i32;
#[allow(non_camel_case_types)]
pub type HRESULT = HResult;

pub const S_OK: HRESULT = 0;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }
}

impl std::fmt::Display for Guid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let d = self.data4;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.data1, self.data2, self.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
        )
    }
}

/// The first word is the interface vtable pointer. `area` is local diagnostic
/// state and is not part of the foreign interface contract.
#[repr(C)]
pub struct Object {
    vtable: *const *const (),
    area: &'static str,
}

// SAFETY: the vtable points to a static array of function addresses.
unsafe impl Sync for Object {}

impl Object {
    pub const fn new<const N: usize>(area: &'static str, methods: &'static Methods<N>) -> Self {
        Self {
            vtable: methods.0.as_ptr(),
            area,
        }
    }
}

/// Vtable entries are raw function addresses in ABI slot order.
pub struct Methods<const N: usize>(pub [*const (); N]);

// SAFETY: vtable entries are immutable function addresses.
unsafe impl<const N: usize> Sync for Methods<N> {}

pub extern "system" fn add_ref(_: *const Object) -> u32 {
    1
}

pub extern "system" fn missing<const SLOT: usize>(this: *const Object) -> HRESULT {
    // SAFETY: the caller owns a live interface object returned by UnVI.
    let area = unsafe { (*this).area };
    tracing::warn!(
        area,
        slot = format_args!("{:#x}", SLOT * 8),
        "Xbox interface method not implemented"
    );
    E_NOTIMPL
}

pub fn put<T>(out: *mut T, value: T) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: non-null and the foreign ABI provides storage for `T`.
    unsafe { out.write(value) };
    S_OK
}

#[cfg(test)]
pub(crate) fn method<F: Copy>(object: &Object, slot: usize) -> F {
    // SAFETY: tests supply the signature and byte offset of the vtable slot.
    unsafe { std::mem::transmute_copy(&*object.vtable.add(slot / 8)) }
}
