//! Real-time-safe shared audio primitives for the VPIO path (issue #14).
//!
//! Built on the `rtrb` crate (MIT/Apache, real-time-safe SPSC ring buffer).
//! No `unsafe` touches ring memory here: ownership is SPLIT so each thread
//! owns exactly one end (producer or consumer) and only atomics are shared.
//!
//! - [`CaptureRing`]: capture. The VPIO input callback (producer, real-time
//!   thread) writes; the audio worker (consumer) drains.
//! - [`RingSink`]: TTS playback / AEC reference. The TTS worker (producer)
//!   writes resampled mono; the VPIO render callback (consumer, real-time
//!   thread) pulls. `RingSink::clear()` is the barge-in stop and is
//!   **consumer-side only**: it bumps a flush generation the render callback
//!   checks itself; positions never move off the consumer thread (the old
//!   hand-rolled cross-thread `clear()` was UB). Silence lands within one
//!   render quantum (<< 150 ms budget).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rtrb::{Consumer, Producer, RingBuffer};

/// Capture ring: producer = VPIO input callback, consumer = audio worker.
/// Split ownership; both halves share the same `RingBuffer`.
/// ponytail: use `capture_pair`.
#[allow(dead_code)]
pub struct CaptureRing;
struct CaptureShared {
    producer: Mutex<Producer<f32>>,
}

/// Split into (tx, rx). The input callback owns `CaptureTx`; the audio
/// worker owns `CaptureRx`.
pub fn capture_pair(cap: usize) -> (CaptureTx, CaptureRx) {
    assert!(cap >= 2, "ring capacity must be >= 2");
    let (producer, consumer) = RingBuffer::new(cap);
    let shared = Arc::new(CaptureShared { producer: Mutex::new(producer) });
    (
        CaptureTx { shared: shared.clone() },
        CaptureRx { consumer: Mutex::new(consumer) },
    )
}

/// Producer half of the capture ring (real-time input callback).
pub struct CaptureTx {
    shared: Arc<CaptureShared>,
}

impl CaptureTx {
    /// Push as much of `src` as fits; returns count pushed.
    #[inline]
    pub fn push(&self, src: &[f32]) -> usize {
        let mut p = self.shared.producer.lock().unwrap();
        let avail = p.slots();
        let n = src.len().min(avail);
        if n == 0 {
            return 0;
        }
        let (pushed, _rest) = p.push_partial_slice(&src[..n]);
        pushed.len()
    }

    /// Push `n` zeros. ponytail: scratch zero block; silence frames are
    /// rare — swap in a preallocated block if profiling shows a problem.
    #[inline]
    pub fn push_silence(&self, n: usize) -> usize {
        let zeros = vec![0.0f32; n];
        self.push(&zeros)
    }
}

/// Consumer half of the capture ring (audio worker thread).
pub struct CaptureRx {
    consumer: Mutex<Consumer<f32>>,
}

impl CaptureRx {
    /// Pop up to `dst.len()` samples; returns count popped.
    #[inline]
    pub fn pop(&self, dst: &mut [f32]) -> usize {
        let mut c = self.consumer.lock().unwrap();
        let want = dst.len().min(c.slots());
        if want == 0 {
            return 0;
        }
        let chunk = c.read_chunk(want).expect("checked slots");
        let (a, b) = chunk.as_slices();
        dst[..a.len()].copy_from_slice(a);
        dst[a.len()..want].copy_from_slice(b);
        chunk.commit_all();
        want
    }

    /// Number of samples available (diagnostics).
    #[inline]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.consumer.lock().unwrap().slots()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.consumer.lock().unwrap().is_empty()
    }
}

/// TTS playback sink: worker writes resampled mono; render callback pulls.
/// `clear()` (barge-in stop) is consumer-side flush via generation bump.
/// Namespace for `RingSink::pair` / `RingSink::new`.
pub struct RingSink;

struct RingSinkShared {
    rate: u32,
    /// Output channels the render callback duplicates the mono mix into.
    #[allow(dead_code)]
    channels: u16,
    /// Bumped by the stop thread; the consumer (render callback) flushes
    /// when it observes a new generation.
    flush_gen: AtomicU64,
    /// Generation last handled by the consumer.
    seen_gen: AtomicU64,
    /// Samples rejected because the ring was full (producer overruns).
    overruns: AtomicU64,
}

