//! Bounded, in-place event publication between threads.
//!
//! Choose [`build_single_producer`] for one writer or [`build_multi_producer`]
//! for cloneable writers. Both preallocate a power-of-two ring and reuse its
//! slots. [`Producer`] updates an event in place before making it visible.
//!
//! Each consumer sees every event. Handlers in the same stage run concurrently.
//! Call `and_then` to wait for all consumers in that stage, or
//! `and_then_with_dependents` to also wait for external [gates](GatedSequence).
//! A stage can mix [managed handlers](EventHandler), [thread-local state](EventHandlerWithState)
//! and [caller-driven pollers](EventPoller).
//!
//! ```
//! use disrupt_rs::{build_single_producer, BlockingWaitStrategy, Producer};
//! use std::sync::mpsc;
//!
//! let (tx, rx) = mpsc::channel();
//! let mut producer = build_single_producer(8, || 0, BlockingWaitStrategy::default())
//!     .handle_events_with(|value: &i64, seq, _| assert_eq!(*value, seq * 2))
//!     .and_then()
//!     .handle_events_with(move |value: &i64, _, _| tx.send(*value).unwrap())
//!     .build();
//! for i in 0..12 {
//!     producer.publish(|value| *value = i * 2);
//! }
//! drop(producer);
//! assert!(rx.iter().eq((0..12).map(|i| i * 2)));
//! ```
//!
//! # Backpressure and shutdown
//!
//! Producers cannot reuse slots until the slowest terminal consumer releases
//! them. Use [`Producer::try_publish`] or [`Producer::try_batch_publish`] to
//! handle a full ring without spinning. For blocking calls, a single producer
//! can [tune how long it polls before issuing spin hints](SingleProducer::with_unhinted_retries).
//!
//! Drop the last producer outside this ring's managed workers. It signals
//! shutdown and joins those workers after they drain. If they depend on a
//! poller or gate, keep driving that dependency until they finish.
//! A terminal poller may drain after the last producer drops and then returns
//! [`Polling::Shutdown`]. Dropping a poller leaves its cursor in the graph.
//! If a poller cannot make further progress, call [`EventPoller::abort`] to
//! wake the ring and cancel the drain. A write-ahead log must keep its
//! [durability gate](GatedSequence) at the last committed transaction.
//!
//! # Managed handler panics
//!
//! Handle recoverable errors inside [`EventHandler::on_event`] or
//! [`EventHandlerWithState::on_event`]. Returning normally lets the worker
//! count the event as processed. If a panic unwinds out of a handler or its
//! state initializer, the entire ring aborts. The library cannot determine
//! which side effects completed, so it never retries the failed callback.
//!
//! Other consumers may finish their current batch, but the ring may stop
//! before it drains. Once they observe the abort, pollers return
//! [`Polling::Shutdown`] and nonempty publishes panic, including
//! [`Producer::try_publish`] and [`Producer::try_batch_publish`]. Dropping the
//! last producer propagates a worker panic after joining the workers unless
//! the dropping thread is already unwinding.
//!
//! To resume processing, build a new ring and restore your application from
//! a known good state.

#![deny(rustdoc::broken_intra_doc_links)]
#![warn(missing_docs)]

/// The type for Sequence numbers in the Ring Buffer ([`i64`]).
pub type Sequence = i64;

mod affinity;
mod barrier;
pub mod builder;
mod consumer;
mod cursor;
mod event_handler;
mod producer;
mod ringbuffer;
mod sequence;
pub mod wait_strategies;

pub use crate::barrier::Barrier;
pub use crate::builder::{ProcessorSettings, build_multi_producer, build_single_producer};
pub use crate::consumer::event_poller::{EventGuard, EventIter, EventPoller, Polling};
pub use crate::consumer::{
    MultiConsumerBarrier, MultiConsumerDependentsBarrier, SingleConsumerBarrier,
};
pub use crate::event_handler::{
    EventHandler, EventHandlerChainExt, EventHandlerWithState, HandlerChain,
};
pub use crate::producer::{MissingFreeSlots, Producer, RingBufferFull};
pub use crate::producer::{
    multi::{MultiProducer, MultiProducerBarrier},
    single::{SingleProducer, SingleProducerBarrier},
};
pub use crate::sequence::GatedSequence;
pub use crate::wait_strategies::{
    BlockingWaitStrategy, BusySpin, BusySpinWithSpinLoopHint, LiteBlockingWaitStrategy,
    YieldingWaitStrategy,
};
