use std::{
    sync::Arc,
    thread::{self, JoinHandle},
};

use crate::{
    affinity::set_affinity_if_defined,
    barrier::Barrier,
    builder::Shared,
    cursor::Cursor,
    event_handler::{EventHandler, EventHandlerWithState},
    sequence::DependentSequence,
    wait_strategies::{WaitOutcome, WaitStrategy, Waiter, WakeupNotifier},
    Sequence,
};

pub mod event_poller;

#[doc(hidden)]
pub struct Consumer {
    join_handle: Option<JoinHandle<()>>,
}

impl Consumer {
    pub(crate) fn new(join_handle: JoinHandle<()>) -> Self {
        Self {
            join_handle: Some(join_handle),
        }
    }

    pub(crate) fn join(&mut self) {
        if let Some(h) = self.join_handle.take() {
            h.join().expect("Consumer should not panic.")
        }
    }
}

/// Barrier tracking a single consumer.
pub struct SingleConsumerBarrier {
    cursor: Arc<Cursor>,
}

/// Barrier tracking the minimum sequence of a group of consumers.
pub struct MultiConsumerBarrier {
    cursors: Vec<Arc<Cursor>>,
}

/// Barrier that tracks minimum of a group of consumers plus optional external gating sequences.
pub struct MultiConsumerDependentsBarrier {
    cursors: Vec<Arc<Cursor>>,
    dependent_sequences: Vec<DependentSequence>,
}

#[inline]
fn min_cursor_sequence(cursors: &[Arc<Cursor>]) -> Sequence {
    let mut iter = cursors.iter();
    let Some(first) = iter.next() else {
        return i64::MAX;
    };

    let mut min_sequence = first.relaxed_value();
    for cursor in iter {
        min_sequence = min_sequence.min(cursor.relaxed_value());
    }
    min_sequence
}

impl SingleConsumerBarrier {
    pub(crate) fn new(cursor: Arc<Cursor>) -> Self {
        Self { cursor }
    }
}

impl Barrier for SingleConsumerBarrier {
    #[inline]
    fn get_after(&self, _lower_bound: Sequence) -> Sequence {
        self.cursor.relaxed_value()
    }
}

impl MultiConsumerBarrier {
    pub(crate) fn new(cursors: Vec<Arc<Cursor>>) -> Self {
        Self { cursors }
    }
}

impl Barrier for MultiConsumerBarrier {
    /// Gets the available `Sequence` of the slowest consumer.
    #[inline]
    fn get_after(&self, _lower_bound: Sequence) -> Sequence {
        min_cursor_sequence(&self.cursors)
    }
}

impl MultiConsumerDependentsBarrier {
    pub(crate) fn new(
        cursors: Vec<Arc<Cursor>>,
        dependent_sequences: Vec<DependentSequence>,
    ) -> Self {
        Self {
            cursors,
            dependent_sequences,
        }
    }
}

impl Barrier for MultiConsumerDependentsBarrier {
    #[inline]
    fn get_after(&self, _lower_bound: Sequence) -> Sequence {
        let mut min_sequence = min_cursor_sequence(&self.cursors);
        for seq in &self.dependent_sequences {
            let sequence = seq.get();
            min_sequence = min_sequence.min(sequence);
        }
        min_sequence
    }
}

/// Handles events until shutdown. At most `max_batch_size` events are handled between two progress
/// updates (cursor store and wakeup), and the last of them is always flagged as `end_of_batch`.
#[allow(clippy::too_many_arguments)]
fn run_processor_loop<E, B>(
    waiter: &mut impl Waiter,
    mut on_event: impl FnMut(&E, Sequence, bool),
    barrier: &B,
    shutdown_at_sequence: &crossbeam_utils::CachePadded<std::sync::atomic::AtomicI64>,
    ring_buffer: &crate::ringbuffer::RingBuffer<E>,
    consumer_cursor: &Cursor,
    notifier: &impl WakeupNotifier,
    max_batch_size: Sequence,
) where
    B: Barrier,
{
    debug_assert!(max_batch_size > 0);
    let mut sequence: Sequence = 0;
    loop {
        let next_sequence = sequence;
        let available = match waiter.wait_for(next_sequence, barrier, shutdown_at_sequence) {
            WaitOutcome::Available { upper } => upper,
            WaitOutcome::Shutdown => break,
            WaitOutcome::Timeout => continue,
        };
        debug_assert!(available >= next_sequence);
        // Split the range that is already known to be available instead of asking the barrier again
        // for each batch: a multi producer barrier would rescan the published backlog every time.
        while available >= sequence {
            let batch_end = available.min(sequence.saturating_add(max_batch_size - 1));
            while batch_end >= sequence {
                let end_of_batch = sequence == batch_end;
                // SAFETY: Now, we have (shared) read access to the event at `sequence`: it is at most
                // `available`, and our cursor isn't moved past it before it has been handled.
                let event_ptr = unsafe { ring_buffer.get(sequence).as_ptr() };
                let event = unsafe { &*event_ptr };
                on_event(event, sequence, end_of_batch);
                sequence += 1;
            }
            // Signal to producers or later consumers that we're done processing `batch_end`. The
            // store has `Release` ordering, so whoever sees it also sees the handler's effects,
            // including what it flushed on `end_of_batch`.
            consumer_cursor.store(batch_end);
            // Wake any blocking waiters that might be gated on this consumer's progress.
            notifier.wake();
        }
    }
}

