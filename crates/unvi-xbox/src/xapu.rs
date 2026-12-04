#![allow(non_snake_case)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};

use opus_pure::OpusDecoder;

pub type HResult = i32;

const S_OK: HResult = 0;
const E_NOTIMPL: HResult = 0x8000_4001_u32 as i32;
const E_INVALIDARG: HResult = 0x8007_0057_u32 as i32;
const E_OUTOFMEMORY: HResult = 0x8007_000E_u32 as i32;

pub const XAPU_E_QUEUE_FULL: HResult = 0x8AC8_1000_u32 as i32;
pub const XAPU_E_PENDING_RESULTS: HResult = 0x8AC8_1001_u32 as i32;
pub const XAPU_E_INVALID_COMMAND: HResult = 0x8AC8_1002_u32 as i32;
pub const XAPU_E_INVALID_STREAM_INDEX: HResult = 0x8AC8_1003_u32 as i32;
pub const XAPU_E_NO_DEVICE_RESOURCES: HResult = 0x8AC8_1004_u32 as i32;
pub const XAPU_E_ALREADY_ACTIVE: HResult = 0x8AC8_1005_u32 as i32;
pub const XAPU_E_BUFFER_TOO_SMALL: HResult = 0x8AC8_1006_u32 as i32;
pub const XAPU_E_PROCESSING_ERROR: HResult = 0x8AC8_1007_u32 as i32;
pub const XAPU_E_BAD_OPUS_PACKET: HResult = 0x8AC8_1008_u32 as i32;

const DECODE_OPUS: u32 = 1;
const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

const SIGNAL: u32 = 1;
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

const MAX_STREAMS: u32 = 500;
const MAX_COMMANDS_PER_STREAM: u32 = 16;
const MAX_FRAMES: usize = 5_760;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        attributes: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn SetEvent(event: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[cfg(windows)]
fn create_result_event() -> *mut c_void {
    // SAFETY: CreateEventW accepts null security attributes and an unnamed event.
    unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) }
}

#[cfg(not(windows))]
fn create_result_event() -> *mut c_void {
    std::ptr::null_mut()
}

#[cfg(windows)]
fn signal_result_event(event: *mut c_void) {
    // SAFETY: the handle was created by CreateEventW and is owned by Connection.
    unsafe { SetEvent(event) };
}

#[cfg(not(windows))]
fn signal_result_event(_event: *mut c_void) {}

#[cfg(windows)]
fn close_result_event(event: *mut c_void) {
    // SAFETY: the handle was created by CreateEventW and is owned by Connection.
    unsafe { CloseHandle(event) };
}

