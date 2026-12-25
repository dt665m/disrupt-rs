//! Module with different strategies for waiting for an event to be published.
//!
//! The lowest latency possible is the [`BusySpin`] strategy.
//!
//! To "waste" less CPU time and power, use one of the other strategies which have higher latency.

use std::{
    hint,
    sync::atomic::{fence, AtomicI64, Ordering},
    sync::Arc,
    thread,
};

use crate::{
    barrier::Barrier,
    parker::{Parker, Sources},
    Sequence,
};
use crossbeam_utils::CachePadded;

macro_rules! return_if_available_or_shutdown {
    ($requested:expr, $barrier:expr, $shutdown:expr) => {{
        let requested = $requested;
        let barrier = $barrier;
        let shutdown = $shutdown;

        let available = barrier.get_after(requested);
        if available >= requested {
            fence(Ordering::Acquire);
            return WaitOutcome::Available { upper: available };
        }

        if shutdown.load(Ordering::Relaxed) == requested {
            return WaitOutcome::Shutdown;
        }
    }};
}

/// Outcome of waiting for availability.
pub enum WaitOutcome {
    /// Highest contiguous sequence available (inclusive).
    Available {
        /// Highest available sequence (inclusive).
        upper: Sequence,
    },
    /// The disruptor is shutting down.
    Shutdown,
    /// The wait timed out without progress.
    Timeout,
}

/// Handle for nudging blocked waiters after publication.
pub trait WakeupNotifier: Send + Sync {
    /// Hint waiters that new data may be available.
    fn wake(&self);

    /// Like [`WakeupNotifier::wake`], when only `source` has advanced. Used by this crate to skip
    /// waiters that do not depend on it.
    #[doc(hidden)]
    #[inline]
    fn wake_from(&self, source: Sources) {
        let _ = source;
        self.wake();
    }
}

/// No-op wakeup notifier for spin/yield strategies.
#[derive(Default, Clone)]
pub struct NoopWakeupNotifier;

impl WakeupNotifier for NoopWakeupNotifier {
    #[inline]
    fn wake(&self) {}
}

/// Public wait strategy; cloneable so producers can hold a copy for signaling.
pub trait WaitStrategy: Send + Sync + Clone + 'static {
    /// Per-consumer waiter type that holds any mutable state.
    type Waiter: Waiter;
    /// Handle type used by producers to wake blocked waiters.
    type Notifier: WakeupNotifier + Clone + Send + Sync + 'static;

    /// Create a new waiter instance for a consumer thread.
    fn new_waiter(&self) -> Self::Waiter;

    /// Called during build to hand producers a wakeup handle.
    fn notifier(&self) -> Self::Notifier;

    /// Called by a producer in a loop until it could claim `n` slots. `free_slots` yields the number
    /// of free slots. `first_wait` is false if this producer has waited for the same slots before.
    ///
    /// The default does not block: strategies from outside this crate make producers spin.
    #[doc(hidden)]
    #[inline]
    fn wait_for_free_slots(&self, n: i64, free_slots: impl Barrier, first_wait: bool) {
        let _ = (n, free_slots, first_wait);
        hint::spin_loop();
    }
}

/// Per-consumer stateful waiter; owns spin/backoff/park bookkeeping.
pub trait Waiter: Send {
    /// Return highest contiguous available ≥ requested, or a terminal/alert condition.
    ///
    /// Implementations must issue an `Acquire` fence before returning `Available`.
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome;
}

/// Busy spin wait strategy. Lowest possible latency.
#[derive(Clone, Copy, Default)]
pub struct BusySpin;

impl WaitStrategy for BusySpin {
    type Waiter = BusySpinWaiter;
    type Notifier = NoopWakeupNotifier;

    #[inline]
    fn new_waiter(&self) -> Self::Waiter {
        BusySpinWaiter
    }

    #[inline]
    fn notifier(&self) -> Self::Notifier {
        NoopWakeupNotifier
    }
}

