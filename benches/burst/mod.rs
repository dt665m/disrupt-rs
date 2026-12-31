use crate::common;
use crossbeam_channel::{TryRecvError, bounded};
use disrupt_rs::Producer;
use std::thread::{self, JoinHandle};

pub fn channel(
    capacity: usize,
    size: usize,
    mut receive: impl FnMut(usize) + Send + 'static,
) -> (impl Fn() + Clone, JoinHandle<()>) {
    let (tx, rx) = bounded(capacity);
    let consumer = thread::spawn(move || {
        loop {
            match rx.try_recv() {
                Ok(value) => receive(value),
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    });

    let send = move || {
        for value in 0..size {
            // Each round fits in the channel and starts only after the previous one drains.
            tx.try_send(value).expect("failed to send benchmark burst");
        }
    };
    (send, consumer)
}

#[derive(Clone, Copy)]
pub enum Publication {
    Individual,
    Batch,
}

impl Publication {
    pub fn send(self, producer: &mut impl Producer<usize>, size: usize) {
        match self {
            Self::Individual => {
                for value in 0..size {
                    producer.publish(|slot| *slot = value);
                }
            }
            Self::Batch => common::publish_batch(producer, 0..size),
        }
    }
}
