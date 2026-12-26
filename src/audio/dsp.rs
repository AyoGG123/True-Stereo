use crate::audio::realtime::PinnedF32Buffer;
use crate::config::ChannelMapMode;
use std::f32::consts::PI;

/// Convert decibels to linear amplitude gain (values <= -90 dB or non-finite map cleanly to 0.0).
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    if !db.is_finite() || db <= -90.0 {
        0.0
    } else {
        10.0_f32.powf(db.clamp(-90.0, 24.0) / 20.0)
    }
}

/// Zipper-free one-pole gain smoother operating in f64 for artifact-free volume changes.
pub struct SmoothGain {
    current: f64,
    coeff: f64,
}

impl SmoothGain {
    pub fn new(sample_rate: f64, time_constant_ms: f64, initial: f64) -> Self {
        let sr = if sample_rate.is_finite() {
            sample_rate.max(8_000.0)
        } else {
            48_000.0
        };
        let tc = if time_constant_ms.is_finite() {
            time_constant_ms.max(0.01)
        } else {
            8.0
        };
        let tau_samples = (sr * tc * 0.001).max(1.0);
        let coeff = (-1.0 / tau_samples).exp();
        let init = if initial.is_finite() {
            initial.clamp(0.0, 16.0)
        } else {
            1.0
        };
        Self {
            current: init,
            coeff,
        }
    }

    #[inline]
    pub fn next(&mut self, target: f64) -> f32 {
        let t = if target.is_finite() {
            target.clamp(0.0, 16.0)
        } else {
            self.current
        };
        self.current = t + self.coeff * (self.current - t);
        if (self.current - t).abs() < 1e-12 {
            self.current = t;
        }
        self.current as f32
    }

    #[inline]
    pub fn snap(&mut self, value: f64) {
        if value.is_finite() {
            self.current = value.clamp(0.0, 16.0);
        }
    }
}

/// Smooth cosine fade-in / fade-out envelope to eliminate clicks on stream start, underrun, or recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FadeState {
    Silent,
    FadingIn,
    Active,
    FadingOut,
}

pub struct CosineFade {
    state: FadeState,
    pos: usize,
    length: usize,
}

impl CosineFade {
    pub fn new(sample_rate: u32, fade_ms: f32) -> Self {
        let length = ((sample_rate as f32 * fade_ms * 0.001).round() as usize).max(16);
        Self {
            state: FadeState::Silent,
            pos: 0,
            length,
        }
    }

    pub fn trigger_fade_in(&mut self) {
        match self.state {
            FadeState::Active | FadeState::FadingIn => {}
            FadeState::Silent => {
                self.state = FadeState::FadingIn;
                self.pos = 0;
            }
            FadeState::FadingOut => {
                // Reverse smoothly from current amplitude
                self.pos = self.length.saturating_sub(self.pos);
                self.state = FadeState::FadingIn;
            }
        }
    }

    pub fn trigger_fade_out(&mut self) {
        match self.state {
            FadeState::Silent | FadeState::FadingOut => {}
            FadeState::Active => {
                self.state = FadeState::FadingOut;
                self.pos = 0;
            }
            FadeState::FadingIn => {
                self.pos = self.length.saturating_sub(self.pos);
                self.state = FadeState::FadingOut;
            }
        }
    }

    pub fn state(&self) -> FadeState {
        self.state
    }

    /// Immediately reset envelope to `Silent` (0.0) without clicking (used right after an
    /// explicit tail ramp-down on buffer starvation so the next fade-in starts strictly at 0.0).
    pub fn snap_silent(&mut self) {
        self.state = FadeState::Silent;
        self.pos = 0;
    }

    #[inline]
    pub fn next_gain(&mut self) -> f32 {
        match self.state {
            FadeState::Silent => 0.0,
            FadeState::Active => 1.0,
            FadeState::FadingIn => {
                let t = (self.pos as f32) / (self.length as f32);
                let gain = 0.5 * (1.0 - (PI * t).cos());
                self.pos += 1;
                if self.pos >= self.length {
                    self.state = FadeState::Active;
                    self.pos = 0;
                }
                gain
            }
            FadeState::FadingOut => {
                let t = (self.pos as f32) / (self.length as f32);
                let gain = 0.5 * (1.0 + (PI * t).cos());
                self.pos += 1;
                if self.pos >= self.length {
                    self.state = FadeState::Silent;
                    self.pos = 0;
                }
                gain
            }
        }
    }
}

