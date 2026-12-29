use crate::graph::AudioProcessor;
use rig_core::{LooperTelemetry, ParameterDescriptor};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;

/// Maximum stereo loop recording length in seconds (10 minutes).
pub const LOOPER_MAX_SECONDS: f32 = 600.0;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LooperCommand {
    None = 0,
    Record = 1,
    Dub = 2,
    Play = 3,
    Stop = 4,
    Clear = 5,
}

impl LooperCommand {
    pub fn from_action_str(action: &str) -> Option<Self> {
        match action.trim().to_ascii_lowercase().as_str() {
            "record" | "rec" => Some(Self::Record),
            "dub" | "overdub" => Some(Self::Dub),
            "play" => Some(Self::Play),
            "stop" => Some(Self::Stop),
            "clear" => Some(Self::Clear),
            _ => None,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Record,
            2 => Self::Dub,
            3 => Self::Play,
            4 => Self::Stop,
            5 => Self::Clear,
            _ => Self::None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LooperState {
    Empty = 0,
    Recording = 1,
    Playing = 2,
    Overdubbing = 3,
    Stopped = 4,
}

impl LooperState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Recording => "recording",
            Self::Playing => "playing",
            Self::Overdubbing => "overdubbing",
            Self::Stopped => "stopped",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Recording,
            2 => Self::Playing,
            3 => Self::Overdubbing,
            4 => Self::Stopped,
            _ => Self::Empty,
        }
    }
}

/// Lock-free atomic bridge between the control/UI/MIDI thread and the real-time `LooperBlock`.
pub struct LooperSharedState {
    pending_cmd: AtomicU8,
    state: AtomicU8,
    pos_frames: AtomicU32,
    len_frames: AtomicU32,
    max_frames: AtomicU32,
    sample_rate: AtomicU32,
    overdubs: AtomicU32,
}

impl LooperSharedState {
    fn new(sample_rate: u32, max_frames: usize) -> Self {
        Self {
            pending_cmd: AtomicU8::new(LooperCommand::None as u8),
            state: AtomicU8::new(LooperState::Empty as u8),
            pos_frames: AtomicU32::new(0),
            len_frames: AtomicU32::new(0),
            max_frames: AtomicU32::new(max_frames.min(u32::MAX as usize) as u32),
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            overdubs: AtomicU32::new(0),
        }
    }

    /// Queue a transport command atomically without locking the audio thread.
    pub fn send_command(&self, cmd: LooperCommand) {
        self.pending_cmd.store(cmd as u8, Ordering::Release);
    }

    /// Read a lock-free telemetry snapshot for UI streaming.
    pub fn snapshot(&self, slot: usize) -> LooperTelemetry {
        let sr = self.sample_rate.load(Ordering::Relaxed).max(1) as f32;
        let st = LooperState::from_u8(self.state.load(Ordering::Acquire));
        let pos = self.pos_frames.load(Ordering::Relaxed) as f32 / sr;
        let len = self.len_frames.load(Ordering::Relaxed) as f32 / sr;
        let max = self.max_frames.load(Ordering::Relaxed) as f32 / sr;
        let overdubs = self.overdubs.load(Ordering::Relaxed);
        LooperTelemetry {
            slot,
            state: st.as_str().to_string(),
            position_secs: pos,
            duration_secs: len,
            max_secs: max,
            overdubs,
        }
    }
}

#[inline]
fn soft_limit_overdub(x: f32) -> f32 {
    // Transparent linear headroom up to ±1.25, then gentle tanh saturation up to ±2.0
    // so stacked overdub layers never wrap or clip harshly.
    let ax = x.abs();
    if ax <= 1.25 {
        x
    } else {
        let excess = (ax - 1.25) / 0.75;
        x.signum() * (1.25 + 0.75 * excess.tanh())
    }
}

/// Built-in 10-minute stereo guitar looper (`builtin:looper`).
///
/// Pre-allocates stereo buffers on creation (off the real-time thread) so `process()`
/// performs zero allocations, zero locks, and O(1) `Clear`.
pub struct LooperBlock {
    sr: f32,
    max_frames: usize,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    state: LooperState,
    pos: usize,
    loop_len: usize,
    overdubs: u32,
    /// Loop playback level parameter (0.0..=1.0, default 0.85).
    mix_param: f32,
    mix_smooth: f32,
    /// Smooth 5 ms playback output envelope to prevent clicks on Play/Stop/Clear/Rec transitions.
    play_gain: f32,
    /// Smooth 4 ms overdub input punch-in/out envelope.
    dub_gain: f32,
    shared: Arc<LooperSharedState>,
}

impl LooperBlock {
    pub fn new(sample_rate: f32) -> Self {
        Self::new_with_max_secs(sample_rate, LOOPER_MAX_SECONDS)
    }

