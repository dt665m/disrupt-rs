use crate::Sequence;
use std::cell::UnsafeCell;

pub(crate) struct RingBuffer<E> {
    slots: Box<[Slot<E>]>,
}

struct Slot<E>(UnsafeCell<E>);

// SAFETY: A producer reserves a slot exclusively until it publishes. Readers
// acquire the publication and release their cursors before the slot is reused.
// Concurrent access to the event itself is therefore limited to shared reads.
unsafe impl<E: Sync> Sync for Slot<E> {}

// Carry the base address and length together so a batch doesn't have to
// reload the ring's metadata after each in-place update.
pub(crate) struct Slots<'a, E>(&'a [Slot<E>]);

impl<E> RingBuffer<E> {
    pub(crate) fn new(size: usize, mut event_factory: impl FnMut() -> E) -> Self {
        assert!(size.is_power_of_two(), "Size must be power of 2.");
        assert!(size <= Sequence::MAX as usize, "Ring buffer is too large");
        let slots = (0..size)
            .map(|_| Slot(UnsafeCell::new(event_factory())))
            .collect();
        Self { slots }
    }

    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    pub(crate) fn slots(&self) -> Slots<'_, E> {
        Slots(&self.slots)
    }
}

impl<E> Slots<'_, E> {
    #[inline]
    pub(crate) fn get(&self, sequence: Sequence) -> *mut E {
        debug_assert!(sequence >= 0);
        let index = sequence as usize & (self.0.len() - 1);
        // SAFETY: The mask maps every sequence into the nonempty power-of-two slice.
        unsafe { self.0.get_unchecked(index).0.get() }
    }
}
