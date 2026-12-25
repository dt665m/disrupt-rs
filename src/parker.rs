//! Parking for the blocking wait strategies: a waker only wakes threads that can make progress.
//!
//! Every sleeping thread leaves a pointer to its own readiness condition in the `parking_lot_core`
//! queue. A waker evaluates the conditions while it holds the queue lock and unparks only the
//! threads whose condition holds. On top of that, [`Parker::armed`] records which sequences the
//! sleepers depend on, so advancing a sequence nobody sleeps on costs one fence and one load.
//!
//! # No lost wakeups
//!
//! A sleeper arms, fences, then reads the sequences it depends on. A waker stores its sequence,
//! fences, then reads `armed`. Both fences are `SeqCst`, so they are totally ordered:
//! * sleeper first: the waker sees `armed` and takes the queue lock, or
//! * waker first: the sleeper sees the new sequence and does not sleep.
//!
//! Without the fences both sides may read the old value (store-load reordering) and the sleeper
//! would miss the wakeup.
//!
//! # Waking many threads
//!
//! Unparking a thread is a system call. To keep it cheap to publish to many sleepers, a scan
//! unparks at most [`MAX_UNPARKED`] ready threads. If more are ready, the woken threads scan before
//! they do anything else. So whenever a sleeper is ready, some runnable thread is about to scan.
//! Sleepers with a barrier from outside this crate are not covered by that limit: every scan wakes
//! all of them (see [`Parker::sleep_until_scan`]).

use crossbeam_utils::CachePadded;
use parking_lot_core::{
    park, unpark_filter, FilterOp, ParkResult, ParkToken, UnparkResult, UnparkToken,
    DEFAULT_UNPARK_TOKEN,
};
use std::{
    cell::Cell,
    mem, process, ptr,
    sync::atomic::{fence, AtomicU64, Ordering},
};

/// Ready threads unparked per scan. More than one, so that the wakeups spread like a tree.
const MAX_UNPARKED: usize = 2;

/// Tells a woken thread to scan because more sleepers are ready.
const KEEP_WAKING: UnparkToken = UnparkToken(1);

/// A set of sequences (cursors, gates), stored as a 64 bit filter: distinct sequences can share a
/// bit, which costs an unneeded scan but never loses a wakeup.
///
/// Public only because it appears in hidden trait methods. The module is private, so other crates
/// cannot name this type and hence cannot implement those methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sources(u64);

impl Sources {
    /// Every possible source.
    const ALL: Self = Self(!0);
    /// Set by every sleeper and never produced by [`Sources::of`].
    const ANY_SLEEPER: Self = Self(1 << 63);

    pub(crate) const fn empty() -> Self {
        Self(0)
    }

    /// The set with just `sequence`, identified by its address. Both sides must pass the same object.
    #[inline]
    pub(crate) fn of<T>(sequence: &T) -> Self {
        let address = ptr::from_ref(sequence).addr() as u64;
        let hash = address.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
        Self(1 << (hash % 63))
    }

    #[inline]
    pub(crate) fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

/// What a sleeping thread shares with its wakers. Lives on the stack of the sleeping thread.
struct Sleeper<'a> {
    sources: Sources,
    /// `None`: wake on every scan.
    ready: Option<&'a (dyn Fn() -> bool + Sync)>,
}

/// Aborts if dropped, i.e. if a callback unwinds while the queue lock is held. The lock has no
/// unwind support: it would stay locked and removed sleepers would never be unparked.
struct AbortOnUnwind;

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        process::abort();
    }
}

#[inline]
fn abort_on_unwind<T>(f: impl FnOnce() -> T) -> T {
    let guard = AbortOnUnwind;
    let result = f();
    mem::forget(guard);
    result
}

