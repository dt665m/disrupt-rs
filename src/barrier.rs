use crate::{parker::Sources, Sequence};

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

    /// The sequences this barrier reads, for barriers that [`Barrier::get_after`] can evaluate on
    /// any thread while an internal lock is held: it must not panic, block or take a lock.
    ///
    /// Only barriers of this crate can and do make that promise. For others (`None`) the blocking
    /// wait strategies call [`Barrier::get_after`] on the waiting thread only.
    #[doc(hidden)]
    fn sources(&self) -> Option<Sources> {
        None
    }
}