    pub fn new_with_max_secs(sample_rate: f32, max_secs: f32) -> Self {
        let sr = sample_rate.max(8000.0);
        let max_frames = ((max_secs.max(0.1) * sr).round() as usize).max(64);
        let shared = Arc::new(LooperSharedState::new(sr.round() as u32, max_frames));
        Self {
            sr,
            max_frames,
            buf_l: vec![0.0; max_frames],
            buf_r: vec![0.0; max_frames],
            state: LooperState::Empty,
            pos: 0,
            loop_len: 0,
            overdubs: 0,
            mix_param: 0.85,
            mix_smooth: 0.85,
            play_gain: 0.0,
            dub_gain: 0.0,
            shared,
        }
    }

    /// Apply a short 4 ms cosine taper at the start & end seam of a newly recorded loop
    /// so wrap-around playback is completely click-free.
    fn smooth_loop_seam(&mut self) {
        if self.loop_len < 16 {
            return;
        }
        let fade = ((0.004 * self.sr) as usize)
            .max(4)
            .min(self.loop_len / 4);
        let denom = fade as f32;
        for i in 0..fade {
            let t = (i as f32) / denom;
            let w = 0.5 - 0.5 * (std::f32::consts::PI * t).cos();
            // Fade-in head
            self.buf_l[i] *= w;
            self.buf_r[i] *= w;
            // Fade-out tail
            let tail = self.loop_len - 1 - i;
            self.buf_l[tail] *= w;
            self.buf_r[tail] *= w;
        }
    }

    fn apply_command(&mut self, cmd: LooperCommand) {
        match cmd {
            LooperCommand::None => {}
            LooperCommand::Record => {
                if self.state == LooperState::Recording {
                    // Pressing Record again closes the initial loop and immediately plays it.
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.state = LooperState::Playing;
                    } else {
                        self.state = LooperState::Empty;
                    }
                } else {
                    // Start a fresh recording from 0:00 (O(1) — no 28M-sample zero fill!).
                    self.loop_len = 0;
                    self.pos = 0;
                    self.overdubs = 0;
                    self.dub_gain = 0.0;
                    self.state = LooperState::Recording;
                }
            }
            LooperCommand::Dub => match self.state {
                LooperState::Empty => {
                    // Hitting Dub on an empty looper begins recording immediately.
                    self.loop_len = 0;
                    self.pos = 0;
                    self.overdubs = 0;
                    self.state = LooperState::Recording;
                }
                LooperState::Recording => {
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.overdubs = self.overdubs.saturating_add(1);
                        self.state = LooperState::Overdubbing;
                    }
                }
                LooperState::Playing | LooperState::Stopped => {
                    if self.loop_len > 0 {
                        if self.state == LooperState::Stopped {
                            self.pos = 0;
                        }
                        self.overdubs = self.overdubs.saturating_add(1);
                        self.state = LooperState::Overdubbing;
                    }
                }
                LooperState::Overdubbing => {
                    // Toggle out of Overdub back into Play seamlessly.
                    self.state = LooperState::Playing;
                }
            },
            LooperCommand::Play => match self.state {
                LooperState::Recording => {
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.state = LooperState::Playing;
                    } else {
                        self.state = LooperState::Empty;
                    }
                }
                LooperState::Stopped => {
                    if self.loop_len > 0 {
                        self.pos = 0;
                        self.state = LooperState::Playing;
                    }
                }
                LooperState::Overdubbing => {
                    self.state = LooperState::Playing;
                }
                LooperState::Playing | LooperState::Empty => {}
            },
            LooperCommand::Stop => match self.state {
                LooperState::Recording => {
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.state = LooperState::Stopped;
                    } else {
                        self.state = LooperState::Empty;
                    }
                }
                LooperState::Playing | LooperState::Overdubbing => {
                    self.pos = 0;
                    self.state = LooperState::Stopped;
                }
                LooperState::Stopped | LooperState::Empty => {}
            },
            LooperCommand::Clear => {
                // O(1) clear: zero audio-thread latency even with a 10-minute buffer.
                self.state = LooperState::Empty;
                self.loop_len = 0;
                self.pos = 0;
                self.overdubs = 0;
                self.dub_gain = 0.0;
            }
        }
    }

    #[inline]
    fn publish_telemetry(&self) {
        self.shared.state.store(self.state as u8, Ordering::Release);
        self.shared
            .pos_frames
            .store(self.pos.min(u32::MAX as usize) as u32, Ordering::Relaxed);
        self.shared
            .len_frames
            .store(self.loop_len.min(u32::MAX as usize) as u32, Ordering::Relaxed);
        self.shared.overdubs.store(self.overdubs, Ordering::Relaxed);
    }
}