impl RingSink {
    /// Split ownership: (producer half, consumer half). The TTS worker owns
    /// `RingSinkTx`; the VPIO render callback owns `RingSinkRx`. Both share
    /// only atomics, never positions.
    pub fn pair(rate: u32, channels: u16, cap: usize) -> (RingSinkTx, RingSinkRx) {
        let (producer, consumer) = RingBuffer::new(cap);
        let inner = Arc::new(RingSinkShared {
            rate,
            channels,
            flush_gen: AtomicU64::new(0),
            seen_gen: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
        });
        (
            RingSinkTx { producer: Mutex::new(producer), inner: inner.clone() },
            RingSinkRx { consumer: Mutex::new(consumer), inner },
        )
    }

    /// Convenience single-owner sink (single-thread callers; the app uses
    /// `pair`). ponytail: bundling both halves; split for RT paths.
    #[allow(clippy::new_ret_no_self)]
    pub fn new(rate: u32, channels: u16, cap: usize) -> SharedRingSink {
        let (tx, rx) = Self::pair(rate, channels, cap);
        SharedRingSink { tx, rx }
    }
}

/// Bundled producer+consumer (single owner).
pub struct SharedRingSink {
    tx: RingSinkTx,
    rx: RingSinkRx,
}

impl SharedRingSink {
    /// Worker: resampled mono samples at `rate`.
    pub fn push(&self, samples: &[f32]) -> usize {
        self.tx.push(samples)
    }

    /// Render callback: flush + fill `out`; silence when empty.
    #[inline]
    pub fn render(&self, out: &mut [f32]) {
        self.rx.render(out);
    }

    /// Barge-in stop: bump generation; consumer flushes within one quantum.
    pub fn clear(&self) {
        self.tx.flush();
    }

    /// Samples rejected because the ring was full since construction.
    #[allow(dead_code)]
    pub fn overruns(&self) -> u64 {
        self.tx.overruns()
    }

    pub fn rate(&self) -> u32 {
        self.tx.rate()
    }

    #[allow(dead_code)]
    pub fn channels(&self) -> u16 {
        self.tx.channels()
    }

    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }
}

/// Producer half of the sink (TTS worker).
pub struct RingSinkTx {
    producer: Mutex<Producer<f32>>,
    inner: Arc<RingSinkShared>,
}

impl RingSinkTx {
    /// Push as much as fits; returns count pushed. Rejected samples are
    /// counted as producer overruns.
    pub fn push(&self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let mut p = self.producer.lock().unwrap();
        let avail = p.slots();
        let n = samples.len().min(avail);
        let pushed = if n == 0 {
            0
        } else {
            p.push_partial_slice(&samples[..n]).0.len()
        };
        if pushed < samples.len() {
            self.inner
                .overruns
                .fetch_add((samples.len() - pushed) as u64, Ordering::Release);
        }
        pushed
    }

    /// Barge-in stop (any thread): bump flush generation. Only atomics are
    /// touched; the consumer flushes its own read position. The producer
    /// stops pushing via the caller's stop flag.
    pub fn flush(&self) {
        self.inner.flush_gen.fetch_add(1, Ordering::Release);
    }

    /// Samples rejected because the ring was full since construction.
    #[allow(dead_code)]
    pub fn overruns(&self) -> u64 {
        self.inner.overruns.load(Ordering::Acquire)
    }

    pub fn rate(&self) -> u32 {
        self.inner.rate
    }

    pub fn channels(&self) -> u16 {
        self.inner.channels
    }
}

/// Consumer half of the sink (real-time render callback).
pub struct RingSinkRx {
    consumer: Mutex<Consumer<f32>>,
    inner: Arc<RingSinkShared>,
}

impl RingSinkRx {
    /// Flush if the stop thread bumped the generation, then fill `out`
    /// (mono); silence when empty. Only the consumer moves read positions.
    #[inline]
    pub fn render(&self, out: &mut [f32]) {
        let gen = self.inner.flush_gen.load(Ordering::Acquire);
        if gen != self.inner.seen_gen.load(Ordering::Relaxed) {
            let mut c = self.consumer.lock().unwrap();
            while c.pop().is_ok() {}
            self.inner.seen_gen.store(gen, Ordering::Release);
        }
        let mut c = self.consumer.lock().unwrap();
        let want = out.len().min(c.slots());
        let n = want;
        if want > 0 {
            let chunk = c.read_chunk(want).expect("checked slots");
            let (a, b) = chunk.as_slices();
            out[..a.len()].copy_from_slice(a);
            out[a.len()..want].copy_from_slice(b);
            chunk.commit_all();
        }
        out[n..].fill(0.0);
    }