/// Pre-allocated, `VirtualLock`-pinned fractional delay line (0.0 .. 250.0 ms).
/// Zero-cost bypass when target and current delay are both 0.0 (wired/USB default).
pub struct FractionalDelayLine {
    buf: PinnedF32Buffer,
    mask: usize,
    write_idx: usize,
    current_delay_samples: f64,
    max_delay_samples: f64,
    slew_per_sample: f64,
}

impl FractionalDelayLine {
    pub fn new(sample_rate: u32, max_delay_ms: f32) -> Self {
        let safe_sr = sample_rate.max(8_000) as f64;
        let safe_ms = if max_delay_ms.is_finite() {
            max_delay_ms.clamp(0.0, 1000.0)
        } else {
            0.0
        };
        let max_delay_samples = (safe_sr * safe_ms as f64 * 0.001).ceil();
        let cap = ((max_delay_samples as usize) + 64).next_power_of_two();
        Self {
            buf: PinnedF32Buffer::new_zeroed(cap),
            mask: cap - 1,
            write_idx: 0,
            current_delay_samples: 0.0,
            max_delay_samples,
            // Smooth 0.02 sample/sample slew avoids pops when manually dragging delay slider
            slew_per_sample: 0.02,
        }
    }

    pub fn locked_bytes(&self) -> usize {
        if self.buf.is_locked() {
            self.buf.byte_len()
        } else {
            0
        }
    }

    pub fn clear(&mut self) {
        self.buf.as_mut_slice().fill(0.0);
        self.write_idx = 0;
    }

    /// Clear stale buffered samples after starve/overflow re-sync while preserving active delay
    /// so the output never emits pre-starve clicks or incurs a multi-second pitch-warp slew.
    pub fn clear_keeping_delay(&mut self) {
        self.buf.as_mut_slice().fill(0.0);
        self.write_idx = 0;
    }

    /// Immediately initialize the delay tap (used on stream open so non-zero delay never slews).
    pub fn set_delay_immediate(&mut self, delay_samples: f64) {
        if delay_samples.is_finite() {
            self.current_delay_samples = delay_samples.clamp(0.0, self.max_delay_samples);
        }
    }

    #[inline]
    pub fn process(&mut self, input: f32, target_delay_samples: f64) -> f32 {
        let safe_in = if input.is_finite() && input.abs() >= 1e-30 {
            input
        } else {
            0.0
        };
        let target = if target_delay_samples.is_finite() {
            target_delay_samples.clamp(0.0, self.max_delay_samples)
        } else {
            self.current_delay_samples
        };
        let diff = target - self.current_delay_samples;
        if diff.abs() < 1e-4 && target < 1e-4 {
            // Fast path for wired/USB devices with 0.0 ms delay
            let idx = self.write_idx & self.mask;
            self.buf.as_mut_slice()[idx] = safe_in;
            self.write_idx = self.write_idx.wrapping_add(1);
            self.current_delay_samples = 0.0;
            return safe_in;
        }

        if diff.abs() <= self.slew_per_sample {
            self.current_delay_samples = target;
        } else {
            self.current_delay_samples += diff.signum() * self.slew_per_sample;
        }

        let w = self.write_idx & self.mask;
        self.buf.as_mut_slice()[w] = safe_in;

        let d_floor = self.current_delay_samples.floor() as usize;
        let frac = (self.current_delay_samples - d_floor as f64) as f32;
        let s = self.buf.as_slice();
        let idx0 = self.write_idx.wrapping_sub(d_floor) & self.mask;
        let idx1 = self.write_idx.wrapping_sub(d_floor + 1) & self.mask;

        let y = if d_floor == 0 {
            // Avoid reading future slot when integer delay is 0
            s[idx0] + frac * (s[idx1] - s[idx0])
        } else {
            // 4-point Catmull-Rom cubic Hermite interpolation preserves crisp HF response
            let idx_m1 = self.write_idx.wrapping_sub(d_floor - 1) & self.mask;
            let idx2 = self.write_idx.wrapping_sub(d_floor + 2) & self.mask;
            let pm1 = s[idx_m1];
            let p0 = s[idx0];
            let p1 = s[idx1];
            let p2 = s[idx2];
            p0 + 0.5
                * frac
                * (p1 - pm1
                    + frac
                        * (2.0 * pm1 - 5.0 * p0 + 4.0 * p1 - p2
                            + frac * (3.0 * (p0 - p1) + p2 - pm1)))
        };

        self.write_idx = self.write_idx.wrapping_add(1);
        if y.is_finite() && y.abs() >= 1e-30 {
            y
        } else {
            0.0
        }
    }
}

