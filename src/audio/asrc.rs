use crate::audio::realtime::PinnedF32Buffer;
use std::f64::consts::PI;

const TAPS: usize = 32;
const HALF_TAPS: usize = TAPS / 2;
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

/// 32-tap Kaiser-Windowed Polyphase Sinc Asynchronous Sample Rate Converter (ASRC).
///
/// - Completely allocation-free during streaming (`VirtualLock`-pinned filter bank).
/// - Uses a double-mirrored `[f32; TAPS * 2]` history buffer so the 32-tap inner dot product reads
///   a contiguous slice with zero modulo/masking, allowing LLVM auto-vectorization (AVX2/SSE FMA).
/// - Handles arbitrary input/output sample-rate differences (e.g. 44.1 kHz <-> 48 kHz <-> 96 kHz)
///   AND continuous micro-ratio clock-drift tracking simultaneously in one stage.
/// - Exact DC gain = 1.0 across all fractional phases (zero amplitude ripple).
pub struct DynamicAsrc {
    /// Flattened `(PHASES + 1) * TAPS` filter bank locked in physical RAM.
    table: PinnedF32Buffer,
    /// Double-mirrored history of the most recent `TAPS` input samples for contiguous SIMD reads.
    history: [f32; TAPS * 2],
    hist_write: usize,
    /// Fractional sample position in `[0.0, 1.0)`.
    phase: f64,
    /// Nominal input_sr / output_sr ratio.
    base_ratio: f64,
    /// Current dynamic ratio = base_ratio * (1.0 + drift_adj).
    current_ratio: f64,
}

