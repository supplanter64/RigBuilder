//! Analog-modeled OTA Feedback Guitar Compressor (`builtin:ota_comp`).
//!
//! Based on the MIT-licensed TooB OTA Compressor circuit model (`rerdavies/ToobAmp`):
//! - 4× oversampled signal path with 4th-order Butterworth anti-imaging/anti-aliasing filters
//! - Pre-OTA high-frequency emphasis RC network (bilinear transform of the analog transfer function)
//! - Feedback OTA gain stage with linear-in-Vc5 control current (`Iabc`) and `±2 V` `tanh` transient clip
//! - Post-OTA 10 kHz 2nd-order Butterworth low-pass filter
//! - Stereo-linked RC envelope generator (`C5 = 10 µF`, adjustable `20–2000 ms` logarithmic release, ~9 ms attack)
//! - Input Trim, Sensitivity (5–32 dB C-taper), Release, Dry/Wet parallel blend, and Output level

use crate::graph::AudioProcessor;
use anyhow::{anyhow, Result};
use rig_core::{ParameterDescriptor, PluginPresetInfo};
use std::f32::consts::PI;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

const OVERSAMPLE: usize = 4;

// Circuit constants matching TooB OTA Compressor's analog OTA model (digital 1.0 == 1 V)
const K_THRESHOLD: f32 = 0.7;
const K_CALIBRATION_INPUT_PEAK: f32 = 0.25;
const K_CALIBRATION_HZ: f64 = 1000.0;
const K_IABC_OFFSET: f32 = 1.3 / 9.0;
const K_IABC_SCALE: f32 = 1.0 / (1.0 - K_IABC_OFFSET);
const K_OTA_CLIP: f32 = 2.0;
const K_MID_SENSITIVITY_GAIN: f32 = 10.0; // 20 dB at Sensitivity = 0.5
const K_C5_FARADS: f32 = 10e-6;
const K_ATTACK_SECONDS: f32 = 0.009;
const OUTPUT_TRIM_DB: f32 = -11.0;

// Parameter ranges
const TRIM_MIN_DB: f32 = -40.0;
const TRIM_MAX_DB: f32 = 40.0;
const RELEASE_MIN_MS: f32 = 20.0;
const RELEASE_MAX_MS: f32 = 2000.0;
const OUTPUT_MIN_DB: f32 = -60.0;
const OUTPUT_MAX_DB: f32 = 40.0;

#[inline]
fn db_to_lin(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[inline]
fn flush_denormal(x: f32) -> f32 {
    if x.abs() < 1e-20 { 0.0 } else { x }
}

/// Direct Form II Transposed Biquad Filter.
#[derive(Clone, Copy)]
struct DirectBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    s1: f32,
    s2: f32,
}

impl Default for DirectBiquad {
    fn default() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            s1: 0.0,
            s2: 0.0,
        }
    }
}

impl DirectBiquad {
    fn set_coeffs(&mut self, b0: f32, b1: f32, b2: f32, a1: f32, a2: f32) {
        self.b0 = b0;
        self.b1 = b1;
        self.b2 = b2;
        self.a1 = a1;
        self.a2 = a2;
    }

    fn set_lowpass_q(&mut self, cutoff_hz: f32, sample_rate: f32, q: f32) {
        let fc = cutoff_hz.clamp(20.0, sample_rate * 0.45);
        let omega = 2.0 * PI * fc / sample_rate;
        let sin_w = omega.sin();
        let cos_w = omega.cos();
        let alpha = sin_w / (2.0 * q);
        let inv_a0 = 1.0 / (1.0 + alpha);

        self.b0 = (0.5 * (1.0 - cos_w)) * inv_a0;
        self.b1 = (1.0 - cos_w) * inv_a0;
        self.b2 = (0.5 * (1.0 - cos_w)) * inv_a0;
        self.a1 = (-2.0 * cos_w) * inv_a0;
        self.a2 = (1.0 - alpha) * inv_a0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.s1;
        self.s1 = flush_denormal(self.b1 * x - self.a1 * y + self.s2);
        self.s2 = flush_denormal(self.b2 * x - self.a2 * y);
        y
    }

