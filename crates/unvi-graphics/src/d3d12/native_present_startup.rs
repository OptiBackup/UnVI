//! Evidence for the single startup plane, not a general resource state tracker.

use std::sync::{Mutex, OnceLock};

#[derive(Debug, Default)]
struct Startup {
    displays: Vec<(usize, usize)>,
    clear: Option<(usize, usize)>,
    first_queue: Option<usize>,
    submitted: Option<(usize, usize)>,
    finished: bool,
}

impl Startup {
    fn display(&mut self, resource: usize) {
        if self.finished
            || resource == 0
            || self.displays.len() >= 2
            || self
                .displays
                .iter()
                .any(|(identity, _)| *identity == resource)
        {
            self.finished = true;
        } else {
            self.displays.push((resource, 0));
        }
    }

    fn rtv(&mut self, resource: usize, handle: usize) {
        for (identity, view) in &mut self.displays {
            if *identity == resource {
                *view = handle;
            } else if *view == handle {
                *view = 0;
            }
        }
    }

    fn clear(&mut self, list: usize, handle: usize, count: u32) {
        if self.finished || handle == 0 {
            return;
        }
        if let Some(&(resource, _)) = self.displays.iter().find(|(_, view)| *view == handle) {
            if list == 0 || count != 0 || self.clear.is_some() {
                self.finished = true;
            } else {
                self.clear = Some((resource, list));
            }
        }
    }

    fn submitted(&mut self, queue: usize, lists: &[usize], token: u64, flags: u32, kind: u32) {
        if self.finished
            || self.submitted.is_some()
            || queue == 0
            || token != 1
            || kind != 0
            || lists.len() != 1
        {
            self.finished = true;
            return;
        }
        // Recording can overlap the first submission; its completion still
        // precedes the clear submission on the same DIRECT queue.
        if flags == 0
            && self.first_queue.is_none()
            && !self.clear.is_some_and(|(_, list)| lists.contains(&list))
        {
            self.first_queue = Some(queue);
            return;
        }
        if let Some((resource, list)) = self.clear {
            if lists.contains(&list) {
                if self.finished
                    || queue == 0
                    || token != 1
                    || flags != 3
                    || self.first_queue != Some(queue)
                    || kind != 0
                    || lists.len() != 1
                    || self.submitted.is_some()
                {
                    self.finished = true;
                } else {
                    self.submitted = Some((resource, queue));
                }
            } else {
                self.finished = true;
            }
        } else {
            self.finished = true;
        }
    }

    fn take(&mut self, resource: usize, queue: usize, token: u64) -> bool {
        let matched = !self.finished
            && self.displays.len() == 2
            && token == 1
            && self.submitted == Some((resource, queue));
        self.finished = true;
        matched
    }
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("UNVI_PRESENT_STARTUP_CLEAR").is_some_and(|value| value == "1")
    })
}

fn state() -> std::sync::MutexGuard<'static, Startup> {
    static STATE: OnceLock<Mutex<Startup>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(Startup::default()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

pub(super) fn display(resource: usize) {
    if enabled() {
        state().display(resource);
    }
}

pub(super) fn rtv(resource: usize, handle: usize) {
    if enabled() {
        state().rtv(resource, handle);
    }
}

/// The exact display resources created in RENDER_TARGET and kept there by presentation.
pub(super) fn display_for_rtv(handle: usize) -> Option<usize> {
    if !enabled() || handle == 0 {
        return None;
    }
    state()
        .displays
        .iter()
        .find_map(|&(resource, view)| (view == handle).then_some(resource))
}

pub fn clear(list: usize, handle: usize, count: u32) {
    if enabled() {
        state().clear(list, handle, count);
    }
}

pub fn submitted(queue: usize, lists: &[usize], token: u64, flags: u32, kind: u32) {
    if enabled() {
        state().submitted(queue, lists, token, flags, kind);
    }
}

pub(super) fn take(resource: usize, queue: usize, token: u64) -> bool {
    if !enabled() {
        return false;
    }
    let mut state = state();
    unvi_diagnostics::record(
        unvi_diagnostics::Severity::Info,
        "native-present",
        format!(
            "startup proof resource={resource:#x} queue={queue:#x} token={token} state={state:?}"
        ),
    );
    state.take(resource, queue, token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Startup {
        let mut state = Startup::default();
        state.display(1);
        state.display(2);
        state.rtv(1, 3);
        state.clear(4, 3, 0);
        state.submitted(5, &[7], 1, 0, 0);
        state.submitted(5, &[4], 1, 3, 0);
        state
    }

    #[test]
    fn startup_requires_same_resource_queue_and_single_submission() {
        let mut state = fixture();
        assert!(state.take(1, 5, 1));
        assert!(!state.take(1, 5, 1));
        assert!(!fixture().take(2, 5, 1));
        assert!(!fixture().take(1, 6, 1));
        assert!(!fixture().take(1, 5, 2));
        let mut state = fixture();
        state.submitted(5, &[4], 1, 3, 0);
        assert!(!state.take(1, 5, 1));
    }
}
