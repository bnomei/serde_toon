use std::cell::{Cell, RefCell};

use super::parser::ParserLists;
use crate::arena::{ArenaParts, ArenaView};

/// Up to this many nodes, about 1 MB, a thread keeps its arena for good.
const SMALL_ARENA_NODES: usize = 8 * 1024;
/// A larger arena is freed after this many documents in a row left most of it unused.
const MAX_SMALL_USES: u32 = 64;

#[derive(Default)]
struct ArenaPool {
    parts: ArenaParts,
}

impl ArenaPool {
    fn take(&mut self) -> ArenaParts {
        std::mem::take(&mut self.parts)
    }

    fn put(&mut self, parts: ArenaParts) {
        self.parts = parts;
    }
}

thread_local! {
    static ARENA_POOL: RefCell<ArenaPool> = RefCell::new(ArenaPool::default());
    /// What the parser needs besides the arena, freed together with it.
    pub static PARSER_LISTS: Cell<ParserLists> = Cell::new(ParserLists::default());
    static SMALL_USES: Cell<u32> = const { Cell::new(0) };
}

pub fn take_arena(input: &str) -> ArenaView<'_> {
    // The TLS slot is either freshly defaulted or cleared on return.
    let parts = ARENA_POOL.with(|pool| pool.borrow_mut().take());
    ArenaView::from_empty_parts(input, parts)
}

pub fn put_arena_parts(mut parts: ArenaParts) {
    if parts.nodes.capacity() > SMALL_ARENA_NODES && is_too_large(&parts) {
        PARSER_LISTS.take();
        return;
    }
    parts.clear();
    ARENA_POOL.with(|pool| pool.borrow_mut().put(parts));
}

/// Reusing a large arena saves the next large document up to a third of its time in page
/// faults, but one such document must not hold its memory for the rest of the thread's life.
#[cold]
fn is_too_large(parts: &ArenaParts) -> bool {
    // The other lists grow with the nodes.
    let mostly_unused = parts.nodes.len() < parts.nodes.capacity() / 8;
    let uses = if mostly_unused {
        SMALL_USES.get() + 1
    } else {
        0
    };
    let too_large = uses == MAX_SMALL_USES;
    SMALL_USES.set(if too_large { 0 } else { uses });
    too_large
}
