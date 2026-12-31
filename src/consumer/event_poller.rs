use super::{ABORTED, Shutdown, stopped, wait_for_published};
use crate::{
    Sequence,
    barrier::Barrier,
    cursor::Cursor,
    ringbuffer::{RingBuffer, Slots},
    wait_strategies::{NoopWakeupNotifier, WaitOutcome, Waiter, WakeupNotifier},
};
use std::sync::{Arc, atomic::Ordering};
use thiserror::Error;

/// Read published events on a caller-managed thread.
///
/// Each successful poll borrows the poller until its [guard](EventGuard) drops.
/// Dropping the guard acknowledges the entire range, including unread events.
/// Use [`poll_take`](Self::poll_take) to limit that range.
/// If a fatal error prevents downstream consumers from draining, call
/// [`abort`](Self::abort) before leaving the polling loop.
///
/// ```
/// use disrupt_rs::{build_single_producer, BusySpin, Polling, Producer};
///
/// let (mut poller, builder) = build_single_producer(8, || 0, BusySpin).event_poller();
/// let mut producer = builder.build();
/// producer.publish(|e| *e = 42);
/// drop(producer);
///
/// let mut events = poller.poll().unwrap();
/// assert_eq!(events.next(), Some((0, &42)));
/// drop(events);
/// assert_eq!(poller.poll().err(), Some(Polling::Shutdown));
/// ```
pub struct EventPoller<E, B, N: WakeupNotifier = NoopWakeupNotifier> {
    pub(crate) ring_buffer: Arc<RingBuffer<E>>,
    pub(crate) dependent_barrier: Arc<B>,
    pub(crate) shutdown_at_sequence: Arc<Shutdown>,
    pub(crate) cursor: Arc<Cursor>,
    pub(crate) notifier: N,
}

/// Result of a poll that returned no guard.
#[derive(Debug, Error, PartialEq)]
pub enum Polling {
    /// No events are available yet.
    #[error("No available events.")]
    NoEvents,
    /// This poller reached its stop sequence or processing was aborted.
    #[error("Disruptor is shut down.")]
    Shutdown,
}

/// A batch of published events. Iterate over `&mut guard` or call
/// [`iter`](Self::iter) for iterator adapters. Dropping the guard releases
/// the full batch, including unread events, and wakes downstream consumers.
///
/// References borrow the guard for as long as they are used, so the guard
/// cannot be replaced to release the original slots early.
///
/// ```compile_fail
/// fn read<B>(mut guard: disrupt_rs::EventGuard<'_, u64, B>) {
///     let (_, event) = guard.iter().next().unwrap();
///     drop(guard);
///     println!("{event}");
/// }
/// ```
///
/// ```compile_fail
/// use disrupt_rs::EventGuard;
///
/// fn replace<'p, B>(mut a: EventGuard<'p, u64, B>, mut b: EventGuard<'p, u64, B>) {
///     let mut reader = &mut a;
///     let (_, value) = reader.next().unwrap();
///     std::mem::swap(reader, &mut b);
///     drop(b);
///     println!("{value}");
/// }
/// ```
pub struct EventGuard<'p, E, B, N: WakeupNotifier = NoopWakeupNotifier> {
    parent: &'p mut EventPoller<E, B, N>,
    sequence: Sequence,
    available: Sequence,
}

impl<E, B, N: WakeupNotifier> EventGuard<'_, E, B, N> {
    /// Iterate over the remaining events, advancing this guard as they are read.
    #[inline]
    pub fn iter(&mut self) -> EventIter<'_, E> {
        EventIter {
            slots: self.parent.ring_buffer.slots(),
            sequence: &mut self.sequence,
            available: self.available,
        }
    }

    /// Read one event. Use [`iter`](Self::iter) to hold several events at once.
    #[inline]
    #[allow(
        clippy::should_implement_trait,
        reason = "Each event borrows the guard for this call."
    )]
    pub fn next(&mut self) -> Option<(Sequence, &E)> {
        self.iter().next()
    }

    /// Number of events remaining in this batch.
    pub fn len(&self) -> usize {
        (self.available + 1 - self.sequence) as usize
    }

    /// Whether the batch has been exhausted.
    pub fn is_empty(&self) -> bool {
        self.sequence > self.available
    }
}

/// The unread part of a borrowed [`EventGuard`].
pub struct EventIter<'g, E> {
    slots: Slots<'g, E>,
    sequence: &'g mut Sequence,
    available: Sequence,
}

