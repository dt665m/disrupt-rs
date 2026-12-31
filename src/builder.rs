//! Set up publishers and consumer stages with [`build_single_producer`] or
//! [`build_multi_producer`].

use crate::{
    affinity::checked_core,
    barrier::Barrier,
    consumer::{
        Consumers, MultiConsumerBarrier, MultiConsumerDependentsBarrier, Processor,
        SingleConsumerBarrier, event_poller::EventPoller,
    },
    cursor::Cursor,
    event_handler::{EventHandler, EventHandlerWithState},
    producer::{
        ProducerState,
        multi::{MultiProducer, MultiProducerBarrier},
        single::{SingleProducer, SingleProducerBarrier},
    },
    ringbuffer::RingBuffer,
    sequence::GatedSequence,
    wait_strategies::WaitStrategy,
};
use core_affinity::CoreId;
use std::{marker::PhantomData, sync::Arc};

/// No consumers in the current stage.
pub struct NC;
/// One consumer in the current stage.
pub struct SC;
/// Multiple consumers in the current stage.
pub struct MC;

/// Start a ring with a single publisher. `size` must be a power of two.
/// The factory initializes each slot once.
///
/// ```
/// use disrupt_rs::{build_single_producer, BusySpin, Producer};
///
/// let mut producer = build_single_producer(8, || 0, BusySpin)
///     .handle_events_with(|value: &i32, _, _| assert_eq!(*value, 42))
///     .build();
/// producer.publish(|value| *value = 42);
/// ```
pub fn build_single_producer<E, W, F>(
    size: usize,
    event_factory: F,
    wait_strategy: W,
) -> single::SPBuilder<NC, E, W, SingleProducerBarrier>
where
    F: FnMut() -> E,
    E: Send + Sync + 'static,
    W: WaitStrategy,
{
    let barrier = Arc::new(SingleProducerBarrier {
        cursor: Cursor::new(),
    });
    single::SPBuilder::new(Pipeline::new(size, event_factory, wait_strategy), barrier)
}

/// Start a ring with cloneable publishers. `size` must be a power of two
/// and at least 64. Events are delivered in claim order across all handles.
///
/// ```
/// use disrupt_rs::{build_multi_producer, BusySpin, Producer};
///
/// let (mut reader, builder) = build_multi_producer(64, || 0, BusySpin).event_poller();
/// let mut first = builder.build();
/// let mut second = first.clone();
/// first.publish(|e| *e = 1);
/// second.publish(|e| *e = 2);
/// assert_eq!(reader.poll().unwrap().len(), 2);
/// ```
pub fn build_multi_producer<E, W, F>(
    size: usize,
    event_factory: F,
    wait_strategy: W,
) -> multi::MPBuilder<NC, E, W, MultiProducerBarrier>
where
    F: FnMut() -> E,
    E: Send + Sync + 'static,
    W: WaitStrategy,
{
    assert!(
        size >= 64,
        "Multi Producer Disruptor must have a size of minimum 64 slots."
    );
    let pipeline = Pipeline::new(size, event_factory, wait_strategy);
    multi::MPBuilder::new(pipeline, Arc::new(MultiProducerBarrier::new(size)))
}

/// Configure the next managed consumer. Each setting is used once.
pub trait ProcessorSettings<E, W: WaitStrategy>: Sized {
    #[doc(hidden)]
    fn shared(&mut self) -> &mut Shared<E, W>;

    /// Pin the next processor to an available CPU. Panics if the ID is
    /// unavailable. Failure to set affinity on the worker is reported to stderr.
    fn pin_at_core(mut self, id: usize) -> Self {
        self.shared().affinity = Some(checked_core(id));
        self
    }

    /// Set the next processor thread's name.
    fn thread_name(mut self, name: &'static str) -> Self {
        self.shared().name = Some(name);
        self
    }
}

// Public callers can swap two Shared values through ProcessorSettings.
// Keep the ring, cursors, and notification state in the private pipeline.
#[doc(hidden)]
pub struct Shared<E, W: WaitStrategy> {
    affinity: Option<CoreId>,
    name: Option<&'static str>,
    marker: PhantomData<(Arc<RingBuffer<E>>, W, W::Notifier)>,
}