/// State holder for [`BusySpin`] wait strategy.
pub struct BusySpinWaiter;

impl Waiter for BusySpinWaiter {
    #[inline]
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        loop {
            return_if_available_or_shutdown!(requested, barrier, shutdown);
        }
    }
}

/// Busy spin wait strategy with spin loop hint which enables the processor to optimize its behavior
/// by e.g. saving power os switching hyper threads. Obviously, this can induce latency.
///
/// See also [`BusySpin`].
#[derive(Clone, Copy, Default)]
pub struct BusySpinWithSpinLoopHint;

impl WaitStrategy for BusySpinWithSpinLoopHint {
    type Waiter = BusySpinWithSpinLoopHintWaiter;
    type Notifier = NoopWakeupNotifier;

    fn new_waiter(&self) -> Self::Waiter {
        BusySpinWithSpinLoopHintWaiter
    }

    #[inline]
    fn notifier(&self) -> Self::Notifier {
        NoopWakeupNotifier
    }
}

/// State holder for [`BusySpinWithSpinLoopHint`] wait strategy.
pub struct BusySpinWithSpinLoopHintWaiter;

impl Waiter for BusySpinWithSpinLoopHintWaiter {
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        loop {
            return_if_available_or_shutdown!(requested, barrier, shutdown);

            hint::spin_loop();
        }
    }
}

const SPIN_TRIES: u32 = 100;

/// Yielding wait strategy: spin for a while, then yield the thread.
///
/// This mirrors the Java Disruptor's `YieldingWaitStrategy`, trading a small increase in latency
/// for reduced CPU usage under contention.
#[derive(Clone, Copy, Default)]
pub struct YieldingWaitStrategy;

impl WaitStrategy for YieldingWaitStrategy {
    type Waiter = YieldingWaiter;
    type Notifier = NoopWakeupNotifier;

    fn new_waiter(&self) -> Self::Waiter {
        YieldingWaiter {
            spins_remaining: SPIN_TRIES,
        }
    }

    #[inline]
    fn notifier(&self) -> Self::Notifier {
        NoopWakeupNotifier
    }
}

/// State holder for [`YieldingWaitStrategy`].
pub struct YieldingWaiter {
    spins_remaining: u32,
}

impl Waiter for YieldingWaiter {
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        // Reset budget for this wait invocation.
        self.spins_remaining = SPIN_TRIES;
        loop {
            return_if_available_or_shutdown!(requested, barrier, shutdown);

            if self.spins_remaining > 0 {
                self.spins_remaining -= 1;
                hint::spin_loop();
            } else {
                thread::yield_now();
            }
        }
    }
}

/// Blocking wait strategy: spin for `spin_tries`, then put the thread to sleep.
///
/// All waiters of a disruptor share one queue of sleeping threads. Producers, consumers and gates
/// wake them when they advance, but only those waiters that can make progress (or must shut down).
/// Waking is cheap when nobody sleeps on the sequence that advanced: no lock is taken.
///
/// Producers that wait for free slots in [`publish`](crate::Producer::publish) or
/// [`batch_publish`](crate::Producer::batch_publish) also spin for a moment and then sleep until the
/// slowest consumer has freed enough slots.
///
/// If you advance a custom sequence yourself, call [`WakeupNotifier::wake`] after storing it.
///
/// [`LiteBlockingWaitStrategy`] behaves the same.
#[derive(Clone, Default)]
pub struct BlockingWaitStrategy {
    pub(crate) parker: Arc<Parker>,
    spin_tries: u32,
}

impl BlockingWaitStrategy {
    /// Configure a short busy-spin window before going to sleep.
    ///
    /// This can reduce lock/park/unpark overhead under sustained high load, while still allowing
    /// threads to sleep when the system is mostly idle.
    ///
    /// Producers that wait for free slots spin at least this often too. They always spin for some
    /// microseconds, even if `spin_tries` is lower.
    pub fn with_spin_tries(mut self, spin_tries: u32) -> Self {
        self.spin_tries = spin_tries;
        self
    }
}

