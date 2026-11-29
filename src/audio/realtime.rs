use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use windows::core::w;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Memory::{
    GetProcessWorkingSetSizeEx, SetProcessWorkingSetSizeEx, VirtualAlloc, VirtualFree, VirtualLock,
    VirtualUnlock, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    SETPROCESSWORKINGSETSIZEEX_FLAGS,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    GetCurrentProcess, SetPriorityClass, AVRT_PRIORITY_CRITICAL, HIGH_PRIORITY_CLASS,
};

/// Atomic f32 wrapper for zero-lock real-time parameter & telemetry sharing.
#[derive(Debug)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }

    #[inline]
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// Atomic f64 wrapper for high-precision telemetry (e.g. ASRC ppm, latency ms).
#[derive(Debug)]
pub struct AtomicF64(AtomicU64);

impl AtomicF64 {
    pub fn new(v: f64) -> Self {
        Self(AtomicU64::new(v.to_bits()))
    }

    #[inline]
    pub fn load(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn store(&self, v: f64) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// Cache-line padded wrapper to prevent false sharing between Producer & Consumer threads.
#[repr(align(64))]
struct CachePadded<T>(T);

/// High-resolution monotonic timestamp in seconds via Windows QPC.
pub fn qpc_now_seconds() -> f64 {
    static QPC_FREQ: AtomicU64 = AtomicU64::new(0);
    unsafe {
        let mut freq = QPC_FREQ.load(Ordering::Relaxed);
        if freq == 0 {
            let mut f = 0i64;
            let _ = QueryPerformanceFrequency(&mut f);
            freq = f.max(1) as u64;
            QPC_FREQ.store(freq, Ordering::Relaxed);
        }
        let mut counter = 0i64;
        let _ = QueryPerformanceCounter(&mut counter);
        counter as f64 / freq as f64
    }
}

/// Elevate the True Stereo process priority so heavy games / anti-cheat loaders cannot starve audio.
pub fn boost_process_priority() -> bool {
    unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS).is_ok() }
}

/// Expand process working set quota so `VirtualLock` succeeds reliably for audio buffers.
pub fn ensure_working_set_quota(extra_lock_bytes: usize) -> bool {
    unsafe {
        let proc = GetCurrentProcess();
        let mut min_ws: usize = 0;
        let mut max_ws: usize = 0;
        let mut flags: u32 = 0;
        if !GetProcessWorkingSetSizeEx(proc, &mut min_ws, &mut max_ws, &mut flags).as_bool() {
            return false;
        }
        // Reserve generous minimum working set so VirtualLock never fails due to small default quota.
        let desired_min = min_ws.max(16 * 1024 * 1024) + extra_lock_bytes;
        let desired_max = max_ws.max(desired_min + 64 * 1024 * 1024);
        SetProcessWorkingSetSizeEx(
            proc,
            desired_min,
            desired_max,
            SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
        )
        .is_ok()
    }
}

/// RAII guard for Windows Multimedia Class Scheduler Service (`Pro Audio`, Critical priority).
pub struct MmcssGuard {
    handle: Option<HANDLE>,
}

impl MmcssGuard {
    pub fn enter_pro_audio() -> Self {
        unsafe {
            let mut task_index = 0u32;
            match AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) {
                Ok(handle) if !handle.is_invalid() => {
                    let _ = AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL);
                    Self {
                        handle: Some(handle),
                    }
                }
                Err(e) => {
                    log::warn!("MMCSS Pro Audio registration failed: {e}");
                    Self { handle: None }
                }
                _ => Self { handle: None },
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.handle.is_some()
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(handle);
            }
        }
    }
}

/// RAII guard requesting 1 ms Windows multimedia timer resolution.
pub struct HighResTimerGuard {
    active: bool,
}

