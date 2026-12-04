//! First-chance exception logger. Reports faulting addresses as
//! `module+offset` so they can be looked up directly in IDA.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use unvi_diagnostics::{Severity, record};

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const EXCEPTION_ACCESS_VIOLATION: u32 = 0xC000_0005;
const MSVC_CXX_EXCEPTION: u32 = 0xE06D_7363;
/// Warning and error NTSTATUS codes; includes breakpoints from asserts.
const STATUS_SEVERITY_WARNING: u32 = 0x8000_0000;
const EXCEPTION_SINGLE_STEP: u32 = 0x8000_0004;
const BACKTRACE_FRAMES: usize = 48;
const NULL_PAGE: usize = 0x1_0000;
/// Offset of `Rax` in the x64 `CONTEXT`; Rax..R15 are 16 consecutive u64.
const CONTEXT_RAX: usize = 0x78;
const REGISTER_NAMES: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
const MAX_REPORTS: u32 = 64;

#[repr(C)]
struct ExceptionRecord {
    code: u32,
    flags: u32,
    record: *mut ExceptionRecord,
    address: *mut c_void,
    parameter_count: u32,
    information: [usize; 15],
}

#[repr(C)]
struct ExceptionPointers {
    record: *mut ExceptionRecord,
    context: *mut c_void,
}

type Handler = unsafe extern "system" fn(*mut ExceptionPointers) -> i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn AddVectoredExceptionHandler(first: u32, handler: Handler) -> *mut c_void;
    fn GetModuleHandleExW(flags: u32, name: *const c_void, module: *mut *mut c_void) -> i32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn IsBadReadPtr(address: *const c_void, size: usize) -> i32;
    fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
    fn RtlCaptureStackBackTrace(
        skip: u32,
        count: u32,
        frames: *mut *mut c_void,
        hash: *mut u32,
    ) -> u16;
}

const EXCEPTION_BREAKPOINT: u32 = 0x8000_0003;
static REPORTS: AtomicU32 = AtomicU32::new(0);
static CXX_REPORTS: AtomicU32 = AtomicU32::new(0);
const MAX_CXX_REPORTS: u32 = 16;

pub fn install() {
    // A panic inside an `extern "system"` export aborts with 0xC0000409 and
    // no other trace, so record it first.
    std::panic::set_hook(Box::new(|info| {
        record(Severity::Error, "panic", info.to_string());
        record(
            Severity::Error,
            "panic",
            format!("  backtrace: {}", backtrace()),
        );
    }));
    // SAFETY: the handler is a static function that lives as long as the process.
    let handle = unsafe { AddVectoredExceptionHandler(0, on_exception) };
    if handle.is_null() {
        record(
            Severity::Warning,
            "crash",
            "AddVectoredExceptionHandler failed",
        );
    }
}

/// `name.dll+0x1234` for an address inside a loaded module.
pub fn describe_address(address: usize) -> String {
    let mut module = null_mut();
    let flags =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    // SAFETY: with FROM_ADDRESS the name argument is interpreted as an address.
    if unsafe { GetModuleHandleExW(flags, address as *const c_void, &mut module) } == 0 {
        return format!("{address:#x}");
    }
    let mut path = [0u16; 260];
    // SAFETY: `module` was just resolved and `path` holds `path.len()` units.
    let length = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
    let path = String::from_utf16_lossy(&path[..length as usize]);
    let name = path.rsplit('\\').next().unwrap_or(&path);
    format!("{name}+{:#x}", address - module as usize)
}

