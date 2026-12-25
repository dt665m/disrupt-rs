use crate::Sequence;

/// Indicates no sequence number has been claimed (yet).
pub const NONE: Sequence = -1;

#[doc(hidden)]
pub trait Barrier: Send + Sync {
    /// Gets the sequence number of the barrier with relaxed memory ordering.
    /// `prev` must be the last sequence returned from this barrier.
    ///
    /// Note, to establish proper happens-before relationships (and thus proper synchronization),
    /// the caller must issue a [`std::sync::atomic::fence`] with [`Ordering::Acquire`].
    fn get_after(&self, prev: Sequence) -> Sequence;

    /// Like [`Barrier::get_after`] (including memory ordering), for callers that have no use for
    /// anything beyond `max`. Barriers that have to search for their sequence number can stop the
    /// search once `max` is reached.
    ///
    /// The result is not clamped: it can be larger than `max`, but it's never larger than what
    /// `get_after` would return, and only smaller if it's at least `max`.
    #[inline]
    fn get_after_up_to(&self, prev: Sequence, _max: Sequence) -> Sequence {
        self.get_after(prev)
    }
}