/// Per-consumer waiter for [`BlockingWaitStrategy`].
pub struct BlockingWaiter {
    parker: Arc<Parker>,
    spin_tries: u32,
}

#[derive(Clone)]
/// Producer/consumer wake handle for [`BlockingWaitStrategy`].
pub struct BlockingNotifier {
    parker: Arc<Parker>,
}

impl WakeupNotifier for BlockingNotifier {
    #[inline]
    fn wake(&self) {
        self.parker.wake();
    }

    #[inline]
    fn wake_from(&self, source: Sources) {
        self.parker.wake_from(source);
    }
}

impl WaitStrategy for BlockingWaitStrategy {
    type Waiter = BlockingWaiter;
    type Notifier = BlockingNotifier;

    fn new_waiter(&self) -> Self::Waiter {
        BlockingWaiter {
            parker: Arc::clone(&self.parker),
            spin_tries: self.spin_tries,
        }
    }

    fn notifier(&self) -> Self::Notifier {
        BlockingNotifier {
            parker: Arc::clone(&self.parker),
        }
    }

    #[inline]
    fn wait_for_free_slots(&self, n: i64, free_slots: impl Barrier, first_wait: bool) {
        wait_for_free_slots_blocking(&self.parker, self.spin_tries, n, free_slots, first_wait);
    }
}

impl Waiter for BlockingWaiter {
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        wait_blocking(&self.parker, self.spin_tries, requested, barrier, shutdown)
    }
}

/// "Lite" blocking wait strategy.
///
/// This used to differ from [`BlockingWaitStrategy`] by not taking a lock in `wake()` when nobody
/// sleeps. Both strategies do that now and are the same internally. This one is kept for
/// compatibility.
#[derive(Clone, Default)]
pub struct LiteBlockingWaitStrategy {
    pub(crate) parker: Arc<Parker>,
    spin_tries: u32,
}

impl LiteBlockingWaitStrategy {
    /// Configure a short busy-spin window before going to sleep.
    ///
    /// This can reduce lock/park/unpark overhead under sustained high load, while still allowing
    /// threads to sleep when the system is mostly idle.
    ///
    /// Producers that wait for free slots spin at least this often too. They always spin for some
    /// microseconds, even if `spin_tries` is lower.
    pub fn with_spin_tries(mut self, spin_tries: u32) -> Self {
        self.spin_tries = spin_tries;
        self
    }
}

/// Per-consumer waiter for [`LiteBlockingWaitStrategy`].
pub struct LiteBlockingWaiter {
    parker: Arc<Parker>,
    spin_tries: u32,
}

#[derive(Clone)]
/// Producer/consumer wake handle for [`LiteBlockingWaitStrategy`].
pub struct LiteBlockingNotifier {
    parker: Arc<Parker>,
}

impl WakeupNotifier for LiteBlockingNotifier {
    #[inline]
    fn wake(&self) {
        self.parker.wake();
    }

    #[inline]
    fn wake_from(&self, source: Sources) {
        self.parker.wake_from(source);
    }
}

impl WaitStrategy for LiteBlockingWaitStrategy {
    type Waiter = LiteBlockingWaiter;
    type Notifier = LiteBlockingNotifier;

    fn new_waiter(&self) -> Self::Waiter {
        LiteBlockingWaiter {
            parker: Arc::clone(&self.parker),
            spin_tries: self.spin_tries,
        }
    }

    fn notifier(&self) -> Self::Notifier {
        LiteBlockingNotifier {
            parker: Arc::clone(&self.parker),
        }
    }

    #[inline]
    fn wait_for_free_slots(&self, n: i64, free_slots: impl Barrier, first_wait: bool) {
        wait_for_free_slots_blocking(&self.parker, self.spin_tries, n, free_slots, first_wait);
    }
}