// Iterator::next borrows its receiver only for the call. Implementing Iterator
// on &mut EventGuard would let a caller swap out the guard through that same
// reference and drop it while still using an event.
impl<'g, E, B, N: WakeupNotifier> IntoIterator for &'g mut EventGuard<'_, E, B, N> {
    type Item = (Sequence, &'g E);
    type IntoIter = EventIter<'g, E>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'g, E> Iterator for EventIter<'g, E> {
    type Item = (Sequence, &'g E);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let sequence = *self.sequence;
        if sequence > self.available {
            return None;
        }
        *self.sequence += 1;
        // SAFETY: The acquired window stays borrowed until all returned
        // references expire. Only the guard can release its cursor.
        Some((sequence, unsafe { &*self.slots.get(sequence) }))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = (self.available + 1 - *self.sequence) as usize;
        (len, Some(len))
    }
}

impl<E> ExactSizeIterator for EventIter<'_, E> {}
impl<E> std::iter::FusedIterator for EventIter<'_, E> {}

impl<E, B, N: WakeupNotifier> Drop for EventGuard<'_, E, B, N> {
    fn drop(&mut self) {
        self.parent.cursor.store(self.available);
        super::wake_on_drop(&self.parent.notifier);
    }
}

impl<E, B: Barrier, N: WakeupNotifier> EventPoller<E, B, N> {
    /// Abort the entire ring and wake its waiters without waiting for a drain.
    ///
    /// Use this when a poller can no longer make progress, even if the last
    /// producer is already waiting for consumers to finish. Repeated calls
    /// are harmless. Dropping a poller alone does not abort the ring.
    ///
    /// Abort does not advance any cursor or gate. Consumers may finish work
    /// already in progress. Pollers return [`Polling::Shutdown`] when they
    /// observe the abort.
    ///
    /// **Producers already waiting for space panic when they observe the abort.**
    /// Further nonempty publishes also panic, including `try_` calls. Signal
    /// the application to stop submitting work before aborting the ring.
    ///
    /// For a write-ahead log, gate downstream handlers on the last committed
    /// sequence. On failure, drop the [`EventGuard`], leave the gate in place,
    /// call `abort` and return the original error. The gate is essential because
    /// dropping the guard releases the batch even when the write failed.
    pub fn abort(&self) {
        // ABORTED takes precedence over both a normal drain and a failed claim.
        self.shutdown_at_sequence.store(ABORTED, Ordering::Relaxed);
        self.notifier.wake();
    }

    /// Poll all available events without blocking.
    ///
    /// Returns [`Polling::NoEvents`] while waiting for publication or an upstream
    /// dependency, and [`Polling::Shutdown`] after draining a closed ring or
    /// when processing has been aborted.
    pub fn poll(&mut self) -> Result<EventGuard<'_, E, B, N>, Polling> {
        self.poll_take(u64::MAX)
    }

    /// Poll at most `limit` events. If events are available, a zero limit
    /// yields an empty guard without consuming any of them.
    pub fn poll_take(&mut self, limit: u64) -> Result<EventGuard<'_, E, B, N>, Polling> {
        let cursor = self.cursor.load();
        let sequence = cursor + 1;
        if stopped(&self.shutdown_at_sequence, sequence) {
            return Err(Polling::Shutdown);
        }
        // Even a zero limit distinguishes an empty window from no publication.
        let end = cursor.saturating_add_unsigned(limit);
        let available = self
            .dependent_barrier
            .get_after_up_to(sequence, end.max(sequence));
        if available < sequence {
            return Err(Polling::NoEvents);
        }
        Ok(EventGuard {
            parent: self,
            sequence,
            available: available.min(end),
        })
    }

    /// Wait for events using a [`Waiter`]. A timeout returns [`Polling::NoEvents`].
    ///
    /// With a blocking strategy, create the waiter from the same strategy
    /// instance used to build the ring so it receives that ring's notifications.
    ///
    /// ```
    /// use disrupt_rs::{build_single_producer, BlockingWaitStrategy, Polling, Producer};
    /// use disrupt_rs::wait_strategies::WaitStrategy;
    ///
    /// let strategy = BlockingWaitStrategy::default();
    /// let mut waiter = strategy.new_waiter();
    /// let (mut poller, builder) = build_single_producer(8, || 0, strategy).event_poller();
    /// let mut producer = builder.build();
    /// producer.publish(|e| *e = 42);
    /// drop(producer);
    /// assert_eq!(poller.poll_wait(&mut waiter).unwrap().next(), Some((0, &42)));
    /// assert_eq!(poller.poll_wait(&mut waiter).err(), Some(Polling::Shutdown));
    /// ```
    pub fn poll_wait(
        &mut self,
        waiter: &mut impl Waiter,
    ) -> Result<EventGuard<'_, E, B, N>, Polling> {
        let sequence = self.cursor.load() + 1;
        let available = match wait_for_published(
            waiter,
            sequence,
            &*self.dependent_barrier,
            &self.shutdown_at_sequence,
        ) {
            WaitOutcome::Available { upper } => upper,
            WaitOutcome::Shutdown => return Err(Polling::Shutdown),
            WaitOutcome::Timeout => return Err(Polling::NoEvents),
        };
        Ok(EventGuard {
            parent: self,
            sequence,
            available,
        })
    }
}
