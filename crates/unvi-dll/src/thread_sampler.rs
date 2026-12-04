//! Opt-in diagnostic: where every title thread is, a few times during a run.
//!
//! `UNVI_SAMPLE_THREADS=<seconds>[,rounds,interval_ms]`: after that delay, and by default twice more 10 s apart,
//! each other thread of the process is suspended, its stack unwound from its
//! context with the images' unwind data, logged, and resumed.

use std::ffi::c_void;
use std::time::Duration;

use unvi_diagnostics::{Severity, record};

const TH32CS_SNAPTHREAD: u32 = 0x4;
const THREAD_ALL_ACCESS: u32 = 0x1F_FFFF;
const CONTEXT_FULL: u32 = 0x10_000B;
/// x64 `CONTEXT` offsets.
const FLAGS: usize = 0x30;
const RSP: usize = 0x98;
const RIP: usize = 0xF8;
const FRAMES: usize = 64;

#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread: u32,
    process: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

#[repr(C, align(16))]
struct Context([u8; 1232]);

impl Context {
    fn word(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.0[at..at + 8].try_into().unwrap())
    }
    fn set_word(&mut self, at: usize, value: u64) {
        self.0[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> *mut c_void;
    fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, thread: u32) -> *mut c_void;
    fn SuspendThread(thread: *mut c_void) -> u32;
    fn ResumeThread(thread: *mut c_void) -> u32;
    fn GetThreadContext(thread: *mut c_void, context: *mut Context) -> i32;
    fn SetThreadContext(thread: *mut c_void, context: *const Context) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn RtlLookupFunctionEntry(pc: u64, base: *mut u64, history: *mut c_void) -> *mut c_void;
    fn RtlVirtualUnwind(
        kind: u32,
        base: u64,
        pc: u64,
        entry: *mut c_void,
        context: *mut Context,
        handler_data: *mut *mut c_void,
        frame: *mut u64,
        pointers: *mut c_void,
    ) -> *mut c_void;
    fn ReadProcessMemory(
        process: *mut c_void,
        address: *const c_void,
        out: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

fn read_u64(address: u64) -> Option<u64> {
    let mut value = 0u64;
    let mut read = 0;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const c_void,
            (&raw mut value).cast(),
            8,
            &mut read,
        )
    };
    (ok != 0 && read == 8).then_some(value)
}

/// Frames of a suspended thread, from its context.
unsafe fn unwind(context: &mut Context) -> Vec<String> {
    let mut frames = Vec::new();
    for _ in 0..FRAMES {
        let pc = context.word(RIP);
        if pc == 0 {
            break;
        }
        frames.push(crate::crash::describe_address(pc as usize));
        let mut base = 0;
        let entry = unsafe { RtlLookupFunctionEntry(pc, &mut base, std::ptr::null_mut()) };
        if entry.is_null() {
            // A leaf function: the return address is on top of the stack.
            let rsp = context.word(RSP);
            let Some(ret) = read_u64(rsp) else { break };
            context.set_word(RIP, ret);
            context.set_word(RSP, rsp + 8);
            continue;
        }
        let (mut data, mut frame) = (std::ptr::null_mut(), 0);
        unsafe {
            RtlVirtualUnwind(
                0,
                base,
                pc,
                entry,
                context,
                &mut data,
                &mut frame,
                std::ptr::null_mut(),
            )
        };
    }
    frames
}

pub(crate) fn sample(round: u32) {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot.is_null() || snapshot as isize == -1 {
        return;
    }
    let (process, me) = unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) };
    let mut entry = ThreadEntry {
        size: size_of::<ThreadEntry>() as u32,
        usage: 0,
        thread: 0,
        process: 0,
        base_priority: 0,
        delta_priority: 0,
        flags: 0,
    };
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.process == process && entry.thread != me {
            let thread = unsafe { OpenThread(THREAD_ALL_ACCESS, 0, entry.thread) };
            if !thread.is_null() {
                unsafe { SuspendThread(thread) };
                let mut context = Context([0; 1232]);
                context.0[FLAGS..FLAGS + 4].copy_from_slice(&CONTEXT_FULL.to_le_bytes());
                let frames = if unsafe { GetThreadContext(thread, &mut context) } != 0 {
                    unsafe { unwind(&mut context) }
                } else {
                    Vec::new()
                };
                unsafe { ResumeThread(thread) };
                unsafe { CloseHandle(thread) };
                record(
                    Severity::Info,
                    "thread-sample",
                    format!(
                        "round {round} thread {}: {}",
                        entry.thread,
                        frames.join(" <- ")
                    ),
                );
            }
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
}

/// `UNVI_PROBE=rva:bytes,...`: bytes of the title image logged with each sample.
fn probe(round: u32) {
    let Ok(list) = std::env::var("UNVI_PROBE") else {
        return;
    };
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as u64;
    for item in list.split(',') {
        let Some((rva, len)) = item.split_once(':') else {
            continue;
        };
        let (Ok(rva), Ok(len)) = (
            u64::from_str_radix(rva.trim_start_matches("0x"), 16),
            len.parse::<u64>(),
        ) else {
            continue;
        };
        let words: Vec<String> = (0..len.div_ceil(8))
            .map(|i| read_u64(base + rva + 8 * i).map_or("??".into(), |w| format!("{w:016x}")))
            .collect();
        record(
            Severity::Info,
            "probe",
            format!("round {round} {rva:#x}: {}", words.join(" ")),
        );
    }
}

