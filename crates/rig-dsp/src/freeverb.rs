//! Stereo Schroeder-Moorer Freeverb (`builtin:freeverb`).
//!
//! Classic 8-parallel Lowpass-Feedback Comb Filter (LBCF) + 4-series Schroeder Allpass
//! stereo reverberator (public-domain Freeverb topology with STK/TooB Freeverb tuning),
//! featuring Dry/Wet mix, Room Size, Damping, Stereo Width, Freeze, and click-free Trails bypass.

use crate::graph::AudioProcessor;
use anyhow::{anyhow, Result};
use rig_core::{ParameterDescriptor, PluginPresetInfo};

const NUM_COMBS: usize = 8;
const NUM_ALLPASSES: usize = 4;
const STEREO_SPREAD: usize = 23;

// Classic Freeverb delay lengths tuned for 48 kHz (matching TooB Freeverb's tight guitar response)
const COMB_TUNINGS: [usize; NUM_COMBS] = [1617, 1557, 1491, 1422, 1356, 1277, 1188, 1116];
const ALLPASS_TUNINGS: [usize; NUM_ALLPASSES] = [225, 556, 441, 341];

const FIXED_GAIN: f32 = 0.015;
const SCALE_WET: f32 = 3.0;
const SCALE_DRY: f32 = 2.0;
const SCALE_DAMP: f32 = 0.4;
const SCALE_ROOM: f32 = 0.28;
const OFFSET_ROOM: f32 = 0.7;
const ALLPASS_FEEDBACK: f32 = 0.5;

#[inline]
fn flush_denormal(x: f32) -> f32 {
    if x.abs() < 1e-20 { 0.0 } else { x }
}

/// Single Lowpass-Feedback Comb Filter (LBCF) with zero-alloc circular buffer.
struct Lbcf {
    buf: Vec<f32>,
    idx: usize,
    lp_state: f32,
}

impl Lbcf {
    fn new(delay_samples: usize) -> Self {
        Self {
            buf: vec![0.0; delay_samples.max(4)],
            idx: 0,
            lp_state: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let delayed = self.buf[self.idx];
        // One-pole lowpass in feedback path: y[n] = (1 - d) * x[n] + d * y[n - 1]
        self.lp_state = flush_denormal(delayed * (1.0 - damp) + self.lp_state * damp);
        let yn = flush_denormal(input + feedback * self.lp_state);
        self.buf[self.idx] = yn;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        yn
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.idx = 0;
        self.lp_state = 0.0;
    }
}

/// Single Schroeder Allpass Filter (`g = 0.5`) with zero-alloc circular buffer.
struct SchroederAllpass {
    buf: Vec<f32>,
    idx: usize,
}

impl SchroederAllpass {
    fn new(delay_samples: usize) -> Self {
        Self {
            buf: vec![0.0; delay_samples.max(4)],
            idx: 0,
        }
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let vn_m = self.buf[self.idx];
        let vn = flush_denormal(input + ALLPASS_FEEDBACK * vn_m);
        self.buf[self.idx] = vn;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        -vn + (1.0 + ALLPASS_FEEDBACK) * vn_m
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.idx = 0;
    }
}

/// Built-in stereo Freeverb DSP processor (`builtin:freeverb`).
///
/// Parameters:
/// - `0`: Dry/Wet (0–100%, default 65%)
/// - `1`: Room Size (0–100%, default 50%)
/// - `2`: Damping (0–100%, default 50%)
/// - `3`: Width (0–100%, default 100%)
/// - `4`: Freeze (Off / On, default Off)
/// - `5`: Tails (Off / On, default On)
pub struct Freeverb {
    sr: f32,
    params: [f32; 6],
    bypassed: bool,
    send_gain: f32,
    mix_smooth: f32,
    room_smooth: f32,
    damp_smooth: f32,
    width_smooth: f32,
    combs_l: Vec<Lbcf>,
    combs_r: Vec<Lbcf>,
    allpasses_l: Vec<SchroederAllpass>,
    allpasses_r: Vec<SchroederAllpass>,
}

impl Freeverb {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(8000.0);
        let scale = sr as f64 / 48000.0;
        let scaled = |len: usize| -> usize { ((len as f64) * scale).floor().max(4.0) as usize };
        let spread = ((STEREO_SPREAD as f64) * scale).round().max(1.0) as usize;

