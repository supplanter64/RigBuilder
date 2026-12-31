use crate::graph::AudioProcessor;
use rig_core::{LooperTelemetry, ParameterDescriptor};
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;

/// Maximum stereo loop recording length in seconds (10 minutes).
pub const LOOPER_MAX_SECONDS: f32 = 600.0;

/// Available count-in options (0 = Off, or 2, 4, 6, 8 metronome clicks at global tempo).
pub const LOOPER_COUNT_IN_OPTIONS: [(&str, u8); 5] = [
    ("Off", 0),
    ("2 Clicks", 2),
    ("4 Clicks", 4),
    ("6 Clicks", 6),
    ("8 Clicks", 8),
];

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LooperCommand {
    None = 0,
    Record = 1,
    Dub = 2,
    Play = 3,
    Stop = 4,
    Clear = 5,
    Pause = 6,
    Undo = 7,
    Redo = 8,
}

impl LooperCommand {
    pub fn from_action_str(action: &str) -> Option<Self> {
        match action.trim().to_ascii_lowercase().as_str() {
            "record" | "rec" => Some(Self::Record),
            "dub" | "overdub" => Some(Self::Dub),
            "play" => Some(Self::Play),
            "pause" | "resume" | "pause_resume" => Some(Self::Pause),
            "stop" => Some(Self::Stop),
            "clear" => Some(Self::Clear),
            "undo" => Some(Self::Undo),
            "redo" => Some(Self::Redo),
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
            6 => Self::Pause,
            7 => Self::Undo,
            8 => Self::Redo,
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
    Paused = 5,
    CountingIn = 6,
}

impl LooperState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Recording => "recording",
            Self::Playing => "playing",
            Self::Overdubbing => "overdubbing",
            Self::Stopped => "stopped",
            Self::Paused => "paused",
            Self::CountingIn => "count_in",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Recording,
            2 => Self::Playing,
            3 => Self::Overdubbing,
            4 => Self::Stopped,
            5 => Self::Paused,
            6 => Self::CountingIn,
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
    can_undo: AtomicBool,
    can_redo: AtomicBool,
    count_in_beat: AtomicU8,
    count_in_total: AtomicU8,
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
            can_undo: AtomicBool::new(false),
            can_redo: AtomicBool::new(false),
            count_in_beat: AtomicU8::new(0),
            count_in_total: AtomicU8::new(0),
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
            can_undo: self.can_undo.load(Ordering::Relaxed),
            can_redo: self.can_redo.load(Ordering::Relaxed),
            count_in_beat: self.count_in_beat.load(Ordering::Relaxed),
            count_in_total: self.count_in_total.load(Ordering::Relaxed),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndoMode {
    None,
    /// Last action was a fresh recording; `dub_l/dub_r` hold the previous loop (`prev_len`).
    Recording {
        prev_len: usize,
        prev_overdubs: u32,
        undone: bool,
    },
    /// Last action was an overdub layer tagged with `active_dub_gen`.
    Dub { undone: bool },
}

/// Built-in 10-minute stereo guitar looper (`builtin:looper`).
///
/// Pre-allocates stereo buffers on creation (off the real-time thread) so `process()`
/// performs zero allocations, zero locks, O(1) `Clear`, and click-free Undo/Redo,
/// Pause/Resume, and tempo-synced metronome Count-In.
pub struct LooperBlock {
    sr: f32,
    max_frames: usize,
    /// Primary stereo loop buffer.
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    /// Secondary stereo bank: holds either the latest overdub layer (tagged by `dub_gen`)
    /// or the previous loop snapshot when a fresh recording starts (for O(1) swap Undo/Redo).
    dub_l: Vec<f32>,
    dub_r: Vec<f32>,
    /// Per-frame generation tag for lazy, zero-memcpy overdub layer isolation.
    dub_gen: Vec<u32>,
    next_gen: u32,
    committed_gen: u32,
    active_dub_gen: u32,
    dub_visible: bool,
    undo_mode: UndoMode,

    state: LooperState,
    pos: usize,
    loop_len: usize,
    overdubs: u32,

    /// Parameter 0: Loop playback level (0.0..=1.0, default 0.85).
    mix_param: f32,
    mix_smooth: f32,
    /// Parameter 1: Count-in choice normalized (Off, 2, 4, 6, 8 clicks).
    count_in_param: f32,
    /// Global tempo synced from `DspGraph::set_tempo`.
    tempo_bpm: f32,

    // Count-in metronome state
    count_in_beat: u8,
    count_in_total: u8,
    count_in_beat_pos: usize,
    click_phase: f32,
    click_freq: f32,
    click_env: f32,
    click_decay: f32,

    /// Smooth 5 ms playback output envelope to prevent clicks on Play/Pause/Stop/Clear/Rec transitions.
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
            dub_l: vec![0.0; max_frames],
            dub_r: vec![0.0; max_frames],
            dub_gen: vec![0; max_frames],
            next_gen: 0,
            committed_gen: 0,
            active_dub_gen: 0,
            dub_visible: false,
            undo_mode: UndoMode::None,
            state: LooperState::Empty,
            pos: 0,
            loop_len: 0,
            overdubs: 0,
            mix_param: 0.85,
            mix_smooth: 0.85,
            count_in_param: 0.0,
            tempo_bpm: 120.0,
            count_in_beat: 0,
            count_in_total: 0,
            count_in_beat_pos: 0,
            click_phase: 0.0,
            click_freq: 1000.0,
            click_env: 0.0,
            click_decay: 0.995,
            play_gain: 0.0,
            dub_gain: 0.0,
            shared,
        }
    }

