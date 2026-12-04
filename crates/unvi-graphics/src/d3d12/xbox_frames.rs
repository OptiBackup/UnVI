//! Frame pacing the title waits on.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Xbox `WaitFrameEventX(kind, timeout_ms, list, flags, token)`.
pub(super) const SLOT_WAIT_FRAME_EVENT_X: usize = 80;
/// Xbox `GetFrameStatisticsX(token, kinds, count, out)`.
pub(super) const SLOT_GET_FRAME_STATISTICS_X: usize = 81;

/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// Make the frame's token even if the wait times out.
const TOKEN_ON_TIMEOUT: u32 = 2;
const TIMEOUT: i32 = 1;
const SIXTIETH: Duration = Duration::from_micros(16_667);

/// A free-running clock ticking once per frame interval.
struct Clock {
    start: Instant,
    interval: Duration,
    /// The tick number at `start`, so ticks go on across interval changes.
    first: u64,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);
/// Frames begun so far: origin tokens count frames, not ticks.
static FRAME: AtomicU64 = AtomicU64::new(0);
/// The last tick a wait for each event ended on.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn last(kind: u32) -> &'static AtomicU64 {
    &LAST[(kind as usize).min(LAST.len() - 1)]
}

/// `SetFrameIntervalX`: a frame every `interval_us` (0 keeps 60 Hz), from the last tick on.
pub(super) fn set_interval(interval_us: u32) {
    let interval = match interval_us {
        0 => SIXTIETH,
        us => Duration::from_micros(us.into()),
    };
    let first = LAST
        .iter()
        .map(|t| t.load(Ordering::Relaxed))
        .max()
        .unwrap_or(0);
    *CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Clock {
        start: Instant::now(),
        interval,
        first,
    });
}

/// The next tick after now and after the last one `kind` ended on, and how
/// long until it. Ticks are absolute, so lateness never accumulates.
fn next_tick(kind: u32) -> (u64, Duration) {
    let mut clock = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
    let clock = clock.get_or_insert_with(|| Clock {
        start: Instant::now(),
        interval: SIXTIETH,
        first: 0,
    });
    let elapsed = clock.start.elapsed().as_nanos();
    let interval = clock.interval.as_nanos().max(1);
    let tick =
        (clock.first + (elapsed / interval) as u64 + 1).max(last(kind).load(Ordering::Relaxed) + 1);
    let at = u128::from(tick - clock.first) * interval;
    (
        tick,
        Duration::from_nanos(at.saturating_sub(elapsed) as u64),
    )
}

/// shortcut: paced by a free-running clock at the title's interval, not by presents, and
/// `ScheduleFrameEventX` offsets are ignored (the title schedules 0); tie both to presentation later.
pub(super) unsafe extern "system" fn wait_frame_event_x(
    _this: *mut c_void,
    kind: u32,
    timeout_ms: u32,
    _list: *const c_void,
    flags: u32,
    token: *mut u64,
) -> i32 {
    let (tick, wait) = next_tick(kind);
    let limit = Duration::from_millis(timeout_ms.into());
    let hr = if wait > limit {
        std::thread::sleep(limit);
        TIMEOUT
    } else {
        std::thread::sleep(wait);
        last(kind).fetch_max(tick, Ordering::Relaxed);
        0
    };
    // The title polls the origin with "token on time-out" and starts
    // its next frame at once: every such frame needs a token of its own.
    if kind == ORIGIN && (hr == 0 || flags & TOKEN_ON_TIMEOUT != 0) && !token.is_null() {
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        // SAFETY: checked non-null; the title passes room for its token.
        unsafe { token.write(frame) };
    }
    hr
}

/// No statistics are kept, so none are returned.
pub(super) unsafe extern "system" fn get_frame_statistics_x(
    _this: *mut c_void,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut c_void,
) -> i32 {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_waits_hand_out_increasing_tokens() {
        let (mut first, mut second) = (0, 0);
        // SAFETY: the wait only writes the token.
        unsafe {
            assert_eq!(
                wait_frame_event_x(
                    std::ptr::null_mut(),
                    ORIGIN,
                    100,
                    std::ptr::null(),
                    0,
                    &mut first
                ),
                0
            );
            assert_eq!(
                wait_frame_event_x(
                    std::ptr::null_mut(),
                    ORIGIN,
                    100,
                    std::ptr::null(),
                    0,
                    &mut second
                ),
                0
            );
        }
        assert!(second > first);
    }

    #[test]
    fn polled_origins_each_begin_a_new_frame() {
        let (mut first, mut second) = (0, 0);
        // SAFETY: the wait only writes the token.
        unsafe {
            for token in [&mut first, &mut second] {
                wait_frame_event_x(
                    std::ptr::null_mut(),
                    ORIGIN,
                    0,
                    std::ptr::null(),
                    TOKEN_ON_TIMEOUT,
                    token,
                );
            }
        }
        assert!(second > first, "{first} then {second}");
    }
}