unsafe extern "system" fn on_exception(pointers: *mut ExceptionPointers) -> i32 {
    // SAFETY: the system passes valid exception pointers to vectored handlers.
    let exception = unsafe { &*(*pointers).record };
    if exception.code == MSVC_CXX_EXCEPTION {
        if CXX_REPORTS.fetch_add(1, Ordering::Relaxed) < MAX_CXX_REPORTS {
            // SAFETY: the record comes from the MSVC runtime's throw.
            let name = unsafe { cxx_exception_type(exception) };
            record(Severity::Warning, "crash", format!("C++ exception {name}"));
            record(
                Severity::Warning,
                "crash",
                format!("  backtrace: {}", backtrace()),
            );
        }
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if exception.code == EXCEPTION_SINGLE_STEP
        && crate::thread_sampler::WATCHING.load(Ordering::Relaxed)
    {
        // SAFETY: the system passes a full x64 CONTEXT with the exception.
        let context = unsafe { (*pointers).context };
        // x64 CONTEXT: Dr6 at 0x68, EFlags at 0x44.
        let dr6 = unsafe { context.byte_add(0x68).cast::<u64>() };
        if unsafe { *dr6 } & 0xf != 0 {
            let slot = (unsafe { *dr6 } & 0xf).trailing_zeros() as usize;
            if crate::thread_sampler::WATCH_HITS[slot].fetch_add(1, Ordering::Relaxed) < 32 {
                record(
                    Severity::Info,
                    "watch",
                    format!(
                        "hit {} dr6={:#x}: {} regs {}",
                        describe_address(exception.address as usize),
                        unsafe { *dr6 },
                        backtrace(),
                        unsafe { registers(context) }
                    ),
                );
                unsafe { dump_register_memory(context) };
            }
            unsafe {
                *dr6 = 0;
                // RF: resume over the breakpoint instead of hitting it again.
                *context.byte_add(0x44).cast::<u32>() |= 1 << 16;
            }
            return -1; // EXCEPTION_CONTINUE_EXECUTION
        }
    }
    if exception.code < STATUS_SEVERITY_WARNING || exception.code == EXCEPTION_SINGLE_STEP {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if REPORTS.fetch_add(1, Ordering::Relaxed) >= MAX_REPORTS {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // The title breaks into its fatal path after it sees the device removed.
    if exception.code == EXCEPTION_BREAKPOINT {
        unsafe { unvi_graphics::d3d12::report_device_removal() };
    }
    let mut message = format!(
        "exception {:#010x} at {}",
        exception.code,
        describe_address(exception.address as usize)
    );
    if exception.code == EXCEPTION_ACCESS_VIOLATION && exception.parameter_count >= 2 {
        let access = match exception.information[0] {
            0 => "read",
            1 => "write",
            _ => "execute",
        };
        message.push_str(&format!(" ({access} {:#x})", exception.information[1]));
    } else if exception.parameter_count > 0 {
        let count = (exception.parameter_count as usize).min(exception.information.len());
        message.push_str(&format!(" params={:x?}", &exception.information[..count]));
    }
    record(Severity::Error, "crash", message);
    // SAFETY: the system passes a full x64 CONTEXT with the exception.
    let registers = unsafe { registers((*pointers).context) };
    if (exception.address as usize) < NULL_PAGE {
        // A call through a null pointer leaves the caller's return address at [rsp].
        // SAFETY: Rsp is the 5th register in the CONTEXT block.
        let rsp = unsafe {
            *(*pointers)
                .context
                .byte_add(CONTEXT_RAX + 4 * 8)
                .cast::<usize>()
        };
        // SAFETY: the faulting thread's stack top is readable.
        let caller = unsafe { *(rsp as *const usize) };
        record(
            Severity::Error,
            "crash",
            format!("  null call returns to {}", describe_address(caller)),
        );
    }
    record(
        Severity::Error,
        "crash",
        format!("  registers: {registers}"),
    );
    record(
        Severity::Error,
        "crash",
        format!("  backtrace: {}", backtrace()),
    );
    dump_requested_memory();
    unsafe { dump_register_memory((*pointers).context) };
    // `UNVI_CRASH_THREADS=1`: where every other thread is at the first fatal fault,
    // for hangs that end in the title's own watchdog fault.
    static THREADS: AtomicBool = AtomicBool::new(false);
    if exception.code == EXCEPTION_ACCESS_VIOLATION
        && std::env::var_os("UNVI_CRASH_THREADS").is_some_and(|value| value == "1")
        && !THREADS.swap(true, Ordering::Relaxed)
    {
        crate::thread_sampler::sample(0);
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// One word of this process, or None where it is unreadable.
fn read_word(address: usize) -> Option<u64> {
    let mut word = 0u64;
    let mut read = 0;
    // SAFETY: ReadProcessMemory validates the source range itself.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const c_void,
            (&raw mut word).cast(),
            8,
            &mut read,
        )
    };
    (ok != 0 && read == 8).then_some(word)
}

/// Logs memory at registers listed in `UNVI_CRASH_REGS` as `name:bytes`, e.g.
/// `UNVI_CRASH_REGS=rsp:0x100,r15:0x40`. `name@offset:bytes` dumps at the pointer
/// stored at `[name+offset]` instead. Unreadable words print as `??`.
///
/// # Safety
/// `context` must point to an x64 `CONTEXT`.
unsafe fn dump_register_memory(context: *const c_void) {
    let Ok(list) = std::env::var("UNVI_CRASH_REGS") else {
        return;
    };
    let values =
        unsafe { std::slice::from_raw_parts(context.byte_add(CONTEXT_RAX).cast::<u64>(), 16) };
    let hex = |text: &str| usize::from_str_radix(text.trim_start_matches("0x"), 16).ok();
    for item in list.split(',') {
        let Some((name, len)) = item.split_once(':') else {
            continue;
        };
        let (register, pointer) = match name.split_once('@') {
            Some((register, offset)) => (register, hex(offset)),
            None => (name, None),
        };
        let Some(index) = REGISTER_NAMES.iter().position(|r| *r == register) else {
            continue;
        };
        let Some(len) = hex(len) else {
            continue;
        };
        let mut base = values[index] as usize;
        if let Some(offset) = pointer {
            let Some(target) = read_word(base.wrapping_add(offset)) else {
                record(Severity::Error, "crash", format!("  [{name}] unreadable"));
                continue;
            };
            base = target as usize;
        }
        let words: Vec<String> = (0..len.div_ceil(8))
            .map(|i| read_word(base + 8 * i).map_or_else(|| "??".into(), |w| format!("{w:016x}")))
            .collect();
        record(
            Severity::Error,
            "crash",
            format!("  [{name}={base:#x}] {}", words.join(" ")),
        );
    }
}

/// Frames above the exception dispatcher, oldest last.
fn backtrace() -> String {
    let mut frames = [null_mut(); BACKTRACE_FRAMES];
    // SAFETY: `frames` holds BACKTRACE_FRAMES writable slots.
    let count = unsafe {
        RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), null_mut())
    };
    frames[..count as usize]
        .iter()
        .map(|&frame| describe_address(frame as usize))
        .collect::<Vec<_>>()
        .join(" <- ")
}

/// # Safety
/// `context` must point to an x64 `CONTEXT`.
unsafe fn registers(context: *const c_void) -> String {
    // SAFETY: Rax..R15 are contiguous u64 fields inside CONTEXT.
    let values =
        unsafe { std::slice::from_raw_parts(context.byte_add(CONTEXT_RAX).cast::<u64>(), 16) };
    REGISTER_NAMES
        .iter()
        .zip(values)
        .map(|(name, value)| format!("{name}={value:#x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Logs 256 bytes at each host-executable RVA listed in `UNVI_CRASH_DUMP`
/// (comma-separated hex), e.g. `UNVI_CRASH_DUMP=0x74539f6,0x7453dbc`.
fn dump_requested_memory() {
    const DUMP_LEN: usize = 0x100;
    let Ok(list) = std::env::var("UNVI_CRASH_DUMP") else {
        return;
    };
    // SAFETY: a null name returns the base of the host executable.
    let host = unsafe { GetModuleHandleW(null_mut()) } as usize;
    for rva in list
        .split(',')
        .filter_map(|item| usize::from_str_radix(item.trim().trim_start_matches("0x"), 16).ok())
    {
        let address = host + rva;
        // shortcut: IsBadReadPtr races with other threads, fine for a crash-time debug dump.
        // SAFETY: the probe only reads the range it validates.
        if unsafe { IsBadReadPtr(address as *const c_void, DUMP_LEN) } != 0 {
            record(
                Severity::Error,
                "crash",
                format!("  dump {rva:#x}: unreadable"),
            );
            continue;
        }
        // SAFETY: the range was just checked as readable.
        let bytes = unsafe { std::slice::from_raw_parts(address as *const u8, DUMP_LEN) };
        let text: String = bytes
            .iter()
            .map(|&byte| {
                if byte.is_ascii_graphic() || byte == b' ' {
                    byte as char
                } else {
                    '.'
                }
            })
            .collect();
        record(
            Severity::Error,
            "crash",
            format!("  dump {rva:#x}: {bytes:02x?}"),
        );
        record(
            Severity::Error,
            "crash",
            format!("  dump {rva:#x}: \"{text}\""),
        );
    }
}

/// Decorated name of the first catchable type of an MSVC C++ throw:
/// parameters are (magic, object, ThrowInfo, image base), and every
/// ThrowInfo link is an RVA from that image base.
///
/// # Safety
/// `exception` must be an MSVC C++ exception record.
unsafe fn cxx_exception_type(exception: &ExceptionRecord) -> String {
    const THROW_INFO_CATCHABLE_ARRAY: usize = 12;
    const CATCHABLE_TYPE_DESCRIPTOR: usize = 4;
    const TYPE_DESCRIPTOR_NAME: usize = 16;
    if exception.parameter_count < 4 || exception.information[2] == 0 {
        return "<no type information>".into();
    }
    let base = exception.information[3];
    let rva = |address: usize| {
        // SAFETY: MSVC throw metadata stores 32-bit RVAs from `base`.
        base + unsafe { (address as *const u32).read_unaligned() } as usize
    };
    let array = rva(exception.information[2] + THROW_INFO_CATCHABLE_ARRAY);
    let catchable = rva(array + 4);
    let descriptor = rva(catchable + CATCHABLE_TYPE_DESCRIPTOR);
    // SAFETY: the type descriptor ends with a NUL-terminated decorated name.
    unsafe { std::ffi::CStr::from_ptr((descriptor + TYPE_DESCRIPTOR_NAME) as *const _) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_word_follows_readable_memory_only() {
        let value = 0x1234_5678_9abc_def0_u64;
        let pointer = &raw const value as usize;
        let slot = pointer as u64;
        assert_eq!(read_word(&raw const slot as usize), Some(pointer as u64));
        assert_eq!(read_word(pointer), Some(value));
        assert_eq!(read_word(8), None);
    }
}
