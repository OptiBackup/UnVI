#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

pub type HResult = i32;

pub const S_OK: HResult = 0;
pub const E_INVALIDARG: HResult = 0x8007_0057_u32 as i32;
pub const E_POINTER: HResult = 0x8000_4003_u32 as i32;
pub const E_OUTOFMEMORY: HResult = 0x8007_000E_u32 as i32;
pub const XDSP_E_NOT_ALL_HANDLES_DEACTIVATED: HResult = 0x8AC8_10A4_u32 as i32;

const CONVOLUTION: u32 = 1;
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct StreamDesc {
    pub kind: u32,
    pub options: u32,
    pub frames: u32,
    pub channels: u32,
    pub ir_floats: u32,
    pub ir: *const f32,
}

#[repr(C)]
pub struct Status {
    submitted: AtomicU32,
    completed: AtomicU32,
    reserved: AtomicU32,
    result: AtomicI32,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
}

#[repr(C)]
pub struct Command {
    pub gains: [f32; 2],
    pub input: *const f32,
    pub output: *mut f32,
    pub reserved: u64,
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub unsafe fn connect(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HResult {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: `out` was checked and receives ownership of the allocated handle.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub unsafe fn disconnect(dsp: *mut Dsp) -> HResult {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the handle must originate from `connect` and remain valid until disconnected.
    let dsp_ref = unsafe { &*dsp };
    let active = dsp_ref
        .active
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *active != 0 {
        return XDSP_E_NOT_ALL_HANDLES_DEACTIVATED;
    }
    drop(active);
    // SAFETY: the handle must originate from `connect` and be disconnected once,
    // after its streams have been deactivated.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

pub unsafe fn activate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HResult {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the caller supplies a readable stream descriptor.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (frames, channels) = (desc.frames, desc.channels);
    {
        // SAFETY: the handle was created by `connect` and remains alive.
        let dsp_ref = unsafe { &*dsp };
        let mut active = dsp_ref
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *active >= dsp_ref.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let new = Box::new(Stream {
        dsp,
        frames,
        channels,
        status: Box::new(Status {
            submitted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            reserved: AtomicU32::new(0),
            result: AtomicI32::new(S_OK),
        }),
    });
    // SAFETY: both output pointers were checked and receive borrowed/owned values.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub unsafe fn deactivate(stream: *mut Stream) -> HResult {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the stream must originate from `activate` and be deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the DSP handle must outlive every active stream.
    let dsp = unsafe { &*stream.dsp };
    let mut active = dsp.active.lock().unwrap_or_else(|error| error.into_inner());
    *active -= 1;
    S_OK
}

pub unsafe fn submit_command(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HResult {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: stream and command pointers must remain valid for this call.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        let samples = (stream.frames * stream.channels) as usize;
        // SAFETY: the title must provide an output buffer of this stream's block size.
        unsafe { std::ptr::write_bytes(command.output, 0, samples) };
    }
    let status = &stream.status;
    let next = status
        .submitted
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    status.result.store(S_OK, Ordering::Release);
    status.completed.store(next, Ordering::Release);
    if !ticket.is_null() {
        // SAFETY: ticket is an optional caller-provided output pointer.
        unsafe { ticket.write(next) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_style_convolution_stream_completes_with_silence() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            unsafe { connect(base.as_mut_ptr().cast(), 0x10_0000, 24, 0x80, 1, &mut dsp,) },
            S_OK
        );
        let ir = vec![0f32; 0x800];
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(
            unsafe { activate(dsp, &desc, &mut status, &mut stream) },
            S_OK
        );
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(
            unsafe { submit_command(stream, &command, &mut ticket) },
            S_OK
        );
        // SAFETY: the status pointer remains valid while the stream is active.
        let status = unsafe { &*status };
        assert_eq!(status.completed.load(Ordering::Acquire), ticket);
        assert_eq!(status.result.load(Ordering::Acquire), S_OK);
        assert!(output.iter().all(|&sample| sample == 0.0));
        assert_eq!(unsafe { deactivate(stream) }, S_OK);

        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        let mut status_out = std::ptr::null();
        assert_eq!(
            unsafe { activate(dsp, &bad, &mut status_out, &mut stream) },
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            unsafe { activate(dsp, &transform, &mut status_out, &mut stream) },
            S_OK
        );
        assert_eq!(unsafe { deactivate(stream) }, S_OK);
        assert_eq!(unsafe { disconnect(dsp) }, S_OK);
    }

    #[test]
    fn public_status_and_command_layouts_match_the_32_bit_fields() {
        assert_eq!(std::mem::size_of::<Status>(), 16);
        assert_eq!(std::mem::align_of::<Status>(), 4);
        assert_eq!(std::mem::size_of::<Command>(), 32);
        assert_eq!(std::mem::size_of::<StreamDesc>(), 28);
    }

    #[test]
    fn disconnect_rejects_active_streams_without_releasing_the_client() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            unsafe { connect(base.as_mut_ptr().cast(), 0x10_0000, 24, 1, 2, &mut dsp) },
            S_OK
        );
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0,
            ir: std::ptr::null(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(
            unsafe { activate(dsp, &desc, &mut status, &mut stream) },
            S_OK
        );
        assert_eq!(
            unsafe { disconnect(dsp) },
            XDSP_E_NOT_ALL_HANDLES_DEACTIVATED
        );
        assert_eq!(unsafe { deactivate(stream) }, S_OK);
        assert_eq!(unsafe { disconnect(dsp) }, S_OK);
    }
}
