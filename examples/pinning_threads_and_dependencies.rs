use disrupt_rs::{
    BusySpin, ProcessorSettings, Producer, Sequence, build_multi_producer,
    wait_strategies::WaitStrategy,
};
use std::thread;

fn maybe_pin<B, E, W>(builder: B, core_id: Option<usize>) -> B
where
    B: ProcessorSettings<E, W>,
    W: WaitStrategy,
{
    match core_id {
        Some(id) => builder.pin_at_core(id),
        None => builder,
    }
}

fn main() {
    let mut cores = core_affinity::get_core_ids()
        .unwrap_or_default()
        .into_iter()
        .map(|core| core.id);
    let report = |price: &u64, sequence: Sequence, _| {
        let thread = thread::current();
        println!("{} saw {sequence} = {price}", thread.name().unwrap());
    };

    let builder = build_multi_producer(64, u64::default, BusySpin);
    let builder = maybe_pin(builder, cores.next())
        .thread_name("first")
        .handle_events_with(report);
    let builder = maybe_pin(builder, cores.next())
        .thread_name("second")
        .handle_events_with(report);
    let producer = maybe_pin(builder.and_then(), cores.next())
        .thread_name("after-both")
        .handle_events_with(report)
        .build();

    thread::scope(|scope| {
        for (mut producer, prices) in [(producer.clone(), 100..110), (producer, 110..120)] {
            scope.spawn(move || {
                for price in prices {
                    producer.publish(|slot| *slot = price);
                }
            });
        }
    });
}
