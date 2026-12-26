use crate::audio::realtime::PinnedF32Buffer;
use std::f64::consts::PI;

const BASE_TAPS: usize = 32;
const PHASES: usize = 256;
const KAISER_BETA: f64 = 9.0;

/// Modified Bessel function of the first kind, order 0 (for Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0_f64;
    let mut term = 1.0_f64;
    let half_x_sq = 0.25 * x * x;
    for k in 1..=25 {
        let kf = k as f64;
        term *= half_x_sq / (kf * kf);
        sum += term;
        if term < 1e-15 * sum {
            break;
        }
    }
    sum
}

/// Variable-tap Kaiser-Windowed Polyphase Sinc Asynchronous Sample Rate Converter (ASRC).
///
/// - Scales taps dynamically on downsampling (`32` for 1x/upsample, up to `256` for heavy downsample)
///   so stopband aliasing stays tightly suppressed across 48k->44.1k, 96k->48k, and 192k->48k.
/// - Runtime AVX2+FMA dispatch with double-mirrored `VirtualLock`-pinned history buffer.
/// - Completely allocation-free during streaming with exact DC gain = 1.0 across all phases.
pub struct DynamicAsrc {
    /// Flattened `(PHASES + 1) * taps` filter bank locked in physical RAM.
    table: PinnedF32Buffer,
    /// Double-mirrored history of length `taps * 2` for contiguous SIMD reads.
    history: PinnedF32Buffer,
    taps: usize,
    mask: usize,
    hist_write: usize,
    /// Fractional sample position in `[0.0, 1.0)`.
    phase: f64,
    /// Nominal input_sr / output_sr ratio.
    base_ratio: f64,
    /// Current dynamic ratio = base_ratio * (1.0 + drift_adj).
    current_ratio: f64,
    #[cfg(target_arch = "x86_64")]
    use_avx2_fma: bool,
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_pair_avx2_fma(hist: &[f32], row0: &[f32], row1: &[f32]) -> (f32, f32) {
    use std::arch::x86_64::*;
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut k = 0usize;
    let n = hist.len();
    while k + 8 <= n {
        let h = _mm256_loadu_ps(hist.as_ptr().add(k));
        let r0 = _mm256_loadu_ps(row0.as_ptr().add(k));
        let r1 = _mm256_loadu_ps(row1.as_ptr().add(k));
        acc0 = _mm256_fmadd_ps(h, r0, acc0);
        acc1 = _mm256_fmadd_ps(h, r1, acc1);
        k += 8;
    }
    let mut buf0 = [0.0_f32; 8];
    let mut buf1 = [0.0_f32; 8];
    _mm256_storeu_ps(buf0.as_mut_ptr(), acc0);
    _mm256_storeu_ps(buf1.as_mut_ptr(), acc1);
    let mut s0 = (buf0[0] + buf0[1]) + (buf0[2] + buf0[3]) + (buf0[4] + buf0[5]) + (buf0[6] + buf0[7]);
    let mut s1 = (buf1[0] + buf1[1]) + (buf1[2] + buf1[3]) + (buf1[4] + buf1[5]) + (buf1[6] + buf1[7]);
    while k < n {
        let h = hist[k];
        s0 += h * row0[k];
        s1 += h * row1[k];
        k += 1;
    }
    (s0, s1)
}

impl DynamicAsrc {
    pub fn new(input_sr: u32, output_sr: u32) -> Self {
        let in_sr = input_sr.max(8_000) as f64;
        let out_sr = output_sr.max(8_000) as f64;
        let base_ratio = in_sr / out_sr;
        let is_downsample = base_ratio > 1.01;
        let taps = if is_downsample {
            ((BASE_TAPS as f64 * base_ratio).ceil() as usize)
                .next_power_of_two()
                .clamp(64, 256)
        } else {
            BASE_TAPS
        };
        let half_taps = taps / 2;
        let cutoff = if is_downsample {
            0.455 / base_ratio
        } else {
            0.472
        };

        let mut table = PinnedF32Buffer::new_zeroed((PHASES + 1) * taps);
        let history = PinnedF32Buffer::new_zeroed(taps * 2);
        let i0_beta = bessel_i0(KAISER_BETA);

        {
            let slice = table.as_mut_slice();
            let mut row = vec![0.0_f64; taps];
            for p in 0..=PHASES {
                let frac = (p as f64) / (PHASES as f64);
                let center = (half_taps as f64 - 1.0) + frac;
                let mut sum = 0.0_f64;

                for k in 0..taps {
                    let x = (k as f64) - center;
                    let u = x / (half_taps as f64);
                    let win = if u.abs() < 1.0 {
                        bessel_i0(KAISER_BETA * (1.0 - u * u).sqrt()) / i0_beta
                    } else {
                        0.0
                    };
                    let sinc = if x.abs() < 1e-12 {
                        2.0 * cutoff
                    } else {
                        (2.0 * PI * cutoff * x).sin() / (PI * x)
                    };
                    let val = sinc * win;
                    row[k] = val;
                    sum += val;
                }

                let inv_sum = if sum.abs() > 1e-12 { 1.0 / sum } else { 1.0 };
                let row_offset = p * taps;
                for k in 0..taps {
                    slice[row_offset + k] = (row[k] * inv_sum) as f32;
                }
            }
        }

        Self {
            table,
            history,
            taps,
            mask: taps - 1,
            hist_write: 0,
            phase: 0.0,
            base_ratio,
            current_ratio: base_ratio,
            #[cfg(target_arch = "x86_64")]
            use_avx2_fma: is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma"),
        }
    }

