use apicloud_openai::sse::{
    SseCapacityShedRewriter, SseFrameInspector, rewrite_capacity_shed_sse_event,
};
use apicloud_openai::ws::rewrite_capacity_shed_ws_frame;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};

thread_local! {
    static COUNTING_ENABLED: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOC_COUNT: AtomicUsize = const { AtomicUsize::new(0) };
}

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNTING_ENABLED.try_with(|enabled| {
            if enabled.get() {
                let _ = THREAD_ALLOC_COUNT.try_with(|c| {
                    c.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = COUNTING_ENABLED.try_with(|enabled| {
            if enabled.get() {
                let _ = THREAD_ALLOC_COUNT.try_with(|c| {
                    c.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = COUNTING_ENABLED.try_with(|enabled| {
            if enabled.get() {
                let _ = THREAD_ALLOC_COUNT.try_with(|c| {
                    c.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        unsafe { System.alloc_zeroed(layout) }
    }
}

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn count_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            let _ = COUNTING_ENABLED.try_with(|e| e.set(false));
        }
    }

    THREAD_ALLOC_COUNT.with(|c| c.store(0, Ordering::SeqCst));
    COUNTING_ENABLED.with(|e| e.set(true));
    let _guard = ResetGuard;
    let res = f();
    COUNTING_ENABLED.with(|e| e.set(false));
    let count = THREAD_ALLOC_COUNT.with(|c| c.load(Ordering::SeqCst));
    (res, count)
}

const DELTA_TYPES: [&str; 3] = [
    "response.output_text.delta",
    "response.reasoning_summary_text.delta",
    "response.function_call_arguments.delta",
];

/// Build 1,000 realistic 200B..=2KB delta frames spanning text, reasoning summary, and tool arguments.
fn build_realistic_delta_corpus(count: usize) -> (Vec<String>, Vec<Vec<u8>>) {
    let mut ws_frames = Vec::with_capacity(count);
    let mut sse_events = Vec::with_capacity(count);

    for i in 0..count {
        let ev_type = DELTA_TYPES[i % DELTA_TYPES.len()];
        // Deterministically sweep payload size across 200B..=2000B.
        let target_delta_len = 80 + ((i * 137) % 1680);
        let snippet = match i % 3 {
            0 => "fn compute_checksum(buf: &[u8]) -> u64 { buf.iter().fold(0u64, |a, b| a.wrapping_add(*b as u64)) } ",
            1 => "Analyzing upstream retry budget and boundary safety before emitting next token chunk. ",
            _ => "{\\\"path\\\":\\\"src/lib.rs\\\",\\\"line\\\":42,\\\"note\\\":\\\"incremental tool argument chunk\\\"} ",
        };
        let mut delta = String::with_capacity(target_delta_len + snippet.len());
        while delta.len() < target_delta_len {
            delta.push_str(snippet);
        }
        delta.truncate(target_delta_len);

        let ws_json = format!(
            "{{\"type\":\"{ev_type}\",\"sequence_number\":{i},\"item_id\":\"item_{i:04}\",\"output_index\":0,\"content_index\":0,\"delta\":\"{delta}\"}}"
        );
        let sse_event = format!("event: {ev_type}\ndata: {ws_json}\n\n").into_bytes();

        assert!(
            (200..=2048).contains(&ws_json.len()),
            "ws frame #{i} out of realistic 200B..=2KB range: {} bytes",
            ws_json.len()
        );
        assert!(
            (200..=2048).contains(&sse_event.len()),
            "sse event #{i} out of realistic 200B..=2KB range: {} bytes",
            sse_event.len()
        );

        ws_frames.push(ws_json);
        sse_events.push(sse_event);
    }

    (ws_frames, sse_events)
}

#[test]
fn test_counting_allocator_is_non_vacuous() {
    let (boxed, allocs_box) = count_allocs(|| black_box(Box::new([7u8; 64])));
    drop(boxed);
    assert!(
        allocs_box >= 1,
        "CountingAllocator must observe heap allocations (Box), got {allocs_box}"
    );

    let (rewritten, allocs_rewrite) = count_allocs(|| {
        rewrite_capacity_shed_ws_frame(
            r#"{"type":"error","error":{"code":"server_is_overloaded","retry_after":12}}"#,
        )
    });
    assert!(rewritten.is_some());
    assert!(
        allocs_rewrite >= 1,
        "Capacity-shed JSON rewrite path must report positive allocations, got {allocs_rewrite}"
    );
}

#[test]
fn test_hotpath_zero_alloc_rewrite_sse_and_ws_across_1000_delta_frames() {
    let (ws_frames, sse_events) = build_realistic_delta_corpus(1_000);

    // 1. rewrite_capacity_shed_sse_event: 1,000 realistic delta frames -> 0 hits, 0 heap allocations
    let (sse_hits, sse_allocs) = count_allocs(|| {
        let mut hits = 0usize;
        for ev in &sse_events {
            if black_box(rewrite_capacity_shed_sse_event(black_box(ev))).is_some() {
                hits += 1;
            }
        }
        hits
    });
    assert_eq!(sse_hits, 0);
    assert_eq!(
        sse_allocs, 0,
        "rewrite_capacity_shed_sse_event must make 0 heap allocations across 1,000 delta frames, got {sse_allocs}"
    );

    // 2. rewrite_capacity_shed_ws_frame: 1,000 realistic delta frames -> 0 hits, 0 heap allocations
    let (ws_hits, ws_allocs) = count_allocs(|| {
        let mut hits = 0usize;
        for frame in &ws_frames {
            if black_box(rewrite_capacity_shed_ws_frame(black_box(frame))).is_some() {
                hits += 1;
            }
        }
        hits
    });
    assert_eq!(ws_hits, 0);
    assert_eq!(
        ws_allocs, 0,
        "rewrite_capacity_shed_ws_frame must make 0 heap allocations across 1,000 delta frames, got {ws_allocs}"
    );
}

#[test]
fn test_hotpath_zero_alloc_sse_frame_inspector_feed_1000_deltas() {
    let (_ws_frames, sse_events) = build_realistic_delta_corpus(1_000);

    // Build pre-batched chunks (each bundling 10 SSE events) so we measure steady-state chunk feeding.
    let mut batched_chunks: Vec<Vec<u8>> = Vec::with_capacity(100);
    for group in sse_events.chunks(10) {
        let mut chunk = Vec::new();
        for ev in group {
            chunk.extend_from_slice(ev);
        }
        batched_chunks.push(chunk);
    }

    let mut inspector = SseFrameInspector::new();
    // Warm up the 3 distinct delta event type strings in `seen_event_types` (recorded once per stream).
    for warmup in &sse_events[..3] {
        inspector.feed(warmup);
    }
    assert!(inspector.saw_semantic_output);
    assert_eq!(inspector.telemetry.seen_event_types.len(), 3);
    let staged_before = inspector.telemetry.staged_event_count;
    let bytes_before = inspector.telemetry.streamed_output_bytes;

    let ((), feed_allocs) = count_allocs(|| {
        for chunk in &batched_chunks {
            inspector.feed(black_box(chunk));
        }
    });

    assert_eq!(
        feed_allocs, 0,
        "SseFrameInspector::feed must make 0 heap allocations across 1,000 normal delta frames, got {feed_allocs}"
    );
    assert_eq!(
        inspector.telemetry.staged_event_count,
        staged_before + 1_000
    );
    assert!(inspector.telemetry.streamed_output_bytes > bytes_before);
}

#[test]
fn test_sse_capacity_shed_rewriter_coalesces_50_consecutive_deltas_into_single_slice() {
    let (_ws_frames, sse_events) = build_realistic_delta_corpus(50);

    let mut single_chunk = Vec::new();
    for ev in &sse_events {
        single_chunk.extend_from_slice(ev);
    }

    let mut rewriter = SseCapacityShedRewriter::new();
    let (out, allocs) = count_allocs(|| rewriter.push(black_box(&single_chunk)));

    assert_eq!(
        out.len(),
        1,
        "50 consecutive unrewritten deltas in one chunk must coalesce into 1 Bytes slice, got {}",
        out.len()
    );
    assert_eq!(out[0].as_ref(), single_chunk.as_slice());
    assert!(rewriter.is_at_boundary());
    assert!(rewriter.is_downstream_at_boundary());
    // Coalesced passthrough should perform O(1) allocations (Vec + single Bytes copy), never O(50).
    assert!(
        allocs <= 4,
        "coalesced 50-delta push must stay O(1) allocations (<= 4), got {allocs}"
    );

    // Verify 25 deltas + 1 capacity-shed error + 25 deltas emits exactly 3 slices (no N-fold splitting).
    let mut mixed_chunk = Vec::new();
    for ev in &sse_events[..25] {
        mixed_chunk.extend_from_slice(ev);
    }
    mixed_chunk.extend_from_slice(
        b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"retry_after\":30}}\n\n",
    );
    for ev in &sse_events[25..50] {
        mixed_chunk.extend_from_slice(ev);
    }

    let mixed_out = rewriter.push(&mixed_chunk);
    assert_eq!(mixed_out.len(), 3);
    let mid_err = std::str::from_utf8(&mixed_out[1]).unwrap();
    assert!(mid_err.contains("\"server_error\""));
    assert!(!mid_err.contains("server_is_overloaded"));
    assert!(!mid_err.contains("retry_after"));
    assert!(rewriter.is_at_boundary());
}