/// Queue of sleeping threads, shared by all waiters and notifiers of one wait strategy.
#[derive(Default)]
pub(crate) struct Parker {
    /// Union of the sources of all sleepers. May hold too many bits, never too few. Written only
    /// under the queue lock, so plain load/store pairs cannot lose the bits of another thread and
    /// `Relaxed` is enough (writes are ordered by the lock, readers by the fences above).
    armed: CachePadded<AtomicU64>,
    /// Number of scans. Accessed only under the queue lock, hence `Relaxed`.
    pub(crate) scans: AtomicU64,
    /// Number of times a sleeping thread was woken.
    #[cfg(test)]
    unparked: AtomicU64,
    /// Highest number of threads woken by one scan, without those from `sleep_until_scan`.
    #[cfg(test)]
    max_unparked: AtomicU64,
}

impl Parker {
    /// Key of our queue. It is the address of a field inside our own allocation, which no other
    /// user of `parking_lot_core` may use. Everybody who parks or unparks borrows `self`, so the
    /// address cannot be reused while a thread is queued. Unrelated keys can share the bucket (and
    /// its lock), but `unpark_filter` only shows us threads with our own key.
    fn key(&self) -> usize {
        ptr::from_ref(&self.armed).addr()
    }

    /// Wake all sleepers whose condition holds. Call after the store that may have changed it.
    #[inline]
    pub(crate) fn wake(&self) {
        self.wake_from(Sources::ALL);
    }

    /// Like [`Parker::wake`], if only the sequences in `sources` have changed.
    #[inline]
    pub(crate) fn wake_from(&self, sources: Sources) {
        // Orders the caller's store (of any ordering) before the load. See the module docs.
        fence(Ordering::SeqCst);
        if Sources(self.armed.load(Ordering::Relaxed)).intersects(sources) {
            self.scan();
        }
    }

