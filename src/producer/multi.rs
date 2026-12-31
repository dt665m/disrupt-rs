use super::{
    MissingFreeSlots, MutBatchIter, Producer, ProducerBarrier, ProducerState, RingBufferFull,
};
use crate::{
    Sequence,
    barrier::{Barrier, NONE},
    consumer::AbortOnDrop,
    wait_strategies::{WaitStrategy, WakeupNotifier},
};
use crossbeam_utils::CachePadded;
use std::sync::{
    Arc,
    atomic::{AtomicI64, AtomicU64, Ordering},
};

/// Clone this handle to publish concurrently from multiple threads.
pub struct MultiProducer<E, C: Barrier, W: WaitStrategy> {
    // Only producer handles own this Arc. Workers and pollers keep their
    // own references to the ring and barriers so they cannot delay shutdown.
    state: Arc<ProducerState<E, C, W, MultiProducerBarrier>>,
    // Inclusive reuse bound.
    clear: Sequence,
}

impl_producer!(MultiProducer);

impl<E, C: Barrier, W: WaitStrategy> Clone for MultiProducer<E, C, W> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            clear: self.clear,
        }
    }
}

impl<E, C: Barrier, W: WaitStrategy> MultiProducer<E, C, W> {
    pub(crate) fn new(state: ProducerState<E, C, W, MultiProducerBarrier>) -> Self {
        Self {
            clear: state.ring.capacity() as Sequence - 1,
            state: Arc::new(state),
        }
    }

    // Batches need the entire range. Immediate calls must be able
    // to report a shortfall without leaving a reservation behind.
    #[inline]
    fn claim_available(&mut self, n: usize, wait: bool) -> Result<Sequence, MissingFreeSlots> {
        let barrier = self.state.barrier.as_ref();
        let mut current = barrier.current();
        loop {
            let upper = match self.state.check_capacity(current, n, &mut self.clear) {
                Err(_) if wait => {
                    std::hint::spin_loop();
                    current = barrier.current();
                    continue;
                }
                result => result?,
            };
            match barrier.next.compare_exchange(
                (current + 1) as u64,
                (upper + 1) as u64,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(current + 1),
                Err(observed) => current = MultiProducerBarrier::last(observed),
            }
        }
    }

    #[inline]
    fn publish_with(
        &mut self,
        n: usize,
        wait: bool,
        update: impl FnOnce(MutBatchIter<'_, E>),
    ) -> Result<Sequence, MissingFreeSlots> {
        if n == 0 {
            // Do not expose queued tickets beyond the ring to a caller
            // that may itself hold back a gating reader.
            let current = self.state.barrier.current();
            let read = self.state.consumer_barrier.get_after(current);
            let limit = read.saturating_add(self.state.ring.capacity() as Sequence);
            let current = current.min(limit);
            update(MutBatchIter::new(&self.state.ring, current + 1, 0));
            self.state.consumers.notifier.wake();
            return Ok(current);
        }
        let single_ticket =
            wait && n == 1 && self.state.barrier.next.load(Ordering::Relaxed) <= self.clear as u64;
        let first = if single_ticket {
            self.state.assert_running();
            self.state.barrier.ticket()
        } else {
            self.claim_available(n, wait)?
        };
        let consumers = &self.state.consumers;
        // An abandoned ticket is a hole even if its owner is waiting
        // for a previous lap to finish. No one can undo a valid reservation.
        let abort = AbortOnDrop {
            shutdown: &consumers.shutdown,
            notifier: &consumers.notifier,
            at: first,
        };
        if single_ticket && first > self.clear {
            // Gate on this ticket, never the current tail of queued writers.
            while self
                .state
                .check_capacity(first - 1, 1, &mut self.clear)
                .is_err()
            {
                std::hint::spin_loop();
            }
        }
        update(MutBatchIter::new(&self.state.ring, first, n));
        std::mem::forget(abort);
        let upper = first + n as Sequence - 1;
        self.state
            .barrier
            .batch_end(first)
            .store(upper, Ordering::Release);
        consumers.notifier.wake();
        Ok(upper)
    }
}

/// Tracks claims and contiguous publications from multiple producers.
pub struct MultiProducerBarrier {
    // Claims establish ownership. Batch ends publish the payload and
    // terminal consumer cursors synchronize slot reuse.
    next: CachePadded<AtomicU64>,
    // Only the first slot of each batch needs a marker. Interior slots
    // can retain old markers for arbitrarily many laps, so use absolute ends.
    ends: Box<[AtomicI64]>,
}

impl MultiProducerBarrier {
    pub(crate) fn new(size: usize) -> Self {
        Self {
            next: CachePadded::new(AtomicU64::new(0)),
            ends: (0..size).map(|_| AtomicI64::new(NONE)).collect(),
        }
    }

    #[inline]
    fn ticket(&self) -> Sequence {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        if ticket >= Sequence::MAX as u64 {
            // Only invalid increments can be returned. At most one is
            // outstanding per borrowed producer, so u64 cannot wrap.
            self.next.fetch_sub(1, Ordering::Relaxed);
            panic!("ring sequence exhausted");
        }
        ticket as Sequence
    }

    #[inline]
    fn last(next: u64) -> Sequence {
        next.min(Sequence::MAX as u64) as Sequence - 1
    }

    #[inline]
    fn batch_end(&self, sequence: Sequence) -> &AtomicI64 {
        // An odd stride permutes a power-of-two ring. Nine 8-byte steps
        // separate consecutive markers on CPUs with 64-byte cache lines.
        let index = (sequence as usize).wrapping_mul(9) & (self.ends.len() - 1);
        &self.ends[index]
    }
}

impl ProducerBarrier for MultiProducerBarrier {
    #[inline]
    fn current(&self) -> Sequence {
        Self::last(self.next.load(Ordering::Relaxed))
    }
}

impl Barrier for MultiProducerBarrier {
    #[inline]
    fn get_after(&self, sequence: Sequence) -> Sequence {
        self.get_after_up_to(sequence, Sequence::MAX)
    }

    #[inline]
    fn get_after_up_to(&self, mut sequence: Sequence, limit: Sequence) -> Sequence {
        if sequence < 0 {
            return NONE.min(limit);
        }
        if sequence > limit {
            return limit;
        }
        let mut end = self.batch_end(sequence).load(Ordering::Acquire);
        loop {
            // A smaller value is from an older lap, or the empty sentinel.
            // An end at least one full lap ahead is from a later generation.
            let step = end - sequence;
            if step < 0 || step >= self.ends.len() as Sequence {
                return sequence - 1;
            }
            if end > limit {
                // This reader still holds the head, so the suffix cannot
                // be reused. Readers clipping at the same slot publish
                // the same end, each after acquiring the batch.
                self.batch_end(limit + 1).store(end, Ordering::Release);
                return limit;
            }
            // Keep the next address independent of the current load while
            // publications have equal widths. Each end still needs an acquire.
            loop {
                sequence += step + 1;
                if sequence > limit {
                    return limit;
                }
                end = self.batch_end(sequence).load(Ordering::Acquire);
                if end - sequence != step || end > limit {
                    break;
                }
            }
        }
    }
}
