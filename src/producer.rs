use crate::{
    Sequence,
    barrier::Barrier,
    consumer::Consumers,
    ringbuffer::{RingBuffer, Slots},
    wait_strategies::WaitStrategy,
};
use std::sync::{Arc, atomic::Ordering};
use thiserror::Error;

/// Publication failed because all slots are still in use.
#[derive(Debug, Error, PartialEq)]
#[error("Ring Buffer is full.")]
pub struct RingBufferFull;

/// The number of additional slots needed for a batch publication.
#[derive(Debug, Error, PartialEq)]
#[error("Missing free slots in Ring Buffer: {0}")]
pub struct MissingFreeSlots(pub u64);

/// Exclusive access to the slots of one batch, in sequence order.
pub struct MutBatchIter<'a, E> {
    slots: Slots<'a, E>,
    current: Sequence,
    end: Sequence,
}

impl<'a, E> MutBatchIter<'a, E> {
    // The caller holds an exclusive reservation for the next n slots.
    fn new(ring: &'a RingBuffer<E>, first: Sequence, n: usize) -> Self {
        Self {
            slots: ring.slots(),
            current: first,
            end: first + n as Sequence,
        }
    }
}

impl<'a, E> Iterator for MutBatchIter<'a, E> {
    type Item = &'a mut E;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.current == self.end {
            return None;
        }
        let sequence = self.current;
        self.current += 1;
        // SAFETY: The reservation spans at most one ring. Each slot is
        // exclusively owned for the callback's lifetime and yielded once.
        Some(unsafe { &mut *self.slots.get(sequence) })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = (self.end - self.current) as usize;
        (remaining, Some(remaining))
    }
}

impl<E> ExactSizeIterator for MutBatchIter<'_, E> {}
impl<E> std::iter::FusedIterator for MutBatchIter<'_, E> {}

/// Publishes events by updating preallocated slots in place.
///
/// The `try_` methods return immediately on backpressure without running the
/// callback. The other methods spin until the slowest consumer frees enough
/// slots. A batch publishes **all** reserved slots, even if the callback stops
/// iterating early. A zero-sized batch calls the callback with an empty iterator
/// and does not claim anything. With multiple producers, its return value is
/// the last reservation within the current reuse limit. It can include an
/// update in progress and excludes tickets waiting beyond that limit.
///
/// A ring supports at most `i64::MAX` events. Publishing past that limit panics.
/// A panicking update leaves its reservation unpublished. A single producer
/// can retry, but must overwrite any partial changes left in the slots. With
/// multiple producers, consumers can drain only up to the first failed claim.
/// A managed consumer failure or [`EventPoller::abort`](crate::EventPoller::abort)
/// aborts the ring. Discard the handles after an abort. Nonempty publishes
/// panic once they observe it, including calls already waiting for space.
///
/// ```
/// use disrupt_rs::{build_single_producer, BusySpin, MissingFreeSlots, Producer};
///
/// let (mut poller, builder) = build_single_producer(4, || 0, BusySpin).event_poller();
/// let mut producer = builder.build();
/// assert_eq!(producer.try_publish(|e| *e = 10), Ok(0));
/// assert_eq!(producer.try_batch_publish(4, |_| {}), Err(MissingFreeSlots(1)));
/// producer.batch_publish(2, |slots| {
///     for (slot, value) in slots.zip([20, 30]) {
///         *slot = value;
///     }
/// });
/// let mut batch = poller.poll().unwrap();
/// assert!(batch.iter().map(|(_, e)| *e).eq([10, 20, 30]));
/// ```
pub trait Producer<E> {
    /// Publish one event and return its sequence, or [`RingBufferFull`].
    fn try_publish<F>(&mut self, update: F) -> Result<Sequence, RingBufferFull>
    where
        F: FnOnce(&mut E);