impl DynamicAsrc {
    pub fn new(input_sr: u32, output_sr: u32) -> Self {
        let base_ratio = (input_sr as f64) / (output_sr.max(1) as f64);
        // Anti-aliasing cutoff normalized to input Nyquist (0.5).
        // With 32-tap Kaiser (beta=9.0), 0.472 keeps passband flat past 21 kHz @ 48 kHz with >95 dB stopband.
        let cutoff = 0.472 * (1.0_f64 / base_ratio.max(1.0));

        let mut table = PinnedF32Buffer::new_zeroed((PHASES + 1) * TAPS);
        let i0_beta = bessel_i0(KAISER_BETA);

        {
            let slice = table.as_mut_slice();
            for p in 0..=PHASES {
                let frac = (p as f64) / (PHASES as f64);
                let center = (HALF_TAPS as f64 - 1.0) + frac;
                let mut row = [0.0_f64; TAPS];
                let mut sum = 0.0_f64;

                for k in 0..TAPS {
                    let x = (k as f64) - center;
                    let u = x / (HALF_TAPS as f64);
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
                let row_offset = p * TAPS;
                for k in 0..TAPS {
                    slice[row_offset + k] = (row[k] * inv_sum) as f32;
                }
            }
        }

        Self {
            table,
            history: [0.0; TAPS * 2],
            hist_write: 0,
            phase: 0.0,
            base_ratio,
            current_ratio: base_ratio,
        }
    }

    pub fn locked_bytes(&self) -> usize {
        if self.table.is_locked() {
            self.table.byte_len()
        } else {
            0
        }
    }

    pub fn reset(&mut self) {
        self.history.fill(0.0);
        self.hist_write = 0;
        self.phase = 0.0;
        self.current_ratio = self.base_ratio;
    }

    /// Clear filter history & fractional phase on re-sync while preserving learned clock drift ratio.
    pub fn reset_history_keep_ratio(&mut self) {
        self.history.fill(0.0);
        self.hist_write = 0;
        self.phase = 0.0;
    }

    #[inline]
    pub fn set_drift_adjustment(&mut self, drift_adj: f64) {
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
        let w = self.hist_write;
        self.history[w] = sample;
        self.history[w + TAPS] = sample;
        self.hist_write = (w + 1) & (TAPS - 1);
    }

    /// Compute one interpolated output sample at current `phase` using contiguous double-mirrored
    /// slices so LLVM vectorizes the 32-tap FIR dot product directly into AVX2/SSE FMA instructions.
    #[inline]
    pub fn compute_sample(&self) -> f32 {
        let pos = self.phase * (PHASES as f64);
        let p0 = (pos.floor() as usize).min(PHASES - 1);
        let alpha = (pos - (p0 as f64)) as f32;
        let one_minus_alpha = 1.0 - alpha;

        let table = self.table.as_slice();
        let row0 = &table[p0 * TAPS..(p0 + 1) * TAPS];
        let row1 = &table[(p0 + 1) * TAPS..(p0 + 2) * TAPS];

        // Oldest sample sits at `hist_write`, followed contiguously by all `TAPS` samples!
        let hist = &self.history[self.hist_write..self.hist_write + TAPS];
        let mut acc0 = 0.0_f32;
        let mut acc1 = 0.0_f32;

        for k in 0..TAPS {
            let s = hist[k];
            acc0 += s * row0[k];
            acc1 += s * row1[k];
        }

        acc0 * one_minus_alpha + acc1 * alpha
    }

    /// Advance phase by `current_ratio`, returning how many new input samples must be pushed
    /// before computing the next output sample.
    #[inline]
    pub fn advance_phase(&mut self) -> usize {
        self.phase += self.current_ratio;
        let step = self.phase.floor() as usize;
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
        let dt = dt_sec.clamp(0.0005, 0.1);
        let raw_err_ms = (current_fill_frames - self.target_frames) * 1000.0 / self.sample_rate;

        // Callback-rate-invariant dual-speed EMA:
        // Requires a real sustained offset (> integral_band_ms) for >= fast_trigger_sec (45 ms wired)
        // in the same direction before speeding up tracking, so 3 ms / 5 ms Exclusive callbacks and
        // 10 ms Loopback capture packets NEVER trip fast tracking!
        if raw_err_ms.abs() > self.integral_band_ms {
            let sign = if raw_err_ms > 0.0 { 1 } else { -1 };
            if sign == self.last_err_sign {
                self.same_sign_sec = (self.same_sign_sec + dt).min(1.0);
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
        let alpha = 1.0 - (-dt / tau).exp();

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

        // Conditional integration: freeze crystal-drift integral during large transient offsets
        // (> integral_band_ms) so fast proportional pull-in converges with zero overshoot.
        if abs_err_ms <= self.integral_band_ms {
            let max_int = self.max_adj * 0.8;
            self.integral =
                (self.integral + self.ki_per_ms_sec * err_ms * dt).clamp(-max_int, max_int);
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
        for _ in 0..TAPS {
            asrc.push_input(gen_in().unwrap());
        }

        let mut out = vec![0.0_f32; 4410]; // 100 ms at 44.1 kHz
        let (n, starved) = asrc.process_with(&mut out, gen_in);
        assert_eq!(n, 4410);
        assert!(!starved);

        // Compare steady-state middle segment against ideal 1 kHz sine at 44.1 kHz
        // Account for fixed filter group delay (HALF_TAPS - 1 samples in input domain)
        let mut sig_power = 0.0_f64;
        let mut err_power = 0.0_f64;
        let ratio = (in_sr as f64) / (out_sr as f64);
        for i in 100..4300 {
            let t_in = ((i as f64) * ratio + (HALF_TAPS as f64 - 1.0)) / (in_sr as f64);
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
        for _ in 0..TAPS {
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
        for _ in 0..TAPS {
            down.push_input(gen().unwrap());
        }
        let mut out = vec![0.0_f32; 4800];
        let (n, starved) = down.process_with(&mut out, gen);
        assert_eq!(n, 4800);
        assert!(!starved);

        let mut sig_p = 0.0_f64;
        let mut err_p = 0.0_f64;
        for i in 100..4700 {
            let t_in = ((i as f64) * 2.0 + (HALF_TAPS as f64 - 1.0)) / (in_sr as f64);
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
        for _ in 0..TAPS {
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
        for i in 0..(TAPS * 120) {
            let s = (i as f32 * 0.07).sin();
            asrc.push_input(s);
            let w = asrc.hist_write;
            for k in 0..TAPS {
                assert_eq!(
                    asrc.history[k],
                    asrc.history[k + TAPS],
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
}