    fn reset(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }
}

/// 4th-order Butterworth low-pass (two cascaded 2nd-order sections) for 4× oversampling.
#[derive(Clone, Copy, Default)]
struct OversampleFilter {
    sec1: DirectBiquad,
    sec2: DirectBiquad,
}

impl OversampleFilter {
    fn design(cutoff_hz: f32, oversampled_rate: f32) -> Self {
        // 4th-order Butterworth Q values: 1/(2*cos(pi/8)) and 1/(2*cos(3*pi/8))
        const Q1: f32 = 0.541_196_1;
        const Q2: f32 = 1.306_563;
        let mut f = Self::default();
        f.sec1.set_lowpass_q(cutoff_hz, oversampled_rate, Q1);
        f.sec2.set_lowpass_q(cutoff_hz, oversampled_rate, Q2);
        f
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        self.sec2.process(self.sec1.process(x))
    }

    fn reset(&mut self) {
        self.sec1.reset();
        self.sec2.reset();
    }
}

/// Built-in stereo OTA Feedback Compressor (`builtin:ota_comp`).
///
/// Parameters:
/// - `0`: Trim (`-40..+40 dB`, default `0.0 dB`)
/// - `1`: Sensitivity (`0..100 %`, default `50 %`)
/// - `2`: Release (`20..2000 ms` logarithmic, default `1500 ms`)
/// - `3`: Dry/Wet (`0..100 %`, default `100 %`)
/// - `4`: Output (`-60..+40 dB`, default `0.0 dB`, `-60 dB` = `-INF`)
pub struct OtaCompressor {
    sr: f32,
    os_sr: f32,
    params: [f32; 5],

    // Circuit calibration & derived parameters (updated whenever sensitivity/release changes)
    unity_gain: f32,
    max_gain: f32,
    attack_rate: f32,
    max_drain_fraction: f32,
    release_rate: f32,

    // Stereo-linked feedback envelope capacitor (Vc5 / 9V, 1.0 = fully released / max gain)
    capacitor: f32,
    /// Lock-free atomic instantaneous gain-reduction telemetry in dB (`f32::to_bits()`, >= 0.0).
    gr_bits: Arc<AtomicU32>,

    // Smooth control states
    trim_smooth: f32,
    output_smooth: f32,
    dry_wet_smooth: f32,

    // 4x oversampling state
    last_in_l: f32,
    last_in_r: f32,
    up_l: OversampleFilter,
    up_r: OversampleFilter,
    down_l: OversampleFilter,
    down_r: OversampleFilter,

    // Per-channel pre-OTA RC emphasis & post-OTA 10 kHz Butterworth LPF
    pre_l: DirectBiquad,
    pre_r: DirectBiquad,
    post_l: DirectBiquad,
    post_r: DirectBiquad,
}

impl OtaCompressor {
    #[inline]
    fn norm_from_trim_db(db: f32) -> f32 {
        ((db - TRIM_MIN_DB) / (TRIM_MAX_DB - TRIM_MIN_DB)).clamp(0.0, 1.0)
    }

    #[inline]
    fn trim_db_from_norm(v: f32) -> f32 {
        TRIM_MIN_DB + v.clamp(0.0, 1.0) * (TRIM_MAX_DB - TRIM_MIN_DB)
    }

    #[inline]
    fn norm_from_release_ms(ms: f32) -> f32 {
        let ratio = (RELEASE_MAX_MS / RELEASE_MIN_MS).ln();
        ((ms.clamp(RELEASE_MIN_MS, RELEASE_MAX_MS) / RELEASE_MIN_MS).ln() / ratio).clamp(0.0, 1.0)
    }

    #[inline]
    fn release_ms_from_norm(v: f32) -> f32 {
        RELEASE_MIN_MS * (RELEASE_MAX_MS / RELEASE_MIN_MS).powf(v.clamp(0.0, 1.0))
    }

    #[inline]
    fn norm_from_output_db(db: f32) -> f32 {
        ((db - OUTPUT_MIN_DB) / (OUTPUT_MAX_DB - OUTPUT_MIN_DB)).clamp(0.0, 1.0)
    }