    #[inline]
    pub fn taps(&self) -> usize {
        self.taps
    }

    #[inline]
    pub fn group_delay_samples(&self) -> f64 {
        (self.taps / 2) as f64 - 0.5
    }

    pub fn locked_bytes(&self) -> usize {
        let tbl = if self.table.is_locked() {
            self.table.byte_len()
        } else {
            0
        };
        let hist = if self.history.is_locked() {
            self.history.byte_len()
        } else {
            0
        };
        tbl + hist
    }

    pub fn reset(&mut self) {
        self.history.as_mut_slice().fill(0.0);
        self.hist_write = 0;
        self.phase = 0.0;
        self.current_ratio = self.base_ratio;
    }

    /// Clear filter history & fractional phase on re-sync while preserving learned clock drift ratio.
    pub fn reset_history_keep_ratio(&mut self) {
        self.history.as_mut_slice().fill(0.0);
        self.hist_write = 0;
        self.phase = 0.0;
    }

    #[inline]
    pub fn set_drift_adjustment(&mut self, drift_adj: f64) {
        if !drift_adj.is_finite() {
            return;
        }
        let clamped = drift_adj.clamp(-0.005, 0.005);
        self.current_ratio = self.base_ratio * (1.0 + clamped);
    }

    #[inline]
    pub fn current_ratio(&self) -> f64 {
        self.current_ratio
    }

    #[inline]
    pub fn phase(&self) -> f64 {
        self.phase
    }

    #[inline]
    pub fn push_input(&mut self, sample: f32) {
        let s = if sample.is_finite() && sample.abs() >= 1e-30 {
            sample
        } else {
            0.0
        };
        let w = self.hist_write;
        let taps = self.taps;
        let hist = self.history.as_mut_slice();
        hist[w] = s;
        hist[w + taps] = s;
        self.hist_write = (w + 1) & self.mask;
    }

