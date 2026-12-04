#![deny(unsafe_code)]

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod d3d12;

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use unvi_diagnostics::{Severity, metrics, record};

const TRACE_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsCall {
    XboxCreateDevice,
    CreateNativeDevice,
    ConfigureVirtualMemory,
    CreateCommandQueue,
    CreateCommandList,
    CreateResource,
    CreateHeap,
    CreateDescriptorHeap,
    ResourceBarrier,
    ExecuteCommandLists,
    SignalFence,
    WaitFence,
    CreatePipeline,
    Other,
    SerializeRootSignature,
    CreateFence,
    CreateCommandAllocator,
    ResetCommandList,
}

#[derive(Debug, Clone)]
pub struct GraphicsEvent {
    pub sequence: u64,
    pub call: GraphicsCall,
    pub module: String,
    pub symbol: String,
}

#[derive(Default)]
struct TraceState {
    next_sequence: u64,
    events: VecDeque<GraphicsEvent>,
}

fn trace() -> &'static Mutex<TraceState> {
    static TRACE: OnceLock<Mutex<TraceState>> = OnceLock::new();
    TRACE.get_or_init(|| Mutex::new(TraceState::default()))
}

pub fn record_call(call: GraphicsCall, module: &str, symbol: &str) {
    metrics().graphics_call();
    let mut trace = trace().lock().unwrap_or_else(|error| error.into_inner());
    trace.next_sequence = trace.next_sequence.wrapping_add(1).max(1);
    let event = GraphicsEvent {
        sequence: trace.next_sequence,
        call,
        module: module.to_owned(),
        symbol: symbol.to_owned(),
    };
    if trace.events.len() == TRACE_CAPACITY {
        trace.events.pop_front();
    }
    trace.events.push_back(event);
    record(
        Severity::Trace,
        "graphics",
        format!("{module}!{symbol}: {call:?}"),
    );
}

pub fn snapshot() -> Vec<GraphicsEvent> {
    trace()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .events
        .iter()
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_graphics_calls_in_order() {
        record_call(
            GraphicsCall::XboxCreateDevice,
            "d3d12_xs.dll",
            "D3D12XboxCreateDevice",
        );
        let events = snapshot();
        assert!(events.iter().any(|event| {
            event.call == GraphicsCall::XboxCreateDevice && event.symbol == "D3D12XboxCreateDevice"
        }));
    }
}
