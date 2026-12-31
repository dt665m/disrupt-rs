use crossbeam_utils::CachePadded;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::{Sequence, barrier::NONE};

pub(crate) struct Cursor(CachePadded<AtomicI64>);

impl Cursor {
    pub(crate) fn new() -> Self {
        Self(CachePadded::new(AtomicI64::new(NONE)))
    }

    #[inline]
    pub(crate) fn store(&self, sequence: Sequence) {
        self.0.store(sequence, Ordering::Release);
    }

    #[inline]
    pub(crate) fn load(&self) -> Sequence {
        self.0.load(Ordering::Acquire)
    }
}