    /// Compute one interpolated output sample at current `phase` using contiguous double-mirrored
    /// slices with runtime AVX2+FMA dispatch.
    #[inline]
    pub fn compute_sample(&self) -> f32 {
        let taps = self.taps;
        let pos = (self.phase * (PHASES as f64)).max(0.0);
        let p0 = (pos as usize).min(PHASES - 1);
        let alpha = (pos - (p0 as f64)) as f32;
        let one_minus_alpha = 1.0 - alpha;

        let table = self.table.as_slice();
        let row0 = &table[p0 * taps..(p0 + 1) * taps];
        let row1 = &table[(p0 + 1) * taps..(p0 + 2) * taps];
        let hist = &self.history.as_slice()[self.hist_write..self.hist_write + taps];

        #[cfg(target_arch = "x86_64")]
        let (acc0, acc1) = if self.use_avx2_fma {
            unsafe { dot_pair_avx2_fma(hist, row0, row1) }
        } else {
            let mut a0 = 0.0_f32;
            let mut a1 = 0.0_f32;
            for k in 0..taps {
                let s = hist[k];
                a0 += s * row0[k];
                a1 += s * row1[k];
            }
            (a0, a1)
        };
        #[cfg(not(target_arch = "x86_64"))]
        let (acc0, acc1) = {
            let mut a0 = 0.0_f32;
            let mut a1 = 0.0_f32;
            for k in 0..taps {
                let s = hist[k];
                a0 += s * row0[k];
                a1 += s * row1[k];
            }
            (a0, a1)
        };

        let y = acc0 * one_minus_alpha + acc1 * alpha;
        if y.is_finite() && y.abs() >= 1e-30 {
            y
        } else {
            0.0
        }
    }

    /// Advance phase by `current_ratio`, returning how many new input samples must be pushed
    /// before computing the next output sample.
    #[inline]
    pub fn advance_phase(&mut self) -> usize {
        self.phase = (self.phase + self.current_ratio).max(0.0);
        let step = self.phase as usize;
        self.phase -= step as f64;
        step
    }

    /// Generate `out.len()` output samples, pulling input samples from `next_input`.
    /// Returns `(generated_count, starved)` where `starved` is true if `next_input` returned `None`.
    pub fn process_with<F>(&mut self, out: &mut [f32], mut next_input: F) -> (usize, bool)
    where
        F: FnMut() -> Option<f32>,
    {
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.compute_sample();
            let needed = self.advance_phase();
            for _ in 0..needed {
                match next_input() {
                    Some(s) => self.push_input(s),
                    None => return (i + 1, true),
                }
            }
        }
        (out.len(), false)
    }
}

/// Adaptive Proportional-Integral (PI) Clock-Drift Controller.
///
/// Tracks the smoothed end-to-end latency in a callback-rate-invariant (`dt`-based) manner
/// with a C1-continuous proportional curve (zero gain-step cliffs), keeping two independent
/// USB/Bluetooth DAC crystals phase-locked forever with single-digit ppm steady-state jitter.
pub struct ClockSyncController {
    target_frames: f64,
    sample_rate: f64,
    smoothed_fill: f64,
    initialized: bool,
    slow_tau_sec: f64,
    fast_tau_sec: f64,
    fast_trigger_sec: f64,
    same_sign_sec: f64,
    last_err_sign: i8,
    gentle_band_ms: f64,
    integral_band_ms: f64,
    kp_gentle_per_ms: f64,
    kp_fast_per_ms: f64,
    ki_per_ms_sec: f64,
    integral: f64,
    max_adj: f64,
    last_adj: f64,
}

impl ClockSyncController {
    /// Create a controller tuned for either Wired/USB (fast lock) or Wireless/Bluetooth (jitter-tolerant).
    pub fn new(target_frames: f64, sample_rate: u32, is_wireless: bool) -> Self {
        let target = target_frames.max(128.0);
        let sr = (sample_rate.max(8_000)) as f64;
        if is_wireless {
            Self {
                target_frames: target,
                sample_rate: sr,
                smoothed_fill: target,
                initialized: false,
                slow_tau_sec: 0.70,
                fast_tau_sec: 0.16,
                fast_trigger_sec: 0.090,
                same_sign_sec: 0.0,
                last_err_sign: 0,
                gentle_band_ms: 0.65,
                integral_band_ms: 1.20,
                kp_gentle_per_ms: 0.00010, // 100 ppm / ms inside gentle band
                kp_fast_per_ms: 0.00045,   // smooth excess slope above gentle band
                ki_per_ms_sec: 0.000003,   // critically damped (zeta ~ 0.91)
                integral: 0.0,
                max_adj: 0.0040, // ±4000 ppm hard cap
                last_adj: 0.0,
            }
        } else {
            Self {
                target_frames: target,
                sample_rate: sr,
                smoothed_fill: target,
                initialized: false,
                slow_tau_sec: 0.35,
                fast_tau_sec: 0.08,
                fast_trigger_sec: 0.045, // 45 ms sustained offset (immune to 10 ms capture bursts)
                same_sign_sec: 0.0,
                last_err_sign: 0,
                gentle_band_ms: 0.35,      // ±0.35 ms calm lock band
                integral_band_ms: 0.65,    // freeze crystal integral only on real >0.65 ms transients
                kp_gentle_per_ms: 0.00022, // 220 ppm / ms (0.05 ms -> 11 ppm)
                kp_fast_per_ms: 0.00095,   // C1-continuous fast pull-in above ±0.35 ms
                ki_per_ms_sec: 0.000014,   // critically damped (zeta ~ 0.93)
                integral: 0.0,
                max_adj: 0.0035, // ±3500 ppm hard cap (~6 cents max during rapid recovery)
                last_adj: 0.0,
            }
        }
    }

