//! Allocator-counted verification that drained multiline framing allocates zero
//! heap memory on the steady-state response path.

use nntp_proxy::protocol::RequestKind;
use nntp_proxy::session::{DrainedFramingHarness, build_test_multiline_response};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;

thread_local! {
    static COUNTING_ENABLED: Cell<bool> = const { Cell::new(false) };
    static ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
    static REALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.with(Cell::get) {
            ALLOC_CALLS.with(|c| c.set(c.get() + 1));
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.with(Cell::get) {
            ALLOC_CALLS.with(|c| c.set(c.get() + 1));
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.with(Cell::get) {
            REALLOC_CALLS.with(|c| c.set(c.get() + 1));
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    ALLOC_CALLS.with(|c| c.set(0));
    REALLOC_CALLS.with(|c| c.set(0));
    COUNTING_ENABLED.with(|c| c.set(true));
    let result = f();
    COUNTING_ENABLED.with(|c| c.set(false));
    let allocs = ALLOC_CALLS.with(Cell::get);
    let reallocs = REALLOC_CALLS.with(Cell::get);
    (result, allocs, reallocs)
}

#[test]
fn drained_multiline_framing_does_not_allocate_for_large_body_and_over() {
    let body = build_test_multiline_response("222 0 <large-body@example>\r\n", 1_536 * 1024);
    let over = build_test_multiline_response("224 Overview follows\r\n", 5_242_880);
    let stat = b"223 1 <stat@example>\r\n";

    for chunk_size in [1, 31, 64, 256, 65_536] {
        // Skip tiny chunk loops over 5 MiB (already verified at 1/31/64 on 1.5 MiB and >= 256 on 5 MiB).
        if chunk_size >= 64 {
            let over_chunks: Vec<&[u8]> = over.chunks(chunk_size).collect();
            let mut over_harness = DrainedFramingHarness::with_pending_kinds(&[RequestKind::Over]);
            let ((completed, bytes), allocs, reallocs) =
                measure_allocs(|| over_harness.drain_chunks(&over_chunks));
            assert_eq!(completed, 1);
            assert_eq!(bytes, over.len());
            assert!(!over_harness.has_malformed_reply());
            assert_eq!(
                (allocs, reallocs),
                (0, 0),
                "unexpected allocation draining OVER with chunk_size={chunk_size}"
            );
        }

        let body_chunks: Vec<&[u8]> = body.chunks(chunk_size).collect();
        let mut body_harness = DrainedFramingHarness::with_pending_kinds(&[RequestKind::Body]);
        let ((completed, bytes), allocs, reallocs) =
            measure_allocs(|| body_harness.drain_chunks(&body_chunks));
        assert_eq!(completed, 1);
        assert_eq!(bytes, body.len());
        assert!(!body_harness.has_malformed_reply());
        assert_eq!(
            (allocs, reallocs),
            (0, 0),
            "unexpected allocation draining BODY with chunk_size={chunk_size}"
        );
    }

    // Exercise terminator split on the exact `\r\n.\r\n` boundary plus interleaved single-line reply.
    let mut mixed = Vec::with_capacity(body.len() + stat.len() + over.len());
    mixed.extend_from_slice(&body);
    mixed.extend_from_slice(stat);
    mixed.extend_from_slice(&over);

    let split_terminator = body.len() - 3;
    let mixed_chunks = vec![
        &mixed[..split_terminator],
        &mixed[split_terminator..body.len()],
        &mixed[body.len()..body.len() + stat.len()],
        &mixed[body.len() + stat.len()..mixed.len() - 2],
        &mixed[mixed.len() - 2..],
    ];
    let mut mixed_harness = DrainedFramingHarness::with_pending_kinds(&[
        RequestKind::Body,
        RequestKind::Stat,
        RequestKind::Over,
    ]);
    let ((completed, bytes), allocs, reallocs) =
        measure_allocs(|| mixed_harness.drain_chunks(&mixed_chunks));
    assert_eq!(completed, 3);
    assert_eq!(bytes, mixed.len());
    assert!(!mixed_harness.has_malformed_reply());
    assert_eq!((allocs, reallocs), (0, 0));

    // Negative control: verify an intentional heap allocation inside the counted window is caught.
    let (_leaked, probe_allocs, _) = measure_allocs(|| Vec::<u8>::with_capacity(64));
    assert!(
        probe_allocs >= 1,
        "counting allocator must fail when temporary allocations occur"
    );
}
