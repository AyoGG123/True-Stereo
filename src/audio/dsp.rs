use crate::audio::realtime::PinnedF32Buffer;
use crate::config::ChannelMapMode;
use std::f32::consts::PI;

/// Convert decibels to linear amplitude gain (values <= -90 dB map cleanly to 0.0).
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    if db <= -90.0 {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Zipper-free one-pole gain smoother operating in f64 for artifact-free volume changes.
pub struct SmoothGain {
    current: f64,
    coeff: f64,
}

impl SmoothGain {
    pub fn new(sample_rate: f64, time_constant_ms: f64, initial: f64) -> Self {
        let tau_samples = (sample_rate * time_constant_ms * 0.001).max(1.0);
        let coeff = (-1.0 / tau_samples).exp();
        Self {
            current: initial,
            coeff,
        }
    }

    #[inline]
    pub fn next(&mut self, target: f64) -> f32 {
        self.current = target + self.coeff * (self.current - target);
        self.current as f32
    }

    #[inline]
    pub fn snap(&mut self, value: f64) {
        self.current = value;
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
        let max_delay_samples = (sample_rate as f64 * max_delay_ms as f64 * 0.001).ceil();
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

    #[inline]
    pub fn process(&mut self, input: f32, target_delay_samples: f64) -> f32 {
        let target = target_delay_samples.clamp(0.0, self.max_delay_samples);
        let diff = target - self.current_delay_samples;
        if diff.abs() < 1e-4 && target < 1e-4 {
            // Fast path for wired/USB devices with 0.0 ms delay
            let idx = self.write_idx & self.mask;
            self.buf.as_mut_slice()[idx] = input;
            self.write_idx = self.write_idx.wrapping_add(1);
            self.current_delay_samples = 0.0;
            return input;
        }

        if diff.abs() <= self.slew_per_sample {
            self.current_delay_samples = target;
        } else {
            self.current_delay_samples += diff.signum() * self.slew_per_sample;
        }

        let w = self.write_idx & self.mask;
        self.buf.as_mut_slice()[w] = input;

        let d_floor = self.current_delay_samples.floor() as usize;
        let frac = (self.current_delay_samples - d_floor as f64) as f32;
        let idx0 = self.write_idx.wrapping_sub(d_floor) & self.mask;
        let idx1 = self.write_idx.wrapping_sub(d_floor + 1) & self.mask;

        let s = self.buf.as_slice();
        let y = s[idx0] + frac * (s[idx1] - s[idx0]);

        self.write_idx = self.write_idx.wrapping_add(1);
        y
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
    if x.abs() <= 0.98 {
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
    len: usize,
    active: bool,
}

impl PhaseCrossfader {
    pub fn new(sample_rate: u32, crossfade_ms: f32) -> Self {
        let len = ((sample_rate as f32 * crossfade_ms * 0.001).round() as usize).clamp(64, 2048);
        Self {
            old_tail: PinnedF32Buffer::new_zeroed(len),
            pos: 0,
            len,
            active: false,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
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

    /// Writable slice to populate with `len()` samples from the pre-jump timeline.
    pub fn tail_buf_mut(&mut self) -> &mut [f32] {
        &mut self.old_tail.as_mut_slice()[..self.len]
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
            self.len = clamped;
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
        if !self.active {
            return new_sample;
        }
        let t = (self.pos as f32) / (self.len as f32);
        let w_new = 0.5 * (1.0 - (PI * t).cos());
        let w_old = 1.0 - w_new;
        let old_s = self.old_tail.as_slice()[self.pos];
        self.pos += 1;
        if self.pos >= self.len {
            self.active = false;
            self.pos = 0;
        }
        old_s * w_old + new_sample * w_new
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
        // Settle to fractional 10.5 samples
        for _ in 0..1000 {
            dl.process(0.0, 10.5);
        }
        dl.process(1.0, 10.5);
        for _ in 0..9 {
            assert_eq!(dl.process(0.0, 10.5), 0.0);
        }
        let s10 = dl.process(0.0, 10.5);
        let s11 = dl.process(0.0, 10.5);
        assert!((s10 - 0.5).abs() < 1e-4, "expected 0.5 at 10.5 tap, got {s10}");
        assert!((s11 - 0.5).abs() < 1e-4, "expected 0.5 at 11.5 tap, got {s11}");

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
}