        let combs_l = COMB_TUNINGS.iter().map(|&l| Lbcf::new(scaled(l))).collect();
        let combs_r = COMB_TUNINGS
            .iter()
            .map(|&l| Lbcf::new(scaled(l) + spread))
            .collect();
        let allpasses_l = ALLPASS_TUNINGS
            .iter()
            .map(|&l| SchroederAllpass::new(scaled(l)))
            .collect();
        let allpasses_r = ALLPASS_TUNINGS
            .iter()
            .map(|&l| SchroederAllpass::new(scaled(l) + spread))
            .collect();

        // Defaults: 65% Dry/Wet, 50% Room Size, 50% Damping, 100% Width, Freeze Off, Tails On
        let params = [0.65, 0.50, 0.50, 1.00, 0.0, 1.0];
        Self {
            sr,
            params,
            bypassed: false,
            send_gain: 1.0,
            mix_smooth: params[0],
            room_smooth: params[1],
            damp_smooth: params[2],
            width_smooth: params[3],
            combs_l,
            combs_r,
            allpasses_l,
            allpasses_r,
        }
    }
}

impl AudioProcessor for Freeverb {
    fn process(&mut self, in_l: &[f32], in_r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        let target_mix = self.params[0].clamp(0.0, 1.0);
        let target_room = self.params[1].clamp(0.0, 1.0);
        let target_damp = self.params[2].clamp(0.0, 1.0);
        let target_width = self.params[3].clamp(0.0, 1.0);
        let frozen = self.params[4] >= 0.5;
        let tails_bypass = self.bypassed && self.params[5] >= 0.5;

        let send_target = if trails_bypass_active(tails_bypass) {
            0.0_f32
        } else {
            1.0_f32
        };
        // ~20 ms linear dezipper on Trails bypass send/dry crossfade
        let send_step = 1.0 / (0.020 * self.sr).max(1.0);
        // Gentle per-sample smoothing (~8 ms) for knobs so sweeps never click
        let param_slew = 1.0 - (-1.0 / (0.008 * self.sr)).exp();

        let frames = in_l.len().min(in_r.len()).min(out_l.len()).min(out_r.len());
        for i in 0..frames {
            self.mix_smooth += (target_mix - self.mix_smooth) * param_slew;
            self.room_smooth += (target_room - self.room_smooth) * param_slew;
            self.damp_smooth += (target_damp - self.damp_smooth) * param_slew;
            self.width_smooth += (target_width - self.width_smooth) * param_slew;

            if self.send_gain < send_target {
                self.send_gain = (self.send_gain + send_step).min(send_target);
            } else if self.send_gain > send_target {
                self.send_gain = (self.send_gain - send_step).max(send_target);
            }

            // STK / TooB Freeverb L1-normalized mix law:
            // wet = 3 * mix; dry = 2 * (1 - mix); wet /= wet + dry; dry /= wet + dry;
            let wet_raw = SCALE_WET * self.mix_smooth;
            let dry_raw = SCALE_DRY * (1.0 - self.mix_smooth);
            let wet = wet_raw / (wet_raw + dry_raw).max(1e-9);
            let dry = dry_raw / (wet + dry_raw).max(1e-9);

            let wet1 = wet * (self.width_smooth * 0.5 + 0.5);
            let wet2 = wet * (1.0 - self.width_smooth) * 0.5;

            let (room_fb, damp, in_gain) = if frozen {
                (1.0_f32, 0.0_f32, 0.0_f32)
            } else {
                (
                    self.room_smooth * SCALE_ROOM + OFFSET_ROOM,
                    self.damp_smooth * SCALE_DAMP,
                    FIXED_GAIN,
                )
            };

            let xl = in_l[i];
            let xr = in_r[i];
            let tank_in = (xl + xr) * in_gain * self.send_gain;

            let mut acc_l = 0.0_f32;
            let mut acc_r = 0.0_f32;
            for c in 0..NUM_COMBS {
                acc_l += self.combs_l[c].process(tank_in, room_fb, damp);
                acc_r += self.combs_r[c].process(tank_in, room_fb, damp);
            }

            for a in 0..NUM_ALLPASSES {
                acc_l = self.allpasses_l[a].process(acc_l);
                acc_r = self.allpasses_r[a].process(acc_r);
            }

            // During Trails bypass, smoothly blend dry gain back to unity (1.0) while tails ring out.
            let effective_dry = (1.0 - self.send_gain) * 1.0 + self.send_gain * dry;
            out_l[i] = acc_l * wet1 + acc_r * wet2 + xl * effective_dry;
            out_r[i] = acc_r * wet1 + acc_l * wet2 + xr * effective_dry;
        }
    }