    #[inline]
    fn output_db_from_norm(v: f32) -> f32 {
        OUTPUT_MIN_DB + v.clamp(0.0, 1.0) * (OUTPUT_MAX_DB - OUTPUT_MIN_DB)
    }

    #[inline]
    fn output_lin_from_norm(v: f32) -> f32 {
        let db = Self::output_db_from_norm(v);
        if db <= OUTPUT_MIN_DB + 0.05 {
            0.0
        } else {
            db_to_lin(db + OUTPUT_TRIM_DB)
        }
    }

    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(8000.0);
        let os_sr = sr * (OVERSAMPLE as f32);

        // Pre-OTA high-end emphasis RC network via bilinear transform:
        //   H(s) = (s * (s + w_z)) / (s^2 + s * w_p1 + w_p0^2)
        const WZ: f64 = 6251.7;
        const WP1: f64 = 6351.3;
        const WP0_SQ: f64 = 6_251_700.0;

        let k = 2.0 * (os_sr as f64);
        let k2 = k * k;
        let num0 = k2 + WZ * k;
        let num1 = -2.0 * k2;
        let num2 = k2 - WZ * k;
        let den0 = k2 + WP1 * k + WP0_SQ;
        let den1 = -2.0 * k2 + 2.0 * WP0_SQ;
        let den2 = k2 - WP1 * k + WP0_SQ;
        let inv_den0 = 1.0 / den0;

        let mut pre_l = DirectBiquad::default();
        pre_l.set_coeffs(
            (num0 * inv_den0) as f32,
            (num1 * inv_den0) as f32,
            (num2 * inv_den0) as f32,
            (den1 * inv_den0) as f32,
            (den2 * inv_den0) as f32,
        );
        let pre_r = pre_l;

        // Exact analog magnitude |H(j*w)| at 1 kHz calibration frequency
        let w = 2.0 * std::f64::consts::PI * K_CALIBRATION_HZ;
        // s = j*w -> s*(s + wz) = (-w^2) + j*(w*wz)
        let num_re = -(w * w);
        let num_im = w * WZ;
        // s^2 + s*wp1 + wp0sq = (wp0sq - w^2) + j*(w*wp1)
        let den_re = WP0_SQ - w * w;
        let den_im = w * WP1;
        let pre_gain_at_cal =
            ((num_re * num_re + num_im * num_im) / (den_re * den_re + den_im * den_im)).sqrt()
                as f32;

        let unity_gain = (K_THRESHOLD / K_CALIBRATION_INPUT_PEAK) / pre_gain_at_cal.max(1e-6);

        // Post-OTA 10 kHz 2nd-order Butterworth LPF (Q = 1/sqrt(2))
        const BUTTERWORTH_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;
        let mut post_l = DirectBiquad::default();
        post_l.set_lowpass_q(10000.0, os_sr, BUTTERWORTH_Q);
        let post_r = post_l;

        // Anti-imaging / anti-aliasing lowpass at ~20 kHz @ 48 kHz (scaled proportionally for 44.1 kHz)
        let os_cutoff = if sr < 48000.0 {
            sr * (20000.0 / 48000.0)
        } else {
            20000.0_f32.min(sr * 0.43)
        };
        let up_l = OversampleFilter::design(os_cutoff, os_sr);
        let up_r = up_l;
        let down_l = OversampleFilter::design(os_cutoff, os_sr);
        let down_r = down_l;

        // Defaults matching TooB OTA Compressor: Trim 0 dB, Sensitivity 50%, Release 1500 ms, Dry/Wet 100%, Output 0 dB
        let params = [
            Self::norm_from_trim_db(0.0),
            0.50,
            Self::norm_from_release_ms(1500.0),
            1.00,
            Self::norm_from_output_db(0.0),
        ];