    /// Publish `n` events and return the last claimed sequence, or report
    /// [`MissingFreeSlots`] from the observed cursors. Concurrent claims and
    /// reads can change the shortfall. A batch larger than the ring always fails.
    /// A zero-length batch returns the current sequence as described above.
    fn try_batch_publish<F>(&mut self, n: usize, update: F) -> Result<Sequence, MissingFreeSlots>
    where
        F: for<'a> FnOnce(MutBatchIter<'a, E>);

    /// Wait for a free slot and publish one event.
    fn publish<F>(&mut self, update: F)
    where
        F: FnOnce(&mut E);

    /// Wait for `n` free slots and publish them as a batch.
    /// Mutable references to slots cannot outlive the update callback.
    ///
    /// ```compile_fail
    /// fn retain(producer: &mut impl disrupt_rs::Producer<u64>) {
    ///     let mut saved = None;
    ///     producer.batch_publish(1, |mut slots| saved = slots.next());
    ///     *saved.unwrap() = 9;
    /// }
    /// ```
    ///
    /// # Panics
    /// Panics if `n` exceeds the ring capacity and can never fit.
    fn batch_publish<F>(&mut self, n: usize, update: F)
    where
        F: for<'a> FnOnce(MutBatchIter<'a, E>);
}

pub(crate) trait ProducerBarrier: Barrier {
    fn current(&self) -> Sequence;
}

/// Owned directly by the single producer and shared via Arc by multiple
/// producers. Drop runs exactly once, after the last handle has finished.
pub(crate) struct ProducerState<E, C, W: WaitStrategy, P: ProducerBarrier> {
    pub(crate) ring: Arc<RingBuffer<E>>,
    pub(crate) barrier: Arc<P>,
    pub(crate) consumers: Consumers<W::Notifier>,
    pub(crate) consumer_barrier: C,
}

impl<E, C, W: WaitStrategy, P: ProducerBarrier> Drop for ProducerState<E, C, W, P> {
    fn drop(&mut self) {
        self.consumers.finish(self.barrier.current() + 1);
    }
}

impl<E, C: Barrier, W: WaitStrategy, P: ProducerBarrier> ProducerState<E, C, W, P> {
    #[inline]
    fn assert_running(&self) {
        assert!(
            self.consumers.shutdown.load(Ordering::Relaxed) == crate::barrier::NONE,
            "disruptor aborted"
        );
    }

    /// Reuse the cached wrap limit until the next claim would cross it.
    #[inline]
    fn check_capacity(
        &self,
        current: Sequence,
        n: usize,
        clear: &mut Sequence,
    ) -> Result<Sequence, MissingFreeSlots> {
        if n == 0 {
            return Ok(current);
        }
        self.assert_running();
        // Another publisher can move current past this handle's cached limit.
        // Compare before narrowing n, which can be larger than i64::MAX.
        if n as u64 > (*clear - current).max(0) as u64 {
            let read = self.consumer_barrier.get_after(current);
            let capacity = self.ring.capacity() as Sequence;
            // A competing producer may have advanced since we read current.
            let free = (capacity - (current - read).clamp(0, capacity)) as usize;
            if n > free {
                return Err(MissingFreeSlots((n - free) as u64));
            }
            // The shutdown marker is one past the final publication.
            assert!(
                n as Sequence <= Sequence::MAX - 1 - current,
                "ring sequence exhausted"
            );
            *clear = read.saturating_add(capacity).min(Sequence::MAX - 1);
        }
        Ok(current + n as Sequence)
    }
}

// Both handles expose the same callback API. Their claim and commit protocols
// differ, so keep those local to each producer and share only the public adapter.
macro_rules! impl_producer {
    ($handle:ident) => {
        impl<E, C: Barrier, W: WaitStrategy> Producer<E> for $handle<E, C, W> {
            #[inline]
            fn try_publish<F: FnOnce(&mut E)>(
                &mut self,
                update: F,
            ) -> Result<Sequence, RingBufferFull> {
                self.publish_with(1, false, |mut slots| update(slots.next().unwrap()))
                    .map_err(|_| RingBufferFull)
            }

            #[inline]
            fn publish<F: FnOnce(&mut E)>(&mut self, update: F) {
                self.publish_with(1, true, |mut slots| update(slots.next().unwrap()))
                    .unwrap();
            }

            #[inline]
            fn try_batch_publish<F>(
                &mut self,
                n: usize,
                update: F,
            ) -> Result<Sequence, MissingFreeSlots>
            where
                F: for<'a> FnOnce(MutBatchIter<'a, E>),
            {
                self.publish_with(n, false, update)
            }

            #[inline]
            fn batch_publish<F>(&mut self, n: usize, update: F)
            where
                F: for<'a> FnOnce(MutBatchIter<'a, E>),
            {
                assert!(
                    n <= self.state.ring.capacity(),
                    "batch_publish(n) requires n <= ring buffer capacity"
                );
                self.publish_with(n, true, update).unwrap();
            }
        }
    };
}

pub mod multi;
pub mod single;
