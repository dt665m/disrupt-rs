//! Choose how consumers wait for publication and upstream dependencies.
//! Spin strategies trade CPU time for low latency. Blocking strategies let
//! idle threads sleep and share a wakeup mechanism across the graph.

use crate::{Sequence, barrier::Barrier, consumer::stopped};
use crossbeam_utils::CachePadded;
use parking_lot::{Condvar, Mutex};
use std::{
    hint,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering, fence},
    },
    thread,
};

/// Result of waiting for the requested sequence.
pub enum WaitOutcome {
    /// A contiguous range is ready.
    Available {
        /// Highest available sequence, inclusive.
        upper: Sequence,
    },
    /// The disruptor is shutting down.
    Shutdown,
    /// The wait timed out without progress.
    Timeout,
}

/// Handle for nudging blocked waiters after publication or consumer progress.
pub trait WakeupNotifier: Send + Sync {
    /// Wake blocked waiters. Publishers can call this concurrently on the
    /// same notifier, including during teardown. Never panic or wait for
    /// another participant to finish.
    fn wake(&self);
}

/// Strategies produce a separate waiter per consumer and a shared wakeup handle.
pub trait WaitStrategy: Send + Sync + Clone + 'static {
    /// Per-consumer wait state.
    type Waiter: Waiter;
    /// Producers, consumers, and gates use this handle to signal progress.
    type Notifier: WakeupNotifier + Clone + 'static;

    /// Create a new waiter for a consumer.
    fn new_waiter(&self) -> Self::Waiter;

    /// Create a handle that wakes waiters of this strategy and its clones.
    fn notifier(&self) -> Self::Notifier;
}

/// Per-consumer spin, backoff or blocking policy.
pub trait Waiter: Send {
    /// Wait for a contiguous range beginning at `requested`. Query the barrier
    /// with that exact sequence and issue an acquire fence before returning
    /// [`WaitOutcome::Available`].
    ///
    /// Only load the ring's shutdown marker. Writing it can strand other workers.
    /// It starts at `-1`. Return [`WaitOutcome::Shutdown`]
    /// when it equals `requested` or `-2` (the ring was aborted). A
    /// blocking waiter must recheck progress and shutdown after every wake.
    /// Returning `Shutdown` early from a managed worker cancels the graph.
    /// For a manual poller it ends only the current call.
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome;
}

#[inline]
fn ready(requested: Sequence, barrier: &impl Barrier, shutdown: &AtomicI64) -> Option<WaitOutcome> {
    let upper = barrier.get_after(requested);
    if upper >= requested {
        fence(Ordering::Acquire);
        return Some(WaitOutcome::Available { upper });
    }
    stopped(shutdown, requested).then_some(WaitOutcome::Shutdown)
}

/// No-op wakeup handle for spin and yield strategies.
#[derive(Default, Clone)]
pub struct NoopWakeupNotifier;

impl WakeupNotifier for NoopWakeupNotifier {
    #[inline]
    fn wake(&self) {}
}

/// Spin continuously on the next sequence.
#[derive(Clone, Copy, Default)]
pub struct BusySpin;

/// Spin with a [processor hint](std::hint::spin_loop) between polls.
#[derive(Clone, Copy, Default)]
pub struct BusySpinWithSpinLoopHint;

/// Spin briefly, then yield to the scheduler between polls.
#[derive(Clone, Copy, Default)]
pub struct YieldingWaitStrategy;

/// Waiter for [`BusySpin`].
pub struct BusySpinWaiter;
/// Waiter for [`BusySpinWithSpinLoopHint`].
pub struct BusySpinWithSpinLoopHintWaiter;
/// Waiter for [`YieldingWaitStrategy`].
pub struct YieldingWaiter;

macro_rules! spin_strategy {
    ($strategy:ty, $waiter:ident) => {
        impl WaitStrategy for $strategy {
            type Waiter = $waiter;
            type Notifier = NoopWakeupNotifier;

            fn new_waiter(&self) -> Self::Waiter {
                $waiter
            }

            fn notifier(&self) -> Self::Notifier {
                NoopWakeupNotifier
            }
        }
    };
}

spin_strategy!(BusySpin, BusySpinWaiter);
spin_strategy!(BusySpinWithSpinLoopHint, BusySpinWithSpinLoopHintWaiter);
spin_strategy!(YieldingWaitStrategy, YieldingWaiter);

