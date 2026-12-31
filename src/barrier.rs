use crate::Sequence;

pub(crate) const NONE: Sequence = -1;

/// A source of contiguous event or consumer progress.
pub trait Barrier: Send + Sync {
    /// Returns the highest contiguous sequence available starting at `requested`,
    /// or a lower value if that sequence is unavailable.
    /// Waiters must pass the next sequence due to their consumer. A multi-producer
    /// ring marks the start of each batch and any suffix left by a limited read.
    /// An arbitrary position inside a batch may have no marker.
    ///
    /// All barriers installed by the builders acquire the observed progress.
    /// Callers of an external barrier using relaxed loads must issue an
    /// [acquire fence](std::sync::atomic::fence) before accessing the events.
    fn get_after(&self, requested: Sequence) -> Sequence;

    /// As [`get_after`](Self::get_after), capped at the inclusive `limit`.
    /// When consuming a prefix, use this method so a multi-producer ring can
    /// mark where the next read should resume.
    #[inline]
    fn get_after_up_to(&self, requested: Sequence, limit: Sequence) -> Sequence {
        self.get_after(requested).min(limit)
    }
}