pub(crate) fn start_processor<E, EP, W, B>(
    mut event_handler: EP,
    builder: &mut Shared<E, W>,
    barrier: Arc<B>,
    notifier: W::Notifier,
) -> (Arc<Cursor>, Consumer)
where
    E: 'static + Send + Sync,
    EP: 'static + EventHandler<E>,
    W: 'static + WaitStrategy,
    B: 'static + Barrier + Send + Sync,
{
    let consumer_cursor = Arc::new(Cursor::new(-1)); // Initially, the consumer has not read slot 0 yet.
    let wait_strategy = builder.wait_strategy.clone();
    let ring_buffer = Arc::clone(&builder.ring_buffer);
    let shutdown_at_sequence = Arc::clone(&builder.shutdown_at_sequence);
    let thread_name = builder.thread_context.name();
    let affinity = builder.thread_context.affinity();
    let max_batch_size = builder.thread_context.max_batch_size();
    let thread_builder = thread::Builder::new().name(thread_name.clone());
    let join_handle = {
        let consumer_cursor = Arc::clone(&consumer_cursor);
        thread_builder
            .spawn(move || {
                set_affinity_if_defined(affinity, thread_name.as_str());
                let mut waiter = wait_strategy.new_waiter();
                run_processor_loop(
                    &mut waiter,
                    |event, sequence, end_of_batch| {
                        event_handler.on_event(event, sequence, end_of_batch)
                    },
                    barrier.as_ref(),
                    shutdown_at_sequence.as_ref(),
                    ring_buffer.as_ref(),
                    consumer_cursor.as_ref(),
                    &notifier,
                    max_batch_size,
                );
            })
            .expect("Should spawn thread.")
    };

    let consumer = Consumer::new(join_handle);
    (consumer_cursor, consumer)
}

