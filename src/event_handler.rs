use crate::Sequence;

/// Processes events on a consumer thread. Any compatible `FnMut` closure is a handler.
pub trait EventHandler<E>: Send {
    /// Called for each published event. `end_of_batch` marks the end of the
    /// contiguous range this consumer observed. It may combine publications.
    /// A waiter or an upstream dependency can also shorten that range.
    /// If you filter events, flush buffered work even when the last event
    /// is filtered out.
    ///
    /// Handle recoverable errors here. A panic that escapes this method on
    /// a managed worker [aborts the entire ring](crate#managed-handler-panics).
    fn on_event(&mut self, event: &E, sequence: Sequence, end_of_batch: bool);
}

/// A handler that forwards events to two handlers in sequence.
#[derive(Debug, Clone, Default)]
pub struct HandlerChain<H1, H2> {
    first: H1,
    second: H2,
}

impl<H1, H2> HandlerChain<H1, H2> {
    /// Create a new chained handler.
    #[inline]
    pub fn new(first: H1, second: H2) -> Self {
        Self { first, second }
    }
}

impl<E, H1, H2> EventHandler<E> for HandlerChain<H1, H2>
where
    H1: EventHandler<E>,
    H2: EventHandler<E>,
{
    #[inline]
    fn on_event(&mut self, event: &E, sequence: Sequence, end_of_batch: bool) {
        self.first.on_event(event, sequence, end_of_batch);
        self.second.on_event(event, sequence, end_of_batch);
    }
}

/// Extension trait for chaining event handlers together.
pub trait EventHandlerChainExt<E>: EventHandler<E> + Sized {
    /// Chain this handler with another handler, invoking both in order.
    #[inline]
    fn chain<H>(self, other: H) -> HandlerChain<Self, H>
    where
        H: EventHandler<E>,
    {
        HandlerChain::new(self, other)
    }
}

impl<E, T> EventHandlerChainExt<E> for T where T: EventHandler<E> + Sized {}

impl<E, F> EventHandler<E> for F
where
    F: FnMut(&E, Sequence, bool) + Send,
{
    #[inline]
    fn on_event(&mut self, event: &E, sequence: Sequence, end_of_batch: bool) {
        (self)(event, sequence, end_of_batch)
    }
}

/// Processes events with state initialized on the consumer thread.
///
/// The handler and initializer cross threads and must be `Send`. The state stays on
/// the consumer thread, so it can contain a type such as [`Rc`](std::rc::Rc).
///
/// ```
/// use disrupt_rs::{BusySpin, Producer, build_single_producer};
/// use std::{cell::Cell, rc::Rc};
///
/// let mut producer = build_single_producer(8, u64::default, BusySpin)
///     .handle_events_and_state_with(
///         |sum: &mut Rc<Cell<u64>>, amount: &u64, _, _| {
///             sum.set(sum.get() + amount);
///             println!("running total = {}", sum.get());
///         },
///         Rc::default,
///     )
///     .build();
///
/// producer.publish(|amount| *amount = 7);
/// producer.publish(|amount| *amount = 5);
/// ```
pub trait EventHandlerWithState<E, S>: Send {
    /// Called for each published event with mutable access to the state.
    ///
    /// Handle recoverable errors here. A panic that escapes this method on
    /// a managed worker [aborts the entire ring](crate#managed-handler-panics).
    fn on_event(&mut self, state: &mut S, event: &E, sequence: Sequence, end_of_batch: bool);
}

impl<E, S, F> EventHandlerWithState<E, S> for F
where
    F: FnMut(&mut S, &E, Sequence, bool) + Send,
{
    #[inline]
    fn on_event(&mut self, state: &mut S, event: &E, sequence: Sequence, end_of_batch: bool) {
        (self)(state, event, sequence, end_of_batch)
    }
}