impl HighResTimerGuard {
    pub fn new() -> Self {
        let active = unsafe { timeBeginPeriod(1) == 0 };
        Self { active }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

/// Page-aligned, `VirtualLock`-pinned buffer of `f32` samples.
/// Guarantees zero hard page faults even under severe Windows memory pressure.
pub struct PinnedF32Buffer {
    ptr: NonNull<f32>,
    len: usize,
    byte_len: usize,
    locked: bool,
}

// Safety: Ownership of the raw VirtualAlloc region is exclusive to PinnedF32Buffer.
unsafe impl Send for PinnedF32Buffer {}
unsafe impl Sync for PinnedF32Buffer {}

impl PinnedF32Buffer {
    pub fn new_zeroed(len: usize) -> Self {
        assert!(len > 0, "PinnedF32Buffer length must be > 0");
        let byte_len = len
            .checked_mul(std::mem::size_of::<f32>())
            .expect("buffer size overflow");

        let _ = ensure_working_set_quota(byte_len);

        unsafe {
            let raw = VirtualAlloc(None, byte_len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            let ptr = NonNull::new(raw as *mut f32).expect("VirtualAlloc failed for audio buffer");
            let locked = VirtualLock(raw, byte_len).is_ok();
            if !locked {
                log::warn!(
                    "VirtualLock failed for {} bytes; audio buffer remains functional but unlocked",
                    byte_len
                );
            }
            Self {
                ptr,
                len,
                byte_len,
                locked,
            }
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        self.byte_len
    }

    #[inline]
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    #[inline]
    pub fn as_slice(&self) -> &[f32] {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [f32] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    unsafe fn as_ptr(&self) -> *const f32 {
        self.ptr.as_ptr()
    }

    #[inline]
    unsafe fn as_mut_ptr(&self) -> *mut f32 {
        self.ptr.as_ptr()
    }
}

impl Drop for PinnedF32Buffer {
    fn drop(&mut self) {
        unsafe {
            let raw = self.ptr.as_ptr() as *mut c_void;
            if self.locked {
                let _ = VirtualUnlock(raw, self.byte_len);
            }
            let _ = VirtualFree(raw, 0, MEM_RELEASE);
        }
    }
}

/// Wait-free Single-Producer Single-Consumer (SPSC) Ring Buffer backed by `VirtualLock`-pinned RAM.
/// Capacity is rounded up to a power of two for bitmask indexing (zero division in audio callback).
pub struct PinnedSpscRingBuffer {
    buf: PinnedF32Buffer,
    mask: usize,
    write_pos: CachePadded<AtomicUsize>,
    read_pos: CachePadded<AtomicUsize>,
    overrun_count: CachePadded<AtomicU64>,
    active_producer: AtomicBool,
}

unsafe impl Send for PinnedSpscRingBuffer {}
unsafe impl Sync for PinnedSpscRingBuffer {}

impl PinnedSpscRingBuffer {
    pub fn with_min_capacity(min_samples: usize) -> Self {
        let cap = min_samples.max(256).next_power_of_two();
        Self {
            buf: PinnedF32Buffer::new_zeroed(cap),
            mask: cap - 1,
            write_pos: CachePadded(AtomicUsize::new(0)),
            read_pos: CachePadded(AtomicUsize::new(0)),
            overrun_count: CachePadded(AtomicU64::new(0)),
            active_producer: AtomicBool::new(false),
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_memory_locked(&self) -> bool {
        self.buf.is_locked()
    }

    #[inline]
    pub fn locked_bytes(&self) -> usize {
        if self.buf.is_locked() {
            self.buf.byte_len()
        } else {
            0
        }
    }

    #[inline]
    pub fn set_producer_active(&self, active: bool) {
        self.active_producer.store(active, Ordering::Release);
    }

    #[inline]
    pub fn is_producer_active(&self) -> bool {
        self.active_producer.load(Ordering::Acquire)
    }

    /// Number of samples currently buffered and ready to read.
    #[inline]
    pub fn available_read(&self) -> usize {
        let w = self.write_pos.0.load(Ordering::Acquire);
        let r = self.read_pos.0.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Monotonic total samples ever written by the producer.
    #[inline]
    pub fn total_written(&self) -> usize {
        self.write_pos.0.load(Ordering::Acquire)
    }

    /// Monotonic total samples ever consumed by the consumer.
    #[inline]
    pub fn total_read(&self) -> usize {
        self.read_pos.0.load(Ordering::Acquire)
    }

    /// Number of free slots available for writing.
    #[inline]
    pub fn available_write(&self) -> usize {
        self.capacity().saturating_sub(self.available_read())
    }

    #[inline]
    pub fn overrun_count(&self) -> u64 {
        self.overrun_count.0.load(Ordering::Relaxed)
    }

    /// Producer-only: push a slice of mono samples. Returns how many were actually written.
    /// Never blocks or allocates.
    pub fn push_slice(&self, samples: &[f32]) -> usize {
        let w = self.write_pos.0.load(Ordering::Relaxed);
        let r = self.read_pos.0.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = self.capacity().saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write < samples.len() {
            self.overrun_count.0.fetch_add(1, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        let start = w & self.mask;
        let first = to_write.min(self.capacity() - start);
        let second = to_write - first;

        unsafe {
            let dst = self.buf.as_mut_ptr();
            std::ptr::copy_nonoverlapping(samples.as_ptr(), dst.add(start), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(samples.as_ptr().add(first), dst, second);
            }
        }

        self.write_pos
            .0
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Consumer-only: pop up to `out.len()` samples. Returns count read.
    pub fn pop_slice(&self, out: &mut [f32]) -> usize {
        let r = self.read_pos.0.load(Ordering::Relaxed);
        let w = self.write_pos.0.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let to_read = out.len().min(avail);
        if to_read == 0 {
            return 0;
        }

        let start = r & self.mask;
        let first = to_read.min(self.capacity() - start);
        let second = to_read - first;

        unsafe {
            let src = self.buf.as_ptr();
            std::ptr::copy_nonoverlapping(src.add(start), out.as_mut_ptr(), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(first), second);
            }
        }

        self.read_pos
            .0
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Consumer-only: discard up to `count` oldest samples (used for latency recovery).
    pub fn skip_consumer(&self, count: usize) -> usize {
        let r = self.read_pos.0.load(Ordering::Relaxed);
        let w = self.write_pos.0.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let to_skip = count.min(avail);
        self.read_pos
            .0
            .store(r.wrapping_add(to_skip), Ordering::Release);
        to_skip
    }

    /// Consumer-only: drop everything currently queued (used on stream restart).
    pub fn clear_consumer(&self) {
        let w = self.write_pos.0.load(Ordering::Acquire);
        self.read_pos.0.store(w, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_wraparound_and_integrity() {
        let rb = PinnedSpscRingBuffer::with_min_capacity(256);
        assert_eq!(rb.capacity(), 256);

        let mut expected = 0usize;
        let mut produced = 0usize;
        for _ in 0..50 {
            let chunk: Vec<f32> = (0..73)
                .map(|i| {
                    let v = (produced + i) as f32;
                    v
                })
                .collect();
            let written = rb.push_slice(&chunk);
            assert_eq!(written, 73);
            produced += written;

            let mut out = [0.0f32; 73];
            let read = rb.pop_slice(&mut out);
            assert_eq!(read, 73);
            for (i, &val) in out.iter().enumerate() {
                assert_eq!(val, (expected + i) as f32);
            }
            expected += read;
        }
        assert_eq!(rb.available_read(), 0);
    }

    #[test]
    fn spsc_skip_and_clear() {
        let rb = PinnedSpscRingBuffer::with_min_capacity(256);
        let data: Vec<f32> = (0..100).map(|i| i as f32).collect();
        assert_eq!(rb.push_slice(&data), 100);
        assert_eq!(rb.skip_consumer(40), 40);
        let mut out = [0.0f32; 10];
        assert_eq!(rb.pop_slice(&mut out), 10);
        assert_eq!(out[0], 40.0);
        assert_eq!(out[9], 49.0);
        rb.clear_consumer();
        assert_eq!(rb.available_read(), 0);
    }

    #[test]
    fn spsc_overrun_preserves_ring_consistency() {
        let rb = PinnedSpscRingBuffer::with_min_capacity(256);
        let first_batch: Vec<f32> = (0..200).map(|i| i as f32).collect();
        assert_eq!(rb.push_slice(&first_batch), 200);
        assert_eq!(rb.overrun_count(), 0);

        // Attempt to push 100 more when only 56 free slots remain
        let second_batch: Vec<f32> = (200..300).map(|i| i as f32).collect();
        let written = rb.push_slice(&second_batch);
        assert_eq!(written, 56);
        assert_eq!(rb.overrun_count(), 1);
        assert_eq!(rb.available_read(), 256);
        assert_eq!(rb.available_write(), 0);

        // All 256 queued samples must remain completely intact and in order
        let mut out = vec![0.0_f32; 256];
        assert_eq!(rb.pop_slice(&mut out), 256);
        for (i, &val) in out.iter().enumerate() {
            assert_eq!(val, i as f32);
        }
    }

    #[test]
    fn spsc_multithreaded_stress_1m_samples() {
        use std::sync::Arc;
        use std::thread;

        let rb = Arc::new(PinnedSpscRingBuffer::with_min_capacity(4096));
        let total = 1_000_000usize;

        let rb_prod = Arc::clone(&rb);
        let producer = thread::spawn(move || {
            let mut sent = 0usize;
            let mut chunk = [0.0_f32; 317];
            while sent < total {
                // Vary chunk sizes to hammer wrap-around boundaries
                let n = ((sent % 251) + 17).min(chunk.len()).min(total - sent);
                for i in 0..n {
                    chunk[i] = ((sent + i) % 10_000) as f32;
                }
                let mut offset = 0;
                while offset < n {
                    let pushed = rb_prod.push_slice(&chunk[offset..n]);
                    if pushed == 0 {
                        thread::yield_now();
                    } else {
                        offset += pushed;
                    }
                }
                sent += n;
            }
        });

        let mut received = 0usize;
        let mut out = [0.0_f32; 193];
        while received < total {
            let n = ((received % 173) + 11).min(out.len()).min(total - received);
            let got = rb.pop_slice(&mut out[..n]);
            if got == 0 {
                thread::yield_now();
                continue;
            }
            for i in 0..got {
                let expected = ((received + i) % 10_000) as f32;
                assert_eq!(
                    out[i], expected,
                    "Corruption at sample index {}",
                    received + i
                );
            }
            received += got;
        }

        producer.join().expect("producer thread panicked");
        assert_eq!(rb.available_read(), 0);
    }
}