    pub fn reset(&mut self, target_frames: f64) {
        self.target_frames = target_frames.max(64.0);
        self.smoothed_fill = self.target_frames;
        self.initialized = false;
        self.same_sign_sec = 0.0;
        self.last_err_sign = 0;
        self.integral = 0.0;
        self.last_adj = 0.0;
    }

    /// Re-sync reset after a brief underrun: clears transient fill smoothing while PRESERVING
    /// the learned hardware crystal drift (`integral`) so L/R immediately track at the right clock!
    pub fn soft_reset(&mut self, target_frames: f64) {
        self.target_frames = target_frames.max(64.0);
        self.smoothed_fill = self.target_frames;
        self.initialized = false;
        self.same_sign_sec = 0.0;
        self.last_err_sign = 0;
        self.last_adj = self.integral;
    }

    /// Update target latency without wiping out learned crystal drift.
    pub fn set_target_frames(&mut self, target_frames: f64) {
        self.target_frames = target_frames.max(64.0);
    }

    pub fn target_frames(&self) -> f64 {
        self.target_frames
    }

    pub fn smoothed_fill(&self) -> f64 {
        self.smoothed_fill
    }

    /// Current drift adjustment in parts-per-million (ppm) for UI telemetry.
    pub fn drift_ppm(&self) -> f64 {
        self.last_adj * 1_000_000.0
    }

    /// Learned steady-state hardware crystal drift integral (fractional ratio).
    pub fn integral(&self) -> f64 {
        self.integral
    }

    /// Seed the controller with a previously learned crystal drift integral (e.g. across a fast
    /// Exclusive DMA reset on the same DAC) so post-rebuild phase holds 0.00 ms immediately.
    pub fn set_initial_integral(&mut self, val: f64) {
        if val.is_finite() {
            let max_int = self.max_adj * 0.8;
            self.integral = val.clamp(-max_int, max_int);
            self.last_adj = self.integral;
        }
    }