    #[inline]
    fn count_in_idx_from_norm(v: f32) -> usize {
        let max_i = LOOPER_COUNT_IN_OPTIONS.len() - 1;
        (v.clamp(0.0, 1.0) * (max_i as f32)).round() as usize
    }

    #[inline]
    pub fn count_in_clicks(&self) -> u8 {
        LOOPER_COUNT_IN_OPTIONS[Self::count_in_idx_from_norm(self.count_in_param)].1
    }

    #[inline]
    fn frames_per_beat(&self) -> usize {
        let bpm = self.tempo_bpm.clamp(30.0, 260.0);
        ((60.0 / bpm) * self.sr).round().max(64.0) as usize
    }

    fn trigger_click(&mut self, beat_1based: u8) {
        // Accent Beat 1 (and Beat 5 on 6/8-click count-ins) with a crisp higher woodblock pitch.
        let accented = (beat_1based.saturating_sub(1) % 4) == 0;
        self.click_phase = 0.0;
        self.click_freq = if accented { 1480.0 } else { 980.0 };
        self.click_env = if accented { 0.38 } else { 0.26 };
        let decay_secs = if accented { 0.018 } else { 0.013 };
        self.click_decay = (-1.0 / (decay_secs * self.sr)).exp();
    }

    #[inline]
    fn next_click_sample(&mut self) -> f32 {
        if self.click_env <= 1e-5 {
            self.click_env = 0.0;
            return 0.0;
        }
        let s = (self.click_phase.sin() + 0.25 * (self.click_phase * 2.0).sin()) * self.click_env;
        self.click_phase += 2.0 * PI * self.click_freq / self.sr;
        if self.click_phase >= 2.0 * PI {
            self.click_phase -= 2.0 * PI;
        }
        self.click_env *= self.click_decay;
        s
    }

    /// Merge all frames tagged with `gen_id` from `dub` into `buf`.
    fn flush_dub_gen_into_base(&mut self, gen_id: u32) {
        if gen_id == 0 || self.loop_len == 0 {
            return;
        }
        let len = self.loop_len.min(self.max_frames);
        for i in 0..len {
            if self.dub_gen[i] == gen_id {
                self.buf_l[i] = soft_limit_overdub(self.buf_l[i] + self.dub_l[i]);
                self.buf_r[i] = soft_limit_overdub(self.buf_r[i] + self.dub_r[i]);
                self.dub_gen[i] = 0;
            }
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
            let w = 0.5 - 0.5 * (PI * t).cos();
            // Fade-in head
            self.buf_l[i] *= w;
            self.buf_r[i] *= w;
            // Fade-out tail
            let tail = self.loop_len - 1 - i;
            self.buf_l[tail] *= w;
            self.buf_r[tail] *= w;
        }
    }

    fn begin_fresh_recording(&mut self) {
        // Materialize any active/committed dub layers into `buf` before swapping into undo snapshot.
        if self.loop_len > 0 {
            if self.committed_gen > 0 {
                let cg = self.committed_gen;
                self.flush_dub_gen_into_base(cg);
                self.committed_gen = 0;
            }
            if self.dub_visible && self.active_dub_gen > 0 {
                let ag = self.active_dub_gen;
                self.flush_dub_gen_into_base(ag);
            }
        }
        let prev_len = self.loop_len;
        let prev_overdubs = self.overdubs;
        // O(1) bank swap: `dub_l/dub_r` now preserves the complete previous loop for Undo!
        std::mem::swap(&mut self.buf_l, &mut self.dub_l);
        std::mem::swap(&mut self.buf_r, &mut self.dub_r);
        self.committed_gen = 0;
        self.active_dub_gen = 0;
        self.dub_visible = false;
        self.undo_mode = UndoMode::Recording {
            prev_len,
            prev_overdubs,
            undone: false,
        };
        self.loop_len = 0;
        self.pos = 0;
        self.overdubs = 0;
        self.dub_gain = 0.0;
        self.count_in_beat = 0;
        self.count_in_total = 0;
        self.count_in_beat_pos = 0;
        self.state = LooperState::Recording;
    }

    fn begin_overdub(&mut self) {
        if self.loop_len == 0 {
            return;
        }
        // Flush any unmerged older committed layer before promoting the current active dub layer.
        if self.committed_gen > 0 {
            let cg = self.committed_gen;
            self.flush_dub_gen_into_base(cg);
            self.committed_gen = 0;
        }
        if self.dub_visible && self.active_dub_gen > 0 {
            self.committed_gen = self.active_dub_gen;
        }
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        if self.next_gen == self.committed_gen {
            self.next_gen = self.next_gen.wrapping_add(1).max(1);
        }
        self.active_dub_gen = self.next_gen;
        self.dub_visible = true;
        self.undo_mode = UndoMode::Dub { undone: false };
        self.overdubs = self.overdubs.saturating_add(1);
        self.state = LooperState::Overdubbing;
    }

