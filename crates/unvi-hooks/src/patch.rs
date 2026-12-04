//! Reversible code patches in the style of injector: raw writes, NOPs,
//! JMP and CALL rewrites. Each patch keeps the bytes it replaced.

use std::ffi::c_void;
use std::fmt;

use unvi_diagnostics::{Severity, record};
use unvi_memory::{PAGE_EXECUTE_READWRITE, protect, restore_protection};

const NOP: u8 = 0x90;
const JMP_REL32: u8 = 0xE9;
const CALL_REL32: u8 = 0xE8;
const REL32_LEN: usize = 5;
/// `jmp qword ptr [rip+0]` followed by the absolute target.
const JMP_ABS64: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JMP_ABS64_LEN: usize = JMP_ABS64.len() + 8;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchError {
    Empty,
    Protection,
    OutOfRel32Range { from: usize, to: usize },
    BytesChanged { address: usize },
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("patch has no bytes"),
            Self::Protection => f.write_str("could not change or restore page protection"),
            Self::OutOfRel32Range { from, to } => {
                write!(f, "rel32 from {from:#x} cannot reach {to:#x}")
            }
            Self::BytesChanged { address } => {
                write!(f, "patched bytes at {address:#x} changed before restore")
            }
        }
    }
}

impl std::error::Error for PatchError {}

#[derive(Debug)]
#[must_use = "dropping a Patch keeps the bytes patched but loses the restore data"]
pub struct Patch {
    pub address: usize,
    original: Vec<u8>,
    written: Vec<u8>,
}

impl Patch {
    pub fn original(&self) -> &[u8] {
        &self.original
    }

    /// Writes the original bytes back if the patched bytes are still intact.
    ///
    /// # Safety
    /// No thread may execute the patched range while it is restored.
    pub unsafe fn restore(self) -> Result<(), PatchError> {
        // SAFETY: the range was writable when this patch was applied.
        let current =
            unsafe { std::slice::from_raw_parts(self.address as *const u8, self.written.len()) };
        if current != self.written {
            return Err(PatchError::BytesChanged {
                address: self.address,
            });
        }
        // SAFETY: same range and length as the original write.
        unsafe { write_raw(self.address, &self.original) }?;
        record(
            Severity::Info,
            "patch",
            format!("restored {:#x}", self.address),
        );
        Ok(())
    }
}

/// Replaces `bytes.len()` bytes at `address`.
///
/// # Safety
/// `address` must be mapped in this process and no thread may execute the
/// range while it is written.
pub unsafe fn write_bytes(address: usize, bytes: &[u8]) -> Result<Patch, PatchError> {
    if bytes.is_empty() {
        return Err(PatchError::Empty);
    }
    // SAFETY: the caller guarantees the range is mapped.
    let original =
        unsafe { std::slice::from_raw_parts(address as *const u8, bytes.len()) }.to_vec();
    // SAFETY: forwarded from the caller.
    unsafe { write_raw(address, bytes) }?;
    record(
        Severity::Info,
        "patch",
        format!("wrote {} bytes at {address:#x}", bytes.len()),
    );
    Ok(Patch {
        address,
        original,
        written: bytes.to_vec(),
    })
}

/// # Safety
/// Same contract as [`write_bytes`].
pub unsafe fn make_nop(address: usize, len: usize) -> Result<Patch, PatchError> {
    // SAFETY: forwarded from the caller.
    unsafe { write_bytes(address, &vec![NOP; len]) }
}

/// Writes `jmp rel32` when `target` is within ±2 GiB, otherwise a 14-byte
/// absolute jump. Check [`Patch::original`] length to know how many
/// instruction bytes were overwritten.
///
/// # Safety
/// Same contract as [`write_bytes`]; the overwritten bytes must end on an
/// instruction boundary or be unreachable.
pub unsafe fn make_jmp(address: usize, target: usize) -> Result<Patch, PatchError> {
    let bytes = match rel32_instruction(JMP_REL32, address, target) {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => {
            let mut bytes = JMP_ABS64.to_vec();
            bytes.extend_from_slice(&(target as u64).to_le_bytes());
            debug_assert_eq!(bytes.len(), JMP_ABS64_LEN);
            bytes
        }
    };
    // SAFETY: forwarded from the caller.
    unsafe { write_bytes(address, &bytes) }
}

