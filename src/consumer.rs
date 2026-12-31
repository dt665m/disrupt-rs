use crate::{
    Sequence,
    barrier::{Barrier, NONE},
    cursor::Cursor,
    event_handler::EventHandlerWithState,
    ringbuffer::RingBuffer,
    sequence::DependentSequence,
    wait_strategies::{WaitOutcome, WaitStrategy, Waiter, WakeupNotifier},
};
use core_affinity::CoreId;
use crossbeam_utils::CachePadded;
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    thread::{self, JoinHandle},
};

pub mod event_poller;

pub(crate) type Shutdown = CachePadded<AtomicI64>;
const ABORTED: Sequence = -2;

#[inline]
pub(crate) fn stopped(shutdown: &AtomicI64, requested: Sequence) -> bool {
    let stop = shutdown.load(Ordering::Relaxed);
    stop == requested || stop == ABORTED
}

// A custom notifier can panic. Preserve the original failure when waking
// from a destructor during an unwind, but propagate ordinary wake failures.
fn wake_on_drop(notifier: &impl WakeupNotifier) {
    let Err(payload) = catch_unwind(AssertUnwindSafe(|| notifier.wake())) else {
        return;
    };
    if !thread::panicking() {
        resume_unwind(payload);
    }
}

pub(crate) struct Consumers<N: WakeupNotifier> {
    pub(crate) shutdown: Arc<Shutdown>,
    pub(crate) notifier: N,
    threads: Vec<JoinHandle<()>>,
}

impl<N: WakeupNotifier> Consumers<N> {
    pub(crate) fn new(notifier: N) -> Self {
        Self {
            shutdown: Arc::new(CachePadded::new(AtomicI64::new(NONE))),
            notifier,
            threads: Vec::new(),
        }
    }

    pub(crate) fn finish(&mut self, next: Sequence) {
        // A failed claim or worker may already have established an earlier stop.
        let _ = self
            .shutdown
            .compare_exchange(NONE, next, Ordering::Relaxed, Ordering::Relaxed);
        wake_on_drop(&self.notifier);
        let mut failure = None;
        for handle in self.threads.drain(..) {
            if let Err(payload) = handle.join() {
                failure.get_or_insert(payload);
            }
        }
        if let Some(payload) = failure.filter(|_| !thread::panicking()) {
            resume_unwind(payload);
        }
    }
}

impl<N: WakeupNotifier> Drop for Consumers<N> {
    fn drop(&mut self) {
        // Builders start workers eagerly. An abandoned builder has no producer
        // to wake them and no events to drain. Avoid joining user initialization.
        if self
            .shutdown
            .compare_exchange(NONE, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            wake_on_drop(&self.notifier);
        }
    }
}

/// A failed multi-producer update must leave a hole, never a partial event.
/// A failed consumer cannot advance its cursor, so dependent workers must stop.
pub(crate) struct AbortOnDrop<'a, N: WakeupNotifier> {
    pub(crate) shutdown: &'a Shutdown,
    pub(crate) notifier: &'a N,
    pub(crate) at: Sequence,
}

impl<N: WakeupNotifier> Drop for AbortOnDrop<'_, N> {
    fn drop(&mut self) {
        if self
            .shutdown
            .compare_exchange(NONE, self.at, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            // Multiple publishers can fail out of order. Never drain past a hole.
            self.shutdown.fetch_min(self.at, Ordering::Relaxed);
        }
        wake_on_drop(self.notifier);
    }
}

/// Barrier tracking a single consumer.
pub struct SingleConsumerBarrier(pub(crate) Arc<Cursor>);

/// Barrier tracking the slowest consumer in a stage.
pub struct MultiConsumerBarrier(pub(crate) Vec<Arc<Cursor>>);

/// Barrier tracking the slowest consumer and all external gates in a stage.
pub struct MultiConsumerDependentsBarrier {
    pub(crate) consumers: MultiConsumerBarrier,
    pub(crate) gates: Vec<DependentSequence>,
}

impl Barrier for SingleConsumerBarrier {
    #[inline]
    fn get_after(&self, _: Sequence) -> Sequence {
        self.0.load()
    }
}

impl Barrier for MultiConsumerBarrier {
    #[inline]
    fn get_after(&self, _: Sequence) -> Sequence {
        self.0
            .iter()
            .map(|c| c.load())
            .min()
            .expect("a stage has at least one consumer")
    }
}

impl Barrier for MultiConsumerDependentsBarrier {
    #[inline]
    fn get_after(&self, requested: Sequence) -> Sequence {
        self.gates
            .iter()
            .fold(self.consumers.get_after(requested), |upper, gate| {
                upper.min(gate.load(Ordering::Acquire))
            })
    }
}