impl AudioProcessor for LooperBlock {
    fn process(&mut self, in_l: &[f32], in_r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        let raw_cmd = self
            .shared
            .pending_cmd
            .swap(LooperCommand::None as u8, Ordering::AcqRel);
        if raw_cmd != LooperCommand::None as u8 {
            self.apply_command(LooperCommand::from_u8(raw_cmd));
        }

        let play_ramp = 1.0 / (0.005 * self.sr).max(1.0);
        let dub_ramp = 1.0 / (0.004 * self.sr).max(1.0);
        let mix_coeff = 1.0 - (-1.0 / (0.015 * self.sr)).exp();

        let n = in_l.len().min(in_r.len()).min(out_l.len()).min(out_r.len());
        for i in 0..n {
            let dry_l = in_l[i];
            let dry_r = in_r[i];

            self.mix_smooth += (self.mix_param - self.mix_smooth) * mix_coeff;
            let loop_level = if self.mix_smooth <= 0.001 {
                0.0
            } else {
                self.mix_smooth * self.mix_smooth.sqrt()
            };

            let target_play = match self.state {
                LooperState::Playing | LooperState::Overdubbing if self.loop_len > 0 => 1.0,
                _ => 0.0,
            };
            if self.play_gain < target_play {
                self.play_gain = (self.play_gain + play_ramp).min(target_play);
            } else if self.play_gain > target_play {
                self.play_gain = (self.play_gain - play_ramp).max(target_play);
            }

            let target_dub = if self.state == LooperState::Overdubbing && self.loop_len > 0 {
                1.0
            } else {
                0.0
            };
            if self.dub_gain < target_dub {
                self.dub_gain = (self.dub_gain + dub_ramp).min(target_dub);
            } else if self.dub_gain > target_dub {
                self.dub_gain = (self.dub_gain - dub_ramp).max(target_dub);
            }

            let (mut lp_l, mut lp_r) = (0.0_f32, 0.0_f32);

            match self.state {
                LooperState::Recording => {
                    if self.pos < self.max_frames {
                        self.buf_l[self.pos] = dry_l;
                        self.buf_r[self.pos] = dry_r;
                        self.pos += 1;
                        self.loop_len = self.pos;
                        if self.pos >= self.max_frames {
                            // Hit 10:00 max limit — close loop cleanly and begin playback.
                            self.smooth_loop_seam();
                            self.pos = 0;
                            self.state = LooperState::Playing;
                        }
                    }
                }
                LooperState::Playing | LooperState::Overdubbing => {
                    if self.loop_len > 0 {
                        let idx = self.pos % self.loop_len;
                        lp_l = self.buf_l[idx];
                        lp_r = self.buf_r[idx];
                        if self.dub_gain > 0.0 {
                            self.buf_l[idx] = soft_limit_overdub(lp_l + dry_l * self.dub_gain);
                            self.buf_r[idx] = soft_limit_overdub(lp_r + dry_r * self.dub_gain);
                        }
                        self.pos = idx + 1;
                        if self.pos >= self.loop_len {
                            self.pos = 0;
                        }
                    }
                }
                LooperState::Stopped | LooperState::Empty => {
                    // If play_gain is still ramping down over 5 ms after Stop/Clear, fade smoothly.
                    if self.play_gain > 0.0 && self.loop_len > 0 {
                        let idx = self.pos % self.loop_len;
                        lp_l = self.buf_l[idx];
                        lp_r = self.buf_r[idx];
                    }
                }
            }

            let g = self.play_gain * loop_level;
            out_l[i] = dry_l + lp_l * g;
            out_r[i] = dry_r + lp_r * g;
        }

        self.publish_telemetry();
    }

    fn set_param(&mut self, index: usize, value: f32) {
        if index == 0 {
            self.mix_param = value.clamp(0.0, 1.0);
        }
    }

    fn get_param(&self, index: usize) -> f32 {
        if index == 0 {
            self.mix_param
        } else {
            0.0
        }
    }

    fn parameters(&self) -> Vec<ParameterDescriptor> {
        vec![ParameterDescriptor {
            index: 0,
            name: "Loop Mix".into(),
            unit: "%".into(),
            min: 0.0,
            max: 100.0,
            default_value: 0.85,
            value: self.mix_param,
            is_toggle: false,
            display_value: self.format_param_value(0, self.mix_param),
            ..ParameterDescriptor::default()
        }]
    }

    fn format_param_value(&self, index: usize, value: f32) -> Option<String> {
        if index == 0 {
            let pct = (value.clamp(0.0, 1.0) * 100.0).round();
            Some(format!("{:.0} %", pct))
        } else {
            None
        }
    }