#[cfg(not(windows))]
fn close_result_event(_event: *mut c_void) {}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub struct ConnectOutput {
    memory: *mut c_void,
    result_event: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HResult,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: pointer fields are opaque addresses echoed to the caller, never dereferenced here.
unsafe impl Send for ApuResult {}

struct StreamState {
    decoder: Option<OpusDecoder>,
    pcm: Vec<f32>,
}

struct State {
    streams: Vec<StreamState>,
    queued: Vec<u32>,
    results: VecDeque<ApuResult>,
    commands: u32,
    dequeued: u32,
}

pub struct Connection {
    memory: *mut u8,
    layout: Layout,
    event: *mut c_void,
    options: u32,
    per_stream: u32,
    state: Mutex<State>,
}

// SAFETY: mutable decoder and queue state is mutex-protected. Callers must not mutate
// connection buffers while a command is being processed or disconnect concurrently.
unsafe impl Send for Connection {}
unsafe impl Sync for Connection {}

fn lock(connection: &Connection) -> MutexGuard<'_, State> {
    connection
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn buffer_is_within_connection(
    memory: *mut u8,
    memory_size: usize,
    pointer: *const u8,
    length: usize,
) -> bool {
    if pointer.is_null() {
        return false;
    }
    let base = memory as usize;
    let start = pointer as usize;
    let Some(end) = base.checked_add(memory_size) else {
        return false;
    };
    let Some(pointer_end) = start.checked_add(length) else {
        return false;
    };
    start >= base && pointer_end <= end
}

/// # Safety
/// All non-null pointers must be valid for their respective input/output structures.
pub unsafe extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HResult {
    if !output.is_null() {
        // SAFETY: optional output is initialized before any validation failure.
        unsafe {
            output.write_unaligned(ConnectOutput {
                memory: std::ptr::null_mut(),
                result_event: std::ptr::null_mut(),
            })
        };
    }
    if !handle.is_null() {
        // SAFETY: optional output is initialized before any validation failure.
        unsafe { handle.write_unaligned(std::ptr::null_mut()) };
    }
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }

    // SAFETY: non-null input points to the caller's ConnectInput structure.
    let input = unsafe { input.read_unaligned() };
    if input.streams == 0
        || input.commands_per_stream == 0
        || input.commands_per_stream > MAX_COMMANDS_PER_STREAM
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    if input.streams > MAX_STREAMS {
        return XAPU_E_NO_DEVICE_RESOURCES;
    }
    if input.process != DECODE_OPUS {
        return E_NOTIMPL;
    }
    if input.frames_per_output != 0 {
        return E_INVALIDARG;
    }

    let Ok(layout) = Layout::from_size_align(input.memory as usize, 16) else {
        return E_INVALIDARG;
    };
    // SAFETY: layout has non-zero size and a valid alignment.
    let memory = unsafe { alloc_zeroed(layout) };
    if memory.is_null() {
        return E_OUTOFMEMORY;
    }

    let event = if input.options & RESULT_EVENT != 0 {
        let event = create_result_event();
        if event.is_null() {
            // SAFETY: memory was allocated above with this exact layout.
            unsafe { dealloc(memory, layout) };
            return E_OUTOFMEMORY;
        }
        event
    } else {
        std::ptr::null_mut()
    };

    let stream_count = input.streams as usize;
    let connection = Box::new(Connection {
        memory,
        layout,
        event,
        options: input.options,
        per_stream: input.commands_per_stream,
        state: Mutex::new(State {
            streams: (0..stream_count)
                .map(|_| StreamState {
                    decoder: None,
                    pcm: Vec::new(),
                })
                .collect(),
            queued: vec![0; stream_count],
            results: VecDeque::new(),
            commands: 0,
            dequeued: 0,
        }),
    });

    // SAFETY: output and handle were checked non-null; unaligned writes are intentional.
    unsafe {
        output.write_unaligned(ConnectOutput {
            memory: memory.cast(),
            result_event: event,
        });
        handle.write_unaligned(Box::into_raw(connection));
    }
    S_OK
}

/// # Safety
/// `handle` must be a live handle returned by `XApuConnect`, used exactly once, with no
/// concurrent calls in progress.
pub unsafe extern "system" fn XApuDisconnect(handle: *mut Connection) -> HResult {
    if handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: handle must originate from XApuConnect and be disconnected exactly once.
    let connection = unsafe { Box::from_raw(handle) };
    if !connection.event.is_null() {
        close_result_event(connection.event);
    }
    // SAFETY: memory was allocated by XApuConnect with the stored layout.
    unsafe { dealloc(connection.memory, connection.layout) };
    S_OK
}

