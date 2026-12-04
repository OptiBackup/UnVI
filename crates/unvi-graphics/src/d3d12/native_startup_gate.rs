//! Native fence for the title's CPU-published startup gate.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER};
use windows_sys::core::HRESULT;

use super::fence::NativeFence;

struct Gate {
    address: u64,
    fence: NativeFence,
    lists: HashSet<usize>,
}

// The CPU producer and queue consumers are serialized by the mutex.
unsafe impl Send for Gate {}

fn gate() -> &'static Mutex<Option<Gate>> {
    static GATE: OnceLock<Mutex<Option<Gate>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(None))
}

fn matches_gate(
    address: u64,
    published: u64,
    comparison: u32,
    reference: u64,
    flags: u32,
    observed: u64,
) -> bool {
    // GREATER_EQUAL on the published gate, already true in CPU memory when recorded.
    address == published && comparison == 7 && flags == 1 && reference >= 1 && observed >= reference
}

/// # Safety
/// Device must be live, and the verified CPU initialization store must
/// have published the value at this address before calling this function.
pub unsafe fn publish(device: *mut c_void, address: u64, observed: u64) -> Result<(), HRESULT> {
    if device.is_null() || address == 0 {
        return Err(E_POINTER);
    }
    if observed != 1 || address % 8 != 0 {
        return Err(E_INVALIDARG);
    }
    let mut state = gate().lock().unwrap_or_else(|e| e.into_inner());
    // shortcut: the verified startup allocation lives for the process;
    // add a device/epoch teardown hook before supporting reinitialization.
    if state.is_some() {
        return Err(E_NOTIMPL);
    }
    let fence = unsafe { NativeFence::create(device, 0, 0) }?;
    let hr = fence.signal_cpu(observed);
    if hr < 0 {
        return Err(hr);
    }
    *state = Some(Gate {
        address,
        fence,
        lists: HashSet::new(),
    });
    Ok(())
}

/// Only the known, already-published startup gate can move to a queue
/// boundary. Unresolved or mutable GPU memory waits must not take this path.
pub fn record_wait(
    list: usize,
    address: u64,
    comparison: u32,
    reference: u64,
    flags: u32,
    observed: u64,
) -> Result<(), HRESULT> {
    let mut state = gate().lock().unwrap_or_else(|e| e.into_inner());
    let gate = state.as_mut().ok_or(E_NOTIMPL)?;
    if list == 0
        || !matches_gate(
            address,
            gate.address,
            comparison,
            reference,
            flags,
            observed,
        )
    {
        return Err(E_NOTIMPL);
    }
    // The title advances the gate from the CPU (1 at startup, 2 after the legal
    // screens); the fence mirrors the value the CPU already stored.
    // shortcut: assumes the gate only grows, as observed; a gate the CPU lowers
    // between recording and execution needs the producing store hooked.
    let mut completed = gate.fence.completed_value();
    if completed != u64::MAX && completed < observed {
        let hr = gate.fence.signal_cpu(observed);
        if hr < 0 {
            return Err(hr);
        }
        completed = gate.fence.completed_value();
    }
    if completed == u64::MAX || completed < reference {
        // UINT64_MAX: the device was removed.
        unvi_diagnostics::record(
            unvi_diagnostics::Severity::Error,
            "native-wait",
            format!("startup gate fence reads {completed:#x}, wait needs {reference:#x}"),
        );
        if completed == u64::MAX {
            unsafe { super::dred::report(super::native_sync::title_device()) };
        }
        return Err(E_FAIL);
    }
    gate.lists.insert(list);
    Ok(())
}

pub(super) fn discard_list(list: usize) {
    if let Some(gate) = gate().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        gate.lists.remove(&list);
    }
}

/// # Safety
/// Queue and lists are native interfaces on the gate's device. The engine
/// must not submit these lists through another path.
pub unsafe fn before_submit(queue: *mut c_void, lists: &[*mut c_void]) -> Result<(), HRESULT> {
    let mut state = gate().lock().unwrap_or_else(|e| e.into_inner());
    let Some(gate) = state.as_mut() else {
        return Ok(());
    };
    if !lists.iter().any(|p| gate.lists.contains(&(*p as usize))) {
        return Ok(());
    }
    // Every recorded wait was already satisfied by the value the fence now holds.
    let completed = gate.fence.completed_value();
    if completed == u64::MAX || completed < 1 {
        return Err(E_FAIL);
    }
    let hr = unsafe { gate.fence.wait_on(queue, completed) };
    if hr < 0 {
        return Err(hr);
    }
    for list in lists {
        gate.lists.remove(&(*list as usize));
    }
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Info,
        "native-wait",
        "native queue waited for CPU-published startup fence 1",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_verified_published_gate_is_accepted() {
        assert!(matches_gate(0x1000, 0x1000, 7, 1, 1, 1));
        assert!(!matches_gate(0x1008, 0x1000, 7, 1, 1, 1));
        assert!(!matches_gate(0x1000, 0x1000, 7, 1, 1, 0));
        assert!(!matches_gate(0x1000, 0x1000, 7, 2, 1, 1));
        assert!(!matches_gate(0x1000, 0x1000, 6, 1, 1, 1));
        // v410: the gate advanced to 2 after the legal screens.
        assert!(matches_gate(0x1000, 0x1000, 7, 2, 1, 2));
        assert!(!matches_gate(0x1000, 0x1000, 7, 0, 1, 2));
    }
}