impl Waiter for LiteBlockingWaiter {
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        wait_blocking(&self.parker, self.spin_tries, requested, barrier, shutdown)
    }
}

/// How often a producer checks for free slots before it goes to sleep. Takes roughly as long as going
/// to sleep and waking up, so waiting never costs much more than the better of the two.
const PRODUCER_SPIN_TRIES: u32 = 1000;

/// Shared by [`BlockingWaitStrategy`] and [`LiteBlockingWaitStrategy`].
///
/// Wakes up as soon as `n` slots are free. Waiting for more would save wakeups, but these slots may
/// never come: a consumer or gate may wait for something that happens after this publication.
#[cold]
#[inline(never)]
fn wait_for_free_slots_blocking(
    parker: &Parker,
    spin_tries: u32,
    n: i64,
    free_slots: impl Barrier,
    first_wait: bool,
) {
    let ready = || free_slots.get_after(n) >= n;
    if first_wait {
        for _ in 0..spin_tries.max(PRODUCER_SPIN_TRIES) {
            if ready() {
                return;
            }
            hint::spin_loop();
        }
    }
    match free_slots.sources() {
        // SAFETY: Only barriers of this crate have sources. They just load atomics, so `ready` does
        // not call into `parking_lot`.
        Some(sources) => unsafe { parker.sleep_until(sources, ready) },
        None => parker.sleep_until_scan(ready),
    }
}

