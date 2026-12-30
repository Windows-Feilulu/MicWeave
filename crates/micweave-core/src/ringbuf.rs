//! Lock-free single-producer / single-consumer interleaved-sample channel.
//!
//! Built on `rtrb`. Both ends are `Send` but not `Sync`, so ownership can be moved to the
//! audio thread and the network thread respectively. No operation allocates or blocks;
//! capacity is fixed at construction time.

use rtrb::{Consumer, Producer, RingBuffer};

pub struct RingProducer<T> {
    inner: Producer<T>,
    capacity: usize,
}

pub struct RingConsumer<T> {
    inner: Consumer<T>,
    capacity: usize,
}

/// Create a connected producer/consumer pair holding at most `capacity` elements.
pub fn ring_buffer<T>(capacity: usize) -> (RingProducer<T>, RingConsumer<T>) {
    let cap = capacity.max(2);
    let (producer, consumer) = RingBuffer::new(cap);
    (
        RingProducer {
            inner: producer,
            capacity: cap,
        },
        RingConsumer {
            inner: consumer,
            capacity: cap,
        },
    )
}

impl<T> RingProducer<T> {
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Free slots available for writing.
    pub fn available(&self) -> usize {
        self.inner.slots()
    }

    pub fn is_full(&self) -> bool {
        self.available() == 0
    }

    /// Push one sample. Returns `false` when full.
    pub fn push(&mut self, value: T) -> bool {
        self.inner.push(value).is_ok()
    }

    /// Push as many samples as fit; returns the number accepted.
    pub fn push_slice(&mut self, data: &[T]) -> usize
    where
        T: Copy,
    {
        let mut written = 0;
        for &sample in data {
            if self.inner.push(sample).is_err() {
                break;
            }
            written += 1;
        }
        written
    }
}

impl<T> RingConsumer<T> {
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Samples ready to be read.
    pub fn available(&self) -> usize {
        self.inner.slots()
    }

    pub fn is_empty(&self) -> bool {
        self.available() == 0
    }

    /// Pop one sample, or `None` when empty.
    pub fn pop(&mut self) -> Option<T> {
        self.inner.pop().ok()
    }

    /// Pop up to `out.len()` samples; returns how many were read.
    pub fn pop_slice(&mut self, out: &mut [T]) -> usize
    where
        T: Copy,
    {
        let mut read = 0;
        for slot in out.iter_mut() {
            match self.inner.pop() {
                Ok(v) => {
                    *slot = v;
                    read += 1;
                }
                Err(_) => break,
            }
        }
        read
    }

    /// Discard up to `n` samples without reading them; returns how many were dropped.
    pub fn discard(&mut self, n: usize) -> usize {
        let mut dropped = 0;
        while dropped < n && self.inner.pop().is_ok() {
            dropped += 1;
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_capacity_and_order() {
        let (mut tx, mut rx) = ring_buffer::<f32>(8);
        assert_eq!(tx.available(), 8);
        assert_eq!(
            tx.push_slice(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0]),
            8
        );
        assert!(tx.is_full());
        assert!(!tx.push(9.0));
        assert_eq!(rx.available(), 8);
        let mut out = [0.0f32; 10];
        assert_eq!(rx.pop_slice(&mut out), 8);
        assert_eq!(out[..8], [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        assert!(rx.is_empty());
        assert_eq!(rx.pop(), None);
        assert_eq!(rx.discard(4), 0);
    }

    #[test]
    fn wraps_around_correctly() {
        let (mut tx, mut rx) = ring_buffer::<u32>(16);
        let mut next_out = 0u32;
        let mut next_in = 0u32;
        for round in 0..200 {
            let n = (round % 7) + 1;
            for _ in 0..n {
                if tx.push(next_in) {
                    next_in += 1;
                }
            }
            let mut out = [0u32; 5];
            let got = rx.pop_slice(&mut out);
            for &v in &out[..got] {
                assert_eq!(v, next_out);
                next_out += 1;
            }
        }
        while let Some(v) = rx.pop() {
            assert_eq!(v, next_out);
            next_out += 1;
        }
        assert_eq!(next_in, next_out);
    }

    #[test]
    fn concurrent_spsc_transfer_is_lossless() {
        let (mut tx, mut rx) = ring_buffer::<u32>(1024);
        const COUNT: u32 = 2_000_000;
        let producer = std::thread::spawn(move || {
            let mut sent = 0u32;
            while sent < COUNT {
                if tx.push(sent) {
                    sent += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        let mut received = 0u32;
        let mut checksum = 0u64;
        while received < COUNT {
            if let Some(v) = rx.pop() {
                assert_eq!(v, received);
                checksum += v as u64;
                received += 1;
            } else {
                std::hint::spin_loop();
            }
        }
        producer.join().unwrap();
        let expected = (COUNT as u64 - 1) * COUNT as u64 / 2;
        assert_eq!(checksum, expected);
    }
}
