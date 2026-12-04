//! Read-only provenance of the title's page metadata selector.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use unvi_diagnostics::{Severity, record};
use unvi_hooks::patch::{Patch, write_bytes};
use unvi_hooks::pattern::{Pattern, rip_relative_target};

use super::{native_shaders::allocate_thunk, native_sync::call_bytes};

const SELECTOR: &str = "48 89 D9 E8 44 2E 69 02 48 8B 4B 08 48 8B 51 18 4C 8B 41 50 89 C1 E8 11 2E 69 02 4C 8B 07 48 89 C1 4C 89 F2 4D 01 F8 E8 20 11 00 00";
const CALL_OFFSET: usize = 22;
const ATTRIBUTE_OFFSET: usize = 3;
/// Values below this are not user-mode object pointers.
const MIN_POINTER: usize = 0x10000;
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static ATTRIBUTE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static HOST: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static OBJECT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static VARIABLE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

type Selector = unsafe extern "system" fn(u32, usize, usize) -> usize;
type Attribute = unsafe extern "system" fn(usize, u32) -> u32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        output: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
}

fn read_word(address: usize) -> Option<usize> {
    let mut value = 0usize;
    let mut read = 0;
    let size = std::mem::size_of::<usize>();
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const c_void,
            (&raw mut value).cast(),
            size,
            &mut read,
        )
    };
    (ok != 0 && read == size).then_some(value)
}

fn selected_address(index: u32, table: usize) -> Option<usize> {
    if index == u32::MAX {
        return None;
    }
    table.checked_add((index as usize).checked_mul(8)?)
}

unsafe extern "system" fn trace(index: u32, default: usize, table: usize) -> usize {
    let slot = selected_address(index, table);
    let entry = slot.and_then(read_word);
    let original: Selector = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
    let result = unsafe { original(index, default, table) };
    let metadata = result.checked_add(0x20).and_then(read_word);
    record(
        Severity::Info,
        "native-pointer-trace",
        format!(
            "selector index={index:#x} default={default:#x} table={table:#x} slot={slot:x?} entry={entry:x?} result={result:#x} result+20={metadata:x?}"
        ),
    );
    if result < MIN_POINTER {
        describe_owner(OBJECT.with(|object| object.get()));
    }
    result
}

/// Owner of the rejected selection: vtables relative to the title image and its effect words.
fn describe_owner(object: usize) {
    let host = HOST.load(Ordering::Acquire);
    let vtable = read_word(object);
    let effect = object.checked_add(8).and_then(read_word);
    let effect_vtable = effect.and_then(read_word);
    let words: Vec<_> = (0..16)
        .map(|i| effect.and_then(|e| read_word(e + i * 8)))
        .collect();
    record(
        Severity::Info,
        "native-pointer-trace",
        format!(
            "selector owner={object:#x} vtable_rva={:x?} effect={effect:x?} effect_vtable_rva={:x?} effect_words={words:x?}",
            vtable.and_then(|v| v.checked_sub(host)),
            effect_vtable.and_then(|v| v.checked_sub(host)),
        ),
    );
    // Neighbouring definitions of the same 0x60-byte array and each loaded object at +0x28.
    if let Some(effect) = effect {
        let host_rva = |value: Option<usize>| value.and_then(|v| v.checked_sub(host));
        for step in -8isize..=8 {
            let Some(def) = effect.checked_add_signed(step * 0x60) else {
                continue;
            };
            if read_word(def) != effect_vtable {
                continue;
            }
            let field = |offset: usize| read_word(def + offset);
            let loaded = field(0x28);
            let name: Vec<u8> = [field(0x38), field(0x40)]
                .into_iter()
                .flatten()
                .flat_map(usize::to_le_bytes)
                .take_while(|&b| b != 0)
                .collect();
            record(
                Severity::Info,
                "native-pointer-trace",
                format!(
                    "selector def[{step}]={def:#x} slot={:x?} loaded={loaded:x?} loaded_vtable_rva={:x?} loaded_words={:x?} counts={:x?} table={:x?} back={:x?} name={:?}",
                    field(0x18),
                    host_rva(loaded.and_then(read_word)),
                    (0..8)
                        .map(|i| loaded.and_then(|l| read_word(l + i * 8)))
                        .collect::<Vec<_>>(),
                    field(0x48),
                    field(0x50),
                    field(0x58),
                    String::from_utf8_lossy(&name),
                ),
            );
        }
    }
    // Attribute columns searched by 0x38300: layout [owner+0x30] (count at +0x20), hashes at [owner+0x48].
    let owner_words: Vec<_> = (0..16).map(|i| read_word(object + i * 8)).collect();
    let layout = read_word(object + 0x30);
    let layout_words: Vec<_> = (0..6)
        .map(|i| layout.and_then(|l| read_word(l + i * 8)))
        .collect();
    let columns = layout
        .and_then(|l| read_word(l + 0x20))
        .map_or(0, |w| (w & 0xffff).min(64));
    let hashes = read_word(object + 0x48);
    let column_hashes: Vec<_> = (0..columns)
        .map(|i| hashes.and_then(|h| read_word(h + i * 8)))
        .collect();
    record(
        Severity::Info,
        "native-pointer-trace",
        format!(
            "selector owner_words={owner_words:x?} layout_words={layout_words:x?} columns={columns} column_hashes={column_hashes:x?} variable={:#x}",
            VARIABLE.with(|v| v.get())
        ),
    );
}