/// Shared by [`BlockingWaiter`] and [`LiteBlockingWaiter`].
fn wait_blocking(
    parker: &Parker,
    spin_tries: u32,
    requested: Sequence,
    barrier: &impl Barrier,
    shutdown: &CachePadded<AtomicI64>,
) -> WaitOutcome {
    let ready = || {
        barrier.get_after(requested) >= requested || shutdown.load(Ordering::Relaxed) == requested
    };
    loop {
        return_if_available_or_shutdown!(requested, barrier, shutdown);

        for _ in 0..spin_tries {
            return_if_available_or_shutdown!(requested, barrier, shutdown);

            hint::spin_loop();
        }

        match barrier.sources() {
            // SAFETY: Only barriers of this crate have sources. They just load atomics, so `ready`
            // does not call into `parking_lot`.
            Some(sources) => unsafe { parker.sleep_until(sources, ready) },
            None => parker.sleep_until_scan(ready),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicI64, AtomicUsize},
            mpsc, Arc,
        },
        time::{Duration, Instant},
    };

    struct TestBarrier {
        available: Arc<AtomicI64>,
    }

    impl TestBarrier {
        fn new(v: i64) -> Self {
            Self {
                available: Arc::new(AtomicI64::new(v)),
            }
        }
    }

    impl Barrier for TestBarrier {
        fn get_after(&self, _prev: Sequence) -> Sequence {
            self.available.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn yielding_waiter_resets_spin_budget_each_wait() {
        let mut waiter = YieldingWaiter {
            spins_remaining: 0, // force-reset to prove it is restored
        };
        let barrier = TestBarrier::new(5);
        let shutdown = CachePadded::new(AtomicI64::new(-1));

        // immediate availability: should reset and return without consuming spins
        let available = waiter.wait_for(5, &barrier, &shutdown);
        assert!(matches!(available, WaitOutcome::Available { upper: 5 }));
        assert_eq!(waiter.spins_remaining, SPIN_TRIES);

        // withhold availability briefly to consume budget, then release
        let barrier = TestBarrier::new(4); // less than requested
        let shutdown = CachePadded::new(AtomicI64::new(-1));
        let barrier_ref = barrier.available.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_micros(50));
            barrier_ref.store(6, Ordering::Relaxed);
        });
        let _ = waiter.wait_for(6, &barrier, &shutdown);
        handle.join().unwrap();

        // Next call should start with a fresh spin budget.
        let barrier = TestBarrier::new(7);
        let shutdown = CachePadded::new(AtomicI64::new(-1));
        let _ = waiter.wait_for(7, &barrier, &shutdown);
        assert_eq!(waiter.spins_remaining, SPIN_TRIES);
    }

    #[test]
    fn yielding_waiter_honors_shutdown() {
        let mut waiter = YieldingWaiter {
            spins_remaining: SPIN_TRIES,
        };
        let barrier = TestBarrier::new(-1);
        let shutdown = CachePadded::new(AtomicI64::new(10));

        let res = waiter.wait_for(10, &barrier, &shutdown);
        assert!(matches!(res, WaitOutcome::Shutdown));
    }

    #[test]
    fn busy_spin_waiter_observes_release_with_acquire_fence() {
        let mut waiter = BusySpinWaiter;
        let shutdown = Arc::new(CachePadded::new(AtomicI64::new(-1)));
        let data = Arc::new(AtomicI64::new(0));
        let barrier = TestBarrier::new(0);
        let barrier_for_thread = barrier.available.clone();
        let data_for_thread = data.clone();

        // Writer thread publishes data with Release before making sequence available.
        let handle = std::thread::spawn(move || {
            data_for_thread.store(1, Ordering::Release);
            barrier_for_thread.store(1, Ordering::Release);
        });

        // Wait for sequence 1; fence inside waiter should make the data visible.
        let available = waiter.wait_for(1, &barrier, shutdown.as_ref());
        assert!(matches!(available, WaitOutcome::Available { upper: 1 }));
        assert_eq!(data.load(Ordering::Acquire), 1);
        handle.join().unwrap();
    }

    #[test]
    fn busy_spin_waiter_exits_on_shutdown_race() {
        let mut waiter = BusySpinWaiter;
        let barrier = TestBarrier::new(-1);
        let shutdown = Arc::new(CachePadded::new(AtomicI64::new(-1)));

        // Flip shutdown while waiter would otherwise spin.
        let shutdown_ref = shutdown.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_micros(50));
            shutdown_ref.store(5, Ordering::Relaxed);
        });

        let res = waiter.wait_for(5, &barrier, shutdown.as_ref());
        assert!(matches!(res, WaitOutcome::Shutdown));
        handle.join().unwrap();
    }

    #[test]
    fn blocking_wait_strategy_wakes_waiters() {
        let barrier = TestBarrier::new(0);
        let shutdown = CachePadded::new(AtomicI64::new(-1));
        let strategy = BlockingWaitStrategy::default();
        let notifier = strategy.notifier();

        let (tx, rx) = mpsc::channel();
        let barrier_available = barrier.available.clone();
        std::thread::spawn(move || {
            let mut waiter = strategy.new_waiter();
            let res = waiter.wait_for(1, &barrier, &shutdown);
            tx.send(res).unwrap();
        });

        std::thread::sleep(Duration::from_millis(10));
        barrier_available.store(1, Ordering::Relaxed);
        notifier.wake();

        let outcome = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(outcome, WaitOutcome::Available { upper: 1 }));
    }

    #[test]
    fn blocking_wait_strategy_spin_window_can_avoid_sleep() {
        struct CountingBarrier {
            polls_before_ready: AtomicUsize,
        }

        impl CountingBarrier {
            fn new(polls_before_ready: usize) -> Self {
                Self {
                    polls_before_ready: AtomicUsize::new(polls_before_ready),
                }
            }
        }

        impl Barrier for CountingBarrier {
            fn get_after(&self, prev: Sequence) -> Sequence {
                if self.polls_before_ready.load(Ordering::Relaxed) == 0 {
                    return prev;
                }
                let _ = self.polls_before_ready.fetch_sub(1, Ordering::Relaxed);
                prev - 1
            }
        }

        let barrier = CountingBarrier::new(5);
        let shutdown = CachePadded::new(AtomicI64::new(-1));
        let strategy = BlockingWaitStrategy::default().with_spin_tries(16);
        let mut waiter = strategy.new_waiter();

        // Should make progress without any notifier wake() because it never blocks.
        let outcome = waiter.wait_for(1, &barrier, &shutdown);
        assert!(matches!(outcome, WaitOutcome::Available { upper: 1 }));
    }

    #[test]
    fn lite_blocking_wait_strategy_skips_wake_when_no_waiters() {
        let strategy = LiteBlockingWaitStrategy::default();
        let notifier = strategy.notifier();
        assert!(!strategy.parker.is_armed());

        // Should be a cheap no-op: nobody is waiting.
        notifier.wake();
        assert!(!strategy.parker.is_armed());
    }

    #[test]
    fn lite_blocking_wait_strategy_spin_window_can_avoid_indicating_signal_needed() {
        struct CountingBarrier {
            polls_before_ready: AtomicUsize,
        }

        impl CountingBarrier {
            fn new(polls_before_ready: usize) -> Self {
                Self {
                    polls_before_ready: AtomicUsize::new(polls_before_ready),
                }
            }
        }

        impl Barrier for CountingBarrier {
            fn get_after(&self, prev: Sequence) -> Sequence {
                if self.polls_before_ready.load(Ordering::Relaxed) == 0 {
                    return prev;
                }
                let _ = self.polls_before_ready.fetch_sub(1, Ordering::Relaxed);
                prev - 1
            }
        }

        let barrier = CountingBarrier::new(5);
        let shutdown = CachePadded::new(AtomicI64::new(-1));
        let strategy = LiteBlockingWaitStrategy::default().with_spin_tries(16);
        let mut waiter = strategy.new_waiter();

        // The barrier becomes available during the spin window, so the waiter should never take
        // the sleep path (and therefore never arm the parker).
        let outcome = waiter.wait_for(1, &barrier, &shutdown);
        assert!(matches!(outcome, WaitOutcome::Available { upper: 1 }));
        assert!(!strategy.parker.is_armed());
    }

    #[test]
    fn lite_blocking_wait_strategy_wakes_waiters() {
        let barrier = TestBarrier::new(0);
        let shutdown = CachePadded::new(AtomicI64::new(-1));
        let strategy = LiteBlockingWaitStrategy::default();
        let notifier = strategy.notifier();

        let (tx, rx) = mpsc::channel();
        let barrier_available = barrier.available.clone();
        let strategy_for_thread = strategy.clone();
        std::thread::spawn(move || {
            let mut waiter = strategy_for_thread.new_waiter();
            let res = waiter.wait_for(1, &barrier, &shutdown);
            tx.send(res).unwrap();
        });

        // Give the waiter a chance to park.
        std::thread::sleep(Duration::from_millis(10));

        barrier_available.store(1, Ordering::Relaxed);
        notifier.wake();

        let outcome = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(outcome, WaitOutcome::Available { upper: 1 }));
    }

    /// Counts how often waiting threads evaluate their own barrier.
    #[derive(Clone)]
    struct Counting<W> {
        strategy: W,
        waits: Arc<AtomicUsize>,
        checks: Arc<AtomicUsize>,
    }

    struct CountingBarrier<'a, B> {
        barrier: &'a B,
        waiting_thread: thread::ThreadId,
        checks: &'a AtomicUsize,
    }

    impl<B: Barrier> Barrier for CountingBarrier<'_, B> {
        fn get_after(&self, prev: Sequence) -> Sequence {
            if thread::current().id() == self.waiting_thread {
                self.checks.fetch_add(1, Ordering::Relaxed);
            }
            self.barrier.get_after(prev)
        }

        fn sources(&self) -> Option<Sources> {
            self.barrier.sources()
        }
    }

    impl<W: WaitStrategy> WaitStrategy for Counting<W> {
        type Waiter = Counting<W::Waiter>;
        type Notifier = W::Notifier;

        fn new_waiter(&self) -> Self::Waiter {
            Counting {
                strategy: self.strategy.new_waiter(),
                waits: self.waits.clone(),
                checks: self.checks.clone(),
            }
        }

        fn notifier(&self) -> Self::Notifier {
            self.strategy.notifier()
        }

        fn wait_for_free_slots(&self, n: i64, free_slots: impl Barrier, first_wait: bool) {
            self.waits.fetch_add(1, Ordering::Relaxed);
            let free_slots = CountingBarrier {
                barrier: &free_slots,
                waiting_thread: thread::current().id(),
                checks: &self.checks,
            };
            self.strategy.wait_for_free_slots(n, free_slots, first_wait);
        }
    }

    impl<W: Waiter> Waiter for Counting<W> {
        fn wait_for(
            &mut self,
            requested: Sequence,
            barrier: &impl Barrier,
            shutdown: &CachePadded<AtomicI64>,
        ) -> WaitOutcome {
            self.waits.fetch_add(1, Ordering::Relaxed);
            let barrier = CountingBarrier {
                barrier,
                waiting_thread: thread::current().id(),
                checks: &self.checks,
            };
            self.strategy.wait_for(requested, &barrier, shutdown)
        }
    }

    /// Fills a ring of 64 slots, then publishes one more event while the only consumer is paused.
    /// Returns whether the producer goes to sleep within `limit`. Then the consumer goes on.
    fn sleeps_while_ring_is_full<W: WaitStrategy>(
        strategy: W,
        parker: &Parker,
        limit: Duration,
    ) -> bool {
        let (mut poller, builder) =
            crate::build_single_producer(64, || (), strategy).event_poller();
        let mut producer = builder.build();
        (0..64).for_each(|_| crate::Producer::publish(&mut producer, |_| {}));
        thread::scope(|scope| {
            let waiting = scope.spawn(|| crate::Producer::publish(&mut producer, |_| {}));
            // Do not panic before the producer can go on, or the scope never ends.
            let start = Instant::now();
            while !parker.is_armed() && start.elapsed() < limit {
                thread::sleep(Duration::from_millis(2));
            }
            let sleeps = parker.is_armed();
            let finished = waiting.is_finished();
            drop(poller.poll().unwrap());
            waiting.join().unwrap();
            assert!(!finished);
            assert_eq!(poller.poll().unwrap().len(), 1);
            sleeps
        })
    }

    fn assert_waiting_producer_sleeps<W: WaitStrategy>(strategy: W, parker: &Parker) {
        let strategy = Counting {
            strategy,
            waits: Default::default(),
            checks: Default::default(),
        };
        // The consumer is a poller that never waits, so all counts are from the producer.
        let limit = Duration::from_secs(20);
        assert!(sleeps_while_ring_is_full(strategy.clone(), parker, limit));
        assert_eq!(strategy.waits.load(Ordering::Relaxed), 1);
        let checks = strategy.checks.load(Ordering::Relaxed);
        // One more while joining the queue.
        assert!(checks <= PRODUCER_SPIN_TRIES as usize + 1, "{checks}");
    }

    #[test]
    fn producer_sleeps_while_the_ring_is_full() {
        let strategy = BlockingWaitStrategy::default();
        assert_waiting_producer_sleeps(strategy.clone(), &strategy.parker);
        let strategy = LiteBlockingWaitStrategy::default();
        assert_waiting_producer_sleeps(strategy.clone(), &strategy.parker);
    }

    #[test]
    fn producer_spins_with_user_defined_strategy() {
        #[derive(Clone)]
        struct UserDefined(BlockingWaitStrategy);

        impl WaitStrategy for UserDefined {
            type Waiter = BlockingWaiter;
            type Notifier = BlockingNotifier;

            fn new_waiter(&self) -> Self::Waiter {
                self.0.new_waiter()
            }

            fn notifier(&self) -> Self::Notifier {
                self.0.notifier()
            }
        }

        let strategy = BlockingWaitStrategy::default();
        let user_defined = UserDefined(strategy.clone());
        let limit = Duration::from_millis(200);
        assert!(!sleeps_while_ring_is_full(
            user_defined,
            &strategy.parker,
            limit
        ));
    }

    /// A wait costs its thread at most three looks at the barrier: before sleeping, while joining
    /// the queue and after waking up. Each futile wakeup would add at least one.
    fn assert_no_futile_wakeups<W: WaitStrategy>(strategy: W, consumers: usize, stages: usize) {
        let strategy = Counting {
            strategy,
            waits: Default::default(),
            checks: Default::default(),
        };
        let handled = Arc::new(AtomicUsize::new(0));
        let handler = || {
            let handled = handled.clone();
            move |_: &(), _: Sequence, _: bool| {
                handled.fetch_add(1, Ordering::Relaxed);
            }
        };
        let events = 20;

        // One stage of two consumers, then stages of `consumers` each.
        let mut builder = crate::build_single_producer(64, || (), strategy.clone())
            .handle_events_with(handler())
            .handle_events_with(handler())
            .and_then()
            .handle_events_with(handler())
            .handle_events_with(handler());
        for stage in 0..stages {
            if stage > 0 {
                builder = builder
                    .and_then()
                    .handle_events_with(handler())
                    .handle_events_with(handler());
            }
            for _ in 2..consumers {
                builder = builder.handle_events_with(handler());
            }
        }
        let mut producer = builder.build();
        for _ in 0..events {
            thread::sleep(Duration::from_millis(2)); // Let the consumers fall asleep.
            crate::Producer::publish(&mut producer, |_| {});
        }
        drop(producer);

        assert_eq!(
            handled.load(Ordering::Relaxed),
            events * (2 + consumers * stages)
        );
        let waits = strategy.waits.load(Ordering::Relaxed);
        let checks = strategy.checks.load(Ordering::Relaxed);
        assert!(
            checks <= 3 * waits,
            "{checks} checks in {waits} waits: futile wakeups"
        );
    }

    #[cfg_attr(miri, ignore)] // too many threads
    #[test]
    fn no_futile_wakeups_with_many_parallel_consumers() {
        assert_no_futile_wakeups(BlockingWaitStrategy::default(), 32, 1);
        assert_no_futile_wakeups(LiteBlockingWaitStrategy::default(), 32, 1);
    }

    #[cfg_attr(miri, ignore)] // too many threads
    #[test]
    fn no_futile_wakeups_with_many_stages() {
        assert_no_futile_wakeups(BlockingWaitStrategy::default(), 2, 8);
        assert_no_futile_wakeups(LiteBlockingWaitStrategy::default(), 2, 8);
    }

    #[test]
    fn producer_does_not_scan_for_sleepers_of_later_stages() {
        // Two sequences share a filter bit in 1 of 63 cases, so allow for some bad luck. Keep all
        // disruptors alive: a freed address could be reused and bring the same bad luck again.
        let mut disruptors = vec![];
        let scans = (0..10).map(|_| {
            let strategy = BlockingWaitStrategy::default();
            let builder = crate::build_single_producer(64, || (), strategy.clone());
            // The first stage makes no progress, so the second one keeps sleeping.
            let (mut poller, builder) = builder.event_poller();
            let builder = builder.and_then().handle_events_with(|_: &(), _, _| {});
            let mut producer = builder.build();
            while !strategy.parker.is_armed() {
                thread::yield_now();
            }
            for _ in 0..50 {
                crate::Producer::publish(&mut producer, |_| {});
            }
            let scans = strategy.parker.scans.load(Ordering::SeqCst);

            drop(poller.poll().unwrap()); // Release the second stage.
            disruptors.push(producer);
            scans
        });
        assert!(scans.min() == Some(0));
    }
}
