use std::cell::RefCell;
use std::mem::{size_of, take};

use super::parser::ParserLists;
use crate::arena::{ArenaParts, ArenaView, Node, Pair};
use smol_str::SmolStr;

/// Up to this many bytes, a thread keeps its lists for good.
const SMALL_BYTES: usize = 1024 * 1024;
/// Larger lists are freed after this many documents in a row left most of them unused.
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

pub fn take_arena(input: &str) -> ArenaView<'_> {
    // The TLS slot is either freshly defaulted or cleared on return.
    let parts = KEPT.with_borrow_mut(|kept| take(&mut kept.parts));
    ArenaView::from_empty_parts(input, parts)
}

/// Lends the parser its lists, which may still hold entries of an earlier document.
pub fn with_lists<T>(parse: impl FnOnce(&mut ParserLists) -> T) -> T {
    KEPT.with_borrow_mut(|kept| parse(&mut kept.lists))
}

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
    /// Reusing a large arena saves the next large document up to a third of its time in page
    /// faults, but one such document must not hold its memory for the rest of the thread's life.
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