/// `UNVI_WATCH_RVA=rva[,rva...]` (up to four): execution breakpoints on those title
/// addresses in every thread's debug registers, re-armed every 2 s so new threads get
/// them; `crash.rs` logs each hit's callers and resumes. `@address` (or `!rva`) instead watches
/// 8-byte writes at that absolute address. Diagnostic only.
pub fn watch() {
    let Ok(list) = std::env::var("UNVI_WATCH_RVA") else {
        return;
    };
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as u64;
    let hex = |text: &str| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok();
    let watches: Vec<(u64, bool)> = list
        .split(',')
        .map(str::trim)
        .filter_map(|item| {
            if let Some(address) = item.strip_prefix('@') {
                hex(address).map(|address| (address, true))
            } else if let Some(rva) = item.strip_prefix('!') {
                hex(rva).map(|rva| (base + rva, true))
            } else {
                hex(item).map(|rva| (base + rva, false))
            }
        })
        .take(4)
        .collect();
    record(Severity::Info, "watch", format!("watching {watches:x?}"));
    let addresses: Vec<u64> = watches.iter().map(|&(address, _)| address).collect();
    // DR7 R/W=01 (write) and LEN=10 (8 bytes) for each write slot.
    let control = watches
        .iter()
        .enumerate()
        .filter(|(_, (_, write))| *write)
        .fold(0u64, |bits, (slot, _)| bits | 0b1001 << (16 + 4 * slot));
    WATCHING.store(true, std::sync::atomic::Ordering::Relaxed);
    std::thread::spawn(move || {
        for tick in 0u64.. {
            arm(&addresses, control);
            std::thread::sleep(Duration::from_secs(2));
            if tick % 5 == 4 {
                let counts: Vec<u32> = WATCH_HITS
                    .iter()
                    .map(|hits| hits.load(std::sync::atomic::Ordering::Relaxed))
                    .collect();
                record(Severity::Info, "watch", format!("hit counts {counts:?}"));
            }
        }
    });
}

/// Set once `UNVI_WATCH_RVA` armed breakpoints, so only then `crash.rs` claims single steps.
/// Hits per watched slot; `crash.rs` logs the first stacks of each.
pub(crate) static WATCH_HITS: [std::sync::atomic::AtomicU32; 4] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 4];
pub(crate) static WATCHING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
const CONTEXT_DEBUG_REGISTERS: u32 = 0x10_0010;
/// x64 `CONTEXT` offsets of Dr0 and Dr7.
const DR0: usize = 0x48;
const DR7: usize = 0x70;

fn arm(addresses: &[u64], control: u64) {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot.is_null() || snapshot as isize == -1 {
        return;
    }
    let (process, me) = unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) };
    let mut entry = ThreadEntry {
        size: size_of::<ThreadEntry>() as u32,
        usage: 0,
        thread: 0,
        process: 0,
        base_priority: 0,
        delta_priority: 0,
        flags: 0,
    };
    // Local-enable bits for each used slot; R/W and LEN zero select an execution break.
    let enable = (0..addresses.len()).fold(0u64, |bits, slot| bits | 1 << (2 * slot)) | control;
    const MASK: u64 = 0xffff_00ff;
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.process == process && entry.thread != me {
            let thread = unsafe { OpenThread(THREAD_ALL_ACCESS, 0, entry.thread) };
            if !thread.is_null() {
                unsafe { SuspendThread(thread) };
                let mut context = Context([0; 1232]);
                context.0[FLAGS..FLAGS + 4].copy_from_slice(&CONTEXT_DEBUG_REGISTERS.to_le_bytes());
                if unsafe { GetThreadContext(thread, &mut context) } != 0
                    && context.word(DR7) & MASK != enable
                {
                    for (slot, &address) in addresses.iter().enumerate() {
                        context.set_word(DR0 + 8 * slot, address);
                    }
                    context.set_word(DR7, (context.word(DR7) & !MASK) | enable);
                    unsafe { SetThreadContext(thread, &context) };
                }
                unsafe { ResumeThread(thread) };
                unsafe { CloseHandle(thread) };
            }
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
}

/// `UNVI_SAMPLE_THREADS=delay_s[,rounds,interval_ms]`; three rounds 10 s apart by default.
pub fn start() {
    let Ok(text) = std::env::var("UNVI_SAMPLE_THREADS") else {
        return;
    };
    let fields: Vec<u64> = text
        .split(',')
        .filter_map(|f| f.trim().parse().ok())
        .collect();
    let Some(&delay) = fields.first() else {
        return;
    };
    let rounds = fields.get(1).copied().unwrap_or(3) as u32;
    let interval = fields.get(2).copied().unwrap_or(10_000);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(delay));
        for round in 0..rounds {
            probe(round);
            sample(round);
            std::thread::sleep(Duration::from_millis(interval));
        }
    });
}