    fn set_param(&mut self, index: usize, value: f32) {
        if index < self.params.len() {
            self.params[index] = value.clamp(0.0, 1.0);
        }
    }

    fn get_param(&self, index: usize) -> f32 {
        self.params.get(index).copied().unwrap_or(0.0)
    }

    fn supports_trails(&self) -> bool {
        self.params[5] >= 0.5
    }

    fn set_bypassed(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }

    fn parameters(&self) -> Vec<ParameterDescriptor> {
        vec![
            ParameterDescriptor {
                index: 0,
                name: "Dry/Wet".into(),
                min: 0.0,
                max: 100.0,
                default_value: 0.65,
                value: self.params[0],
                unit: "%".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 1,
                name: "Room Size".into(),
                min: 0.0,
                max: 100.0,
                default_value: 0.50,
                value: self.params[1],
                unit: "%".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 2,
                name: "Damping".into(),
                min: 0.0,
                max: 100.0,
                default_value: 0.50,
                value: self.params[2],
                unit: "%".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 3,
                name: "Width".into(),
                min: 0.0,
                max: 100.0,
                default_value: 1.00,
                value: self.params[3],
                unit: "%".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 4,
                name: "Freeze".into(),
                min: 0.0,
                max: 1.0,
                default_value: 0.0,
                value: self.params[4],
                unit: String::new(),
                is_toggle: true,
                kind: "toggle".into(),
                value_strings: vec!["Off".into(), "On".into()],
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 5,
                name: "Tails".into(),
                min: 0.0,
                max: 1.0,
                default_value: 1.0,
                value: self.params[5],
                unit: String::new(),
                is_toggle: true,
                kind: "toggle".into(),
                value_strings: vec!["Off".into(), "On".into()],
                ..ParameterDescriptor::default()
            },
        ]
    }

    fn format_param_value(&self, index: usize, value: f32) -> Option<String> {
        let v = value.clamp(0.0, 1.0);
        match index {
            4 | 5 => Some(if v >= 0.5 { "On".into() } else { "Off".into() }),
            _ => None,
        }
    }

    fn presets(&self) -> Vec<PluginPresetInfo> {
        vec![
            PluginPresetInfo {
                index: 0,
                preset_number: 0,
                name: "Room".into(),
            },
            PluginPresetInfo {
                index: 1,
                preset_number: 1,
                name: "Hall".into(),
            },
            PluginPresetInfo {
                index: 2,
                preset_number: 2,
                name: "Cathedral".into(),
            },
        ]
    }

    fn load_preset(&mut self, preset_number: i32) -> Result<()> {
        // Exact TooB Freeverb factory presets (Dry/Wet, Room Size, Damping)
        let (dry_wet, room_size, damping) = match preset_number {
            0 => (0.6537038, 0.30, 0.9851851),       // Room
            1 => (0.6740743, 0.6333336, 1.0),        // Hall
            2 => (0.564815, 0.8555557, 1.0),         // Cathedral
            other => return Err(anyhow!("Unknown Freeverb preset #{}", other)),
        };
        self.params[0] = dry_wet;
        self.params[1] = room_size;
        self.params[2] = damping;
        self.params[3] = 1.0; // Full stereo width
        self.params[4] = 0.0; // Freeze Off
        Ok(())
    }