/// # Safety
/// `handle` must be live; `command` must point to a valid command structure for its kind;
/// `total`, when non-null, must be writable. Do not disconnect concurrently.
pub unsafe extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HResult {
    if handle.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: handle is a live connection; command begins with a CommandId.
    let connection = unsafe { &*handle };
    let id = unsafe { command.read_unaligned() };
    let mut state = lock(connection);
    let stream = id.stream as usize;
    if stream >= state.streams.len() {
        return XAPU_E_INVALID_STREAM_INDEX;
    }
    if state.queued[stream] >= connection.per_stream {
        return XAPU_E_QUEUE_FULL;
    }

    let mut result = ApuResult {
        id,
        state: 0,
        state_data: 0,
        usec: 0,
        error: S_OK,
        frames: 0,
        output_length: 0,
        output: std::ptr::null_mut(),
        pitch: 1.0,
        input_length: 0,
        input: std::ptr::null(),
    };

    {
        let stream_state = &mut state.streams[stream];
        match id.kind {
            ACTIVATE => {
                // SAFETY: ACTIVATE commands use the Activate layout.
                let activate = unsafe { command.cast::<Activate>().read_unaligned() };
                let (channels, init_length, processing_length, start_pitch) = (
                    activate.channels,
                    activate.init_length,
                    activate.processing_length,
                    activate.start_pitch,
                );
                result.error = if stream_state.decoder.is_some() {
                    XAPU_E_ALREADY_ACTIVE
                } else if !(1..=2).contains(&channels) {
                    E_INVALIDARG
                } else if init_length != 0 || processing_length != 0 {
                    E_NOTIMPL
                } else if start_pitch != 1.0 {
                    XAPU_E_PROCESSING_ERROR
                } else {
                    match OpusDecoder::new(48_000, channels as usize) {
                        Ok(decoder) => {
                            stream_state.decoder = Some(decoder);
                            stream_state.pcm.resize(MAX_FRAMES * channels as usize, 0.0);
                            S_OK
                        }
                        Err(_) => XAPU_E_NO_DEVICE_RESOURCES,
                    }
                };
            }
            DEACTIVATE => {
                stream_state.decoder = None;
                stream_state.pcm.clear();
            }
            RESET => {
                if let Some(decoder) = stream_state.decoder.as_mut() {
                    let _ = decoder.reset_state();
                }
            }
            NOTIFY => {}
            PROCESS => {
                // SAFETY: PROCESS commands use the Process layout.
                let process = unsafe { command.cast::<Process>().read_unaligned() };
                if let Some(decoder) = stream_state.decoder.as_mut() {
                    process_packet(
                        connection.memory,
                        connection.layout.size(),
                        connection.options,
                        decoder,
                        &mut stream_state.pcm,
                        &process,
                        &mut result,
                    );
                } else {
                    result.error = XAPU_E_INVALID_STREAM_INDEX;
                }
            }
            _ => return XAPU_E_INVALID_COMMAND,
        }
    }

    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    state.results.push_back(result);
    if !total.is_null() {
        // SAFETY: total is an optional writable output pointer.
        unsafe { total.write_unaligned(state.commands) };
    }
    if id.options & SIGNAL != 0 && !connection.event.is_null() {
        signal_result_event(connection.event);
    }
    S_OK
}

fn process_packet(
    memory: *mut u8,
    memory_size: usize,
    options: u32,
    decoder: &mut OpusDecoder,
    pcm: &mut Vec<f32>,
    command: &Process,
    result: &mut ApuResult,
) {
    let (input, input_length) = (command.input, command.input_length as usize);
    let (output, output_length) = (command.output, command.output_length as usize);
    let (pitch_ramp, target_pitch) = (command.pitch_ramp, command.target_pitch);
    result.input = input;
    result.input_length = command.input_length;
    result.output = output;

    if pitch_ramp != 0.0 || target_pitch != 1.0 {
        result.error = XAPU_E_PROCESSING_ERROR;
        return;
    }
    if input_length == 0
        || !buffer_is_within_connection(memory, memory_size, input, input_length)
        || !buffer_is_within_connection(memory, memory_size, output, output_length)
    {
        result.error = E_INVALIDARG;
        return;
    }

    let channels = decoder.channels();
    let packet = unsafe { std::slice::from_raw_parts(input, input_length) };
    pcm.resize(MAX_FRAMES * channels, 0.0);
    let decoded = match decoder.decode(packet, MAX_FRAMES, pcm) {
        Ok(frames) => frames,
        Err(_) => {
            result.error = XAPU_E_BAD_OPUS_PACKET;
            return;
        }
    };

    let first = (command.first_frame as usize).min(decoded);
    let frames = (decoded - first).min(command.frame_count as usize);
    let bytes = frames * channels * std::mem::size_of::<f32>();
    if bytes > output_length {
        result.error = XAPU_E_BUFFER_TOO_SMALL;
        return;
    }

    let kept = &pcm[first * channels..(first + frames) * channels];
    if bytes != 0 {
        // SAFETY: the complete output_length range was validated inside connection memory.
        let out = unsafe { std::slice::from_raw_parts_mut(output, bytes) };
        if options & DEINTERLEAVED_OUTPUT != 0 && channels == 2 {
            let (left, right) = out.split_at_mut(frames * 4);
            let (left, _) = left.as_chunks_mut::<4>();
            let (right, _) = right.as_chunks_mut::<4>();
            for (index, frame) in kept.as_chunks::<2>().0.iter().enumerate() {
                left[index] = frame[0].to_le_bytes();
                right[index] = frame[1].to_le_bytes();
            }
        } else {
            for (destination, &sample) in out.as_chunks_mut::<4>().0.iter_mut().zip(kept) {
                *destination = sample.to_le_bytes();
            }
        }
    }

    result.frames = frames as u32;
    result.output_length = bytes as u32;
}