// Waiters may ask about other laps. Only a read starting at this
// consumer's held cursor can safely mark a suffix for the next read.
struct Requested<'a, B> {
    barrier: &'a B,
    sequence: Sequence,
}

impl<B: Barrier> Barrier for Requested<'_, B> {
    #[inline]
    fn get_after(&self, requested: Sequence) -> Sequence {
        self.barrier.get_after(requested)
    }

    #[inline]
    fn get_after_up_to(&self, requested: Sequence, limit: Sequence) -> Sequence {
        if requested == self.sequence {
            self.barrier.get_after_up_to(requested, limit)
        } else {
            self.get_after(requested).min(limit)
        }
    }
}

/// A safe, third-party waiter can suggest a range but cannot grant access to
/// ring storage. The builder-installed barrier acquires the actual publication.
#[inline]
fn wait_for_published(
    waiter: &mut impl Waiter,
    sequence: Sequence,
    barrier: &impl Barrier,
    shutdown: &Shutdown,
) -> WaitOutcome {
    if stopped(shutdown, sequence) {
        return WaitOutcome::Shutdown;
    }
    let held = Requested { barrier, sequence };
    match waiter.wait_for(sequence, &held, shutdown) {
        WaitOutcome::Available { upper } => {
            let upper = barrier.get_after_up_to(sequence, upper);
            if upper < sequence {
                return WaitOutcome::Timeout;
            }
            WaitOutcome::Available { upper }
        }
        outcome => outcome,
    }
}

#[inline(never)]
fn process<E>(
    ring: &RingBuffer<E>,
    barrier: &impl Barrier,
    shutdown: &Shutdown,
    waiter: &mut impl Waiter,
    progress: &Cursor,
    notifier: &impl WakeupNotifier,
    mut on_event: impl FnMut(&E, Sequence, bool),
) -> bool {
    let slots = ring.slots();
    let mut sequence = 0;
    loop {
        let upper = match wait_for_published(waiter, sequence, barrier, shutdown) {
            WaitOutcome::Available { upper } => upper,
            WaitOutcome::Shutdown if stopped(shutdown, sequence) => return true,
            // A waiter cancelled its worker early. Leave the abort guard
            // armed so the rest of the graph cannot wait on it forever.
            WaitOutcome::Shutdown => return false,
            WaitOutcome::Timeout => continue,
        };
        // A validated window is nonempty and reserves i64::MAX for shutdown.
        let stop = upper + 1;
        while sequence != stop {
            // SAFETY: The barrier acquired this range. No producer
            // can reclaim these slots until we release our cursor.
            let event = unsafe { &*slots.get(sequence) };
            on_event(event, sequence, sequence == upper);
            sequence += 1;
        }
        progress.store(upper);
        notifier.wake();
    }
}

pub(crate) struct Processor<E, B, W> {
    pub(crate) ring: Arc<RingBuffer<E>>,
    pub(crate) barrier: Arc<B>,
    pub(crate) strategy: W,
    pub(crate) affinity: Option<CoreId>,
    pub(crate) name: String,
}

impl<E, B, W> Processor<E, B, W>
where
    E: Send + Sync + 'static,
    B: Barrier + 'static,
    W: WaitStrategy,
{
    pub(crate) fn start<S>(
        self,
        consumers: &mut Consumers<W::Notifier>,
        mut handler: impl EventHandlerWithState<E, S> + 'static,
        initialize: impl FnOnce() -> S + Send + 'static,
    ) -> Arc<Cursor> {
        let cursor = Arc::new(Cursor::new());
        let progress = cursor.clone();
        let shutdown = consumers.shutdown.clone();
        let notifier = consumers.notifier.clone();
        let handle = thread::Builder::new()
            .name(self.name)
            .spawn(move || {
                // Drop the abort guard before user state or waiter cleanup.
                let (mut waiter, mut state);
                let abort = AbortOnDrop {
                    shutdown: &shutdown,
                    notifier: &notifier,
                    at: ABORTED,
                };
                if let Some(core) = self.affinity {
                    crate::affinity::pin_current_thread(core);
                }
                waiter = self.strategy.new_waiter();
                state = initialize();
                if process(
                    &self.ring,
                    &*self.barrier,
                    &shutdown,
                    &mut waiter,
                    &progress,
                    &notifier,
                    |event, seq, last| handler.on_event(&mut state, event, seq, last),
                ) {
                    std::mem::forget(abort);
                }
            })
            .expect("failed to spawn consumer");
        consumers.threads.push(handle);
        cursor
    }
}