    fn looper_handle(&self) -> Option<Arc<LooperSharedState>> {
        Some(self.shared.clone())
    }

    fn reset(&mut self) {
        self.state = LooperState::Empty;
        self.pos = 0;
        self.loop_len = 0;
        self.overdubs = 0;
        self.play_gain = 0.0;
        self.dub_gain = 0.0;
        self.publish_telemetry();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_looper_record_play_dub_stop_clear_and_mix() {
        let sr = 48_000.0;
        // Use a short 2-second cap in unit test for speed; also assert default capacity separately.
        let mut lp = LooperBlock::new_with_max_secs(sr, 2.0);
        let h = lp.looper_handle().unwrap();
        lp.set_param(0, 1.0); // 100% loop mix (unity)
        lp.mix_smooth = 1.0;

        let n = 1024;
        let in_l = vec![0.4_f32; n];
        let in_r = vec![-0.3_f32; n];
        let mut out_l = vec![0.0_f32; n];
        let mut out_r = vec![0.0_f32; n];

        // 1. Start recording
        h.send_command(LooperCommand::Record);
        lp.process(&in_l, &in_r, &mut out_l, &mut out_r);
        let snap = h.snapshot(2);
        assert_eq!(snap.state, "recording");
        assert!((snap.duration_secs - (n as f32 / sr)).abs() < 1e-4);
        // Dry guitar passes through cleanly during recording
        assert!((out_l[512] - 0.4).abs() < 1e-5);

        // 2. Switch to Play with silent live input
        let silence = vec![0.0_f32; n];
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert_eq!(h.snapshot(2).state, "playing");
        // Mid-loop (well past 5 ms ramp and 4 ms seam taper) should play back recorded 0.4 / -0.3
        assert!((out_l[512] - 0.4).abs() < 1e-3, "got {}", out_l[512]);
        assert!((out_r[512] - (-0.3)).abs() < 1e-3, "got {}", out_r[512]);

        // 3. Dub layers a new 0.25 signal on top of 0.4 -> ~0.65
        let dub_in = vec![0.25_f32; n];
        h.send_command(LooperCommand::Dub);
        lp.process(&dub_in, &silence, &mut out_l, &mut out_r);
        assert_eq!(h.snapshot(2).state, "overdubbing");
        assert_eq!(h.snapshot(2).overdubs, 1);
        // Switch back to Play and verify the overdubbed layer persisted
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.65).abs() < 0.02, "expected ~0.65, got {}", out_l[512]);

        // 4. Loop Mix 0% mutes loop while keeping live dry at unity
        lp.set_param(0, 0.0);
        lp.mix_smooth = 0.0;
        let dry_probe = vec![0.5_f32; n];
        lp.process(&dry_probe, &dry_probe, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.5).abs() < 1e-4, "expected dry 0.5, got {}", out_l[512]);

        // 5. Stop pauses loop while preserving length
        lp.set_param(0, 1.0);
        lp.mix_smooth = 1.0;
        h.send_command(LooperCommand::Stop);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let stopped = h.snapshot(2);
        assert_eq!(stopped.state, "stopped");
        assert!(stopped.duration_secs > 0.01);
        assert!(out_l[n - 1].abs() < 1e-4);

        // 6. Clear resets to Empty in O(1)
        h.send_command(LooperCommand::Clear);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let cleared = h.snapshot(2);
        assert_eq!(cleared.state, "empty");
        assert_eq!(cleared.duration_secs, 0.0);
        assert_eq!(cleared.overdubs, 0);
    }

    #[test]
    fn test_looper_auto_wraps_at_max_length_and_supports_10_minutes() {
        let sr = 48_000.0;
        let mut lp = LooperBlock::new_with_max_secs(sr, 0.1); // 4800 frames
        let h = lp.looper_handle().unwrap();
        let block = vec![0.2_f32; 2500];
        let mut out_l = vec![0.0_f32; 2500];
        let mut out_r = vec![0.0_f32; 2500];

        h.send_command(LooperCommand::Record);
        lp.process(&block, &block, &mut out_l, &mut out_r);
        assert_eq!(h.snapshot(0).state, "recording");
        lp.process(&block, &block, &mut out_l, &mut out_r);
        // Exceeding max_frames (5000 > 4800) must auto-transition cleanly to Playing
        let snap = h.snapshot(0);
        assert_eq!(snap.state, "playing");
        assert!((snap.duration_secs - 0.1).abs() < 1e-4);

        // Verify default constructor provisions full 10 minutes (600 s)
        let full = LooperBlock::new(48_000.0);
        let full_snap = full.looper_handle().unwrap().snapshot(0);
        assert!((full_snap.max_secs - 600.0).abs() < 1e-3);
    }
}
