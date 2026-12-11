use std::cell::RefCell;

use crate::arena::{ArenaParts, ArenaView};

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
}

pub fn take_arena(input: &str) -> ArenaView<'_> {
    // The TLS slot is either freshly defaulted or cleared on return.
    let parts = ARENA_POOL.with(|pool| pool.borrow_mut().take());
    ArenaView::from_empty_parts(input, parts)
}

pub fn put_arena_parts(mut parts: ArenaParts) {
    parts.clear();
    ARENA_POOL.with(|pool| pool.borrow_mut().put(parts));
}