    /// Makes sure that every sleeper whose condition holds gets unparked, by us or by the threads we
    /// unpark.
    #[cold]
    fn scan(&self) {
        let remaining = Cell::new(Sources::empty());
        let unparked = Cell::new(0);
        let more_ready = Cell::new(false);
        let filter = |token: ParkToken| {
            // SAFETY: Only `sleep_until` and `sleep_until_scan` park on our key, with the exposed
            // address of a `Sleeper` on the stack of the parked thread as token. That thread is
            // still in the queue. It can only return from `park` after it was removed from the
            // queue, which takes the queue lock that we hold (there are no timeouts, and nobody
            // else knows our key to unpark or requeue it). So the sleeper and all it borrows are
            // alive during this call. Both threads only use shared references, and `ready` is
            // `Sync`.
            let sleeper = unsafe { &*ptr::with_exposed_provenance::<Sleeper<'_>>(token.0) };
            let Some(ready) = sleeper.ready else {
                // Not counted: it may go back to sleep at once, and waking such threads again and
                // again would never end. `KEEP_WAKING` must imply that somebody makes progress.
                return FilterOp::Unpark;
            };
            if !abort_on_unwind(ready) {
                remaining.set(remaining.get().union(sleeper.sources));
                return FilterOp::Skip;
            }
            if unparked.get() == MAX_UNPARKED {
                more_ready.set(true);
                return FilterOp::Stop;
            }
            unparked.set(unparked.get() + 1);
            FilterOp::Unpark
        };
        let before_unlock = |_: UnparkResult| {
            let scans = self.scans.load(Ordering::Relaxed);
            self.scans.store(scans.wrapping_add(1), Ordering::Relaxed);
            if more_ready.get() {
                // We have not seen all sleepers, so leave `armed` as it is.
                return KEEP_WAKING;
            }
            self.armed.store(remaining.get().0, Ordering::Relaxed);
            DEFAULT_UNPARK_TOKEN
        };
        // SAFETY: The key is ours (see `key`). Neither callback unwinds, and neither calls into
        // `parking_lot`: `ready` does not by the contract of `sleep_until`.
        let _result = unsafe { unpark_filter(self.key(), filter, before_unlock) };
        #[cfg(test)]
        {
            let all = _result.unparked_threads as u64;
            self.unparked.fetch_add(all, Ordering::Relaxed);
            let counted = unparked.get() as u64;
            self.max_unparked.fetch_max(counted, Ordering::Relaxed);
        }
    }

    /// Sleep until `ready` holds. It must depend only on `sources` and on state whose writers call
    /// [`Parker::wake`]. May also return early, so callers must check again.
    ///
    /// `ready` runs on this thread and on waking threads, always under the queue lock.
    ///
    /// # Safety
    ///
    /// `ready` must not call into `parking_lot` or `parking_lot_core` (nor into this parker): the
    /// queue lock is not reentrant and is shared with unrelated locks. If it panics the process
    /// aborts.
    pub(crate) unsafe fn sleep_until(&self, sources: Sources, ready: impl Fn() -> bool + Sync) {
        let sources = sources.union(Sources::ANY_SLEEPER);
        let must_sleep = || {
            let before = self.armed.load(Ordering::Relaxed);
            self.armed.store(before | sources.0, Ordering::Relaxed);
            // Orders the store before the loads in `ready`. See the module docs.
            fence(Ordering::SeqCst);
            if abort_on_unwind(&ready) {
                // Not going to sleep. We still hold the lock, so nobody has changed `armed`.
                self.armed.store(before, Ordering::Relaxed);
                return false;
            }
            true
        };
        let sleeper = Sleeper {
            sources,
            ready: Some(&ready),
        };
        // SAFETY: `must_sleep` does not unwind and, by our contract, does not call into
        // `parking_lot`.
        unsafe { self.park(&sleeper, must_sleep) };
    }

    /// Like [`Parker::sleep_until`] for a condition we know nothing about: it runs only on this
    /// thread and without the lock, so it may panic, lock or call [`Parker::wake`]. The price is
    /// that every scan wakes this thread, whether or not the condition holds.
    pub(crate) fn sleep_until_scan(&self, ready: impl Fn() -> bool) {
        let sleeper = Sleeper {
            sources: Sources::ALL,
            ready: None,
        };
        let seen = Cell::new(0);
        // Announce that we are about to sleep. This needs the queue lock but no place in the queue.
        // SAFETY: The callback does not unwind or call into `parking_lot`.
        unsafe {
            self.park(&sleeper, || {
                self.armed.store(Sources::ALL.0, Ordering::Relaxed);
                seen.set(self.scans.load(Ordering::Relaxed));
                false
            });
        }
        // Orders the store to `armed` before the loads in `ready`. See the module docs.
        fence(Ordering::SeqCst);
        if ready() {
            return;
        }
        // A waker that `ready` missed saw `armed` and scans. If it already has, `scans` changed and
        // we do not sleep; if not, it will find us in the queue. Only a scan can
        // take our bits out of `armed`.
        // SAFETY: As above.
        unsafe {
            self.park(&sleeper, || {
                self.scans.load(Ordering::Relaxed) == seen.get()
            })
        };
    }

    /// Join the queue and sleep until a scan removes us, unless `must_sleep` returns false.
    ///
    /// # Safety
    ///
    /// `must_sleep` runs under the queue lock. It must not unwind or call into `parking_lot`.
    unsafe fn park(&self, sleeper: &Sleeper<'_>, must_sleep: impl FnOnce() -> bool) {
        let token = ParkToken(ptr::from_ref(sleeper).expose_provenance());
        // SAFETY: The key is ours (see `key`), `must_sleep` is covered by our contract, the other
        // callbacks do nothing (`timed_out` is never called without a timeout). `sleeper` is
        // borrowed until `park` returns, which is what `scan` relies on.
        let result = unsafe { park(self.key(), must_sleep, || {}, |_, _| {}, token, None) };
        if result == ParkResult::Unparked(KEEP_WAKING) {
            self.scan();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{atomic::AtomicBool, mpsc, Arc},
        thread,
        time::{Duration, Instant},
    };

    /// Two values that do not share a bit.
    fn distinct() -> (Box<[u64; 64]>, usize) {
        let values = Box::new([0; 64]);
        let other = (1..64)
            .find(|&i| Sources::of(&values[i]) != Sources::of(&values[0]))
            .unwrap();
        (values, other)
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(20), "timeout: {what}");
            thread::yield_now();
        }
    }

