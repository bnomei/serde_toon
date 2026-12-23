//! A short document must not make the decoder ask for far more memory than it needs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use serde_json::Value;
use serde_toon::DecodeOptions;

struct Counting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(bytes: isize) {
    let live = LIVE.get() + bytes;
    LIVE.set(live);
    PEAK.set(PEAK.get().max(live));
}

// SAFETY: every call goes to `System`, and the counters do not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most bytes that this thread held during `run`, beyond those it held before.
fn peak<T>(run: impl FnOnce() -> T) -> isize {
    let before = LIVE.get();
    PEAK.set(before);
    drop(run());
    PEAK.get() - before
}

#[test]
fn declared_lengths_reserve_nothing_in_non_strict_mode() {
    for fields in ["", "{x}"] {
        let input: String = (0..2_000).map(|i| format!("k{i}[64]{fields}:\n")).collect();
        let options = DecodeOptions::new().with_strict(false);
        let peak = peak(|| {
            serde_toon::from_reader_streaming_with_options::<Value, _>(input.as_bytes(), &options)
                .unwrap()
        });
        assert!(peak < 1_000_000, "{peak} bytes for {} bytes", input.len());
    }
}

#[test]
fn nested_fields_are_not_counted_at_every_level() {
    let names: Vec<String> = (0..5_000).map(|i| format!("k{i}")).collect();
    let input = format!(
        "a[0]{}{{{}}}{}:\nb: 1",
        "{f".repeat(200),
        names.join(","),
        "}".repeat(200)
    );
    let buffered = peak(|| serde_toon::from_str::<Value>(&input).unwrap());
    let streamed =
        peak(|| serde_toon::from_reader_streaming::<Value, _>(input.as_bytes()).unwrap());
    for peak in [buffered, streamed] {
        assert!(peak < 4_000_000, "{peak} bytes for {} bytes", input.len());
    }
}
