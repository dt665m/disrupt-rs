# disrupt-rs

Low latency inter-thread communication via a ring buffer, inspired by the LMAX Disruptor.

## Quickstart

Version 2 requires Rust 1.95 or newer. Add this dependency to `Cargo.toml`.

```toml
disrupt-rs = "2.0.0"
```

### Managed threads

Use a power-of-two capacity. For multiple publishing threads, use `build_multi_producer` with at least 64 slots and clone the producer for each writer.

Multi-producer rings use eight bytes of publication metadata per slot. One release store publishes a whole batch. Readers stop at the first unfinished claim, even if later writers have finished.

With multiple producers, a blocking single-event publisher can reserve a sequence before its slot is free. It waits for all required readers before updating the slot. Queued reservations can leave less room for batches and immediate calls. The ring preserves claim order and makes no fairness guarantee between writers.

With one producer, `publish` and `batch_publish` wait for every reader to release the slots they need. If there is too little space, `try_publish` and `try_batch_publish` return immediately without calling the update. If an update panics, the single producer can retry the unpublished range. Overwrite any partial changes when retrying.

```rust
use disrupt_rs::{BusySpin, Producer, Sequence, build_single_producer};

let mut producer = build_single_producer(8, u64::default, BusySpin)
    .handle_events_with(|value: &u64, sequence: Sequence, _| {
        println!("{sequence} = {value}");
    })
    .build();

for value in 1..=10 {
    producer.publish(|slot| *slot = value);
}
```

When a single producer needs more space, it retries 32 times before issuing a CPU spin hint on each subsequent failed check. Use `.build().with_unhinted_retries(0)` to hint immediately, or pass a different retry count. This setting affects only `publish` and `batch_publish`. The producer keeps spinning even when it issues hints.

During normal shutdown, dropping the last producer waits for managed handlers to drain. Keep any pollers or external gates they depend on running until the handlers finish.

#### Managed handler panics

Handle recoverable errors inside the callback. Return normally only when the worker can count the event as processed. If a panic unwinds out of a managed handler or its state initializer, the entire ring aborts. The library cannot tell which side effects completed, so it never retries the failed callback.

Other consumers may finish work already in progress, but the ring may stop before it drains. Once they observe the abort, pollers return `Polling::Shutdown` and nonempty publishes panic, including `try_publish` and `try_batch_publish`. Dropping the last producer propagates the worker panic unless the dropping thread is already unwinding.

To resume processing, build a new ring and restore your application from a known good state.

### Event poller

```rust
use disrupt_rs::{BusySpin, Polling, Producer, build_single_producer};

let (mut poller, builder) = build_single_producer(8, u64::default, BusySpin).event_poller();
let mut producer = builder.build();

producer.publish(|slot| *slot = 42);
drop(producer);

loop {
    match poller.poll() {
        Ok(mut events) => {
            for (sequence, value) in &mut events {
                println!("{sequence} = {value}");
            }
        }
        Err(Polling::NoEvents) => std::thread::yield_now(),
        Err(Polling::Shutdown) => break,
    }
}
```

Dropping the guard releases the whole batch, including unread events. Use `poll_take(n)` to limit the batch size. Use `events.next()` for one event or `events.iter()` for iterator adapters such as `map` and `take`. Keep the guard alive while using the borrowed events.

When upgrading from 1.x, change `(&mut events).map(...)` to `events.iter().map(...)`. The iterator now keeps the guard borrowed while event references are in use. Existing `for ... in &mut events` loops still work.

#### When a write-ahead log fails

For a write-ahead log (WAL) such as Betex's, create a [durability gate](examples/event_poller_dependency_gate.rs) with `new_gates` and attach downstream handlers with `and_then_with_dependents`. They must wait for both the poller and the gate. Advance the gate only after a successful commit, using the ring sequence of the last complete transaction.

Inside the polling loop, let the WAL writer return the last committed ring sequence or an error. Here `shutdown` is the application's stop flag.

```rust
let mut events = match poller.poll_wait(&mut waiter) {
    Ok(events) => events,
    Err(Polling::NoEvents) => continue,
    Err(Polling::Shutdown) => break,
};
let result = wal.write_and_commit(&mut events);
drop(events);
match result {
    Ok(last_committed) => durability_gate.set(last_committed),
    Err(error) => {
        shutdown.store(true, Ordering::Release);
        poller.abort();
        return Err(error);
    }
}
```

If the WAL loop uses `?`, call `poller.abort()` in its outer error handler before returning the error. Dropping the guard releases the batch even on failure, so the gate must stay at the last successful commit. Dropping the poller alone can leave the last producer waiting forever for handlers to drain.

`abort()` wakes the entire ring, even during shutdown. It does not roll back work already in progress. Pollers that observe the abort return `Polling::Shutdown`.

**A producer already blocked in `publish` or `batch_publish` panics when it observes the abort.** Setting the application stop flag first cannot interrupt a call already waiting for space. Further nonempty publishes also panic, including `try_` calls. With panic unwinding, join the threads and preserve the original WAL error. With `panic = "abort"`, a panic terminates the process. Recover from the committed log with a new ring.

## How it fits together

```mermaid
flowchart LR
    P1[Producer] -->|publish| RB[Ring Buffer]
    P2[Producer] -->|publish| RB
    RB --> C1[Consumer]
    RB --> C2[Consumer]
    RB --> EP[Event Poller]
```

## Examples

Run `cargo run --example event_poller_dependency_gate` to see a poller and a managed handler share a ring buffer. See [examples/](examples/) for the other workflows.

## Attribution

This crate is forked from https://github.com/nicholassm/disruptor-rs.
