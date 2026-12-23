//! Thread-local reuse of decode arenas and parser scratch buffers.
//!
//! Arena buffers are moved out before parsing; scratch buffers are borrowed only
//! during parsing, never while invoking a caller's `Deserialize` implementation.

use std::cell::RefCell;
use std::mem::{size_of, take};

use super::parser::ParserLists;
use crate::arena::{ArenaParts, ArenaView, Node, Pair};
use smol_str::SmolStr;

/// Estimated buffer capacity below which reuse does not trigger trimming.
const SMALL_BYTES: usize = 1024 * 1024;
/// Oversized buffers are dropped after this many consecutive underused returns
/// while their estimated capacity exceeds `SMALL_BYTES`.
const MAX_SMALL_USES: u32 = 64;

/// What a thread keeps for its next document.
#[derive(Default)]
struct Kept {
    parts: ArenaParts,
    lists: ParserLists,
    small_uses: u32,
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

/// Takes cleared arena buffers, leaving an empty slot for nested decodes.
pub fn take_arena(input: &str) -> ArenaView<'_> {
    // The TLS slot is either freshly defaulted or cleared on return.
    let parts = KEPT.with_borrow_mut(|kept| take(&mut kept.parts));
    ArenaView::from_empty_parts(input, parts)
}

/// Lends the parser its lists, which may still hold entries of an earlier document.
/// The callback must reset them and must not reenter this thread-local pool while
/// its mutable borrow is active.
pub fn with_lists<T>(parse: impl FnOnce(&mut ParserLists) -> T) -> T {
    KEPT.with_borrow_mut(|kept| parse(&mut kept.lists))
}

/// Clears document entries before caching capacity, or drops oversized buffers.
/// Callers return parts on ordinary success and error, but not during unwinding.
pub fn put_arena_parts(mut parts: ArenaParts) {
    KEPT.with_borrow_mut(|kept| {
        // A caller's `Deserialize` that panics loses the arena but not the lists, so count both.
        let room = kept.lists.room()
            + parts.nodes.capacity() * size_of::<Node>()
            + parts.children.capacity() * size_of::<usize>()
            + parts.pairs.capacity() * size_of::<Pair>()
            + parts.keys.capacity() * size_of::<SmolStr>();
        if room > SMALL_BYTES && kept.is_too_large(&parts, room) {
            *kept = Kept::default();
            return;
        }
        parts.clear();
        kept.parts = parts;
    });
}

impl Kept {
    /// Tracks low utilization of retained capacity rather than imposing an input-size
    /// limit. Accounting estimates selected vector storage, not total heap usage.
    #[cold]
    fn is_too_large(&mut self, parts: &ArenaParts, room: usize) -> bool {
        // Nulls and empty strings share one node, so nodes alone do not show the size.
        let used = parts.nodes.len() * size_of::<Node>()
            + parts.children.len() * size_of::<usize>()
            + parts.pairs.len() * size_of::<Pair>()
            + parts.keys.len() * size_of::<SmolStr>();
        self.small_uses = if used < room / 8 {
            self.small_uses + 1
        } else {
            0
        };
        self.small_uses == MAX_SMALL_USES
    }
}
