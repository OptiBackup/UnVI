//! Xbox queue `CopyPageMappingsBatchX`: the title streams texture data into
//! 64 KiB pages of a registered pool and maps those pages at the GPU
//! addresses of its tiled resources.
//!
//! The mapping table is kept here, page by page. Native resources do not
//! share the title's tiled page layout, so their contents are produced from
//! this table by the texture upload path, not by remapping memory.

use std::collections::BTreeMap;
use std::sync::Mutex;

use unvi_diagnostics::{Severity, record};
use windows_sys::Win32::Foundation::{E_INVALIDARG, S_OK};
use windows_sys::core::HRESULT;

/// Bytes per mapped page.
pub(super) const PAGE: u64 = 64 << 10;

/// A run of destination pages and how they are mapped.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PageRange {
    /// 0: `count` pool pages from `start`; 1: pool page `start` for each page;
    /// 2: unmapped; 3: left as they are.
    kind: u32,
    start: u32,
    count: u32,
}

/// The ranges mapped from one destination address on.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PageBatch {
    destination: u64,
    count: u32,
    ranges: *const PageRange,
}

/// Destination page address → pool page address.
static MAPPINGS: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

/// Pool page backing the destination page that contains `address`, if mapped.
pub fn mapped_page(address: u64) -> Option<u64> {
    let page = address - address % PAGE;
    MAPPINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&page)
        .map(|pool_page| pool_page + address % PAGE)
}

/// One validated run: (destination page, pool page or `None` to unmap).
fn expand(
    destination: u64,
    range: PageRange,
    pool: u64,
    pool_pages: u32,
) -> Option<Vec<(u64, Option<u64>)>> {
    destination.checked_add(u64::from(range.count) * PAGE)?;
    pool.checked_add(u64::from(pool_pages) * PAGE)?;
    let inside = |pages: u32| {
        range
            .start
            .checked_add(pages)
            .is_some_and(|end| end <= pool_pages)
    };
    let source = |index: u32| pool + u64::from(index) * PAGE;
    let pages = (0..u64::from(range.count)).map(|i| destination + i * PAGE);
    match range.kind {
        0 if inside(range.count) => Some(
            pages
                .zip(range.start..)
                .map(|(page, index)| (page, Some(source(index))))
                .collect(),
        ),
        1 if inside(1) => Some(
            pages
                .map(|page| (page, Some(source(range.start))))
                .collect(),
        ),
        2 => Some(pages.map(|page| (page, None)).collect()),
        3 => Some(Vec::new()),
        _ => None,
    }
}

/// Applies the batches atomically: nothing changes if any range is invalid.
///
/// # Safety
/// `batches` points to `count` batches, each with its `count` ranges.
pub unsafe fn copy_page_mappings_batch(
    count: u32,
    batches: *const PageBatch,
    pool: u64,
    pool_pages: u32,
    flags: u32,
) -> HRESULT {
    if (count > 0 && batches.is_null()) || !super::xbox_resources::registered_pool(pool, pool_pages)
    {
        record(
            Severity::Error,
            "page-mappings",
            format!(
                "rejected batch count={count} pool={pool:#x} pages={pool_pages} flags={flags:#x}"
            ),
        );
        return E_INVALIDARG;
    }
    let batches = if count == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(batches, count as usize) }
    };
    let mut changes = Vec::new();
    let capture = std::env::var_os("UNVI_CAPTURE_PSO_CONTRACT").is_some();
    let mut runs = Vec::new();
    for batch in batches {
        if (batch.count > 0 && batch.ranges.is_null()) || batch.destination % PAGE != 0 {
            return E_INVALIDARG;
        }
        let ranges = if batch.count == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(batch.ranges, batch.count as usize) }
        };
        let mut destination = batch.destination;
        for &range in ranges {
            let Some(run) = expand(destination, range, pool, pool_pages) else {
                record(
                    Severity::Error,
                    "page-mappings",
                    format!(
                        "invalid range {range:?} at {destination:#x} pool={pool:#x} pages={pool_pages}"
                    ),
                );
                return E_INVALIDARG;
            };
            changes.extend(run);
            if capture {
                runs.push((destination, range));
            }
            let Some(next) = destination.checked_add(u64::from(range.count) * PAGE) else {
                return E_INVALIDARG;
            };
            destination = next;
        }
    }
    let Some(mapped_count) = super::xbox_resources::with_registered_pool(pool, pool_pages, || {
        let mut mappings = MAPPINGS.lock().unwrap_or_else(|e| e.into_inner());
        for (page, source) in changes {
            match source {
                Some(source) => mappings.insert(page, source),
                None => mappings.remove(&page),
            };
        }
        for (destination, range) in runs {
            record(
                Severity::Info,
                "native-page-range",
                format!(
                    "destination={destination:#x} pool={pool:#x} kind={} start={} count={}",
                    range.kind, range.start, range.count
                ),
            );
        }
        mappings.len()
    }) else {
        return E_INVALIDARG;
    };
    static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
        record(
            Severity::Info,
            "page-mappings",
            format!(
                "batches={count} pool={pool:#x} pages={pool_pages} mapped pages now {mapped_count}"
            ),
        );
    }
    S_OK
}