    #[test]
    fn wakes_only_ready_sleepers_and_scans_only_for_their_sources() {
        let (values, other) = distinct();
        let (a, b) = (Sources::of(&values[0]), Sources::of(&values[other]));
        let parker = Arc::new(Parker::default());
        let flags: Arc<[AtomicBool; 2]> = Default::default();
        let (tx, rx) = mpsc::channel();
        let sleepers: Vec<_> = (0..2)
            .map(|i| {
                let (parker, flags, tx) = (parker.clone(), flags.clone(), tx.clone());
                thread::spawn(move || {
                    // SAFETY: The condition is a plain load.
                    unsafe { parker.sleep_until(a, || flags[i].load(Ordering::Relaxed)) };
                    tx.send((i, flags[i].load(Ordering::Relaxed))).unwrap();
                })
            })
            .collect();
        wait_until("sleepers are queued", || queued(&parker) == 2);
        assert!(parker.is_armed());

        // Nobody depends on `b`: not even a scan.
        parker.wake_from(b);
        assert_eq!(parker.scans.load(Ordering::SeqCst), 0);

        // Nobody is ready.
        parker.wake_from(a);
        assert_eq!(parker.scans.load(Ordering::SeqCst), 1);
        assert_eq!(parker.unparked.load(Ordering::SeqCst), 0);
        assert_eq!(queued(&parker), 2);

        // Only the second one is ready.
        flags[1].store(true, Ordering::Relaxed);
        parker.wake_from(a);
        assert_eq!(rx.recv_timeout(Duration::from_secs(20)), Ok((1, true)));
        assert_eq!(queued(&parker), 1);
        assert!(parker.is_armed());

        // An unspecific wake reaches everybody.
        flags[0].store(true, Ordering::Relaxed);
        parker.wake();
        assert_eq!(rx.recv_timeout(Duration::from_secs(20)), Ok((0, true)));
        assert!(!parker.is_armed());
        assert_eq!(parker.scans.load(Ordering::SeqCst), 3);
        sleepers.into_iter().for_each(|s| s.join().unwrap());
        assert_eq!(parker.unparked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn one_scan_wakes_few_threads_and_they_wake_the_rest() {
        let shared = Arc::new((Parker::default(), AtomicU64::new(0)));
        let sleepers = if cfg!(miri) { 5 } else { 16 };
        let (tx, rx) = mpsc::channel();
        for i in 0..sleepers {
            let (shared, tx) = (shared.clone(), tx.clone());
            thread::spawn(move || {
                let (parker, value) = &*shared;
                let ready = || value.load(Ordering::Relaxed) == 1;
                if i % 4 == 3 {
                    while !ready() {
                        parker.sleep_until_scan(ready);
                    }
                } else {
                    // SAFETY: The condition is a plain load.
                    unsafe { parker.sleep_until(Sources::of(value), ready) };
                    assert!(ready());
                }
                tx.send(()).unwrap();
            });
        }
        let (parker, value) = &*shared;
        wait_until("sleepers are queued", || queued(parker) == sleepers);
        value.store(1, Ordering::Relaxed);
        parker.wake_from(Sources::of(value));
        for _ in 0..sleepers {
            rx.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        assert_eq!(parker.unparked.load(Ordering::SeqCst), sleepers as u64);
        assert_eq!(
            parker.max_unparked.load(Ordering::SeqCst),
            MAX_UNPARKED as u64
        );
        assert!(!parker.is_armed());
    }

    #[test]
    fn sleepers_with_unknown_conditions_do_not_wake_each_other_for_ever() {
        let shared = Arc::new((Parker::default(), AtomicBool::new(false)));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let shared = shared.clone();
                thread::spawn(move || {
                    while !shared.1.load(Ordering::Relaxed) {
                        shared
                            .0
                            .sleep_until_scan(|| shared.1.load(Ordering::Relaxed));
                    }
                })
            })
            .collect();
        let (parker, stop) = &*shared;
        wait_until("sleepers are queued", || queued(parker) == 6);
        parker.wake();
        wait_until("sleepers are back", || queued(parker) == 6);
        assert_eq!(parker.scans.load(Ordering::SeqCst), 1);
        assert_eq!(parker.unparked.load(Ordering::SeqCst), 6);
        stop.store(true, Ordering::Relaxed);
        parker.wake();
        threads.into_iter().for_each(|t| t.join().unwrap());
    }

    #[test]
    fn does_not_stay_armed_when_ready_before_sleeping() {
        let parker = Parker::default();
        // SAFETY: The condition does nothing.
        unsafe { parker.sleep_until(Sources::ALL, || true) };
        assert!(!parker.is_armed());
    }

    #[test]
    fn scan_between_announcement_and_sleep_is_not_lost() {
        let parker = Parker::default();
        // The wakeup arrives after the condition was found false. Must not sleep.
        parker.sleep_until_scan(|| {
            parker.wake();
            false
        });
        assert_eq!(parker.unparked.load(Ordering::SeqCst), 0);
    }

    /// Two threads take turns. Each publishes with `Relaxed` right when the other falls asleep, so
    /// one missed wakeup stops both. Without the fences Miri finds that within a few seeds
    /// (`MIRIFLAGS=-Zmiri-many-seeds`); real hardware needs far more rounds.
    fn take_turns(
        sleep: impl Fn(&Parker, Sources, &(dyn Fn() -> bool + Sync)) + Copy + Send + 'static,
    ) {
        let shared = Arc::new((Parker::default(), AtomicU64::new(0)));
        let rounds = if cfg!(miri) { 40 } else { 20_000 };
        let deadline = Instant::now() + Duration::from_millis(500);
        let (tx, rx) = mpsc::channel();
        for me in 0..2 {
            let (shared, tx) = (shared.clone(), tx.clone());
            thread::spawn(move || {
                let (parker, turn) = &*shared;
                let source = Sources::of(turn);
                for round in 0..rounds {
                    let my_turn = || turn.load(Ordering::Relaxed) >= 2 * round + me;
                    while !my_turn() {
                        sleep(parker, source, &my_turn);
                    }
                    if !cfg!(miri) && Instant::now() > deadline {
                        turn.store(u64::MAX, Ordering::Relaxed); // Everybody may finish.
                        parker.wake_from(source);
                        break;
                    }
                    turn.fetch_max(2 * round + me + 1, Ordering::Relaxed);
                    parker.wake_from(source);
                }
                tx.send(()).unwrap();
            });
        }
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(20))
                .expect("a wakeup was lost");
        }
    }

    #[test]
    fn publish_racing_with_sleep_until_is_not_lost() {
        // SAFETY: `take_turns` passes a condition that only loads an atomic.
        take_turns(|parker, sources, ready| unsafe { parker.sleep_until(sources, ready) });
    }

    #[test]
    fn publish_racing_with_sleep_until_scan_is_not_lost() {
        take_turns(|parker, _, ready| parker.sleep_until_scan(ready));
    }

    /// Number of threads in the queue of `parker`.
    fn queued(parker: &Parker) -> usize {
        let mut n = 0;
        // SAFETY: Our key, and the callbacks do nothing but count.
        unsafe {
            let count = |_| {
                n += 1;
                FilterOp::Skip
            };
            unpark_filter(parker.key(), count, |_| DEFAULT_UNPARK_TOKEN);
        }
        n
    }
}
