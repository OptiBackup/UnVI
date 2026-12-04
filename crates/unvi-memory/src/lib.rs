#![deny(unsafe_op_in_unsafe_fn)]

pub mod observer;
pub mod xmem;

use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
pub const PAGE_READWRITE: u32 = 0x04;
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
    fn VirtualProtect(
        address: *mut c_void,
        size: usize,
        protect: u32,
        old_protect: *mut u32,
    ) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    InvalidSize,
    AllocationFailed,
    ProtectionFailed,
    ReleaseFailed,
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize => f.write_str("memory size must be non-zero"),
            Self::AllocationFailed => f.write_str("VirtualAlloc failed"),
            Self::ProtectionFailed => f.write_str("VirtualProtect failed"),
            Self::ReleaseFailed => f.write_str("VirtualFree failed"),
        }
    }
}

impl std::error::Error for MemoryError {}

pub struct Allocation {
    base: NonNull<u8>,
    size: usize,
}

impl Allocation {
    pub fn new(size: usize) -> Result<Self, MemoryError> {
        if size == 0 {
            return Err(MemoryError::InvalidSize);
        }
        // SAFETY: VirtualAlloc owns the returned committed region until VirtualFree.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                size,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        let base = NonNull::new(base.cast()).ok_or(MemoryError::AllocationFailed)?;
        Ok(Self { base, size })
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: this allocation exclusively owns `size` writable bytes.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.size) }
    }
}

impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: `base` is the base returned by VirtualAlloc and is released once.
        unsafe {
            let _ = VirtualFree(self.base.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}

pub unsafe fn protect(
    address: *mut c_void,
    size: usize,
    new_protection: u32,
) -> Result<u32, MemoryError> {
    if address.is_null() || size == 0 {
        return Err(MemoryError::InvalidSize);
    }
    let mut old_protection = 0;
    // SAFETY: caller guarantees the range belongs to the current process.
    let success = unsafe { VirtualProtect(address, size, new_protection, &mut old_protection) };
    if success == 0 {
        return Err(MemoryError::ProtectionFailed);
    }
    Ok(old_protection)
}

pub unsafe fn restore_protection(
    address: *mut c_void,
    size: usize,
    protection: u32,
) -> Result<(), MemoryError> {
    // SAFETY: caller passes the same valid range returned by `protect`.
    unsafe { protect(address, size, protection) }.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_allocation_is_readable_and_writable() {
        let mut allocation = Allocation::new(4096).unwrap();
        allocation.as_mut_slice()[17] = 0x5A;
        assert_eq!(allocation.as_mut_slice()[17], 0x5A);
    }

    #[test]
    fn zero_sized_allocations_are_rejected() {
        assert_eq!(Allocation::new(0).err(), Some(MemoryError::InvalidSize));
    }
}
