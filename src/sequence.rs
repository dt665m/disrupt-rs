use crate::{Sequence, barrier::NONE, wait_strategies::WakeupNotifier};
use crossbeam_utils::CachePadded;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

pub(crate) type DependentSequence = Arc<CachePadded<AtomicI64>>;

/// A shared sequence that gates a downstream stage, starting at `-1`.
///
/// Create gates with `new_gates` and pass them to `and_then_with_dependents`
/// on the same builder. Advancing a gate also wakes blocking consumers.
/// Clones refer to the same sequence.
#[derive(Clone)]
pub struct GatedSequence<N> {
    pub(crate) inner: DependentSequence,
    notifier: N,
}

impl<N> GatedSequence<N> {
    pub(crate) fn new(notifier: N) -> Self {
        Self {
            inner: Arc::new(CachePadded::new(AtomicI64::new(NONE))),
            notifier,
        }
    }

    /// Load the gate with acquire ordering.
    pub fn get(&self) -> Sequence {
        self.inner.load(Ordering::Acquire)
    }
}

impl<N: WakeupNotifier> GatedSequence<N> {
    /// Store a sequence with release ordering and wake blocked consumers.
    pub fn set(&self, value: Sequence) {
        self.inner.store(value, Ordering::Release);
        self.notifier.wake();
    }

    /// Replace `current` with `new`, waking consumers only on success.
    /// Returns the previous value on success or the observed value on failure.
    pub fn compare_and_set(&self, current: Sequence, new: Sequence) -> Result<Sequence, Sequence> {
        let previous =
            self.inner
                .compare_exchange(current, new, Ordering::AcqRel, Ordering::Acquire)?;
        self.notifier.wake();
        Ok(previous)
    }
}
