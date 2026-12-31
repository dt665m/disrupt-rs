use super::{
    MissingFreeSlots, MutBatchIter, Producer, ProducerBarrier, ProducerState, RingBufferFull,
};
use crate::{
    Sequence,
    barrier::Barrier,
    cursor::Cursor,
    wait_strategies::{WaitStrategy, WakeupNotifier},
};

/// A producer with exclusive ownership of the publication cursor.
pub struct SingleProducer<E, C: Barrier, W: WaitStrategy> {
    state: ProducerState<E, C, W, SingleProducerBarrier>,
    // This writer owns the free range [next, limit). A reader can only
    // extend it, so the cached range is valid until we exhaust it.
    next: Sequence,
    limit: Sequence,
    // Refreshing the limit can check capacity without following the ring pointer.
    capacity: usize,
    unhinted_retries: u32,
}

impl_producer!(SingleProducer);

impl<E, C: Barrier, W: WaitStrategy> SingleProducer<E, C, W> {
    pub(crate) fn new(state: ProducerState<E, C, W, SingleProducerBarrier>) -> Self {
        let capacity = state.ring.capacity();
        Self {
            next: 0,
            limit: capacity as Sequence,
            capacity,
            unhinted_retries: 32,
            state,
        }
    }

    /// Set how many times to retry without a [spin hint](std::hint::spin_loop)
    /// when a publication needs more space.
    ///
    /// Each wait for space in [`publish`](Producer::publish) or
    /// [`batch_publish`](Producer::batch_publish) starts with 32 unhinted retries
    /// by default. After those retries, every failed check issues a hint.
    /// Use zero to hint on the first failed check. The producer keeps spinning
    /// either way. The `try_` methods and consumer wait strategy are unaffected.
    ///
    /// ```
    /// use disrupt_rs::{BusySpin, Producer, build_single_producer};
    ///
    /// let mut producer = build_single_producer(1, || 0, BusySpin)
    ///     .handle_events_with(|value: &i64, sequence, _| assert_eq!(*value, sequence))
    ///     .build()
    ///     .with_unhinted_retries(0);
    /// for value in 0..10 {
    ///     producer.publish(|slot| *slot = value);
    /// }
    /// ```
    #[must_use]
    pub fn with_unhinted_retries(mut self, retries: u32) -> Self {
        self.unhinted_retries = retries;
        self
    }

    #[inline]
    fn publish_with(
        &mut self,
        n: usize,
        wait: bool,
        update: impl FnOnce(MutBatchIter<'_, E>),
    ) -> Result<Sequence, MissingFreeSlots> {
        let next = self.next;
        if n != 0 {
            self.state.assert_running();
            if n > (self.limit - next) as usize {
                self.limit = self.reuse_limit(n, wait)?;
            }
        }
        let end = next + n as Sequence;
        let upper = end - 1;
        update(MutBatchIter::new(&self.state.ring, next, n));
        // A failed update can retry. Once published, advance even if wake panics.
        self.state.barrier.cursor.store(upper);
        self.next = end;
        self.state.consumers.notifier.wake();
        Ok(upper)
    }

    #[inline]
    fn reuse_limit(&self, n: usize, wait: bool) -> Result<Sequence, MissingFreeSlots> {
        let last = self.next - 1;
        let capacity = self.capacity;
        // Blocking calls already fit one lap. Oversized try-batches must
        // report the exact shortfall without narrowing n to a sequence.
        if wait || n <= capacity {
            assert!(
                n as Sequence <= Sequence::MAX - self.next,
                "ring sequence exhausted"
            );
        }
        // A reader often releases slots within one handoff. A spin hint can
        // cost much of that time (e.g. ISB on AArch64). Keep it for longer waits.
        let mut remaining = self.unhinted_retries;
        loop {
            // With one writer the slowest reader is at most one lap behind
            // and cannot have passed our last publication.
            let read = self.state.consumer_barrier.get_after(last);
            let free = capacity - (last - read) as usize;
            if n <= free {
                return Ok((read + 1).saturating_add(capacity as Sequence));
            }
            if !wait {
                return Err(MissingFreeSlots((n - free) as u64));
            }
            if remaining == 0 {
                std::hint::spin_loop();
            } else {
                remaining -= 1;
            }
            self.state.assert_running();
        }
    }
}

/// Tracks the last event published by a single producer.
pub struct SingleProducerBarrier {
    pub(crate) cursor: Cursor,
}

impl Barrier for SingleProducerBarrier {
    #[inline]
    fn get_after(&self, _: Sequence) -> Sequence {
        self.current()
    }
}

impl ProducerBarrier for SingleProducerBarrier {
    #[inline]
    fn current(&self) -> Sequence {
        self.cursor.load()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BusySpin, Polling, build_single_producer};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn exhaustion_takes_precedence_over_backpressure_on_the_last_batch() {
        let (mut reader, builder) = build_single_producer(2, || 0, BusySpin).event_poller();
        let mut producer = builder.build();
        // Start with an empty ring two events before the shutdown marker.
        let next = Sequence::MAX - 2;
        producer.next = next;
        producer.limit = next;
        producer.state.barrier.cursor.store(next - 1);
        reader.cursor.store(next - 1);

        producer.batch_publish(2, |slots| {
            for (slot, value) in slots.zip([10, 20]) {
                *slot = value;
            }
        });
        let mut batch = reader.poll().unwrap();
        let exhausted = catch_unwind(AssertUnwindSafe(|| producer.try_publish(|e| *e = 30)));
        assert!(exhausted.is_err());
        assert_eq!(producer.try_batch_publish(0, |_| {}), Ok(Sequence::MAX - 1));
        drop(producer);
        assert!(batch.iter().eq([(next, &10), (next + 1, &20)]));
        drop(batch);
        assert_eq!(reader.poll().err(), Some(Polling::Shutdown));
    }
}