    fn can_undo(&self) -> bool {
        match self.undo_mode {
            UndoMode::None => false,
            UndoMode::Recording { undone, .. } => !undone && (self.loop_len > 0 || self.state == LooperState::Recording),
            UndoMode::Dub { undone } => !undone && self.loop_len > 0 && self.active_dub_gen > 0,
        }
    }

    fn can_redo(&self) -> bool {
        match self.undo_mode {
            UndoMode::None => false,
            UndoMode::Recording { undone, prev_len, .. } => undone && prev_len > 0,
            UndoMode::Dub { undone } => undone && self.loop_len > 0 && self.active_dub_gen > 0,
        }
    }

    fn cancel_count_in(&mut self) {
        self.count_in_beat = 0;
        self.count_in_total = 0;
        self.count_in_beat_pos = 0;
        self.click_env = 0.0;
        self.state = if self.loop_len > 0 {
            LooperState::Stopped
        } else {
            LooperState::Empty
        };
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
                } else if self.state == LooperState::CountingIn {
                    // Pressing Record during count-in jumps straight into recording immediately.
                    self.click_env = 0.0;
                    self.begin_fresh_recording();
                } else {
                    let clicks = self.count_in_clicks();
                    if clicks > 0 {
                        self.count_in_total = clicks;
                        self.count_in_beat = 1;
                        self.count_in_beat_pos = 0;
                        self.dub_gain = 0.0;
                        self.state = LooperState::CountingIn;
                        self.trigger_click(1);
                    } else {
                        self.begin_fresh_recording();
                    }
                }
            }
            LooperCommand::Dub => match self.state {
                LooperState::Empty => {
                    // Hitting Dub on an empty looper respects Count-In just like Record.
                    let clicks = self.count_in_clicks();
                    if clicks > 0 {
                        self.count_in_total = clicks;
                        self.count_in_beat = 1;
                        self.count_in_beat_pos = 0;
                        self.dub_gain = 0.0;
                        self.state = LooperState::CountingIn;
                        self.trigger_click(1);
                    } else {
                        self.begin_fresh_recording();
                    }
                }
                LooperState::CountingIn => {
                    self.click_env = 0.0;
                    self.begin_fresh_recording();
                }
                LooperState::Recording => {
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.begin_overdub();
                    }
                }
                LooperState::Playing | LooperState::Stopped | LooperState::Paused => {
                    if self.loop_len > 0 {
                        if self.state == LooperState::Stopped {
                            self.pos = 0;
                        }
                        self.begin_overdub();
                    }
                }
                LooperState::Overdubbing => {
                    // Toggle out of Overdub back into Play seamlessly.
                    self.state = LooperState::Playing;
                }
            },
            LooperCommand::Play => match self.state {
                LooperState::CountingIn => {
                    self.cancel_count_in();
                    if self.loop_len > 0 {
                        self.pos = 0;
                        self.state = LooperState::Playing;
                    }
                }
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
                LooperState::Paused => {
                    if self.loop_len > 0 {
                        self.state = LooperState::Playing;
                    }
                }
                LooperState::Overdubbing => {
                    self.state = LooperState::Playing;
                }
                LooperState::Playing | LooperState::Empty => {}
            },
            LooperCommand::Pause => match self.state {
                LooperState::CountingIn => {
                    self.cancel_count_in();
                }
                LooperState::Playing | LooperState::Overdubbing => {
                    // Preserve exact `pos` so Resume continues seamlessly from this spot.
                    self.state = LooperState::Paused;
                }
                LooperState::Recording => {
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.state = LooperState::Paused;
                    } else {
                        self.state = LooperState::Empty;
                    }
                }
                LooperState::Paused => {
                    if self.loop_len > 0 {
                        self.state = LooperState::Playing;
                    }
                }
                LooperState::Stopped => {
                    if self.loop_len > 0 {
                        self.state = LooperState::Playing;
                    }
                }
                LooperState::Empty => {}
            },
            LooperCommand::Stop => match self.state {
                LooperState::CountingIn => {
                    self.cancel_count_in();
                }
                LooperState::Recording => {
                    if self.loop_len > 0 {
                        self.smooth_loop_seam();
                        self.pos = 0;
                        self.state = LooperState::Stopped;
                    } else {
                        self.state = LooperState::Empty;
                    }
                }
                LooperState::Playing | LooperState::Overdubbing | LooperState::Paused => {
                    self.pos = 0;
                    self.state = LooperState::Stopped;
                }
                LooperState::Stopped | LooperState::Empty => {}
            },
            LooperCommand::Undo => {
                if self.state == LooperState::CountingIn {
                    self.cancel_count_in();
                    return;
                }
                match self.undo_mode {
                    UndoMode::Dub { undone: false } if self.loop_len > 0 && self.active_dub_gen > 0 => {
                        if self.state == LooperState::Overdubbing {
                            self.state = LooperState::Playing;
                            self.dub_gain = 0.0;
                        }
                        self.dub_visible = false;
                        self.overdubs = self.overdubs.saturating_sub(1);
                        self.undo_mode = UndoMode::Dub { undone: true };
                    }
                    UndoMode::Recording {
                        prev_len,
                        prev_overdubs,
                        undone: false,
                    } => {
                        if self.state == LooperState::Recording && self.loop_len > 0 {
                            self.smooth_loop_seam();
                        }
                        let cur_len = self.loop_len;
                        let cur_overdubs = self.overdubs;
                        std::mem::swap(&mut self.buf_l, &mut self.dub_l);
                        std::mem::swap(&mut self.buf_r, &mut self.dub_r);
                        self.loop_len = prev_len;
                        self.overdubs = prev_overdubs;
                        self.dub_gain = 0.0;
                        self.committed_gen = 0;
                        self.active_dub_gen = 0;
                        self.dub_visible = false;
                        self.undo_mode = UndoMode::Recording {
                            prev_len: cur_len,
                            prev_overdubs: cur_overdubs,
                            undone: true,
                        };
                        if self.loop_len == 0 {
                            self.pos = 0;
                            self.state = LooperState::Empty;
                        } else {
                            self.pos %= self.loop_len;
                            if self.state == LooperState::Recording || self.state == LooperState::Overdubbing {
                                self.state = LooperState::Playing;
                            }
                        }
                    }
                    _ => {}
                }
            }
            LooperCommand::Redo => {
                if self.state == LooperState::CountingIn {
                    return;
                }
                match self.undo_mode {
                    UndoMode::Dub { undone: true } if self.loop_len > 0 && self.active_dub_gen > 0 => {
                        self.dub_visible = true;
                        self.overdubs = self.overdubs.saturating_add(1);
                        self.undo_mode = UndoMode::Dub { undone: false };
                    }
                    UndoMode::Recording {
                        prev_len,
                        prev_overdubs,
                        undone: true,
                    } if prev_len > 0 => {
                        let cur_len = self.loop_len;
                        let cur_overdubs = self.overdubs;
                        std::mem::swap(&mut self.buf_l, &mut self.dub_l);
                        std::mem::swap(&mut self.buf_r, &mut self.dub_r);
                        self.loop_len = prev_len;
                        self.overdubs = prev_overdubs;
                        self.dub_gain = 0.0;
                        self.committed_gen = 0;
                        self.active_dub_gen = 0;
                        self.dub_visible = false;
                        self.undo_mode = UndoMode::Recording {
                            prev_len: cur_len,
                            prev_overdubs: cur_overdubs,
                            undone: false,
                        };
                        self.pos %= self.loop_len;
                        if self.state == LooperState::Empty {
                            self.pos = 0;
                            self.state = LooperState::Playing;
                        }
                    }
                    _ => {}
                }
            }
            LooperCommand::Clear => {
                // O(1) clear: zero audio-thread latency even with a 10-minute buffer.
                self.state = LooperState::Empty;
                self.loop_len = 0;
                self.pos = 0;
                self.overdubs = 0;
                self.dub_gain = 0.0;
                self.committed_gen = 0;
                self.active_dub_gen = 0;
                self.dub_visible = false;
                self.undo_mode = UndoMode::None;
                self.count_in_beat = 0;
                self.count_in_total = 0;
                self.count_in_beat_pos = 0;
                self.click_env = 0.0;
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
        self.shared.can_undo.store(self.can_undo(), Ordering::Relaxed);
        self.shared.can_redo.store(self.can_redo(), Ordering::Relaxed);
        self.shared
            .count_in_beat
            .store(self.count_in_beat, Ordering::Relaxed);
        self.shared
            .count_in_total
            .store(self.count_in_total, Ordering::Relaxed);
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
        let beat_frames = self.frames_per_beat();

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
            let mut click_s = 0.0_f32;

            if self.state == LooperState::CountingIn {
                // Advance count-in beat clock; transition to Recording on the exact downbeat!
                if self.count_in_beat_pos >= beat_frames {
                    self.count_in_beat_pos = 0;
                    if self.count_in_beat >= self.count_in_total {
                        // Count-in complete — begin recording on this exact sample!
                        self.click_env = 0.0;
                        self.begin_fresh_recording();
                    } else {
                        self.count_in_beat += 1;
                        self.trigger_click(self.count_in_beat);
                    }
                }
                if self.state == LooperState::CountingIn {
                    click_s = self.next_click_sample();
                    self.count_in_beat_pos += 1;
                }
            }

            match self.state {
                LooperState::CountingIn => {
                    // Dry guitar + metronome click only; any lingering loop audio fades smoothly.
                    if self.play_gain > 0.0 && self.loop_len > 0 {
                        let idx = self.pos % self.loop_len;
                        lp_l = self.buf_l[idx];
                        lp_r = self.buf_r[idx];
                    }
                }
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
                        // Lazily fold any previously committed dub layer into `buf` on playhead pass.
                        if self.committed_gen > 0 && self.dub_gen[idx] == self.committed_gen {
                            self.buf_l[idx] = soft_limit_overdub(self.buf_l[idx] + self.dub_l[idx]);
                            self.buf_r[idx] = soft_limit_overdub(self.buf_r[idx] + self.dub_r[idx]);
                            self.dub_gen[idx] = 0;
                        }

                        let base_l = self.buf_l[idx];
                        let base_r = self.buf_r[idx];
                        let has_active_dub =
                            self.dub_visible && self.active_dub_gen > 0 && self.dub_gen[idx] == self.active_dub_gen;
                        lp_l = if has_active_dub {
                            soft_limit_overdub(base_l + self.dub_l[idx])
                        } else {
                            base_l
                        };
                        lp_r = if has_active_dub {
                            soft_limit_overdub(base_r + self.dub_r[idx])
                        } else {
                            base_r
                        };

                        if self.dub_gain > 0.0 && self.active_dub_gen > 0 {
                            if self.dub_gen[idx] != self.active_dub_gen {
                                self.dub_l[idx] = 0.0;
                                self.dub_r[idx] = 0.0;
                                self.dub_gen[idx] = self.active_dub_gen;
                            }
                            self.dub_l[idx] = soft_limit_overdub(self.dub_l[idx] + dry_l * self.dub_gain);
                            self.dub_r[idx] = soft_limit_overdub(self.dub_r[idx] + dry_r * self.dub_gain);
                        }

                        self.pos = idx + 1;
                        if self.pos >= self.loop_len {
                            self.pos = 0;
                        }
                    }
                }
                LooperState::Paused | LooperState::Stopped | LooperState::Empty => {
                    // If play_gain is still ramping down over 5 ms after Pause/Stop/Clear, fade smoothly.
                    if self.play_gain > 0.0 && self.loop_len > 0 {
                        let idx = self.pos % self.loop_len;
                        let base_l = self.buf_l[idx];
                        let base_r = self.buf_r[idx];
                        let has_active_dub =
                            self.dub_visible && self.active_dub_gen > 0 && self.dub_gen[idx] == self.active_dub_gen;
                        lp_l = if has_active_dub {
                            soft_limit_overdub(base_l + self.dub_l[idx])
                        } else {
                            base_l
                        };
                        lp_r = if has_active_dub {
                            soft_limit_overdub(base_r + self.dub_r[idx])
                        } else {
                            base_r
                        };
                    }
                }
            }

            let g = self.play_gain * loop_level;
            out_l[i] = dry_l + lp_l * g + click_s;
            out_r[i] = dry_r + lp_r * g + click_s;
        }

        self.publish_telemetry();
    }

    fn set_param(&mut self, index: usize, value: f32) {
        let v = value.clamp(0.0, 1.0);
        match index {
            0 => self.mix_param = v,
            1 => self.count_in_param = v,
            _ => {}
        }
    }

    fn get_param(&self, index: usize) -> f32 {
        match index {
            0 => self.mix_param,
            1 => self.count_in_param,
            _ => 0.0,
        }
    }

    fn set_tempo(&mut self, bpm: f32) {
        self.tempo_bpm = bpm.clamp(30.0, 260.0);
    }

    fn parameters(&self) -> Vec<ParameterDescriptor> {
        let count_in_choices: Vec<String> = LOOPER_COUNT_IN_OPTIONS
            .iter()
            .map(|(lbl, _)| (*lbl).to_string())
            .collect();
        vec![
            ParameterDescriptor {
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
            },
            ParameterDescriptor {
                index: 1,
                name: "Count-In".into(),
                unit: String::new(),
                min: 0.0,
                max: (LOOPER_COUNT_IN_OPTIONS.len() - 1) as f32,
                default_value: 0.0,
                value: self.count_in_param,
                is_toggle: false,
                kind: "choice".into(),
                value_strings: count_in_choices,
                display_value: self.format_param_value(1, self.count_in_param),
                ..ParameterDescriptor::default()
            },
        ]
    }

    fn format_param_value(&self, index: usize, value: f32) -> Option<String> {
        match index {
            0 => {
                let pct = (value.clamp(0.0, 1.0) * 100.0).round();
                Some(format!("{:.0} %", pct))
            }
            1 => Some(
                LOOPER_COUNT_IN_OPTIONS[Self::count_in_idx_from_norm(value)]
                    .0
                    .to_string(),
            ),
            _ => None,
        }
    }

    fn looper_handle(&self) -> Option<Arc<LooperSharedState>> {
        Some(self.shared.clone())
    }

    fn export_looper_wav(&self) -> Option<(u32, Vec<f32>, Vec<f32>)> {
        let len = self.loop_len.min(self.max_frames);
        if len == 0 {
            return None;
        }
        let mut left = Vec::with_capacity(len);
        let mut right = Vec::with_capacity(len);
        for i in 0..len {
            let mut l = self.buf_l[i];
            let mut r = self.buf_r[i];
            let g = self.dub_gen[i];
            if self.committed_gen > 0 && g == self.committed_gen {
                l = soft_limit_overdub(l + self.dub_l[i]);
                r = soft_limit_overdub(r + self.dub_r[i]);
            } else if self.dub_visible && self.active_dub_gen > 0 && g == self.active_dub_gen {
                l = soft_limit_overdub(l + self.dub_l[i]);
                r = soft_limit_overdub(r + self.dub_r[i]);
            }
            left.push(l);
            right.push(r);
        }
        Some((self.sr.round() as u32, left, right))
    }

    fn load_looper_wav(
        &mut self,
        sample_rate: u32,
        left: &[f32],
        right: &[f32],
    ) -> anyhow::Result<f32> {
        let src_len = left.len().min(right.len());
        if src_len == 0 {
            return Err(anyhow::anyhow!("WAV file contains no audio samples"));
        }
        let src_sr = sample_rate.max(8000) as f64;
        let dst_sr = self.sr.max(8000.0) as f64;

        // Materialize active dubs into `buf` and swap into `dub` so Undo restores the prior loop!
        if self.loop_len > 0 {
            if self.committed_gen > 0 {
                let cg = self.committed_gen;
                self.flush_dub_gen_into_base(cg);
                self.committed_gen = 0;
            }
            if self.dub_visible && self.active_dub_gen > 0 {
                let ag = self.active_dub_gen;
                self.flush_dub_gen_into_base(ag);
            }
        }
        let prev_len = self.loop_len;
        let prev_overdubs = self.overdubs;
        std::mem::swap(&mut self.buf_l, &mut self.dub_l);
        std::mem::swap(&mut self.buf_r, &mut self.dub_r);
        self.committed_gen = 0;
        self.active_dub_gen = 0;
        self.dub_visible = false;
        self.undo_mode = UndoMode::Recording {
            prev_len,
            prev_overdubs,
            undone: false,
        };

        let out_len = if (src_sr - dst_sr).abs() < 1.0 {
            let n = src_len.min(self.max_frames);
            for i in 0..n {
                self.buf_l[i] = if left[i].is_finite() { left[i] } else { 0.0 };
                self.buf_r[i] = if right[i].is_finite() { right[i] } else { 0.0 };
            }
            n
        } else {
            let ratio = src_sr / dst_sr;
            let est = ((src_len as f64) / ratio).round() as usize;
            let n = est.clamp(1, self.max_frames);
            let last_idx = src_len - 1;
            for i in 0..n {
                let pos = (i as f64) * ratio;
                let idx0 = (pos.floor() as usize).min(last_idx);
                let idx1 = (idx0 + 1).min(last_idx);
                let frac = (pos - (idx0 as f64)) as f32;
                let l = left[idx0] * (1.0 - frac) + left[idx1] * frac;
                let r = right[idx0] * (1.0 - frac) + right[idx1] * frac;
                self.buf_l[i] = if l.is_finite() { l } else { 0.0 };
                self.buf_r[i] = if r.is_finite() { r } else { 0.0 };
            }
            n
        };

        self.loop_len = out_len;
        self.pos = 0;
        self.overdubs = 0;
        self.play_gain = 0.0;
        self.dub_gain = 0.0;
        self.count_in_beat = 0;
        self.count_in_total = 0;
        self.count_in_beat_pos = 0;
        self.click_env = 0.0;
        self.state = LooperState::Stopped;
        self.publish_telemetry();
        Ok(out_len as f32 / self.sr)
    }

    fn reset(&mut self) {
        self.state = LooperState::Empty;
        self.pos = 0;
        self.loop_len = 0;
        self.overdubs = 0;
        self.committed_gen = 0;
        self.active_dub_gen = 0;
        self.dub_visible = false;
        self.undo_mode = UndoMode::None;
        self.count_in_beat = 0;
        self.count_in_total = 0;
        self.count_in_beat_pos = 0;
        self.click_env = 0.0;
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
        let mut lp = LooperBlock::new_with_max_secs(sr, 2.0);
        let h = lp.looper_handle().unwrap();
        lp.set_param(0, 1.0);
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
        assert!(snap.can_undo);
        assert!((out_l[512] - 0.4).abs() < 1e-5);

        // 2. Switch to Play with silent live input
        let silence = vec![0.0_f32; n];
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert_eq!(h.snapshot(2).state, "playing");
        assert!((out_l[512] - 0.4).abs() < 1e-3, "got {}", out_l[512]);
        assert!((out_r[512] - (-0.3)).abs() < 1e-3, "got {}", out_r[512]);

        // 3. Dub layers a new 0.25 signal on top of 0.4 -> ~0.65
        let dub_in = vec![0.25_f32; n];
        h.send_command(LooperCommand::Dub);
        lp.process(&dub_in, &silence, &mut out_l, &mut out_r);
        assert_eq!(h.snapshot(2).state, "overdubbing");
        assert_eq!(h.snapshot(2).overdubs, 1);
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.65).abs() < 0.02, "expected ~0.65, got {}", out_l[512]);

        // 4. Loop Mix 0% mutes loop while keeping live dry at unity
        lp.set_param(0, 0.0);
        lp.mix_smooth = 0.0;
        let dry_probe = vec![0.5_f32; n];
        lp.process(&dry_probe, &dry_probe, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.5).abs() < 1e-4, "expected dry 0.5, got {}", out_l[512]);

        // 5. Stop rewinds & pauses loop while preserving length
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
        assert!(!cleared.can_undo);
        assert!(!cleared.can_redo);
    }

    #[test]
    fn test_looper_undo_redo_dub_and_recording() {
        let sr = 48_000.0;
        let mut lp = LooperBlock::new_with_max_secs(sr, 2.0);
        let h = lp.looper_handle().unwrap();
        lp.set_param(0, 1.0);
        lp.mix_smooth = 1.0;

        let n = 1024;
        let base_in = vec![0.4_f32; n];
        let dub_in = vec![0.25_f32; n];
        let silence = vec![0.0_f32; n];
        let mut out_l = vec![0.0_f32; n];
        let mut out_r = vec![0.0_f32; n];

        // Record Loop 1 (0.4) -> Play
        h.send_command(LooperCommand::Record);
        lp.process(&base_in, &base_in, &mut out_l, &mut out_r);
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.4).abs() < 1e-3);

        // Undo initial recording -> Empty (can_redo = true)
        h.send_command(LooperCommand::Undo);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let s1 = h.snapshot(0);
        assert_eq!(s1.state, "empty");
        assert!(!s1.can_undo);
        assert!(s1.can_redo);

        // Redo initial recording -> Playing 0.4 again
        h.send_command(LooperCommand::Redo);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let s2 = h.snapshot(0);
        assert_eq!(s2.state, "playing");
        assert!(s2.can_undo);
        assert!(!s2.can_redo);
        assert!((out_l[512] - 0.4).abs() < 1e-3);

        // Dub +0.25 -> Playing should be ~0.65
        h.send_command(LooperCommand::Dub);
        lp.process(&dub_in, &dub_in, &mut out_l, &mut out_r);
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.65).abs() < 0.02);

        // Undo Dub -> instantly drops back to 0.4 without stopping playback!
        h.send_command(LooperCommand::Undo);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let s3 = h.snapshot(0);
        assert_eq!(s3.state, "playing");
        assert_eq!(s3.overdubs, 0);
        assert!(!s3.can_undo);
        assert!(s3.can_redo);
        assert!((out_l[512] - 0.4).abs() < 1e-3, "expected 0.4 after dub undo, got {}", out_l[512]);

        // Redo Dub -> restores ~0.65!
        h.send_command(LooperCommand::Redo);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let s4 = h.snapshot(0);
        assert_eq!(s4.overdubs, 1);
        assert!(s4.can_undo);
        assert!(!s4.can_redo);
        assert!((out_l[512] - 0.65).abs() < 0.02, "expected 0.65 after dub redo, got {}", out_l[512]);

        // Record fresh Loop 2 (0.2) over Loop 1+Dub, then Undo restores Loop 1+Dub (0.65)!
        let loop2_in = vec![0.2_f32; n];
        h.send_command(LooperCommand::Record);
        lp.process(&loop2_in, &loop2_in, &mut out_l, &mut out_r);
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.2).abs() < 1e-3);

        h.send_command(LooperCommand::Undo);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.65).abs() < 0.02, "expected restored 0.65, got {}", out_l[512]);
        h.send_command(LooperCommand::Redo);
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        assert!((out_l[512] - 0.2).abs() < 1e-3, "expected redone 0.2, got {}", out_l[512]);
    }

    #[test]
    fn test_looper_pause_resume_preserves_position() {
        let sr = 48_000.0;
        let mut lp = LooperBlock::new_with_max_secs(sr, 2.0);
        let h = lp.looper_handle().unwrap();
        lp.set_param(0, 1.0);
        lp.mix_smooth = 1.0;

        // Record a 2048-frame ramp so position is unambiguously distinguishable
        let ramp: Vec<f32> = (0..2048).map(|i| (i as f32) / 2048.0).collect();
        let silence = vec![0.0_f32; 512];
        let mut out_l = vec![0.0_f32; 2048];
        let mut out_r = vec![0.0_f32; 2048];

        h.send_command(LooperCommand::Record);
        lp.process(&ramp, &ramp, &mut out_l, &mut out_r);

        // Play first 512 frames (pos advances to 512)
        let mut ol = vec![0.0_f32; 512];
        let mut or_ = vec![0.0_f32; 512];
        h.send_command(LooperCommand::Play);
        lp.process(&silence, &silence, &mut ol, &mut or_);
        let pos_before_pause = h.snapshot(0).position_secs;
        assert!((pos_before_pause - (512.0 / sr)).abs() < 1e-4);

        // Pause -> stays at pos == 512 and silences output after 5 ms fade
        h.send_command(LooperCommand::Pause);
        lp.process(&silence, &silence, &mut ol, &mut or_);
        let paused = h.snapshot(0);
        assert_eq!(paused.state, "paused");
        assert!((paused.position_secs - pos_before_pause).abs() < 1e-4);
        assert!(ol[511].abs() < 1e-4);

        // Resume via Pause command -> continues from 512 -> 1024 (does NOT rewind to 0!)
        h.send_command(LooperCommand::Pause);
        lp.process(&silence, &silence, &mut ol, &mut or_);
        let resumed = h.snapshot(0);
        assert_eq!(resumed.state, "playing");
        assert!((resumed.position_secs - (1024.0 / sr)).abs() < 1e-4);
    }

    #[test]
    fn test_looper_tempo_synced_count_in_2_4_6_8_clicks() {
        let sr = 48_000.0;
        let mut lp = LooperBlock::new_with_max_secs(sr, 4.0);
        let h = lp.looper_handle().unwrap();
        // 120 BPM => 0.5 s per beat = 24,000 samples per beat
        lp.set_tempo(120.0);
        // Param 1 = 0.5 -> index 2 = "4 Clicks" (options: 0=Off, 1=2, 2=4, 3=6, 4=8)
        lp.set_param(1, 0.5);
        assert_eq!(lp.count_in_clicks(), 4);

        let silence = vec![0.0_f32; 24_000];
        let mut out_l = vec![0.0_f32; 24_000];
        let mut out_r = vec![0.0_f32; 24_000];

        h.send_command(LooperCommand::Record);
        // Beat 1 (0..24000)
        lp.process(&silence, &silence, &mut out_l, &mut out_r);
        let s1 = h.snapshot(0);
        assert_eq!(s1.state, "count_in");
        assert_eq!(s1.count_in_beat, 1);
        assert_eq!(s1.count_in_total, 4);
        assert_eq!(s1.duration_secs, 0.0);
        // Audible click must be synthesized at start of Beat 1
        let peak1 = out_l[..512].iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
        assert!(peak1 > 0.2, "expected audible click on Beat 1, got {}", peak1);

        // Beats 2, 3, 4
        for expected_beat in 2..=4u8 {
            lp.process(&silence, &silence, &mut out_l, &mut out_r);
            let s = h.snapshot(0);
            assert_eq!(s.state, "count_in");
            assert_eq!(s.count_in_beat, expected_beat);
            let peak = out_l[..512].iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
            assert!(peak > 0.15, "expected click on Beat {}", expected_beat);
        }

        // Next block crosses the exact downbeat after Beat 4 -> transitions into Recording!
        let guitar = vec![0.35_f32; 1024];
        let mut ol = vec![0.0_f32; 1024];
        let mut or_ = vec![0.0_f32; 1024];
        lp.process(&guitar, &guitar, &mut ol, &mut or_);
        let rec = h.snapshot(0);
        assert_eq!(rec.state, "recording");
        assert_eq!(rec.count_in_beat, 0);
        assert!((rec.duration_secs - (1024.0 / sr)).abs() < 1e-4);

        // Verify 2, 6, 8 click options map cleanly too
        lp.set_param(1, 0.25);
        assert_eq!(lp.count_in_clicks(), 2);
        lp.set_param(1, 0.75);
        assert_eq!(lp.count_in_clicks(), 6);
        lp.set_param(1, 1.0);
        assert_eq!(lp.count_in_clicks(), 8);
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
        let snap = h.snapshot(0);
        assert_eq!(snap.state, "playing");
        assert!((snap.duration_secs - 0.1).abs() < 1e-4);

        // Verify default constructor provisions full 10 minutes (600 s)
        let full = LooperBlock::new(48_000.0);
        let full_snap = full.looper_handle().unwrap().snapshot(0);
        assert!((full_snap.max_secs - 600.0).abs() < 1e-3);
        assert!(full.export_looper_wav().is_none());

        // Export captures the exact recorded stereo samples
        let (exp_sr, exp_l, exp_r) = lp.export_looper_wav().expect("exportable loop");
        assert_eq!(exp_sr, 48_000);
        assert_eq!(exp_l.len(), 4800);
        assert_eq!(exp_r.len(), 4800);
        assert!((exp_l[2400] - 0.2).abs() < 1e-4);

        // Load a 24 kHz WAV back into the 48 kHz looper -> resamples cleanly & supports Undo
        let src_l = vec![0.45_f32; 1200]; // 0.05 s @ 24 kHz => 2400 frames @ 48 kHz
        let src_r = vec![-0.35_f32; 1200];
        let dur = lp.load_looper_wav(24_000, &src_l, &src_r).unwrap();
        assert!((dur - 0.05).abs() < 1e-3);
        let snap2 = h.snapshot(0);
        assert_eq!(snap2.state, "stopped");
        assert!(snap2.can_undo);
        let (_, l2, r2) = lp.export_looper_wav().unwrap();
        assert_eq!(l2.len(), 2400);
        assert!((l2[1000] - 0.45).abs() < 1e-3);
        assert!((r2[1000] - (-0.35)).abs() < 1e-3);
    }
}