unsafe extern "system" fn trace_attribute(object: usize, variable: u32) -> u32 {
    OBJECT.with(|owner| owner.set(object));
    VARIABLE.with(|value| value.set(variable));
    let original: Attribute =
        unsafe { std::mem::transmute(ATTRIBUTE_ORIGINAL.load(Ordering::Acquire)) };
    unsafe { original(object, variable) }
}

/// # Safety
/// Install before title threads start, with the title image mapped.
pub(super) unsafe fn install(host: *const u8) -> Vec<Patch> {
    let pattern = Pattern::parse(SELECTOR).expect("built-in metadata selector pattern");
    let matches = match unsafe { pattern.find_in_module(host) } {
        Ok(matches) => matches,
        Err(error) => {
            record(
                Severity::Warning,
                "native-pointer-trace",
                format!("selector search failed: {error}"),
            );
            return Vec::new();
        }
    };
    let [start] = matches[..] else {
        record(
            Severity::Warning,
            "native-pointer-trace",
            format!("expected one selector call, got {}", matches.len()),
        );
        return Vec::new();
    };
    let call = start + CALL_OFFSET;
    let original = unsafe { rip_relative_target(call, 1, 5) };
    if original.checked_sub(host as usize) != Some(0x4f60a90) {
        record(
            Severity::Warning,
            "native-pointer-trace",
            format!("unexpected selector target {original:#x}"),
        );
        return Vec::new();
    }
    let attribute_call = start + ATTRIBUTE_OFFSET;
    let attribute = unsafe { rip_relative_target(attribute_call, 1, 5) };
    if attribute.checked_sub(host as usize) != Some(0x4f60ab0) {
        record(
            Severity::Warning,
            "native-pointer-trace",
            format!("unexpected attribute target {attribute:#x}"),
        );
        return Vec::new();
    }
    let mut prepared = Vec::new();
    for (site, target) in [
        (call, trace as *const () as usize),
        (attribute_call, trace_attribute as *const () as usize),
    ] {
        let thunk = unsafe { allocate_thunk(site, target) };
        let Some(bytes) = thunk.and_then(|thunk| call_bytes(site, thunk, 5)) else {
            record(
                Severity::Warning,
                "native-pointer-trace",
                "selector thunk unavailable",
            );
            return Vec::new();
        };
        prepared.push((site, bytes));
    }
    HOST.store(host as usize, Ordering::Release);
    ORIGINAL.store(original, Ordering::Release);
    ATTRIBUTE_ORIGINAL.store(attribute, Ordering::Release);
    let mut patches = Vec::new();
    for (site, bytes) in prepared {
        match unsafe { write_bytes(site, &bytes) } {
            Ok(patch) => {
                record(
                    Severity::Info,
                    "native-pointer-trace",
                    format!("selector trace installed at {site:#x}"),
                );
                patches.push(patch);
            }
            Err(error) => {
                record(
                    Severity::Error,
                    "native-pointer-trace",
                    format!("selector hook: {error}"),
                );
                for patch in patches.into_iter().rev() {
                    if unsafe { patch.restore() }.is_err() {
                        unvi_diagnostics::abort();
                    }
                }
                return Vec::new();
            }
        }
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_contract() {
        assert_eq!(SELECTOR.split_whitespace().nth(CALL_OFFSET), Some("E8"));
        assert_eq!(
            SELECTOR.split_whitespace().nth(ATTRIBUTE_OFFSET),
            Some("E8")
        );
        assert_eq!(selected_address(u32::MAX, 0x1000), None);
        assert_eq!(selected_address(3, 0x1000), Some(0x1018));
        assert_eq!(selected_address(1, usize::MAX), None);
        assert_eq!(read_word(0), None);
    }
}