        let mut s = Self {
            sr,
            os_sr,
            params,
            unity_gain,
            max_gain: unity_gain * K_MID_SENSITIVITY_GAIN,
            attack_rate: 0.01,
            max_drain_fraction: 0.05,
            release_rate: 0.0001,
            capacitor: 1.0,
            gr_bits: Arc::new(AtomicU32::new(0.0_f32.to_bits())),
            trim_smooth: db_to_lin(Self::trim_db_from_norm(params[0])),
            output_smooth: Self::output_lin_from_norm(params[4]),
            dry_wet_smooth: params[3],
            last_in_l: 0.0,
            last_in_r: 0.0,
            up_l,
            up_r,
            down_l,
            down_r,
            pre_l,
            pre_r,
            post_l,
            post_r,
        };
        s.update_circuit_params();
        s
    }

    fn update_circuit_params(&mut self) {
        // C-taper Sensitivity gain table in dB: 5, 10, 20, 25, 32 dB at 0, 0.25, 0.5, 0.75, 1.0
        const SENS_DB: [f32; 5] = [5.0, 10.0, 20.0, 25.0, 32.0];
        let sens = self.params[1].clamp(0.0, 1.0);
        let pos = sens * 4.0;
        let idx = (pos as usize).min(3);
        let frac = pos - (idx as f32);
        let max_gain_db = SENS_DB[idx] + frac * (SENS_DB[idx + 1] - SENS_DB[idx]);
        let max_gain_ratio = 10.0_f32.powf(max_gain_db * 0.05);
        self.max_gain = self.unity_gain * max_gain_ratio;

        // Release: C5 charges toward 9V rail through R3 with RC time constant = release_ms
        let release_ms = Self::release_ms_from_norm(self.params[2]).clamp(10.0, 20000.0);
        let r3 = (release_ms * 0.001) / K_C5_FARADS;
        self.release_rate = 1.0 - (-1.0 / (r3 * K_C5_FARADS * self.os_sr)).exp();

        // Attack (~9 ms from idle at calibration input across all sensitivity settings)
        let att_samples = (K_ATTACK_SECONDS * self.os_sr).max(1.0);
        self.attack_rate = (K_MID_SENSITIVITY_GAIN / max_gain_ratio) / (att_samples * K_THRESHOLD);
        // Discrete feedback stability clamp (~0.4 ms time constant)
        self.max_drain_fraction = 1.0 - (-1.0 / (0.0004 * self.os_sr)).exp();
    }

    #[inline]
    fn process_oversampled_pair(&mut self, in_l: f32, in_r: f32) -> (f32, f32) {
        // 1. Pre-OTA high-end emphasis filter network
        let boosted_l = self.pre_l.process(in_l);
        let boosted_r = self.pre_r.process(in_r);

        // 2. Linear-in-Vc5 OTA gain
        let iabc = ((self.capacitor - K_IABC_OFFSET) * K_IABC_SCALE).max(0.0);
        let gain = self.max_gain * iabc;

        // 3. OTA output current saturation at ±2V
        let inv_clip = 1.0 / K_OTA_CLIP;
        let ota_l = K_OTA_CLIP * (boosted_l * gain * inv_clip).tanh();
        let ota_r = K_OTA_CLIP * (boosted_r * gain * inv_clip).tanh();

        // 4. Post-OTA 10 kHz 2nd-order Butterworth LPF
        let wet_l = self.post_l.process(ota_l);
        let wet_r = self.post_r.process(ota_r);

        // 5. Stereo-linked feedback envelope detector driven by OTA output
        let peak = ota_l.abs().max(ota_r.abs());
        let excess = (peak - K_THRESHOLD).max(0.0);
        let delta = (1.0 - self.capacitor) * self.release_rate - excess * self.attack_rate;
        let min_delta = -self.max_drain_fraction * (self.capacitor - K_IABC_OFFSET).max(0.0);
        self.capacitor = (self.capacitor + delta.max(min_delta)).clamp(0.0, 1.0);

        (wet_l, wet_r)
    }

    /// Current envelope capacitor state (`1.0` = fully released / zero GR, `< 1.0` = compressing).
    #[cfg(test)]
    fn capacitor_level(&self) -> f32 {
        self.capacitor
    }
}