/// Called with the pool registry locked, so no mapping can be published after retirement.
pub(super) fn retire_unregistered_pages(still_registered: impl Fn(u64) -> bool) {
    MAPPINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, source| still_registered(*source));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_kinds_expand_to_pages() {
        let pool = 0x1000_0000;
        let run = |kind, start, count| expand(0x40_0000, PageRange { kind, start, count }, pool, 4);
        assert_eq!(
            run(0, 1, 2).unwrap(),
            vec![
                (0x40_0000, Some(pool + PAGE)),
                (0x41_0000, Some(pool + 2 * PAGE))
            ]
        );
        assert_eq!(
            run(1, 3, 2).unwrap(),
            vec![
                (0x40_0000, Some(pool + 3 * PAGE)),
                (0x41_0000, Some(pool + 3 * PAGE))
            ]
        );
        assert_eq!(run(2, 0, 1).unwrap(), vec![(0x40_0000, None)]);
        assert!(run(3, 9, 9).unwrap().is_empty());
        assert!(run(0, 3, 2).is_none());
        assert!(run(7, 0, 1).is_none());
        assert!(
            expand(
                u64::MAX - PAGE + 1,
                PageRange {
                    kind: 0,
                    start: 0,
                    count: 1
                },
                pool,
                4
            )
            .is_none()
        );
        assert!(
            expand(
                0x40_0000,
                PageRange {
                    kind: 0,
                    start: 0,
                    count: 1
                },
                u64::MAX - PAGE + 1,
                1
            )
            .is_none()
        );
    }

    #[test]
    fn pool_retirement_removes_only_unregistered_sources() {
        use super::super::xbox_resources::{register_page_pool_x, unregister_page_pool_x};
        let first_pool = 0x7788_1000_0000;
        let second_pool = first_pool + 2 * PAGE;
        let dest = 0x7789_1000_0000;
        let mut first = 0;
        let mut second = 0;
        unsafe {
            assert_eq!(
                register_page_pool_x(std::ptr::null_mut(), first_pool, 2, &mut first),
                S_OK
            );
            assert_eq!(
                register_page_pool_x(std::ptr::null_mut(), second_pool, 2, &mut second),
                S_OK
            );
            let range = PageRange {
                kind: 0,
                start: 1,
                count: 1,
            };
            let batch = |destination| PageBatch {
                destination,
                count: 1,
                ranges: &raw const range,
            };
            assert_eq!(
                copy_page_mappings_batch(1, &batch(dest), first_pool, 2, 0),
                S_OK
            );
            assert_eq!(
                copy_page_mappings_batch(1, &batch(dest + PAGE), second_pool, 2, 0),
                S_OK
            );
            assert_eq!(mapped_page(dest + 123), Some(first_pool + PAGE + 123));
            assert_eq!(unregister_page_pool_x(std::ptr::null_mut(), first), S_OK);
            assert_eq!(mapped_page(dest), None);
            assert_eq!(mapped_page(dest + PAGE), Some(second_pool + PAGE));
            assert_eq!(
                copy_page_mappings_batch(1, &batch(dest), first_pool, 2, 0),
                E_INVALIDARG
            );
            assert_eq!(unregister_page_pool_x(std::ptr::null_mut(), second), S_OK);
            assert_eq!(mapped_page(dest + PAGE), None);
        }
    }
}