struct Pipeline<E, W: WaitStrategy> {
    ring: Arc<RingBuffer<E>>,
    consumers: Consumers<W::Notifier>,
    cursors: Vec<Arc<Cursor>>,
    strategy: W,
    settings: Shared<E, W>,
    unnamed: usize,
}

impl<E: Send + Sync + 'static, W: WaitStrategy> Pipeline<E, W> {
    fn new(size: usize, factory: impl FnMut() -> E, strategy: W) -> Self {
        Self {
            ring: Arc::new(RingBuffer::new(size, factory)),
            consumers: Consumers::new(strategy.notifier()),
            cursors: Vec::new(),
            strategy,
            settings: Shared {
                affinity: None,
                name: None,
                marker: PhantomData,
            },
            unnamed: 0,
        }
    }

    fn add_handler<B: Barrier + 'static, S>(
        &mut self,
        barrier: Arc<B>,
        handler: impl EventHandlerWithState<E, S> + 'static,
        initialize: impl FnOnce() -> S + Send + 'static,
    ) {
        let processor = Processor {
            ring: self.ring.clone(),
            barrier,
            strategy: self.strategy.clone(),
            affinity: self.settings.affinity.take(),
            name: self
                .settings
                .name
                .take()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    self.unnamed += 1;
                    format!("processor-{}", self.unnamed)
                }),
        };
        self.cursors
            .push(processor.start(&mut self.consumers, handler, initialize));
    }

    fn add_poller<B>(&mut self, barrier: Arc<B>) -> EventPoller<E, B, W::Notifier> {
        let cursor = Arc::new(Cursor::new());
        self.cursors.push(cursor.clone());
        EventPoller {
            ring_buffer: self.ring.clone(),
            dependent_barrier: barrier,
            shutdown_at_sequence: self.consumers.shutdown.clone(),
            cursor,
            notifier: self.consumers.notifier.clone(),
        }
    }

    fn single(&mut self) -> SingleConsumerBarrier {
        SingleConsumerBarrier(self.cursors.pop().expect("single consumer stage"))
    }

    fn multiple(&mut self) -> MultiConsumerBarrier {
        MultiConsumerBarrier(std::mem::take(&mut self.cursors))
    }
}

type Gates<W, const N: usize> = [GatedSequence<<W as WaitStrategy>::Notifier>; N];
type Poller<E, B, W> = EventPoller<E, B, <W as WaitStrategy>::Notifier>;

// Emit the same inherent API for each transition, preserving the two nominal
// builder types and the concrete barrier types used in downstream signatures.
macro_rules! add_consumer {
    ($builder:ident, $from:ty => $to:ty) => {
        impl<E: Send + Sync + 'static, W: WaitStrategy, B: Barrier + 'static>
            $builder<$from, E, W, B>
        {
            /// Add a poller driven by the caller.
            pub fn event_poller(mut self) -> (Poller<E, B, W>, $builder<$to, E, W, B>) {
                let poller = self.pipeline.add_poller(self.dependent.clone());
                (poller, self.next())
            }

            /// Start a managed consumer in this stage.
            ///
            /// A panic that escapes the handler [aborts the entire ring](crate#managed-handler-panics).
            pub fn handle_events_with<H: EventHandler<E> + 'static>(
                self,
                handler: H,
            ) -> $builder<$to, E, W, B> {
                self.handle_events_and_state_with(
                    |handler: &mut H, event: &E, sequence, end| {
                        handler.on_event(event, sequence, end)
                    },
                    move || handler,
                )
            }

            /// Initialize state on the worker thread, allowing [thread-local state](EventHandlerWithState)
            /// that does not implement `Send`.
            ///
            /// A panic that escapes the initializer or handler
            /// [aborts the entire ring](crate#managed-handler-panics).
            pub fn handle_events_and_state_with<H, S, F>(
                mut self,
                handler: H,
                initialize: F,
            ) -> $builder<$to, E, W, B>
            where
                H: EventHandlerWithState<E, S> + 'static,
                F: FnOnce() -> S + Send + 'static,
            {
                self.pipeline
                    .add_handler(self.dependent.clone(), handler, initialize);
                self.next()
            }
        }
    };
}