impl AudioProcessor for OtaCompressor {
    fn process(&mut self, in_l: &[f32], in_r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        let target_trim = db_to_lin(Self::trim_db_from_norm(self.params[0]));
        let target_output = Self::output_lin_from_norm(self.params[4]);
        let target_dw = self.params[3].clamp(0.0, 1.0);
        // Smooth ~20 ms dezipper on input trim, output level, and dry/wet mix
        let slew = 1.0 - (-1.0 / (0.020 * self.sr)).exp();

        let frames = in_l.len().min(in_r.len()).min(out_l.len()).min(out_r.len());
        for i in 0..frames {
            self.trim_smooth += (target_trim - self.trim_smooth) * slew;
            self.output_smooth += (target_output - self.output_smooth) * slew;
            self.dry_wet_smooth += (target_dw - self.dry_wet_smooth) * slew;

            let xl = in_l[i];
            let xr = in_r[i];
            let trimmed_l = xl * self.trim_smooth;
            let trimmed_r = xr * self.trim_smooth;

            // 4x oversampling: linear interpolation + anti-imaging filter -> OTA -> anti-aliasing filter + decimation
            let dx_l = (trimmed_l - self.last_in_l) * 0.25;
            let dx_r = (trimmed_r - self.last_in_r) * 0.25;
            let mut super_l = self.last_in_l;
            let mut super_r = self.last_in_r;
            let mut res_l = 0.0_f32;
            let mut res_r = 0.0_f32;

            for _ in 0..OVERSAMPLE {
                let comp_in_l = self.up_l.process(super_l);
                let comp_in_r = self.up_r.process(super_r);
                let (comp_out_l, comp_out_r) = self.process_oversampled_pair(comp_in_l, comp_in_r);
                res_l = self.down_l.process(comp_out_l);
                res_r = self.down_r.process(comp_out_r);
                super_l += dx_l;
                super_r += dx_r;
            }
            self.last_in_l = trimmed_l;
            self.last_in_r = trimmed_r;

            let wet_l = res_l * self.output_smooth;
            let wet_r = res_r * self.output_smooth;
            let dw = self.dry_wet_smooth;
            out_l[i] = (1.0 - dw) * xl + dw * wet_l;
            out_r[i] = (1.0 - dw) * xr + dw * wet_r;
        }

        // Publish instantaneous OTA gain reduction in dB (>= 0.0, lock-free atomic store)
        let iabc = ((self.capacitor - K_IABC_OFFSET) * K_IABC_SCALE).clamp(1e-4, 1.0);
        let gr_db = (-20.0 * iabc.log10()).clamp(0.0, 32.0);
        self.gr_bits.store(gr_db.to_bits(), Ordering::Relaxed);
    }

    fn set_param(&mut self, index: usize, value: f32) {
        if index < self.params.len() {
            self.params[index] = value.clamp(0.0, 1.0);
            if index == 1 || index == 2 {
                self.update_circuit_params();
            }
        }
    }

    fn get_param(&self, index: usize) -> f32 {
        self.params.get(index).copied().unwrap_or(0.0)
    }

