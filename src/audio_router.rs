use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

use crate::core_audio::{
    capture_service, create_enumerator, get_device_by_id, is_float_format, list_all_devices,
    meter_service, open_default_mic_capture, open_low_latency_render_device,
    open_low_latency_render_device_res, share_mode_shared, stream_flag_loopback,
    AudioDeviceWatcher, ComGuard, OpenedRenderClient, ProAudioGuard,
};
use crate::dsp::{
    db_to_linear, mix_channel, soft_limit, CenterExtractor, CleanPeakLimiter, FadeRamp,
    FractionalDelayLine, LfeFrontFoldFilter, RearSurroundFilter, SpeakerEqChain, StereoDelayLine,
    SubwooferCrossover,
};
use crate::media_decoder::MediaDecoder;
use crate::models::{
    ActiveSpeakerStatus, AppSettings, AudioDeviceInfo, AutoSyncStatus, AutoSyncStep,
    ConfiguredSpeakerPick, EngineTelemetry, MediaState, SpeakerRole, TesterState,
};

const TARGET_SAMPLE_RATE: i32 = 48000;
const MAX_DELAY_SAMPLES: usize = 32768;
const RING_CAPACITY: usize = 32768;
const RING_MASK: usize = RING_CAPACITY - 1;

/// Artifact-free PI Adaptive Sample Rate Converter (ASRC) + low-latency render stream
/// used for Bluetooth A2DP speakers and secondary independent-clock audio hardware.
struct SyncedEndpointOutput {
    ring_l: Vec<f32>,
    ring_r: Vec<f32>,
    scratch: Vec<f32>,
    rd: usize,
    wr: usize,
    fill: usize,
    resamp_pos: f64,
    hl0: f32,
    hl1: f32,
    hl2: f32,
    hl3: f32,
    hr0: f32,
    hr1: f32,
    hr2: f32,
    hr3: f32,
    last_out_l: f32,
    last_out_r: f32,
    fade_in_gain: f32,
    stream: Option<OpenedRenderClient>,
    target_cushion_frames: u32,
    idle_floor_frames: u32,
    target_total_queued: u32,
    period_frames: u32,
    dev_sr: i32,
    base_ratio: f64,
    err_ema: f64,
    integral_trim: f64,
    applied_trim: f64,
    measured_queue_ms: f64,
    live_stream_ms: f64,
    stream_poll_ticks: u32,
    stream_lost: bool,
    open_ok: bool,
}

impl SyncedEndpointOutput {
    fn new() -> Self {
        Self {
            ring_l: vec![0.0; RING_CAPACITY],
            ring_r: vec![0.0; RING_CAPACITY],
            scratch: vec![0.0; RING_CAPACITY * 2],
            rd: 0,
            wr: 0,
            fill: 0,
            resamp_pos: 0.0,
            hl0: 0.0,
            hl1: 0.0,
            hl2: 0.0,
            hl3: 0.0,
            hr0: 0.0,
            hr1: 0.0,
            hr2: 0.0,
            hr3: 0.0,
            last_out_l: 0.0,
            last_out_r: 0.0,
            fade_in_gain: 1.0,
            stream: None,
            target_cushion_frames: 0,
            idle_floor_frames: 0,
            target_total_queued: 0,
            period_frames: 441,
            dev_sr: 48000,
            base_ratio: 1.0,
            err_ema: 0.0,
            integral_trim: 0.0,
            applied_trim: 0.0,
            measured_queue_ms: 0.0,
            live_stream_ms: 0.0,
            stream_poll_ticks: 0,
            stream_lost: false,
            open_ok: false,
        }
    }

    fn is_ready(&self) -> bool {
        self.open_ok && self.stream.is_some()
    }

    fn take_stream_lost(&mut self) -> bool {
        let lost = self.stream_lost;
        self.stream_lost = false;
        lost
    }

    fn target_queue_ms(&self) -> f64 {
        if !self.is_ready() || self.dev_sr <= 0 {
            return 0.0;
        }
        // Return the mean ASRC-regulated setpoint so wired Front/Center delay lines stay
        // rock-steady instead of wobbling with instantaneous Bluetooth A2DP buffer jitter.
        let half_p = (self.period_frames as f64) * 0.5;
        let center = (self.target_total_queued as f64 - half_p).max(self.idle_floor_frames as f64);
        center * 1000.0 / (self.dev_sr as f64)
    }

    fn reported_stream_ms(&self) -> f64 {
        if self.live_stream_ms > 0.0 {
            self.live_stream_ms
        } else {
            self.stream
                .as_ref()
                .map(|s| s.reported_stream_latency_ms)
                .unwrap_or(0.0)
        }
    }

    fn is_bluetooth(&self) -> bool {
        self.stream.as_ref().map(|s| s.is_bluetooth).unwrap_or(false)
    }

    fn drift_ppm(&self) -> f64 {
        self.applied_trim * 1_000_000.0
    }

    fn open(&mut self, en: &IMMDeviceEnumerator, dev_id: &str, latency_mode: &str, src_sr: i32) -> bool {
        self.open_res(en, dev_id, latency_mode, src_sr).is_ok()
    }

    fn open_res(
        &mut self,
        en: &IMMDeviceEnumerator,
        dev_id: &str,
        latency_mode: &str,
        src_sr: i32,
    ) -> Result<(), String> {
        self.close();
        self.stream_lost = false;
        let opened = open_low_latency_render_device_res(en, dev_id, latency_mode, src_sr, false)?;

        let dev_sr = opened.dev_sr.max(8000);
        let buf_frames = opened.buf_frames;
        let is_bt = opened.is_bluetooth;
        let min_safe_ms = if is_bt {
            (opened.period_ms * 1.5).max(16.0)
        } else {
            (opened.period_ms + 3.0).max(4.0)
        };

        let (queued_ms, cushion_ms, floor_ms) = if is_bt {
            let q = bt_queue_setpoint_ms(latency_mode);
            match latency_mode {
                "ultra" | "low" => (q, 12.0_f64, 7.0_f64),
                "smooth" | "safe" => (q, 34.0_f64, 16.0_f64),
                _ => (q, 19.0_f64, 10.0_f64),
            }
        } else {
            match latency_mode {
                "ultra" | "low" => (min_safe_ms, min_safe_ms * 0.75, min_safe_ms * 0.35),
                "smooth" | "safe" => ((min_safe_ms + 10.0).max(16.0), 12.0, 5.0),
                _ => ((min_safe_ms + 4.0).max(8.0), 7.0, 3.0),
            }
        };

        let max_safe = buf_frames.saturating_sub(128).max(buf_frames / 2);
        let target_total_queued = (((dev_sr as f64) * queued_ms.max(min_safe_ms)) / 1000.0)
            .round()
            .clamp(64.0, max_safe as f64) as u32;
        let target_cushion_frames = (((dev_sr as f64) * cushion_ms) / 1000.0)
            .round()
            .clamp(32.0, target_total_queued.min(max_safe) as f64) as u32;
        let idle_floor_frames = (((dev_sr as f64) * floor_ms) / 1000.0)
            .round()
            .clamp(16.0, target_cushion_frames as f64) as u32;

        unsafe {
            if target_cushion_frames > 0 {
                if let Ok(p) = opened.render.GetBuffer(target_cushion_frames) {
                    if !p.is_null() {
                        ptr::write_bytes(p, 0, (target_cushion_frames as usize) * 8);
                        let _ = opened.render.ReleaseBuffer(target_cushion_frames, 0);
                    }
                }
            }
            if let Err(e) = opened.client.Start() {
                return Err(format!("IAudioClient::Start failed: {e}"));
            }
        }

        self.dev_sr = dev_sr;
        self.base_ratio = (src_sr as f64) / (dev_sr as f64);
        self.resamp_pos = 0.0;
        self.hl0 = 0.0;
        self.hl1 = 0.0;
        self.hl2 = 0.0;
        self.hl3 = 0.0;
        self.hr0 = 0.0;
        self.hr1 = 0.0;
        self.hr2 = 0.0;
        self.hr3 = 0.0;
        self.last_out_l = 0.0;
        self.last_out_r = 0.0;
        self.fade_in_gain = 1.0;
        self.rd = 0;
        self.wr = 0;
        self.fill = 0;
        self.err_ema = 0.0;
        self.integral_trim = 0.0;
        self.applied_trim = 0.0;
        self.target_cushion_frames = target_cushion_frames;
        self.idle_floor_frames = idle_floor_frames;
        self.target_total_queued = target_total_queued;
        self.period_frames = opened.period_frames.max(64);
        self.prefill_ring_equilibrium();
        self.measured_queue_ms = self.target_queue_ms_internal();
        self.live_stream_ms = opened.reported_stream_latency_ms;
        self.stream_poll_ticks = 0;
        self.stream = Some(opened);
        self.open_ok = true;
        Ok(())
    }

    fn center_target_frames(&self) -> f64 {
        let half_p = (self.period_frames as f64) * 0.5;
        (self.target_total_queued as f64 - half_p).max(self.idle_floor_frames as f64)
    }

    fn target_queue_ms_internal(&self) -> f64 {
        self.center_target_frames() * 1000.0 / (self.dev_sr.max(8000) as f64)
    }

    fn prefill_ring_equilibrium(&mut self) {
        let center = self.center_target_frames().round() as u32;
        let ring_prefill = center.saturating_sub(self.target_cushion_frames) as usize;
        self.rd = 0;
        self.wr = 0;
        self.fill = 0;
        for _ in 0..ring_prefill {
            self.push_sample(0.0, 0.0);
        }
    }