/// Which logical stereo side an output worker represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StereoSide {
    Left,
    Right,
}

/// Write a mono sample into an interleaved multi-channel WASAPI output frame according to mapping mode.
#[inline]
pub fn write_channel_frame(
    frame_out: &mut [f32],
    sample: f32,
    side: StereoSide,
    mode: ChannelMapMode,
) {
    let ch = frame_out.len();
    if ch == 0 {
        return;
    }
    if ch == 1 {
        frame_out[0] = sample;
        return;
    }

    match mode {
        ChannelMapMode::DuplicateBoth => {
            frame_out[0] = sample;
            frame_out[1] = sample;
            for s in frame_out.iter_mut().skip(2) {
                *s = 0.0;
            }
        }
        ChannelMapMode::StrictSingleSide => {
            match side {
                StereoSide::Left => {
                    frame_out[0] = sample;
                    frame_out[1] = 0.0;
                }
                StereoSide::Right => {
                    frame_out[0] = 0.0;
                    frame_out[1] = sample;
                }
            }
            for s in frame_out.iter_mut().skip(2) {
                *s = 0.0;
            }
        }
    }
}

/// Soft limiter preventing digital clipping when positive gain trim (+dB) is applied.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    if !x.is_finite() || x.abs() < 1e-30 {
        0.0
    } else if x.abs() <= 0.98 {
        x
    } else {
        x.signum() * (0.98 + 0.02 * ((x.abs() - 0.98) / 0.02).tanh())
    }
}

/// Pre-allocated, `VirtualLock`-pinned 12 ms Hann crossfader for click-free instant phase snaps.
///
/// When an output channel is knocked > 5.5 ms off the master wall-clock timeline (e.g. after a
/// 25 ms game/anti-cheat DPC freeze), we render 12 ms of the old timeline into `old_tail`, jump
/// straight to the aligned target timeline, and smoothly crossfade `old -> new` with constant
/// unity gain (`w_old + w_new == 1.0`) and zero boundary slope (zero clicks, zero silence gap!).
pub struct PhaseCrossfader {
    old_tail: PinnedF32Buffer,
    pos: usize,
    active_len: usize,
    active: bool,
}