macro_rules! gated_stage {
    ($builder:ident, $state:ty) => {
        impl<E: Send + Sync + 'static, W: WaitStrategy, B: Barrier + 'static>
            $builder<$state, E, W, B>
        {
            /// Start a stage that also waits for each gate created by [`new_gates`](Self::new_gates).
            pub fn and_then_with_dependents(
                mut self,
                gates: &[GatedSequence<W::Notifier>],
            ) -> $builder<NC, E, W, MultiConsumerDependentsBarrier> {
                let consumers = self.pipeline.multiple();
                self.after(MultiConsumerDependentsBarrier {
                    consumers,
                    gates: gates.iter().map(|gate| gate.inner.clone()).collect(),
                })
            }
        }
    };
}

macro_rules! complete_stage {
    ($builder:ident, $producer:ident, $state:ty, $barrier:ty, $take:ident) => {
        impl<E: Send + Sync + 'static, W: WaitStrategy, B: Barrier + 'static>
            $builder<$state, E, W, B>
        {
            /// Start a stage that waits for every consumer in the current stage.
            pub fn and_then(mut self) -> $builder<NC, E, W, $barrier> {
                let barrier = self.pipeline.$take();
                self.after(barrier)
            }

            /// Finish the consumer graph and return a publisher.
            pub fn build(mut self) -> $producer<E, $barrier, W> {
                $producer::new(ProducerState {
                    consumer_barrier: self.pipeline.$take(),
                    ring: self.pipeline.ring,
                    barrier: self.publisher,
                    consumers: self.pipeline.consumers,
                })
            }
        }
    };
}

macro_rules! builder {
    ($builder:ident, $producer:ident, $barrier:ty) => {
        /// Configures one stage of the consumer graph.
        pub struct $builder<State, E, W: WaitStrategy, B> {
            state: PhantomData<State>,
            pipeline: Pipeline<E, W>,
            publisher: Arc<$barrier>,
            dependent: Arc<B>,
        }

        impl<S, E, W: WaitStrategy, B> ProcessorSettings<E, W> for $builder<S, E, W, B> {
            fn shared(&mut self) -> &mut Shared<E, W> {
                &mut self.pipeline.settings
            }
        }

        impl<E, W: WaitStrategy> $builder<NC, E, W, $barrier> {
            pub(super) fn new(pipeline: Pipeline<E, W>, publisher: Arc<$barrier>) -> Self {
                Self { state: PhantomData, pipeline, dependent: publisher.clone(), publisher }
            }
        }

        impl<S, E: Send + Sync + 'static, W: WaitStrategy, B: Barrier + 'static> $builder<S, E, W, B> {
            /// Create external gates tied to this ring's wakeup notifier.
            /// Pass these gates to `and_then_with_dependents` on the same builder.
            pub fn new_gates<const N: usize>(self) -> (Self, Gates<W, N>) {
                let gates = std::array::from_fn(|_| GatedSequence::new(self.pipeline.consumers.notifier.clone()));
                (self, gates)
            }

            fn next<T>(self) -> $builder<T, E, W, B> {
                $builder { state: PhantomData, pipeline: self.pipeline, publisher: self.publisher, dependent: self.dependent }
            }

            fn after<D>(self, barrier: D) -> $builder<NC, E, W, D> {
                $builder { state: PhantomData, pipeline: self.pipeline, publisher: self.publisher, dependent: Arc::new(barrier) }
            }
        }

        add_consumer!($builder, NC => SC);
        add_consumer!($builder, SC => MC);
        add_consumer!($builder, MC => MC);
        complete_stage!($builder, $producer, SC, SingleConsumerBarrier, single);
        complete_stage!($builder, $producer, MC, MultiConsumerBarrier, multiple);
        gated_stage!($builder, MC);
    };
}

/// Builder returned by [`build_single_producer`].
pub mod single {
    use super::*;
    builder!(SPBuilder, SingleProducer, SingleProducerBarrier);
    gated_stage!(SPBuilder, SC);
}

/// Builder returned by [`build_multi_producer`].
pub mod multi {
    use super::*;
    builder!(MPBuilder, MultiProducer, MultiProducerBarrier);
}