    fn parameters(&self) -> Vec<ParameterDescriptor> {
        vec![
            ParameterDescriptor {
                index: 0,
                name: "Trim".into(),
                min: TRIM_MIN_DB,
                max: TRIM_MAX_DB,
                default_value: Self::norm_from_trim_db(0.0),
                value: self.params[0],
                unit: "dB".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 1,
                name: "Sensitivity".into(),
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
                name: "Release".into(),
                min: RELEASE_MIN_MS,
                max: RELEASE_MAX_MS,
                default_value: Self::norm_from_release_ms(1500.0),
                value: self.params[2],
                unit: "ms".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
            ParameterDescriptor {
                index: 3,
                name: "Dry/Wet".into(),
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
                name: "Output".into(),
                min: OUTPUT_MIN_DB,
                max: OUTPUT_MAX_DB,
                default_value: Self::norm_from_output_db(0.0),
                value: self.params[4],
                unit: "dB".into(),
                is_toggle: false,
                ..ParameterDescriptor::default()
            },
        ]
    }

    fn format_param_value(&self, index: usize, value: f32) -> Option<String> {
        let v = value.clamp(0.0, 1.0);
        match index {
            0 => Some(format!("{:+.1} dB", Self::trim_db_from_norm(v))),
            2 => Some(format!("{:.0} ms", Self::release_ms_from_norm(v))),
            4 => {
                let db = Self::output_db_from_norm(v);
                if db <= OUTPUT_MIN_DB + 0.05 {
                    Some("-INF".into())
                } else {
                    Some(format!("{:+.1} dB", db))
                }
            }
            _ => None,
        }
    }

    fn presets(&self) -> Vec<PluginPresetInfo> {
        vec![
            PluginPresetInfo {
                index: 0,
                preset_number: 0,
                name: "Classic Vintage".into(),
            },
            PluginPresetInfo {
                index: 1,
                preset_number: 1,
                name: "Chicken Pickin'".into(),
            },
            PluginPresetInfo {
                index: 2,
                preset_number: 2,
                name: "Parallel Sparkle".into(),
            },
            PluginPresetInfo {
                index: 3,
                preset_number: 3,
                name: "Fast Limiter".into(),
            },
        ]
    }

    fn load_preset(&mut self, preset_number: i32) -> Result<()> {
        let (trim_db, sens, rel_ms, dw, out_db) = match preset_number {
            0 => (0.0, 0.50, 1500.0, 1.00, 0.0),  // Classic Vintage (TooB default)
            1 => (3.0, 0.82, 1200.0, 1.00, 1.0),  // Chicken Pickin'
            2 => (0.0, 0.68, 800.0, 0.60, 1.0),   // Parallel Sparkle
            3 => (4.0, 0.75, 60.0, 1.00, 2.0),    // Fast Limiter
            other => return Err(anyhow!("Unknown OTA Compressor preset #{}", other)),
        };
        self.params[0] = Self::norm_from_trim_db(trim_db);
        self.params[1] = sens;
        self.params[2] = Self::norm_from_release_ms(rel_ms);
        self.params[3] = dw;
        self.params[4] = Self::norm_from_output_db(out_db);
        self.update_circuit_params();
        Ok(())
    }

    fn gr_handle(&self) -> Option<Arc<AtomicU32>> {
        Some(self.gr_bits.clone())
    }

    fn reset(&mut self) {
        self.capacitor = 1.0;
        self.gr_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.last_in_l = 0.0;
        self.last_in_r = 0.0;
        self.up_l.reset();
        self.up_r.reset();
        self.down_l.reset();
        self.down_r.reset();
        self.pre_l.reset();
        self.pre_r.reset();
        self.post_l.reset();
        self.post_r.reset();
        self.trim_smooth = db_to_lin(Self::trim_db_from_norm(self.params[0]));
        self.output_smooth = Self::output_lin_from_norm(self.params[4]);
        self.dry_wet_smooth = self.params[3].clamp(0.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(buf: &[f32]) -> f32 {
        let sum: f32 = buf.iter().map(|s| s * s).sum();
        (sum / buf.len().max(1) as f32).sqrt()
    }

    fn sine_wave(sr: f32, hz: f32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| amp * (2.0 * PI * hz * (i as f32) / sr).sin())
            .collect()
    }

    #[test]
    fn ota_compressor_levels_quiet_and_loud_guitar_signals() {
        let sr = 48000.0;
        let run_steady = |amp: f32, sens: f32| -> (f32, f32) {
            let mut comp = OtaCompressor::new(sr);
            comp.set_param(1, sens);
            comp.reset();
            let input = sine_wave(sr, 440.0, amp, 24000); // 0.5 s
            let mut ol = vec![0.0; input.len()];
            let mut or_ = vec![0.0; input.len()];
            comp.process(&input, &input, &mut ol, &mut or_);
            assert!(ol.iter().all(|s| s.is_finite()));
            (rms(&ol[16000..24000]), comp.capacitor_level())
        };

        // 24 dB input jump (0.04 -> 0.64) should be tightly compressed at Sensitivity 75%
        let (out_quiet, cap_quiet) = run_steady(0.04, 0.75);
        let (out_loud, cap_loud) = run_steady(0.64, 0.75);
        let ratio_db = 20.0 * (out_loud / out_quiet.max(1e-6)).log10();
        assert!(
            ratio_db < 6.0,
            "expected strong OTA compression (< 6 dB output delta for 24 dB input delta), got {:.2} dB (quiet={}, loud={})",
            ratio_db,
            out_quiet,
            out_loud
        );
        assert!(
            cap_loud < cap_quiet && cap_loud < 0.5,
            "expected envelope capacitor to drain harder on loud signal: loud={} quiet={}",
            cap_loud,
            cap_quiet
        );

        // Verify lock-free GR telemetry handle reports positive dB reduction under loud signal
        let mut comp = OtaCompressor::new(sr);
        let gr_h = comp.gr_handle().expect("OTA compressor should expose GR handle");
        assert_eq!(f32::from_bits(gr_h.load(Ordering::Relaxed)), 0.0);
        comp.set_param(1, 0.75);
        let loud = sine_wave(sr, 440.0, 0.6, 8000);
        let mut ol = vec![0.0; 8000];
        let mut or_ = vec![0.0; 8000];
        comp.process(&loud, &loud, &mut ol, &mut or_);
        let gr_db = f32::from_bits(gr_h.load(Ordering::Relaxed));
        assert!(gr_db > 6.0 && gr_db <= 32.0, "expected >6 dB GR on loud signal, got {}", gr_db);
    }

    #[test]
    fn ota_compressor_release_time_and_dry_wet_behave_accurately() {
        let sr = 48000.0;

        // 0% Dry/Wet -> exact dry passthrough
        let mut comp = OtaCompressor::new(sr);
        comp.set_param(3, 0.0);
        comp.reset();
        let dry = sine_wave(sr, 1000.0, 0.35, 1024);
        let mut ol = vec![0.0; 1024];
        let mut or_ = vec![0.0; 1024];
        comp.process(&dry, &dry, &mut ol, &mut or_);
        for i in 0..1024 {
            assert!((ol[i] - dry[i]).abs() < 1e-5, "dry mismatch at {}", i);
        }

        // Fast release (40 ms) recovers much faster than vintage release (1500 ms)
        let measure_recovery = |rel_ms: f32| -> f32 {
            let mut c = OtaCompressor::new(sr);
            c.set_param(1, 0.75);
            c.set_param(2, OtaCompressor::norm_from_release_ms(rel_ms));
            c.reset();
            let loud = sine_wave(sr, 440.0, 0.6, 8000);
            let mut ol = vec![0.0; 8000];
            let mut or_ = vec![0.0; 8000];
            c.process(&loud, &loud, &mut ol, &mut or_);
            // Wait 120 ms of silence
            let silence = vec![0.0; 5760];
            let mut sl = vec![0.0; 5760];
            let mut sr_ = vec![0.0; 5760];
            c.process(&silence, &silence, &mut sl, &mut sr_);
            c.capacitor_level()
        };

        let cap_fast = measure_recovery(40.0);
        let cap_slow = measure_recovery(1500.0);
        assert!(
            cap_fast > cap_slow + 0.35,
            "40 ms release should recover far more than 1500 ms release: fast={} slow={}",
            cap_fast,
            cap_slow
        );
    }

    #[test]
    fn ota_compressor_presets_and_formatting() {
        let mut comp = OtaCompressor::new(48000.0);
        let presets = comp.presets();
        assert_eq!(presets.len(), 4);
        assert_eq!(presets[0].name, "Classic Vintage");
        assert_eq!(presets[1].name, "Chicken Pickin'");
        assert_eq!(presets[2].name, "Parallel Sparkle");
        assert_eq!(presets[3].name, "Fast Limiter");

        comp.load_preset(3).unwrap(); // Fast Limiter (60 ms release)
        let rel_txt = comp.format_param_value(2, comp.get_param(2)).unwrap();
        assert_eq!(rel_txt, "60 ms");
        assert_eq!(comp.format_param_value(4, 0.0).unwrap(), "-INF");
        assert!(comp.load_preset(99).is_err());
    }
}