impl PhaseCrossfader {
    pub fn new(sample_rate: u32, crossfade_ms: f32) -> Self {
        let safe_sr = sample_rate.max(8_000) as f32;
        let safe_ms = if crossfade_ms.is_finite() {
            crossfade_ms.clamp(1.0, 50.0)
        } else {
            12.0
        };
        let len = ((safe_sr * safe_ms * 0.001).round() as usize).clamp(64, 2048);
        Self {
            old_tail: PinnedF32Buffer::new_zeroed(len),
            pos: 0,
            active_len: len,
            active: false,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        if self.active {
            self.active_len
        } else {
            self.old_tail.len()
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.old_tail.len()
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn locked_bytes(&self) -> usize {
        if self.old_tail.is_locked() {
            self.old_tail.byte_len()
        } else {
            0
        }
    }

    /// Writable slice to populate with up to `capacity()` samples from the pre-jump timeline.
    pub fn tail_buf_mut(&mut self) -> &mut [f32] {
        self.old_tail.as_mut_slice()
    }

    /// Writable slice of custom length `n` (clamped to pinned capacity) for dynamic-length crossfades.
    pub fn tail_buf_mut_len(&mut self, n: usize) -> &mut [f32] {
        let clamped = n.min(self.old_tail.len());
        &mut self.old_tail.as_mut_slice()[..clamped]
    }

    /// Begin crossfading from `old_tail` to incoming newly-aligned samples.
    pub fn start(&mut self, valid_len: usize) {
        let clamped = valid_len.min(self.old_tail.len());
        if clamped >= 16 {
            self.active_len = clamped;
            self.pos = 0;
            self.active = true;
        } else {
            self.active = false;
        }
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.pos = 0;
    }

    #[inline]
    pub fn process(&mut self, new_sample: f32) -> f32 {
        let safe_new = if new_sample.is_finite() && new_sample.abs() >= 1e-30 {
            new_sample
        } else {
            0.0
        };
        if !self.active {
            return safe_new;
        }
        let t = (self.pos as f32) / (self.active_len as f32);
        let w_new = 0.5 * (1.0 - (PI * t).cos());
        let w_old = 1.0 - w_new;
        let raw_old = self.old_tail.as_slice()[self.pos];
        let safe_old = if raw_old.is_finite() && raw_old.abs() >= 1e-30 {
            raw_old
        } else {
            0.0
        };
        self.pos += 1;
        if self.pos >= self.active_len {
            self.active = false;
            self.pos = 0;
        }
        let out = safe_old * w_old + safe_new * w_new;
        if out.is_finite() && out.abs() >= 1e-30 {
            out
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_mapping_modes_are_isolated() {
        let mut frame = [0.0f32; 2];

        write_channel_frame(&mut frame, 0.75, StereoSide::Left, ChannelMapMode::DuplicateBoth);
        assert_eq!(frame, [0.75, 0.75]);

        write_channel_frame(&mut frame, 0.75, StereoSide::Left, ChannelMapMode::StrictSingleSide);
        assert_eq!(frame, [0.75, 0.0]);

        write_channel_frame(&mut frame, -0.5, StereoSide::Right, ChannelMapMode::StrictSingleSide);
        assert_eq!(frame, [0.0, -0.5]);
    }

    #[test]
    fn cosine_fade_smooth_endpoints() {
        let mut fade = CosineFade::new(48_000, 10.0);
        assert_eq!(fade.next_gain(), 0.0);
        fade.trigger_fade_in();
        let first = fade.next_gain();
        assert!(first < 0.01);
        for _ in 0..478 {
            let g = fade.next_gain();
            assert!((0.0..=1.0).contains(&g));
        }
        let end = fade.next_gain();
        assert!(end > 0.99);
        assert_eq!(fade.state(), FadeState::Active);
    }

    #[test]
    fn delay_line_zero_bypass_and_exact_integer_delay() {
        let mut dl = FractionalDelayLine::new(48_000, 50.0);
        assert_eq!(dl.process(0.5, 0.0), 0.5);
        assert_eq!(dl.process(-0.25, 0.0), -0.25);

        // Settle delay to 10.0 samples
        for _ in 0..1000 {
            dl.process(0.0, 10.0);
        }
        assert_eq!(dl.process(1.0, 10.0), 0.0);
        for _ in 0..9 {
            assert_eq!(dl.process(0.0, 10.0), 0.0);
        }
        let delayed = dl.process(0.0, 10.0);
        assert!((delayed - 1.0).abs() < 1e-4, "expected 1.0, got {delayed}");
    }

    #[test]
    fn delay_line_fractional_interpolation_and_slew_no_click() {
        let mut dl = FractionalDelayLine::new(48_000, 50.0);
        // Settle to fractional 10.5 samples (4-point Catmull-Rom cubic Hermite)
        for _ in 0..1000 {
            dl.process(0.0, 10.5);
        }
        dl.process(1.0, 10.5);
        for _ in 0..8 {
            assert_eq!(dl.process(0.0, 10.5), 0.0);
        }
        let s9 = dl.process(0.0, 10.5);
        let s10 = dl.process(0.0, 10.5);
        let s11 = dl.process(0.0, 10.5);
        let s12 = dl.process(0.0, 10.5);
        assert!((s9 - (-0.0625)).abs() < 1e-4, "expected -0.0625 at 9.5 tap, got {s9}");
        assert!((s10 - 0.5625).abs() < 1e-4, "expected 0.5625 at 10.5 tap, got {s10}");
        assert!((s11 - 0.5625).abs() < 1e-4, "expected 0.5625 at 11.5 tap, got {s11}");
        assert!((s12 - (-0.0625)).abs() < 1e-4, "expected -0.0625 at 12.5 tap, got {s12}");

        // 16 kHz response @ 0.5 sample delay: Catmull-Rom yields -3.25 dB (vs linear -6.02 dB)
        let mut dl_hf = FractionalDelayLine::new(48_000, 50.0);
        dl_hf.set_delay_immediate(10.5);
        let mut peak_in = 0.0_f32;
        let mut peak_out = 0.0_f32;
        for i in 0..400 {
            let x = (2.0 * PI * 16_000.0 * (i as f32) / 48_000.0).sin();
            let y = dl_hf.process(x, 10.5);
            if i >= 100 {
                peak_in = peak_in.max(x.abs());
                peak_out = peak_out.max(y.abs());
            }
        }
        let hf_db = 20.0 * (peak_out / peak_in).log10();
        assert!(
            hf_db > -3.5,
            "Catmull-Rom 16 kHz response @ 0.5-sample delay should be > -3.5 dB, got {hf_db:.2} dB"
        );

        // Live manual drag from 0ms -> 5ms (240 samples) on a smooth 440 Hz tone must not pop
        let mut dl2 = FractionalDelayLine::new(48_000, 50.0);
        let mut prev = 0.0_f32;
        let mut max_delta = 0.0_f32;
        for i in 0..4000 {
            let x = (2.0 * PI * 440.0 * (i as f32) / 48_000.0).sin() * 0.5;
            let target = if i < 200 { 0.0 } else { 240.0 };
            let y = dl2.process(x, target);
            if i > 0 {
                max_delta = max_delta.max((y - prev).abs());
            }
            prev = y;
        }
        assert!(
            max_delta < 0.05,
            "Expected smooth slew with no click, got max step {max_delta}"
        );
    }

    #[test]
    fn soft_clip_bounds_and_db_conversion() {
        // Bit-exact transparent inside [-0.98, 0.98]
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.98), -0.98);
        assert_eq!(soft_clip(0.98), 0.98);

        // Smooth bounded knee inside (0.98, 1.0) and hard ceiling <= 1.0 on heavy overload
        let knee = soft_clip(0.99);
        let heavy = soft_clip(10.0);
        assert!(knee > 0.98 && knee < 0.995, "Expected smooth knee, got {knee}");
        assert!(heavy >= knee && heavy <= 1.0);
        assert!((soft_clip(-5.0) + soft_clip(5.0)).abs() < 1e-6);

        // dB to linear checks
        assert_eq!(db_to_linear(-95.0), 0.0);
        assert_eq!(db_to_linear(-90.0), 0.0);
        assert!((db_to_linear(0.0) - 1.0).abs() < 1e-6);
        assert!((db_to_linear(-6.0206) - 0.5).abs() < 1e-3);
        assert!((db_to_linear(6.0206) - 2.0).abs() < 1e-3);
    }

    #[test]
    fn cosine_fade_out_and_mid_reversal_no_discontinuity() {
        let mut fade = CosineFade::new(48_000, 10.0); // 480 samples
        fade.trigger_fade_in();
        let mut prev = 0.0_f32;
        for _ in 0..240 {
            let g = fade.next_gain();
            assert!((g - prev).abs() < 0.01);
            prev = g;
        }
        // Trigger fade-out right at midpoint (~0.5) — amplitude must stay continuous!
        fade.trigger_fade_out();
        let after_rev = fade.next_gain();
        assert!(
            (after_rev - prev).abs() < 0.02,
            "Mid-fade reversal jumped from {prev} to {after_rev}"
        );
        for _ in 0..300 {
            fade.next_gain();
        }
        assert_eq!(fade.state(), FadeState::Silent);
        assert_eq!(fade.next_gain(), 0.0);
    }

    #[test]
    fn smooth_gain_converges_without_zipper() {
        let mut sg = SmoothGain::new(48_000.0, 8.0, 1.0);
        let mut prev = 1.0_f32;
        for _ in 0..2500 {
            let cur = sg.next(0.5);
            assert!(cur <= prev + 1e-6);
            assert!((prev - cur).abs() < 0.005);
            prev = cur;
        }
        assert!((prev - 0.5).abs() < 0.01);
    }

    #[test]
    fn crossfader_hann_unity_and_click_free_phase_snap() {
        let mut xf = PhaseCrossfader::new(48_000, 12.0); // 576 samples
        let n = xf.len();
        assert_eq!(n, 576);

        // 1. Constant DC unity gain (w_old + w_new == 1.00000 across all 576 samples)
        xf.tail_buf_mut().fill(1.0);
        xf.start(n);
        assert!(xf.is_active());
        for i in 0..n {
            let y = xf.process(1.0);
            assert!(
                (y - 1.0).abs() < 1e-6,
                "Expected exact DC unity gain 1.0 at sample {i}, got {y}"
            );
        }
        assert!(!xf.is_active());
        // Passthrough once finished
        assert_eq!(xf.process(-0.42), -0.42);

        // 2. Smooth 8 ms phase snap on a 440 Hz sine wave produces zero discontinuity pop
        let freq = 440.0_f32;
        let sr = 48_000.0_f32;
        let jump_samples = 384.0_f32; // 8 ms jump
        for i in 0..n {
            xf.tail_buf_mut()[i] = (2.0 * PI * freq * (i as f32) / sr).sin() * 0.5;
        }
        xf.start(n);
        let mut prev = (2.0 * PI * freq * (-1.0) / sr).sin() * 0.5;
        let mut max_step = 0.0_f32;
        for i in 0..n {
            let new_s = (2.0 * PI * freq * ((i as f32) + jump_samples) / sr).sin() * 0.5;
            let y = xf.process(new_s);
            max_step = max_step.max((y - prev).abs());
            prev = y;
        }
        assert!(
            max_step < 0.04,
            "12 ms Hann phase snap should be completely click-free (max delta < 0.04), got {max_step}"
        );
    }

    #[test]
    fn dsp_nan_denormal_resilience_and_crossfader_no_truncation() {
        assert_eq!(db_to_linear(f32::NAN), 0.0);
        assert_eq!(db_to_linear(f32::INFINITY), 0.0);
        assert_eq!(db_to_linear(f32::NEG_INFINITY), 0.0);
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);
        assert_eq!(soft_clip(1e-40), 0.0);

        let mut sg = SmoothGain::new(48_000.0, 8.0, 1.0);
        for _ in 0..20_000 {
            assert!(sg.next(0.0).is_finite());
        }
        assert_eq!(sg.next(0.0), 0.0);
        assert_eq!(sg.next(f64::NAN), 0.0);

        // Negative or NaN max_delay_ms must never panic in clamp
        let mut dl = FractionalDelayLine::new(48_000, -5.0);
        assert_eq!(dl.process(f32::NAN, f64::NAN), 0.0);
        let mut dl2 = FractionalDelayLine::new(48_000, 50.0);
        dl2.set_delay_immediate(480.0);
        for _ in 0..10 {
            dl2.process(0.9, 480.0);
        }
        dl2.clear_keeping_delay();
        assert_eq!(dl2.process(0.0, 480.0), 0.0);

        // start(192) must never permanently truncate tail_buf_mut() capacity
        let mut xf = PhaseCrossfader::new(48_000, 12.0);
        assert_eq!(xf.capacity(), 576);
        xf.start(192);
        assert_eq!(xf.len(), 192);
        for _ in 0..192 {
            let _ = xf.process(0.0);
        }
        assert!(!xf.is_active());
        assert_eq!(xf.tail_buf_mut().len(), 576);
        assert_eq!(xf.len(), 576);
    }
}
