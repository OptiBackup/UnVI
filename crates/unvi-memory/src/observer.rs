//! Narrow facade to the D3D12 memory observer. This records CPU-side mapping
//! and write events; it does not imply GPU residency, upload completion or a
//! queue-fence guarantee.

pub use unvi_graphics::d3d12::memory_observer::{
    Event, EventBatch, EventKind, RemappingGuard, Snapshot, WriteGuard, begin_remapping,
    begin_write, record_allocation, record_kernel_write_prepared, record_memory_remapped,
    record_memory_section, record_memory_section_gone, record_memory_splitting,
    record_memory_unmapping, record_memory_view, record_remapping_range, record_soft_make_real,
    record_write_completed, snapshot, take_events,
};