    fn resample_push(&mut self, src: &[f32], src_frames: usize) {
        if src_frames == 0 {
            return;
        }
        let ratio = self.base_ratio * (1.0 + self.applied_trim);
        // Continuous ASRC path: only bypass interpolation when exact 1.0 clock locked at zero phase
        if (self.base_ratio - 1.0).abs() < 1e-8
            && self.applied_trim.abs() < 1e-8
            && self.resamp_pos.abs() < 1e-6
        {
            for i in 0..src_frames {
                self.push_sample(src[i * 2], src[i * 2 + 1]);
            }
            self.push_hist_tail(src, src_frames);
        } else {
            let limit = (src_frames as f64) - 2.0;
            while self.resamp_pos < limit {
                let i1 = self.resamp_pos.floor() as isize;
                let t = (self.resamp_pos - (i1 as f64)) as f32;
                let sl = Self::cubic_hermite(
                    Self::pick_hist(src, i1 - 1, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                    Self::pick_hist(src, i1, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                    Self::pick_hist(src, i1 + 1, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                    Self::pick_hist(src, i1 + 2, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                    t,
                );
                let sr = Self::cubic_hermite(
                    Self::pick_hist(src, i1 - 1, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                    Self::pick_hist(src, i1, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                    Self::pick_hist(src, i1 + 1, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                    Self::pick_hist(src, i1 + 2, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                    t,
                );
                self.push_sample(sl, sr);
                self.resamp_pos += ratio;
            }
            self.resamp_pos -= src_frames as f64;
            if self.resamp_pos < -3.0 {
                self.resamp_pos = -2.0;
            }
            self.push_hist_tail(src, src_frames);
        }
    }

    fn recover_overrun(&mut self, current_pad: u32) -> bool {
        let center = self.center_target_frames().round() as usize;
        let tol = ((self.period_frames.max(64) as usize) + ((self.dev_sr.max(8000) as usize) * 8) / 1000)
            .max(256);
        let max_emergency = center + tol;
        if self.fill + (current_pad as usize) <= max_emergency {
            return false;
        }
        let target_ring = center.saturating_sub(current_pad as usize);
        let drop = self.fill.saturating_sub(target_ring);
        if drop <= 32 {
            return false;
        }
        let old_start = self.rd;
        let new_start = (self.rd + drop) & RING_MASK;
        for k in 0..32 {
            let w = (k as f32) / 32.0;
            let o = (old_start + k) & RING_MASK;
            let n = (new_start + k) & RING_MASK;
            self.ring_l[n] = self.ring_l[o] * (1.0 - w) + self.ring_l[n] * w;
            self.ring_r[n] = self.ring_r[o] * (1.0 - w) + self.ring_r[n] * w;
        }
        self.rd = new_start;
        self.fill -= drop;
        self.err_ema *= 0.25;
        true
    }

    fn update_pi_tracker(&mut self, queued_after: f64, transient_recovery: bool) {
        if self.dev_sr <= 0 {
            return;
        }
        let live_q_ms = (queued_after * 1000.0) / (self.dev_sr as f64);
        self.measured_queue_ms = if self.measured_queue_ms <= 0.01 {
            live_q_ms
        } else {
            self.measured_queue_ms * 0.85 + live_q_ms * 0.15
        };
        let center = self.center_target_frames();
        let err = queued_after - center;
        self.err_ema = self.err_ema * 0.985 + err * 0.015;
        if transient_recovery {
            return;
        }
        // Ignore ±0.52 * period quantization sawtooth from async master vs BT 10ms period crossings
        let deadband = (self.period_frames.max(64) as f64) * 0.52;
        let ctrl_err = if self.err_ema.abs() > deadband {
            self.err_ema - deadband * self.err_ema.signum()
        } else {
            0.0
        };
        let sr_scale = 44100.0 / (self.dev_sr.max(8000) as f64);
        let prop_trim = (ctrl_err * 0.0000080 * sr_scale).clamp(-0.0012, 0.0012);
        let unclamped = prop_trim + self.integral_trim;
        let desired_trim = unclamped.clamp(-0.0020, 0.0020);
        let slew_cap = if ctrl_err.abs() > (self.target_total_queued as f64) * 0.50 {
            2.5e-5
        } else {
            8e-6
        };
        let delta = (desired_trim - self.applied_trim).clamp(-slew_cap, slew_cap);
        let slew_limited = (desired_trim - (self.applied_trim + delta)).abs() > 1e-9 || unclamped.abs() > 0.0020;
        let cand_i = self.integral_trim + ctrl_err * 3.5e-9 * sr_scale;
        // Anti-windup: freeze or unwind integrator when slew-limited or saturated
        if !slew_limited || cand_i.abs() < self.integral_trim.abs() {
            self.integral_trim = cand_i.clamp(-0.0015, 0.0015);
        }
        self.applied_trim = (self.applied_trim + delta).clamp(-0.0020, 0.0020);
    }

    #[inline]
    fn cubic_hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
        let c0 = y1;
        let c1 = 0.5 * (y2 - y0);
        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        ((c3 * t + c2) * t + c1) * t + c0
    }

    #[inline]
    fn pick_hist(src: &[f32], idx: isize, ch_off: usize, h0: f32, h1: f32, h2: f32, h3: f32) -> f32 {
        if idx >= 0 {
            src[(idx as usize) * 2 + ch_off]
        } else if idx == -1 {
            h3
        } else if idx == -2 {
            h2
        } else if idx == -3 {
            h1
        } else {
            h0
        }
    }

    #[inline]
    fn push_sample(&mut self, l: f32, r: f32) {
        if self.fill >= RING_CAPACITY - 2 {
            self.rd = (self.rd + 1) & RING_MASK;
            self.fill -= 1;
        }
        self.ring_l[self.wr] = if l.is_finite() { l } else { 0.0 };
        self.ring_r[self.wr] = if r.is_finite() { r } else { 0.0 };
        self.wr = (self.wr + 1) & RING_MASK;
        self.fill += 1;
    }

    fn push_hist_tail(&mut self, src: &[f32], src_frames: usize) {
        if src_frames >= 4 {
            let b = (src_frames - 4) * 2;
            self.hl0 = src[b];
            self.hr0 = src[b + 1];
            self.hl1 = src[b + 2];
            self.hr1 = src[b + 3];
            self.hl2 = src[b + 4];
            self.hr2 = src[b + 5];
            self.hl3 = src[b + 6];
            self.hr3 = src[b + 7];
        } else {
            for i in 0..src_frames {
                self.hl0 = self.hl1;
                self.hl1 = self.hl2;
                self.hl2 = self.hl3;
                self.hl3 = src[i * 2];
                self.hr0 = self.hr1;
                self.hr1 = self.hr2;
                self.hr2 = self.hr3;
                self.hr3 = src[i * 2 + 1];
            }
        }
    }

    fn push_and_drain(&mut self, src: &[f32], src_frames: usize) {
        if !self.open_ok {
            return;
        }
        let Some((client, render, buf_frames)) = self
            .stream
            .as_ref()
            .map(|o| (o.client.clone(), o.render.clone(), o.buf_frames))
        else {
            return;
        };

        unsafe {
            let Ok(pad) = client.GetCurrentPadding() else {
                self.stream_lost = true;
                self.close();
                return;
            };
            self.stream_poll_ticks = self.stream_poll_ticks.wrapping_add(1);
            if self.stream_poll_ticks % 24 == 1 {
                if let Ok(lat_hns) = client.GetStreamLatency() {
                    if lat_hns > 0 {
                        self.live_stream_ms = (lat_hns as f64) / 10_000.0;
                    }
                }
            }
            if buf_frames <= pad {
                return;
            }
            let free = buf_frames - pad;

            if src_frames > 0 {
                self.resample_push(src, src_frames);
            }

            // Crossfaded overrun recovery (prevents audible click or runaway latency if OS stalls)
            let overran = self.recover_overrun(pad);

            // Protect against hardware underrun both during idle keepalive and active stalls
            let projected_pad = pad + (self.fill.min(free as usize) as u32);
            let pad_before_ring = if self.fill == 0 && pad < self.idle_floor_frames {
                free.min(self.target_cushion_frames.saturating_sub(pad))
            } else if src_frames > 0 && pad < (self.idle_floor_frames / 2).max(64) && projected_pad < self.idle_floor_frames {
                free.min(self.idle_floor_frames.saturating_sub(projected_pad))
            } else {
                0
            };
            if pad_before_ring > 0 {
                self.fade_in_gain = 0.0;
            }
            // Cap WASAPI buffer fill at setpoint so A2DP stalls cannot bloat un-retractable OS pad
            let wasapi_cap = self.target_total_queued.max(self.target_cushion_frames);
            let wasapi_room = (free.saturating_sub(pad_before_ring) as usize)
                .min(wasapi_cap.saturating_sub(pad + pad_before_ring) as usize);
            let take_from_ring = self.fill.min(wasapi_room) as u32;
            let total_write = pad_before_ring + take_from_ring;

            if total_write > 0 {
                let Ok(out_ptr) = render.GetBuffer(total_write) else {
                    self.stream_lost = true;
                    self.close();
                    return;
                };
                if out_ptr.is_null() {
                    self.stream_lost = true;
                    self.close();
                    return;
                }

                let mut out_idx = 0usize;
                for _ in 0..pad_before_ring {
                    self.last_out_l *= 0.92;
                    self.last_out_r *= 0.92;
                    let ol = if self.last_out_l.abs() < 1e-5 { 0.0 } else { self.last_out_l };
                    let or_ = if self.last_out_r.abs() < 1e-5 { 0.0 } else { self.last_out_r };
                    self.scratch[out_idx] = ol;
                    self.scratch[out_idx + 1] = or_;
                    out_idx += 2;
                }
                for _ in 0..take_from_ring {
                    let mut l = self.ring_l[self.rd];
                    let mut r = self.ring_r[self.rd];
                    if self.fade_in_gain < 0.9999 {
                        self.fade_in_gain = (self.fade_in_gain + (1.0 / 128.0)).min(1.0);
                        l *= self.fade_in_gain;
                        r *= self.fade_in_gain;
                    }
                    self.rd = (self.rd + 1) & RING_MASK;
                    self.scratch[out_idx] = l;
                    self.scratch[out_idx + 1] = r;
                    out_idx += 2;
                    self.last_out_l = l;
                    self.last_out_r = r;
                }
                self.fill -= take_from_ring as usize;

                ptr::copy_nonoverlapping(self.scratch.as_ptr(), out_ptr as *mut f32, (total_write as usize) * 2);
                if render.ReleaseBuffer(total_write, 0).is_err() {
                    self.stream_lost = true;
                    self.close();
                    return;
                }
            }

            // Update live queue fill measurement & anti-windup PI ASRC tracker
            if src_frames > 0 && self.dev_sr > 0 {
                let queued_after = (pad + total_write) as f64 + (self.fill as f64);
                self.update_pi_tracker(queued_after, overran || pad_before_ring > 0);
            }
        }
    }

    fn close(&mut self) {
        self.open_ok = false;
        if let Some(ref opened) = self.stream {
            unsafe { let _ = opened.client.Stop(); }
        }
        self.stream = None;
        self.fill = 0;
        self.rd = 0;
        self.wr = 0;
        self.err_ema = 0.0;
        self.integral_trim = 0.0;
        self.applied_trim = 0.0;
    }
}

#[derive(Clone, Debug, Default)]
pub struct EndpointTimingInput {
    pub active: bool,
    pub device_id: String,
    pub is_bluetooth: bool,
    pub reported_stream_ms: f64,
    pub queue_ms: f64,
}

#[derive(Clone, Debug, Default)]
pub struct ChannelAlignmentPlan {
    pub path_front_ms: f64,
    pub path_center_ms: f64,
    pub path_rear_ms: f64,
    pub path_rear_right_ms: f64,
    pub path_woofer_ms: f64,
    pub applied_front_ms: f64,
    pub applied_center_ms: f64,
    pub applied_rear_ms: f64,
    pub applied_rear_right_ms: f64,
    pub applied_woofer_ms: f64,
    pub any_bt_active: bool,
    pub bt_bypass_active: bool,
    pub min_floor_delay_ms: f64,
    pub active_align_delay_ms: f64,
    pub calibrated_rear: bool,
}

pub fn lookup_calibrated_offset(map: &BTreeMap<String, f64>, dev_id: &str) -> Option<f64> {
    if dev_id.is_empty() {
        return None;
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(dev_id))
        .map(|(_, &v)| v.clamp(0.0, 450.0))
}

fn estimated_extra_hw_ms(
    ep: &EndpointTimingInput,
    calibrated_offsets: &BTreeMap<String, f64>,
) -> (f64, bool) {
    if !ep.active {
        return (0.0, false);
    }
    if let Some(cal) = lookup_calibrated_offset(calibrated_offsets, &ep.device_id) {
        return (cal, true);
    }
    (0.0, false)
}

/// Automatically aligns faster devices to the slowest active device with zero extra headroom.
/// When Bluetooth outputs are disconnected, muted, or disabled, BT compensation drops immediately.
pub fn compute_channel_alignment(
    s: &AppSettings,
    front: &EndpointTimingInput,
    center: &EndpointTimingInput,
    rear: &EndpointTimingInput,
    rear_right: &EndpointTimingInput,
    woofer: &EndpointTimingInput,
) -> ChannelAlignmentPlan {
    let mut plan = ChannelAlignmentPlan::default();

    let calc_path = |ep: &EndpointTimingInput| -> (f64, bool) {
        if !ep.active {
            return (0.0, false);
        }
        let (extra, cal) = estimated_extra_hw_ms(ep, &s.calibrated_device_offsets_ms);
        ((ep.queue_ms + ep.reported_stream_ms + extra).max(0.0), cal)
    };

    let (pf, _) = calc_path(front);
    let (pc, _) = calc_path(center);
    let (pr, cal_r) = calc_path(rear);
    let (prr, cal_rr) = calc_path(rear_right);
    let (pw, cal_w) = calc_path(woofer);

    plan.path_front_ms = pf;
    plan.path_center_ms = pc;
    plan.path_rear_ms = pr;
    plan.path_rear_right_ms = prr;
    plan.path_woofer_ms = pw;

    plan.any_bt_active = (front.active && front.is_bluetooth)
        || (center.active && center.is_bluetooth)
        || (rear.active && rear.is_bluetooth)
        || (rear_right.active && rear_right.is_bluetooth)
        || (woofer.active && woofer.is_bluetooth);
    plan.bt_bypass_active = !plan.any_bt_active;
    plan.calibrated_rear = (rear.active && rear.is_bluetooth && cal_r)
        || (rear_right.active && rear_right.is_bluetooth && cal_rr)
        || (woofer.active && woofer.is_bluetooth && cal_w);

    let mut floor_ms = 0.0_f64;
    for (act, p) in [
        (front.active, pf),
        (center.active, pc),
        (rear.active, pr),
        (rear_right.active, prr),
        (woofer.active, pw),
    ] {
        if act && p > floor_ms {
            floor_ms = p;
        }
    }
    plan.min_floor_delay_ms = floor_ms;

    let align_for = |ep: &EndpointTimingInput, path_ms: f64, user_trim: f64| -> f64 {
        if !ep.active {
            return 0.0;
        }
        let auto_ms = if s.auto_sync_enabled {
            (floor_ms - path_ms).max(0.0)
        } else {
            0.0
        };
        (auto_ms + user_trim).clamp(0.0, 450.0)
    };

    plan.applied_front_ms = align_for(front, pf, s.external_delay_ms);
    plan.applied_center_ms = align_for(center, pc, s.laptop_delay_ms);
    plan.applied_rear_ms = align_for(rear, pr, s.rear_delay_ms);
    plan.applied_rear_right_ms = align_for(rear_right, prr, s.rear_right_delay_ms);
    plan.applied_woofer_ms = align_for(woofer, pw, s.woofer_delay_ms);

    plan.active_align_delay_ms = plan
        .applied_front_ms
        .max(plan.applied_center_ms)
        .max(plan.applied_rear_ms)
        .max(plan.applied_rear_right_ms)
        .max(plan.applied_woofer_ms);
    plan
}

fn format_sync_note(plan: &ChannelAlignmentPlan, wired_fast_ms: f64) -> String {
    if plan.bt_bypass_active {
        format!(
            "Wired-only ultra-low latency active (~{:.0} ms) — Bluetooth compensation bypassed",
            wired_fast_ms.max(0.0)
        )
    } else if plan.calibrated_rear {
        format!(
            "Calibrated Bluetooth floor (~{:.0} ms) — wired speakers aligned to match",
            plan.min_floor_delay_ms
        )
    } else {
        format!(
            "Bluetooth sets ~{:.0} ms minimum floor — disconnecting or muting it restores instant wired latency",
            plan.min_floor_delay_ms
        )
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedSpeakerTarget {
    pub device_id: String,
    pub device_name: String,
    pub role: SpeakerRole,
    pub is_bluetooth: bool,
}

#[derive(Clone, Debug)]
pub struct SetupPreviewTiming {
    pub device_name: String,
    pub role: SpeakerRole,
    pub is_bluetooth: bool,
    pub online: bool,
    pub path_latency_ms: f64,
    pub applied_delay_ms: f64,
}

pub fn names_match_dev(a: &str, b: &str) -> bool {
    let al = a.trim().to_ascii_lowercase();
    let bl = b.trim().to_ascii_lowercase();
    if al.is_empty() || bl.is_empty() {
        return false;
    }
    al == bl || al.contains(&bl) || bl.contains(&al)
}

fn resolve_targets_from_settings(
    s: &AppSettings,
    devs: &[AudioDeviceInfo],
    solo_dev_id: &str,
) -> (ResolvedEndpoints, Vec<ResolvedSpeakerTarget>) {
    let mut ep = ResolvedEndpoints::default();
    let mut targets: Vec<ResolvedSpeakerTarget> = Vec::new();

    let already_used = |list: &[ResolvedSpeakerTarget], id: &str| -> bool {
        list.iter().any(|t| t.device_id.eq_ignore_ascii_case(id))
    };

    if !s.configured_speakers.is_empty() {
        for pick in &s.configured_speakers {
            let role_enabled = match pick.role {
                SpeakerRole::RearLeft | SpeakerRole::RearRight => s.enable_rear,
                SpeakerRole::Subwoofer => s.enable_woofer,
                _ => true,
            };
            if !role_enabled {
                continue;
            }
            let dev_opt = find_by_id(devs, &pick.device_id, Some("render"))
                .filter(|d| d.is_active())
                .or_else(|| {
                    if !pick.bt_mac.is_empty() {
                        devs.iter()
                            .filter(|d| {
                                d.flow == "render"
                                    && d.is_active()
                                    && d.bt_mac.eq_ignore_ascii_case(&pick.bt_mac)
                                    && !already_used(&targets, &d.id)
                            })
                            .max_by_key(|d| is_clean_render_speaker(d) as u8)
                            .cloned()
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    devs.iter()
                        .filter(|d| {
                            d.flow == "render"
                                && d.is_active()
                                && (!pick.is_bluetooth || d.is_bluetooth)
                                && (names_match_dev(&d.name, &pick.device_name)
                                    || names_match_dev(&d.interface_name, &pick.device_name))
                                && !already_used(&targets, &d.id)
                        })
                        .max_by_key(|d| is_clean_render_speaker(d) as u8)
                        .cloned()
                });
            if let Some(d) = dev_opt {
                if !already_used(&targets, &d.id) {
                    targets.push(ResolvedSpeakerTarget {
                        device_id: d.id,
                        device_name: d.name,
                        role: pick.role,
                        is_bluetooth: d.is_bluetooth,
                    });
                }
            }
        }

        // Preserve laptop built-in Center speaker automatically if no device explicitly claimed Center
        if !targets.iter().any(|t| t.role == SpeakerRole::Center) {
            let center_dev = if !s.center_device_id.is_empty() {
                find_by_id(devs, &s.center_device_id, Some("render"))
                    .filter(|d| !already_used(&targets, &d.id))
            } else {
                find_by_hint(devs, "render", |d| {
                    is_clean_render_speaker(d)
                        && d.is_laptop_hint
                        && !d.is_bluetooth
                        && !already_used(&targets, &d.id)
                })
            };
            if let Some(d) = center_dev {
                targets.push(ResolvedSpeakerTarget {
                    device_id: d.id,
                    device_name: d.name,
                    role: SpeakerRole::Center,
                    is_bluetooth: d.is_bluetooth,
                });
            }
        }
    } else {
        let ext_dev = if !s.external_device_id.is_empty() {
            find_by_id(devs, &s.external_device_id, Some("render"))
        } else {
            find_by_hint(devs, "render", |d| {
                is_clean_render_speaker(d) && d.is_external_hint && !d.is_bluetooth
            })
            .or_else(|| {
                find_by_hint(devs, "render", |d| {
                    is_clean_render_speaker(d) && d.is_default && !d.is_bluetooth
                })
            })
            .or_else(|| {
                find_by_hint(devs, "render", |d| {
                    is_clean_render_speaker(d) && !d.is_bluetooth
                })
            })
            .or_else(|| find_by_hint(devs, "render", is_clean_render_speaker))
        };
        if let Some(d) = ext_dev {
            targets.push(ResolvedSpeakerTarget {
                device_id: d.id,
                device_name: d.name,
                role: SpeakerRole::FrontLR,
                is_bluetooth: d.is_bluetooth,
            });
        }

        let lap_dev = if !s.center_device_id.is_empty() {
            find_by_id(devs, &s.center_device_id, Some("render"))
                .filter(|d| !already_used(&targets, &d.id))
        } else {
            find_by_hint(devs, "render", |d| {
                is_clean_render_speaker(d)
                    && d.is_laptop_hint
                    && !d.is_bluetooth
                    && !already_used(&targets, &d.id)
            })
            .or_else(|| {
                find_by_hint(devs, "render", |d| {
                    is_clean_render_speaker(d) && !d.is_bluetooth && !already_used(&targets, &d.id)
                })
            })
        };
        if let Some(d) = lap_dev {
            targets.push(ResolvedSpeakerTarget {
                device_id: d.id,
                device_name: d.name,
                role: SpeakerRole::Center,
                is_bluetooth: d.is_bluetooth,
            });
        }

        if s.enable_woofer {
            let w_dev = find_by_id(devs, &s.woofer_device_id, Some("render")).or_else(|| {
                if !s.woofer_device_id.is_empty() {
                    return None;
                }
                find_by_hint(devs, "render", |d| {
                    let l = d.name.to_lowercase();
                    is_clean_render_speaker(d)
                        && !already_used(&targets, &d.id)
                        && (l.contains("woofer") || l.contains("subwoofer") || l.contains("lfe"))
                })
            });
            if let Some(d) = w_dev {
                if !already_used(&targets, &d.id) {
                    targets.push(ResolvedSpeakerTarget {
                        device_id: d.id,
                        device_name: d.name,
                        role: SpeakerRole::Subwoofer,
                        is_bluetooth: d.is_bluetooth,
                    });
                }
            }
        }

        if s.enable_rear {
            let r_dev = find_by_id(devs, &s.rear_device_id, Some("render")).or_else(|| {
                if !s.rear_device_id.is_empty() {
                    return None;
                }
                find_by_hint(devs, "render", |d| {
                    is_clean_render_speaker(d)
                        && !already_used(&targets, &d.id)
                        && d.name.to_lowercase().contains("rear left")
                })
                .or_else(|| {
                    find_by_hint(devs, "render", |d| {
                        is_clean_render_speaker(d)
                            && d.is_bluetooth
                            && !already_used(&targets, &d.id)
                            && !d.name.to_lowercase().contains("rear right")
                    })
                })
            });
            if let Some(d) = r_dev {
                if !already_used(&targets, &d.id) {
                    targets.push(ResolvedSpeakerTarget {
                        device_id: d.id,
                        device_name: d.name,
                        role: SpeakerRole::RearLeft,
                        is_bluetooth: d.is_bluetooth,
                    });
                }
            }

            let rr_dev = find_by_id(devs, &s.rear_right_device_id, Some("render")).or_else(|| {
                if !s.rear_right_device_id.is_empty() {
                    return None;
                }
                find_by_hint(devs, "render", |d| {
                    is_clean_render_speaker(d)
                        && !already_used(&targets, &d.id)
                        && d.name.to_lowercase().contains("rear right")
                })
            });
            if let Some(d) = rr_dev {
                if !already_used(&targets, &d.id) {
                    targets.push(ResolvedSpeakerTarget {
                        device_id: d.id,
                        device_name: d.name,
                        role: SpeakerRole::RearRight,
                        is_bluetooth: d.is_bluetooth,
                    });
                }
            }
        }
    }

    // Ensure a solo test target from Configure Device is always openable in test mode
    if !solo_dev_id.is_empty() && !already_used(&targets, solo_dev_id) {
        if let Some(d) = find_by_id(devs, solo_dev_id, Some("render")) {
            targets.push(ResolvedSpeakerTarget {
                device_id: d.id,
                device_name: d.name,
                role: SpeakerRole::FrontLR,
                is_bluetooth: d.is_bluetooth,
            });
        }
    }

    // Populate primary scalar endpoints cleanly for UI stages and telemetry compatibility
    for t in &targets {
        match t.role {
            SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight | SpeakerRole::MirrorAll
                if ep.ext_id.is_empty() =>
            {
                ep.ext_id = t.device_id.clone();
                ep.ext_name = t.device_name.clone();
            }
            SpeakerRole::Center if ep.lap_id.is_empty() => {
                ep.lap_id = t.device_id.clone();
                ep.lap_name = t.device_name.clone();
            }
            SpeakerRole::RearLeft if ep.rear_id.is_empty() => {
                ep.rear_id = t.device_id.clone();
                ep.rear_name = t.device_name.clone();
            }
            SpeakerRole::RearRight if ep.rear_right_id.is_empty() => {
                ep.rear_right_id = t.device_id.clone();
                ep.rear_right_name = t.device_name.clone();
            }
            SpeakerRole::Subwoofer if ep.woofer_id.is_empty() => {
                ep.woofer_id = t.device_id.clone();
                ep.woofer_name = t.device_name.clone();
            }
            _ => {}
        }
    }

    if !s.capture_device_id.is_empty() {
        if let Some(cap) = find_by_id(devs, &s.capture_device_id, None) {
            ep.cap_id = cap.id;
            ep.cap_name = if cap.flow == "render" {
                format!("{} (Loopback)", cap.name)
            } else {
                cap.name
            };
        }
    } else if !ep.ext_id.is_empty() {
        ep.cap_id = ep.ext_id.clone();
        ep.cap_name = format!("{} (Loopback)", ep.ext_name);
    }

    (ep, targets)
}

/// Computes preview hardware path and automatic alignment delay for every picked device
/// shown inside the Configure Device review summary before committing.
pub fn estimate_picks_alignment(
    s: &AppSettings,
    devs: &[AudioDeviceInfo],
    picks: &[ConfiguredSpeakerPick],
) -> Vec<SetupPreviewTiming> {
    let wired_q = match s.latency_mode.as_str() {
        "ultra" | "low" => 4.0,
        "smooth" | "safe" => 16.0,
        _ => 7.0,
    };
    let bt_q = bt_queue_setpoint_ms(&s.latency_mode);

    let mut out = Vec::with_capacity(picks.len());
    let mut max_online_path = 0.0_f64;

    for pick in picks {
        let dev_opt = find_by_id(devs, &pick.device_id, Some("render"))
            .filter(|d| d.is_active())
            .or_else(|| {
                if !pick.bt_mac.is_empty() {
                    devs.iter()
                        .filter(|d| {
                            d.flow == "render"
                                && d.is_active()
                                && d.bt_mac.eq_ignore_ascii_case(&pick.bt_mac)
                        })
                        .max_by_key(|d| is_clean_render_speaker(d) as u8)
                        .cloned()
                } else {
                    None
                }
            })
            .or_else(|| {
                devs.iter()
                    .filter(|d| {
                        d.flow == "render"
                            && d.is_active()
                            && (!pick.is_bluetooth || d.is_bluetooth)
                            && (names_match_dev(&d.name, &pick.device_name)
                                || names_match_dev(&d.interface_name, &pick.device_name))
                    })
                    .max_by_key(|d| is_clean_render_speaker(d) as u8)
                    .cloned()
            });

        let (online, dev_id, is_bt, period_ms) = match dev_opt {
            Some(ref d) => {
                let p = if d.min_period_ms > 0.5 && !d.is_bluetooth {
                    d.min_period_ms
                } else if d.default_period_ms > 0.5 {
                    d.default_period_ms
                } else {
                    d.min_period_ms.max(0.0)
                };
                (true, d.id.clone(), d.is_bluetooth, p)
            }
            None => (false, pick.device_id.clone(), pick.is_bluetooth, 0.0),
        };

        let path_ms = if online {
            let q = if is_bt { bt_q } else { wired_q };
            let ep_in = EndpointTimingInput {
                active: true,
                device_id: dev_id.clone(),
                is_bluetooth: is_bt,
                reported_stream_ms: period_ms,
                queue_ms: q,
            };
            let (extra, _) = estimated_extra_hw_ms(&ep_in, &s.calibrated_device_offsets_ms);
            let total = (q + period_ms + extra).max(0.0);
            if total > max_online_path {
                max_online_path = total;
            }
            (total * 10.0).round() / 10.0
        } else {
            0.0
        };

        out.push(SetupPreviewTiming {
            device_name: pick.device_name.clone(),
            role: pick.role,
            is_bluetooth: is_bt,
            online,
            path_latency_ms: path_ms,
            applied_delay_ms: 0.0,
        });
    }

    for row in &mut out {
        if row.online && s.auto_sync_enabled {
            row.applied_delay_ms = ((max_online_path - row.path_latency_ms).max(0.0) * 10.0).round() / 10.0;
        }
    }
    out
}

fn role_manual_trim_ms(s: &AppSettings, role: SpeakerRole) -> f64 {
    match role {
        SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight | SpeakerRole::MirrorAll => {
            s.external_delay_ms
        }
        SpeakerRole::Center => s.laptop_delay_ms,
        SpeakerRole::RearLeft => s.rear_delay_ms,
        SpeakerRole::RearRight => s.rear_right_delay_ms,
        SpeakerRole::Subwoofer => s.woofer_delay_ms,
    }
}

fn role_is_enabled_unmuted(s: &AppSettings, role: SpeakerRole, master_m: bool) -> bool {
    if master_m {
        return false;
    }
    match role {
        SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight => !s.mute_external,
        SpeakerRole::Center => !s.mute_laptop,
        SpeakerRole::RearLeft => s.enable_rear && !s.mute_rear,
        SpeakerRole::RearRight => s.enable_rear && !s.mute_rear_right,
        SpeakerRole::Subwoofer => s.enable_woofer && !s.mute_woofer,
        SpeakerRole::MirrorAll => !(s.mute_external && s.mute_laptop),
    }
}

struct PendingBtSnapshot {
    pending: bool,
    rear_id: String,
    rear_name: String,
    rear_right_id: String,
    rear_right_name: String,
    woofer_id: String,
    woofer_name: String,
}

impl Default for PendingBtSnapshot {
    fn default() -> Self {
        Self {
            pending: false,
            rear_id: String::new(),
            rear_name: "Not connected".to_string(),
            rear_right_id: String::new(),
            rear_right_name: "Not connected".to_string(),
            woofer_id: String::new(),
            woofer_name: "Not connected".to_string(),
        }
    }
}

struct MediaHolder {
    decoder: Option<MediaDecoder>,
    playing: bool,
    volume: f32,
    error: String,
    file_path: String,
    load_version: i32,
    selected_subtitle_index: i32,
    external_subtitle_path: String,
    av_offset_ms: f64,
}

impl Default for MediaHolder {
    fn default() -> Self {
        Self {
            decoder: None,
            playing: false,
            volume: 0.85,
            error: String::new(),
            file_path: String::new(),
            load_version: 0,
            selected_subtitle_index: -2,
            external_subtitle_path: String::new(),
            av_offset_ms: 0.0,
        }
    }
}

struct SharedState {
    settings: AppSettings,
    mode: String,
    cached_devices: Vec<AudioDeviceInfo>,
    _default_render_id: String,
    telemetry: EngineTelemetry,
    pending_bt: PendingBtSnapshot,
    auto_sync: AutoSyncStatus,
    pending_calibration: Option<(BTreeMap<String, f64>, bool)>,
    tester_playing: bool,
    tester_channel: String,
    tester_pan: f32,
    tester_volume: f32,
    solo_test_device_id: String,
}

pub struct AudioRouter {
    shared: Arc<Mutex<SharedState>>,
    media: Arc<Mutex<MediaHolder>>,
    stop_requested: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    master_mute: Arc<AtomicBool>,
    devices_changed: Arc<AtomicBool>,
    ui_devices_changed: Arc<AtomicBool>,
    calibration_active: Arc<AtomicBool>,
    tester_epoch: Arc<AtomicU64>,
    media_epoch: Arc<AtomicU64>,
    bt_rear_ready: Arc<AtomicBool>,
    bt_rear_right_ready: Arc<AtomicBool>,
    bt_woofer_ready: Arc<AtomicBool>,
    threads: Mutex<(Option<JoinHandle<()>>, Option<JoinHandle<()>>)>,
    _device_watcher: AudioDeviceWatcher,
}

impl AudioRouter {
    pub fn new(initial_settings: AppSettings) -> Arc<Self> {
        let mut tel = EngineTelemetry::default();
        tel.mode = "live".to_string();
        let state = SharedState {
            settings: initial_settings,
            mode: "live".to_string(),
            cached_devices: Vec::new(),
            _default_render_id: String::new(),
            telemetry: tel,
            pending_bt: PendingBtSnapshot::default(),
            auto_sync: AutoSyncStatus::default(),
            pending_calibration: None,
            tester_playing: false,
            tester_channel: "none".to_string(),
            tester_pan: 0.0,
            tester_volume: 0.55,
            solo_test_device_id: String::new(),
        };
        let devices_changed = Arc::new(AtomicBool::new(false));
        let ui_devices_changed = Arc::new(AtomicBool::new(false));
        let _device_watcher = AudioDeviceWatcher::start(
            Arc::clone(&devices_changed),
            Arc::clone(&ui_devices_changed),
        );
        let router = Arc::new(Self {
            shared: Arc::new(Mutex::new(state)),
            media: Arc::new(Mutex::new(MediaHolder::default())),
            stop_requested: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            master_mute: Arc::new(AtomicBool::new(false)),
            devices_changed,
            ui_devices_changed,
            calibration_active: Arc::new(AtomicBool::new(false)),
            tester_epoch: Arc::new(AtomicU64::new(0)),
            media_epoch: Arc::new(AtomicU64::new(0)),
            bt_rear_ready: Arc::new(AtomicBool::new(false)),
            bt_rear_right_ready: Arc::new(AtomicBool::new(false)),
            bt_woofer_ready: Arc::new(AtomicBool::new(false)),
            threads: Mutex::new((None, None)),
            _device_watcher,
        });
        router.refresh_devices();
        router
    }

    pub fn take_ui_device_changed(&self) -> bool {
        self.ui_devices_changed.swap(false, Ordering::Relaxed)
    }

    pub fn take_pending_calibration(&self) -> Option<(BTreeMap<String, f64>, bool)> {
        self.shared.lock().unwrap().pending_calibration.take()
    }

    pub fn get_auto_sync_status(&self) -> AutoSyncStatus {
        self.shared.lock().unwrap().auto_sync.clone()
    }

    pub fn start_auto_sync(self: &Arc<Self>) {
        if self.calibration_active.swap(true, Ordering::SeqCst) {
            return;
        }
        self.devices_changed.store(true, Ordering::Relaxed);
        let r = Arc::clone(self);
        thread::Builder::new()
            .name("CenterStageAutoSync".to_string())
            .spawn(move || {
                r.run_auto_sync_worker();
            })
            .ok();
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn master_mute(&self) -> bool {
        self.master_mute.load(Ordering::Relaxed)
    }

    pub fn set_master_mute(&self, m: bool) {
        self.master_mute.store(m, Ordering::Relaxed);
    }

    pub fn refresh_devices(&self) -> Vec<AudioDeviceInfo> {
        let (list, def_id) = list_all_devices();
        let mut g = self.shared.lock().unwrap();
        g.cached_devices = list.clone();
        g._default_render_id = def_id;
        list
    }

    pub fn update_settings(&self, incoming: AppSettings) {
        let mut g = self.shared.lock().unwrap();
        let prev = &g.settings;
        let need_reopen = prev.capture_device_id != incoming.capture_device_id
            || prev.external_device_id != incoming.external_device_id
            || prev.center_device_id != incoming.center_device_id
            || prev.rear_device_id != incoming.rear_device_id
            || prev.rear_right_device_id != incoming.rear_right_device_id
            || prev.woofer_device_id != incoming.woofer_device_id
            || prev.enable_rear != incoming.enable_rear
            || prev.enable_woofer != incoming.enable_woofer
            || prev.latency_mode != incoming.latency_mode
            || prev.configured_speakers != incoming.configured_speakers;
        g.settings = incoming;
        if need_reopen {
            self.devices_changed.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_mode(&self, mode: &str) {
        if mode != "live" && mode != "media" && mode != "test" {
            return;
        }
        let mut changed = false;
        {
            let mut g = self.shared.lock().unwrap();
            if g.mode != mode {
                g.mode = mode.to_string();
                if mode != "test" {
                    g.tester_playing = false;
                }
                changed = true;
            }
        }
        if mode != "media" {
            self.media.lock().unwrap().playing = false;
        }
        if changed {
            self.devices_changed.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_tester(&self, playing: bool, channel: &str, pan: f64, volume: f64) {
        let ch = if channel.is_empty() { "none" } else { channel };
        let active = playing && ch != "none";
        let mut switch_to_test = false;
        {
            let mut g = self.shared.lock().unwrap();
            let had_solo = !g.solo_test_device_id.is_empty();
            g.solo_test_device_id.clear();
            g.tester_channel = ch.to_string();
            g.tester_pan = pan.clamp(-1.0, 1.0) as f32;
            g.tester_volume = volume.clamp(0.0, 1.0) as f32;
            g.tester_playing = active;
            if active || had_solo {
                self.tester_epoch.fetch_add(1, Ordering::Relaxed);
                if g.mode != "test" && active {
                    g.mode = "test".to_string();
                    switch_to_test = true;
                } else if had_solo {
                    switch_to_test = true;
                }
            }
        }
        if active {
            self.media.lock().unwrap().playing = false;
        }
        if switch_to_test {
            self.devices_changed.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_solo_device_test(
        &self,
        playing: bool,
        device_id: &str,
        role: SpeakerRole,
        volume: f64,
    ) {
        let active = playing && !device_id.is_empty();
        let ch = role.test_channel_key();
        let mut need_reopen = false;
        {
            let mut g = self.shared.lock().unwrap();
            let prev_solo = g.solo_test_device_id.clone();
            g.solo_test_device_id = if active {
                device_id.to_string()
            } else {
                String::new()
            };
            g.tester_channel = if active { ch.to_string() } else { "none".to_string() };
            g.tester_pan = 0.0;
            g.tester_volume = volume.clamp(0.0, 1.0) as f32;
            g.tester_playing = active;
            if active {
                self.tester_epoch.fetch_add(1, Ordering::Relaxed);
                if g.mode != "test" {
                    g.mode = "test".to_string();
                    need_reopen = true;
                } else if !prev_solo.eq_ignore_ascii_case(device_id) {
                    need_reopen = true;
                }
            }
        }
        if active {
            self.media.lock().unwrap().playing = false;
        }
        if need_reopen {
            self.devices_changed.store(true, Ordering::Relaxed);
        }
    }

    pub fn load_media(&self, file_path: &str) -> MediaState {
        self.load_media_internal(file_path, -1, 0.0, false)
    }

    pub fn select_audio_track(&self, track_index: i32) -> MediaState {
        let (path, pos, was_playing) = {
            let mh = self.media.lock().unwrap();
            if mh.file_path.is_empty() {
                return build_media_state(&mh);
            }
            let cur_pos = mh.decoder.as_ref().map(|d| d.position_sec()).unwrap_or(0.0);
            (mh.file_path.clone(), cur_pos, mh.playing)
        };
        self.load_media_internal(&path, track_index, pos, was_playing)
    }

    fn load_media_internal(
        &self,
        file_path: &str,
        track_idx: i32,
        seek_sec: f64,
        resume_playing: bool,
    ) -> MediaState {
        let mut mh = self.media.lock().unwrap();
        mh.decoder = None;
        mh.error.clear();
        if !mh.file_path.eq_ignore_ascii_case(file_path) {
            mh.external_subtitle_path.clear();
            mh.selected_subtitle_index = -2;
            mh.load_version += 1;
        }
        mh.file_path = file_path.to_string();
        mh.playing = false;

        match MediaDecoder::open(file_path, TARGET_SAMPLE_RATE, track_idx) {
            Ok(mut dec) => {
                if seek_sec > 0.05 {
                    dec.seek(seek_sec);
                }
                if track_idx == -1 && !dec.probe.subtitle_tracks.is_empty() {
                    for st in &dec.probe.subtitle_tracks {
                        if st.is_text_subtitle {
                            mh.selected_subtitle_index = st.index;
                            break;
                        }
                    }
                }
                mh.decoder = Some(dec);
                mh.playing = resume_playing;
                self.media_epoch.fetch_add(1, Ordering::Relaxed);
                drop(mh);
                {
                    let mut g = self.shared.lock().unwrap();
                    g.tester_playing = false;
                    if g.mode != "media" {
                        g.mode = "media".to_string();
                        self.devices_changed.store(true, Ordering::Relaxed);
                    }
                }
                let mh2 = self.media.lock().unwrap();
                build_media_state(&mh2)
            }
            Err(e) => {
                mh.error = e;
                build_media_state(&mh)
            }
        }
    }

    pub fn set_external_subtitle(&self, sub_path: &str) {
        let mut mh = self.media.lock().unwrap();
        mh.external_subtitle_path = sub_path.to_string();
        mh.selected_subtitle_index = if sub_path.is_empty() { -2 } else { -1 };
    }

    pub fn select_subtitle_track(&self, idx: i32) {
        self.media.lock().unwrap().selected_subtitle_index = idx;
    }

    pub fn get_external_subtitle_path(&self) -> String {
        self.media.lock().unwrap().external_subtitle_path.clone()
    }

    pub fn control_media(&self, action: &str, value: f64) -> MediaState {
        let mut mh = self.media.lock().unwrap();
        match action {
            "play" if mh.decoder.is_some() => {
                if let Some(d) = mh.decoder.as_mut() {
                    if d.end_of_stream {
                        d.seek(0.0);
                    }
                }
                mh.playing = true;
                let ms = build_media_state(&mh);
                drop(mh);
                let mut g = self.shared.lock().unwrap();
                g.tester_playing = false;
                if g.mode != "media" {
                    g.mode = "media".to_string();
                    self.devices_changed.store(true, Ordering::Relaxed);
                }
                return ms;
            }
            "pause" => {
                mh.playing = false;
            }
            "stop" => {
                mh.playing = false;
                if let Some(d) = mh.decoder.as_mut() {
                    d.seek(0.0);
                }
                self.media_epoch.fetch_add(1, Ordering::Relaxed);
            }
            "seek" => {
                if let Some(d) = mh.decoder.as_mut() {
                    d.seek(value);
                }
                self.media_epoch.fetch_add(1, Ordering::Relaxed);
            }
            "volume" => {
                mh.volume = value.clamp(0.0, 1.5) as f32;
            }
            "avoffset" => {
                mh.av_offset_ms = value.clamp(-500.0, 500.0);
            }
            _ => {}
        }
        build_media_state(&mh)
    }

    pub fn get_telemetry(&self) -> EngineTelemetry {
        self.shared.lock().unwrap().telemetry.clone()
    }

    pub fn start(self: &Arc<Self>) {
        let mut handles = self.threads.lock().unwrap();
        if self.running.load(Ordering::Relaxed) {
            return;
        }
        self.stop_requested.store(false, Ordering::Relaxed);
        self.running.store(true, Ordering::Relaxed);

        let r1 = Arc::clone(self);
        let h_worker = thread::Builder::new()
            .name("CenterStageAudioWorker".to_string())
            .spawn(move || r1.worker_loop())
            .ok();

        let r2 = Arc::clone(self);
        let h_watch = thread::Builder::new()
            .name("CenterStageBtWatcher".to_string())
            .spawn(move || r2.bt_watcher_loop())
            .ok();

        *handles = (h_worker, h_watch);
    }

    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::Relaxed);
        let (hw, hb) = {
            let mut handles = self.threads.lock().unwrap();
            (handles.0.take(), handles.1.take())
        };
        if let Some(h) = hw {
            let _ = h.join();
        }
        if let Some(h) = hb {
            let _ = h.join();
        }
        self.running.store(false, Ordering::Relaxed);
        let ms = {
            let mh = self.media.lock().unwrap();
            build_media_state(&mh)
        };
        let mut g = self.shared.lock().unwrap();
        let mut t = EngineTelemetry::default();
        t.running = false;
        t.mode = g.mode.clone();
        t.status = "Stopped".to_string();
        t.media = ms;
        t.tester = TesterState {
            active: g.mode == "test",
            channel: g.tester_channel.clone(),
            pan: g.tester_pan as f64,
            volume: g.tester_volume as f64,
            playing: g.tester_playing,
        };
        g.telemetry = t;
    }

    fn bt_watcher_loop(&self) {
        let _com = ComGuard::enter();
        while !self.stop_requested.load(Ordering::Relaxed) {
            for _ in 0..12 {
                if self.stop_requested.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
            if self.stop_requested.load(Ordering::Relaxed) {
                break;
            }
            let s = self.shared.lock().unwrap().settings.clone();
            let miss_rear_l = s.enable_rear && !self.bt_rear_ready.load(Ordering::Relaxed);
            let miss_rear_r = s.enable_rear && !self.bt_rear_right_ready.load(Ordering::Relaxed);
            let miss_woofer = s.enable_woofer && !self.bt_woofer_ready.load(Ordering::Relaxed);
            if !miss_rear_l && !miss_rear_r && !miss_woofer {
                continue;
            }

            let ep = self.resolve_endpoints(&s);
            let found_any = (miss_rear_l && !ep.rear_id.is_empty())
                || (miss_rear_r && !ep.rear_right_id.is_empty())
                || (miss_woofer && !ep.woofer_id.is_empty());
            if found_any {
                let mut g = self.shared.lock().unwrap();
                g.pending_bt = PendingBtSnapshot {
                    pending: true,
                    rear_id: ep.rear_id,
                    rear_name: ep.rear_name,
                    rear_right_id: ep.rear_right_id,
                    rear_right_name: ep.rear_right_name,
                    woofer_id: ep.woofer_id,
                    woofer_name: ep.woofer_name,
                };
            }
        }
    }

    fn resolve_endpoints(&self, s: &AppSettings) -> ResolvedEndpoints {
        let devs = self.refresh_devices();
        let solo = self.shared.lock().unwrap().solo_test_device_id.clone();
        let (ep, _) = resolve_targets_from_settings(s, &devs, &solo);
        ep
    }

    fn resolve_endpoints_and_targets(
        &self,
        s: &AppSettings,
    ) -> (ResolvedEndpoints, Vec<ResolvedSpeakerTarget>) {
        let devs = self.refresh_devices();
        let solo = self.shared.lock().unwrap().solo_test_device_id.clone();
        resolve_targets_from_settings(s, &devs, &solo)
    }

    fn build_windows_mute_warning(&self, ids: &[&str]) -> String {
        let devs = self.shared.lock().unwrap().cached_devices.clone();
        let mut probs = Vec::new();
        for id in ids {
            if id.is_empty() {
                continue;
            }
            if let Some(d) = find_by_id(&devs, id, Some("render")) {
                if d.win_muted || d.win_volume_pct < 40 {
                    if d.win_muted {
                        probs.push(format!("{} (Muted)", d.name));
                    } else {
                        probs.push(format!("{} ({}% low vol)", d.name, d.win_volume_pct));
                    }
                }
            }
        }
        if probs.is_empty() {
            String::new()
        } else {
            format!(
                "Windows audio is muted/low on: {}. Unmute in Windows Sound Mixer (or click Unmute in Windows).",
                probs.join(", ")
            )
        }
    }

    fn worker_loop(&self) {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();

        let mut rt = EngineDspRuntime::new();

        while !self.stop_requested.load(Ordering::Relaxed) {
            if self.calibration_active.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            self.devices_changed.store(false, Ordering::Relaxed);
            let (s, mode) = {
                let g = self.shared.lock().unwrap();
                (g.settings.clone(), g.mode.clone())
            };
            let (ep, targets) = self.resolve_endpoints_and_targets(&s);

            let res = if mode == "live" {
                let cap_lower = ep.cap_name.to_lowercase();
                let is_virtual = ep.cap_id.contains("{0.0.1.")
                    && (cap_lower.contains("cable")
                        || cap_lower.contains("voicemeeter")
                        || cap_lower.contains("virtual"));
                if is_virtual {
                    self.run_virtual_bridge_4ch(&ep, &mut rt)
                } else {
                    self.run_live_loopback(&ep, &targets, &mut rt)
                }
            } else {
                self.run_dual_split(&mode, &ep, &targets, &mut rt)
            };

            if let Err(err) = res {
                self.bt_rear_ready.store(false, Ordering::Relaxed);
                self.bt_rear_right_ready.store(false, Ordering::Relaxed);
                self.bt_woofer_ready.store(false, Ordering::Relaxed);

                let ms = build_media_state(&self.media.lock().unwrap());
                let mut g = self.shared.lock().unwrap();
                let mut t = EngineTelemetry::default();
                t.running = true;
                t.mode = mode;
                t.status = "Reconnecting".to_string();
                t.error = err;
                t.capture_device_name = ep.cap_name;
                t.external_device_name = ep.ext_name;
                t.center_device_name = ep.lap_name;
                t.rear_device_name = ep.rear_name;
                t.rear_right_device_name = ep.rear_right_name;
                t.woofer_device_name = ep.woofer_name;
                t.active_capture_id = ep.cap_id;
                t.active_external_id = ep.ext_id;
                t.active_center_id = ep.lap_id;
                t.active_rear_id = ep.rear_id;
                t.active_rear_right_id = ep.rear_right_id;
                t.active_woofer_id = ep.woofer_id;
                t.media = ms;
                t.tester = TesterState {
                    active: g.mode == "test",
                    channel: g.tester_channel.clone(),
                    pan: g.tester_pan as f64,
                    volume: g.tester_volume as f64,
                    playing: g.tester_playing,
                };
                g.telemetry = t;

                for _ in 0..15 {
                    if self.stop_requested.load(Ordering::Relaxed)
                        || self.devices_changed.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
        self.running.store(false, Ordering::Relaxed);
    }

    fn try_auto_reconnect_bt(
        &self,
        en: &IMMDeviceEnumerator,
        s: &AppSettings,
        avoid1: &str,
        avoid2: &str,
        ep: &mut ResolvedEndpoints,
        rt: &mut EngineDspRuntime,
    ) {
        let pend = {
            let mut g = self.shared.lock().unwrap();
            if !g.pending_bt.pending {
                return;
            }
            g.pending_bt.pending = false;
            std::mem::take(&mut g.pending_bt)
        };

        if s.enable_rear
            && !rt.bt_rear_out.is_ready()
            && !pend.rear_id.is_empty()
            && !pend.rear_id.eq_ignore_ascii_case(avoid1)
            && !pend.rear_id.eq_ignore_ascii_case(avoid2)
        {
            ep.rear_id = pend.rear_id;
            ep.rear_name = pend.rear_name;
            rt.bt_rear_out.open(en, &ep.rear_id, &s.latency_mode, TARGET_SAMPLE_RATE);
        }
        if s.enable_rear
            && !rt.bt_rear_right_out.is_ready()
            && !pend.rear_right_id.is_empty()
            && !pend.rear_right_id.eq_ignore_ascii_case(avoid1)
            && !pend.rear_right_id.eq_ignore_ascii_case(avoid2)
            && !pend.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            ep.rear_right_id = pend.rear_right_id;
            ep.rear_right_name = pend.rear_right_name;
            rt.bt_rear_right_out.open(en, &ep.rear_right_id, &s.latency_mode, TARGET_SAMPLE_RATE);
        }
        if s.enable_woofer
            && !rt.bt_woofer_out.is_ready()
            && !pend.woofer_id.is_empty()
            && !pend.woofer_id.eq_ignore_ascii_case(avoid1)
            && !pend.woofer_id.eq_ignore_ascii_case(avoid2)
            && !pend.woofer_id.eq_ignore_ascii_case(&ep.rear_id)
            && !pend.woofer_id.eq_ignore_ascii_case(&ep.rear_right_id)
        {
            ep.woofer_id = pend.woofer_id;
            ep.woofer_name = pend.woofer_name;
            rt.bt_woofer_out.open(en, &ep.woofer_id, &s.latency_mode, TARGET_SAMPLE_RATE);
        }

        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);
    }

    fn run_live_loopback(
        &self,
        initial_ep: &ResolvedEndpoints,
        targets: &[ResolvedSpeakerTarget],
        rt: &mut EngineDspRuntime,
    ) -> Result<(), String> {
        let mut ep = initial_ep.clone();
        if ep.cap_id.is_empty() || ep.lap_id.is_empty() {
            return Err("Both an External/Capture audio device and a Laptop Speaker device must be active.".to_string());
        }

        if ep.cap_id.eq_ignore_ascii_case(&ep.lap_id) {
            let ms = build_media_state(&self.media.lock().unwrap());
            {
                let mut g = self.shared.lock().unwrap();
                let mut w = EngineTelemetry::default();
                w.running = true;
                w.mode = "live".to_string();
                w.status = "Feedback Guard Active".to_string();
                w.feedback_blocked = true;
                w.warning = "Capture source and Laptop Center output are the same device! Choose different devices to prevent feedback.".to_string();
                w.capture_device_name = ep.cap_name.clone();
                w.external_device_name = ep.ext_name.clone();
                w.center_device_name = ep.lap_name.clone();
                w.rear_device_name = ep.rear_name.clone();
                w.rear_right_device_name = ep.rear_right_name.clone();
                w.woofer_device_name = ep.woofer_name.clone();
                w.media = ms;
                w.auto_sync = g.auto_sync.clone();
                g.telemetry = w;
            }
            while !self.stop_requested.load(Ordering::Relaxed)
                && !self.devices_changed.load(Ordering::Relaxed)
                && !self.calibration_active.load(Ordering::Relaxed)
            {
                if self.shared.lock().unwrap().mode != "live" {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            return Ok(());
        }

        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let cap_dev = get_device_by_id(&en, &ep.cap_id).ok_or_else(|| format!("Capture device unavailable: {}", ep.cap_name))?;
        let is_loopback = ep.cap_id.contains("{0.0.0.");
        let s_init = self.shared.lock().unwrap().settings.clone();

        let lap_opened = open_low_latency_render_device(&en, &ep.lap_id, &s_init.latency_mode, TARGET_SAMPLE_RATE, true)
            .ok_or_else(|| format!("Laptop Center device unavailable: {}", ep.lap_name))?;
        unsafe {
            if lap_opened.event.is_some() && lap_opened.period_frames > 0 {
                let prefill = lap_opened.period_frames.min(lap_opened.buf_frames);
                if let Ok(p) = lap_opened.render.GetBuffer(prefill) {
                    if !p.is_null() {
                        ptr::write_bytes(p, 0, (prefill as usize) * 8);
                        let _ = lap_opened.render.ReleaseBuffer(prefill, 0);
                    }
                }
            }
        }

        let (cap_client, cap_ch, cap_sr, cap_float, cap_bits, capture, cap_meter):
            (IAudioClient, usize, i32, bool, u16, IAudioCaptureClient, Option<IAudioMeterInformation>) = unsafe {
            let cap_c = cap_dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| format!("Capture activate failed: {e}"))?;
            let buf_hns = buffer_hns_for_mode(&s_init.latency_mode);

            let cap_fmt = cap_c.GetMixFormat().map_err(|e| format!("GetMixFormat failed: {e}"))?;
            if cap_fmt.is_null() {
                return Err("GetMixFormat returned null.".to_string());
            }
            let wf = &*cap_fmt;
            let c_ch = (wf.nChannels as usize).max(1);
            let c_sr = wf.nSamplesPerSec as i32;
            let c_flt = is_float_format(cap_fmt);
            let c_bits = wf.wBitsPerSample;

            let cap_flags = if is_loopback { stream_flag_loopback() } else { 0 };
            let cap_hr = cap_c.Initialize(share_mode_shared(), cap_flags, buf_hns, 0, cap_fmt, None);
            CoTaskMemFree(Some(cap_fmt as *const _));
            cap_hr.map_err(|e| format!("Capture Initialize failed: {e}"))?;

            let cap_svc = capture_service(&cap_c).ok_or_else(|| "GetService(IAudioCaptureClient) failed.".to_string())?;
            let c_meter = if is_loopback { meter_service(&cap_dev) } else { None };
            (cap_c, c_ch, c_sr, c_flt, c_bits, cap_svc, c_meter)
        };

        let lap_client = lap_opened.client;
        let lap_render = lap_opened.render;
        let lap_event = lap_opened.event;
        let lap_buf_frames = lap_opened.buf_frames;
        let lap_period_frames = lap_opened.period_frames;
        let lap_stream_lat_ms = lap_opened.reported_stream_latency_ms;
        let lap_is_bt = lap_opened.is_bluetooth;

        rt.clear_ring();
        rt.center_extractor.reset();
        rt.laptop_eq.reset();
        rt.woofer_crossover.reset();
        rt.rear_filter.reset();
        rt.clear_delays();
        rt.lap_lim_l.reset();
        rt.lap_lim_r.reset();
        rt.rear_lim_l.reset();
        rt.rear_lim_r.reset();
        rt.woofer_lim.reset();

        let mut live_bt_open_cnt = if lap_is_bt { 1usize } else { 0usize };
        let mut live_bt_warn = String::new();
        let mut note_bt_open = |name: &str, is_bt: bool, res: Result<(), String>| {
            match res {
                Ok(()) => {
                    if is_bt {
                        live_bt_open_cnt += 1;
                    }
                }
                Err(err) => {
                    if is_bt {
                        if live_bt_open_cnt >= 1 {
                            live_bt_warn = format!(
                                "Your Windows Bluetooth adapter allows 1 active audio stream at a time — \"{}\" could not start alongside an active Bluetooth speaker ({}). Try a second USB Bluetooth adapter or use wired + Bluetooth together.",
                                name, err
                            );
                        } else if live_bt_warn.is_empty() {
                            live_bt_warn = format!(
                                "Could not open Bluetooth audio stream for \"{}\": {}. Check Sound Settings or A2DP profile.",
                                name, err
                            );
                        }
                    }
                }
            }
        };

        if !ep.rear_id.is_empty() && !ep.rear_id.eq_ignore_ascii_case(&ep.cap_id) {
            let r = rt.bt_rear_out.open_res(&en, &ep.rear_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
            note_bt_open(&ep.rear_name, true, r);
        }
        if !ep.rear_right_id.is_empty()
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.cap_id)
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            let r = rt.bt_rear_right_out.open_res(&en, &ep.rear_right_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
            note_bt_open(&ep.rear_right_name, true, r);
        }
        if !ep.woofer_id.is_empty() && !ep.woofer_id.eq_ignore_ascii_case(&ep.cap_id) {
            let wf_is_bt = targets
                .iter()
                .find(|t| t.device_id.eq_ignore_ascii_case(&ep.woofer_id))
                .map(|t| t.is_bluetooth)
                .unwrap_or(false);
            let r = rt.bt_woofer_out.open_res(&en, &ep.woofer_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
            note_bt_open(&ep.woofer_name, wf_is_bt, r);
        }

        // Open any extra configured wired/Bluetooth speakers beyond core cap/center/rear/sub roles
        let mut extra_slots: Vec<ManagedSlot> = Vec::new();
        for t in targets.iter().filter(|t| {
            !t.device_id.eq_ignore_ascii_case(&ep.cap_id)
                && !t.device_id.eq_ignore_ascii_case(&ep.lap_id)
                && !t.device_id.eq_ignore_ascii_case(&ep.rear_id)
                && !t.device_id.eq_ignore_ascii_case(&ep.rear_right_id)
                && !t.device_id.eq_ignore_ascii_case(&ep.woofer_id)
                && (t.role == SpeakerRole::MirrorAll
                    || t.role == SpeakerRole::RearLeft
                    || t.role == SpeakerRole::RearRight
                    || t.role == SpeakerRole::Subwoofer
                    || !t.device_id.eq_ignore_ascii_case(&ep.ext_id))
        }) {
            match ManagedSlot::open_secondary_res(&en, t.clone(), &s_init.latency_mode) {
                Ok(slot) => {
                    note_bt_open(&t.device_name, t.is_bluetooth, Ok(()));
                    extra_slots.push(slot);
                }
                Err(err) => {
                    note_bt_open(&t.device_name, t.is_bluetooth, Err(err));
                }
            }
        }

        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

        let mut offline_bt_ids: Vec<String> = targets
            .iter()
            .filter(|t| t.is_bluetooth && !t.device_id.is_empty())
            .filter(|t| {
                let active_in_core = t.device_id.eq_ignore_ascii_case(&ep.lap_id)
                    || (t.device_id.eq_ignore_ascii_case(&ep.rear_id) && rt.bt_rear_out.is_ready())
                    || (t.device_id.eq_ignore_ascii_case(&ep.rear_right_id) && rt.bt_rear_right_out.is_ready())
                    || (t.device_id.eq_ignore_ascii_case(&ep.woofer_id) && rt.bt_woofer_out.is_ready());
                let active_in_extra = extra_slots
                    .iter()
                    .any(|sl| sl.output.is_ready() && sl.target.device_id.eq_ignore_ascii_case(&t.device_id));
                !(active_in_core || active_in_extra)
            })
            .map(|t| t.device_id.clone())
            .collect();
        let mut last_bt_wake_check = Instant::now();

        unsafe {
            let _ = cap_client.Start();
            let _ = lap_client.Start();
        }

        let mut tmp_cap = vec![0.0_f32; 8192];
        let mut tmp_ren = vec![0.0_f32; 4096];
        let mut tmp_rear = vec![0.0_f32; 4096];
        let mut tmp_rear_r = vec![0.0_f32; 4096];
        let mut tmp_woofer = vec![0.0_f32; 4096];
        let mut spec_copy = [0.0_f64; 16];
        let mut telemetry_tick = 5;

        let (mut rms_in_l, mut rms_in_r, mut rms_in_c, mut rms_in_s) = (0.0, 0.0, 0.0, 0.0);
        let (mut rms_lap_l, mut rms_lap_r, mut rms_rear_l, mut rms_rear_r, mut rms_woofer) =
            (0.0, 0.0, 0.0, 0.0, 0.0);
        let (mut lap_clip, mut rear_clip, mut woofer_clip) = (false, false, false);
        let mut last_audio_time = Instant::now();
        let src_ratio = (cap_sr as f64) / (TARGET_SAMPLE_RATE as f64);
        let mut src_pos = 0.0_f64;
        let (mut prev_l, mut prev_r) = (0.0_f32, 0.0_f32);
        let mut prev_mc = [0.0_f32; 8];
        let cap_is_discrete_mc = cap_ch >= 4;

        let init_gain = 1.0_f32;
        let mut auto_loop_gain = init_gain;
        let mut smooth_auto_gain = init_gain;
        let (mut last_in_l, mut last_in_r) = (0.0_f32, 0.0_f32);
        let mut start_fade_mul = 0.0_f32;
        let mut sub_env = 0.0_f32;
        let mut live_rear = LiveRearExtractor::default();
        let mut ring_primed = false;
        let mut window_raw_peak = 0.0_f32;
        let mut window_meter_peak = 0.0_f32;
        let mut window_frames = 0usize;
        let mut gain_window_ticks = 0usize;

        let res: Result<(), String> = (|| {
            while !self.stop_requested.load(Ordering::Relaxed)
                && !self.devices_changed.load(Ordering::Relaxed)
                && !self.calibration_active.load(Ordering::Relaxed)
            {
                let (s, mode_cur) = {
                    let g = self.shared.lock().unwrap();
                    (g.settings.clone(), g.mode.clone())
                };
                if mode_cur != "live" {
                    break;
                }
                let sleep_ms = sleep_ms_for_mode(&s.latency_mode);
                rt.laptop_eq.configure(TARGET_SAMPLE_RATE as f64, &s.laptop_eq);
                let target_fill = target_ring_frames(&s.latency_mode);

                let cap_id_snap = ep.cap_id.clone();
                let lap_id_snap = ep.lap_id.clone();
                self.try_auto_reconnect_bt(&en, &s, &cap_id_snap, &lap_id_snap, &mut ep, rt);

                if !offline_bt_ids.is_empty() && last_bt_wake_check.elapsed() >= Duration::from_millis(2500) {
                    last_bt_wake_check = Instant::now();
                    if offline_bt_ids.iter().any(|id| get_device_by_id(&en, id).is_some()) {
                        self.devices_changed.store(true, Ordering::Relaxed);
                        break;
                    }
                }

                unsafe {
                    while let Ok(pkt) = capture.GetNextPacketSize() {
                        if pkt == 0 {
                            break;
                        }
                        let mut data_ptr: *mut u8 = ptr::null_mut();
                        let mut read_frames = 0u32;
                        let mut flags = 0u32;
                        capture
                            .GetBuffer(&mut data_ptr, &mut read_frames, &mut flags, None, None)
                            .map_err(|_| "Audio capture device was disconnected or changed.".to_string())?;

                        let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                        if !is_silent && read_frames > 0 && !data_ptr.is_null() {
                            let rf = read_frames as usize;
                            let needed = rf * cap_ch;
                            if tmp_cap.len() < needed {
                                tmp_cap.resize(needed * 2, 0.0);
                            }
                            decode_input_buffer(data_ptr, rf, cap_ch, cap_float, cap_bits, &mut tmp_cap);
                            let mut any_sig = false;

                            if (src_ratio - 1.0).abs() < 0.001 {
                                for i in 0..rf {
                                    let frame = &tmp_cap[i * cap_ch..i * cap_ch + cap_ch];
                                    let mc = unpack_canonical_frame(frame, cap_ch);
                                    let mut abs_max = mc[0].abs().max(mc[1].abs());
                                    if cap_is_discrete_mc {
                                        for &v in &mc[2..] {
                                            abs_max = abs_max.max(v.abs());
                                        }
                                    }
                                    if abs_max > window_raw_peak {
                                        window_raw_peak = abs_max;
                                    }
                                    if abs_max > 0.0005 {
                                        window_frames += 1;
                                    }
                                    if abs_max > 0.00018 {
                                        any_sig = true;
                                    }
                                    smooth_auto_gain += (auto_loop_gain - smooth_auto_gain) * 0.0004;
                                    if cap_is_discrete_mc {
                                        let mut scaled = mc;
                                        for v in &mut scaled {
                                            *v *= smooth_auto_gain;
                                        }
                                        rt.push_ring_mc(scaled);
                                    } else {
                                        rt.push_ring(mc[0] * smooth_auto_gain, mc[1] * smooth_auto_gain);
                                    }
                                }
                            } else if rf > 0 {
                                let lim = (rf as f64) - 1.0;
                                while src_pos < lim {
                                    let idx0 = src_pos.floor() as isize;
                                    let frac = (src_pos - idx0 as f64) as f32;
                                    let mc0 = if idx0 < 0 {
                                        prev_mc
                                    } else {
                                        let u0 = idx0 as usize;
                                        unpack_canonical_frame(&tmp_cap[u0 * cap_ch..u0 * cap_ch + cap_ch], cap_ch)
                                    };
                                    let u1 = (idx0 + 1) as usize;
                                    let mc1 = unpack_canonical_frame(&tmp_cap[u1 * cap_ch..u1 * cap_ch + cap_ch], cap_ch);
                                    let mut mc_out = [0.0_f32; 8];
                                    let mut abs_max = 0.0_f32;
                                    for c in 0..8 {
                                        mc_out[c] = mc0[c] + (mc1[c] - mc0[c]) * frac;
                                        if cap_is_discrete_mc || c < 2 {
                                            abs_max = abs_max.max(mc_out[c].abs());
                                        }
                                    }
                                    if abs_max > window_raw_peak {
                                        window_raw_peak = abs_max;
                                    }
                                    if abs_max > 0.0005 {
                                        window_frames += 1;
                                    }
                                    if abs_max > 0.00018 {
                                        any_sig = true;
                                    }
                                    smooth_auto_gain += (auto_loop_gain - smooth_auto_gain) * 0.0004;
                                    if cap_is_discrete_mc {
                                        for v in &mut mc_out {
                                            *v *= smooth_auto_gain;
                                        }
                                        rt.push_ring_mc(mc_out);
                                    } else {
                                        rt.push_ring(mc_out[0] * smooth_auto_gain, mc_out[1] * smooth_auto_gain);
                                    }
                                    src_pos += src_ratio;
                                }
                                src_pos = (src_pos - rf as f64).max(-1.0);
                                let tail = rf - 1;
                                prev_mc = unpack_canonical_frame(&tmp_cap[tail * cap_ch..tail * cap_ch + cap_ch], cap_ch);
                                prev_l = prev_mc[0];
                                prev_r = prev_mc[1];
                            }

                            if any_sig {
                                last_audio_time = Instant::now();
                            }
                        }
                        let _ = capture.ReleaseBuffer(read_frames);
                    }
                }

                if rt.ring_fill > 3840 {
                    let drop = rt.ring_fill - target_fill;
                    rt.ring_read_pos = (rt.ring_read_pos + drop) & RING_MASK;
                    rt.ring_fill -= drop;
                }

                if let Some(ref cm) = cap_meter {
                    unsafe {
                        if let Ok(mp) = cm.GetPeakValue() {
                            if mp > window_meter_peak {
                                window_meter_peak = mp;
                            }
                        }
                    }
                    gain_window_ticks += 1;
                    if gain_window_ticks >= 24 {
                        if window_frames >= 2400 && window_raw_peak > 0.003 && window_meter_peak > 0.05 {
                            let c_lin = db_to_linear(s.center_gain_db).max(0.5);
                            let safe_ceil = (0.72 / c_lin).clamp(0.25, 0.85);
                            if window_raw_peak * smooth_auto_gain > safe_ceil {
                                auto_loop_gain = (safe_ceil / window_raw_peak).clamp(1.0, 5.0);
                            } else {
                                let desired = if window_meter_peak > window_raw_peak * 1.40 {
                                    (window_meter_peak * 0.78) / window_raw_peak
                                } else {
                                    1.0
                                };
                                let ratio = desired.clamp(1.0, (safe_ceil / window_raw_peak).clamp(1.0, 5.0));
                                let alpha = if ratio < auto_loop_gain { 0.35 } else { 0.14 };
                                auto_loop_gain += (ratio - auto_loop_gain) * alpha;
                            }
                        }
                        window_raw_peak = 0.0;
                        window_meter_peak = 0.0;
                        window_frames = 0;
                        gain_window_ticks = 0;
                    }
                }

                let pad_frames = unsafe {
                    lap_client
                        .GetCurrentPadding()
                        .map_err(|_| "Laptop speaker endpoint lost.".to_string())?
                };
                let effective_live_lap_ms =
                    (s.laptop_delay_ms - s.external_delay_ms.min(s.laptop_delay_ms)).max(0.0);
                let avail_frames = lap_buf_frames.saturating_sub(pad_frames) as usize;

                let min_reserve = if s.latency_mode == "ultra" { 96usize } else { 160usize };
                let ring_target = target_fill + min_reserve;
                if !ring_primed && rt.ring_fill >= ring_target {
                    ring_primed = true;
                    start_fade_mul = 0.0;
                }
                let pkt_flowing = last_audio_time.elapsed() < Duration::from_millis(250);
                if ring_primed && rt.ring_fill == 0 && !pkt_flowing {
                    ring_primed = false;
                    start_fade_mul = 0.0;
                }

                let max_pad = if lap_buf_frames <= lap_period_frames.saturating_mul(2) {
                    lap_buf_frames as usize
                } else {
                    max_render_pad_frames(&s.latency_mode)
                        .clamp(lap_period_frames.max(64), lap_buf_frames) as usize
                };
                let desired_write = max_pad.saturating_sub(pad_frames as usize).min(avail_frames);
                let write_frames = if ring_primed && rt.ring_fill > 0 {
                    if pad_frames >= lap_period_frames.min(192) {
                        let cushion_avail = rt.ring_fill.saturating_sub(min_reserve);
                        desired_write.min(cushion_avail)
                    } else {
                        avail_frames.min(rt.ring_fill)
                    }
                } else if !ring_primed && !pkt_flowing && last_in_l.abs().max(last_in_r.abs()) > 1e-5 {
                    avail_frames.min(256)
                } else {
                    0
                };

                let rrr_ready_now = rt.bt_rear_right_out.is_ready();
                let rr_ready_now = rt.bt_rear_out.is_ready();
                let master_m = self.master_mute.load(Ordering::Relaxed);
                let single_rear_blend = s.rear_mono_blend_single && (rr_ready_now ^ rrr_ready_now);
                let mirror_gain = db_to_linear(s.external_gain_db);
                for slot in &mut extra_slots {
                    slot.rms_sq = 0.0;
                    slot.clipping = false;
                }

                if write_frames > 0 {
                    let avail_frames = write_frames;
                    if tmp_ren.len() < avail_frames * 2 { tmp_ren.resize(avail_frames * 4, 0.0); }
                    if tmp_rear.len() < avail_frames * 2 { tmp_rear.resize(avail_frames * 4, 0.0); }
                    if tmp_rear_r.len() < avail_frames * 2 { tmp_rear_r.resize(avail_frames * 4, 0.0); }
                    if tmp_woofer.len() < avail_frames * 2 { tmp_woofer.resize(avail_frames * 4, 0.0); }
                    tmp_ren[..avail_frames * 2].fill(0.0);
                    tmp_rear[..avail_frames * 2].fill(0.0);
                    tmp_rear_r[..avail_frames * 2].fill(0.0);
                    tmp_woofer[..avail_frames * 2].fill(0.0);
                    for slot in &mut extra_slots {
                        if slot.out_buf.len() < avail_frames * 2 {
                            slot.out_buf.resize(avail_frames * 4, 0.0);
                        }
                        slot.out_buf[..avail_frames * 2].fill(0.0);
                    }

                    let center_gain = db_to_linear(s.center_gain_db);
                    let phase_sign = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };
                    let lap_delay_s = (effective_live_lap_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                    let muted = master_m || s.mute_laptop || s.center_algorithm == "off";
                    let eq_on = s.laptop_eq.enabled;
                    let algo = s.center_algorithm.as_str();
                    let focus = s.center_focus.clamp(0.0, 1.0) as f32;

                    let fill_err = rt.ring_fill as isize - target_fill as isize;
                    let mut step_rate = 1.0_f64;
                    if pkt_flowing && rt.ring_fill > target_fill / 2 && fill_err.abs() > 80 {
                        let adj = (fill_err as f64 * 0.000002).clamp(-0.002, 0.002);
                        step_rate = 1.0 + adj;
                        rt.drift_ppm = rt.drift_ppm * 0.985 + (adj * 1_000_000.0) * 0.015;
                    } else {
                        rt.drift_ppm *= 0.95;
                    }

                    rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, s.woofer_crossover_hz);
                    rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);
                    rt.lfe_fold_lp.configure(TARGET_SAMPLE_RATE as f64);
                    let rear_gain = db_to_linear(s.rear_gain_db);
                    let rear_right_gain = db_to_linear(s.rear_right_gain_db);
                    let woofer_gain = db_to_linear(s.woofer_gain_db);
                    // Differential BT alignment keeps multiple wireless rear/sub outputs phase-locked in live mode
                    let bt_rear_plan = compute_channel_alignment(
                        &s,
                        &EndpointTimingInput::default(),
                        &EndpointTimingInput::default(),
                        &EndpointTimingInput {
                            active: rr_ready_now && s.enable_rear && !master_m && !s.mute_rear,
                            device_id: ep.rear_id.clone(),
                            is_bluetooth: rt.bt_rear_out.is_bluetooth(),
                            reported_stream_ms: rt.bt_rear_out.reported_stream_ms(),
                            queue_ms: rt.bt_rear_out.target_queue_ms(),
                        },
                        &EndpointTimingInput {
                            active: rrr_ready_now && s.enable_rear && !master_m && !s.mute_rear_right,
                            device_id: ep.rear_right_id.clone(),
                            is_bluetooth: rt.bt_rear_right_out.is_bluetooth(),
                            reported_stream_ms: rt.bt_rear_right_out.reported_stream_ms(),
                            queue_ms: rt.bt_rear_right_out.target_queue_ms(),
                        },
                        &EndpointTimingInput {
                            active: rt.bt_woofer_out.is_ready() && s.enable_woofer && !master_m && !s.mute_woofer,
                            device_id: ep.woofer_id.clone(),
                            is_bluetooth: rt.bt_woofer_out.is_bluetooth(),
                            reported_stream_ms: rt.bt_woofer_out.reported_stream_ms(),
                            queue_ms: rt.bt_woofer_out.target_queue_ms(),
                        },
                    );
                    let rear_delay_s = (bt_rear_plan.applied_rear_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                    let rear_right_delay_s = (bt_rear_plan.applied_rear_right_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                    let woofer_delay_s = (bt_rear_plan.applied_woofer_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                    let amb = s.rear_ambient_mix.clamp(0.0, 1.0) as f32;

                    let (mut blk_in_l, mut blk_in_r, mut blk_in_c, mut blk_in_s, mut blk_lap_l, mut blk_lap_r) =
                        (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                    let (mut blk_rear_l, mut blk_rear_r, mut blk_w) = (0.0_f64, 0.0_f64, 0.0_f64);
                    let (mut blk_clip, mut blk_r_clip, mut blk_w_clip) = (false, false, false);

                    for i in 0..avail_frames {
                        let mut mc = [0.0_f32; 8];
                        if ring_primed && rt.ring_fill > 2 {
                            if cap_is_discrete_mc {
                                mc = rt.pop_ring_mc(step_rate);
                            } else {
                                let (l, r) = rt.pop_ring(step_rate);
                                mc[0] = l;
                                mc[1] = r;
                            }
                            if start_fade_mul < 1.0 {
                                start_fade_mul = (start_fade_mul + 1.0 / 256.0).min(1.0);
                                for v in &mut mc {
                                    *v *= start_fade_mul;
                                }
                            }
                            last_in_l = mc[0];
                            last_in_r = mc[1];
                        } else if ring_primed && rt.ring_fill > 0 {
                            if cap_is_discrete_mc {
                                mc = rt.pop_ring_mc(1.0);
                            } else {
                                let (l, r) = rt.pop_ring(1.0);
                                mc[0] = l;
                                mc[1] = r;
                            }
                            if start_fade_mul < 1.0 {
                                start_fade_mul = (start_fade_mul + 1.0 / 256.0).min(1.0);
                                for v in &mut mc {
                                    *v *= start_fade_mul;
                                }
                            }
                            last_in_l = mc[0];
                            last_in_r = mc[1];
                        } else {
                            last_in_l *= 0.94;
                            last_in_r *= 0.94;
                            mc[0] = if last_in_l.abs() < 1e-5 { 0.0 } else { last_in_l };
                            mc[1] = if last_in_r.abs() < 1e-5 { 0.0 } else { last_in_r };
                        }

                        let (mut in_l, mut in_r) = (mc[0], mc[1]);
                        if s.swap_external_lr {
                            std::mem::swap(&mut in_l, &mut in_r);
                        }

                        let mid = 0.5 * (in_l + in_r);
                        let side = 0.5 * (in_l - in_r);
                        blk_in_l += (in_l * in_l) as f64;
                        blk_in_r += (in_r * in_r) as f64;
                        blk_in_c += (if cap_is_discrete_mc { mc[2] } else { mid }).powi(2) as f64;
                        blk_in_s += (if cap_is_discrete_mc { mc[4].abs().max(mc[5].abs()) } else { side }).powi(2) as f64;

                        let (mut out_l, mut out_r, mut rl, mut rr, raw_sub);
                        if cap_is_discrete_mc {
                            // True discrete multichannel loopback: bypass stereo upmixer & ambient mix completely
                            let fc_in = mc[2];
                            let lfe_in = mc[3];
                            let sl_in = mc[4] + mc[6];
                            let sr_in = mc[5] + mc[7];
                            out_l = fc_in * center_gain * phase_sign;
                            out_r = out_l;
                            rl = sl_in;
                            rr = sr_in;
                            raw_sub = rt.woofer_crossover.process_mono(lfe_in);
                        } else {
                            (out_l, out_r) = if algo == "mirror" {
                                rt.center_extractor.process_sample(in_l, in_r, "mono", focus);
                                (in_l * center_gain * phase_sign, in_r * center_gain * phase_sign)
                            } else if matches!(
                                algo,
                                "mono" | "left_only" | "right_only" | "side_only" | "classic_mid" | "gate_center" | "fast_center" | "stft_center"
                            ) {
                                let c = rt.center_extractor.process_sample(in_l, in_r, algo, focus);
                                (c * center_gain * phase_sign, c * center_gain * phase_sign)
                            } else {
                                rt.center_extractor.process_sample(in_l, in_r, "off", focus);
                                (0.0, 0.0)
                            };
                            let c_act = rt.center_extractor.last_center_activity();
                            (rl, rr) = live_rear.step(in_l, in_r, c_act, amb);
                            raw_sub = rt.woofer_crossover.process_mono(mid);
                        }

                        if s.swap_laptop_lr {
                            std::mem::swap(&mut out_l, &mut out_r);
                        }

                        rt.laptop_eq.process_stereo(&mut out_l, &mut out_r, eq_on);
                        out_l = rt.center_delay_l.process(out_l, lap_delay_s);
                        out_r = rt.center_delay_r.process(out_r, lap_delay_s);

                        if muted {
                            out_l = 0.0;
                            out_r = 0.0;
                        } else {
                            out_l = soft_limit(rt.lap_lim_l.process_with_ceil(out_l, 0.84), s.soft_limiter);
                            out_r = soft_limit(rt.lap_lim_r.process_with_ceil(out_r, 0.84), s.soft_limiter);
                            if out_l.abs() > 0.96 || out_r.abs() > 0.96 {
                                blk_clip = true;
                            }
                        }

                        tmp_ren[i * 2] = out_l;
                        tmp_ren[i * 2 + 1] = out_r;
                        blk_lap_l += (out_l * out_l) as f64;
                        blk_lap_r += (out_r * out_r) as f64;

                        rt.rear_filter.process_stereo(&mut rl, &mut rr);
                        rl = rt.rear_left_delay.process(rl * rear_gain, rear_delay_s);
                        rr = rt.rear_right_delay.process(rr * rear_right_gain, rear_right_delay_s);
                        if master_m || s.mute_rear || !s.enable_rear {
                            rl = 0.0;
                        } else {
                            rl = soft_limit(rt.rear_lim_l.process_with_ceil(rl, 0.86), s.soft_limiter) * 0.96;
                            if rl.abs() > 0.985 { blk_r_clip = true; }
                        }
                        if master_m || s.mute_rear_right || !s.enable_rear {
                            rr = 0.0;
                        } else {
                            rr = soft_limit(rt.rear_lim_r.process_with_ceil(rr, 0.86), s.soft_limiter) * 0.96;
                            if rr.abs() > 0.985 { blk_r_clip = true; }
                        }
                        if single_rear_blend {
                            let mono = 0.707 * (rl + rr);
                            if rr_ready_now {
                                tmp_rear[i * 2] = mono;
                                tmp_rear[i * 2 + 1] = mono;
                                tmp_rear_r[i * 2] = 0.0;
                                tmp_rear_r[i * 2 + 1] = 0.0;
                            } else {
                                tmp_rear[i * 2] = 0.0;
                                tmp_rear[i * 2 + 1] = 0.0;
                                tmp_rear_r[i * 2] = mono;
                                tmp_rear_r[i * 2 + 1] = mono;
                            }
                        } else if rrr_ready_now {
                            tmp_rear[i * 2] = rl;
                            tmp_rear[i * 2 + 1] = rl;
                            tmp_rear_r[i * 2] = rr;
                            tmp_rear_r[i * 2 + 1] = rr;
                        } else {
                            tmp_rear[i * 2] = rl;
                            tmp_rear[i * 2 + 1] = rr;
                            tmp_rear_r[i * 2] = 0.0;
                            tmp_rear_r[i * 2 + 1] = 0.0;
                        }
                        blk_rear_l += (rl * rl) as f64;
                        blk_rear_r += (rr * rr) as f64;

                        let sub_gate = if cap_is_discrete_mc {
                            1.0
                        } else {
                            let sub_abs = raw_sub.abs();
                            sub_env = if sub_abs > sub_env {
                                sub_env + (sub_abs - sub_env) * 0.08
                            } else {
                                sub_env * 0.9992
                            };
                            if sub_env > 0.042 {
                                1.0
                            } else if sub_env > 0.022 {
                                (sub_env - 0.022) / 0.020
                            } else {
                                0.0
                            }
                        };
                        let sub = rt.woofer_delay.process(raw_sub * sub_gate * woofer_gain, woofer_delay_s);
                        let sub_l = if master_m || s.mute_woofer || !s.enable_woofer {
                            0.0
                        } else {
                            let sl = soft_limit(rt.woofer_lim.process(sub), s.soft_limiter) * 0.95;
                            if sl.abs() > 0.985 { blk_w_clip = true; }
                            sl
                        };
                        tmp_woofer[i * 2] = sub_l;
                        tmp_woofer[i * 2 + 1] = sub_l;
                        blk_w += (sub_l * sub_l) as f64;

                        for slot in &mut extra_slots {
                            let active = role_is_enabled_unmuted(&s, slot.target.role, master_m);
                            let (mut sl_o, mut sr_o) = if !active {
                                (0.0, 0.0)
                            } else {
                                match slot.target.role {
                                    SpeakerRole::MirrorAll => (in_l * mirror_gain, in_r * mirror_gain),
                                    SpeakerRole::RearLeft => (rl, rl),
                                    SpeakerRole::RearRight => (rr, rr),
                                    SpeakerRole::Subwoofer => (sub_l, sub_l),
                                    SpeakerRole::FrontLeft => (in_l * mirror_gain, in_l * mirror_gain),
                                    SpeakerRole::FrontRight => (in_r * mirror_gain, in_r * mirror_gain),
                                    SpeakerRole::FrontLR => (in_l * mirror_gain, in_r * mirror_gain),
                                    SpeakerRole::Center => (out_l, out_r),
                                }
                            };
                            let extra_ds = match slot.target.role {
                                SpeakerRole::RearLeft => rear_delay_s,
                                SpeakerRole::RearRight => rear_right_delay_s,
                                SpeakerRole::Subwoofer => woofer_delay_s,
                                SpeakerRole::Center => lap_delay_s,
                                _ => 0.0,
                            };
                            sl_o = slot.delay_l.process(sl_o, extra_ds);
                            sr_o = slot.delay_r.process(sr_o, extra_ds);
                            if !active {
                                sl_o = 0.0;
                                sr_o = 0.0;
                            } else {
                                sl_o = soft_limit(slot.lim_l.process(sl_o), s.soft_limiter);
                                sr_o = soft_limit(slot.lim_r.process(sr_o), s.soft_limiter);
                                if sl_o.abs() > 0.985 || sr_o.abs() > 0.985 {
                                    slot.clipping = true;
                                }
                            }
                            slot.out_buf[i * 2] = sl_o;
                            slot.out_buf[i * 2 + 1] = sr_o;
                            slot.rms_sq += (sl_o * sl_o + sr_o * sr_o) as f64 * 0.5;
                        }
                    }

                    unsafe {
                        if let Ok(out_ptr) = lap_render.GetBuffer(avail_frames as u32) {
                            if !out_ptr.is_null() {
                                ptr::copy_nonoverlapping(tmp_ren.as_ptr(), out_ptr as *mut f32, avail_frames * 2);
                                let _ = lap_render.ReleaseBuffer(avail_frames as u32, 0);
                            }
                        }
                    }

                    rt.bt_rear_out.push_and_drain(&tmp_rear, avail_frames);
                    rt.bt_rear_right_out.push_and_drain(&tmp_rear_r, avail_frames);
                    rt.bt_woofer_out.push_and_drain(&tmp_woofer, avail_frames);
                    if rt.bt_rear_out.take_stream_lost() {
                        rt.rear_left_delay.clear();
                        if !ep.rear_id.is_empty() { offline_bt_ids.push(ep.rear_id.clone()); }
                    }
                    if rt.bt_rear_right_out.take_stream_lost() {
                        rt.rear_right_delay.clear();
                        if !ep.rear_right_id.is_empty() { offline_bt_ids.push(ep.rear_right_id.clone()); }
                    }
                    if rt.bt_woofer_out.take_stream_lost() {
                        rt.woofer_delay.clear();
                        if !ep.woofer_id.is_empty() { offline_bt_ids.push(ep.woofer_id.clone()); }
                    }
                    for slot in &mut extra_slots {
                        slot.output.push_and_drain(&slot.out_buf, avail_frames);
                        if slot.output.take_stream_lost() {
                            slot.delay_l.clear();
                            slot.delay_r.clear();
                            if slot.target.is_bluetooth && !slot.target.device_id.is_empty() {
                                offline_bt_ids.push(slot.target.device_id.clone());
                            }
                        }
                    }

                    self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
                    self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
                    self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

                    let inv = 1.0 / (avail_frames as f64);
                    for slot in &mut extra_slots {
                        slot.rms_smooth = smooth_meter(slot.rms_smooth, (slot.rms_sq * inv).sqrt());
                    }
                    rms_in_l = smooth_meter(rms_in_l, (blk_in_l * inv).sqrt());
                    rms_in_r = smooth_meter(rms_in_r, (blk_in_r * inv).sqrt());
                    rms_in_c = smooth_meter(rms_in_c, (blk_in_c * inv).sqrt());
                    rms_in_s = smooth_meter(rms_in_s, (blk_in_s * inv).sqrt());
                    rms_lap_l = smooth_meter(rms_lap_l, (blk_lap_l * inv).sqrt());
                    rms_lap_r = smooth_meter(rms_lap_r, (blk_lap_r * inv).sqrt());
                    rms_rear_l = smooth_meter(rms_rear_l, (blk_rear_l * inv).sqrt());
                    rms_rear_r = smooth_meter(rms_rear_r, (blk_rear_r * inv).sqrt());
                    rms_woofer = smooth_meter(rms_woofer, (blk_w * inv).sqrt());
                    lap_clip = blk_clip;
                    rear_clip = blk_r_clip;
                    woofer_clip = blk_w_clip;
                } else {
                    // Service BT buffers cleanly during pauses/silence so A2DP streams never starve
                    rt.bt_rear_out.push_and_drain(&[], 0);
                    rt.bt_rear_right_out.push_and_drain(&[], 0);
                    rt.bt_woofer_out.push_and_drain(&[], 0);
                    if rt.bt_rear_out.take_stream_lost() {
                        rt.rear_left_delay.clear();
                        if !ep.rear_id.is_empty() { offline_bt_ids.push(ep.rear_id.clone()); }
                    }
                    if rt.bt_rear_right_out.take_stream_lost() {
                        rt.rear_right_delay.clear();
                        if !ep.rear_right_id.is_empty() { offline_bt_ids.push(ep.rear_right_id.clone()); }
                    }
                    if rt.bt_woofer_out.take_stream_lost() {
                        rt.woofer_delay.clear();
                        if !ep.woofer_id.is_empty() { offline_bt_ids.push(ep.woofer_id.clone()); }
                    }
                    for slot in &mut extra_slots {
                        slot.output.push_and_drain(&[], 0);
                        if slot.output.take_stream_lost() {
                            slot.delay_l.clear();
                            slot.delay_r.clear();
                            if slot.target.is_bluetooth && !slot.target.device_id.is_empty() {
                                offline_bt_ids.push(slot.target.device_id.clone());
                            }
                        }
                    }
                    self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
                    self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
                    self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

                    rms_in_l = smooth_meter(rms_in_l, 0.0);
                    rms_in_r = smooth_meter(rms_in_r, 0.0);
                    rms_in_c = smooth_meter(rms_in_c, 0.0);
                    rms_in_s = smooth_meter(rms_in_s, 0.0);
                    rms_lap_l = smooth_meter(rms_lap_l, 0.0);
                    rms_lap_r = smooth_meter(rms_lap_r, 0.0);
                    rms_rear_l = smooth_meter(rms_rear_l, 0.0);
                    rms_rear_r = smooth_meter(rms_rear_r, 0.0);
                    rms_woofer = smooth_meter(rms_woofer, 0.0);
                    lap_clip = false;
                    rear_clip = false;
                    woofer_clip = false;
                }

                telemetry_tick += 1;
                if telemetry_tick >= 6 {
                    telemetry_tick = 0;
                    let has_sig = last_audio_time.elapsed() < Duration::from_millis(450);
                    let algo_lat = match s.center_algorithm.as_str() {
                        "stft_center" => 10.7,
                        "gate_center" => 0.4,
                        _ => 0.0,
                    };
                    let buf_ms = ((rt.ring_fill + pad_frames as usize) as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                    rt.center_extractor.copy_spectrum16(&mut spec_copy);

                    let rr_ready = rt.bt_rear_out.is_ready();
                    let rrr_ready = rt.bt_rear_right_out.is_ready();
                    let wf_ready = rt.bt_woofer_out.is_ready();
                    let conn_count = if !ep.lap_id.is_empty() { 1 } else { 0 }
                        + if !ep.ext_id.is_empty() { 1 } else { 0 }
                        + if rr_ready { 1 } else { 0 }
                        + if rrr_ready { 1 } else { 0 }
                        + if wf_ready { 1 } else { 0 }
                        + extra_slots.iter().filter(|sl| sl.output.is_ready()).count();
                    let gain_tag = if auto_loop_gain > 1.35 {
                        format!(" · +{} dB Auto-Gain", (20.0 * (auto_loop_gain as f64).log10()).round())
                    } else {
                        String::new()
                    };

                    let front_in = EndpointTimingInput {
                        active: !ep.ext_id.is_empty() && !master_m && !s.mute_external,
                        device_id: ep.ext_id.clone(),
                        is_bluetooth: false,
                        reported_stream_ms: 0.0,
                        queue_ms: 0.0,
                    };
                    let center_in = EndpointTimingInput {
                        active: !ep.lap_id.is_empty() && !master_m && !s.mute_laptop,
                        device_id: ep.lap_id.clone(),
                        is_bluetooth: lap_is_bt,
                        reported_stream_ms: lap_stream_lat_ms,
                        queue_ms: buf_ms + algo_lat,
                    };
                    let rear_in = EndpointTimingInput {
                        active: rr_ready && s.enable_rear && !master_m && !s.mute_rear,
                        device_id: ep.rear_id.clone(),
                        is_bluetooth: rt.bt_rear_out.is_bluetooth(),
                        reported_stream_ms: rt.bt_rear_out.reported_stream_ms(),
                        queue_ms: rt.bt_rear_out.target_queue_ms() + buf_ms,
                    };
                    let rr_in = EndpointTimingInput {
                        active: rrr_ready && s.enable_rear && !master_m && !s.mute_rear_right,
                        device_id: ep.rear_right_id.clone(),
                        is_bluetooth: rt.bt_rear_right_out.is_bluetooth(),
                        reported_stream_ms: rt.bt_rear_right_out.reported_stream_ms(),
                        queue_ms: rt.bt_rear_right_out.target_queue_ms() + buf_ms,
                    };
                    let w_in = EndpointTimingInput {
                        active: wf_ready && s.enable_woofer && !master_m && !s.mute_woofer,
                        device_id: ep.woofer_id.clone(),
                        is_bluetooth: rt.bt_woofer_out.is_bluetooth(),
                        reported_stream_ms: rt.bt_woofer_out.reported_stream_ms(),
                        queue_ms: rt.bt_woofer_out.target_queue_ms() + buf_ms,
                    };
                    let plan = compute_channel_alignment(&s, &front_in, &center_in, &rear_in, &rr_in, &w_in);
                    let bt_drift = if rear_in.active {
                        rt.bt_rear_out.drift_ppm()
                    } else if rr_in.active {
                        rt.bt_rear_right_out.drift_ppm()
                    } else if w_in.active {
                        rt.bt_woofer_out.drift_ppm()
                    } else {
                        rt.drift_ppm
                    };

                    let mute_warn = self.build_windows_mute_warning(&[
                        &ep.ext_id,
                        &ep.lap_id,
                        if rr_ready { &ep.rear_id } else { "" },
                        if rrr_ready { &ep.rear_right_id } else { "" },
                        if wf_ready { &ep.woofer_id } else { "" },
                    ]);
                    let warn = combine_warnings(&live_bt_warn, &mute_warn);
                    let ms = build_media_state(&self.media.lock().unwrap());
                    let mut g = self.shared.lock().unwrap();
                    let auto_sync_snap = g.auto_sync.clone();
                    let mut t = EngineTelemetry::default();
                    t.running = true;
                    t.mode = "live".to_string();
                    t.status = if has_sig {
                        format!("Running · {conn_count} Active{gain_tag}")
                    } else {
                        format!("Waiting · {conn_count} Connected")
                    };
                    t.sample_rate = TARGET_SAMPLE_RATE;
                    t.signal_detected = has_sig;
                    t.buffer_fill_ms = ((rt.ring_fill as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64) * 10.0).round() / 10.0;
                    t.estimated_latency_ms = ((buf_ms + algo_lat + effective_live_lap_ms) * 10.0).round() / 10.0;
                    t.drift_ppm = (bt_drift * 10.0).round() / 10.0;
                    t.any_bt_active = plan.any_bt_active;
                    t.bt_bypass_active = plan.bt_bypass_active;
                    t.min_floor_delay_ms = (plan.min_floor_delay_ms * 10.0).round() / 10.0;
                    t.active_align_delay_ms = (effective_live_lap_ms * 10.0).round() / 10.0;
                    t.calibrated_rear = plan.calibrated_rear;
                    t.sync_note = if plan.bt_bypass_active {
                        format!(
                            "Wired-only ultra-low latency (~{:.1} ms Center path)",
                            buf_ms + algo_lat
                        )
                    } else {
                        format!(
                            "BT Rear (~{:.0} ms wireless path) active · Live PC loopback keeps Front & Center instant; use 5.1/Media or Virtual Cable for full Front+Rear delay lock",
                            plan.min_floor_delay_ms
                        )
                    };
                    t.applied_delay_front_ms = 0.0;
                    t.applied_delay_center_ms = (effective_live_lap_ms * 10.0).round() / 10.0;
                    t.applied_delay_rear_ms = (s.rear_delay_ms.max(0.0) * 10.0).round() / 10.0;
                    t.applied_delay_rear_right_ms = (s.rear_right_delay_ms.max(0.0) * 10.0).round() / 10.0;
                    t.applied_delay_woofer_ms = (s.woofer_delay_ms.max(0.0) * 10.0).round() / 10.0;
                    t.path_latency_front_ms = 0.0;
                    t.path_latency_center_ms = ((buf_ms + algo_lat) * 10.0).round() / 10.0;
                    t.path_latency_rear_ms = (plan.path_rear_ms * 10.0).round() / 10.0;
                    t.path_latency_rear_right_ms = (plan.path_rear_right_ms * 10.0).round() / 10.0;
                    t.path_latency_woofer_ms = (plan.path_woofer_ms * 10.0).round() / 10.0;
                    t.auto_sync = auto_sync_snap;
                    t.capture_device_name = ep.cap_name.clone();
                    t.external_device_name = ep.ext_name.clone();
                    t.center_device_name = ep.lap_name.clone();
                    t.rear_device_name = if rr_ready { ep.rear_name.clone() } else { "Not connected".to_string() };
                    t.rear_right_device_name = if rrr_ready { ep.rear_right_name.clone() } else { "Not connected".to_string() };
                    t.woofer_device_name = if wf_ready { ep.woofer_name.clone() } else { "Not connected".to_string() };
                    t.warning = warn;
                    t.active_capture_id = ep.cap_id.clone();
                    t.active_external_id = ep.ext_id.clone();
                    t.active_center_id = ep.lap_id.clone();
                    t.active_rear_id = if rr_ready { ep.rear_id.clone() } else { String::new() };
                    t.active_rear_right_id = if rrr_ready { ep.rear_right_id.clone() } else { String::new() };
                    t.active_woofer_id = if wf_ready { ep.woofer_id.clone() } else { String::new() };
                    t.in_left = rms_in_l;
                    t.in_right = rms_in_r;
                    t.in_center = rms_in_c;
                    t.in_side = rms_in_s;
                    t.ext_left = if s.mute_external || master_m { 0.0 } else { rms_in_l };
                    t.ext_right = if s.mute_external || master_m { 0.0 } else { rms_in_r };
                    t.lap_left = rms_lap_l;
                    t.lap_right = rms_lap_r;
                    t.rear_left = if rr_ready { rms_rear_l } else { 0.0 };
                    t.rear_right = if rrr_ready || rr_ready { rms_rear_r } else { 0.0 };
                    t.woofer_level = if wf_ready { rms_woofer } else { 0.0 };
                    t.lap_clipping = lap_clip;
                    t.rear_clipping = rear_clip;
                    t.woofer_clipping = woofer_clip;
                    t.center_activity = rt.center_extractor.last_center_activity() as f64;
                    t.pan_position = rt.center_extractor.last_pan() as f64;
                    t.source_levels = vec![rms_in_l, rms_in_r, rms_in_c, 0.0, rms_in_s * 0.6, rms_in_s * 0.6];
                    t.center_spectrum = spec_copy.to_vec();
                    t.media = ms;
                    t.tester = TesterState {
                        active: false,
                        channel: g.tester_channel.clone(),
                        pan: g.tester_pan as f64,
                        volume: g.tester_volume as f64,
                        playing: g.tester_playing,
                    };
                    let mut spk_rows = Vec::new();
                    if !ep.ext_id.is_empty() {
                        spk_rows.push(ActiveSpeakerStatus {
                            device_id: ep.ext_id.clone(),
                            device_name: ep.ext_name.clone(),
                            role: SpeakerRole::FrontLR,
                            is_bluetooth: false,
                            path_latency_ms: 0.0,
                            applied_delay_ms: 0.0,
                            drift_ppm: 0.0,
                            level: rms_in_l.max(rms_in_r),
                            clipping: false,
                        });
                    }
                    if !ep.lap_id.is_empty() {
                        spk_rows.push(ActiveSpeakerStatus {
                            device_id: ep.lap_id.clone(),
                            device_name: ep.lap_name.clone(),
                            role: SpeakerRole::Center,
                            is_bluetooth: lap_is_bt,
                            path_latency_ms: t.path_latency_center_ms,
                            applied_delay_ms: t.applied_delay_center_ms,
                            drift_ppm: 0.0,
                            level: rms_lap_l.max(rms_lap_r),
                            clipping: lap_clip,
                        });
                    }
                    if rr_ready {
                        spk_rows.push(ActiveSpeakerStatus {
                            device_id: ep.rear_id.clone(),
                            device_name: ep.rear_name.clone(),
                            role: SpeakerRole::RearLeft,
                            is_bluetooth: rt.bt_rear_out.is_bluetooth(),
                            path_latency_ms: t.path_latency_rear_ms,
                            applied_delay_ms: t.applied_delay_rear_ms,
                            drift_ppm: (rt.bt_rear_out.drift_ppm() * 10.0).round() / 10.0,
                            level: rms_rear_l,
                            clipping: rear_clip,
                        });
                    }
                    if rrr_ready {
                        spk_rows.push(ActiveSpeakerStatus {
                            device_id: ep.rear_right_id.clone(),
                            device_name: ep.rear_right_name.clone(),
                            role: SpeakerRole::RearRight,
                            is_bluetooth: rt.bt_rear_right_out.is_bluetooth(),
                            path_latency_ms: t.path_latency_rear_right_ms,
                            applied_delay_ms: t.applied_delay_rear_right_ms,
                            drift_ppm: (rt.bt_rear_right_out.drift_ppm() * 10.0).round() / 10.0,
                            level: rms_rear_r,
                            clipping: rear_clip,
                        });
                    }
                    if wf_ready {
                        spk_rows.push(ActiveSpeakerStatus {
                            device_id: ep.woofer_id.clone(),
                            device_name: ep.woofer_name.clone(),
                            role: SpeakerRole::Subwoofer,
                            is_bluetooth: rt.bt_woofer_out.is_bluetooth(),
                            path_latency_ms: t.path_latency_woofer_ms,
                            applied_delay_ms: t.applied_delay_woofer_ms,
                            drift_ppm: (rt.bt_woofer_out.drift_ppm() * 10.0).round() / 10.0,
                            level: rms_woofer,
                            clipping: woofer_clip,
                        });
                    }
                    for slot in &extra_slots {
                        if slot.output.is_ready() {
                            spk_rows.push(ActiveSpeakerStatus {
                                device_id: slot.target.device_id.clone(),
                                device_name: slot.target.device_name.clone(),
                                role: slot.target.role,
                                is_bluetooth: slot.target.is_bluetooth,
                                path_latency_ms: ((slot.output.reported_stream_ms() + slot.output.target_queue_ms()) * 10.0).round() / 10.0,
                                applied_delay_ms: 0.0,
                                drift_ppm: (slot.output.drift_ppm() * 10.0).round() / 10.0,
                                level: slot.rms_smooth,
                                clipping: slot.clipping,
                            });
                        }
                    }
                    t.active_speakers = spk_rows;
                    g.telemetry = t;
                }

                if let Some(ref ev) = lap_event {
                    ev.wait((sleep_ms as u32).max(4).min(16));
                } else {
                    thread::sleep(Duration::from_millis(sleep_ms));
                }
            }
            Ok(())
        })();

        unsafe {
            let _ = cap_client.Stop();
            let _ = lap_client.Stop();
        }
        rt.bt_rear_out.close();
        rt.bt_rear_right_out.close();
        rt.bt_woofer_out.close();
        for slot in &mut extra_slots {
            slot.output.close();
        }
        self.bt_rear_ready.store(false, Ordering::Relaxed);
        self.bt_rear_right_ready.store(false, Ordering::Relaxed);
        self.bt_woofer_ready.store(false, Ordering::Relaxed);
        res
    }

    fn run_virtual_bridge_4ch(&self, ep: &ResolvedEndpoints, rt: &mut EngineDspRuntime) -> Result<(), String> {
        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let cap_dev = get_device_by_id(&en, &ep.cap_id).ok_or_else(|| format!("Virtual bridge capture unavailable: {}", ep.cap_name))?;
        let s_init = self.shared.lock().unwrap().settings.clone();
        let buf_hns = buffer_hns_for_mode(&s_init.latency_mode);

        let (cap_client, cap_ch, cap_float, cap_bits, capture) = unsafe {
            let cc = cap_dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| format!("Virtual cap activate: {e}"))?;
            let fmt = cc.GetMixFormat().map_err(|e| format!("Virtual GetMixFormat: {e}"))?;
            let wf = &*fmt;
            let ch = (wf.nChannels as usize).max(1);
            let flt = is_float_format(fmt);
            let bits = wf.wBitsPerSample;
            let hr = cc.Initialize(share_mode_shared(), 0, buf_hns, 0, fmt, None);
            CoTaskMemFree(Some(fmt as *const _));
            hr.map_err(|e| format!("Virtual cap Initialize: {e}"))?;
            let svc = capture_service(&cc).ok_or_else(|| "Virtual cap GetService failed".to_string())?;
            (cc, ch, flt, bits, svc)
        };

        let master_is_lap = ep.ext_id.is_empty();
        let master_id = if master_is_lap { &ep.lap_id } else { &ep.ext_id };
        let master_opt = open_low_latency_render_device(&en, master_id, &s_init.latency_mode, TARGET_SAMPLE_RATE, true);

        rt.clear_delays();
        rt.laptop_eq.reset();
        rt.woofer_crossover.reset();
        rt.rear_filter.reset();
        rt.center_extractor.reset();
        rt.lap_synced_out.close();
        if !master_is_lap && !ep.lap_id.is_empty() && !ep.lap_id.eq_ignore_ascii_case(&ep.ext_id) {
            rt.lap_synced_out.open(&en, &ep.lap_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
        }
        if !ep.rear_id.is_empty() && !ep.rear_id.eq_ignore_ascii_case(&ep.ext_id) && !ep.rear_id.eq_ignore_ascii_case(&ep.lap_id) {
            rt.bt_rear_out.open(&en, &ep.rear_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
        }
        if !ep.rear_right_id.is_empty()
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.ext_id)
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.lap_id)
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            rt.bt_rear_right_out.open(&en, &ep.rear_right_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
        }
        if !ep.woofer_id.is_empty()
            && !ep.woofer_id.eq_ignore_ascii_case(&ep.ext_id)
            && !ep.woofer_id.eq_ignore_ascii_case(&ep.lap_id)
        {
            rt.bt_woofer_out.open(&en, &ep.woofer_id, &s_init.latency_mode, TARGET_SAMPLE_RATE);
        }

        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

        const MCAP: usize = 16384;
        const MMASK: usize = MCAP - 1;
        let ch_store = cap_ch.clamp(2, 8);
        let mut m_ring = vec![0.0_f32; MCAP * ch_store];
        let (mut m_read, mut m_write, mut m_fill) = (0usize, 0usize, 0usize);

        unsafe {
            let _ = cap_client.Start();
            if let Some(ref m) = master_opt {
                let _ = m.client.Start();
            }
        }

        let mut tmp_cap = vec![0.0_f32; 16384];
        let mut ext_out = vec![0.0_f32; 4096];
        let mut lap_out = vec![0.0_f32; 4096];
        let mut rear_out = vec![0.0_f32; 4096];
        let mut rear_r_out = vec![0.0_f32; 4096];
        let mut woofer_out = vec![0.0_f32; 4096];
        let (mut rms_el, mut rms_er, mut rms_ll, mut rms_lr) = (0.0, 0.0, 0.0, 0.0);
        let mut rms_src = [0.0_f64; 6];
        let mut tick = 4;

        while !self.stop_requested.load(Ordering::Relaxed)
            && !self.devices_changed.load(Ordering::Relaxed)
            && !self.calibration_active.load(Ordering::Relaxed)
        {
            let (s, mode_cur) = {
                let g = self.shared.lock().unwrap();
                (g.settings.clone(), g.mode.clone())
            };
            if mode_cur != "live" {
                break;
            }
            let sleep_ms = sleep_ms_for_mode(&s.latency_mode);
            rt.laptop_eq.configure(TARGET_SAMPLE_RATE as f64, &s.laptop_eq);
            rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, s.woofer_crossover_hz);
            rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);

            unsafe {
                while let Ok(pkt) = capture.GetNextPacketSize() {
                    if pkt == 0 {
                        break;
                    }
                    let mut p: *mut u8 = ptr::null_mut();
                    let mut fr = 0u32;
                    let mut fl = 0u32;
                    if capture.GetBuffer(&mut p, &mut fr, &mut fl, None, None).is_err() {
                        break;
                    }
                    let rf = fr as usize;
                    if (fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && rf > 0 && !p.is_null() {
                        let need = rf * cap_ch;
                        if tmp_cap.len() < need {
                            tmp_cap.resize(need * 2, 0.0);
                        }
                        decode_input_buffer(p, rf, cap_ch, cap_float, cap_bits, &mut tmp_cap);
                        for i in 0..rf {
                            if m_fill >= MCAP - 2 {
                                m_read = (m_read + 1) & MMASK;
                                m_fill -= 1;
                            }
                            for c in 0..ch_store {
                                m_ring[m_write * ch_store + c] = if c < cap_ch { tmp_cap[i * cap_ch + c] } else { 0.0 };
                            }
                            m_write = (m_write + 1) & MMASK;
                            m_fill += 1;
                        }
                    }
                    let _ = capture.ReleaseBuffer(fr);
                }
            }

            let mut master_pad = 0u32;
            let mut frames = 0u32;
            let mut master_target_ms = 8.0_f64;
            let mut master_stream_ms = 0.0_f64;
            let mut master_is_bt = false;

            if let Some(ref m) = master_opt {
                master_stream_ms = m.reported_stream_latency_ms;
                master_is_bt = m.is_bluetooth;
                let max_pad = if m.buf_frames <= m.period_frames.saturating_mul(2) {
                    m.buf_frames
                } else {
                    max_render_pad_frames(&s.latency_mode).clamp(m.period_frames.max(64), m.buf_frames)
                };
                master_target_ms = (max_pad as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                unsafe {
                    master_pad = m.client.GetCurrentPadding().unwrap_or(0);
                }
                frames = max_pad.saturating_sub(master_pad).min(m.buf_frames.saturating_sub(master_pad));
            }
            let _ = master_pad;

            let master_m = self.master_mute.load(Ordering::Relaxed);
            let front_in = EndpointTimingInput {
                active: !master_is_lap && master_opt.is_some() && !master_m && !s.mute_external,
                device_id: ep.ext_id.clone(),
                is_bluetooth: !master_is_lap && master_is_bt,
                reported_stream_ms: if !master_is_lap { master_stream_ms } else { 0.0 },
                queue_ms: if !master_is_lap { master_target_ms } else { 0.0 },
            };
            let center_in = EndpointTimingInput {
                active: (master_is_lap && master_opt.is_some() || rt.lap_synced_out.is_ready()) && !master_m && !s.mute_laptop,
                device_id: ep.lap_id.clone(),
                is_bluetooth: if master_is_lap { master_is_bt } else { rt.lap_synced_out.is_bluetooth() },
                reported_stream_ms: if master_is_lap { master_stream_ms } else { rt.lap_synced_out.reported_stream_ms() },
                queue_ms: if master_is_lap { master_target_ms } else { rt.lap_synced_out.target_queue_ms() },
            };
            let rear_in = EndpointTimingInput {
                active: rt.bt_rear_out.is_ready() && s.enable_rear && !master_m && !s.mute_rear,
                device_id: ep.rear_id.clone(),
                is_bluetooth: rt.bt_rear_out.is_bluetooth(),
                reported_stream_ms: rt.bt_rear_out.reported_stream_ms(),
                queue_ms: rt.bt_rear_out.target_queue_ms(),
            };
            let rr_in = EndpointTimingInput {
                active: rt.bt_rear_right_out.is_ready() && s.enable_rear && !master_m && !s.mute_rear_right,
                device_id: ep.rear_right_id.clone(),
                is_bluetooth: rt.bt_rear_right_out.is_bluetooth(),
                reported_stream_ms: rt.bt_rear_right_out.reported_stream_ms(),
                queue_ms: rt.bt_rear_right_out.target_queue_ms(),
            };
            let w_in = EndpointTimingInput {
                active: rt.bt_woofer_out.is_ready() && s.enable_woofer && !master_m && !s.mute_woofer,
                device_id: ep.woofer_id.clone(),
                is_bluetooth: rt.bt_woofer_out.is_bluetooth(),
                reported_stream_ms: rt.bt_woofer_out.reported_stream_ms(),
                queue_ms: rt.bt_woofer_out.target_queue_ms(),
            };
            let align = compute_channel_alignment(&s, &front_in, &center_in, &rear_in, &rr_in, &w_in);

            if frames > 0 {
                let nf = frames as usize;
                if ext_out.len() < nf * 2 { ext_out.resize(nf * 4, 0.0); }
                if lap_out.len() < nf * 2 { lap_out.resize(nf * 4, 0.0); }
                if rear_out.len() < nf * 2 { rear_out.resize(nf * 4, 0.0); }
                if rear_r_out.len() < nf * 2 { rear_r_out.resize(nf * 4, 0.0); }
                if woofer_out.len() < nf * 2 { woofer_out.resize(nf * 4, 0.0); }
                ext_out[..nf * 2].fill(0.0);
                lap_out[..nf * 2].fill(0.0);
                rear_out[..nf * 2].fill(0.0);
                rear_r_out[..nf * 2].fill(0.0);
                woofer_out[..nf * 2].fill(0.0);

                let ext_g = db_to_linear(s.external_gain_db);
                let lap_g = db_to_linear(s.center_gain_db);
                let rear_g = db_to_linear(s.rear_gain_db);
                let rear_r_g = db_to_linear(s.rear_right_gain_db);
                let woof_g = db_to_linear(s.woofer_gain_db);
                let phase = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };

                let ext_ds = (align.applied_front_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let lap_ds = (align.applied_center_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let rear_ds = (align.applied_rear_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let rr_ds = (align.applied_rear_right_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let woof_ds = (align.applied_woofer_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let eq_on = s.laptop_eq.enabled;
                let (mut b_el, mut b_er, mut b_ll, mut b_lr) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                let mut b_src = [0.0_f64; 6];

                for i in 0..nf {
                    let (mut fl, mut fr, mut fc, mut lfe, mut sl, mut sr, mut bl, mut br) =
                        (0.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
                    if m_fill > 0 {
                        let off = m_read * ch_store;
                        if ch_store == 2 {
                            let l2 = m_ring[off];
                            let r2 = m_ring[off + 1];
                            let ea = if s.center_algorithm == "stft_center" || s.center_algorithm == "off" {
                                "fast_center"
                            } else {
                                s.center_algorithm.as_str()
                            };
                            if ea == "mirror" {
                                fl = l2;
                                fr = r2;
                                fc = 0.5 * (l2 + r2);
                            } else {
                                let c2 = rt.center_extractor.process_sample(l2, r2, ea, s.center_focus as f32);
                                fl = l2 - c2 * (1.0 - s.center_bleed_ext as f32);
                                fr = r2 - c2 * (1.0 - s.center_bleed_ext as f32);
                                fc = c2;
                            }
                        } else {
                            let mc = unpack_canonical_frame(&m_ring[off..off + ch_store], ch_store);
                            fl = mc[0]; fr = mc[1]; fc = mc[2]; lfe = mc[3];
                            sl = mc[4]; sr = mc[5]; bl = mc[6]; br = mc[7];
                        }
                        m_read = (m_read + 1) & MMASK;
                        m_fill -= 1;
                    }
                    b_src[0] += (fl * fl) as f64; b_src[1] += (fr * fr) as f64; b_src[2] += (fc * fc) as f64;
                    b_src[3] += (lfe * lfe) as f64; b_src[4] += (sl * sl) as f64; b_src[5] += (sr * sr) as f64;

                    let side = 0.5 * (fl - fr);
                    let mut el = mix_channel(&s.matrix.ext_left, fl, fr, fc, lfe, sl, sr, bl, br, side) * ext_g;
                    let mut er = mix_channel(&s.matrix.ext_right, fl, fr, fc, lfe, sl, sr, bl, br, side) * ext_g;
                    let mut ll = mix_channel(&s.matrix.lap_left, fl, fr, fc, lfe, sl, sr, bl, br, side) * lap_g * phase;
                    let mut lr = mix_channel(&s.matrix.lap_right, fl, fr, fc, lfe, sl, sr, bl, br, side) * lap_g * phase;
                    if s.swap_external_lr { std::mem::swap(&mut el, &mut er); }
                    if s.swap_laptop_lr { std::mem::swap(&mut ll, &mut lr); }
                    rt.laptop_eq.process_stereo(&mut ll, &mut lr, eq_on);
                    el = rt.front_left_delay.process(el, ext_ds);
                    er = rt.front_right_delay.process(er, ext_ds);
                    ll = rt.center_delay_l.process(ll, lap_ds);
                    lr = rt.center_delay_r.process(lr, lap_ds);
                    if master_m || s.mute_external {
                        el = 0.0; er = 0.0;
                    } else {
                        el = soft_limit(rt.ext_lim_l.process(el), s.soft_limiter);
                        er = soft_limit(rt.ext_lim_r.process(er), s.soft_limiter);
                    }
                    if master_m || s.mute_laptop {
                        ll = 0.0; lr = 0.0;
                    } else {
                        ll = soft_limit(rt.lap_lim_l.process(ll), s.soft_limiter);
                        lr = soft_limit(rt.lap_lim_r.process(lr), s.soft_limiter);
                    }
                    ext_out[i * 2] = el; ext_out[i * 2 + 1] = er;
                    lap_out[i * 2] = ll; lap_out[i * 2 + 1] = lr;
                    b_el += (el * el) as f64; b_er += (er * er) as f64;
                    b_ll += (ll * ll) as f64; b_lr += (lr * lr) as f64;

                    let mut rl = mix_channel(&s.matrix.rear_left, fl, fr, fc, lfe, sl, sr, bl, br, side);
                    let mut rr = mix_channel(&s.matrix.rear_right, fl, fr, fc, lfe, sl, sr, bl, br, side);
                    rt.rear_filter.process_stereo(&mut rl, &mut rr);
                    rl = rt.rear_left_delay.process(rl * rear_g, rear_ds);
                    rr = rt.rear_right_delay.process(rr * rear_r_g, rr_ds);
                    rl = if master_m || s.mute_rear || !s.enable_rear { 0.0 } else { soft_limit(rt.rear_lim_l.process(rl), s.soft_limiter) * 0.94 };
                    rr = if master_m || s.mute_rear_right || !s.enable_rear { 0.0 } else { soft_limit(rt.rear_lim_r.process(rr), s.soft_limiter) * 0.94 };
                    if rt.bt_rear_right_out.is_ready() {
                        rear_out[i * 2] = rl; rear_out[i * 2 + 1] = rl;
                        rear_r_out[i * 2] = rr; rear_r_out[i * 2 + 1] = rr;
                    } else {
                        rear_out[i * 2] = rl; rear_out[i * 2 + 1] = rr;
                    }

                    let w_raw = mix_channel(&s.matrix.woofer, fl, fr, fc, lfe, sl, sr, bl, br, side);
                    let wf = rt.woofer_delay.process(rt.woofer_crossover.process_mono(w_raw) * woof_g, woof_ds);
                    let wl = if master_m || s.mute_woofer || !s.enable_woofer { 0.0 } else { soft_limit(rt.woofer_lim.process(wf), s.soft_limiter) * 0.95 };
                    woofer_out[i * 2] = wl; woofer_out[i * 2 + 1] = wl;
                }

                if let Some(ref m) = master_opt {
                    let src_slice = if master_is_lap { &lap_out } else { &ext_out };
                    unsafe {
                        if let Ok(p) = m.render.GetBuffer(frames) {
                            if !p.is_null() {
                                ptr::copy_nonoverlapping(src_slice.as_ptr(), p as *mut f32, nf * 2);
                                let _ = m.render.ReleaseBuffer(frames, 0);
                            }
                        }
                    }
                }
                if !master_is_lap && rt.lap_synced_out.is_ready() {
                    rt.lap_synced_out.push_and_drain(&lap_out, nf);
                }
                rt.bt_rear_out.push_and_drain(&rear_out, nf);
                rt.bt_rear_right_out.push_and_drain(&rear_r_out, nf);
                rt.bt_woofer_out.push_and_drain(&woofer_out, nf);

                let inv = 1.0 / (nf as f64);
                rms_el = smooth_meter(rms_el, (b_el * inv).sqrt());
                rms_er = smooth_meter(rms_er, (b_er * inv).sqrt());
                rms_ll = smooth_meter(rms_ll, (b_ll * inv).sqrt());
                rms_lr = smooth_meter(rms_lr, (b_lr * inv).sqrt());
                for k in 0..6 {
                    rms_src[k] = smooth_meter(rms_src[k], (b_src[k] * inv).sqrt());
                }
            }

            tick += 1;
            if tick >= 5 {
                tick = 0;
                let ms = build_media_state(&self.media.lock().unwrap());
                let mut g = self.shared.lock().unwrap();
                let auto_sync_snap = g.auto_sync.clone();
                let mut t = EngineTelemetry::default();
                t.running = true;
                t.mode = "live".to_string();
                t.status = "4-Ch Sync Bridge · Zero Echo".to_string();
                t.sample_rate = TARGET_SAMPLE_RATE;
                t.signal_detected = (rms_el + rms_er + rms_ll + rms_lr) > 0.002;
                t.buffer_fill_ms = ((m_fill as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64) * 10.0).round() / 10.0;
                t.estimated_latency_ms = (((align.path_front_ms + align.applied_front_ms).max(align.min_floor_delay_ms)) * 10.0).round() / 10.0;
                t.any_bt_active = align.any_bt_active;
                t.bt_bypass_active = align.bt_bypass_active;
                t.min_floor_delay_ms = (align.min_floor_delay_ms * 10.0).round() / 10.0;
                t.active_align_delay_ms = (align.active_align_delay_ms * 10.0).round() / 10.0;
                t.calibrated_rear = align.calibrated_rear;
                t.sync_note = format_sync_note(&align, align.path_front_ms.max(align.path_center_ms));
                t.applied_delay_front_ms = (align.applied_front_ms * 10.0).round() / 10.0;
                t.applied_delay_center_ms = (align.applied_center_ms * 10.0).round() / 10.0;
                t.applied_delay_rear_ms = (align.applied_rear_ms * 10.0).round() / 10.0;
                t.applied_delay_rear_right_ms = (align.applied_rear_right_ms * 10.0).round() / 10.0;
                t.applied_delay_woofer_ms = (align.applied_woofer_ms * 10.0).round() / 10.0;
                t.path_latency_front_ms = (align.path_front_ms * 10.0).round() / 10.0;
                t.path_latency_center_ms = (align.path_center_ms * 10.0).round() / 10.0;
                t.path_latency_rear_ms = (align.path_rear_ms * 10.0).round() / 10.0;
                t.path_latency_rear_right_ms = (align.path_rear_right_ms * 10.0).round() / 10.0;
                t.path_latency_woofer_ms = (align.path_woofer_ms * 10.0).round() / 10.0;
                t.auto_sync = auto_sync_snap;
                t.capture_device_name = ep.cap_name.clone();
                t.external_device_name = ep.ext_name.clone();
                t.center_device_name = ep.lap_name.clone();
                t.rear_device_name = if rt.bt_rear_out.is_ready() { ep.rear_name.clone() } else { "Not connected".to_string() };
                t.rear_right_device_name = if rt.bt_rear_right_out.is_ready() { ep.rear_right_name.clone() } else { "Not connected".to_string() };
                t.woofer_device_name = if rt.bt_woofer_out.is_ready() { ep.woofer_name.clone() } else { "Not connected".to_string() };
                t.active_capture_id = ep.cap_id.clone();
                t.active_external_id = ep.ext_id.clone();
                t.active_center_id = ep.lap_id.clone();
                t.active_rear_id = if rt.bt_rear_out.is_ready() { ep.rear_id.clone() } else { String::new() };
                t.active_rear_right_id = if rt.bt_rear_right_out.is_ready() { ep.rear_right_id.clone() } else { String::new() };
                t.active_woofer_id = if rt.bt_woofer_out.is_ready() { ep.woofer_id.clone() } else { String::new() };
                t.in_left = rms_src[0]; t.in_right = rms_src[1]; t.in_center = rms_src[2];
                t.in_side = rms_src[4].max(rms_src[5]);
                t.ext_left = rms_el; t.ext_right = rms_er; t.lap_left = rms_ll; t.lap_right = rms_lr;
                t.source_levels = rms_src.to_vec();
                t.media = ms;
                t.tester = TesterState {
                    active: false,
                    channel: g.tester_channel.clone(),
                    pan: g.tester_pan as f64,
                    volume: g.tester_volume as f64,
                    playing: g.tester_playing,
                };
                g.telemetry = t;
            }
            if let Some(ref m) = master_opt {
                if let Some(ref ev) = m.event {
                    ev.wait((sleep_ms as u32).max(4).min(16));
                    continue;
                }
            }
            thread::sleep(Duration::from_millis(sleep_ms));
        }

        unsafe {
            let _ = cap_client.Stop();
            if let Some(ref m) = master_opt { let _ = m.client.Stop(); }
        }
        rt.lap_synced_out.close();
        rt.bt_rear_out.close();
        rt.bt_rear_right_out.close();
        rt.bt_woofer_out.close();
        Ok(())
    }

    fn run_dual_split(
        &self,
        mode: &str,
        initial_ep: &ResolvedEndpoints,
        targets: &[ResolvedSpeakerTarget],
        rt: &mut EngineDspRuntime,
    ) -> Result<(), String> {
        let ep = initial_ep.clone();
        if targets.is_empty() && ep.ext_id.is_empty() && ep.lap_id.is_empty() {
            return Err("No active render audio devices found.".to_string());
        }

        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let s_init = self.shared.lock().unwrap().settings.clone();

        // Choose Master Clock endpoint: prefer wired low-latency endpoint, fallback to index 0
        let mut master_idx = targets.iter().position(|t| !t.is_bluetooth).unwrap_or(0);
        let mut master_opt = None;
        if let Some(t) = targets.get(master_idx) {
            master_opt = open_low_latency_render_device(
                &en,
                &t.device_id,
                &s_init.latency_mode,
                TARGET_SAMPLE_RATE,
                true,
            );
        }
        if master_opt.is_none() {
            for (idx, t) in targets.iter().enumerate() {
                if let Some(m) = open_low_latency_render_device(
                    &en,
                    &t.device_id,
                    &s_init.latency_mode,
                    TARGET_SAMPLE_RATE,
                    true,
                ) {
                    master_idx = idx;
                    master_opt = Some(m);
                    break;
                }
            }
        }
        let master = master_opt.ok_or_else(|| "Could not initialize primary output speakers.".to_string())?;

        unsafe {
            if master.event.is_some() && master.period_frames > 0 {
                let prefill = master.period_frames.min(master.buf_frames);
                if let Ok(p) = master.render.GetBuffer(prefill) {
                    if !p.is_null() {
                        ptr::write_bytes(p, 0, (prefill as usize) * 8);
                        let _ = master.render.ReleaseBuffer(prefill, 0);
                    }
                }
            }
        }

        let mut slots: Vec<ManagedSlot> = Vec::with_capacity(targets.len());
        let mut split_bt_open_cnt = if master.is_bluetooth { 1usize } else { 0usize };
        let mut split_bt_warn = String::new();
        for (idx, t) in targets.iter().enumerate() {
            if idx == master_idx {
                slots.push(ManagedSlot::new_master(
                    t.clone(),
                    master.reported_stream_latency_ms,
                ));
            } else {
                match ManagedSlot::open_secondary_res(&en, t.clone(), &s_init.latency_mode) {
                    Ok(sec) => {
                        if t.is_bluetooth {
                            split_bt_open_cnt += 1;
                        }
                        slots.push(sec);
                    }
                    Err(err) => {
                        if t.is_bluetooth {
                            if split_bt_open_cnt >= 1 {
                                split_bt_warn = format!(
                                    "Your Windows Bluetooth adapter allows 1 active audio stream at a time — \"{}\" could not start alongside an active Bluetooth speaker ({}). Try a second USB Bluetooth adapter or use wired + Bluetooth together.",
                                    t.device_name, err
                                );
                            } else if split_bt_warn.is_empty() {
                                split_bt_warn = format!(
                                    "Could not open Bluetooth audio stream for \"{}\": {}. Check Sound Settings or A2DP profile.",
                                    t.device_name, err
                                );
                            }
                        }
                    }
                }
            }
        }

        let update_bt_ready_flags = |slots: &[ManagedSlot]| {
            let mut rl = false;
            let mut rr = false;
            let mut wf = false;
            for sl in slots {
                let ok = sl.is_ready();
                if ok {
                    match sl.target.role {
                        SpeakerRole::RearLeft => rl = true,
                        SpeakerRole::RearRight => rr = true,
                        SpeakerRole::Subwoofer => wf = true,
                        _ => {}
                    }
                }
            }
            self.bt_rear_ready.store(rl, Ordering::Relaxed);
            self.bt_rear_right_ready.store(rr, Ordering::Relaxed);
            self.bt_woofer_ready.store(wf, Ordering::Relaxed);
        };
        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);
        update_bt_ready_flags(&slots);

        let mut split_offline_bt_ids: Vec<String> = targets
            .iter()
            .filter(|t| t.is_bluetooth && !t.device_id.is_empty())
            .filter(|t| !slots.iter().any(|sl| sl.is_ready() && sl.target.device_id.eq_ignore_ascii_case(&t.device_id)))
            .map(|t| t.device_id.clone())
            .collect();
        let mut split_bt_wake_check = Instant::now();
        let mut master_live_stream_ms = master.reported_stream_latency_ms;
        let mut master_lat_ticks = 0u32;

        rt.clear_dsp_states();
        rt.clear_delays();
        rt.test_fade.configure(TARGET_SAMPLE_RATE as f64, 5.0);
        rt.test_fade.snap(0.0);
        rt.media_fade.configure(TARGET_SAMPLE_RATE as f64, 5.0);
        rt.media_fade.snap(0.0);

        unsafe {
            let _ = master.client.Start();
        }

        let mut media_buf = vec![0.0_f32; 32768];
        let mut spec = [0.0_f64; 16];
        let mut rms_src = [0.0_f64; 6];
        let mut telemetry_tick = 4;
        let mut seen_tester_epoch = 0u64;
        let mut seen_media_epoch = self.media_epoch.load(Ordering::Relaxed);
        let mut last_test_ch = String::new();
        let mut last_test_pan = 0.0_f32;
        let mut last_test_vol = 0.55_f32;
        let mut last_solo_active = false;

        let res: Result<(), String> = (|| {
            while !self.stop_requested.load(Ordering::Relaxed)
                && !self.devices_changed.load(Ordering::Relaxed)
                && !self.calibration_active.load(Ordering::Relaxed)
            {
                let (s, mode_cur, t_playing, t_channel, t_pan, t_vol, t_solo_id, t_epoch, m_epoch) = {
                    let g = self.shared.lock().unwrap();
                    (
                        g.settings.clone(),
                        g.mode.clone(),
                        g.tester_playing,
                        g.tester_channel.clone(),
                        g.tester_pan,
                        g.tester_volume,
                        g.solo_test_device_id.clone(),
                        self.tester_epoch.load(Ordering::Relaxed),
                        self.media_epoch.load(Ordering::Relaxed),
                    )
                };
                if mode_cur != mode {
                    break;
                }
                if t_epoch != seen_tester_epoch {
                    seen_tester_epoch = t_epoch;
                    rt.test_env_clock = 0.0;
                    rt.test_phase = 0.0;
                    rt.test_sub_phase = 0.0;
                    rt.clear_dsp_states();
                    for sl in &mut slots {
                        sl.delay_l.clear();
                        sl.delay_r.clear();
                        sl.lim_l.reset();
                        sl.lim_r.reset();
                    }
                    rt.test_fade.snap(0.0);
                }
                if m_epoch != seen_media_epoch {
                    seen_media_epoch = m_epoch;
                    rt.clear_dsp_states();
                    for sl in &mut slots {
                        sl.delay_l.clear();
                        sl.delay_r.clear();
                        sl.lim_l.reset();
                        sl.lim_r.reset();
                    }
                    rt.media_fade.snap(0.0);
                }
                if t_playing && t_channel != "none" {
                    last_test_ch = t_channel.clone();
                    last_test_pan = t_pan;
                    last_test_vol = t_vol;
                    last_solo_active = !t_solo_id.is_empty();
                    rt.test_fade.set_active(true);
                } else {
                    rt.test_fade.set_active(false);
                }

                if !split_offline_bt_ids.is_empty() && split_bt_wake_check.elapsed() >= Duration::from_millis(2500) {
                    split_bt_wake_check = Instant::now();
                    if split_offline_bt_ids.iter().any(|id| get_device_by_id(&en, id).is_some()) {
                        self.devices_changed.store(true, Ordering::Relaxed);
                        break;
                    }
                }

                let sleep_ms = sleep_ms_for_mode(&s.latency_mode);
                rt.laptop_eq.configure(TARGET_SAMPLE_RATE as f64, &s.laptop_eq);
                rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, s.woofer_crossover_hz);
                rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);
                rt.lfe_fold_lp.configure(TARGET_SAMPLE_RATE as f64);

                let master_pad = unsafe {
                    master
                        .client
                        .GetCurrentPadding()
                        .map_err(|_| "Primary speakers disconnected.".to_string())?
                };
                master_lat_ticks = master_lat_ticks.wrapping_add(1);
                if master_lat_ticks % 24 == 1 {
                    unsafe {
                        if let Ok(lat_hns) = master.client.GetStreamLatency() {
                            if lat_hns > 0 {
                                master_live_stream_ms = (lat_hns as f64) / 10_000.0;
                            }
                        }
                    }
                }
                let max_master_pad = if master.is_bluetooth {
                    bt_master_pad_frames(&s.latency_mode, master.period_frames, master.buf_frames, master.dev_sr)
                } else if master.buf_frames <= master.period_frames.saturating_mul(2) {
                    master.buf_frames
                } else {
                    max_render_pad_frames(&s.latency_mode)
                        .clamp(master.period_frames.max(64), master.buf_frames)
                };
                let mut frames = max_master_pad
                    .saturating_sub(master_pad)
                    .min(master.buf_frames.saturating_sub(master_pad));
                if frames > 2048 {
                    frames = 2048;
                }

                let master_m = self.master_mute.load(Ordering::Relaxed);
                let test_ramping_out = mode == "test" && !t_playing && !rt.test_fade.is_silent() && !last_test_ch.is_empty();
                let test_active_now = mode == "test" && (t_playing || test_ramping_out);
                let solo_active = ((!t_solo_id.is_empty() && t_playing) || (test_ramping_out && last_solo_active)) && test_active_now;
                let master_queue_ms = (max_master_pad as f64) * 1000.0 / (master.dev_sr.max(8000) as f64);

                let mut any_bt_active = false;
                let mut calibrated_rear = false;
                let mut floor_ms = 0.0_f64;

                let mut has_ext = false;
                let mut has_lap = false;
                let mut has_rear_l = false;
                let mut has_rear_r = false;
                let mut has_woofer = false;

                for slot in &mut slots {
                    slot.rms_sq = 0.0;
                    slot.clipping = false;
                    let ready = slot.is_ready();
                    if !ready {
                        slot.active = false;
                        slot.path_ms = 0.0;
                        slot.applied_ms = 0.0;
                        continue;
                    }
                    let role = slot.target.role;
                    let is_active = if solo_active {
                        slot.target.device_id.eq_ignore_ascii_case(&t_solo_id)
                    } else {
                        role_is_enabled_unmuted(&s, role, master_m)
                    };
                    slot.active = is_active;
                    if !slot.is_master {
                        slot.queue_ms = slot.output.target_queue_ms();
                        slot.stream_ms = slot.output.reported_stream_ms();
                    } else {
                        slot.queue_ms = master_queue_ms;
                        slot.stream_ms = master_live_stream_ms;
                    }

                    let ep_in = EndpointTimingInput {
                        active: is_active,
                        device_id: slot.target.device_id.clone(),
                        is_bluetooth: slot.target.is_bluetooth,
                        reported_stream_ms: slot.stream_ms,
                        queue_ms: slot.queue_ms,
                    };
                    let (extra, cal) = estimated_extra_hw_ms(&ep_in, &s.calibrated_device_offsets_ms);
                    slot.path_ms = if is_active {
                        (slot.queue_ms + slot.stream_ms + extra).max(0.0)
                    } else {
                        0.0
                    };

                    if is_active {
                        if slot.target.is_bluetooth {
                            any_bt_active = true;
                            if matches!(role, SpeakerRole::RearLeft | SpeakerRole::RearRight | SpeakerRole::Subwoofer) && cal {
                                calibrated_rear = true;
                            }
                        }
                        if slot.path_ms > floor_ms {
                            floor_ms = slot.path_ms;
                        }
                        match role {
                            SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight => has_ext = true,
                            SpeakerRole::Center => has_lap = true,
                            SpeakerRole::RearLeft => has_rear_l = true,
                            SpeakerRole::RearRight => has_rear_r = true,
                            SpeakerRole::Subwoofer => has_woofer = true,
                            SpeakerRole::MirrorAll => {
                                has_ext = true;
                            }
                        }
                    }
                }

                let mut active_align_delay_ms = 0.0_f64;
                for slot in &mut slots {
                    if !slot.active || solo_active {
                        slot.applied_ms = 0.0;
                    } else {
                        let auto_ms = if s.auto_sync_enabled {
                            (floor_ms - slot.path_ms).max(0.0)
                        } else {
                            0.0
                        };
                        let trim = role_manual_trim_ms(&s, slot.target.role);
                        slot.applied_ms = (auto_ms + trim).clamp(0.0, 450.0);
                        if slot.applied_ms > active_align_delay_ms {
                            active_align_delay_ms = slot.applied_ms;
                        }
                    }
                }

                let single_rear_blend = s.rear_mono_blend_single && (has_rear_l ^ has_rear_r);

                if frames > 0 {
                    let nf = frames as usize;
                    for slot in &mut slots {
                        if slot.out_buf.len() < nf * 2 {
                            slot.out_buf.resize(nf * 4, 0.0);
                        }
                        slot.out_buf[..nf * 2].fill(0.0);
                    }

                    let mut m_ch = 0usize;
                    let mut read_media = false;
                    let mut m_vol = 0.85_f32;
                    if mode == "media" {
                        let mut mh = self.media.lock().unwrap();
                        m_vol = mh.volume;
                        if mh.playing {
                            if let Some(ref mut dec) = mh.decoder {
                                m_ch = dec.channels.max(1) as usize;
                                let need = nf * m_ch;
                                if media_buf.len() < need {
                                    media_buf.resize(need * 2, 0.0);
                                }
                                media_buf[..need].fill(0.0);
                                let got = dec.read_frames(&mut media_buf, nf);
                                if got == 0 && dec.end_of_stream {
                                    mh.playing = false;
                                }
                                read_media = true;
                            }
                        }
                    }
                    rt.media_fade.set_active(read_media);

                    let ext_gain = db_to_linear(s.external_gain_db);
                    let eff_ch_name = if t_playing { t_channel.as_str() } else { last_test_ch.as_str() };
                    let eff_pan = if t_playing { t_pan } else { last_test_pan };
                    let eff_vol = if t_playing { t_vol } else { last_test_vol };
                    let is_strict_discrete_test = mode == "test" && test_active_now && !solo_active && eff_ch_name != "sync";

                    let mut b_src = [0.0_f64; 6];
                    let (mut pan_acc, mut c_act_acc) = (0.0_f32, 0.0_f32);

                    for i in 0..nf {
                        let (mut fl, mut fr, mut fc, mut lfe, mut sl, mut sr, mut bl, mut br) =
                            (0.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

                        if test_active_now {
                            let fg = rt.test_fade.next();
                            if solo_active {
                                let mut d_fl = 0.0;
                                let mut d_fr = 0.0;
                                let mut d_fc = 0.0;
                                let mut d_lfe = 0.0;
                                let mut d_sl = 0.0;
                                let mut d_sr = 0.0;
                                rt.generate_test_sample(
                                    eff_ch_name,
                                    eff_pan,
                                    eff_vol,
                                    &mut d_fl,
                                    &mut d_fr,
                                    &mut d_fc,
                                    &mut d_lfe,
                                    &mut d_sl,
                                    &mut d_sr,
                                );
                                let solo_sig = (d_fl + d_fr + d_fc + d_lfe + d_sl + d_sr) * fg;
                                fl = solo_sig;
                                fr = solo_sig;
                                fc = solo_sig;
                                lfe = solo_sig;
                                sl = solo_sig;
                                sr = solo_sig;
                            } else {
                                rt.generate_test_sample(eff_ch_name, eff_pan, eff_vol, &mut fl, &mut fr, &mut fc, &mut lfe, &mut sl, &mut sr);
                                fl *= fg; fr *= fg; fc *= fg; lfe *= fg; sl *= fg; sr *= fg;
                            }
                        } else if read_media && m_ch > 0 {
                            let mfg = rt.media_fade.next();
                            let off = i * m_ch;
                            if m_ch == 1 {
                                fc = media_buf[off] * m_vol * mfg;
                            } else if m_ch == 2 {
                                let l2 = media_buf[off] * m_vol * mfg;
                                let r2 = media_buf[off + 1] * m_vol * mfg;
                                let eff_algo = if s.center_algorithm.is_empty() {
                                    "fast_center"
                                } else {
                                    s.center_algorithm.as_str()
                                };
                                if eff_algo == "mirror" {
                                    fl = l2;
                                    fr = r2;
                                    fc = 0.5 * (l2 + r2);
                                } else if eff_algo == "off" {
                                    fl = l2;
                                    fr = r2;
                                    fc = 0.0;
                                } else {
                                    let c2 = rt.center_extractor.process_sample(l2, r2, eff_algo, s.center_focus as f32);
                                    let (mut dl, mut dr) = (l2, r2);
                                    if eff_algo == "stft_center" {
                                        rt.stft_align_delay.process(&mut dl, &mut dr, 511);
                                    }
                                    let bleed_inv = (1.0 - s.center_bleed_ext) as f32;
                                    fl = dl - c2 * bleed_inv;
                                    fr = dr - c2 * bleed_inv;
                                    fc = c2;
                                }
                            } else {
                                let mc = unpack_canonical_frame(&media_buf[off..off + m_ch], m_ch);
                                fl = mc[0] * m_vol * mfg;
                                fr = mc[1] * m_vol * mfg;
                                fc = mc[2] * m_vol * mfg;
                                lfe = mc[3] * m_vol * mfg;
                                sl = mc[4] * m_vol * mfg;
                                sr = mc[5] * m_vol * mfg;
                                bl = mc[6] * m_vol * mfg;
                                br = mc[7] * m_vol * mfg;
                            }
                        }

                        b_src[0] += (fl * fl) as f64;
                        b_src[1] += (fr * fr) as f64;
                        b_src[2] += (fc * fc) as f64;
                        b_src[3] += (lfe * lfe) as f64;
                        b_src[4] += (sl * sl) as f64;
                        b_src[5] += (sr * sr) as f64;

                        let is_sync_or_solo = test_active_now && (eff_ch_name == "sync" || solo_active);
                        let stems = compute_discrete_stem_outputs(
                            &s,
                            rt,
                            is_strict_discrete_test,
                            mode == "media" && !solo_active,
                            is_sync_or_solo,
                            solo_active,
                            has_ext,
                            has_lap,
                            has_rear_l,
                            has_rear_r,
                            has_woofer,
                            single_rear_blend,
                            [fl, fr, fc, lfe, sl, sr, bl, br],
                        );
                        let ml = (fl + 0.707 * fc + if !has_woofer { 0.50 * lfe } else { 0.30 * lfe } + 0.65 * (sl + bl)) * ext_gain;
                        let mr = (fr + 0.707 * fc + if !has_woofer { 0.50 * lfe } else { 0.30 * lfe } + 0.65 * (sr + br)) * ext_gain;

                        for slot in &mut slots {
                            let (mut ol, mut or_) = if !slot.active {
                                (0.0_f32, 0.0_f32)
                            } else if solo_active {
                                (fl, fr)
                            } else {
                                match slot.target.role {
                                    SpeakerRole::FrontLR => (stems.el, stems.er),
                                    SpeakerRole::FrontLeft => (stems.el, stems.el),
                                    SpeakerRole::FrontRight => (stems.er, stems.er),
                                    SpeakerRole::Center => (stems.ll, stems.lr),
                                    SpeakerRole::RearLeft => {
                                        if single_rear_blend {
                                            if mode == "test" && (eff_ch_name == "sl" || eff_ch_name == "sr") {
                                                let s_test = stems.rl + stems.rr;
                                                (s_test, s_test)
                                            } else {
                                                (stems.rear_mono, stems.rear_mono)
                                            }
                                        } else if !has_rear_r {
                                            (stems.rl, stems.rr)
                                        } else {
                                            (stems.rl, stems.rl)
                                        }
                                    }
                                    SpeakerRole::RearRight => {
                                        if single_rear_blend {
                                            if mode == "test" && (eff_ch_name == "sl" || eff_ch_name == "sr") {
                                                let s_test = stems.rl + stems.rr;
                                                (s_test, s_test)
                                            } else {
                                                (stems.rear_mono, stems.rear_mono)
                                            }
                                        } else {
                                            (stems.rr, stems.rr)
                                        }
                                    }
                                    SpeakerRole::Subwoofer => (stems.wl, stems.wl),
                                    SpeakerRole::MirrorAll => {
                                        if mode == "test" && test_active_now && eff_ch_name != "sync" {
                                            (0.0, 0.0)
                                        } else {
                                            (ml, mr)
                                        }
                                    }
                                }
                            };

                            let ds = (slot.applied_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                            ol = slot.delay_l.process(ol, ds);
                            or_ = slot.delay_r.process(or_, ds);

                            if !slot.active {
                                ol = 0.0;
                                or_ = 0.0;
                            } else {
                                let out_mul = match slot.target.role {
                                    SpeakerRole::RearLeft | SpeakerRole::RearRight => 0.96,
                                    SpeakerRole::Subwoofer => 0.95,
                                    _ => 1.0,
                                };
                                ol = soft_limit(slot.lim_l.process_with_ceil(ol, 0.86), s.soft_limiter) * out_mul;
                                or_ = soft_limit(slot.lim_r.process_with_ceil(or_, 0.86), s.soft_limiter) * out_mul;
                                if ol.abs() > 0.965 || or_.abs() > 0.965 {
                                    slot.clipping = true;
                                }
                            }

                            slot.out_buf[i * 2] = ol;
                            slot.out_buf[i * 2 + 1] = or_;
                            slot.rms_sq += (ol * ol + or_ * or_) as f64 * 0.5;
                        }

                        let lr_sum = fl.abs() + fr.abs() + fc.abs() + 1e-6;
                        pan_acc += (fr.abs() - fl.abs()) / lr_sum;
                        c_act_acc += fc.abs() / lr_sum;
                    }

                    // Push synchronized audio frames cleanly to Master & all Secondary ASRC endpoints
                    if let Some(m_slot) = slots.iter().find(|sl| sl.is_master) {
                        unsafe {
                            if let Ok(p) = master.render.GetBuffer(frames) {
                                if !p.is_null() {
                                    ptr::copy_nonoverlapping(m_slot.out_buf.as_ptr(), p as *mut f32, nf * 2);
                                    let _ = master.render.ReleaseBuffer(frames, 0);
                                }
                            }
                        }
                    }
                    for slot in &mut slots {
                        if !slot.is_master {
                            slot.output.push_and_drain(&slot.out_buf, nf);
                            if slot.output.take_stream_lost() {
                                slot.delay_l.clear();
                                slot.delay_r.clear();
                                slot.active = false;
                                slot.applied_ms = 0.0;
                                slot.path_ms = 0.0;
                                if slot.target.is_bluetooth && !slot.target.device_id.is_empty() {
                                    split_offline_bt_ids.push(slot.target.device_id.clone());
                                }
                            }
                        }
                    }
                    update_bt_ready_flags(&slots);

                    let inv = 1.0 / (nf as f64);
                    for slot in &mut slots {
                        slot.rms_smooth = smooth_meter(slot.rms_smooth, (slot.rms_sq * inv).sqrt());
                    }
                    for k in 0..6 {
                        rms_src[k] = smooth_meter(rms_src[k], (b_src[k] * inv).sqrt());
                    }

                    telemetry_tick += 1;
                    if telemetry_tick >= 5 {
                        telemetry_tick = 0;
                        rt.center_extractor.copy_spectrum16(&mut spec);

                        let (mut rms_el, mut rms_er, mut rms_ll, mut rms_lr, mut rms_rl, mut rms_rr, mut rms_w) =
                            (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                        let (mut ext_clip, mut lap_clip, mut rear_clip, mut woofer_clip) =
                            (false, false, false, false);
                        let (mut app_front, mut app_center, mut app_rear, mut app_rr, mut app_w) =
                            (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                        let (mut path_front, mut path_center, mut path_rear, mut path_rr, mut path_w) =
                            (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                        let mut bt_drift = 0.0_f64;
                        let mut wired_fast_ms = 0.0_f64;
                        let mut active_count = 0usize;
                        let mut spk_statuses = Vec::with_capacity(slots.len());

                        for sl in &slots {
                            if sl.is_ready() {
                                active_count += 1;
                                if !sl.target.is_bluetooth && sl.active && sl.path_ms > wired_fast_ms {
                                    wired_fast_ms = sl.path_ms;
                                }
                                let dr = if !sl.is_master { sl.output.drift_ppm() } else { 0.0 };
                                if sl.target.is_bluetooth && dr.abs() > bt_drift.abs() {
                                    bt_drift = dr;
                                } else if !sl.is_master && bt_drift == 0.0 {
                                    bt_drift = dr;
                                }
                                match sl.target.role {
                                    SpeakerRole::FrontLR | SpeakerRole::MirrorAll => {
                                        rms_el = rms_el.max(sl.rms_smooth);
                                        rms_er = rms_er.max(sl.rms_smooth);
                                        ext_clip |= sl.clipping;
                                        app_front = app_front.max(sl.applied_ms);
                                        path_front = path_front.max(sl.path_ms);
                                    }
                                    SpeakerRole::FrontLeft => {
                                        rms_el = rms_el.max(sl.rms_smooth);
                                        ext_clip |= sl.clipping;
                                        app_front = app_front.max(sl.applied_ms);
                                        path_front = path_front.max(sl.path_ms);
                                    }
                                    SpeakerRole::FrontRight => {
                                        rms_er = rms_er.max(sl.rms_smooth);
                                        ext_clip |= sl.clipping;
                                        app_front = app_front.max(sl.applied_ms);
                                        path_front = path_front.max(sl.path_ms);
                                    }
                                    SpeakerRole::Center => {
                                        rms_ll = rms_ll.max(sl.rms_smooth);
                                        rms_lr = rms_lr.max(sl.rms_smooth);
                                        lap_clip |= sl.clipping;
                                        app_center = app_center.max(sl.applied_ms);
                                        path_center = path_center.max(sl.path_ms);
                                    }
                                    SpeakerRole::RearLeft => {
                                        rms_rl = rms_rl.max(sl.rms_smooth);
                                        if single_rear_blend {
                                            rms_rr = rms_rr.max(sl.rms_smooth);
                                        }
                                        rear_clip |= sl.clipping;
                                        app_rear = app_rear.max(sl.applied_ms);
                                        path_rear = path_rear.max(sl.path_ms);
                                    }
                                    SpeakerRole::RearRight => {
                                        rms_rr = rms_rr.max(sl.rms_smooth);
                                        if single_rear_blend {
                                            rms_rl = rms_rl.max(sl.rms_smooth);
                                        }
                                        rear_clip |= sl.clipping;
                                        app_rr = app_rr.max(sl.applied_ms);
                                        path_rr = path_rr.max(sl.path_ms);
                                    }
                                    SpeakerRole::Subwoofer => {
                                        rms_w = rms_w.max(sl.rms_smooth);
                                        woofer_clip |= sl.clipping;
                                        app_w = app_w.max(sl.applied_ms);
                                        path_w = path_w.max(sl.path_ms);
                                    }
                                }
                                spk_statuses.push(ActiveSpeakerStatus {
                                    device_id: sl.target.device_id.clone(),
                                    device_name: sl.target.device_name.clone(),
                                    role: sl.target.role,
                                    is_bluetooth: sl.target.is_bluetooth,
                                    path_latency_ms: (sl.path_ms * 10.0).round() / 10.0,
                                    applied_delay_ms: (sl.applied_ms * 10.0).round() / 10.0,
                                    drift_ppm: (dr * 10.0).round() / 10.0,
                                    level: sl.rms_smooth,
                                    clipping: sl.clipping,
                                });
                            }
                        }

                        for b in 0..16 {
                            let curve = 1.0 - (b as f64 - 6.0).abs() / 10.0;
                            spec[b] = (spec[b] * 0.85).max(((rms_ll + rms_lr) * 0.9 * curve).min(1.0));
                        }

                        let acoustic_ms = if floor_ms > 0.0 {
                            (floor_ms + active_align_delay_ms.min(s.external_delay_ms.max(0.0))).max(floor_ms)
                        } else {
                            master_queue_ms
                        };

                        let mut ms = build_media_state(&self.media.lock().unwrap());
                        let pad_ms = (master_pad as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                        if ms.loaded && ms.playing {
                            let out_lat_sec = acoustic_ms / 1000.0;
                            ms.position_sec = (ms.position_sec - out_lat_sec).max(0.0);
                        }

                        let id_refs: Vec<&str> = slots.iter().map(|sl| sl.target.device_id.as_str()).collect();
                        let mute_warn = self.build_windows_mute_warning(&id_refs);
                        let warn = combine_warnings(&split_bt_warn, &mute_warn);

                        let bt_bypass = !any_bt_active;
                        let sync_note = if bt_bypass {
                            format!(
                                "Wired-only ultra-low latency active (~{:.0} ms) — Bluetooth compensation bypassed",
                                wired_fast_ms.max(master_queue_ms)
                            )
                        } else if calibrated_rear {
                            format!(
                                "Calibrated Bluetooth floor (~{:.0} ms) — wired speakers aligned cleanly across {} outputs",
                                floor_ms, active_count
                            )
                        } else {
                            format!(
                                "Bluetooth sets ~{:.0} ms minimum floor — disconnecting or muting restores instant wired latency",
                                floor_ms
                            )
                        };

                        let sig_any = spk_statuses.iter().any(|st| st.level > 0.002);
                        let rr_ready = self.bt_rear_ready.load(Ordering::Relaxed);
                        let rrr_ready = self.bt_rear_right_ready.load(Ordering::Relaxed);
                        let wf_ready = self.bt_woofer_ready.load(Ordering::Relaxed);

                        let mut g = self.shared.lock().unwrap();
                        let auto_sync_snap = g.auto_sync.clone();
                        let mut t = EngineTelemetry::default();
                        t.running = true;
                        t.mode = mode.to_string();
                        t.status = if mode == "test" {
                            if t_playing {
                                format!("Testing: {}", t_channel.to_uppercase())
                            } else {
                                format!("Tester · {active_count} Connected")
                            }
                        } else if ms.playing {
                            format!("Playing · {active_count} Devices Active")
                        } else {
                            format!("Ready · {active_count} Devices Connected")
                        };
                        t.sample_rate = TARGET_SAMPLE_RATE;
                        t.signal_detected = sig_any;
                        t.estimated_latency_ms = (acoustic_ms * 10.0).round() / 10.0;
                        t.buffer_fill_ms = (pad_ms * 10.0).round() / 10.0;
                        t.drift_ppm = (bt_drift * 10.0).round() / 10.0;
                        t.any_bt_active = any_bt_active;
                        t.bt_bypass_active = bt_bypass;
                        t.min_floor_delay_ms = (floor_ms * 10.0).round() / 10.0;
                        t.active_align_delay_ms = (active_align_delay_ms * 10.0).round() / 10.0;
                        t.calibrated_rear = calibrated_rear;
                        t.sync_note = sync_note;
                        t.applied_delay_front_ms = (app_front * 10.0).round() / 10.0;
                        t.applied_delay_center_ms = (app_center * 10.0).round() / 10.0;
                        t.applied_delay_rear_ms = (app_rear * 10.0).round() / 10.0;
                        t.applied_delay_rear_right_ms = (app_rr * 10.0).round() / 10.0;
                        t.applied_delay_woofer_ms = (app_w * 10.0).round() / 10.0;
                        t.path_latency_front_ms = (path_front * 10.0).round() / 10.0;
                        t.path_latency_center_ms = (path_center * 10.0).round() / 10.0;
                        t.path_latency_rear_ms = (path_rear * 10.0).round() / 10.0;
                        t.path_latency_rear_right_ms = (path_rr * 10.0).round() / 10.0;
                        t.path_latency_woofer_ms = (path_w * 10.0).round() / 10.0;
                        t.auto_sync = auto_sync_snap;
                        t.active_speakers = spk_statuses;
                        t.external_device_name = ep.ext_name.clone();
                        t.center_device_name = ep.lap_name.clone();
                        t.rear_device_name = if rr_ready { ep.rear_name.clone() } else { "Not connected".to_string() };
                        t.rear_right_device_name = if rrr_ready { ep.rear_right_name.clone() } else { "Not connected".to_string() };
                        t.woofer_device_name = if wf_ready { ep.woofer_name.clone() } else { "Not connected".to_string() };
                        t.warning = warn;
                        t.active_external_id = if has_ext { ep.ext_id.clone() } else { String::new() };
                        t.active_center_id = if has_lap { ep.lap_id.clone() } else { String::new() };
                        t.active_rear_id = if rr_ready { ep.rear_id.clone() } else { String::new() };
                        t.active_rear_right_id = if rrr_ready { ep.rear_right_id.clone() } else { String::new() };
                        t.active_woofer_id = if wf_ready { ep.woofer_id.clone() } else { String::new() };
                        t.in_left = rms_src[0]; t.in_right = rms_src[1]; t.in_center = rms_src[2];
                        t.in_side = rms_src[4].max(rms_src[5]);
                        t.ext_left = rms_el;
                        t.ext_right = rms_er;
                        t.lap_left = rms_ll;
                        t.lap_right = rms_lr;
                        t.rear_left = rms_rl;
                        t.rear_right = rms_rr;
                        t.woofer_level = rms_w;
                        t.ext_clipping = ext_clip;
                        t.lap_clipping = lap_clip;
                        t.rear_clipping = rear_clip;
                        t.woofer_clipping = woofer_clip;
                        t.center_activity = ((c_act_acc as f64) * inv).clamp(0.0, 1.0);
                        t.pan_position = ((pan_acc as f64) * inv).clamp(-1.0, 1.0);
                        t.source_levels = rms_src.to_vec();
                        t.center_spectrum = spec.to_vec();
                        t.media = ms;
                        t.tester = TesterState {
                            active: mode == "test",
                            channel: g.tester_channel.clone(),
                            pan: g.tester_pan as f64,
                            volume: g.tester_volume as f64,
                            playing: g.tester_playing,
                        };
                        g.telemetry = t;
                    }
                } else {
                    for slot in &mut slots {
                        if !slot.is_master {
                            slot.output.push_and_drain(&[], 0);
                            if slot.output.take_stream_lost() {
                                slot.delay_l.clear();
                                slot.delay_r.clear();
                                slot.active = false;
                                slot.applied_ms = 0.0;
                                slot.path_ms = 0.0;
                                if slot.target.is_bluetooth && !slot.target.device_id.is_empty() {
                                    split_offline_bt_ids.push(slot.target.device_id.clone());
                                }
                            }
                        }
                    }
                    update_bt_ready_flags(&slots);
                }

                if let Some(ref ev) = master.event {
                    ev.wait((sleep_ms as u32).max(4).min(16));
                } else {
                    thread::sleep(Duration::from_millis(sleep_ms));
                }
            }
            Ok(())
        })();

        unsafe {
            let _ = master.client.Stop();
        }
        for slot in &mut slots {
            if !slot.is_master {
                slot.output.close();
            }
        }
        self.bt_rear_ready.store(false, Ordering::Relaxed);
        self.bt_rear_right_ready.store(false, Ordering::Relaxed);
        self.bt_woofer_ready.store(false, Ordering::Relaxed);
        res
    }

    fn set_auto_sync_state(&self, status: AutoSyncStatus) {
        let mut g = self.shared.lock().unwrap();
        g.auto_sync = status.clone();
        g.telemetry.auto_sync = status;
    }

    fn run_auto_sync_worker(&self) {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();

        let make_steps = |active_idx: usize, done_up_to: usize, details: [&str; 4]| -> Vec<AutoSyncStep> {
            let titles = [
                "Checking wired output delay…",
                "Measuring Bluetooth delay…",
                "Aligning Front, Center & Rear…",
                "Locked in sync",
            ];
            (0..4)
                .map(|i| AutoSyncStep {
                    label: titles[i].to_string(),
                    detail: details[i].to_string(),
                    done: i < done_up_to,
                    active: i == active_idx,
                })
                .collect()
        };

        let mut st = AutoSyncStatus {
            running: true,
            completed: false,
            used_mic: false,
            needs_ear_guide: false,
            current_step: "Checking wired output delay…".to_string(),
            steps: make_steps(0, 0, ["Querying WASAPI buffer & stream latency", "", "", ""]),
            ..Default::default()
        };
        self.set_auto_sync_state(st.clone());

        // Give worker loop up to 200ms to release exclusive audio devices cleanly
        thread::sleep(Duration::from_millis(90));

        let s = self.shared.lock().unwrap().settings.clone();
        let ep = self.resolve_endpoints(&s);
        let en = match create_enumerator() {
            Ok(e) => e,
            Err(e) => {
                st.running = false;
                st.error = format!("Audio enumerator error: {e}");
                self.set_auto_sync_state(st);
                self.calibration_active.store(false, Ordering::SeqCst);
                self.devices_changed.store(true, Ordering::Relaxed);
                return;
            }
        };

        // Measure genuine wired endpoints first
        let ext_open = if !ep.ext_id.is_empty() {
            open_low_latency_render_device(&en, &ep.ext_id, &s.latency_mode, TARGET_SAMPLE_RATE, false)
        } else {
            None
        };
        let lap_open = if !ep.lap_id.is_empty() && !ep.lap_id.eq_ignore_ascii_case(&ep.ext_id) {
            open_low_latency_render_device(&en, &ep.lap_id, &s.latency_mode, TARGET_SAMPLE_RATE, false)
        } else {
            None
        };

        let front_path_ms = ext_open
            .as_ref()
            .map(|o| o.reported_stream_latency_ms + o.period_ms)
            .unwrap_or(0.0);
        let center_path_ms = lap_open
            .as_ref()
            .map(|o| o.reported_stream_latency_ms + o.period_ms)
            .unwrap_or(0.0);
        st.measured_front_ms = (front_path_ms * 10.0).round() / 10.0;
        st.measured_center_ms = (center_path_ms * 10.0).round() / 10.0;

        let mut mic_opt = open_default_mic_capture(&en);
        let mic_name = mic_opt
            .as_ref()
            .map(|m| m.device_name.clone())
            .unwrap_or_else(|| "No microphone detected".to_string());

        let step1_det = format!(
            "Wired path {:.1} ms (Front {:.1} ms / Center {:.1} ms) · Mic: {}",
            front_path_ms.max(center_path_ms),
            st.measured_front_ms,
            st.measured_center_ms,
            mic_name
        );
        st.current_step = "Measuring Bluetooth delay…".to_string();
        st.steps = make_steps(1, 1, [&step1_det, "Probing Bluetooth wireless latency…", "", ""]);
        self.set_auto_sync_state(st.clone());

        // Inspect Bluetooth endpoints cleanly
        let rear_open = if s.enable_rear && !ep.rear_id.is_empty() {
            open_low_latency_render_device(&en, &ep.rear_id, &s.latency_mode, TARGET_SAMPLE_RATE, false)
        } else {
            None
        };
        let rear_r_open = if s.enable_rear && !ep.rear_right_id.is_empty() {
            open_low_latency_render_device(&en, &ep.rear_right_id, &s.latency_mode, TARGET_SAMPLE_RATE, false)
        } else {
            None
        };
        let woofer_open = if s.enable_woofer && !ep.woofer_id.is_empty() {
            open_low_latency_render_device(&en, &ep.woofer_id, &s.latency_mode, TARGET_SAMPLE_RATE, false)
        } else {
            None
        };

        // Pick wired acoustic reference (prefer open laptop built-in speakers since headphones seal inside ear cups)
        let wired_ref_is_lap = lap_open.is_some();
        let wired_ref_opt = if wired_ref_is_lap { lap_open } else { ext_open };
        let wired_ref_hw_ms = wired_ref_opt
            .as_ref()
            .map(|o| o.reported_stream_latency_ms)
            .unwrap_or(0.0);

        let mut new_offsets = s.calibrated_device_offsets_ms.clone();
        let mut measured_bt_total_ms = 0.0_f64;
        let mut step2_det = String::new();

        // Gather all active Bluetooth targets to calibrate
        let mut bt_targets: Vec<(&str, &OpenedRenderClient)> = Vec::new();
        if let Some(ref r) = rear_open {
            if r.is_bluetooth {
                bt_targets.push((&ep.rear_id, r));
            }
        }
        if let Some(ref rr) = rear_r_open {
            if rr.is_bluetooth {
                bt_targets.push((&ep.rear_right_id, rr));
            }
        }
        if let Some(ref w) = woofer_open {
            if w.is_bluetooth {
                bt_targets.push((&ep.woofer_id, w));
            }
        }

        if bt_targets.is_empty() {
            step2_det = "No active Bluetooth speakers — wired-only bypass keeps minimum latency".to_string();
            st.measured_bt_ms = 0.0;
        } else if let (Some(ref wired_ref), Some(ref mut mic)) = (wired_ref_opt.as_ref(), mic_opt.as_mut()) {
            let chirp = build_sync_chirp();
            let mut acoustic_ok = false;

            if let Some(wired_arr) = probe_speaker_arrival(wired_ref, mic, &chirp, 380) {
                let mut total_measured_for_any = Vec::new();
                for &(bt_id, bt_client) in &bt_targets {
                    thread::sleep(Duration::from_millis(140));
                    if let Some(bt_arr) = probe_speaker_arrival(bt_client, mic, &chirp, 580) {
                        let diff_ms = (bt_arr.arrival_samples - wired_arr.arrival_samples) * 1000.0
                            / (TARGET_SAMPLE_RATE as f64);
                        if (15.0..=450.0).contains(&diff_ms) {
                            let (total_bt, extra_air) = compute_bt_extra_air_ms(
                                wired_arr.write_pad_ms,
                                wired_ref_hw_ms,
                                bt_arr.write_pad_ms,
                                bt_client.reported_stream_latency_ms,
                                diff_ms,
                            );
                            new_offsets.insert(bt_id.to_string(), extra_air);
                            total_measured_for_any.push(total_bt);
                        }
                    }
                }
                if !total_measured_for_any.is_empty() {
                    acoustic_ok = true;
                    measured_bt_total_ms = total_measured_for_any.iter().copied().fold(0.0_f64, f64::max);
                    st.used_mic = true;
                    st.measured_bt_ms = measured_bt_total_ms;
                    step2_det = format!(
                        "Measured Bluetooth speaker via mic: {:.1} ms total ({:.1} ms above wired)",
                        measured_bt_total_ms,
                        (measured_bt_total_ms - wired_ref_hw_ms).max(0.0)
                    );
                }
            }

            if !acoustic_ok {
                let first_bt = bt_targets[0].1;
                let bt_q = bt_queue_setpoint_ms(&s.latency_mode);
                let (ext_hw, has_cal) = estimated_extra_hw_ms(
                    &EndpointTimingInput {
                        active: true,
                        device_id: bt_targets[0].0.to_string(),
                        is_bluetooth: true,
                        reported_stream_ms: first_bt.reported_stream_latency_ms,
                        queue_ms: bt_q,
                    },
                    &s.calibrated_device_offsets_ms,
                );
                measured_bt_total_ms = ((bt_q + first_bt.reported_stream_latency_ms + ext_hw) * 10.0).round() / 10.0;
                st.used_mic = false;
                st.needs_ear_guide = true;
                st.measured_bt_ms = measured_bt_total_ms;
                step2_det = if has_cal {
                    format!("Mic pulse quiet — keeping calibrated BT offset (~{measured_bt_total_ms:.1} ms); use SYNC CLAP below to fine-tune by ear")
                } else {
                    format!("Mic pulse too quiet (closed headphones/low vol) — baseline ~{measured_bt_total_ms:.1} ms applied; tap SYNC CLAP to refine")
                };
            }
        } else {
            let first_bt = bt_targets[0].1;
            let bt_q = bt_queue_setpoint_ms(&s.latency_mode);
            let (ext_hw, _) = estimated_extra_hw_ms(
                &EndpointTimingInput {
                    active: true,
                    device_id: bt_targets[0].0.to_string(),
                    is_bluetooth: true,
                    reported_stream_ms: first_bt.reported_stream_latency_ms,
                    queue_ms: bt_q,
                },
                &s.calibrated_device_offsets_ms,
            );
            measured_bt_total_ms = ((bt_q + first_bt.reported_stream_latency_ms + ext_hw) * 10.0).round() / 10.0;
            st.used_mic = false;
            st.needs_ear_guide = true;
            st.measured_bt_ms = measured_bt_total_ms;
            step2_det = format!("No mic available — applied ~{measured_bt_total_ms:.1} ms BT floor; tap SYNC CLAP for ear tuning");
        }

        let has_bt = !bt_targets.is_empty();
        drop(bt_targets);
        drop(rear_open);
        drop(rear_r_open);
        drop(woofer_open);
        drop(wired_ref_opt);
        drop(mic_opt);

        st.current_step = "Aligning Front, Center & Rear…".to_string();
        let step3_det = if !has_bt {
            "Front L/R & Center set to ultra-low wired alignment".to_string()
        } else {
            let align_ms = (measured_bt_total_ms - st.measured_front_ms.max(st.measured_center_ms)).max(0.0);
            format!(
                "Delaying wired Front & Center +{align_ms:.1} ms to lock cleanly with Rear Bluetooth ({measured_bt_total_ms:.1} ms floor)"
            )
        };
        st.steps = make_steps(2, 2, [&step1_det, &step2_det, &step3_det, ""]);
        self.set_auto_sync_state(st.clone());
        thread::sleep(Duration::from_millis(220));

        {
            let mut g = self.shared.lock().unwrap();
            if st.used_mic {
                g.settings.calibrated_device_offsets_ms = new_offsets.clone();
                g.settings.external_delay_ms = 0.0;
                g.settings.laptop_delay_ms = 0.0;
                g.settings.rear_delay_ms = 0.0;
                g.settings.rear_right_delay_ms = 0.0;
                g.settings.auto_sync_enabled = true;
                g.pending_calibration = Some((new_offsets, true));
            } else {
                g.settings.auto_sync_enabled = true;
                g.pending_calibration = Some((g.settings.calibrated_device_offsets_ms.clone(), false));
            }
        }

        let step4_det = if !has_bt {
            "Wired speakers locked at minimum latency".to_string()
        } else if st.used_mic {
            format!("Saved real mic-measured offset ({measured_bt_total_ms:.1} ms)")
        } else {
            "Synced with hardware latencies — fine-tune anytime with -1/+1 ms".to_string()
        };

        st.running = false;
        st.completed = true;
        st.current_step = "Locked in sync".to_string();
        st.summary_message = step4_det.clone();
        st.steps = make_steps(3, 4, [&step1_det, &step2_det, &step3_det, &step4_det]);
        self.set_auto_sync_state(st);

        self.calibration_active.store(false, Ordering::SeqCst);
        self.devices_changed.store(true, Ordering::Relaxed);
    }
}

impl Drop for AudioRouter {
    fn drop(&mut self) {
        self.stop();
        self.media.lock().unwrap().decoder = None;
    }
}

struct ManagedSlot {
    target: ResolvedSpeakerTarget,
    is_master: bool,
    output: SyncedEndpointOutput,
    delay_l: FractionalDelayLine,
    delay_r: FractionalDelayLine,
    lim_l: CleanPeakLimiter,
    lim_r: CleanPeakLimiter,
    out_buf: Vec<f32>,
    queue_ms: f64,
    stream_ms: f64,
    path_ms: f64,
    applied_ms: f64,
    active: bool,
    rms_sq: f64,
    rms_smooth: f64,
    clipping: bool,
}

impl ManagedSlot {
    fn new_master(target: ResolvedSpeakerTarget, stream_ms: f64) -> Self {
        Self {
            target,
            is_master: true,
            output: SyncedEndpointOutput::new(),
            delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            lim_l: CleanPeakLimiter::default(),
            lim_r: CleanPeakLimiter::default(),
            out_buf: vec![0.0; 4096],
            queue_ms: 0.0,
            stream_ms,
            path_ms: 0.0,
            applied_ms: 0.0,
            active: true,
            rms_sq: 0.0,
            rms_smooth: 0.0,
            clipping: false,
        }
    }

    fn open_secondary_res(
        en: &IMMDeviceEnumerator,
        target: ResolvedSpeakerTarget,
        latency_mode: &str,
    ) -> Result<Self, String> {
        let mut output = SyncedEndpointOutput::new();
        output.open_res(en, &target.device_id, latency_mode, TARGET_SAMPLE_RATE)?;
        let queue_ms = output.target_queue_ms();
        let stream_ms = output.reported_stream_ms();
        Ok(Self {
            target,
            is_master: false,
            output,
            delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            lim_l: CleanPeakLimiter::default(),
            lim_r: CleanPeakLimiter::default(),
            out_buf: vec![0.0; 4096],
            queue_ms,
            stream_ms,
            path_ms: 0.0,
            applied_ms: 0.0,
            active: true,
            rms_sq: 0.0,
            rms_smooth: 0.0,
            clipping: false,
        })
    }

    fn is_ready(&self) -> bool {
        self.is_master || self.output.is_ready()
    }
}

#[derive(Clone, Copy, Debug)]
struct LiveRearExtractor {
    rear_mid_e: f32,
    rear_side_e: f32,
    rear_env_l: f32,
    rear_env_r: f32,
    rear_anti_e: f32,
    rear_mask_env: f32,
}

impl Default for LiveRearExtractor {
    fn default() -> Self {
        Self {
            rear_mid_e: 1e-6,
            rear_side_e: 1e-6,
            rear_env_l: 1e-6,
            rear_env_r: 1e-6,
            rear_anti_e: 0.0,
            rear_mask_env: 0.0,
        }
    }
}

impl LiveRearExtractor {
    #[inline]
    fn step(&mut self, in_l: f32, in_r: f32, c_act: f32, amb: f32) -> (f32, f32) {
        let mid = 0.5 * (in_l + in_r);
        let side = 0.5 * (in_l - in_r);
        let anti = (-in_l * in_r).max(0.0);

        self.rear_mid_e = self.rear_mid_e * 0.992 + (mid * mid) * 0.008;
        self.rear_side_e = self.rear_side_e * 0.992 + (side * side) * 0.008;
        self.rear_env_l = self.rear_env_l * 0.992 + (in_l * in_l) * 0.008;
        self.rear_env_r = self.rear_env_r * 0.992 + (in_r * in_r) * 0.008;
        self.rear_anti_e = self.rear_anti_e * 0.990 + anti * 0.010;

        let ms_total = self.rear_mid_e + self.rear_side_e + 1e-9;
        let lr_total = self.rear_env_l + self.rear_env_r + 1e-9;
        let strictness = if amb <= 0.05 { 1.0 } else { (1.0 - amb * 1.3).max(0.25) };
        let mut c_duck = (1.0 - c_act * (1.8 + strictness * 1.6)).max(0.0);
        c_duck *= c_duck;

        if amb <= 0.05 {
            // Strict isolation: reject hard-panned Front L/R (L*R == 0) and in-phase Front stereo;
            // open Rear only on true out-of-phase surround energy (-L*R > 0 and side > mid).
            let anti_ratio = ((self.rear_anti_e * 2.0) / lr_total).clamp(0.0, 1.0);
            let anti_gate = ((anti_ratio - 0.14) * 4.5).clamp(0.0, 1.0);
            let surr_coh = ((self.rear_side_e - self.rear_mid_e * 1.15) / ms_total).max(0.0);
            let surr_gate = (surr_coh * 3.5).min(1.0);
            let target_rear_mask = c_duck * surr_gate * anti_gate;
            let mask_coeff = if target_rear_mask > self.rear_mask_env { 0.03 } else { 0.04 };
            self.rear_mask_env += (target_rear_mask - self.rear_mask_env) * mask_coeff;
            if target_rear_mask == 0.0 && self.rear_mask_env < 1e-4 {
                self.rear_mask_env = 0.0;
            }
            if self.rear_mask_env == 0.0 {
                return (0.0, 0.0);
            }
            (side * self.rear_mask_env, side * self.rear_mask_env)
        } else {
            let target_rear_mask = c_duck;
            let mask_coeff = if target_rear_mask > self.rear_mask_env { 0.04 } else { 0.012 };
            self.rear_mask_env += (target_rear_mask - self.rear_mask_env) * mask_coeff;
            let dir_bias = (self.rear_env_l - self.rear_env_r) / lr_total;
            let pan_l = (0.58 + dir_bias * 0.42).clamp(0.18, 1.0);
            let pan_r = (0.58 - dir_bias * 0.42).clamp(0.18, 1.0);
            (
                (side + (in_l - mid * 0.72) * (amb * 1.45)) * self.rear_mask_env * pan_l,
                (side + (in_r - mid * 0.72) * (amb * 1.45)) * self.rear_mask_env * pan_r,
            )
        }
    }
}

#[inline]
fn unpack_canonical_frame(frame: &[f32], ch: usize) -> [f32; 8] {
    if ch == 0 || frame.is_empty() {
        return [0.0; 8];
    }
    if ch == 1 {
        return [frame[0], frame[0], 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    }
    let fl = frame[0];
    let fr = frame[1];
    match ch {
        2 => [fl, fr, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        3 => [fl, fr, frame.get(2).copied().unwrap_or(0.0), 0.0, 0.0, 0.0, 0.0, 0.0],
        4 => [
            fl,
            fr,
            0.0,
            0.0,
            frame.get(2).copied().unwrap_or(0.0),
            frame.get(3).copied().unwrap_or(0.0),
            0.0,
            0.0,
        ],
        5 => [
            fl,
            fr,
            frame.get(2).copied().unwrap_or(0.0),
            0.0,
            frame.get(3).copied().unwrap_or(0.0),
            frame.get(4).copied().unwrap_or(0.0),
            0.0,
            0.0,
        ],
        6 | 7 => [
            fl,
            fr,
            frame.get(2).copied().unwrap_or(0.0),
            frame.get(3).copied().unwrap_or(0.0),
            frame.get(4).copied().unwrap_or(0.0),
            frame.get(5).copied().unwrap_or(0.0),
            0.0,
            0.0,
        ],
        _ => [
            // FFmpeg / WAVE 7.1 layout: [FL, FR, FC, LFE, BL, BR, SL, SR]
            fl,
            fr,
            frame.get(2).copied().unwrap_or(0.0),
            frame.get(3).copied().unwrap_or(0.0),
            frame.get(6).copied().unwrap_or(0.0),
            frame.get(7).copied().unwrap_or(0.0),
            frame.get(4).copied().unwrap_or(0.0),
            frame.get(5).copied().unwrap_or(0.0),
        ],
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DiscreteStems {
    el: f32,
    er: f32,
    ll: f32,
    lr: f32,
    rl: f32,
    rr: f32,
    rear_mono: f32,
    wl: f32,
}

#[allow(clippy::too_many_arguments)]
fn compute_discrete_stem_outputs(
    s: &AppSettings,
    rt: &mut EngineDspRuntime,
    is_strict_discrete_test: bool,
    is_media_foldback: bool,
    is_sync_or_solo: bool,
    solo_active: bool,
    has_ext: bool,
    has_lap: bool,
    has_rear_l: bool,
    has_rear_r: bool,
    has_woofer: bool,
    single_rear_blend: bool,
    ch: [f32; 8],
) -> DiscreteStems {
    let [fl, fr, fc, lfe, sl, sr, bl, br] = ch;
    let side = 0.5 * (fl - fr);
    let ext_gain = db_to_linear(s.external_gain_db);
    let lap_gain = db_to_linear(s.center_gain_db);
    let rear_gain = db_to_linear(s.rear_gain_db);
    let rear_right_gain = db_to_linear(s.rear_right_gain_db);
    let woofer_gain = db_to_linear(s.woofer_gain_db);
    let lap_phase = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };
    let eq_on = s.laptop_eq.enabled;
    let mat = &s.matrix;

    let (mut el, mut er, mut ll, mut lr, mut rl, mut rr, w_raw) = if is_strict_discrete_test {
        // Strict Speaker Check & Sync isolation: zero matrix bleed and zero Front->Rear crosstalk
        (fl, fr, fc, fc, sl, sr, lfe)
    } else {
        (
            mix_channel(&mat.ext_left, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&mat.ext_right, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&mat.lap_left, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&mat.lap_right, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&mat.rear_left, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&mat.rear_right, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&mat.woofer, fl, fr, fc, lfe, sl, sr, bl, br, side),
        )
    };

    if !has_woofer && (is_media_foldback || is_strict_discrete_test) {
        let lfe_lp = rt.lfe_fold_lp.process_mono(lfe) * 0.55;
        if lfe != 0.0 || lfe_lp.abs() > 1e-6 {
            if has_ext {
                el += lfe_lp;
                er += lfe_lp;
            } else if has_lap {
                ll += lfe_lp * 0.82;
                lr += lfe_lp * 0.82;
            }
        }
    } else {
        rt.lfe_fold_lp.process_mono(0.0);
    }

    if is_media_foldback && !solo_active {
        if !has_rear_l && !has_rear_r && (sl != 0.0 || bl != 0.0 || sr != 0.0 || br != 0.0) {
            let left_sur = sl + bl;
            let right_sur = sr + br;
            if has_ext {
                el += 0.62 * left_sur;
                er += 0.62 * right_sur;
            } else if has_lap {
                ll += 0.55 * left_sur;
                lr += 0.55 * right_sur;
            }
        }
        if !has_lap && fc != 0.0 && has_ext {
            el += 0.707 * fc;
            er += 0.707 * fc;
        }
        if !has_ext && (fl != 0.0 || fr != 0.0) && has_lap {
            ll += 0.707 * fl;
            lr += 0.707 * fr;
        }
    }

    el *= ext_gain;
    er *= ext_gain;
    ll *= lap_gain * lap_phase;
    lr *= lap_gain * lap_phase;
    if s.swap_external_lr {
        std::mem::swap(&mut el, &mut er);
    }
    if s.swap_laptop_lr {
        std::mem::swap(&mut ll, &mut lr);
    }
    if !solo_active {
        rt.laptop_eq.process_stereo(&mut ll, &mut lr, eq_on);
    }

    if is_sync_or_solo {
        rl = fl;
        rr = fr;
    } else if rl != 0.0 || rr != 0.0 {
        rt.rear_filter.process_stereo(&mut rl, &mut rr);
    }
    rl *= rear_gain;
    rr *= rear_right_gain;
    let rear_mono = if single_rear_blend {
        0.707 * (rl + rr)
    } else {
        0.0
    };

    let w_filt = if is_sync_or_solo {
        fc
    } else {
        rt.woofer_crossover.process_mono(w_raw)
    };
    let wl = w_filt * woofer_gain;

    DiscreteStems { el, er, ll, lr, rl, rr, rear_mono, wl }
}

struct EngineDspRuntime {
    center_extractor: CenterExtractor,
    laptop_eq: SpeakerEqChain,
    woofer_crossover: SubwooferCrossover,
    rear_filter: RearSurroundFilter,
    lfe_fold_lp: LfeFrontFoldFilter,
    test_fade: FadeRamp,
    media_fade: FadeRamp,
    front_left_delay: FractionalDelayLine,
    front_right_delay: FractionalDelayLine,
    center_delay_l: FractionalDelayLine,
    center_delay_r: FractionalDelayLine,
    rear_left_delay: FractionalDelayLine,
    rear_right_delay: FractionalDelayLine,
    woofer_delay: FractionalDelayLine,
    stft_align_delay: StereoDelayLine,
    ext_lim_l: CleanPeakLimiter,
    ext_lim_r: CleanPeakLimiter,
    lap_lim_l: CleanPeakLimiter,
    lap_lim_r: CleanPeakLimiter,
    rear_lim_l: CleanPeakLimiter,
    rear_lim_r: CleanPeakLimiter,
    woofer_lim: CleanPeakLimiter,
    ring_l: Vec<f32>,
    ring_r: Vec<f32>,
    ring_mc: Vec<f32>,
    ring_read_pos: usize,
    ring_write_pos: usize,
    ring_fill: usize,
    drift_frac: f64,
    drift_ppm: f64,
    lap_synced_out: SyncedEndpointOutput,
    bt_rear_out: SyncedEndpointOutput,
    bt_rear_right_out: SyncedEndpointOutput,
    bt_woofer_out: SyncedEndpointOutput,
    test_phase: f64,
    test_sub_phase: f64,
    test_env_clock: f64,
    noise_seed: u32,
    pink_b0: f32,
    pink_b1: f32,
    pink_b2: f32,
}

impl EngineDspRuntime {
    fn new() -> Self {
        Self {
            center_extractor: CenterExtractor::default(),
            laptop_eq: SpeakerEqChain::default(),
            woofer_crossover: SubwooferCrossover::default(),
            rear_filter: RearSurroundFilter::default(),
            lfe_fold_lp: LfeFrontFoldFilter::default(),
            test_fade: FadeRamp::default(),
            media_fade: FadeRamp::default(),
            front_left_delay: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            front_right_delay: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            center_delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            center_delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            rear_left_delay: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            rear_right_delay: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            woofer_delay: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            stft_align_delay: StereoDelayLine::new(1024),
            ext_lim_l: CleanPeakLimiter::default(),
            ext_lim_r: CleanPeakLimiter::default(),
            lap_lim_l: CleanPeakLimiter::default(),
            lap_lim_r: CleanPeakLimiter::default(),
            rear_lim_l: CleanPeakLimiter::default(),
            rear_lim_r: CleanPeakLimiter::default(),
            woofer_lim: CleanPeakLimiter::default(),
            ring_l: vec![0.0; RING_CAPACITY],
            ring_r: vec![0.0; RING_CAPACITY],
            ring_mc: vec![0.0; RING_CAPACITY * 8],
            ring_read_pos: 0,
            ring_write_pos: 0,
            ring_fill: 0,
            drift_frac: 0.0,
            drift_ppm: 0.0,
            lap_synced_out: SyncedEndpointOutput::new(),
            bt_rear_out: SyncedEndpointOutput::new(),
            bt_rear_right_out: SyncedEndpointOutput::new(),
            bt_woofer_out: SyncedEndpointOutput::new(),
            test_phase: 0.0,
            test_sub_phase: 0.0,
            test_env_clock: 0.0,
            noise_seed: 2463534242,
            pink_b0: 0.0,
            pink_b1: 0.0,
            pink_b2: 0.0,
        }
    }

    fn clear_dsp_states(&mut self) {
        self.stft_align_delay.clear();
        self.laptop_eq.reset();
        self.woofer_crossover.reset();
        self.rear_filter.reset();
        self.lfe_fold_lp.reset();
        self.center_extractor.reset();
        self.clear_delays();
        self.ext_lim_l.reset();
        self.ext_lim_r.reset();
        self.lap_lim_l.reset();
        self.lap_lim_r.reset();
        self.rear_lim_l.reset();
        self.rear_lim_r.reset();
        self.woofer_lim.reset();
    }

    fn clear_delays(&mut self) {
        self.front_left_delay.clear();
        self.front_right_delay.clear();
        self.center_delay_l.clear();
        self.center_delay_r.clear();
        self.rear_left_delay.clear();
        self.rear_right_delay.clear();
        self.woofer_delay.clear();
    }

    fn clear_ring(&mut self) {
        self.ring_l.fill(0.0);
        self.ring_r.fill(0.0);
        self.ring_mc.fill(0.0);
        self.ring_read_pos = 0;
        self.ring_write_pos = 0;
        self.ring_fill = 0;
        self.drift_frac = 0.0;
        self.drift_ppm = 0.0;
    }

    #[inline]
    fn push_ring_mc(&mut self, mc: [f32; 8]) {
        if self.ring_fill >= RING_CAPACITY - 2 {
            self.ring_read_pos = (self.ring_read_pos + 1) & RING_MASK;
            self.ring_fill -= 1;
        }
        let w = self.ring_write_pos;
        let base = w * 8;
        for c in 0..8 {
            self.ring_mc[base + c] = if mc[c].is_finite() { mc[c] } else { 0.0 };
        }
        self.ring_l[w] = self.ring_mc[base];
        self.ring_r[w] = self.ring_mc[base + 1];
        self.ring_write_pos = (w + 1) & RING_MASK;
        self.ring_fill += 1;
    }

    #[inline]
    fn pop_ring_mc(&mut self, step: f64) -> [f32; 8] {
        let idx0 = self.ring_read_pos;
        let b0 = idx0 * 8;
        let mut out = [0.0_f32; 8];
        if (step - 1.0).abs() < 1e-6 {
            self.drift_frac = 0.0;
            out.copy_from_slice(&self.ring_mc[b0..b0 + 8]);
            if self.ring_fill > 0 {
                self.ring_read_pos = (idx0 + 1) & RING_MASK;
                self.ring_fill -= 1;
            }
            return out;
        }
        let idx1 = (idx0 + 1) & RING_MASK;
        let b1 = idx1 * 8;
        let f = self.drift_frac as f32;
        for c in 0..8 {
            out[c] = self.ring_mc[b0 + c] + (self.ring_mc[b1 + c] - self.ring_mc[b0 + c]) * f;
        }
        self.drift_frac += step;
        while self.drift_frac >= 1.0 && self.ring_fill > 0 {
            self.drift_frac -= 1.0;
            self.ring_read_pos = (self.ring_read_pos + 1) & RING_MASK;
            self.ring_fill -= 1;
        }
        out
    }

    #[inline]
    fn push_ring(&mut self, l: f32, r: f32) {
        if self.ring_fill >= RING_CAPACITY - 2 {
            self.ring_read_pos = (self.ring_read_pos + 1) & RING_MASK;
            self.ring_fill -= 1;
        }
        self.ring_l[self.ring_write_pos] = if l.is_finite() { l } else { 0.0 };
        self.ring_r[self.ring_write_pos] = if r.is_finite() { r } else { 0.0 };
        self.ring_write_pos = (self.ring_write_pos + 1) & RING_MASK;
        self.ring_fill += 1;
    }

    #[inline]
    fn pop_ring(&mut self, step: f64) -> (f32, f32) {
        let idx0 = self.ring_read_pos;
        if (step - 1.0).abs() < 1e-6 {
            self.drift_frac = 0.0;
            let l = self.ring_l[idx0];
            let r = self.ring_r[idx0];
            if self.ring_fill > 0 {
                self.ring_read_pos = (idx0 + 1) & RING_MASK;
                self.ring_fill -= 1;
            }
            return (l, r);
        }
        let idx1 = (idx0 + 1) & RING_MASK;
        let f = self.drift_frac as f32;
        let l = self.ring_l[idx0] + (self.ring_l[idx1] - self.ring_l[idx0]) * f;
        let r = self.ring_r[idx0] + (self.ring_r[idx1] - self.ring_r[idx0]) * f;

        self.drift_frac += step;
        while self.drift_frac >= 1.0 && self.ring_fill > 0 {
            self.drift_frac -= 1.0;
            self.ring_read_pos = (self.ring_read_pos + 1) & RING_MASK;
            self.ring_fill -= 1;
        }
        (l, r)
    }

    fn next_pink_noise(&mut self) -> f32 {
        let mut x = self.noise_seed;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.noise_seed = x;
        let w = ((x as f32) / (u32::MAX as f32)) * 2.0 - 1.0;
        self.pink_b0 = 0.997 * self.pink_b0 + w * 0.029;
        self.pink_b1 = 0.985 * self.pink_b1 + w * 0.032;
        self.pink_b2 = 0.950 * self.pink_b2 + w * 0.048;
        (self.pink_b0 + self.pink_b1 + self.pink_b2 + w * 0.18) * 1.4
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_test_sample(
        &mut self,
        ch: &str,
        pan: f32,
        vol: f32,
        fl: &mut f32,
        fr: &mut f32,
        fc: &mut f32,
        lfe: &mut f32,
        sl: &mut f32,
        sr: &mut f32,
    ) {
        *fl = 0.0; *fr = 0.0; *fc = 0.0; *lfe = 0.0; *sl = 0.0; *sr = 0.0;
        let dt = 1.0 / (TARGET_SAMPLE_RATE as f64);
        self.test_env_clock += dt;

        if ch == "sync" {
            // Crisp phase-locked double/single transient clap for ultra-easy ear alignment
            let m = self.test_env_clock % 0.85;
            let env_a = if m < 0.018 { (-m * 220.0).exp() as f32 } else { 0.0 };
            let m2 = m - 0.12;
            let env_b = if m2 >= 0.0 && m2 < 0.018 { (-m2 * 220.0).exp() as f32 * 0.72 } else { 0.0 };
            let env = env_a + env_b;
            self.test_phase = (self.test_phase + 2.0 * PI * 1580.0 * dt) % (2.0 * PI);
            self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * 135.0 * dt) % (2.0 * PI);
            let sig = ((self.test_phase.sin() * 0.70 + (self.test_phase * 2.0).sin() * 0.30) as f32) * env * vol * 1.25;
            *fl = sig; *fr = sig; *fc = sig; *sl = sig; *sr = sig;
            let lfe_env = if m < 0.12 { (-m * 24.0).exp() as f32 } else { 0.0 };
            *lfe = (self.test_sub_phase.sin() as f32) * lfe_env * vol * 1.30;
            return;
        }

        if ch == "lfe" {
            let beat = self.test_env_clock % 0.80;
            let f = if beat < 0.16 { 168.0 - 300.0 * beat } else { 120.0 };
            self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * f * dt) % (2.0 * PI);
            let env = if beat < 0.015 {
                (beat / 0.015) as f32
            } else if beat < 0.62 {
                (-(beat - 0.015) * 4.0).exp() as f32
            } else {
                0.0
            };
            *lfe = (self.test_sub_phase.sin() as f32) * env * vol * 1.35;
            return;
        }

        if ch == "orbit" {
            let c = self.test_env_clock % 6.0;
            let step = (c / 1.0) as i32;
            let loc = c - (step as f64) * 1.0;
            let env = if loc < 0.02 {
                (loc / 0.02) as f32
            } else if loc < 0.85 {
                (-(loc - 0.02) * 2.0).exp() as f32
            } else {
                0.0
            };
            if step == 5 {
                self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * 138.0 * dt) % (2.0 * PI);
                *lfe = (self.test_sub_phase.sin() as f32) * env * vol * 1.35;
                return;
            }
            let f_orb = match step {
                0 => 392.0,
                1 => 523.25,
                2 => 659.25,
                3 => 587.33,
                _ => 440.0,
            };
            self.test_phase = (self.test_phase + 2.0 * PI * f_orb * dt) % (2.0 * PI);
            let tone = ((self.test_phase.sin() * 0.65 + (self.test_phase * 2.0).sin() * 0.25 + (self.test_phase * 3.0).sin() * 0.10) as f32) * env * vol * 1.15;
            match step {
                0 => *fl = tone,
                1 => *fc = tone,
                2 => *fr = tone,
                3 => *sr = tone,
                _ => *sl = tone,
            }
            return;
        }

        if ch == "pan" {
            self.test_phase = (self.test_phase + 2.0 * PI * 440.0 * dt) % (2.0 * PI);
            self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * 660.0 * dt) % (2.0 * PI);
            let env = (0.6 + 0.4 * (self.test_env_clock * 6.0).sin()) as f32;
            let s = ((self.test_phase.sin() * 0.65 + self.test_sub_phase.sin() * 0.35) as f32) * env * vol;
            let wc = (1.0 - pan.abs() * 1.45).max(0.0);
            let wl = if pan < 0.0 { (-pan * 1.25).min(1.0) } else { 0.0 };
            let wr = if pan > 0.0 { (pan * 1.25).min(1.0) } else { 0.0 };
            *fl = s * wl;
            *fr = s * wr;
            *fc = s * wc;
            return;
        }

        if ch == "noise" {
            let n = self.next_pink_noise() * vol * 0.6;
            *fl = n; *fr = n; *fc = n;
            return;
        }

        if ch == "wired_stereo" {
            let cyc = self.test_env_clock % 1.2;
            let env = if cyc < 0.02 {
                (cyc / 0.02) as f32
            } else if cyc < 0.95 {
                (-(cyc - 0.02) * 2.2).exp() as f32
            } else {
                0.0
            };
            let freq = if cyc < 0.45 { 440.0 } else { 554.37 };
            self.test_phase = (self.test_phase + 2.0 * PI * freq * dt) % (2.0 * PI);
            let tone = ((self.test_phase.sin() * 0.72 + (self.test_phase * 2.0).sin() * 0.22) as f32) * env * vol;
            *fl = tone;
            *fr = tone;
            return;
        }

        let cycle = self.test_env_clock % 1.05;
        let b_env = if cycle < 0.02 {
            (cycle / 0.02) as f32
        } else if cycle < 0.85 {
            (-(cycle - 0.02) * 1.8).exp() as f32
        } else {
            0.0
        };
        let base_freq = match ch {
            "fc" => 523.25,
            "fl" => 392.0,
            "fr" => 659.25,
            "sl" => 440.0,
            _ => 493.88,
        };
        self.test_phase = (self.test_phase + 2.0 * PI * base_freq * dt) % (2.0 * PI);
        let voice = (self.test_phase.sin() * 0.60 + (self.test_phase * 2.0).sin() * 0.25 + (self.test_phase * 3.0).sin() * 0.15) as f32;
        let burst = voice * b_env * vol * 1.15;
        match ch {
            "fl" => *fl = burst,
            "fr" => *fr = burst,
            "fc" => *fc = burst,
            "sl" => *sl = burst,
            "sr" => *sr = burst,
            "rear" => { *sl = burst; *sr = burst; }
            _ => {}
        }
    }
}

struct ChirpProbeResult {
    arrival_samples: f64,
    write_pad_ms: f64,
}

fn build_sync_chirp() -> Vec<f32> {
    let n = 864usize; // 18 ms at 48 kHz
    let f0 = 1200.0_f64;
    let f1 = 2600.0_f64;
    let dur = (n as f64) / (TARGET_SAMPLE_RATE as f64);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = (i as f64) / (TARGET_SAMPLE_RATE as f64);
        let win = 0.5 * (1.0 - (2.0 * PI * (i as f64) / ((n - 1) as f64)).cos());
        let phase = 2.0 * PI * (f0 * t + 0.5 * ((f1 - f0) / dur) * t * t);
        out.push((phase.sin() * win * 0.42) as f32);
    }
    out
}

fn drain_mic_mono_48k(
    mic: &crate::core_audio::OpenedCaptureClient,
    raw_tmp: &mut Vec<f32>,
    out_mono: &mut Vec<f32>,
) {
    unsafe {
        while let Ok(pkt) = mic.capture.GetNextPacketSize() {
            if pkt == 0 {
                break;
            }
            let mut ptr_u8: *mut u8 = ptr::null_mut();
            let mut fr = 0u32;
            let mut flags = 0u32;
            if mic.capture.GetBuffer(&mut ptr_u8, &mut fr, &mut flags, None, None).is_err() {
                break;
            }
            let rf = fr as usize;
            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            if rf > 0 {
                if silent || ptr_u8.is_null() {
                    let est_out = ((rf as f64) * (TARGET_SAMPLE_RATE as f64) / (mic.sample_rate as f64)).round() as usize;
                    out_mono.resize(out_mono.len() + est_out, 0.0);
                } else {
                    let need = rf * mic.channels;
                    if raw_tmp.len() < need {
                        raw_tmp.resize(need * 2, 0.0);
                    }
                    decode_input_buffer(ptr_u8, rf, mic.channels, mic.is_float, mic.bits_per_sample, raw_tmp);
                    if mic.sample_rate == TARGET_SAMPLE_RATE {
                        for i in 0..rf {
                            let mut sum = 0.0_f32;
                            for c in 0..mic.channels {
                                sum += raw_tmp[i * mic.channels + c];
                            }
                            out_mono.push(sum / (mic.channels as f32));
                        }
                    } else {
                        let ratio = (mic.sample_rate as f64) / (TARGET_SAMPLE_RATE as f64);
                        let n_out = ((rf as f64) / ratio).round().max(1.0) as usize;
                        for k in 0..n_out {
                            let pos = ((k as f64) * ratio).min((rf - 1) as f64);
                            let idx = pos.floor() as usize;
                            let next = (idx + 1).min(rf - 1);
                            let f = (pos - (idx as f64)) as f32;
                            let mut s0 = 0.0_f32;
                            let mut s1 = 0.0_f32;
                            for c in 0..mic.channels {
                                s0 += raw_tmp[idx * mic.channels + c];
                                s1 += raw_tmp[next * mic.channels + c];
                            }
                            let m0 = s0 / (mic.channels as f32);
                            let m1 = s1 / (mic.channels as f32);
                            out_mono.push(m0 + (m1 - m0) * f);
                        }
                    }
                }
            }
            let _ = mic.capture.ReleaseBuffer(fr);
        }
    }
}

/// Finds the leading direct-path acoustic wavefront matching `chirp` in `mic_sig` within `[search_start..search_end]`.
fn detect_chirp_arrival(mic_sig: &[f32], chirp: &[f32], search_start: usize, search_end: usize) -> Option<f64> {
    if mic_sig.len() < chirp.len() + 32 || search_end <= search_start {
        return None;
    }
    let end = search_end.min(mic_sig.len().saturating_sub(chirp.len()));
    if end <= search_start {
        return None;
    }

    let chirp_norm = chirp
        .iter()
        .map(|&c| (c as f64) * (c as f64))
        .sum::<f64>()
        .sqrt()
        .max(1e-9);

    let len = end - search_start;
    let mut raw_corr = vec![0.0_f64; len];
    for (k, i) in (search_start..end).enumerate() {
        let mut dot = 0.0_f64;
        for j in 0..chirp.len() {
            dot += (mic_sig[i + j] as f64) * (chirp[j] as f64);
        }
        raw_corr[k] = dot.abs() / chirp_norm;
    }

    // Smooth carrier ripples into a crisp matched-filter envelope (radius 10 samples = ~0.2 ms)
    let mut env = vec![0.0_f64; len];
    let mut max_c = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    for k in 0..len {
        let lo = k.saturating_sub(10);
        let hi = (k + 11).min(len);
        let mut acc = 0.0_f64;
        for &v in &raw_corr[lo..hi] {
            if v > acc {
                acc = v;
            }
        }
        env[k] = acc;
        sum_sq += acc * acc;
        if acc > max_c {
            max_c = acc;
        }
    }

    let rms = (sum_sq / (len.max(1) as f64)).sqrt();
    // Require clear SNR above noise/background correlation floor
    if max_c < (rms * 3.0) || max_c < 0.008 {
        return None;
    }

    let lead_thresh = max_c * 0.55;
    let first_hit = env.iter().position(|&v| v >= lead_thresh)?;
    // Walk up the leading local lobe (~0.6ms = 28 samples) to exact peak of direct arrival
    let refine_end = (first_hit + 28).min(len);
    let mut peak_k = first_hit;
    let mut best_v = env[peak_k];
    for (k, &v) in env[first_hit..refine_end].iter().enumerate() {
        if v > best_v {
            best_v = v;
            peak_k = first_hit + k;
        }
    }
    Some((search_start + peak_k) as f64)
}

fn probe_speaker_arrival(
    spk: &OpenedRenderClient,
    mic: &mut crate::core_audio::OpenedCaptureClient,
    chirp: &[f32],
    listen_ms: u64,
) -> Option<ChirpProbeResult> {
    unsafe {
        let _ = mic.client.Stop();
        let _ = mic.client.Reset();
        let _ = spk.client.Stop();
        let _ = spk.client.Reset();
        let _ = mic.client.Start();
        let _ = spk.client.Start();
    }

    let mut raw_tmp = vec![0.0_f32; 8192];
    let mut mic_48k = Vec::with_capacity((TARGET_SAMPLE_RATE as usize) * 2);
    let mut zeros = vec![0.0_f32; 1024];

    // Pre-roll 90ms silence so streams settle cleanly
    let pre_start = Instant::now();
    while pre_start.elapsed() < Duration::from_millis(90) {
        drain_mic_mono_48k(mic, &mut raw_tmp, &mut mic_48k);
        unsafe {
            if let Ok(pad) = spk.client.GetCurrentPadding() {
                let target = (spk.buf_frames / 3).min(480);
                if pad < target {
                    let w = (target - pad).min(480);
                    if let Ok(p) = spk.render.GetBuffer(w) {
                        if !p.is_null() {
                            ptr::write_bytes(p, 0, (w as usize) * 8);
                            let _ = spk.render.ReleaseBuffer(w, 0);
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(3));
    }

    let tx_idx = mic_48k.len();
    let pad_before_tx = unsafe { spk.client.GetCurrentPadding().unwrap_or(0) };
    let write_pad_ms = (pad_before_tx as f64) * 1000.0 / (spk.dev_sr.max(8000) as f64);

    // Emit stereo chirp scaled to speaker rate if needed
    let chirp_frames = chirp.len();
    let mut chirp_stereo = Vec::with_capacity(chirp_frames * 2 + 64);
    if spk.dev_sr == TARGET_SAMPLE_RATE {
        for &s in chirp {
            chirp_stereo.push(s);
            chirp_stereo.push(s);
        }
    } else {
        let ratio = (TARGET_SAMPLE_RATE as f64) / (spk.dev_sr.max(8000) as f64);
        let n_out = ((chirp_frames as f64) / ratio).round().max(1.0) as usize;
        for k in 0..n_out {
            let pos = ((k as f64) * ratio).min((chirp_frames - 1) as f64);
            let idx = pos.floor() as usize;
            let nxt = (idx + 1).min(chirp_frames - 1);
            let f = (pos - (idx as f64)) as f32;
            let s = chirp[idx] + (chirp[nxt] - chirp[idx]) * f;
            chirp_stereo.push(s);
            chirp_stereo.push(s);
        }
    }

    let mut written_frames = 0usize;
    let total_chirp_dev_frames = chirp_stereo.len() / 2;
    let listen_start = Instant::now();
    while listen_start.elapsed() < Duration::from_millis(listen_ms) {
        drain_mic_mono_48k(mic, &mut raw_tmp, &mut mic_48k);
        unsafe {
            if let Ok(pad) = spk.client.GetCurrentPadding() {
                let free = spk.buf_frames.saturating_sub(pad) as usize;
                if written_frames < total_chirp_dev_frames {
                    let take = (total_chirp_dev_frames - written_frames).min(free);
                    if take > 0 {
                        if let Ok(p) = spk.render.GetBuffer(take as u32) {
                            if !p.is_null() {
                                ptr::copy_nonoverlapping(
                                    chirp_stereo[written_frames * 2..].as_ptr(),
                                    p as *mut f32,
                                    take * 2,
                                );
                                let _ = spk.render.ReleaseBuffer(take as u32, 0);
                                written_frames += take;
                            }
                        }
                    }
                } else {
                    let want = ((spk.buf_frames / 3).min(480) as usize).saturating_sub(pad as usize);
                    let w = want.min(free).min(zeros.len() / 2);
                    if w > 0 {
                        if zeros.len() < w * 2 {
                            zeros.resize(w * 2, 0.0);
                        }
                        if let Ok(p) = spk.render.GetBuffer(w as u32) {
                            if !p.is_null() {
                                ptr::copy_nonoverlapping(zeros.as_ptr(), p as *mut f32, w * 2);
                                let _ = spk.render.ReleaseBuffer(w as u32, 0);
                            }
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(3));
    }

    unsafe {
        let _ = spk.client.Stop();
        let _ = mic.client.Stop();
    }

    let search_start = tx_idx;
    let search_end = mic_48k.len();
    let peak = detect_chirp_arrival(&mic_48k, chirp, search_start, search_end)?;
    Some(ChirpProbeResult {
        arrival_samples: peak - (tx_idx as f64),
        write_pad_ms,
    })
}

#[derive(Clone, Default)]
struct ResolvedEndpoints {
    ext_id: String,
    ext_name: String,
    lap_id: String,
    lap_name: String,
    rear_id: String,
    rear_name: String,
    rear_right_id: String,
    rear_right_name: String,
    woofer_id: String,
    woofer_name: String,
    cap_id: String,
    cap_name: String,
}

fn build_media_state(mh: &MediaHolder) -> MediaState {
    let mut ms = MediaState::default();
    ms.volume = mh.volume as f64;
    ms.error = mh.error.clone();
    ms.file_path = mh.file_path.clone();
    ms.file_name = if mh.file_path.is_empty() {
        String::new()
    } else {
        Path::new(&mh.file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string()
    };
    ms.load_version = mh.load_version;
    ms.selected_subtitle_index = mh.selected_subtitle_index;
    ms.external_subtitle_name = if mh.external_subtitle_path.is_empty() {
        String::new()
    } else {
        Path::new(&mh.external_subtitle_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string()
    };
    ms.av_offset_ms = mh.av_offset_ms;

    if let Some(ref dec) = mh.decoder {
        ms.loaded = true;
        ms.playing = mh.playing;
        ms.position_sec = dec.position_sec();
        ms.duration_sec = dec.duration_sec;
        ms.channels = dec.channels;
        ms.sample_rate = dec.sample_rate;
        ms.channel_layout = dec.channel_layout.clone();
        ms.decoder_name = dec.decoder_name.clone();
        ms.audio_track_index = dec.audio_track_index;
        ms.has_video = dec.probe.has_video;
        ms.video_codec = dec.probe.video_codec.clone();
        ms.width = dec.probe.width;
        ms.height = dec.probe.height;
        ms.needs_remux = dec.probe.needs_remux;
        ms.needs_transcode = dec.probe.needs_transcode;
        ms.audio_tracks = dec.probe.audio_tracks.clone();
        ms.subtitle_tracks = dec.probe.subtitle_tracks.clone();
    }
    ms
}

fn combine_warnings(primary: &str, secondary: &str) -> String {
    match (primary.is_empty(), secondary.is_empty()) {
        (true, true) => String::new(),
        (false, true) => primary.to_string(),
        (true, false) => secondary.to_string(),
        (false, false) => format!("{primary} | {secondary}"),
    }
}

fn is_clean_render_speaker(d: &AudioDeviceInfo) -> bool {
    let n = d.name.to_lowercase();
    d.is_active()
        && !(n.contains("hands-free")
            || n.contains("headset (")
            || n.contains("steam streaming")
            || n.contains("oculus")
            || n.contains("virtual"))
}

fn find_by_id(devs: &[AudioDeviceInfo], id: &str, flow: Option<&str>) -> Option<AudioDeviceInfo> {
    if id.is_empty() {
        return None;
    }
    devs.iter()
        .find(|d| flow.map_or(true, |f| d.flow == f) && d.id.eq_ignore_ascii_case(id))
        .cloned()
}

fn find_by_hint<F: Fn(&AudioDeviceInfo) -> bool>(
    devs: &[AudioDeviceInfo],
    flow: &str,
    pred: F,
) -> Option<AudioDeviceInfo> {
    devs.iter().find(|d| d.flow == flow && pred(d)).cloned()
}

fn buffer_hns_for_mode(latency_mode: &str) -> i64 {
    match latency_mode {
        "ultra" | "low" => 100_000,
        "smooth" | "safe" => 240_000,
        _ => 150_000,
    }
}

fn target_ring_frames(latency_mode: &str) -> usize {
    match latency_mode {
        "ultra" | "low" => 192,
        "smooth" | "safe" => 672,
        _ => 320,
    }
}

fn max_render_pad_frames(latency_mode: &str) -> u32 {
    match latency_mode {
        "ultra" | "low" => 240,
        "smooth" | "safe" => 864,
        _ => 420,
    }
}

fn bt_queue_setpoint_ms(latency_mode: &str) -> f64 {
    match latency_mode {
        "ultra" | "low" => 18.0,
        "smooth" | "safe" => 48.0,
        _ => 28.0,
    }
}

fn compute_bt_extra_air_ms(
    wired_write_pad_ms: f64,
    wired_ref_hw_ms: f64,
    bt_write_pad_ms: f64,
    bt_stream_ms: f64,
    diff_ms: f64,
) -> (f64, f64) {
    let total_bt = wired_write_pad_ms + wired_ref_hw_ms + diff_ms;
    let extra_air = (total_bt - bt_write_pad_ms - bt_stream_ms).clamp(15.0, 420.0);
    ((total_bt * 10.0).round() / 10.0, (extra_air * 10.0).round() / 10.0)
}

fn bt_master_pad_frames(latency_mode: &str, period_frames: u32, buf_frames: u32, dev_sr: i32) -> u32 {
    let target_ms = bt_queue_setpoint_ms(latency_mode);
    let sr = dev_sr.max(8000) as f64;
    let ms_frames = ((target_ms * sr) / 1000.0).round() as u32;
    let min_safe = period_frames.saturating_mul(2).max(256);
    ms_frames.max(min_safe).min(buf_frames.max(min_safe))
}

fn sleep_ms_for_mode(latency_mode: &str) -> u64 {
    match latency_mode {
        "ultra" | "low" => 2,
        "smooth" | "safe" => 4,
        _ => 2,
    }
}

#[inline]
fn smooth_meter(prev: f64, val: f64) -> f64 {
    let v = val.min(1.0);
    if v > prev {
        prev * 0.25 + v * 0.75
    } else {
        prev * 0.80 + v * 0.20
    }
}

unsafe fn decode_input_buffer(
    ptr: *const u8,
    frames: usize,
    ch: usize,
    is_float: bool,
    bits: u16,
    dst: &mut [f32],
) {
    let count = frames * ch;
    if is_float && bits == 32 {
        ptr::copy_nonoverlapping(ptr as *const f32, dst.as_mut_ptr(), count);
        return;
    }
    if bits == 16 {
        let slice = std::slice::from_raw_parts(ptr as *const i16, count);
        for i in 0..count {
            dst[i] = (slice[i] as f32) / 32768.0;
        }
        return;
    }
    if bits == 32 {
        let slice = std::slice::from_raw_parts(ptr as *const i32, count);
        for i in 0..count {
            dst[i] = (slice[i] as f32) / 2147483648.0;
        }
        return;
    }
    dst[..count].fill(0.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wired_ep(id: &str, q: f64, strm: f64) -> EndpointTimingInput {
        EndpointTimingInput {
            active: true,
            device_id: id.to_string(),
            is_bluetooth: false,
            reported_stream_ms: strm,
            queue_ms: q,
        }
    }

    fn bt_ep(id: &str, q: f64, strm: f64) -> EndpointTimingInput {
        EndpointTimingInput {
            active: true,
            device_id: id.to_string(),
            is_bluetooth: true,
            reported_stream_ms: strm,
            queue_ms: q,
        }
    }

    #[test]
    fn test_alignment_bt_floor_and_instant_wired_bypass() {
        let mut s = AppSettings::default();
        s.auto_sync_enabled = true;
        let front = wired_ep("ext-1", 4.0, 3.0); // 7.0 ms
        let center = wired_ep("lap-1", 6.0, 3.0); // 9.0 ms
        let rear = bt_ep("bt-1", 28.0, 20.0); // real measured 28 + 20 = 48.0 ms (zero hardcoded constant)
        let none = EndpointTimingInput::default();

        let p = compute_channel_alignment(&s, &front, &center, &rear, &none, &none);
        assert!(p.any_bt_active);
        assert!(!p.bt_bypass_active);
        assert!((p.min_floor_delay_ms - 48.0).abs() < 0.01);
        assert!((p.applied_rear_ms - 0.0).abs() < 0.01);
        assert!((p.applied_front_ms - 41.0).abs() < 0.01);
        assert!((p.applied_center_ms - 39.0).abs() < 0.01);

        // Immediately remove/mute BT -> instant ultra-low latency bypass!
        let p_wired = compute_channel_alignment(&s, &front, &center, &none, &none, &none);
        assert!(!p_wired.any_bt_active);
        assert!(p_wired.bt_bypass_active);
        assert!((p_wired.min_floor_delay_ms - 9.0).abs() < 0.01);
        assert!((p_wired.applied_front_ms - 2.0).abs() < 0.01);
        assert!((p_wired.applied_center_ms - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_calibrated_device_offset_persists_across_latency_profiles() {
        let mut s = AppSettings::default();
        s.calibrated_device_offsets_ms.insert("bt-jbl".to_string(), 142.5);
        let front = wired_ep("ext-1", 4.0, 2.0);
        let center = wired_ep("lap-1", 4.0, 2.0);
        let none = EndpointTimingInput::default();

        let rear_bal = bt_ep("bt-jbl", 25.0, 18.0);
        let p_bal = compute_channel_alignment(&s, &front, &center, &rear_bal, &none, &none);
        assert!(p_bal.calibrated_rear);
        assert!((p_bal.path_rear_ms - 185.5).abs() < 0.01);
        assert!((p_bal.applied_front_ms - 179.5).abs() < 0.01);

        let rear_ultra = bt_ep("bt-jbl", 15.0, 18.0);
        let p_ultra = compute_channel_alignment(&s, &front, &center, &rear_ultra, &none, &none);
        assert!((p_ultra.path_rear_ms - 175.5).abs() < 0.01);
        assert!((p_ultra.applied_front_ms - 169.5).abs() < 0.01);
    }

    #[test]
    fn test_chirp_matched_filter_finds_leading_wavefront_over_reverb() {
        let chirp = build_sync_chirp();
        let mut recorded = vec![0.0_f32; 48000];
        let delay_samples = 7920usize; // 165 ms
        for (j, &c) in chirp.iter().enumerate() {
            recorded[delay_samples + j] += c * 0.8;
            // Late room reflection 15ms after direct wavefront
            recorded[delay_samples + 720 + j] += c * 0.9;
        }
        let detected = detect_chirp_arrival(&recorded, &chirp, 0, recorded.len()).expect("peak expected");
        assert!(
            (detected - (delay_samples as f64)).abs() <= 24.0,
            "Expected direct wavefront near {delay_samples}, got {detected}"
        );
    }

    #[test]
    fn test_multi_device_targets_and_preview_alignment() {
        let mut s = AppSettings::default();
        s.latency_mode = "balanced".to_string();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "w-hp".to_string(),
                device_name: "Headphones (Realtek(R) Audio)".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLR,
            },
            ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "BT SPEAKER".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                role: SpeakerRole::RearLeft,
            },
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "Sony SRS-XB23".to_string(),
                is_bluetooth: true,
                bt_mac: "112233445566".to_string(),
                role: SpeakerRole::RearRight,
            },
        ];

        let devs = vec![
            AudioDeviceInfo {
                id: "w-hp".to_string(),
                name: "Headphones (Realtek(R) Audio)".to_string(),
                flow: "render".to_string(),
                is_external_hint: true,
                min_period_ms: 3.0,
                default_period_ms: 10.0,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "lap-sp".to_string(),
                name: "Speakers (Realtek(R) Audio)".to_string(),
                flow: "render".to_string(),
                is_laptop_hint: true,
                min_period_ms: 3.0,
                default_period_ms: 10.0,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-1".to_string(),
                name: "Headphones (BT SPEAKER Stereo)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                default_period_ms: 20.0,
                ..Default::default()
            },
        ];

        // Sony SRS-XB23 is Paired/Offline so only w-hp, bt-1, and auto Center laptop speaker are online
        let (ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(ep.ext_id, "w-hp");
        assert_eq!(ep.lap_id, "lap-sp");
        assert_eq!(ep.rear_id, "bt-1");
        assert!(ep.rear_right_id.is_empty());
        assert_eq!(targets.len(), 3);

        let previews = estimate_picks_alignment(&s, &devs, &s.configured_speakers);
        assert_eq!(previews.len(), 3);
        assert!(previews[0].online);
        assert!(previews[1].online);
        assert!(!previews[2].online);
        assert!(previews[0].applied_delay_ms > 25.0, "Wired Front should delay cleanly to match real BT path");
        assert_eq!(previews[1].applied_delay_ms, 0.0, "Slowest BT device runs at 0.0 extra delay");
        assert_eq!(previews[2].path_latency_ms, 0.0, "Offline paired BT stays honest at 0 ms path");
    }

    #[test]
    fn test_dual_simultaneous_bt_resolution_by_mac_with_generic_names() {
        let mut s = AppSettings::default();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "BT SPEAKER".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                role: SpeakerRole::RearLeft,
            },
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "X1".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                role: SpeakerRole::RearRight,
            },
        ];
        let devs = vec![
            AudioDeviceInfo {
                id: "ep-bt".to_string(),
                name: "Headphones (BT SPEAKER)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "ep-x1-hfp".to_string(),
                name: "Headset (X1 Hands-Free)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                bt_profile: "HFP Hands-Free".to_string(),
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "ep-x1-a2dp".to_string(),
                name: "Headphones (X1)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
        ];
        let (ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(ep.rear_id, "ep-bt");
        assert_eq!(ep.rear_right_id, "ep-x1-a2dp", "Must prefer A2DP Stereo over HFP by MAC match");
        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn test_bt_master_pad_prevents_starvation() {
        let bt_ultra = bt_master_pad_frames("ultra", 480, 4800, 48000);
        let bt_bal = bt_master_pad_frames("balanced", 480, 4800, 48000);
        let bt_smooth = bt_master_pad_frames("smooth", 480, 5760, 48000);
        assert!(bt_ultra >= 960, "BT master pad must cover >=2x period ({bt_ultra})");
        assert!(bt_bal >= 1344, "Balanced BT master >=28ms ({bt_bal})");
        assert!(bt_smooth >= 2304, "Smooth BT master >=48ms ({bt_smooth})");
    }

    #[test]
    fn test_bt_stream_lost_clears_state_and_delays_drop_to_wired() {
        let mut s = AppSettings::default();
        s.auto_sync_enabled = true;
        let front = wired_ep("ext-1", 4.0, 3.0);
        let center = wired_ep("lap-1", 4.0, 3.0);
        let bt = bt_ep("bt-1", 28.0, 20.0);
        let none = EndpointTimingInput::default();
        let with_bt = compute_channel_alignment(&s, &front, &center, &bt, &none, &none);
        assert!(with_bt.applied_front_ms > 35.0);

        // Simulate disconnect: active -> false
        let bt_down = EndpointTimingInput::default();
        let after_dc = compute_channel_alignment(&s, &front, &center, &bt_down, &none, &none);
        assert!(after_dc.bt_bypass_active);
        assert_eq!(after_dc.applied_front_ms, 0.0);
        assert_eq!(after_dc.applied_center_ms, 0.0);
    }

    #[test]
    #[ignore]
    fn test_live_bluetooth_hardware_flows() {
        let _com = ComGuard::enter();
        let (devs, _) = list_all_devices();
        let wired = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_external_hint && d.is_active()).cloned();
        let bts: Vec<AudioDeviceInfo> = devs.iter().filter(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned().collect();
        println!("LIVE_HW_WIRED={:?}", wired.as_ref().map(|d| &d.name));
        println!("LIVE_HW_BT_COUNT={}", bts.len());
        for b in &bts {
            println!("LIVE_HW_BT: name={} prof={} mac={} sr={} def_p={}ms", b.name, b.bt_profile, b.bt_mac, b.sample_rate, b.default_period_ms);
        }
        let en = create_enumerator().expect("enumerator");

        // Flow 1 + Flow 3: Single BT open + stream latency + clean close + reopen
        if let Some(bt0) = bts.first() {
            let mut out1 = SyncedEndpointOutput::new();
            let r1 = out1.open_res(&en, &bt0.id, "balanced", TARGET_SAMPLE_RATE);
            println!("FLOW1_OPEN_BT0({})={:?} queue_ms={:.1} stream_ms={:.1}", bt0.name, r1, out1.target_queue_ms(), out1.reported_stream_ms());
            assert!(r1.is_ok(), "Single BT stream must open cleanly");
            let silence = vec![0.0_f32; 480 * 2];
            for _ in 0..8 {
                out1.push_and_drain(&silence, 480);
                thread::sleep(Duration::from_millis(10));
            }
            println!("FLOW1_RUNNING_BT0 ready={} drift_ppm={:.1} queue_ms={:.1} stream_ms={:.1}", out1.is_ready(), out1.drift_ppm(), out1.target_queue_ms(), out1.reported_stream_ms());
            out1.close();
            let r1_re = out1.open_res(&en, &bt0.id, "balanced", TARGET_SAMPLE_RATE);
            println!("FLOW3_REOPEN_BT0={:?}", r1_re);
            assert!(r1_re.is_ok(), "Reconnecting BT after close must succeed");

            // Flow 2: Simultaneous Wired + BT open
            if let Some(ref w) = wired {
                let w_res = open_low_latency_render_device_res(&en, &w.id, "balanced", TARGET_SAMPLE_RATE, true);
                println!("FLOW2_WIRED_OPEN({})={:?}", w.name, w_res.as_ref().map(|x| (x.dev_sr, x.reported_stream_latency_ms, x.period_ms)));
                assert!(w_res.is_ok());
            }

            // Flow 4: Simultaneous 2nd BT open + parallel streaming check
            if let Some(bt1) = bts.get(1) {
                let mut out2 = SyncedEndpointOutput::new();
                let r2 = out2.open_res(&en, &bt1.id, "balanced", TARGET_SAMPLE_RATE);
                if r2.is_ok() {
                    for _ in 0..8 {
                        out1.push_and_drain(&silence, 480);
                        out2.push_and_drain(&silence, 480);
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                println!(
                    "FLOW4_SECOND_BT({})={:?} bt0_still_ready={} bt1_ready={}",
                    bt1.name,
                    r2,
                    out1.is_ready(),
                    out2.is_ready()
                );
                assert!(out1.is_ready(), "Primary working BT stream must remain healthy even if 2nd is limited");
                out2.close();
            }
            out1.close();
        }
    }

    #[test]
    fn test_strict_51_channel_isolation_and_lfe_front_only_fold() {
        let mut s = AppSettings::default();
        assert_eq!(s.rear_ambient_mix, 0.0);
        let mut rt = EngineDspRuntime::new();
        rt.rear_filter.configure(48000.0, 12000.0);
        rt.woofer_crossover.configure(48000.0, 175.0);
        rt.lfe_fold_lp.configure(48000.0);
        rt.laptop_eq.configure(48000.0, &s.laptop_eq);

        let check_cue = |rt: &mut EngineDspRuntime, s: &AppSettings, ch: [f32; 8], has_woo: bool, strict_test: bool| -> (f64, f64, f64, f64, f64, f64) {
            rt.clear_dsp_states();
            let mut acc = [0.0_f64; 6];
            for i in 0..2400 {
                let ph = 2.0 * PI * 220.0 * (i as f64) / 48000.0;
                let sub_ph = 2.0 * PI * 65.0 * (i as f64) / 48000.0;
                let frame = [
                    ch[0] * (ph.sin() as f32),
                    ch[1] * (ph.sin() as f32),
                    ch[2] * (ph.sin() as f32),
                    ch[3] * (sub_ph.sin() as f32),
                    ch[4] * (ph.sin() as f32),
                    ch[5] * (ph.sin() as f32),
                    0.0,
                    0.0,
                ];
                let st = compute_discrete_stem_outputs(
                    s,
                    rt,
                    strict_test,
                    !strict_test,
                    false,
                    false,
                    true,
                    true,
                    true,
                    true,
                    has_woo,
                    false,
                    frame,
                );
                if i >= 480 {
                    acc[0] += (st.el * st.el) as f64;
                    acc[1] += (st.er * st.er) as f64;
                    acc[2] += (st.ll * st.ll) as f64;
                    acc[3] += (st.rl * st.rl) as f64;
                    acc[4] += (st.rr * st.rr) as f64;
                    acc[5] += (st.wl * st.wl) as f64;
                }
            }
            let n = 1920.0;
            (
                (acc[0] / n).sqrt(),
                (acc[1] / n).sqrt(),
                (acc[2] / n).sqrt(),
                (acc[3] / n).sqrt(),
                (acc[4] / n).sqrt(),
                (acc[5] / n).sqrt(),
            )
        };

        // Even if Matrix had mirror weights, Speaker Check (strict_test=true) must keep zero bleed
        s.matrix.ext_left.fc = 0.7;
        s.matrix.lap_left.fl = 1.0;

        // FL active -> ONLY Front Left (Rear/Center/Right/Woofer = 0.0)
        let fl_res = check_cue(&mut rt, &s, [0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], true, true);
        assert!(fl_res.0 > 0.25 && fl_res.1 == 0.0 && fl_res.2 == 0.0 && fl_res.3 == 0.0 && fl_res.4 == 0.0 && fl_res.5 == 0.0, "FL bleed: {fl_res:?}");

        // FR active -> ONLY Front Right
        let fr_res = check_cue(&mut rt, &s, [0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], true, true);
        assert!(fr_res.1 > 0.25 && fr_res.0 == 0.0 && fr_res.2 == 0.0 && fr_res.3 == 0.0 && fr_res.4 == 0.0 && fr_res.5 == 0.0, "FR bleed: {fr_res:?}");

        // FC active -> ONLY Center
        let fc_res = check_cue(&mut rt, &s, [0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0], true, true);
        assert!(fc_res.2 > 0.20 && fc_res.0 == 0.0 && fc_res.1 == 0.0 && fc_res.3 == 0.0 && fc_res.4 == 0.0 && fc_res.5 == 0.0, "FC bleed: {fc_res:?}");

        // SL active -> ONLY Rear Left
        let sl_res = check_cue(&mut rt, &s, [0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0], true, true);
        assert!(sl_res.3 > 0.20 && sl_res.0 == 0.0 && sl_res.1 == 0.0 && sl_res.2 == 0.0 && sl_res.4 == 0.0 && sl_res.5 == 0.0, "SL bleed: {sl_res:?}");

        // SR active -> ONLY Rear Right
        let sr_res = check_cue(&mut rt, &s, [0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0], true, true);
        assert!(sr_res.4 > 0.20 && sr_res.0 == 0.0 && sr_res.1 == 0.0 && sr_res.2 == 0.0 && sr_res.3 == 0.0 && sr_res.5 == 0.0, "SR bleed: {sr_res:?}");

        // LFE active with no Woofer -> low-pass to Front ONLY, never Rear!
        s.matrix = crate::models::RoutingMatrix::strict_theater_51();
        let lfe_nowoo = check_cue(&mut rt, &s, [0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0], false, false);
        assert!(lfe_nowoo.0 > 0.10 && lfe_nowoo.1 > 0.10 && lfe_nowoo.3 == 0.0 && lfe_nowoo.4 == 0.0, "LFE foldback leaked to Rear: {lfe_nowoo:?}");
    }

    #[test]
    fn test_live_loopback_zero_front_to_rear_leak_and_canonical_71_order() {
        // Pure Front Left, Front Right, Center, and in-phase stereo must produce strict 0.0 on Rear
        for &(l_mul, r_mul, label) in &[
            (0.5_f32, 0.0_f32, "Front Left"),
            (0.0_f32, 0.5_f32, "Front Right"),
            (0.5_f32, 0.5_f32, "Center Mono"),
            (0.5_f32, 0.25_f32, "Front Stereo"),
        ] {
            let mut ext = LiveRearExtractor::default();
            let mut max_rear = 0.0_f32;
            for i in 0..4800 {
                let s = (2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32;
                let (rl, rr) = ext.step(s * l_mul, s * r_mul, if (l_mul - r_mul).abs() < 0.01 { 0.9 } else { 0.0 }, 0.0);
                max_rear = max_rear.max(rl.abs()).max(rr.abs());
            }
            assert!(max_rear == 0.0, "{label} leaked into Rear BT: max={max_rear}");
        }

        // True anti-phase surround (L = -R) still drives Rear cleanly
        let mut ext = LiveRearExtractor::default();
        let mut surr_peak = 0.0_f32;
        for i in 0..4800 {
            let s = 0.5 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            let (rl, rr) = ext.step(s, -s, 0.0, 0.0);
            if i > 2000 {
                surr_peak = surr_peak.max(rl.abs()).max(rr.abs());
            }
        }
        assert!(surr_peak > 0.35, "Anti-phase surround suppressed unexpectedly: {surr_peak}");

        // Verify 7.1 unpacking maps [6,7] -> SL/SR and [4,5] -> BL/BR
        let mc8 = unpack_canonical_frame(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8], 8);
        assert_eq!(mc8, [0.1, 0.2, 0.3, 0.4, 0.7, 0.8, 0.5, 0.6]);
    }

    fn write_test_multichannel_wav(path: &Path, channels: u16, mask: u32, samples: &[f32]) {
        use std::io::Write;
        let mut f = std::fs::File::create(path).expect("create test wav");
        let data_bytes = (samples.len() * 4) as u32;
        let fmt_bytes = 40u32;
        let riff_size = 4 + (8 + fmt_bytes) + (8 + data_bytes);
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&fmt_bytes.to_le_bytes()).unwrap();
        f.write_all(&0xFFFEu16.to_le_bytes()).unwrap();
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&48000u32.to_le_bytes()).unwrap();
        f.write_all(&(48000u32 * channels as u32 * 4).to_le_bytes()).unwrap();
        f.write_all(&(channels * 4).to_le_bytes()).unwrap();
        f.write_all(&32u16.to_le_bytes()).unwrap();
        f.write_all(&22u16.to_le_bytes()).unwrap();
        f.write_all(&32u16.to_le_bytes()).unwrap();
        f.write_all(&mask.to_le_bytes()).unwrap();
        let sub: [u8; 16] = [3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];
        f.write_all(&sub).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for &s in samples {
            f.write_all(&s.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn test_end_to_end_discrete_40_51_wav_decoding_zero_bleed_and_click_free_fade() {
        let dir = std::env::temp_dir();
        let wav51 = dir.join("centerstage_verify_51.wav");
        let frames_per_seg = 4800usize;
        let mut pcm51 = vec![0.0_f32; frames_per_seg * 6 * 6];
        for seg in 0..6usize {
            let freq = if seg == 3 { 70.0 } else { 330.0 + (seg as f64) * 55.0 };
            for i in 0..frames_per_seg {
                let g = i + seg * frames_per_seg;
                let ramp = if i < 240 {
                    (i as f32) / 240.0
                } else if i >= frames_per_seg - 240 {
                    ((frames_per_seg - i) as f32) / 240.0
                } else {
                    1.0
                };
                pcm51[g * 6 + seg] = 0.5 * ramp * ((2.0 * PI * freq * (i as f64) / 48000.0).sin() as f32);
            }
        }
        write_test_multichannel_wav(&wav51, 6, 0x60F, &pcm51);

        let mut dec = MediaDecoder::open(&wav51.to_string_lossy(), 48000, -1).expect("open 5.1 wav");
        assert_eq!(dec.channels, 6);
        let mut buf = vec![0.0_f32; frames_per_seg * 6];
        let s = AppSettings::default();
        let mut rt = EngineDspRuntime::new();
        rt.rear_filter.configure(48000.0, s.rear_low_pass_hz);
        rt.woofer_crossover.configure(48000.0, s.woofer_crossover_hz);
        rt.lfe_fold_lp.configure(48000.0);
        rt.laptop_eq.configure(48000.0, &s.laptop_eq);

        for seg in 0..6usize {
            rt.clear_dsp_states();
            buf.fill(0.0);
            let got = dec.read_frames(&mut buf, frames_per_seg);
            assert_eq!(got, frames_per_seg);
            let mut sq = [0.0_f64; 6];
            for i in 0..frames_per_seg {
                let mc = unpack_canonical_frame(&buf[i * 6..i * 6 + 6], 6);
                let st = compute_discrete_stem_outputs(
                    &s, &mut rt, false, true, false, false, true, true, true, true, true, false, mc,
                );
                sq[0] += (st.el * st.el) as f64;
                sq[1] += (st.er * st.er) as f64;
                sq[2] += (st.ll * st.ll) as f64;
                sq[3] += (st.wl * st.wl) as f64;
                sq[4] += (st.rl * st.rl) as f64;
                sq[5] += (st.rr * st.rr) as f64;
            }
            let rms: Vec<f64> = sq.iter().map(|v| (v / frames_per_seg as f64).sqrt()).collect();
            for ch in 0..6usize {
                if ch == seg {
                    assert!(rms[ch] > 0.20, "seg={seg} expected active ch {ch}, got rms={rms:?}");
                } else {
                    assert!(rms[ch] < 1e-6, "seg={seg} leaked into ch {ch}: rms={rms:?}");
                }
            }
        }
        drop(dec);
        let _ = std::fs::remove_file(&wav51);

        let wav40 = dir.join("centerstage_verify_40.wav");
        let mut pcm40 = vec![0.0_f32; 960 * 4];
        for i in 0..960usize {
            pcm40[i * 4] = 0.4 * ((2.0 * PI * 400.0 * (i as f64) / 48000.0).sin() as f32);
        }
        write_test_multichannel_wav(&wav40, 4, 0x33, &pcm40);
        let mut dec40 = MediaDecoder::open(&wav40.to_string_lossy(), 48000, -1).expect("open 4.0 wav");
        assert_eq!(dec40.channels, 6);
        let mut b40 = vec![0.0_f32; 960 * 6];
        let got40 = dec40.read_frames(&mut b40, 960);
        assert_eq!(got40, 960);
        for i in 0..960 {
            assert_eq!(b40[i * 6 + 2], 0.0);
            assert_eq!(b40[i * 6 + 3], 0.0);
            assert_eq!(b40[i * 6 + 4], 0.0);
            assert_eq!(b40[i * 6 + 5], 0.0);
        }
        drop(dec40);
        let _ = std::fs::remove_file(&wav40);

        let mut fade = FadeRamp::default();
        fade.configure(48000.0, 5.0);
        fade.set_active(true);
        let mut prev = 0.0_f32;
        for _ in 0..240 {
            let v = fade.next();
            assert!((v - prev).abs() <= 0.005);
            prev = v;
        }
        assert!((prev - 1.0).abs() < 1e-4);
        fade.set_active(false);
        for _ in 0..240 {
            let v = fade.next();
            assert!((v - prev).abs() <= 0.005);
            prev = v;
        }
        assert!(fade.is_silent());
    }

    #[test]
    fn test_live_uploaded_media_cues_zero_front_to_rear_bleed() {
        let wav = Path::new(r"C:\Users\ACER\.gemini\antigravity\brain\40596127-2160-452b-886d-e64672f29651\scratch\uploaded_test.wav");
        if !wav.is_file() {
            return;
        }
        let mut dec = MediaDecoder::open(&wav.to_string_lossy(), 48000, -1).expect("open uploaded wav");
        let total = 48000 * 105;
        let mut buf = vec![0.0_f32; total * 2];
        let got = dec.read_frames(&mut buf, total);
        assert!(got >= 48000 * 73);

        let mut ext = LiveRearExtractor::default();
        let mut ce = CenterExtractor::default();
        let mut rear_flt = RearSurroundFilter::default();
        rear_flt.configure(48000.0, 12000.0);

        let segs = [
            ("Front L (19-33s)", 19usize, 33usize),
            ("Center (34-44s)", 34usize, 44usize),
            ("Front R (45-58s)", 45usize, 58usize),
            ("LFE (59-72s)", 59usize, 72usize),
        ];
        for (name, t0, t1) in segs {
            let mut rl_sq = 0.0_f64;
            let mut rr_sq = 0.0_f64;
            let mut front_l_sq = 0.0_f64;
            let mut front_r_sq = 0.0_f64;
            let i0 = t0 * 48000;
            let i1 = t1 * 48000;
            for i in i0..i1 {
                let l = buf[i * 2];
                let r = buf[i * 2 + 1];
                let _c = ce.process_sample(l, r, "fast_center", 0.65);
                let (mut rl, mut rr) = ext.step(l, r, ce.last_center_activity(), 0.0);
                rear_flt.process_stereo(&mut rl, &mut rr);
                rl_sq += (rl * rl) as f64;
                rr_sq += (rr * rr) as f64;
                front_l_sq += (l * l) as f64;
                front_r_sq += (r * r) as f64;
            }
            let n = (i1 - i0) as f64;
            let rms_fl = (front_l_sq / n).sqrt();
            let rms_fr = (front_r_sq / n).sqrt();
            let rms_rl = (rl_sq / n).sqrt();
            let rms_rr = (rr_sq / n).sqrt();
            println!("UPLOADED_MEDIA_VERIFY {name}: FrontL={rms_fl:.4} FrontR={rms_fr:.4} -> RearL={rms_rl:.6} RearR={rms_rr:.6}");
            assert!(rms_rl < 1e-4 && rms_rr < 1e-4, "{name} leaked to Rear: RL={rms_rl} RR={rms_rr}");
        }
    }

    fn make_sim_bt_output(dev_sr: i32, latency_mode: &str) -> SyncedEndpointOutput {
        let mut out = SyncedEndpointOutput::new();
        let queued_ms = bt_queue_setpoint_ms(latency_mode);
        let (cushion_ms, floor_ms) = match latency_mode {
            "ultra" | "low" => (12.0, 7.0),
            "smooth" | "safe" => (34.0, 16.0),
            _ => (19.0, 10.0),
        };
        out.dev_sr = dev_sr;
        out.base_ratio = (TARGET_SAMPLE_RATE as f64) / (dev_sr as f64);
        out.period_frames = ((dev_sr as f64) * 0.010).round() as u32;
        out.target_total_queued = (((dev_sr as f64) * queued_ms) / 1000.0).round() as u32;
        out.target_cushion_frames = (((dev_sr as f64) * cushion_ms) / 1000.0).round() as u32;
        out.idle_floor_frames = (((dev_sr as f64) * floor_ms) / 1000.0).round() as u32;
        out.prefill_ring_equilibrium();
        out.measured_queue_ms = out.target_queue_ms_internal();
        out.open_ok = true;
        out
    }

    #[test]
    fn test_asrc_zero_startup_windup_and_sustained_drift_convergence() {
        let mut tone = vec![0.0_f32; 480 * 2];
        for i in 0..480 {
            let v = 0.25 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            tone[i * 2] = v;
            tone[i * 2 + 1] = v;
        }

        // Verify equilibrium prefill gives ~0.0 startup error & constant target_queue_ms setpoint
        let mut out0 = make_sim_bt_output(44100, "balanced");
        let fixed_q_ms = out0.target_queue_ms_internal();
        assert!((fixed_q_ms - 23.0).abs() < 0.2, "unexpected balanced center setpoint: {fixed_q_ms}");
        let sim_pad = out0.target_cushion_frames;
        let expected_q = (sim_pad as f64) + (out0.fill as f64);
        assert!((expected_q - out0.center_target_frames()).abs() <= 1.0);

        // Phase jitter (±220 frames @ 44.1 kHz) around equilibrium must NOT trigger PI limit-cycle warble
        for tick in 0..200 {
            out0.resample_push(&tone, 480);
            let drain = (out0.fill).min(441);
            out0.rd = (out0.rd + drain) & RING_MASK;
            out0.fill -= drain;
            let phase_jitter_pad = if tick % 40 < 20 { 1235 } else { 794 };
            out0.update_pi_tracker(phase_jitter_pad as f64 + out0.fill as f64, false);
        }
        assert!(out0.drift_ppm().abs() < 25.0, "Phase crossing caused spurious pitch drift: {} ppm", out0.drift_ppm());

        // Sustained 120s (12,000 ticks @ 10ms) mixed-rate 48kHz -> 44.1kHz with ±240 ppm BT clock skew
        for &skew_ppm in &[240.0_f64, -240.0_f64] {
            let mut out = make_sim_bt_output(44100, "balanced");
            let mut pad: f64 = out.target_cushion_frames as f64;
            let mut consume_acc = 0.0_f64;
            let bt_period = 441.0_f64;
            let center = out.center_target_frames();
            let mut underruns = 0usize;

            for _ in 0..12_000 {
                // Simulate quantized 10ms Bluetooth WASAPI period consumption with crystal skew
                consume_acc += bt_period * (1.0 + skew_ppm * 1e-6);
                while consume_acc >= bt_period {
                    consume_acc -= bt_period;
                    pad = (pad - bt_period).max(0.0);
                    if pad == 0.0 {
                        underruns += 1;
                    }
                }
                let pad_u32 = pad.round() as u32;
                out.resample_push(&tone, 480);
                let over = out.recover_overrun(pad_u32);
                let wasapi_cap = out.target_total_queued.max(out.target_cushion_frames);
                let room = (3087usize.saturating_sub(pad_u32 as usize)).min(wasapi_cap.saturating_sub(pad_u32) as usize);
                let take = out.fill.min(room);
                out.rd = (out.rd + take) & RING_MASK;
                out.fill -= take;
                pad += take as f64;
                let q_after = pad + (out.fill as f64);
                out.update_pi_tracker(q_after, over);
            }

            let target_trim_ppm = -skew_ppm;
            let residual_err = (out.drift_ppm() - target_trim_ppm).abs();
            let q_total = pad + (out.fill as f64);
            assert_eq!(underruns, 0, "Expected 0 BT underruns at {skew_ppm} ppm skew");
            assert!(
                residual_err < 45.0,
                "Expected ASRC to track {target_trim_ppm:+.1} ppm closely, got {:+.1} ppm",
                out.drift_ppm()
            );
            assert!(
                (q_total - center).abs() < 420.0,
                "Queue drifted away from equilibrium at {skew_ppm} ppm: q={q_total:.1} vs center={center:.1}"
            );
            assert!((out.target_queue_ms_internal() - fixed_q_ms).abs() < 1e-6);
        }
    }

    #[test]
    fn test_asrc_underrun_overrun_pause_resume_and_reconnect_reset() {
        let mut out = make_sim_bt_output(44100, "balanced");
        out.applied_trim = 0.00045;
        out.integral_trim = 0.00042;
        out.err_ema = 180.0;

        // 1. Pause/idle (`src_frames == 0` -> no PI drift update) preserves learned integrator
        let prev_i = out.integral_trim;
        let prev_t = out.applied_trim;
        out.resample_push(&[], 0);
        assert_eq!(out.integral_trim, prev_i);
        assert_eq!(out.applied_trim, prev_t);

        // 2. Transient recovery (underrun) freezes integrator instead of winding up
        out.update_pi_tracker(150.0, true);
        assert_eq!(out.integral_trim, prev_i);

        // 3. Overrun spike (>60ms queued excess in ring) crossfades back down to center target
        let mut tone = vec![0.25_f32; 480 * 2];
        for k in 0..480 {
            tone[k * 2] = 0.25 * ((k as f32) * 0.03).sin();
            tone[k * 2 + 1] = tone[k * 2];
        }
        for _ in 0..8 {
            out.resample_push(&tone, 480);
        }
        assert!(out.fill > 2000);
        assert!(out.recover_overrun(900));
        let q_after_drop = (900 + out.fill) as f64;
        assert!(
            (q_after_drop - out.center_target_frames()).abs() < 64.0,
            "Overrun drop should restore equilibrium: {q_after_drop:.1} vs {:.1}",
            out.center_target_frames()
        );

        // 4. Reconnect reset clears stale integrators/phase and restores equilibrium prefill
        out.close();
        assert!(!out.is_ready());
        assert_eq!(out.err_ema, 0.0);
        assert_eq!(out.integral_trim, 0.0);
        assert_eq!(out.applied_trim, 0.0);
        out.prefill_ring_equilibrium();
        assert_eq!(
            out.fill,
            (out.center_target_frames().round() as u32).saturating_sub(out.target_cushion_frames) as usize
        );
    }

    #[test]
    fn test_auto_sync_air_offset_independent_of_write_pad() {
        assert_eq!(bt_queue_setpoint_ms("ultra"), 18.0);
        assert_eq!(bt_queue_setpoint_ms("balanced"), 28.0);
        assert_eq!(bt_queue_setpoint_ms("smooth"), 48.0);

        // True BT wireless codec+air delay = 148.0 ms; write_pad at probe = 11.0 ms (different from 28.0 ms runtime setpoint!)
        let wired_pad = 4.0;
        let wired_hw = 3.0;
        let bt_write_pad = 11.0;
        let bt_stream = 0.0;
        let true_air = 148.0;
        let wired_arr = wired_pad + wired_hw; // 7.0
        let bt_arr = bt_write_pad + bt_stream + true_air; // 159.0
        let diff_ms = bt_arr - wired_arr; // 152.0
        let (total_bt, extra_air) = compute_bt_extra_air_ms(wired_pad, wired_hw, bt_write_pad, bt_stream, diff_ms);
        assert!((total_bt - 159.0).abs() < 0.01);
        assert!((extra_air - 148.0).abs() < 0.01, "Expected exact air offset 148.0ms, got {extra_air}");
    }

    #[test]
    #[ignore]
    fn test_live_bt_wired_sync_stability() {
        let _com = ComGuard::enter();
        let (devs, _) = list_all_devices();
        let wired = devs
            .iter()
            .find(|d| d.flow == "render" && !d.is_bluetooth && d.is_external_hint && d.is_active())
            .cloned()
            .expect("wired headphones");
        let bts: Vec<AudioDeviceInfo> = devs
            .iter()
            .filter(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d))
            .cloned()
            .collect();
        assert!(!bts.is_empty(), "expected connected BT speaker");

        let en = create_enumerator().unwrap();
        let master = open_low_latency_render_device_res(&en, &wired.id, "balanced", TARGET_SAMPLE_RATE, true).unwrap();
        assert_eq!(master.dev_sr, TARGET_SAMPLE_RATE);
        let mut bt0 = SyncedEndpointOutput::new();
        bt0.open_res(&en, &bts[0].id, "balanced", TARGET_SAMPLE_RATE).unwrap();

        unsafe { let _ = master.client.Start(); }
        let tone = vec![0.0_f32; 2048 * 2];
        let s = AppSettings::default();
        let master_q_ms = (max_render_pad_frames("balanced").clamp(master.period_frames.max(64), master.buf_frames) as f64) * 1000.0 / 48000.0;

        let mut min_bt_q = 999.0_f64;
        let mut max_bt_q = 0.0_f64;
        let mut max_abs_ppm = 0.0_f64;
        let start = Instant::now();

        while start.elapsed() < Duration::from_millis(1600) {
            let pad = unsafe { master.client.GetCurrentPadding().unwrap_or(0) };
            let max_p = max_render_pad_frames("balanced").clamp(master.period_frames.max(64), master.buf_frames);
            let frames = max_p.saturating_sub(pad).min(master.buf_frames.saturating_sub(pad)).min(2048);
            if frames > 0 {
                let nf = frames as usize;
                unsafe {
                    if let Ok(p) = master.render.GetBuffer(frames) {
                        if !p.is_null() {
                            ptr::write_bytes(p, 0, nf * 8);
                            let _ = master.render.ReleaseBuffer(frames, 0);
                        }
                    }
                }
                bt0.push_and_drain(&tone[..nf * 2], nf);
                let bt_q = bt0.target_queue_ms();
                let plan = compute_channel_alignment(
                    &s,
                    &EndpointTimingInput {
                        active: true,
                        device_id: wired.id.clone(),
                        is_bluetooth: false,
                        reported_stream_ms: master.reported_stream_latency_ms,
                        queue_ms: master_q_ms,
                    },
                    &EndpointTimingInput::default(),
                    &EndpointTimingInput {
                        active: true,
                        device_id: bts[0].id.clone(),
                        is_bluetooth: true,
                        reported_stream_ms: bt0.reported_stream_ms(),
                        queue_ms: bt_q,
                    },
                    &EndpointTimingInput::default(),
                    &EndpointTimingInput::default(),
                );
                min_bt_q = min_bt_q.min(bt_q);
                max_bt_q = max_bt_q.max(bt_q);
                max_abs_ppm = max_abs_ppm.max(bt0.drift_ppm().abs());
                assert!(plan.applied_front_ms > 5.0);
            }
            if let Some(ref ev) = master.event {
                ev.wait(8);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        unsafe { let _ = master.client.Stop(); }
        bt0.close();
        let jitter = max_bt_q - min_bt_q;
        println!("LIVE_BT_SYNC_VERIFY bt_q={min_bt_q:.2}..{max_bt_q:.2}ms jitter={jitter:.2}ms max_abs_ppm={max_abs_ppm:.1}");
        assert!(jitter < 0.05, "Wired alignment target_queue_ms must stay rock-steady, got jitter={jitter}");
        assert!(max_abs_ppm < 250.0, "Unexpected startup/steady ASRC drift excursion: {max_abs_ppm}");
    }
}