    fn reset(&mut self) {
        for c in &mut self.combs_l {
            c.reset();
        }
        for c in &mut self.combs_r {
            c.reset();
        }
        for a in &mut self.allpasses_l {
            a.reset();
        }
        for a in &mut self.allpasses_r {
            a.reset();
        }
        self.mix_smooth = self.params[0].clamp(0.0, 1.0);
        self.room_smooth = self.params[1].clamp(0.0, 1.0);
        self.damp_smooth = self.params[2].clamp(0.0, 1.0);
        self.width_smooth = self.params[3].clamp(0.0, 1.0);
        self.send_gain = if self.bypassed && self.params[5] >= 0.5 {
            0.0
        } else {
            1.0
        };
    }
}

#[inline]
fn trails_bypass_active(tails_bypass: bool) -> bool {
    tails_bypass
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(buf: &[f32]) -> f32 {
        let sum: f32 = buf.iter().map(|s| s * s).sum();
        (sum / buf.len().max(1) as f32).sqrt()
    }

    #[test]
    fn freeverb_produces_diffuse_stereo_tail_and_respects_dry_wet() {
        let sr = 48000.0;
        let mut fv = Freeverb::new(sr);

        // 0% Dry/Wet -> pure dry passthrough after smoothing settles
        fv.set_param(0, 0.0);
        fv.reset();
        let in_l: Vec<f32> = (0..512).map(|i| ((i as f32) * 0.1).sin() * 0.5).collect();
        let in_r = in_l.clone();
        let mut out_l = vec![0.0; 512];
        let mut out_r = vec![0.0; 512];
        fv.process(&in_l, &in_r, &mut out_l, &mut out_r);
        for i in 0..512 {
            assert!((out_l[i] - in_l[i]).abs() < 1e-5, "dry mismatch at {}", i);
        }

        // 100% Wet -> impulse generates rich decaying stereo tail with L != R decorrelation
        fv.set_param(0, 1.0);
        fv.set_param(1, 0.75);
        fv.set_param(2, 0.25);
        fv.reset();
        let mut imp_l = vec![0.0; 256];
        let mut imp_r = vec![0.0; 256];
        imp_l[0] = 1.0;
        imp_r[0] = 1.0;
        let mut ol = vec![0.0; 256];
        let mut or_ = vec![0.0; 256];
        fv.process(&imp_l, &imp_r, &mut ol, &mut or_);

        let zeros = vec![0.0; 4096];
        let mut tail_l = vec![0.0; 4096];
        let mut tail_r = vec![0.0; 4096];
        fv.process(&zeros, &zeros, &mut tail_l, &mut tail_r);
        assert!(tail_l.iter().all(|s| s.is_finite()));
        assert!(tail_r.iter().all(|s| s.is_finite()));
        assert!(rms(&tail_l) > 0.005, "expected audible reverb tail");
        let diff_lr: f32 = tail_l
            .iter()
            .zip(tail_r.iter())
            .map(|(a, b)| (a - b).abs())
            .sum::<f32>()
            / tail_l.len() as f32;
        assert!(diff_lr > 1e-4, "expected stereo L/R spread, got {}", diff_lr);
    }

    #[test]
    fn freeverb_room_size_and_damping_shape_tail() {
        let sr = 48000.0;
        let measure_late_tail = |room: f32, damp: f32| -> (f32, f32) {
            let mut fv = Freeverb::new(sr);
            fv.set_param(0, 1.0);
            fv.set_param(1, room);
            fv.set_param(2, damp);
            fv.reset();
            let mut burst = vec![0.0; 512];
            for (i, s) in burst.iter_mut().enumerate() {
                // High-frequency alternating burst so damping differences stand out clearly
                *s = if i % 2 == 0 { 0.8 } else { -0.8 };
            }
            let mut ol = vec![0.0; 512];
            let mut or_ = vec![0.0; 512];
            fv.process(&burst, &burst, &mut ol, &mut or_);

            let zeros = vec![0.0; 24000];
            let mut tail_l = vec![0.0; 24000];
            let mut tail_r = vec![0.0; 24000];
            fv.process(&zeros, &zeros, &mut tail_l, &mut tail_r);
            let early = rms(&tail_l[2000..6000]);
            let late = rms(&tail_l[18000..24000]);
            (early, late)
        };

        let (_, late_small) = measure_late_tail(0.1, 0.2);
        let (_, late_large) = measure_late_tail(0.9, 0.2);
        assert!(
            late_large > late_small * 2.0,
            "larger Room Size should sustain longer: large={} vs small={}",
            late_large,
            late_small
        );

        let (bright_early, _) = measure_late_tail(0.7, 0.0);
        let (dark_early, _) = measure_late_tail(0.7, 1.0);
        assert!(
            bright_early > dark_early * 1.5,
            "higher Damping should attenuate HF tail: bright={} vs dark={}",
            bright_early,
            dark_early
        );
    }

    #[test]
    fn freeverb_freeze_and_trails_bypass_work() {
        let sr = 48000.0;
        let mut fv = Freeverb::new(sr);
        fv.set_param(0, 0.75);
        fv.set_param(1, 0.65);
        fv.set_param(5, 1.0); // Tails ON
        assert!(fv.supports_trails());
        fv.reset();

        // Excite tank
        let burst: Vec<f32> = (0..2048).map(|i| ((i as f32) * 0.07).sin() * 0.7).collect();
        let mut ol = vec![0.0; 2048];
        let mut or_ = vec![0.0; 2048];
        fv.process(&burst, &burst, &mut ol, &mut or_);

        // Bypass with Trails ON: tail should ring out cleanly over silence
        fv.set_bypassed(true);
        let zeros = vec![0.0; 4096];
        let mut tail_l = vec![0.0; 4096];
        let mut tail_r = vec![0.0; 4096];
        fv.process(&zeros, &zeros, &mut tail_l, &mut tail_r);
        assert!(rms(&tail_l) > 0.01, "expected audible Trails spillover on bypass");

        // Re-enable, excite again, then enable Freeze and verify sustained energy over 1+ second
        fv.set_bypassed(false);
        fv.set_param(0, 1.0);
        fv.reset();
        fv.process(&burst, &burst, &mut ol, &mut or_);
        fv.set_param(4, 1.0); // Freeze ON
        let mut frozen_a = vec![0.0; 4096];
        let mut frozen_b = vec![0.0; 4096];
        let mut dummy = vec![0.0; 4096];
        // Let combs decorrelate into steady-state frozen pad
        for _ in 0..4 {
            fv.process(&zeros, &zeros, &mut frozen_a, &mut dummy);
        }
        // Run another 12 blocks (~1.02 s @ 48 kHz) — frozen energy must remain steady
        for _ in 0..12 {
            fv.process(&zeros, &zeros, &mut frozen_b, &mut dummy);
        }
        assert!(
            rms(&frozen_b) > 0.10 && (rms(&frozen_b) - rms(&frozen_a)).abs() < rms(&frozen_a) * 0.25,
            "Freeze should sustain reverb energy indefinitely: a={} b={}",
            rms(&frozen_a),
            rms(&frozen_b)
        );

        // Tails OFF disables supports_trails()
        fv.set_param(5, 0.0);
        assert!(!fv.supports_trails());
    }

    #[test]
    fn freeverb_factory_presets_apply_expected_values() {
        let mut fv = Freeverb::new(48000.0);
        let presets = fv.presets();
        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0].name, "Room");
        assert_eq!(presets[1].name, "Hall");
        assert_eq!(presets[2].name, "Cathedral");

        fv.load_preset(0).unwrap();
        assert!((fv.get_param(1) - 0.30).abs() < 1e-4);
        fv.load_preset(1).unwrap();
        assert!((fv.get_param(1) - 0.6333336).abs() < 1e-4);
        fv.load_preset(2).unwrap();
        assert!((fv.get_param(1) - 0.8555557).abs() < 1e-4);
        assert!(fv.load_preset(99).is_err());
    }
}