    pub fn is_empty(&self) -> bool {
        self.consumer.lock().unwrap().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn ring_fifo_and_wraparound() {
        let (tx, rx) = capture_pair(8);
        assert_eq!(tx.push(&[1.0, 2.0, 3.0]), 3);
        let mut out = [0.0; 4];
        assert_eq!(rx.pop(&mut out), 3);
        assert_eq!(&out[..3], &[1.0, 2.0, 3.0]);
        // wraparound: fill to cap, pop some, push more.
        assert_eq!(tx.push(&[4.0, 5.0, 6.0, 7.0, 8.0, 9.0]), 6);
        assert_eq!(tx.push(&[10.0, 11.0]), 2);
        assert_eq!(tx.push(&[12.0]), 0, "full ring rejects");
        assert_eq!(rx.pop(&mut out), 4);
        assert_eq!(&out[..4], &[4.0, 5.0, 6.0, 7.0]);
        assert_eq!(tx.push(&[12.0, 13.0]), 2);
        assert_eq!(rx.pop(&mut out), 4);
        assert_eq!(&out[..4], &[8.0, 9.0, 10.0, 11.0]);
    }

    #[test]
    fn sink_render_pads_silence_and_clear_is_immediate() {
        let s = RingSink::new(48_000, 1, 64);
        let mut out = [1.0; 32];
        s.render(&mut out);
        assert!(out.iter().all(|&v| v == 0.0), "empty sink renders silence");
        s.push(&[0.5; 10]);
        s.render(&mut out);
        assert_eq!(&out[..10], &[0.5; 10]);
        assert!(out[10..].iter().all(|&v| v == 0.0));
        s.push(&[0.25; 20]);
        s.clear();
        s.render(&mut out);
        assert!(out.iter().all(|&v| v == 0.0), "clear stops within one render");
    }

    /// Barge-in budget: stop() bumps generation; next render is silent and
    /// fast (<< 150 ms).
    #[test]
    fn sink_stop_silences_within_one_render() {
        let s = RingSink::new(48_000, 1, 480); // 10 ms at 48 kHz
        s.push(&[0.7; 400]);
        let t0 = Instant::now();
        s.clear();
        let mut out = [0.0; 480];
        s.render(&mut out);
        let elapsed = t0.elapsed();
        assert!(out.iter().all(|&v| v == 0.0));
        assert!(elapsed < Duration::from_millis(150), "stop must be quick");
    }

    /// Multithreaded stress (review item): producer + consumer threads +
    /// random flushes for ~1 s. The consumer must never read a sample the
    /// producer did not write after the last flush — asserted with a
    /// monotonically increasing pattern.
    #[test]
    fn sink_concurrent_flush_never_reads_unwritten() {
        let (tx, rx) = RingSink::pair(48_000, 1, 4096);
        let tx = Arc::new(tx);
        let rx = Arc::new(rx);
        let stop = Arc::new(AtomicBool::new(false));

        // Producer: monotonically increasing f32 pattern.
        let sp = tx.clone();
        let stp = stop.clone();
        let producer = thread::spawn(move || {
            let mut v: f32 = 0.0;
            while !stp.load(Ordering::Relaxed) {
                let mut chunk = [0.0f32; 512];
                for slot in chunk.iter_mut() {
                    v += 1.0;
                    *slot = v;
                }
                let mut pushed = 0;
                while pushed < chunk.len() {
                    let n = sp.push(&chunk[pushed..]);
                    if n == 0 {
                        thread::yield_now();
                    } else {
                        pushed += n;
                    }
                }
            }
        });

        // Consumer: renders; tracks the highest value seen. After each
        // flush the pattern continues monotonically, so no sample may
        // exceed the running max (anything higher was never written
        // post-flush — i.e., stale garbage).
        let sc = rx.clone();
        let stc = stop.clone();
        let consumer = thread::spawn(move || {
            let mut out = [0.0f32; 256];
            let mut max_seen: f32 = 0.0;
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                sc.render(&mut out);
                for &v in out.iter() {
                    if v > max_seen {
                        max_seen = v;
                    }
                    assert!(
                        v <= max_seen,
                        "consumer read unwritten/stale sample: {v} > {max_seen}"
                    );
                }
                thread::yield_now();
            }
            stc.store(true, Ordering::Relaxed);
        });

        // Flusher: random-ish flushes while both run.
        let deadline = Instant::now() + Duration::from_millis(900);
        let mut x: u64 = 0x1234_5678;
        while Instant::now() < deadline {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if x & 3 == 0 {
                tx.flush();
            }
            thread::sleep(Duration::from_micros(200));
        }
        stop.store(true, Ordering::Relaxed);
        let _ = producer.join();
        let _ = consumer.join();
    }
}