pub(crate) fn start_processor_with_state<E, EP, W, B, S, IS>(
    mut event_handler: EP,
    builder: &mut Shared<E, W>,
    barrier: Arc<B>,
    initialize_state: IS,
    notifier: W::Notifier,
) -> (Arc<Cursor>, Consumer)
where
    E: 'static + Send + Sync,
    IS: 'static + Send + FnOnce() -> S,
    EP: 'static + EventHandlerWithState<E, S>,
    W: 'static + WaitStrategy,
    B: 'static + Barrier + Send + Sync,
{
    let consumer_cursor = Arc::new(Cursor::new(-1)); // Initially, the consumer has not read slot 0 yet.
    let wait_strategy = builder.wait_strategy.clone();
    let ring_buffer = Arc::clone(&builder.ring_buffer);
    let shutdown_at_sequence = Arc::clone(&builder.shutdown_at_sequence);
    let thread_name = builder.thread_context.name();
    let affinity = builder.thread_context.affinity();
    let max_batch_size = builder.thread_context.max_batch_size();
    let thread_builder = thread::Builder::new().name(thread_name.clone());
    let join_handle = {
        let consumer_cursor = Arc::clone(&consumer_cursor);
        thread_builder
            .spawn(move || {
                set_affinity_if_defined(affinity, thread_name.as_str());
                let mut waiter = wait_strategy.new_waiter();
                let mut state = initialize_state();
                run_processor_loop(
                    &mut waiter,
                    |event, sequence, end_of_batch| {
                        event_handler.on_event(&mut state, event, sequence, end_of_batch)
                    },
                    barrier.as_ref(),
                    shutdown_at_sequence.as_ref(),
                    ring_buffer.as_ref(),
                    consumer_cursor.as_ref(),
                    &notifier,
                    max_batch_size,
                );
            })
            .expect("Should spawn thread.")
    };

    let consumer = Consumer::new(join_handle);
    (consumer_cursor, consumer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ringbuffer::RingBuffer, wait_strategies::BusySpin};
    use crossbeam_utils::CachePadded;
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicI64, AtomicUsize, Ordering},
            Mutex,
        },
    };

    /// Has everything up to and including `published` available and counts how often it's asked.
    struct CountingBarrier {
        published: Sequence,
        scans: AtomicUsize,
    }

    impl Barrier for CountingBarrier {
        fn get_after(&self, _lower_bound: Sequence) -> Sequence {
            self.scans.fetch_add(1, Ordering::Relaxed);
            self.published
        }
    }

    /// Records the consumer's cursor for each wakeup.
    struct RecordingNotifier {
        cursor: Arc<Cursor>,
        released: Mutex<Vec<Sequence>>,
    }

    impl WakeupNotifier for RecordingNotifier {
        fn wake(&self) {
            self.released
                .lock()
                .unwrap()
                .push(self.cursor.relaxed_value());
        }
    }

    /// Handles a backlog of `events` on this thread. Returns the released sequences (one for each
    /// wakeup) and the number of barrier scans.
    fn run_backlog(events: Sequence, max_batch_size: Sequence) -> (Vec<Sequence>, usize) {
        let ring_buffer = RingBuffer::new(1024, || 0_u8);
        let cursor = Arc::new(Cursor::new(-1));
        let barrier = CountingBarrier {
            published: events - 1,
            scans: AtomicUsize::new(0),
        };
        let notifier = RecordingNotifier {
            cursor: Arc::clone(&cursor),
            released: Mutex::new(vec![]),
        };
        let shutdown_at_sequence = CachePadded::new(AtomicI64::new(events));
        let next = Cell::new(0);
        let flushed = Cell::new(-1);

        run_processor_loop(
            &mut BusySpin.new_waiter(),
            |_event: &u8, sequence, end_of_batch| {
                assert_eq!(next.get(), sequence);
                next.set(sequence + 1);
                // Exactly the events up to the last `end_of_batch` are released, never more.
                assert_eq!(flushed.get(), cursor.relaxed_value());
                if end_of_batch {
                    flushed.set(sequence);
                }
            },
            &barrier,
            &shutdown_at_sequence,
            &ring_buffer,
            &cursor,
            &notifier,
            max_batch_size,
        );

        assert_eq!(events, next.get());
        assert_eq!(events - 1, flushed.get());
        (
            notifier.released.into_inner().unwrap(),
            barrier.scans.into_inner(),
        )
    }

    #[test]
    fn backlog_is_released_once_without_limit() {
        // One scan finds the backlog and one finds the shutdown.
        assert_eq!((vec![999], 2), run_backlog(1000, Sequence::MAX));
        assert_eq!((vec![999], 2), run_backlog(1000, 1000));
    }

    #[test]
    fn limited_backlog_is_released_in_steps_without_rescanning() {
        let (released, scans) = run_backlog(1000, 64);
        let mut expected: Vec<_> = (1..=15).map(|batch| batch * 64 - 1).collect();
        expected.push(999);
        assert_eq!(expected, released);
        assert_eq!(2, scans);

        // Also when the backlog is a multiple of the limit, and for the smallest limit.
        assert_eq!((vec![499, 999], 2), run_backlog(1000, 500));
        assert_eq!(((0..1000).collect(), 2), run_backlog(1000, 1));
    }

    #[test]
    fn multi_consumer_gating_barrier_respects_external_gate() {
        let c1 = Arc::new(Cursor::new(-1));
        let c2 = Arc::new(Cursor::new(-1));
        c1.store(10);
        c2.store(12);

        let gating_low = DependentSequence::with_value(5);
        let gating_high = DependentSequence::with_value(20);

        let barrier =
            MultiConsumerDependentsBarrier::new(vec![c1.clone(), c2.clone()], vec![gating_low]);
        assert_eq!(5, barrier.get_after(0));

        let barrier = MultiConsumerDependentsBarrier::new(vec![c1, c2], vec![gating_high]);
        assert_eq!(10, barrier.get_after(0));
    }

    #[test]
    fn dependents_barrier_clamps_when_dependent_moves_backwards() {
        let c1 = Arc::new(Cursor::new(-1));
        let c2 = Arc::new(Cursor::new(-1));
        c1.store(8);
        c2.store(9);

        let dep = DependentSequence::with_value(7);
        let barrier =
            MultiConsumerDependentsBarrier::new(vec![c1.clone(), c2.clone()], vec![dep.clone()]);
        assert_eq!(7, barrier.get_after(0));

        // Move the dependent sequence backwards; barrier should clamp to the new minimum.
        dep.set(3);
        assert_eq!(3, barrier.get_after(0));
    }
}
