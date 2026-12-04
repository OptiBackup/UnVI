#![deny(unsafe_op_in_unsafe_fn)]

pub mod patch;
pub mod pattern;

use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt;
use std::mem::align_of;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};

use unvi_diagnostics::{Severity, metrics, record};
use unvi_memory::{PAGE_READWRITE, protect, restore_protection};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    Iat,
    VTable,
    Inline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookError {
    InvalidSlot,
    TargetChanged,
    Protection,
    HookNotFound,
    AlreadyRemoved,
    InlineBackendUnavailable,
}

impl fmt::Display for HookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSlot => f.write_str("hook slot is null or misaligned"),
            Self::TargetChanged => f.write_str("hook slot no longer contains the expected pointer"),
            Self::Protection => f.write_str("could not change or restore page protection"),
            Self::HookNotFound => f.write_str("hook identifier was not found"),
            Self::AlreadyRemoved => f.write_str("hook was already removed"),
            Self::InlineBackendUnavailable => {
                f.write_str("no verified x64 inline-hook backend is installed")
            }
        }
    }
}

impl std::error::Error for HookError {}

#[derive(Debug, Clone, Copy)]
struct PointerHook {
    slot: usize,
    original: usize,
    replacement: usize,
    active: bool,
}

impl PointerHook {
    unsafe fn install(
        slot: *mut *mut c_void,
        expected: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<Self, HookError> {
        if slot.is_null() || (slot as usize) % align_of::<AtomicPtr<c_void>>() != 0 {
            return Err(HookError::InvalidSlot);
        }
        // SAFETY: the caller supplies a valid, aligned pointer slot in this process.
        let old_protection = unsafe {
            protect(
                slot.cast(),
                std::mem::size_of::<*mut c_void>(),
                PAGE_READWRITE,
            )
        }
        .map_err(|_| HookError::Protection)?;
        // SAFETY: slot alignment and size match AtomicPtr, and the range is writable.
        let atomic = unsafe { &*slot.cast::<AtomicPtr<c_void>>() };
        let exchanged =
            atomic.compare_exchange(expected, replacement, Ordering::AcqRel, Ordering::Acquire);
        // SAFETY: restore the protection returned for this exact slot.
        let restored = unsafe {
            restore_protection(
                slot.cast(),
                std::mem::size_of::<*mut c_void>(),
                old_protection,
            )
        };
        if restored.is_err() {
            if exchanged.is_ok() {
                // SAFETY: the slot remains in this process; best-effort rollback.
                let rollback_protection = unsafe {
                    protect(
                        slot.cast(),
                        std::mem::size_of::<*mut c_void>(),
                        PAGE_READWRITE,
                    )
                };
                if rollback_protection.is_ok() {
                    let _ = atomic.compare_exchange(
                        replacement,
                        expected,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    // SAFETY: restore the protection observed by the rollback call.
                    let _ = unsafe {
                        restore_protection(
                            slot.cast(),
                            std::mem::size_of::<*mut c_void>(),
                            rollback_protection.unwrap(),
                        )
                    };
                }
            }
            return Err(HookError::Protection);
        }
        if exchanged.is_err() {
            return Err(HookError::TargetChanged);
        }
        Ok(Self {
            slot: slot as usize,
            original: expected as usize,
            replacement: replacement as usize,
            active: true,
        })
    }

    unsafe fn remove(&mut self) -> Result<(), HookError> {
        if !self.active {
            return Err(HookError::AlreadyRemoved);
        }
        let slot = self.slot as *mut *mut c_void;
        // SAFETY: this hook retains the slot address supplied during installation.
        let old_protection = unsafe {
            protect(
                slot.cast(),
                std::mem::size_of::<*mut c_void>(),
                PAGE_READWRITE,
            )
        }
        .map_err(|_| HookError::Protection)?;
        // SAFETY: the slot remains aligned and valid while the hook is registered.
        let atomic = unsafe { &*slot.cast::<AtomicPtr<c_void>>() };
        let exchanged = atomic.compare_exchange(
            self.replacement as *mut c_void,
            self.original as *mut c_void,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        // SAFETY: restore original page protection.
        let restored = unsafe {
            restore_protection(
                slot.cast(),
                std::mem::size_of::<*mut c_void>(),
                old_protection,
            )
        };
        if exchanged.is_ok() {
            self.active = false;
        }
        if restored.is_err() {
            return Err(HookError::Protection);
        }
        if exchanged.is_err() {
            return Err(HookError::TargetChanged);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HookRecord {
    pub id: u64,
    pub kind: HookKind,
    pub slot: usize,
    pub original: usize,
    pub replacement: usize,
}

#[derive(Debug, Clone)]
pub struct InlineHookSpec {
    pub target: usize,
    pub replacement: usize,
    pub expected_bytes: Vec<u8>,
    pub module_sha256: [u8; 32],
}

/// Backend contract for instruction-aware x64 detours. Implementations must
/// relocate RIP-relative operands and branches, coordinate other threads,
/// and validate the module fingerprint before changing executable bytes.
pub trait InlineHookBackend {
    type Handle;

    fn install(&mut self, spec: &InlineHookSpec) -> Result<Self::Handle, HookError>;
    fn remove(&mut self, handle: Self::Handle) -> Result<(), HookError>;
}

#[derive(Default)]
pub struct HookManager {
    next_id: u64,
    hooks: HashMap<u64, (HookRecord, PointerHook)>,
}

impl HookManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub unsafe fn install_iat(
        &mut self,
        slot: *mut *mut c_void,
        expected: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<HookRecord, HookError> {
        // SAFETY: caller provides an IAT slot in a loaded module.
        unsafe { self.install(HookKind::Iat, slot, expected, replacement) }
    }

    pub unsafe fn install_vtable(
        &mut self,
        slot: *mut *mut c_void,
        expected: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<HookRecord, HookError> {
        // SAFETY: caller provides a writable vtable entry in a live object.
        unsafe { self.install(HookKind::VTable, slot, expected, replacement) }
    }

    unsafe fn install(
        &mut self,
        kind: HookKind,
        slot: *mut *mut c_void,
        expected: *mut c_void,
        replacement: *mut c_void,
    ) -> Result<HookRecord, HookError> {
        // SAFETY: forwarded from the public install methods.
        let hook = unsafe { PointerHook::install(slot, expected, replacement)? };
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let hook_record = HookRecord {
            id: self.next_id,
            kind,
            slot: hook.slot,
            original: hook.original,
            replacement: hook.replacement,
        };
        self.hooks.insert(hook_record.id, (hook_record, hook));
        metrics().installed_hook();
        record(
            Severity::Info,
            "hooks",
            format!("installed {kind:?} hook {}", hook_record.id),
        );
        Ok(hook_record)
    }

    pub unsafe fn remove(&mut self, id: u64) -> Result<HookRecord, HookError> {
        let Some((record_entry, hook)) = self.hooks.get_mut(&id) else {
            return Err(HookError::HookNotFound);
        };
        // SAFETY: hook record owns the slot metadata and remains registered.
        let removal = unsafe { hook.remove() };
        let hook_record = *record_entry;
        if !hook.active {
            self.hooks.remove(&id);
        }
        removal?;
        record(Severity::Info, "hooks", format!("removed hook {id}"));
        Ok(hook_record)
    }

    pub fn snapshot(&self) -> Vec<HookRecord> {
        self.hooks.values().map(|(record, _)| *record).collect()
    }
}

fn global_manager() -> &'static Mutex<HookManager> {
    static MANAGER: OnceLock<Mutex<HookManager>> = OnceLock::new();
    MANAGER.get_or_init(|| Mutex::new(HookManager::new()))
}

pub fn installed_hooks() -> Vec<HookRecord> {
    global_manager()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .snapshot()
}

pub unsafe fn install_global_iat(
    slot: *mut *mut c_void,
    expected: *mut c_void,
    replacement: *mut c_void,
) -> Result<HookRecord, HookError> {
    let mut manager = global_manager()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // SAFETY: caller provides a live IAT slot and expected pointer.
    unsafe { manager.install_iat(slot, expected, replacement) }
}

pub unsafe fn install_global_vtable(
    slot: *mut *mut c_void,
    expected: *mut c_void,
    replacement: *mut c_void,
) -> Result<HookRecord, HookError> {
    let mut manager = global_manager()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // SAFETY: caller provides a live vtable entry and expected pointer.
    unsafe { manager.install_vtable(slot, expected, replacement) }
}

pub unsafe fn remove_global(id: u64) -> Result<HookRecord, HookError> {
    let mut manager = global_manager()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // SAFETY: manager validates the identifier and slot lifecycle.
    unsafe { manager.remove(id) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iat_pointer_hook_installs_and_restores() {
        let mut slot = 0x1111usize as *mut c_void;
        let expected = slot;
        let replacement = 0x2222usize as *mut c_void;
        let mut manager = HookManager::new();
        let hook = unsafe {
            manager
                .install_iat(&mut slot, expected, replacement)
                .unwrap()
        };
        assert_eq!(slot, replacement);
        unsafe { manager.remove(hook.id).unwrap() };
        assert_eq!(slot, expected);
    }

    #[test]
    fn hook_does_not_overwrite_a_changed_target() {
        let mut slot = 0x3333usize as *mut c_void;
        let error = unsafe {
            PointerHook::install(
                &mut slot,
                0x1111usize as *mut c_void,
                0x2222usize as *mut c_void,
            )
        }
        .unwrap_err();
        assert_eq!(error, HookError::TargetChanged);
        assert_eq!(slot, 0x3333usize as *mut c_void);
    }
}