impl Waiter for BusySpinWaiter {
    #[inline]
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        loop {
            if let Some(outcome) = ready(requested, barrier, shutdown) {
                return outcome;
            }
        }
    }
}

impl Waiter for BusySpinWithSpinLoopHintWaiter {
    #[inline]
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        loop {
            if let Some(outcome) = ready(requested, barrier, shutdown) {
                return outcome;
            }
            hint::spin_loop();
        }
    }
}

impl Waiter for YieldingWaiter {
    fn wait_for(
        &mut self,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &CachePadded<AtomicI64>,
    ) -> WaitOutcome {
        for _ in 0..100 {
            if let Some(outcome) = ready(requested, barrier, shutdown) {
                return outcome;
            }
            hint::spin_loop();
        }
        loop {
            if let Some(outcome) = ready(requested, barrier, shutdown) {
                return outcome;
            }
            thread::yield_now();
        }
    }
}

#[derive(Default)]
struct BlockingInner {
    // Serialize the final readiness check and transition to sleep with wakeups.
    lock: Mutex<()>,
    changed: Condvar,
    signal_needed: AtomicBool,
}

impl BlockingInner {
    fn wake(&self, lite: bool) {
        if lite && !self.signal_needed.swap(false, Ordering::AcqRel) {
            return;
        }
        let _guard = self.lock.lock();
        self.changed.notify_all();
    }

    fn wait(
        &self,
        lite: bool,
        spin_tries: u32,
        requested: Sequence,
        barrier: &impl Barrier,
        shutdown: &AtomicI64,
    ) -> WaitOutcome {
        loop {
            if let Some(outcome) = ready(requested, barrier, shutdown) {
                return outcome;
            }
            for _ in 0..spin_tries {
                hint::spin_loop();
                if let Some(outcome) = ready(requested, barrier, shutdown) {
                    return outcome;
                }
            }

            let mut guard = self.lock.lock();
            if lite {
                // If wake won the race, acquire its publication before the
                // recheck. Otherwise wake sees true and must take this lock.
                self.signal_needed.swap(true, Ordering::AcqRel);
            }
            if let Some(outcome) = ready(requested, barrier, shutdown) {
                return outcome;
            }
            self.changed.wait(&mut guard);
        }
    }
}

macro_rules! blocking_strategy {
    ($(#[$attr:meta])* $strategy:ident, $waiter:ident, $notifier:ident, $lite:literal) => {
        $(#[$attr])*
        #[derive(Clone, Default)]
        pub struct $strategy {
            inner: Arc<BlockingInner>,
            spin_tries: u32,
        }

        impl $strategy {
            /// Spin up to `spin_tries` times before parking. Defaults to zero.
            pub fn with_spin_tries(mut self, spin_tries: u32) -> Self {
                self.spin_tries = spin_tries;
                self
            }
        }

        /// Per-consumer blocking waiter.
        pub struct $waiter {
            strategy: $strategy,
        }

        /// Shared wakeup handle for blocking waiters.
        #[derive(Clone)]
        pub struct $notifier {
            inner: Arc<BlockingInner>,
        }

        impl WaitStrategy for $strategy {
            type Waiter = $waiter;
            type Notifier = $notifier;

            fn new_waiter(&self) -> Self::Waiter {
                $waiter { strategy: self.clone() }
            }

            fn notifier(&self) -> Self::Notifier {
                $notifier { inner: self.inner.clone() }
            }
        }

        impl WakeupNotifier for $notifier {
            fn wake(&self) {
                self.inner.wake($lite);
            }
        }

        impl Waiter for $waiter {
            fn wait_for(&mut self, requested: Sequence, barrier: &impl Barrier, shutdown: &CachePadded<AtomicI64>) -> WaitOutcome {
                self.strategy.inner.wait($lite, self.strategy.spin_tries, requested, barrier, shutdown)
            }
        }
    };
}

blocking_strategy!(
    /// Sleep on a shared condition variable when no progress is possible.
    BlockingWaitStrategy,
    BlockingWaiter,
    BlockingNotifier,
    false
);
blocking_strategy!(
    /// Block like [`BlockingWaitStrategy`], skipping the notifier lock when
    /// no waiter has indicated that it might sleep.
    LiteBlockingWaitStrategy,
    LiteBlockingWaiter,
    LiteBlockingNotifier,
    true
);