/// Writes `call rel32`.
///
/// shortcut: fails when `target` is farther than ±2 GiB, add a near stub allocator when a DLL hook needs it.
///
/// # Safety
/// Same contract as [`write_bytes`].
pub unsafe fn make_call(address: usize, target: usize) -> Result<Patch, PatchError> {
    let bytes = rel32_instruction(CALL_REL32, address, target)?;
    // SAFETY: forwarded from the caller.
    unsafe { write_bytes(address, &bytes) }
}

fn rel32_instruction(
    opcode: u8,
    address: usize,
    target: usize,
) -> Result<[u8; REL32_LEN], PatchError> {
    let next = address.wrapping_add(REL32_LEN) as i64;
    let displacement =
        i32::try_from(target as i64 - next).map_err(|_| PatchError::OutOfRel32Range {
            from: address,
            to: target,
        })?;
    let mut bytes = [opcode, 0, 0, 0, 0];
    bytes[1..].copy_from_slice(&displacement.to_le_bytes());
    Ok(bytes)
}

unsafe fn write_raw(address: usize, bytes: &[u8]) -> Result<(), PatchError> {
    let pointer = address as *mut c_void;
    // SAFETY: the caller guarantees the range is mapped in this process.
    let old_protection = unsafe { protect(pointer, bytes.len(), PAGE_EXECUTE_READWRITE) }
        .map_err(|_| PatchError::Protection)?;
    // SAFETY: the range is now writable and has exactly `bytes.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast(), bytes.len()) };
    // SAFETY: restore the protection returned for this exact range.
    let restored = unsafe { restore_protection(pointer, bytes.len(), old_protection) };
    // SAFETY: the current process handle and range are valid.
    unsafe { FlushInstructionCache(GetCurrentProcess(), pointer, bytes.len()) };
    restored.map_err(|_| PatchError::Protection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unvi_memory::Allocation;

    #[test]
    fn encodes_rel32_and_rejects_far_targets() {
        assert_eq!(
            rel32_instruction(CALL_REL32, 0x1000, 0x1010).unwrap(),
            [0xE8, 0x0B, 0, 0, 0]
        );
        assert_eq!(
            rel32_instruction(JMP_REL32, 0x1000, 0x1000).unwrap(),
            [0xE9, 0xFB, 0xFF, 0xFF, 0xFF]
        );
        assert!(rel32_instruction(CALL_REL32, 0x1000, 0x1_0000_1000).is_err());
    }

    #[test]
    fn patches_and_restores_bytes() {
        let mut memory = Allocation::new(0x1000).unwrap();
        memory.as_mut_slice()[..4].copy_from_slice(&[1, 2, 3, 4]);
        let base = memory.as_ptr() as usize;
        let patch = unsafe { make_nop(base, 3) }.unwrap();
        assert_eq!(&memory.as_mut_slice()[..4], &[NOP, NOP, NOP, 4]);
        assert_eq!(patch.original(), &[1, 2, 3]);
        unsafe { patch.restore() }.unwrap();
        assert_eq!(&memory.as_mut_slice()[..4], &[1, 2, 3, 4]);
    }

    #[test]
    fn far_jump_uses_absolute_form() {
        let mut memory = Allocation::new(0x1000).unwrap();
        let base = memory.as_ptr() as usize;
        let far = base.wrapping_add(0x1_0000_0000);
        let patch = unsafe { make_jmp(base, far) }.unwrap();
        assert_eq!(patch.original().len(), JMP_ABS64_LEN);
        assert_eq!(&memory.as_mut_slice()[..6], &JMP_ABS64);
        assert_eq!(&memory.as_mut_slice()[6..14], &(far as u64).to_le_bytes());
    }

    #[test]
    fn restore_refuses_overwritten_patch() {
        let mut memory = Allocation::new(0x1000).unwrap();
        let base = memory.as_ptr() as usize;
        let patch = unsafe { make_nop(base, 2) }.unwrap();
        memory.as_mut_slice()[0] = 0xCC;
        assert_eq!(
            unsafe { patch.restore() },
            Err(PatchError::BytesChanged { address: base })
        );
    }
}