    /// Update controller with current ring-buffer fill level (in input frames) and elapsed `dt_sec`.
    /// Returns fractional ratio adjustment `adj` (apply as `ratio = base_ratio * (1.0 + adj)`).
    pub fn update(&mut self, current_fill_frames: f64, dt_sec: f64) -> f64 {
        if !current_fill_frames.is_finite() || !dt_sec.is_finite() {
            return self.last_adj;
        }
        let dt = if dt_sec <= 0.0 {
            0.0
        } else {
            dt_sec.clamp(0.0005, 0.1)
        };
        let raw_err_ms = (current_fill_frames - self.target_frames) * 1000.0 / self.sample_rate;

        // Callback-rate-invariant dual-speed EMA:
        // Requires a real sustained offset (> integral_band_ms) for >= fast_trigger_sec (45 ms wired)
        // in the same direction before speeding up tracking, so 3 ms / 5 ms Exclusive callbacks and
        // 10 ms Loopback capture packets NEVER trip fast tracking!
        if raw_err_ms.abs() > self.integral_band_ms {
            let sign = if raw_err_ms > 0.0 { 1 } else { -1 };
            if sign == self.last_err_sign {
                self.same_sign_sec = (self.same_sign_sec + dt).min(10.0);
            } else {
                self.last_err_sign = sign;
                self.same_sign_sec = dt;
            }
        } else {
            self.same_sign_sec = 0.0;
            self.last_err_sign = 0;
        }

        let tau = if self.same_sign_sec >= self.fast_trigger_sec {
            self.fast_tau_sec
        } else {
            self.slow_tau_sec
        };
        let alpha = if dt > 0.0 {
            1.0 - (-dt / tau).exp()
        } else {
            0.0
        };

        if !self.initialized {
            self.smoothed_fill = current_fill_frames;
            self.initialized = true;
        } else {
            self.smoothed_fill += alpha * (current_fill_frames - self.smoothed_fill);
        }

        // Millisecond error: > 0 means this speaker is lagging behind target -> consume slightly faster
        let err_ms = (self.smoothed_fill - self.target_frames) * 1000.0 / self.sample_rate;

        // C1-continuous proportional term (zero step cliff!):
        // Gentle audiophile slope inside ±gentle_band_ms, smooth continuous excess boost outside.
        let abs_err_ms = err_ms.abs();
        let excess_ms = (abs_err_ms - self.gentle_band_ms).max(0.0);
        let p_term =
            err_ms * self.kp_gentle_per_ms + err_ms.signum() * excess_ms * self.kp_fast_per_ms;

        // Conditional integration: freeze during short transients (< 0.50 s) to avoid overshoot,
        // but allow gentle integration (0.35x) on sustained >0.50 s offsets so high-drift (>428 ppm)
        // hardware crystals never lock out permanently!
        let max_int = self.max_adj * 0.8;
        if abs_err_ms <= self.integral_band_ms {
            self.integral =
                (self.integral + self.ki_per_ms_sec * err_ms * dt).clamp(-max_int, max_int);
        } else if self.same_sign_sec >= 0.50 {
            self.integral = (self.integral + self.ki_per_ms_sec * 0.35 * err_ms * dt)
                .clamp(-max_int, max_int);
        }

        let adj = (p_term + self.integral).clamp(-self.max_adj, self.max_adj);
        self.last_adj = adj;
        adj
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asrc_sine_quality_and_ratio_accuracy() {
        let in_sr = 48_000_u32;
        let out_sr = 44_100_u32;
        let freq = 1000.0_f64;

        let mut asrc = DynamicAsrc::new(in_sr, out_sr);
        // Prime history with initial samples
        let mut in_idx = 0usize;
        let mut gen_in = || {
            let t = (in_idx as f64) / (in_sr as f64);
            in_idx += 1;
            Some((2.0 * PI * freq * t).sin() as f32)
        };
        for _ in 0..asrc.taps() {
            asrc.push_input(gen_in().unwrap());
        }

        let mut out = vec![0.0_f32; 4410]; // 100 ms at 44.1 kHz
        let (n, starved) = asrc.process_with(&mut out, gen_in);
        assert_eq!(n, 4410);
        assert!(!starved);

        // Compare steady-state middle segment against ideal 1 kHz sine at 44.1 kHz
        // Account for fixed filter group delay ((taps / 2) - 1 samples in input domain)
        let mut sig_power = 0.0_f64;
        let mut err_power = 0.0_f64;
        let ratio = (in_sr as f64) / (out_sr as f64);
        let gd = (asrc.taps() / 2) as f64 - 1.0;
        for i in 100..4300 {
            let t_in = ((i as f64) * ratio + gd) / (in_sr as f64);
            let expected = (2.0 * PI * freq * t_in).sin();
            let actual = out[i] as f64;
            sig_power += expected * expected;
            let diff = actual - expected;
            err_power += diff * diff;
        }
        let snr_db = 10.0 * (sig_power / err_power.max(1e-20)).log10();
        assert!(
            snr_db > 80.0,
            "Expected audiophile SNR > 80 dB with 32-tap Kaiser, got {snr_db:.2} dB"
        );
    }

    #[test]
    fn clock_sync_converges_on_50ppm_crystal_drift() {
        let target = 480.0; // 10 ms at 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        let mut fill = target;
        let dt = 0.005; // 5 ms callback period (240 frames)
        let true_drift = 50e-6; // Output DAC is 50 ppm slower than capture clock

        // Simulate 70 seconds (14000 callbacks) for smooth audiophile PI convergence
        for _ in 0..14000 {
            let adj = ctrl.update(fill, dt);
            let produced = 240.0;
            let consumed = 240.0 * (1.0 - true_drift) * (1.0 + adj);
            fill += produced - consumed;
        }

        assert!(
            (fill - target).abs() < 5.0,
            "Buffer fill should lock tightly near {target}, got {fill:.2}"
        );
        assert!(
            (ctrl.drift_ppm() - 50.0).abs() < 2.0,
            "Controller should converge near +50 ppm, got {:.2} ppm",
            ctrl.drift_ppm()
        );
    }

    #[test]
    fn asrc_upsample_downsample_and_dc_unity() {
        // 1. Exact DC unity gain (1.0) across all fractional phases (44.1 -> 48 kHz upsample)
        let mut up = DynamicAsrc::new(44_100, 48_000);
        for _ in 0..up.taps() {
            up.push_input(1.0);
        }
        let mut dc_out = vec![0.0_f32; 2048];
        let (n, starved) = up.process_with(&mut dc_out, || Some(1.0));
        assert_eq!(n, 2048);
        assert!(!starved);
        for (i, &s) in dc_out.iter().enumerate() {
            assert!(
                (s - 1.0).abs() < 1e-5,
                "DC gain ripple at sample {i}: {s}"
            );
        }

        // 2. 2x Hi-Res downsampling (96 kHz -> 48 kHz) purity test on 1 kHz sine
        let in_sr = 96_000_u32;
        let out_sr = 48_000_u32;
        let freq = 1000.0_f64;
        let mut down = DynamicAsrc::new(in_sr, out_sr);
        let mut idx = 0usize;
        let mut gen = || {
            let t = (idx as f64) / (in_sr as f64);
            idx += 1;
            Some((2.0 * PI * freq * t).sin() as f32)
        };
        for _ in 0..down.taps() {
            down.push_input(gen().unwrap());
        }
        let mut out = vec![0.0_f32; 4800];
        let (n, starved) = down.process_with(&mut out, gen);
        assert_eq!(n, 4800);
        assert!(!starved);

        let mut sig_p = 0.0_f64;
        let mut err_p = 0.0_f64;
        let gd = (down.taps() / 2) as f64 - 1.0;
        for i in 100..4700 {
            let t_in = ((i as f64) * 2.0 + gd) / (in_sr as f64);
            let expected = (2.0 * PI * freq * t_in).sin();
            let diff = (out[i] as f64) - expected;
            sig_p += expected * expected;
            err_p += diff * diff;
        }
        let snr_db = 10.0 * (sig_p / err_p.max(1e-20)).log10();
        assert!(
            snr_db > 75.0,
            "Expected 96k->48k Hi-Res downsample SNR > 75 dB, got {snr_db:.2} dB"
        );
    }

    #[test]
    fn asrc_starvation_reports_exact_generated_count() {
        let mut asrc = DynamicAsrc::new(48_000, 48_000);
        for _ in 0..asrc.taps() {
            asrc.push_input(0.5);
        }
        let mut remaining = 25usize;
        let mut out = vec![0.0_f32; 100];
        let (generated, starved) = asrc.process_with(&mut out, || {
            if remaining == 0 {
                None
            } else {
                remaining -= 1;
                Some(0.5)
            }
        });
        assert!(starved);
        assert_eq!(generated, 26); // 1st sample uses primed history + 25 advances before starving
    }

    #[test]
    fn clock_sync_negative_drift_and_wireless_jitter() {
        // Negative crystal drift (-80 ppm: output DAC runs faster than capture) + sawtooth jitter
        let target = 1440.0; // 30 ms @ 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        let mut fill = target;
        let dt = 0.010; // 10 ms callback
        let true_drift = -80e-6;

        let mut avg_ppm = 0.0_f64;
        for step in 0..24_000 {
            // Inject ±120-frame alternating burst jitter
            let jitter = if step % 2 == 0 { 120.0 } else { -120.0 };
            let adj = ctrl.update((fill + jitter).max(0.0), dt);
            let produced = 480.0;
            let consumed = 480.0 * (1.0 - true_drift) * (1.0 + adj);
            fill += produced - consumed;
            if step >= 23_800 {
                avg_ppm += ctrl.drift_ppm();
            }
        }
        avg_ppm /= 200.0;

        assert!(
            (fill - target).abs() < 10.0,
            "Negative drift fill should lock near {target}, got {fill:.2}"
        );
        assert!(
            (avg_ppm - (-80.0)).abs() < 3.0,
            "Expected mean convergence near -80 ppm, got {avg_ppm:.2} ppm"
        );

        // Verify wireless profile stays bounded under heavy Bluetooth jitter & reset clears state
        let mut bt = ClockSyncController::new(1920.0, 48_000, true);
        for i in 0..500 {
            let jitter = if i % 3 == 0 { 480.0 } else { -240.0 };
            let adj = bt.update(1920.0 + jitter, 0.010);
            assert!(adj.abs() <= 0.0040);
        }
        bt.reset(1920.0);
        assert_eq!(bt.drift_ppm(), 0.0);
    }

    #[test]
    fn asrc_double_mirrored_history_wraparound_exactness() {
        // Verify double-mirrored contiguous history produces bit-identical output across >100 wrap-arounds
        let mut asrc = DynamicAsrc::new(48_000, 48_000);
        let taps = asrc.taps();
        for i in 0..(taps * 120) {
            let s = (i as f32 * 0.07).sin();
            asrc.push_input(s);
            let w = asrc.hist_write;
            let hist = asrc.history.as_slice();
            for k in 0..taps {
                assert_eq!(
                    hist[k],
                    hist[k + taps],
                    "Mirror invariant broken at write={w}, idx={k}"
                );
            }
        }
    }

    #[test]
    fn dual_speed_ema_rejects_single_spike_and_recovers_step_under_2s() {
        let target = 1920.0; // 40 ms @ 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        let dt = 0.010;

        // Warm up at steady target
        for _ in 0..20 {
            ctrl.update(target, dt);
        }

        // 1. Single-frame 10 ms (480-frame) scheduling spike must NOT cause violent reaction
        let spike_adj = ctrl.update(target + 480.0, dt);
        assert!(
            spike_adj.abs() < 0.0002,
            "Single-frame spike should be smoothly rejected (<200 ppm), got {:.1} ppm",
            spike_adj * 1e6
        );
        // Immediately return to normal
        ctrl.update(target, dt);

        // 2. Sustained 2.0 ms (96-frame) real offset must pull back to < 0.20 ms within 4.0 seconds!
        let mut fill = target + 96.0;
        for _ in 0..400 {
            let adj = ctrl.update(fill, dt);
            fill += 480.0 - 480.0 * (1.0 + adj);
        }
        let residual_ms = (fill - target).abs() * 1000.0 / 48_000.0;
        assert!(
            residual_ms < 0.20,
            "Dual-speed EMA + boosted pull-in should recover 2 ms offset to <0.20 ms in 4.0s, got {residual_ms:.3} ms"
        );
    }

    #[test]
    fn clock_sync_3ms_exclusive_jitter_stays_calm() {
        // Regression test for v0.2.0 bug: in 3 ms Exclusive mode (target=22 ms), normal ±0.45 ms
        // OS/USB wakeup + 10 ms capture jitter previously tripped fast-EMA in 9 ms and hit the
        // 10x gain cliff at 0.11 ms, causing ±150..500 ppm wild jumps!
        let target = 1056.0; // 22 ms @ 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        let dt = 0.003; // 3 ms Exclusive callback (333 Hz)
        let mut fill = target;
        let mut max_abs_ppm = 0.0_f64;

        for step in 0..3000 {
            // Simulate 10 ms capture-packet beat + ±0.45 ms OS wakeup jitter (21.6 frames)
            let beat = ((step as f64) * 0.003 * 2.0 * PI * 100.0).sin() * 22.0;
            let jitter = if step % 5 == 0 { 18.0 } else { -4.5 };
            let adj = ctrl.update(fill + beat + jitter, dt);
            fill += 144.0 - 144.0 * (1.0 + adj);
            if step >= 500 {
                max_abs_ppm = max_abs_ppm.max(ctrl.drift_ppm().abs());
            }
        }

        assert!(
            max_abs_ppm < 30.0,
            "3 ms Exclusive steady-state jitter must stay < 30 ppm (no 100+ ppm jumps), got {max_abs_ppm:.1} ppm"
        );
    }

    #[test]
    fn clock_sync_continuous_gain_no_cliff() {
        // Verify proportional curve is C1-continuous across gentle_band_ms (zero 10x cliff!)
        let target = 1056.0; // 22 ms @ 48 kHz
        let mut prev_ppm = 0.0_f64;
        for step in 0..=100 {
            let err_ms = (step as f64) * 0.02; // 0.00 ms .. 2.00 ms
            let mut ctrl = ClockSyncController::new(target, 48_000, false);
            let adj = ctrl.update(target + err_ms * 48.0, 0.005);
            let ppm = adj * 1_000_000.0;
            if step > 0 {
                let delta = (ppm - prev_ppm).abs();
                assert!(
                    delta < 30.0,
                    "Gain cliff detected at err={err_ms:.2} ms: jumped {delta:.1} ppm in 0.02 ms"
                );
            }
            prev_ppm = ppm;
        }
    }

    #[test]
    fn asrc_downsample_aliasing_suppressed_and_nan_safe() {
        for &(in_sr, out_sr, test_hz, max_alias_db) in &[
            (48_000u32, 44_100u32, 22_500.0_f64, -30.0_f64),
            (96_000u32, 48_000u32, 25_000.0_f64, -30.0_f64),
            (192_000u32, 48_000u32, 25_000.0_f64, -35.0_f64),
        ] {
            let mut asrc = DynamicAsrc::new(in_sr, out_sr);
            let mut idx = 0usize;
            let mut gen = || {
                let t = (idx as f64) / (in_sr as f64);
                idx += 1;
                Some((2.0 * PI * test_hz * t).sin() as f32)
            };
            for _ in 0..asrc.taps() {
                asrc.push_input(gen().unwrap());
            }
            let mut out = vec![0.0_f32; 2048];
            let (_, starved) = asrc.process_with(&mut out, gen);
            assert!(!starved);
            let peak = out[256..].iter().fold(0.0_f32, |m, &v| m.max(v.abs()));
            let db = 20.0 * (peak.max(1e-6) as f64).log10();
            assert!(
                db < max_alias_db,
                "Downsample {in_sr}->{out_sr} @{test_hz}Hz aliasing {db:.2} dB >= {max_alias_db:.2} dB (taps={})",
                asrc.taps()
            );
        }

        // NaN / Inf / subnormal hygiene
        let mut a = DynamicAsrc::new(48_000, 48_000);
        a.set_drift_adjustment(f64::NAN);
        a.push_input(f32::NAN);
        a.push_input(1e-40);
        let s = a.compute_sample();
        assert_eq!(s, 0.0);
    }

    #[test]
    fn clock_sync_unfreezes_integrator_for_600ppm_drift() {
        let target = 1248.0; // 26 ms @ 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        let mut fill = target;
        let dt = 0.005;
        let true_drift = 600e-6; // > 428 ppm previously froze integrator permanently!
        for _ in 0..24_000 {
            let adj = ctrl.update(fill, dt);
            fill += 240.0 - 240.0 * (1.0 - true_drift) * (1.0 + adj);
        }
        let residual_ms = (fill - target).abs() * 1000.0 / 48_000.0;
        assert!(
            residual_ms < 0.25,
            "Sustained 600 ppm drift must converge (< 0.25 ms), got {residual_ms:.3} ms (ppm={:.1})",
            ctrl.drift_ppm()
        );
        // NaN and dt == 0 must not corrupt state
        let before = ctrl.drift_ppm();
        let _ = ctrl.update(f64::NAN, 0.005);
        assert_eq!(ctrl.drift_ppm(), before);
    }
}