/// # Safety
/// `handle` must be live; `out` must point to writable storage for an `ApuResult`.
/// Do not disconnect concurrently.
pub unsafe extern "system" fn XApuDequeueResult(
    handle: *mut Connection,
    out: *mut ApuResult,
) -> HResult {
    if handle.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: handle is a live connection from XApuConnect.
    let mut state = lock(unsafe { &*handle });
    let Some(result) = state.results.pop_front() else {
        return XAPU_E_PENDING_RESULTS;
    };
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    // SAFETY: out points to writable storage for one ApuResult; unaligned is supported.
    unsafe { out.write_unaligned(result) };
    S_OK
}

/// # Safety
/// `handle` must be live; `total`, when non-null, must be writable. Do not disconnect concurrently.
pub unsafe extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle is a live connection from XApuConnect.
    let state = lock(unsafe { &*handle });
    if !total.is_null() {
        // SAFETY: total is an optional writable output pointer.
        unsafe { total.write_unaligned(state.dequeued) };
    }
    state.results.len() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder};

    fn id(kind: u32, stream: u32) -> CommandId {
        CommandId {
            kind,
            stream,
            sequence: 7,
            options: 0,
            context: 0x1234,
        }
    }

    fn connect(memory_size: u32, options: u32) -> (*mut Connection, *mut u8) {
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 4,
            commands_per_stream: 2,
            memory: memory_size,
            frames_per_output: 0,
            options,
        };
        let mut output = std::mem::MaybeUninit::<ConnectOutput>::uninit();
        let mut handle = std::ptr::null_mut();
        // SAFETY: all pointers refer to valid test-owned structures.
        assert_eq!(
            unsafe { XApuConnect(&input, output.as_mut_ptr(), &mut handle) },
            S_OK
        );
        // SAFETY: XApuConnect returned S_OK and initialized both output parameters.
        let output = unsafe { output.assume_init() };
        (handle, output.memory.cast())
    }

    fn activate(handle: *mut Connection, stream: u32, channels: u32) {
        let command = Activate {
            id: id(ACTIVATE, stream),
            channels,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 1.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            enqueue(handle, (&raw const command).cast(), std::ptr::null_mut()),
            S_OK
        );
    }

    fn enqueue(handle: *mut Connection, command: *const CommandId, total: *mut u32) -> HResult {
        // SAFETY: test commands and connection handles remain valid for each call.
        unsafe { XApuEnqueueCommand(handle, command, total) }
    }

    fn disconnect(handle: *mut Connection) -> HResult {
        // SAFETY: each test disconnects its live handle exactly once after queued work completes.
        unsafe { XApuDisconnect(handle) }
    }

    fn get_result_count(handle: *mut Connection, total: *mut u32) -> u32 {
        // SAFETY: handle is live and total is null or points to a writable u32.
        unsafe { XApuGetResultCount(handle, total) }
    }

    fn dequeue_into(handle: *mut Connection, out: *mut ApuResult) -> HResult {
        // SAFETY: handle is live and out is null or points to writable result storage.
        unsafe { XApuDequeueResult(handle, out) }
    }

    fn make_stereo_packet(left_gain: f32, right_gain: f32) -> (Vec<u8>, usize) {
        let pcm: Vec<f32> = (0..960 * 2)
            .map(|index| {
                let frame = (index / 2) as f32;
                let phase = frame * std::f32::consts::TAU / 48_000.0;
                if index % 2 == 0 {
                    (phase * 440.0).sin() * left_gain
                } else {
                    (phase * 880.0).sin() * right_gain
                }
            })
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = vec![0u8; 1_500];
        let length = encoder.encode(&pcm, 960, &mut packet).unwrap();
        (packet, length)
    }

    fn dequeue(handle: *mut Connection) -> ApuResult {
        let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
        assert_eq!(dequeue_into(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: XApuDequeueResult wrote the complete packed result.
        unsafe { result.assume_init() }
    }

    #[test]
    fn public_layouts_match_the_reference_contract() {
        assert_eq!(std::mem::size_of::<ConnectInput>(), 24);
        assert_eq!(std::mem::size_of::<ConnectOutput>(), 16);
        assert_eq!(std::mem::size_of::<CommandId>(), 24);
        assert_eq!(std::mem::size_of::<Activate>(), 56);
        assert_eq!(std::mem::size_of::<Process>(), 64);
        assert_eq!(std::mem::size_of::<ApuResult>(), 0x50);
    }

    #[test]
    fn decodes_opus_and_preserves_per_stream_queue_semantics() {
        let (handle, memory) = connect(0x40_000, 0);
        activate(handle, 3, 2);
        let (packet, packet_length) = make_stereo_packet(0.5, 0.5);
        // SAFETY: packet and output regions lie within the connection memory allocation.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), memory, packet_length) };

        let process = Process {
            id: id(PROCESS, 3),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: packet_length as u32,
            input: memory,
            output_length: 0x1_0000,
            output: memory.wrapping_add(0x10_000),
        };
        let mut total = 0;
        assert_eq!(
            enqueue(handle, (&raw const process).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 2);
        assert_eq!(
            enqueue(handle, (&raw const process).cast(), &mut total),
            XAPU_E_QUEUE_FULL
        );
        assert_eq!(get_result_count(handle, std::ptr::null_mut()), 2);

        let activation_result = dequeue(handle);
        let activation_error = activation_result.error;
        assert_eq!(activation_error, S_OK);
        let process_result = dequeue(handle);
        let (process_error, frames, output_length) = (
            process_result.error,
            process_result.frames,
            process_result.output_length,
        );
        assert_eq!(process_error, S_OK);
        assert_eq!(frames, 960);
        assert_eq!(output_length, 960 * 2 * 4);

        // SAFETY: the decoder wrote 960 stereo frames to this in-range output buffer.
        let decoded = unsafe {
            std::slice::from_raw_parts(memory.wrapping_add(0x10_000).cast::<f32>(), 1_920)
        };
        let energy = decoded.iter().map(|sample| sample * sample).sum::<f32>() / 1_920.0;
        assert!(energy > 0.01, "expected decoded PCM energy, got {energy}");
        assert_eq!(dequeue_into(handle, std::ptr::null_mut()), E_INVALIDARG);
        let mut dequeued = 0;
        assert_eq!(get_result_count(handle, &mut dequeued), 0);
        assert_eq!(dequeued, 2);
        assert_eq!(disconnect(handle), S_OK);
    }

    #[test]
    fn rejects_out_of_range_buffers_and_reports_small_output() {
        let (handle, memory) = connect(0x40_000, 0);
        activate(handle, 0, 2);
        let activation_result = dequeue(handle);
        let activation_error = activation_result.error;
        assert_eq!(activation_error, S_OK);
        let (packet, packet_length) = make_stereo_packet(0.5, 0.5);
        // SAFETY: packet is copied into the connection's allocated memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), memory, packet_length) };

        let invalid_input = Process {
            id: id(PROCESS, 0),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: packet_length as u32,
            input: 1usize as *const u8,
            output_length: 0x1_0000,
            output: memory.wrapping_add(0x10_000),
        };
        assert_eq!(
            enqueue(
                handle,
                (&raw const invalid_input).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        let invalid_result = dequeue(handle);
        let invalid_error = invalid_result.error;
        assert_eq!(invalid_error, E_INVALIDARG);

        let output = memory.wrapping_add(0x20_000);
        // SAFETY: sentinel bytes are inside the connection memory.
        unsafe { std::ptr::write_bytes(output, 0xA5, 4) };
        let small_output = Process {
            id: id(PROCESS, 0),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: packet_length as u32,
            input: memory,
            output_length: 4,
            output,
        };
        assert_eq!(
            enqueue(
                handle,
                (&raw const small_output).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        let result = dequeue(handle);
        let (error, frames) = (result.error, result.frames);
        assert_eq!(error, XAPU_E_BUFFER_TOO_SMALL);
        assert_eq!(frames, 0);
        // SAFETY: the four sentinel bytes remain inside the connection memory.
        let sentinel = unsafe { std::slice::from_raw_parts(output, 4) };
        assert_eq!(sentinel, &[0xA5; 4]);

        let unsupported_pitch = Process {
            id: id(PROCESS, 0),
            pitch_ramp: 0.0,
            target_pitch: 1.25,
            first_frame: 0,
            frame_count: 960,
            input_length: packet_length as u32,
            input: memory,
            output_length: 0x1_0000,
            output: memory.wrapping_add(0x30_000),
        };
        assert_eq!(
            enqueue(
                handle,
                (&raw const unsupported_pitch).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        let result = dequeue(handle);
        let error = result.error;
        assert_eq!(error, XAPU_E_PROCESSING_ERROR);
        assert_eq!(disconnect(handle), S_OK);
    }

    #[test]
    fn deinterleaved_output_preserves_channel_order_with_unaligned_buffers() {
        let (handle, memory) = connect(0x40_000, DEINTERLEAVED_OUTPUT);
        activate(handle, 1, 2);
        let activation_result = dequeue(handle);
        let activation_error = activation_result.error;
        assert_eq!(activation_error, S_OK);
        let (packet, packet_length) = make_stereo_packet(0.5, 0.2);
        // SAFETY: packet is copied into the connection's allocated memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), memory, packet_length) };
        let output = memory.wrapping_add(0x20_001);
        let process = Process {
            id: id(PROCESS, 1),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: packet_length as u32,
            input: memory,
            output_length: 0x1_0000,
            output,
        };
        assert_eq!(
            enqueue(handle, (&raw const process).cast(), std::ptr::null_mut()),
            S_OK
        );
        let result = dequeue(handle);
        let (error, frames) = (result.error, result.frames);
        assert_eq!(error, S_OK);
        assert_eq!(frames, 960);

        // SAFETY: the decoder wrote 960 left and 960 right samples at this in-range address.
        let bytes = unsafe { std::slice::from_raw_parts(output, 960 * 2 * 4) };
        let (left, right) = bytes.split_at(960 * 4);
        let left_energy = left
            .chunks_exact(4)
            .map(|sample| f32::from_le_bytes(sample.try_into().unwrap()).powi(2))
            .sum::<f32>();
        let right_energy = right
            .chunks_exact(4)
            .map(|sample| f32::from_le_bytes(sample.try_into().unwrap()).powi(2))
            .sum::<f32>();
        assert!(left_energy > right_energy * 2.0);
        assert_eq!(disconnect(handle), S_OK);
    }
}
