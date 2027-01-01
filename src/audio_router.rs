use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

use crate::core_audio::{
    capture_service, create_enumerator, get_default_render_endpoint_id, get_device_by_id,
    is_float_format, is_virtual_audio_bridge_candidate, is_virtual_audio_name, list_all_devices,
    meter_service, open_default_mic_capture, open_low_latency_render_device,
    open_low_latency_render_device_res, set_default_render_endpoint, share_mode_shared,
    stream_flag_loopback, unmute_render_endpoints, AudioDeviceWatcher, ComGuard,
    OpenedRenderClient, ProAudioGuard,
};
use crate::dsp::{
    db_to_linear, mix_channel, soft_limit, CenterExtractor, CleanPeakLimiter, FadeRamp,
    FractionalDelayLine, LfeFrontFoldFilter, RearSurroundFilter, SpeakerEqChain, StereoDelayLine,
    SubBassGate, SubwooferCrossover,
};
use crate::media_decoder::MediaDecoder;
use crate::mobile_bridge::MobileBridge;
use crate::models::{
    apply_scanned_device_channels, is_mobile_device_id, ActiveSpeakerStatus, AppSettings,
    AudioDeviceInfo, AutoSyncStatus, AutoSyncStep, ConfiguredSpeakerPick, EngineTelemetry,
    LayoutProfile, MediaState, OutputBus, SpeakerRole, Test30sAdjustment, Test30sChannelResult,
    Test30sLatencyRound, Test30sStatus, TesterState, VirtualBridgeCableInfo,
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
    stream_started: bool,
    stream_lost: bool,
    open_ok: bool,
    is_bt_flag: bool,
    warmup_ticks: u32,
    diag_underruns: u32,
    diag_overruns: u32,
    diag_pad_zero: u32,
    diag_drift_min: f64,
    diag_drift_max: f64,
    #[cfg(test)]
    diag_min_pad: u32,
    #[cfg(test)]
    diag_max_pad: u32,
    #[cfg(test)]
    diag_max_step: f32,
    #[cfg(test)]
    diag_prev_out_l: f32,
    #[cfg(test)]
    diag_prev_drift: f64,
    #[cfg(test)]
    diag_max_drift_jump: f64,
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
            stream_started: false,
            stream_lost: false,
            open_ok: false,
            is_bt_flag: true,
            warmup_ticks: 0,
            diag_underruns: 0,
            diag_overruns: 0,
            diag_pad_zero: 0,
            diag_drift_min: 0.0,
            diag_drift_max: 0.0,
            #[cfg(test)]
            diag_min_pad: u32::MAX,
            #[cfg(test)]
            diag_max_pad: 0,
            #[cfg(test)]
            diag_max_step: 0.0,
            #[cfg(test)]
            diag_prev_out_l: 0.0,
            #[cfg(test)]
            diag_prev_drift: 0.0,
            #[cfg(test)]
            diag_max_drift_jump: 0.0,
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

    fn open_res(
        &mut self,
        en: &IMMDeviceEnumerator,
        dev_id: &str,
        latency_mode: &str,
        src_sr: i32,
    ) -> Result<(), String> {
        self.open_res_mode(en, dev_id, latency_mode, src_sr, true)
    }

    fn open_res_deferred(
        &mut self,
        en: &IMMDeviceEnumerator,
        dev_id: &str,
        latency_mode: &str,
        src_sr: i32,
    ) -> Result<(), String> {
        self.open_res_mode(en, dev_id, latency_mode, src_sr, false)
    }

    fn ensure_started(&mut self) {
        if self.open_ok && !self.stream_started {
            if let Some(ref opened) = self.stream {
                unsafe {
                    if let Err(e) = opened.client.Start() {
                        let _ = e;
                    }
                }
                self.stream_started = true;
            }
        }
    }

    fn open_res_mode(
        &mut self,
        en: &IMMDeviceEnumerator,
        dev_id: &str,
        latency_mode: &str,
        src_sr: i32,
        start_immediately: bool,
    ) -> Result<(), String> {
        self.close();
        self.stream_lost = false;
        self.stream_started = false;
        let opened = open_low_latency_render_device_res(en, dev_id, latency_mode, src_sr, false)?;

        let dev_sr = opened.dev_sr.max(8000);
        let buf_frames = opened.buf_frames;
        let is_bt = opened.is_bluetooth;
        let min_safe_ms = if is_bt {
            (opened.period_ms * 1.4).max(13.0)
        } else {
            (opened.period_ms + 3.0).max(4.0)
        };

        let (queued_ms, cushion_ms, floor_ms) = if is_bt {
            let q = bt_queue_setpoint_ms(latency_mode);
            match latency_mode {
                "ultra" | "low" => (q, 28.0_f64, 15.0_f64),
                "smooth" | "safe" => (q, 54.0_f64, 28.0_f64),
                _ => (q, 38.0_f64, 20.0_f64),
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
            if start_immediately {
                if let Err(e) = opened.client.Start() {
                    return Err(format!("IAudioClient::Start failed: {e}"));
                }
                self.stream_started = true;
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
        self.is_bt_flag = is_bt;
        self.warmup_ticks = 0;
        self.diag_underruns = 0;
        self.diag_overruns = 0;
        self.diag_pad_zero = 0;
        self.diag_drift_min = 0.0;
        self.diag_drift_max = 0.0;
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

    /// Immediately restores WASAPI hardware cushion & ring equilibrium on pause/resume, seek, or mode switch
    /// so Bluetooth playback starts cleanly without carrying old queue lag or an underfilled buffer deficit.
    fn flush_to_equilibrium(&mut self) {
        let center = self.center_target_frames().round() as u32;
        let mut observed_pad = self.target_cushion_frames;
        if self.open_ok {
            if let Some(ref opened) = self.stream {
                unsafe {
                    if let Ok(pad) = opened.client.GetCurrentPadding() {
                        observed_pad = pad;
                        let deficit = self.target_cushion_frames.saturating_sub(pad);
                        if deficit > 16 {
                            let w = deficit.min(opened.buf_frames.saturating_sub(pad));
                            if w > 0 {
                                if let Ok(p) = opened.render.GetBuffer(w) {
                                    if !p.is_null() {
                                        ptr::write_bytes(p, 0, (w as usize) * 8);
                                        let _ = opened.render.ReleaseBuffer(w, 0);
                                    }
                                }
                                observed_pad = pad.saturating_add(w);
                            }
                            self.fade_in_gain = 0.0;
                        }
                    }
                }
            }
        }
        // Account for actual hardware WASAPI padding when computing ring target so a high-pad BT endpoint
        // never keeps excess queued ms above equilibrium relative to peer Bluetooth speakers.
        let eff_pad = observed_pad.max(self.target_cushion_frames);
        let target_ring = center.saturating_sub(eff_pad) as usize;
        if self.fill > target_ring + 24 {
            let drop = self.fill - target_ring;
            self.rd = (self.rd + drop) & RING_MASK;
            self.fill -= drop;
            self.fade_in_gain = 0.0;
        }
        while self.fill < target_ring {
            self.push_sample(0.0, 0.0);
        }
        self.resamp_pos = 0.0;
        self.err_ema *= 0.25;
        self.integral_trim = 0.0;
        self.applied_trim = 0.0;
        if self.dev_sr > 0 {
            self.measured_queue_ms = self.target_queue_ms_internal();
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
        let tol = if self.is_bt_flag {
            ((self.period_frames.max(64) as usize) * 4 + ((self.dev_sr.max(8000) as usize) * 28) / 1000)
                .max(1024)
        } else {
            ((self.period_frames.max(64) as usize) * 2 + ((self.dev_sr.max(8000) as usize) * 14) / 1000)
                .max(512)
        };
        let max_emergency = center + tol;
        if self.fill + (current_pad as usize) <= max_emergency {
            return false;
        }
        let target_ring = center.saturating_sub(current_pad as usize);
        let drop = self.fill.saturating_sub(target_ring);
        if drop <= 128 {
            return false;
        }
        let old_start = self.rd;
        let new_start = (self.rd + drop) & RING_MASK;
        for k in 0..128 {
            let u = (k as f64) / 128.0;
            let w = (0.5 * (1.0 - (PI * u).cos())) as f32;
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

    fn update_pi_tracker(&mut self, queued_mid: f64, transient_recovery: bool) {
        if self.dev_sr <= 0 {
            return;
        }
        let live_q_ms = (queued_mid * 1000.0) / (self.dev_sr as f64);
        self.measured_queue_ms = if self.measured_queue_ms <= 0.01 {
            live_q_ms
        } else {
            self.measured_queue_ms * 0.85 + live_q_ms * 0.15
        };
        let center = self.center_target_frames();
        let err = queued_mid - center;
        self.err_ema = self.err_ema * 0.994 + err * 0.006;
        if transient_recovery {
            return;
        }
        if self.warmup_ticks < 40 {
            self.warmup_ticks += 1;
            return;
        }
        // Ignore ±0.55 * period quantization sawtooth (~±5.5ms) while giving integrator headroom above ±250ppm skew
        let db_mul = if self.is_bt_flag { 0.55 } else { 0.85 };
        let deadband = (self.period_frames.max(64) as f64) * db_mul;
        let ctrl_err = if self.err_ema.abs() > deadband {
            self.err_ema - deadband * self.err_ema.signum()
        } else {
            0.0
        };
        let sr_scale = 44100.0 / (self.dev_sr.max(8000) as f64);
        let (max_p, max_i, max_tot) = if self.is_bt_flag {
            (0.00014, 0.00026, 0.00035)
        } else {
            (0.00020, 0.00025, 0.00035)
        };
        let prop_trim = (ctrl_err * 0.0000030 * sr_scale).clamp(-max_p, max_p);
        let unclamped = prop_trim + self.integral_trim;
        let desired_trim = unclamped.clamp(-max_tot, max_tot);
        let slew_cap = if ctrl_err.abs() > (self.target_total_queued as f64) * 0.50 {
            6e-6
        } else {
            2e-6
        };
        let delta = (desired_trim - self.applied_trim).clamp(-slew_cap, slew_cap);
        let slew_limited = (desired_trim - (self.applied_trim + delta)).abs() > 1e-9 || unclamped.abs() > max_tot;
        let cand_i = self.integral_trim + ctrl_err * 3.5e-9 * sr_scale;
        // Anti-windup: freeze or unwind integrator when slew-limited or saturated
        if !slew_limited || cand_i.abs() < self.integral_trim.abs() {
            self.integral_trim = cand_i.clamp(-max_i, max_i);
        }
        self.applied_trim = (self.applied_trim + delta).clamp(-max_tot, max_tot);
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
            let warmed = self.warmup_ticks >= 40;
            if warmed && overran { self.diag_overruns = self.diag_overruns.saturating_add(1); }
            #[cfg(test)]
            {
                if pad < self.diag_min_pad { self.diag_min_pad = pad; }
                if pad > self.diag_max_pad { self.diag_max_pad = pad; }
            }

            // Protect against hardware underrun both during idle keepalive and active stalls
            let projected_pad = pad + (self.fill.min(free as usize) as u32);
            let pad_before_ring = if self.fill == 0 && pad < self.idle_floor_frames {
                free.min(self.target_cushion_frames.saturating_sub(pad))
            } else if src_frames > 0 && pad < (self.idle_floor_frames / 2).max(64) && projected_pad < self.idle_floor_frames {
                free.min(self.target_cushion_frames.saturating_sub(projected_pad))
            } else {
                0
            };
            if self.warmup_ticks >= 40 && pad_before_ring > 0 && src_frames > 0 {
                self.diag_underruns = self.diag_underruns.saturating_add(1);
                if pad == 0 {
                    self.diag_pad_zero = self.diag_pad_zero.saturating_add(1);
                }
            }
            if pad_before_ring > 0 && self.last_out_l.abs().max(self.last_out_r.abs()) > 1e-4 {
                self.fade_in_gain = 0.0;
            }
            // Cap WASAPI buffer fill slightly above setpoint so A2DP burstiness never pins error positive
            let wasapi_cap = self.target_total_queued.saturating_add(self.period_frames).min(buf_frames);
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
                    self.last_out_l *= 0.985;
                    self.last_out_r *= 0.985;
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
                        self.fade_in_gain = (self.fade_in_gain + (1.0 / 320.0)).min(1.0);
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
                #[cfg(test)]
                if src_frames > 0 {
                    for k in 0..(total_write as usize) {
                        let v = self.scratch[k * 2];
                        let d = (v - self.diag_prev_out_l).abs();
                        if d > self.diag_max_step { self.diag_max_step = d; }
                        self.diag_prev_out_l = v;
                    }
                }
                if render.ReleaseBuffer(total_write, 0).is_err() {
                    self.stream_lost = true;
                    self.close();
                    return;
                }
            }

            // Update live queue fill using symmetric sawtooth midpoint (zero +0.5*period bias!)
            if src_frames > 0 && self.dev_sr > 0 {
                let queued_mid = (pad as f64) + (total_write as f64) * 0.5 + (self.fill as f64);
                self.update_pi_tracker(queued_mid, overran || pad_before_ring > 0);
                let ppm = self.drift_ppm();
                if ppm < self.diag_drift_min { self.diag_drift_min = ppm; }
                if ppm > self.diag_drift_max { self.diag_drift_max = ppm; }
                #[cfg(test)]
                {
                    let dj = (ppm - self.diag_prev_drift).abs();
                    if dj > self.diag_max_drift_jump { self.diag_max_drift_jump = dj; }
                    self.diag_prev_drift = ppm;
                }
            }
        }
    }

    fn close(&mut self) {
        self.open_ok = false;
        if let Some(ref opened) = self.stream {
            if self.stream_started {
                unsafe { let _ = opened.client.Stop(); }
            }
        }
        self.stream_started = false;
        self.stream = None;
        self.fill = 0;
        self.rd = 0;
        self.wr = 0;
        self.err_ema = 0.0;
        self.integral_trim = 0.0;
        self.applied_trim = 0.0;
        self.warmup_ticks = 0;
    }

    fn service_if_low(&mut self) {
        let low = {
            let Some(ref opened) = self.stream else {
                return;
            };
            unsafe {
                match opened.client.GetCurrentPadding() {
                    Ok(pad) => pad < self.idle_floor_frames,
                    Err(_) => true,
                }
            }
        };
        if low {
            self.push_and_drain(&[], 0);
        }
    }
}

/// Artifact-free cubic-Hermite output resampler for master timing devices whose native
/// mix rate differs from TARGET_SAMPLE_RATE (e.g., 44.1 kHz BT-only primary mode),
/// avoiding Windows AUTOCONVERTPCM quality degradation.
struct MasterResampler {
    dev_sr: i32,
    ratio: f64,
    pos: f64,
    hl0: f32,
    hl1: f32,
    hl2: f32,
    hl3: f32,
    hr0: f32,
    hr1: f32,
    hr2: f32,
    hr3: f32,
    out_fifo: Vec<f32>,
    out_rd_frames: usize,
}

impl MasterResampler {
    fn new(dev_sr: i32) -> Self {
        let sr = dev_sr.max(8000);
        Self {
            dev_sr: sr,
            ratio: (TARGET_SAMPLE_RATE as f64) / (sr as f64),
            pos: 0.0,
            hl0: 0.0,
            hl1: 0.0,
            hl2: 0.0,
            hl3: 0.0,
            hr0: 0.0,
            hr1: 0.0,
            hr2: 0.0,
            hr3: 0.0,
            out_fifo: Vec::with_capacity(4096),
            out_rd_frames: 0,
        }
    }

    fn needs_resample(&self) -> bool {
        self.dev_sr != TARGET_SAMPLE_RATE
    }

    fn queued_dev_frames(&self) -> usize {
        (self.out_fifo.len() / 2).saturating_sub(self.out_rd_frames)
    }

    fn src_frames_for_dev(&self, dev_frames: usize) -> usize {
        if !self.needs_resample() {
            return dev_frames;
        }
        let deficit = dev_frames.saturating_sub(self.queued_dev_frames());
        if deficit == 0 {
            return 0;
        }
        ((deficit as f64) * self.ratio + 3.0).ceil().clamp(1.0, 2048.0) as usize
    }

    fn push_48k(&mut self, src: &[f32], src_frames: usize) {
        if src_frames == 0 {
            return;
        }
        if !self.needs_resample() {
            self.out_fifo.extend_from_slice(&src[..src_frames * 2]);
            return;
        }
        let limit = (src_frames as f64) - 2.0;
        while self.pos < limit {
            let i_base = self.pos.floor() as isize;
            let t = (self.pos - (i_base as f64)) as f32;
            let sl = SyncedEndpointOutput::cubic_hermite(
                SyncedEndpointOutput::pick_hist(src, i_base - 1, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                SyncedEndpointOutput::pick_hist(src, i_base, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                SyncedEndpointOutput::pick_hist(src, i_base + 1, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                SyncedEndpointOutput::pick_hist(src, i_base + 2, 0, self.hl0, self.hl1, self.hl2, self.hl3),
                t,
            );
            let sr = SyncedEndpointOutput::cubic_hermite(
                SyncedEndpointOutput::pick_hist(src, i_base - 1, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                SyncedEndpointOutput::pick_hist(src, i_base, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                SyncedEndpointOutput::pick_hist(src, i_base + 1, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                SyncedEndpointOutput::pick_hist(src, i_base + 2, 1, self.hr0, self.hr1, self.hr2, self.hr3),
                t,
            );
            self.out_fifo.push(if sl.is_finite() { sl } else { 0.0 });
            self.out_fifo.push(if sr.is_finite() { sr } else { 0.0 });
            self.pos += self.ratio;
        }
        self.pos -= src_frames as f64;
        if self.pos < -3.0 {
            self.pos = -2.0;
        }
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

    fn take_dev_slice(&mut self, max_frames: usize) -> &[f32] {
        let avail = self.queued_dev_frames().min(max_frames);
        let start = self.out_rd_frames * 2;
        let end = start + avail * 2;
        &self.out_fifo[start..end]
    }

    fn consume_dev(&mut self, frames: usize) {
        self.out_rd_frames += frames;
        let total = self.out_fifo.len() / 2;
        if self.out_rd_frames >= total {
            self.out_fifo.clear();
            self.out_rd_frames = 0;
        } else if self.out_rd_frames >= 1024 {
            let start = self.out_rd_frames * 2;
            self.out_fifo.drain(..start);
            self.out_rd_frames = 0;
        }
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
    let is_trim = dev_id.len() >= 13 && dev_id.as_bytes()[..13].eq_ignore_ascii_case(b"mobile_trim::");
    let is_mob = !is_trim && (is_mobile_meta_key(dev_id) || is_mobile_device_id(dev_id));
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(dev_id))
        .map(|(_, &v)| {
            if is_trim {
                v.clamp(-250.0, 250.0)
            } else if is_mob {
                v.clamp(0.0, 550.0)
            } else {
                v.clamp(0.0, 450.0)
            }
        })
}

fn compute_live_cap_bt_floor_ms(
    s: &AppSettings,
    cap_id: &str,
    cap_is_bt: bool,
    target_ring_fill_frames: usize,
) -> f64 {
    if !cap_is_bt || cap_id.is_empty() {
        return 0.0;
    }
    let Some(cal_ms) = lookup_calibrated_offset(&s.calibrated_device_offsets_ms, cap_id) else {
        return 0.0;
    };
    // Windows sends audio straight to the default BT device at t=0, while A2DP loopback taps
    // slightly later (~20 ms OS loopback buffer) plus CenterStage's capture ring.
    // Subtract both so wired/laptop speakers arrive at the exact same millisecond as BT.
    let cap_ring_ms = (target_ring_fill_frames as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
    (cal_ms - 20.0 - cap_ring_ms).clamp(0.0, 450.0)
}

/// Returns `Some(bt_device_id)` when Live loopback mode should route Windows system audio to
/// the slowest full-range Bluetooth speaker FIRST (and delay wired/faster BT speakers to match),
/// and `None` when BT only serves specialized surround/sub/center roles (where sending full Windows
/// stereo straight to BT would pollute isolated channels).
fn bt_first_live_default_target(
    s: &AppSettings,
    targets: &[ResolvedSpeakerTarget],
) -> Option<String> {
    if !s.auto_sync_enabled {
        return None;
    }
    let has_fast_wired = targets.iter().any(|t| !t.is_bluetooth && !t.is_mobile_dev());
    let mut bt_ids: Vec<String> = Vec::new();
    for t in targets {
        if t.is_bluetooth
            && !t.device_id.is_empty()
            && !bt_ids.iter().any(|id| id.eq_ignore_ascii_case(&t.device_id))
        {
            bt_ids.push(t.device_id.clone());
        }
    }
    // Only safe when a BT endpoint exclusively carries full-range roles (MonoAll / MirrorAll / FrontLR)
    let mut full_range_cands: Vec<(String, i64, usize)> = Vec::new();
    for (idx, bt_id) in bt_ids.into_iter().enumerate() {
        let mut has_full_range = false;
        let mut has_isolated_role = false;
        for t in targets.iter().filter(|t| t.device_id.eq_ignore_ascii_case(&bt_id)) {
            match t.role {
                SpeakerRole::MonoAll | SpeakerRole::MirrorAll | SpeakerRole::FrontLR => {
                    has_full_range = true;
                }
                _ => {
                    has_isolated_role = true;
                }
            }
        }
        if has_full_range && !has_isolated_role {
            let cal_tenths = lookup_calibrated_offset(&s.calibrated_device_offsets_ms, &bt_id)
                .map(|ms| (ms * 10.0).round() as i64)
                .unwrap_or(0);
            full_range_cands.push((bt_id, cal_tenths, idx));
        }
    }
    if full_range_cands.is_empty() || (!has_fast_wired && full_range_cands.len() < 2) {
        return None;
    }
    // Pick the SLOWEST Bluetooth speaker (highest calibrated offset ms); break ties by target order
    full_range_cands
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)))
        .map(|(id, _, _)| id)
}

/// Builds actionable live-loopback warning text when Windows direct output either leaks the opposite
/// channel into an isolated speaker (e.g. `FrontRight` / `Center` without Virtual Master Bridge)
/// or hits a fast wired speaker before Bluetooth.
#[allow(clippy::too_many_arguments)]
pub fn build_live_loopback_isolation_note(
    is_loopback: bool,
    virtual_bridge_active: bool,
    virtual_bridge_installed: bool,
    cap_id: &str,
    cap_name: &str,
    cap_is_bt: bool,
    targets: &[ResolvedSpeakerTarget],
    primary_device_id: &str,
    any_bt_active: bool,
    bt_default_tip_name: &str,
) -> String {
    if !is_loopback || virtual_bridge_active || cap_id.is_empty() {
        return String::new();
    }
    let cap_targets: Vec<&ResolvedSpeakerTarget> = targets
        .iter()
        .filter(|t| t.device_id.eq_ignore_ascii_case(cap_id))
        .collect();
    let cap_has_full_range = cap_targets.iter().any(|t| {
        matches!(t.role, SpeakerRole::MonoAll | SpeakerRole::MirrorAll)
            || (t.role == SpeakerRole::FrontLR && t.output_bus == OutputBus::Both)
    }) || (cap_targets.iter().any(|t| t.role == SpeakerRole::FrontLeft)
        && cap_targets.iter().any(|t| t.role == SpeakerRole::FrontRight));
    let cap_is_isolated_only = !cap_targets.is_empty() && !cap_has_full_range;

    if cap_is_isolated_only {
        if virtual_bridge_installed {
            return format!(
                "Browser Audio Note: Windows sends full Stereo to \"{cap_name}\", so opposite L/R can leak in browsers. Click Enable Virtual Master or use Cinema 5.1 for 0% leak."
            );
        }
        return format!(
            "Browser Audio Note: Windows plays full Stereo directly to \"{cap_name}\", so ~25% of Left can leak there in YouTube/Chrome. For 0% leak: use Cinema 5.1, put your laptop speaker on L+R and {cap_name} on Center, or install VB-Cable."
        );
    }

    if !cap_is_bt
        && any_bt_active
        && cap_targets.iter().any(|tg| {
            !tg.is_bluetooth && !tg.is_mobile_dev() && !tg.device_id.eq_ignore_ascii_case(primary_device_id)
        })
    {
        let has_full_range_bt = targets.iter().any(|t| {
            t.is_bluetooth
                && matches!(
                    t.role,
                    SpeakerRole::MonoAll | SpeakerRole::MirrorAll | SpeakerRole::FrontLR
                )
        });
        if has_full_range_bt {
            return format!(
                "BT-first sync tip: Windows is playing to \"{cap_name}\" first, so Bluetooth lags behind it. Click Sound Output and pick \"{bt_default_tip_name}\" so audio hits Bluetooth FIRST and CenterStage delays your laptop speaker to match — or use 5.1 / Media!"
            );
        }
        return format!(
            "5.1 browser sync tip: Windows plays directly to \"{cap_name}\" ~300 ms before Bluetooth Rear/Sub. Use Cinema 5.1 (built-in player) or enable VB-Cable Virtual Master for 0 ms sync across all 5.1 speakers."
        );
    }
    String::new()
}

pub fn is_mobile_meta_key(k: &str) -> bool {
    let low = k.to_ascii_lowercase();
    low.starts_with("mobile_hw::")
        || low.starts_with("mobile_cal_ol::")
        || low.starts_with("mobile_trim::")
}

fn mobile_meta_key(prefix: &str, device_id: &str) -> String {
    format!("{prefix}::{device_id}")
}

/// Computes end-to-end effective latency (ms) for any connected mobile phone/tablet.
/// Uses calibrated hardware baseline (`mobile_hw::`) + live browser/network queue (`live_transport_buf_ms`),
/// automatically tracks OS audio HAL changes (`FastMixer` vs `DeepBuffer` or USB vs Wi-Fi),
/// falls back cleanly for uncalibrated devices, and adds user manual fine-tune (`mobile_trim::`).
fn compute_mobile_path_ms(s: &AppSettings, mb: &MobileBridge, dev_id: &str) -> f64 {
    let trim = lookup_calibrated_offset(
        &s.calibrated_device_offsets_ms,
        &mobile_meta_key("mobile_trim", dev_id),
    )
    .unwrap_or(0.0)
    .clamp(-250.0, 250.0);
    let live_buf = mb.live_transport_buf_ms(dev_id);
    let cur_ol = mb.output_lat_ms(dev_id);

    if let Some(cal_hw) = lookup_calibrated_offset(
        &s.calibrated_device_offsets_ms,
        &mobile_meta_key("mobile_hw", dev_id),
    ) {
        let mut hw = cal_hw;
        if let Some(cal_ol) = lookup_calibrated_offset(
            &s.calibrated_device_offsets_ms,
            &mobile_meta_key("mobile_cal_ol", dev_id),
        ) {
            if (cur_ol - cal_ol).abs() >= 45.0 {
                hw = (hw + (cur_ol - cal_ol)).clamp(15.0, 480.0);
            }
        }
        return (hw + live_buf + trim).max(15.0);
    }

    if let Some(legacy_total) = lookup_calibrated_offset(&s.calibrated_device_offsets_ms, dev_id) {
        return (legacy_total + trim).max(15.0);
    }

    (mb.estimated_path_ms(dev_id) + trim).max(15.0)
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
    // If at least one Bluetooth speaker is calibrated on this PC, never treat another BT speaker
    // as 0 ms wired speed (which would add +300..400 ms delay on top of its real BT hardware!).
    if ep.is_bluetooth && !calibrated_offsets.is_empty() {
        let mut vals: Vec<f64> = calibrated_offsets
            .iter()
            .filter(|(k, &v)| !is_mobile_meta_key(k) && !is_mobile_device_id(k) && (55.0..=450.0).contains(&v))
            .map(|(_, &v)| v.clamp(0.0, 450.0))
            .collect();
        if !vals.is_empty() {
            vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            return (vals[vals.len() / 2], false);
        }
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

#[derive(Clone, Debug)]
pub struct ResolvedSpeakerTarget {
    pub device_id: String,
    pub device_name: String,
    pub role: SpeakerRole,
    pub output_bus: OutputBus,
    pub is_bluetooth: bool,
}

impl ResolvedSpeakerTarget {
    pub fn is_mobile_dev(&self) -> bool {
        is_mobile_device_id(&self.device_id)
    }
}

#[inline]
pub fn apply_output_bus(bus: OutputBus, sig_l: f32, sig_r: f32) -> (f32, f32) {
    match bus {
        OutputBus::Both => (sig_l, sig_r),
        OutputBus::Left => {
            let m = if (sig_l - sig_r).abs() < 1e-6 {
                sig_l
            } else {
                0.5 * (sig_l + sig_r)
            };
            (m, 0.0)
        }
        OutputBus::Right => {
            let m = if (sig_l - sig_r).abs() < 1e-6 {
                sig_r
            } else {
                0.5 * (sig_l + sig_r)
            };
            (0.0, m)
        }
    }
}

/// Groups multiple `(role, output_bus)` bindings targeting the same physical WASAPI device ID
/// so Windows opens only ONE stream per physical speaker while routing every assigned channel cleanly.
fn group_targets_by_device(targets: &[ResolvedSpeakerTarget]) -> Vec<(ResolvedSpeakerTarget, Vec<(SpeakerRole, OutputBus)>)> {
    let mut grouped: Vec<(ResolvedSpeakerTarget, Vec<(SpeakerRole, OutputBus)>)> = Vec::new();
    for t in targets {
        if let Some((_, binds)) = grouped
            .iter_mut()
            .find(|(rep, _)| rep.device_id.eq_ignore_ascii_case(&t.device_id))
        {
            if !binds.iter().any(|&(r, b)| r == t.role && b == t.output_bus) {
                binds.push((t.role, t.output_bus));
            }
        } else {
            grouped.push((t.clone(), vec![(t.role, t.output_bus)]));
        }
    }
    grouped
}

/// Selects the strongest acoustic chirp reference speaker for mic calibration:
/// prefers the built-in laptop speaker (`!is_bluetooth && is_laptop_hint`) over 3.5mm
/// headphones/earphones on the desk so mic chirps stay high-SNR.
fn pick_calibration_master_index(
    grouped: &[(ResolvedSpeakerTarget, Vec<(SpeakerRole, OutputBus)>)],
    devs: &[AudioDeviceInfo],
) -> usize {
    grouped
        .iter()
        .position(|(t, _)| {
            !t.is_bluetooth
                && !t.is_mobile_dev()
                && devs
                    .iter()
                    .any(|d| d.id.eq_ignore_ascii_case(&t.device_id) && d.is_laptop_hint)
        })
        .or_else(|| grouped.iter().position(|(t, _)| !t.is_bluetooth && !t.is_mobile_dev()))
        .or_else(|| grouped.iter().position(|(t, _)| !t.is_mobile_dev()))
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct SetupPreviewTiming {
    pub device_name: String,
    #[allow(dead_code)]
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

fn profile_endpoint_rank(d: &AudioDeviceInfo) -> u8 {
    let clean = is_clean_render_speaker(d) as u8;
    let a2dp = d.bt_profile.contains("A2DP") as u8;
    let act = d.is_active() as u8;
    act * 8 + clean * 4 + a2dp * 2
}

fn resolve_pick_endpoint(
    devs: &[AudioDeviceInfo],
    pick: &ConfiguredSpeakerPick,
    skip_used: Option<&[ResolvedSpeakerTarget]>,
) -> Option<AudioDeviceInfo> {
    let not_used = |id: &str| -> bool {
        skip_used.map_or(true, |list| !list.iter().any(|t| t.device_id.eq_ignore_ascii_case(id)))
    };
    if pick.is_mobile_dev() {
        return devs
            .iter()
            .find(|d| d.flow == "render" && d.is_active() && d.is_mobile && d.id.eq_ignore_ascii_case(&pick.device_id) && not_used(&d.id))
            .or_else(|| {
                devs.iter().find(|d| {
                    d.flow == "render"
                        && d.is_active()
                        && d.is_mobile
                        && names_match_dev(&d.name, &pick.device_name)
                        && not_used(&d.id)
                })
            })
            .cloned();
    }
    let clean_bt_ok = |d: &AudioDeviceInfo| -> bool {
        !pick.is_bluetooth || (is_clean_render_speaker(d) && !d.bt_profile.contains("HFP"))
    };
    let by_id = find_by_id(devs, &pick.device_id, Some("render")).filter(|d| d.is_active());
    // If saved endpoint ID is HFP/hands-free while an active A2DP Stereo endpoint exists for the same BT hardware, upgrade to A2DP
    let id_is_clean_a2dp = by_id
        .as_ref()
        .map_or(false, |d| clean_bt_ok(d));
    if id_is_clean_a2dp {
        return by_id.filter(|d| not_used(&d.id));
    }
    let saved_ctr = by_id.as_ref().map(|d| d.container_id.as_str()).unwrap_or("");
    if !saved_ctr.is_empty() {
        if let Some(d) = devs
            .iter()
            .filter(|d| {
                d.flow == "render"
                    && d.is_active()
                    && clean_bt_ok(d)
                    && !d.container_id.is_empty()
                    && d.container_id.eq_ignore_ascii_case(saved_ctr)
                    && not_used(&d.id)
            })
            .max_by_key(|d| profile_endpoint_rank(d))
            .cloned()
        {
            return Some(d);
        }
    }
    if !pick.bt_mac.is_empty() {
        if let Some(d) = devs
            .iter()
            .filter(|d| {
                d.flow == "render"
                    && d.is_active()
                    && clean_bt_ok(d)
                    && !d.bt_mac.is_empty()
                    && d.bt_mac.eq_ignore_ascii_case(&pick.bt_mac)
                    && not_used(&d.id)
            })
            .max_by_key(|d| profile_endpoint_rank(d))
            .cloned()
        {
            return Some(d);
        }
    }
    devs.iter()
        .filter(|d| {
            d.flow == "render"
                && d.is_active()
                && (!pick.is_bluetooth || (d.is_bluetooth && clean_bt_ok(d)))
                && (names_match_dev(&d.name, &pick.device_name)
                    || names_match_dev(&d.interface_name, &pick.device_name))
                && not_used(&d.id)
        })
        .max_by_key(|d| profile_endpoint_rank(d))
        .cloned()
}

fn resolve_targets_from_settings(
    s: &AppSettings,
    devs: &[AudioDeviceInfo],
    solo_dev_id: &str,
) -> (ResolvedEndpoints, Vec<ResolvedSpeakerTarget>) {
    let ep = ResolvedEndpoints::default();
    let mut ep = ep;
    let virtual_cable = detect_virtual_bridge_cable(devs);
    ep.virtual_bridge_installed = virtual_cable.is_some();
    ep.virtual_bridge_driver = virtual_cable
        .as_ref()
        .map(|c| c.driver_label.clone())
        .unwrap_or_default();
    let mut targets: Vec<ResolvedSpeakerTarget> = Vec::new();

    let already_used = |list: &[ResolvedSpeakerTarget], id: &str| -> bool {
        list.iter().any(|t| t.device_id.eq_ignore_ascii_case(id))
    };
    let already_used_pair = |list: &[ResolvedSpeakerTarget], id: &str, role: SpeakerRole, bus: OutputBus| -> bool {
        list.iter()
            .any(|t| t.device_id.eq_ignore_ascii_case(id) && t.role == role && t.output_bus == bus)
    };

    let force_mono = s.layout_profile == LayoutProfile::CombineAllMono;

    if !s.configured_speakers.is_empty() {
        for pick in &s.configured_speakers {
            let eff_role = if force_mono { SpeakerRole::MonoAll } else { pick.role };
            let eff_bus = if force_mono { OutputBus::Both } else { pick.output_bus };
            let role_enabled = match eff_role {
                SpeakerRole::SideLeft
                | SpeakerRole::SideRight
                | SpeakerRole::RearLeft
                | SpeakerRole::RearRight => s.enable_rear,
                SpeakerRole::Subwoofer => s.enable_woofer,
                _ => true,
            };
            if !role_enabled {
                continue;
            }
            // Allow multiple distinct (role, output_bus) bindings onto the same physical device ID
            // while keeping skip_used guards for fuzzy name/MAC fallbacks.
            let dev_opt = resolve_pick_endpoint(devs, pick, None)
                .filter(|d| !already_used_pair(&targets, &d.id, eff_role, eff_bus));
            if let Some(d) = dev_opt {
                targets.push(ResolvedSpeakerTarget {
                    device_id: d.id,
                    device_name: d.name,
                    role: eff_role,
                    output_bus: eff_bus,
                    is_bluetooth: d.is_bluetooth,
                });
            }
        }
        // Strip legacy/redundant FrontLR if explicit split FrontLeft/FrontRight also exist on the same device
        let split_front_devs: Vec<String> = targets
            .iter()
            .filter(|t| matches!(t.role, SpeakerRole::FrontLeft | SpeakerRole::FrontRight))
            .map(|t| t.device_id.clone())
            .collect();
        if !split_front_devs.is_empty() {
            targets.retain(|t| {
                !(t.role == SpeakerRole::FrontLR
                    && split_front_devs.iter().any(|id| id.eq_ignore_ascii_case(&t.device_id)))
            });
        }

        // Include built-in Laptop Speaker ONLY when enabled in Configure Device and not overridden
        // by an explicit non-laptop speaker (e.g. BT SPEAKER in the Center slot from Profile Picker).
        if s.enable_laptop_speaker {
            let want_role = if force_mono {
                SpeakerRole::MonoAll
            } else {
                s.laptop_speaker_role
            };
            let explicit_non_laptop_center = !s.center_device_id.is_empty()
                && find_by_id(devs, &s.center_device_id, Some("render"))
                    .map_or(false, |d| d.is_bluetooth || !d.is_laptop_hint);
            let center_already_assigned_elsewhere = want_role == SpeakerRole::Center
                && targets.iter().any(|t| t.role == SpeakerRole::Center);
            let center_dev = if explicit_non_laptop_center || center_already_assigned_elsewhere {
                None
            } else if !s.center_device_id.is_empty() {
                find_by_id(devs, &s.center_device_id, Some("render"))
                    .filter(|d| !d.is_bluetooth && !already_used(&targets, &d.id))
                    .or_else(|| {
                        find_by_hint(devs, "render", |d| {
                            is_clean_render_speaker(d)
                                && d.is_laptop_hint
                                && !d.is_bluetooth
                                && !already_used(&targets, &d.id)
                        })
                    })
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
                    role: want_role,
                    output_bus: OutputBus::Both,
                    is_bluetooth: d.is_bluetooth,
                });
            }
        }
    } else if force_mono {
        // Combine All (Mono) with no explicit picks: route identical synchronized mono to EVERY active clean speaker
        for d in devs.iter().filter(|d| d.flow == "render" && is_clean_render_speaker(d)) {
            if d.is_bluetooth && d.bt_profile.contains("HFP") {
                continue;
            }
            if !s.enable_laptop_speaker && d.is_laptop_hint && !d.is_bluetooth {
                continue;
            }
            if !already_used(&targets, &d.id) {
                targets.push(ResolvedSpeakerTarget {
                    device_id: d.id.clone(),
                    device_name: d.name.clone(),
                    role: SpeakerRole::MonoAll,
                    output_bus: OutputBus::Both,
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
                output_bus: OutputBus::Both,
                is_bluetooth: d.is_bluetooth,
            });
        }

        if s.enable_laptop_speaker {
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
                    role: s.laptop_speaker_role,
                    output_bus: OutputBus::Both,
                    is_bluetooth: d.is_bluetooth,
                });
            }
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
                        output_bus: OutputBus::Both,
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
                        output_bus: OutputBus::Both,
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
                        output_bus: OutputBus::Both,
                        is_bluetooth: d.is_bluetooth,
                    });
                }
            }
        }
    }

    // When testing a single speaker via ▶ Test, isolate strictly to that device so other saved
    // Bluetooth endpoints never steal the Windows Bluetooth A2DP stream slot and silence it.
    if !solo_dev_id.is_empty() {
        let solo_existing = targets
            .iter()
            .find(|t| t.device_id.eq_ignore_ascii_case(solo_dev_id))
            .cloned();
        if let Some(t) = solo_existing {
            targets = vec![t];
        } else if let Some(d) = find_by_id(devs, solo_dev_id, Some("render")) {
            targets = vec![ResolvedSpeakerTarget {
                device_id: d.id,
                device_name: d.name,
                role: SpeakerRole::FrontLR,
                output_bus: OutputBus::Both,
                is_bluetooth: d.is_bluetooth,
            }];
        }
    }

    // Strict Sub/LFE safety guard: when strict_sub_only is ON, never mix full-range song roles onto the exact same
    // (device, bus) dedicated to Subwoofer — guarantees pure acoustic resonance ("bom bom" bass only).
    if s.strict_sub_only {
        let sub_buses: Vec<(String, OutputBus)> = targets
            .iter()
            .filter(|t| t.role == SpeakerRole::Subwoofer)
            .map(|t| (t.device_id.clone(), t.output_bus))
            .collect();
        if !sub_buses.is_empty() {
            targets.retain(|t| {
                if t.role == SpeakerRole::Subwoofer {
                    return true;
                }
                let is_full_range = matches!(
                    t.role,
                    SpeakerRole::FrontLR
                        | SpeakerRole::FrontLeft
                        | SpeakerRole::FrontRight
                        | SpeakerRole::Center
                        | SpeakerRole::MonoAll
                        | SpeakerRole::MirrorAll
                );
                if !is_full_range {
                    return true;
                }
                !sub_buses.iter().any(|(sub_id, sub_bus)| {
                    sub_id.eq_ignore_ascii_case(&t.device_id)
                        && (*sub_bus == OutputBus::Both
                            || t.output_bus == OutputBus::Both
                            || *sub_bus == t.output_bus)
                })
            });
        }
    }

    // Populate primary scalar endpoints cleanly for UI stages and telemetry compatibility
    // (Skip WASAPI scalar rear/woofer slots for virtual mobile endpoints so extra_slots handles them cleanly.)
    for t in &targets {
        if t.is_mobile_dev() {
            continue;
        }
        match t.role {
            SpeakerRole::FrontLR
            | SpeakerRole::FrontLeft
            | SpeakerRole::FrontRight
            | SpeakerRole::MonoAll
            | SpeakerRole::MirrorAll
                if ep.ext_id.is_empty() =>
            {
                ep.ext_id = t.device_id.clone();
                ep.ext_name = t.device_name.clone();
            }
            SpeakerRole::Center if ep.lap_id.is_empty() => {
                ep.lap_id = t.device_id.clone();
                ep.lap_name = t.device_name.clone();
            }
            SpeakerRole::RearLeft | SpeakerRole::SideLeft if ep.rear_id.is_empty() => {
                ep.rear_id = t.device_id.clone();
                ep.rear_name = t.device_name.clone();
            }
            SpeakerRole::RearRight | SpeakerRole::SideRight if ep.rear_right_id.is_empty() => {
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
            ep.cap_id = cap.id.clone();
            ep.cap_name = if cap.flow == "render" {
                format!("{} (Loopback)", cap.name)
            } else {
                cap.name.clone()
            };
            ep.virtual_bridge_active = is_virtual_audio_bridge_candidate(&cap.name.to_lowercase());
        }
    }
    if ep.cap_id.is_empty() && s.virtual_master_output {
        if let Some(ref cable) = virtual_cable {
            ep.cap_id = cable.render_id.clone();
            ep.cap_name = format!("{} (Virtual Master)", cable.render_name);
            ep.virtual_bridge_active = true;
        } else {
            ep.virtual_bridge_warning = "Virtual Master Output Bridge is enabled, but no signed virtual cable (e.g. VB-Audio Virtual Cable) was detected — running standard zero-driver Live mode.".to_string();
        }
    }
    // Auto capture fallback: prefer Windows default if it is a Bluetooth speaker (captures system/browser audio
    // even when a newly paired headset auto-took Windows Default, and lets CenterStage align wired speakers to match!),
    // else wired Front loopback -> Windows default render -> active BT/render target.
    if ep.cap_id.is_empty() {
        if let Some(def_bt) = find_by_hint(devs, "render", |d| {
            d.is_default && d.is_bluetooth && is_clean_render_speaker(d)
        }) {
            ep.cap_id = def_bt.id;
            ep.cap_name = format!("{} (Loopback)", def_bt.name);
        }
    }
    if ep.cap_id.is_empty() {
        if let Some(wired_front) = targets.iter().find(|t| {
            !t.is_bluetooth
                && !t.is_mobile_dev()
                && matches!(
                    t.role,
                    SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight | SpeakerRole::MirrorAll
                )
        }) {
            ep.cap_id = wired_front.device_id.clone();
            ep.cap_name = format!("{} (Loopback)", wired_front.device_name);
        } else if let Some(def_r) = find_by_hint(devs, "render", |d| d.is_default && is_clean_render_speaker(d) && !d.is_mobile)
            .or_else(|| find_by_hint(devs, "render", |d| d.is_default && !d.is_mobile))
        {
            ep.cap_id = def_r.id;
            ep.cap_name = format!("{} (Loopback)", def_r.name);
        } else if let Some(t_non_lap) = targets.iter().find(|t| !t.is_mobile_dev() && !t.device_id.eq_ignore_ascii_case(&ep.lap_id)) {
            ep.cap_id = t_non_lap.device_id.clone();
            ep.cap_name = format!("{} (Loopback)", t_non_lap.device_name);
        } else if let Some(t_any) = targets.iter().find(|t| !t.is_mobile_dev()) {
            ep.cap_id = t_any.device_id.clone();
            ep.cap_name = format!("{} (Loopback)", t_any.device_name);
        } else if let Some(any_r) = find_by_hint(devs, "render", |d| is_clean_render_speaker(d) && !d.is_mobile)
            .or_else(|| find_by_hint(devs, "render", |d| !d.is_mobile))
        {
            ep.cap_id = any_r.id;
            ep.cap_name = format!("{} (Loopback)", any_r.name);
        }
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
        let dev_opt = resolve_pick_endpoint(devs, pick, None);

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
            let dev_is_mob = dev_opt.as_ref().map_or(false, |d| d.is_mobile);
            if dev_is_mob {
                let trim = lookup_calibrated_offset(
                    &s.calibrated_device_offsets_ms,
                    &mobile_meta_key("mobile_trim", &dev_id),
                )
                .unwrap_or(0.0)
                .clamp(-250.0, 250.0);
                let live_est = dev_opt
                    .as_ref()
                    .map(|d| d.default_period_ms)
                    .filter(|&v| v > 25.0)
                    .unwrap_or(185.0);
                let total = if let Some(cal_hw) = lookup_calibrated_offset(
                    &s.calibrated_device_offsets_ms,
                    &mobile_meta_key("mobile_hw", &dev_id),
                ) {
                    (cal_hw + 65.0 + trim).max(15.0)
                } else if let Some(legacy) =
                    lookup_calibrated_offset(&s.calibrated_device_offsets_ms, &dev_id)
                {
                    (legacy + trim).max(15.0)
                } else {
                    (live_est + trim).max(15.0)
                };
                if total > max_online_path {
                    max_online_path = total;
                }
                (total * 10.0).round() / 10.0
            } else {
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
            }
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

fn effective_woofer_cutoff_hz(s: &AppSettings) -> f64 {
    if s.strict_sub_only {
        s.woofer_crossover_hz.clamp(40.0, 105.0)
    } else {
        s.woofer_crossover_hz.clamp(40.0, 250.0)
    }
}

fn role_manual_trim_ms(s: &AppSettings, role: SpeakerRole) -> f64 {
    match role {
        SpeakerRole::FrontLR
        | SpeakerRole::FrontLeft
        | SpeakerRole::FrontRight
        | SpeakerRole::MonoAll
        | SpeakerRole::MirrorAll => s.external_delay_ms,
        SpeakerRole::Center => s.laptop_delay_ms,
        SpeakerRole::SideLeft | SpeakerRole::RearLeft => s.rear_delay_ms,
        SpeakerRole::SideRight | SpeakerRole::RearRight => s.rear_right_delay_ms,
        SpeakerRole::Subwoofer => s.woofer_delay_ms,
    }
}

fn has_split_front_speakers(targets: &[ResolvedSpeakerTarget]) -> bool {
    targets.iter().any(|t| t.role == SpeakerRole::FrontLeft)
        && targets.iter().any(|t| t.role == SpeakerRole::FrontRight)
}

#[inline]
pub fn master_volume_linear(s: &AppSettings) -> f32 {
    let v = s.master_volume.clamp(0.0, 1.25) as f32;
    if v <= 0.001 {
        0.0
    } else if v <= 1.0 {
        v.powf(1.6)
    } else {
        1.0 + (v - 1.0) * 1.6
    }
}

fn per_slot_gain_diff_mul(
    s: &AppSettings,
    role: SpeakerRole,
    device_id: &str,
    split_front: bool,
    has_dup_role: bool,
) -> f32 {
    if !has_dup_role || device_id.is_empty() {
        return 1.0;
    }
    let Some((_, &dev_db)) = s
        .device_gains_db
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(device_id))
    else {
        return 1.0;
    };
    let base_db = match role {
        SpeakerRole::FrontLR
        | SpeakerRole::FrontLeft
        | SpeakerRole::MonoAll
        | SpeakerRole::MirrorAll => s.external_gain_db,
        SpeakerRole::FrontRight => {
            if split_front {
                s.front_right_gain_db
            } else {
                s.external_gain_db
            }
        }
        SpeakerRole::Center => s.center_gain_db,
        SpeakerRole::SideLeft | SpeakerRole::RearLeft => s.rear_gain_db,
        SpeakerRole::SideRight | SpeakerRole::RearRight => s.rear_right_gain_db,
        SpeakerRole::Subwoofer => s.woofer_gain_db,
    };
    db_to_linear((dev_db - base_db).clamp(-30.0, 24.0))
}

fn role_is_enabled_unmuted_for(
    s: &AppSettings,
    role: SpeakerRole,
    master_m: bool,
    split_front: bool,
) -> bool {
    if master_m {
        return false;
    }
    match role {
        SpeakerRole::FrontLR | SpeakerRole::FrontLeft => !s.mute_external,
        SpeakerRole::FrontRight => {
            if split_front {
                !s.mute_front_right
            } else {
                !s.mute_external
            }
        }
        SpeakerRole::Center => !s.mute_laptop,
        SpeakerRole::SideLeft | SpeakerRole::RearLeft => s.enable_rear && !s.mute_rear,
        SpeakerRole::SideRight | SpeakerRole::RearRight => s.enable_rear && !s.mute_rear_right,
        SpeakerRole::Subwoofer => s.enable_woofer && !s.mute_woofer,
        SpeakerRole::MonoAll => true,
        SpeakerRole::MirrorAll => !(s.mute_external && s.mute_laptop),
    }
}

pub fn filter_targets_for_discrete_test_channel(
    targets: &[ResolvedSpeakerTarget],
    tester_playing: bool,
    ch: &str,
) -> Vec<ResolvedSpeakerTarget> {
    if !tester_playing {
        return targets.to_vec();
    }
    let matches_ch = |role: SpeakerRole| -> bool {
        match ch {
            "fl" => matches!(
                role,
                SpeakerRole::FrontLeft | SpeakerRole::FrontLR | SpeakerRole::MirrorAll | SpeakerRole::MonoAll
            ),
            "fr" => matches!(
                role,
                SpeakerRole::FrontRight | SpeakerRole::FrontLR | SpeakerRole::MirrorAll | SpeakerRole::MonoAll
            ),
            "fc" => matches!(role, SpeakerRole::Center | SpeakerRole::MirrorAll | SpeakerRole::MonoAll),
            "sl" => matches!(
                role,
                SpeakerRole::RearLeft | SpeakerRole::SideLeft | SpeakerRole::MirrorAll | SpeakerRole::MonoAll
            ),
            "sr" => matches!(
                role,
                SpeakerRole::RearRight | SpeakerRole::SideRight | SpeakerRole::MirrorAll | SpeakerRole::MonoAll
            ),
            "lfe" => matches!(role, SpeakerRole::Subwoofer | SpeakerRole::MirrorAll | SpeakerRole::MonoAll),
            "rear" => matches!(
                role,
                SpeakerRole::RearLeft
                    | SpeakerRole::RearRight
                    | SpeakerRole::SideLeft
                    | SpeakerRole::SideRight
                    | SpeakerRole::MirrorAll
                    | SpeakerRole::MonoAll
            ),
            "wired_stereo" => matches!(
                role,
                SpeakerRole::FrontLeft | SpeakerRole::FrontRight | SpeakerRole::FrontLR
            ),
            _ => true,
        }
    };
    if !matches!(ch, "fl" | "fr" | "fc" | "sl" | "sr" | "lfe" | "rear" | "wired_stereo") {
        return targets.to_vec();
    }
    let filtered: Vec<ResolvedSpeakerTarget> = targets
        .iter()
        .filter(|t| matches_ch(t.role))
        .cloned()
        .collect();
    if filtered.is_empty() {
        targets.to_vec()
    } else {
        filtered
    }
}

fn is_discrete_test_channel(ch: &str) -> bool {
    matches!(ch, "fl" | "fr" | "fc" | "sl" | "sr" | "lfe" | "rear" | "wired_stereo")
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
    adapter_blocked_bt_ids: Vec<String>,
    auto_sync: AutoSyncStatus,
    pending_calibration: Option<(BTreeMap<String, f64>, bool)>,
    test30_status: Test30sStatus,
    pending_test30: Option<Test30sAdjustment>,
    tester_playing: bool,
    tester_channel: String,
    tester_pan: f32,
    tester_volume: f32,
    solo_test_device_id: String,
    solo_test_bus: OutputBus,
}

enum AsyncRouterCmd {
    RefreshDevices,
    StartupRestoreAudio {
        render_ids: Vec<String>,
        restore_default_id: Option<String>,
    },
    UnmuteEndpoints {
        ids: Vec<String>,
        min_vol_pct: i32,
    },
    SetDefaultEndpoint {
        dev_id: String,
    },
    SetEndpointMute {
        dev_id: String,
        muted: bool,
    },
    SetEndpointVolumePct {
        key: String,
        dev_id: String,
    },
    StartEngine,
    StopEngine,
    Shutdown,
}

pub struct AudioRouter {
    shared: Arc<Mutex<SharedState>>,
    media: Arc<Mutex<MediaHolder>>,
    stop_requested: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    want_running: Arc<AtomicBool>,
    master_mute: Arc<AtomicBool>,
    devices_changed: Arc<AtomicBool>,
    ui_devices_changed: Arc<AtomicBool>,
    device_snapshot_rev: Arc<AtomicU64>,
    refresh_in_flight: Arc<AtomicBool>,
    refresh_pending: Arc<AtomicBool>,
    pending_vol_map: Arc<Mutex<BTreeMap<String, (i32, bool)>>>,
    calibration_active: Arc<AtomicBool>,
    calibration_worker_idle: Arc<AtomicBool>,
    test30_cancel: Arc<AtomicBool>,
    tester_epoch: Arc<AtomicU64>,
    media_epoch: Arc<AtomicU64>,
    bt_rear_ready: Arc<AtomicBool>,
    bt_rear_right_ready: Arc<AtomicBool>,
    bt_woofer_ready: Arc<AtomicBool>,
    saved_prev_default_render_id: Mutex<Option<String>>,
    external_audio_probe: Mutex<(Instant, String, String)>,
    engine_lifecycle_lock: Mutex<()>,
    threads: Mutex<(Option<JoinHandle<()>>, Option<JoinHandle<()>>)>,
    com_tx: Mutex<Option<Sender<AsyncRouterCmd>>>,
    com_thread: Mutex<Option<JoinHandle<()>>>,
    _device_watcher: AudioDeviceWatcher,
    mobile_bridge: Arc<MobileBridge>,
}

impl AudioRouter {
    pub fn new(initial_settings: AppSettings) -> Arc<Self> {
        let mut tel = EngineTelemetry::default();
        tel.mode = "live".to_string();
        let init_mob_en = initial_settings.mobile_bridge_enabled;
        let init_mob_port = initial_settings.mobile_bridge_port;
        let init_mob_pin = initial_settings.mobile_bridge_pin.clone();
        let state = SharedState {
            settings: initial_settings,
            mode: "live".to_string(),
            cached_devices: Vec::new(),
            _default_render_id: String::new(),
            telemetry: tel,
            pending_bt: PendingBtSnapshot::default(),
            adapter_blocked_bt_ids: Vec::new(),
            auto_sync: AutoSyncStatus::default(),
            pending_calibration: None,
            test30_status: Test30sStatus { total_sec: 30.0, phase: "idle".to_string(), phase_label: "Ready".to_string(), ..Default::default() },
            pending_test30: None,
            tester_playing: false,
            tester_channel: "none".to_string(),
            tester_pan: 0.0,
            tester_volume: 0.55,
            solo_test_device_id: String::new(),
            solo_test_bus: OutputBus::Both,
        };
        let devices_changed = Arc::new(AtomicBool::new(false));
        let ui_devices_changed = Arc::new(AtomicBool::new(false));
        let _device_watcher = AudioDeviceWatcher::start(
            Arc::clone(&devices_changed),
            Arc::clone(&ui_devices_changed),
        );
        let mb_dev_flag = Arc::clone(&devices_changed);
        let mb_ui_flag = Arc::clone(&ui_devices_changed);
        let mobile_bridge = MobileBridge::new(Some(Arc::new(move || {
            mb_dev_flag.store(true, Ordering::Relaxed);
            mb_ui_flag.store(true, Ordering::Relaxed);
        })));
        if !init_mob_pin.trim().is_empty() {
            mobile_bridge.set_pin_if_nonempty(&init_mob_pin);
        }
        if init_mob_en {
            let _ = mobile_bridge.start(init_mob_port);
        }
        let (com_tx, com_rx) = mpsc::channel();
        let router = Arc::new(Self {
            shared: Arc::new(Mutex::new(state)),
            media: Arc::new(Mutex::new(MediaHolder::default())),
            stop_requested: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            want_running: Arc::new(AtomicBool::new(false)),
            master_mute: Arc::new(AtomicBool::new(false)),
            devices_changed,
            ui_devices_changed,
            device_snapshot_rev: Arc::new(AtomicU64::new(0)),
            refresh_in_flight: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            pending_vol_map: Arc::new(Mutex::new(BTreeMap::new())),
            calibration_active: Arc::new(AtomicBool::new(false)),
            calibration_worker_idle: Arc::new(AtomicBool::new(false)),
            test30_cancel: Arc::new(AtomicBool::new(false)),
            tester_epoch: Arc::new(AtomicU64::new(0)),
            media_epoch: Arc::new(AtomicU64::new(0)),
            bt_rear_ready: Arc::new(AtomicBool::new(false)),
            bt_rear_right_ready: Arc::new(AtomicBool::new(false)),
            bt_woofer_ready: Arc::new(AtomicBool::new(false)),
            saved_prev_default_render_id: Mutex::new(None),
            external_audio_probe: Mutex::new((Instant::now() - Duration::from_secs(10), String::new(), String::new())),
            engine_lifecycle_lock: Mutex::new(()),
            threads: Mutex::new((None, None)),
            com_tx: Mutex::new(Some(com_tx)),
            com_thread: Mutex::new(None),
            _device_watcher,
            mobile_bridge,
        });
        router.refresh_devices();
        let weak = Arc::downgrade(&router);
        let h_com = thread::Builder::new()
            .name("CenterStageComWorker".to_string())
            .spawn(move || Self::run_com_worker(weak, com_rx))
            .ok();
        *router.com_thread.lock().unwrap() = h_com;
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

    pub fn get_30s_test_status(&self) -> Test30sStatus {
        self.shared.lock().unwrap().test30_status.clone()
    }

    pub fn take_pending_30s_adjustment(&self) -> Option<Test30sAdjustment> {
        self.shared.lock().unwrap().pending_test30.take()
    }

    pub fn stop_30s_test(&self) {
        self.test30_cancel.store(true, Ordering::SeqCst);
    }

    pub fn start_30s_test(self: &Arc<Self>) {
        if self.calibration_active.swap(true, Ordering::SeqCst) {
            return;
        }
        self.test30_cancel.store(false, Ordering::SeqCst);
        self.devices_changed.store(true, Ordering::Relaxed);
        let init = Test30sStatus {
            running: true,
            total_sec: 30.0,
            phase: "freq".to_string(),
            phase_label: "Preparing speakers…".to_string(),
            ..Default::default()
        };
        self.shared.lock().unwrap().test30_status = init;
        let r = Arc::clone(self);
        thread::Builder::new()
            .name("CenterStage30sTest".to_string())
            .spawn(move || {
                r.run_30s_test_worker();
            })
            .ok();
    }

    pub fn start_auto_sync(self: &Arc<Self>) {
        if self.calibration_active.swap(true, Ordering::SeqCst) {
            return;
        }
        self.devices_changed.store(true, Ordering::Relaxed);
        let init = AutoSyncStatus {
            running: true,
            completed: false,
            used_mic: false,
            needs_ear_guide: false,
            current_step: "Checking wired output delay…".to_string(),
            steps: vec![
                AutoSyncStep {
                    label: "Checking wired output delay…".to_string(),
                    detail: "Preparing speakers and queuing delay check".to_string(),
                    done: false,
                    active: true,
                },
                AutoSyncStep {
                    label: "Measuring Bluetooth delay…".to_string(),
                    detail: String::new(),
                    done: false,
                    active: false,
                },
                AutoSyncStep {
                    label: "Aligning Front, Center & Rear…".to_string(),
                    detail: String::new(),
                    done: false,
                    active: false,
                },
                AutoSyncStep {
                    label: "Locked in sync".to_string(),
                    detail: String::new(),
                    done: false,
                    active: false,
                },
            ],
            ..Default::default()
        };
        self.set_auto_sync_state(init);
        let r = Arc::clone(self);
        thread::Builder::new()
            .name("CenterStageAutoSync".to_string())
            .spawn(move || {
                r.run_auto_sync_worker();
            })
            .ok();
    }

    pub fn is_running(&self) -> bool {
        self.want_running.load(Ordering::Relaxed)
    }

    pub fn device_snapshot_revision(&self) -> u64 {
        self.device_snapshot_rev.load(Ordering::Acquire)
    }

    pub fn cached_default_render_id(&self) -> String {
        self.shared.lock().unwrap()._default_render_id.clone()
    }

    fn enqueue_com_cmd(&self, cmd: AsyncRouterCmd) {
        if let Some(ref tx) = *self.com_tx.lock().unwrap() {
            let _ = tx.send(cmd);
        }
    }

    fn run_com_worker(weak: Weak<AudioRouter>, rx: Receiver<AsyncRouterCmd>) {
        // Dedicated COM MTA thread keeps UI STA / tray threads free of synchronous WASAPI blocking.
        let _com = ComGuard::enter();
        while let Ok(cmd) = rx.recv() {
            if matches!(cmd, AsyncRouterCmd::Shutdown) {
                break;
            }
            let Some(router) = weak.upgrade() else {
                break;
            };
            match cmd {
                AsyncRouterCmd::RefreshDevices => {
                    loop {
                        router.refresh_pending.store(false, Ordering::SeqCst);
                        let _ = router.refresh_devices();
                        if !router.refresh_pending.swap(false, Ordering::SeqCst) {
                            break;
                        }
                    }
                    router.refresh_in_flight.store(false, Ordering::Release);
                    if router.refresh_pending.load(Ordering::SeqCst)
                        && !router.refresh_in_flight.swap(true, Ordering::SeqCst)
                    {
                        router.enqueue_com_cmd(AsyncRouterCmd::RefreshDevices);
                    }
                }
                AsyncRouterCmd::StartupRestoreAudio {
                    render_ids,
                    restore_default_id,
                } => {
                    if !render_ids.is_empty() {
                        let _ = crate::core_audio::restore_own_process_session_volumes(&render_ids);
                    }
                    if let Some(prev_id) = restore_default_id {
                        if !prev_id.is_empty() {
                            let cur_def = get_default_render_endpoint_id();
                            let devs = router.cached_devices();
                            let cur_is_virtual = !cur_def.is_empty()
                                && devs.iter().any(|d| {
                                    d.id.eq_ignore_ascii_case(&cur_def)
                                        && is_virtual_audio_name(&d.name.to_lowercase())
                                });
                            if cur_is_virtual && set_default_render_endpoint(&prev_id).is_ok() {
                                let _ = router.refresh_devices();
                            }
                        }
                    }
                }
                AsyncRouterCmd::UnmuteEndpoints { ids, min_vol_pct } => {
                    if !ids.is_empty() {
                        let _ = unmute_render_endpoints(&ids, min_vol_pct);
                        let _ = router.refresh_devices();
                    }
                }
                AsyncRouterCmd::SetDefaultEndpoint { dev_id } => {
                    if !dev_id.is_empty() {
                        let _ = set_default_render_endpoint(&dev_id);
                        let _ = router.refresh_devices();
                    }
                }
                AsyncRouterCmd::SetEndpointMute { dev_id, muted } => {
                    if !dev_id.is_empty()
                        && crate::core_audio::set_render_endpoint_mute(&dev_id, muted).is_ok()
                    {
                        let mut g = router.shared.lock().unwrap();
                        for d in &mut g.cached_devices {
                            if d.id.eq_ignore_ascii_case(&dev_id) {
                                d.win_muted = muted;
                            }
                        }
                        router.device_snapshot_rev.fetch_add(1, Ordering::Release);
                    }
                }
                AsyncRouterCmd::SetEndpointVolumePct { key, dev_id } => {
                    let next_req = {
                        let mut map = router.pending_vol_map.lock().unwrap();
                        map.remove(&key)
                    };
                    if let Some((pct, unmute)) = next_req {
                        if !dev_id.is_empty()
                            && crate::core_audio::set_render_endpoint_volume_pct(&dev_id, pct)
                                .is_ok()
                        {
                            if unmute {
                                let _ = crate::core_audio::set_render_endpoint_mute(&dev_id, false);
                            }
                            let mut g = router.shared.lock().unwrap();
                            for d in &mut g.cached_devices {
                                if d.id.eq_ignore_ascii_case(&dev_id) {
                                    d.win_volume_pct = pct.clamp(0, 100);
                                    if unmute {
                                        d.win_muted = false;
                                    }
                                }
                            }
                            router.device_snapshot_rev.fetch_add(1, Ordering::Release);
                        }
                    }
                }
                AsyncRouterCmd::StartEngine => {
                    router.start_engine_workers_sync();
                }
                AsyncRouterCmd::StopEngine => {
                    router.stop_engine_workers_sync();
                }
                AsyncRouterCmd::Shutdown => break,
            }
        }
    }

    pub fn refresh_devices_async(&self) {
        self.refresh_pending.store(true, Ordering::SeqCst);
        if !self.refresh_in_flight.swap(true, Ordering::SeqCst) {
            self.enqueue_com_cmd(AsyncRouterCmd::RefreshDevices);
        }
    }

    pub fn restore_startup_audio_async(
        &self,
        render_ids: Vec<String>,
        restore_default_id: Option<String>,
    ) {
        self.enqueue_com_cmd(AsyncRouterCmd::StartupRestoreAudio {
            render_ids,
            restore_default_id,
        });
    }

    pub fn unmute_render_endpoints_async(&self, ids: Vec<String>, min_vol_pct: i32) {
        if ids.is_empty() {
            return;
        }
        {
            let mut g = self.shared.lock().unwrap();
            for d in &mut g.cached_devices {
                if ids.iter().any(|id| d.id.eq_ignore_ascii_case(id)) {
                    d.win_muted = false;
                    if d.win_volume_pct < min_vol_pct {
                        d.win_volume_pct = min_vol_pct.clamp(0, 100);
                    }
                }
            }
            self.device_snapshot_rev.fetch_add(1, Ordering::Release);
        }
        self.enqueue_com_cmd(AsyncRouterCmd::UnmuteEndpoints { ids, min_vol_pct });
    }

    pub fn set_default_render_endpoint_async(&self, dev_id: String) {
        if !dev_id.is_empty() {
            self.enqueue_com_cmd(AsyncRouterCmd::SetDefaultEndpoint { dev_id });
        }
    }

    pub fn mobile_bridge(&self) -> &Arc<MobileBridge> {
        &self.mobile_bridge
    }

    pub fn set_render_endpoint_mute_async(&self, dev_id: String, muted: bool) {
        if dev_id.is_empty() {
            return;
        }
        {
            let mut g = self.shared.lock().unwrap();
            for d in &mut g.cached_devices {
                if d.id.eq_ignore_ascii_case(&dev_id) {
                    d.win_muted = muted;
                }
            }
            self.device_snapshot_rev.fetch_add(1, Ordering::Release);
        }
        if is_mobile_device_id(&dev_id) {
            self.mobile_bridge.set_client_mute(&dev_id, muted);
            return;
        }
        self.enqueue_com_cmd(AsyncRouterCmd::SetEndpointMute { dev_id, muted });
    }

    pub fn set_render_endpoint_volume_pct_async(
        &self,
        dev_id: String,
        pct: i32,
        unmute_if_positive: bool,
    ) {
        if dev_id.is_empty() {
            return;
        }
        let clamped = pct.clamp(0, 100);
        if is_mobile_device_id(&dev_id) {
            {
                let mut g = self.shared.lock().unwrap();
                for d in &mut g.cached_devices {
                    if d.id.eq_ignore_ascii_case(&dev_id) {
                        d.win_volume_pct = clamped;
                        if unmute_if_positive && clamped > 0 {
                            d.win_muted = false;
                        }
                    }
                }
                self.device_snapshot_rev.fetch_add(1, Ordering::Release);
            }
            self.mobile_bridge
                .set_client_volume(&dev_id, clamped, unmute_if_positive);
            return;
        }
        let key = dev_id.to_ascii_lowercase();
        let should_enqueue = {
            let mut map = self.pending_vol_map.lock().unwrap();
            let existed = map.contains_key(&key);
            let merged_unmute = unmute_if_positive || map.get(&key).map_or(false, |v| v.1);
            map.insert(key.clone(), (clamped, merged_unmute));
            !existed
        };
        {
            let mut g = self.shared.lock().unwrap();
            for d in &mut g.cached_devices {
                if d.id.eq_ignore_ascii_case(&dev_id) {
                    d.win_volume_pct = clamped;
                    if unmute_if_positive && clamped > 0 {
                        d.win_muted = false;
                    }
                }
            }
            self.device_snapshot_rev.fetch_add(1, Ordering::Release);
        }
        if should_enqueue {
            self.enqueue_com_cmd(AsyncRouterCmd::SetEndpointVolumePct { key, dev_id });
        }
    }

    pub fn master_mute(&self) -> bool {
        self.master_mute.load(Ordering::Relaxed)
    }

    pub fn set_master_mute(&self, m: bool) {
        self.master_mute.store(m, Ordering::Relaxed);
    }

    pub fn reset_bt_sync(&self) {
        self.shared.lock().unwrap().adapter_blocked_bt_ids.clear();
        self.devices_changed.store(true, Ordering::Relaxed);
    }

    pub fn refresh_devices(&self) -> Vec<AudioDeviceInfo> {
        let (mut list, def_id) = list_all_devices();
        let mob = self.mobile_bridge.connected_devices_info();
        if !mob.is_empty() {
            list.extend(mob);
        }
        let mut g = self.shared.lock().unwrap();
        apply_scanned_device_channels(&mut list, &g.settings.scanned_device_channels);
        g.cached_devices = list.clone();
        g._default_render_id = def_id;
        self.device_snapshot_rev.fetch_add(1, Ordering::Release);
        list
    }

    pub fn cached_devices(&self) -> Vec<AudioDeviceInfo> {
        let mob = self.mobile_bridge.connected_devices_info();
        let mut base: Vec<AudioDeviceInfo> = self
            .shared
            .lock()
            .unwrap()
            .cached_devices
            .iter()
            .filter(|d| !d.is_mobile && !is_mobile_device_id(&d.id))
            .cloned()
            .collect();
        if !mob.is_empty() {
            base.extend(mob);
        }
        base
    }

    pub fn update_settings(&self, incoming: AppSettings) {
        let mob_en = incoming.mobile_bridge_enabled;
        let mob_port = incoming.mobile_bridge_port;
        let mob_pin = incoming.mobile_bridge_pin.clone();
        if !mob_pin.is_empty() {
            self.mobile_bridge.set_pin_if_nonempty(&mob_pin);
        }
        if mob_en && !self.mobile_bridge.is_running() {
            let _ = self.mobile_bridge.start(mob_port);
        } else if !mob_en && self.mobile_bridge.is_running() {
            self.mobile_bridge.stop();
        }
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
            || prev.enable_laptop_speaker != incoming.enable_laptop_speaker
            || prev.laptop_speaker_role != incoming.laptop_speaker_role
            || prev.layout_profile != incoming.layout_profile
            || prev.strict_sub_only != incoming.strict_sub_only
            || prev.allow_multi_bt != incoming.allow_multi_bt
            || prev.latency_mode != incoming.latency_mode
            || prev.virtual_master_output != incoming.virtual_master_output
            || prev.configured_speakers != incoming.configured_speakers;
        let ch_changed = prev.scanned_device_channels != incoming.scanned_device_channels;
        g.settings = incoming;
        if ch_changed {
            let overrides = g.settings.scanned_device_channels.clone();
            apply_scanned_device_channels(&mut g.cached_devices, &overrides);
        }
        if need_reopen {
            g.adapter_blocked_bt_ids.clear();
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
            self.shared.lock().unwrap().adapter_blocked_bt_ids.clear();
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
            let prev_playing = g.tester_playing;
            let prev_ch = g.tester_channel.clone();
            g.solo_test_device_id.clear();
            g.tester_channel = ch.to_string();
            g.tester_pan = pan.clamp(-1.0, 1.0) as f32;
            g.tester_volume = volume.clamp(0.0, 1.0) as f32;
            g.tester_playing = active;
            if active || had_solo {
                self.tester_epoch.fetch_add(1, Ordering::Relaxed);
                let ch_scope_changed = prev_playing != active
                    || ((is_discrete_test_channel(&prev_ch) || is_discrete_test_channel(ch)) && prev_ch != ch);
                if (g.mode != "test" && active) || had_solo || ch_scope_changed {
                    g.mode = "test".to_string();
                    switch_to_test = true;
                }
            } else if prev_playing && !active && is_discrete_test_channel(&prev_ch) {
                switch_to_test = true;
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
        self.set_solo_device_test_bus(playing, device_id, role, OutputBus::Both, volume);
    }

    pub fn set_solo_device_test_bus(
        &self,
        playing: bool,
        device_id: &str,
        role: SpeakerRole,
        bus: OutputBus,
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
            g.solo_test_bus = if active { bus } else { OutputBus::Both };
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
        self.want_running.store(true, Ordering::SeqCst);
        self.start_engine_workers_sync();
    }

    pub fn start_async(self: &Arc<Self>) {
        self.want_running.store(true, Ordering::SeqCst);
        {
            let mut g = self.shared.lock().unwrap();
            g.telemetry.running = true;
            if g.telemetry.status == "Stopped" || g.telemetry.status == "Idle" {
                g.telemetry.status = "Starting…".to_string();
            }
        }
        self.enqueue_com_cmd(AsyncRouterCmd::StartEngine);
    }

    fn start_engine_workers_sync(self: &Arc<Self>) {
        let _lifecycle = self.engine_lifecycle_lock.lock().unwrap();
        if !self.want_running.load(Ordering::Acquire) || self.running.load(Ordering::Relaxed) {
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

        let mut handles = self.threads.lock().unwrap();
        *handles = (h_worker, h_watch);
    }

    pub fn stop(&self) {
        self.want_running.store(false, Ordering::SeqCst);
        self.stop_engine_workers_sync();
    }

    pub fn stop_async(&self) {
        self.want_running.store(false, Ordering::SeqCst);
        self.stop_requested.store(true, Ordering::Relaxed);
        {
            let mut g = self.shared.lock().unwrap();
            g.telemetry.running = false;
            g.telemetry.status = "Stopped".to_string();
        }
        self.enqueue_com_cmd(AsyncRouterCmd::StopEngine);
    }

    fn stop_engine_workers_sync(&self) {
        let _lifecycle = self.engine_lifecycle_lock.lock().unwrap();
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
        self.restore_windows_default_render_if_saved();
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
        t.auto_sync = g.auto_sync.clone();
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
            for _ in 0..24 {
                if self.stop_requested.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            if self.stop_requested.load(Ordering::Relaxed) {
                break;
            }
            if self.calibration_active.load(Ordering::Acquire) {
                continue;
            }
            let s = self.shared.lock().unwrap().settings.clone();
            let miss_rear_l = s.enable_rear && !self.bt_rear_ready.load(Ordering::Relaxed);
            let miss_rear_r = s.enable_rear && !self.bt_rear_right_ready.load(Ordering::Relaxed);
            let miss_woofer = s.enable_woofer && !self.bt_woofer_ready.load(Ordering::Relaxed);
            if !miss_rear_l && !miss_rear_r && !miss_woofer {
                continue;
            }

            let ep = self.resolve_endpoints(&s);
            let blocked = self.shared.lock().unwrap().adapter_blocked_bt_ids.clone();
            let is_blocked = |id: &str| !id.is_empty() && blocked.iter().any(|b| b.eq_ignore_ascii_case(id));
            let found_any = (miss_rear_l && !ep.rear_id.is_empty() && !is_blocked(&ep.rear_id))
                || (miss_rear_r && !ep.rear_right_id.is_empty() && !is_blocked(&ep.rear_right_id))
                || (miss_woofer && !ep.woofer_id.is_empty() && !is_blocked(&ep.woofer_id));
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
        let (solo, mode, t_playing, t_ch) = {
            let g = self.shared.lock().unwrap();
            (
                g.solo_test_device_id.clone(),
                g.mode.clone(),
                g.tester_playing,
                g.tester_channel.clone(),
            )
        };
        let (ep, targets) = resolve_targets_from_settings(s, &devs, &solo);
        if mode == "test" && solo.is_empty() {
            (ep, filter_targets_for_discrete_test_channel(&targets, t_playing, &t_ch))
        } else {
            (ep, targets)
        }
    }

    fn probe_external_audio_source(&self) -> (String, String) {
        let mut guard = self.external_audio_probe.lock().unwrap();
        if guard.0.elapsed() < Duration::from_millis(1400) {
            return (guard.1.clone(), guard.2.clone());
        }
        let devs = self.shared.lock().unwrap().cached_devices.clone();
        let hit = crate::core_audio::find_other_process_active_render_device(&devs).unwrap_or_default();
        *guard = (Instant::now(), hit.0.clone(), hit.1.clone());
        hit
    }

    fn wait_for_worker_idle(&self, timeout_ms: u64) {
        let start = Instant::now();
        while self.running.load(Ordering::Relaxed)
            && !self.stop_requested.load(Ordering::Relaxed)
            && !self.test30_cancel.load(Ordering::Relaxed)
            && !self.calibration_worker_idle.load(Ordering::Acquire)
            && start.elapsed() < Duration::from_millis(timeout_ms)
        {
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn build_windows_mute_warning(&self, ids: &[&str]) -> String {
        let devs = self.shared.lock().unwrap().cached_devices.clone();
        format_windows_mute_warning_for_devices(&devs, ids)
    }

    fn restore_windows_default_render_if_saved(&self) {
        let prev = self.saved_prev_default_render_id.lock().unwrap().take();
        if let Some(prev_id) = prev {
            if !prev_id.is_empty() {
                let _ = crate::core_audio::set_default_render_endpoint(&prev_id);
            }
        }
    }

    fn sync_windows_default_for_bt_first_live(
        &self,
        s: &AppSettings,
        mode: &str,
        targets: &[ResolvedSpeakerTarget],
    ) -> bool {
        if mode != "live" {
            let had = self.saved_prev_default_render_id.lock().unwrap().is_some();
            if had {
                self.restore_windows_default_render_if_saved();
                thread::sleep(Duration::from_millis(120));
                return true;
            }
            return false;
        }
        let cached_devs = self.shared.lock().unwrap().cached_devices.clone();
        let is_virtual_id = |id: &str| -> bool {
            !id.is_empty()
                && cached_devs
                    .iter()
                    .any(|d| d.id.eq_ignore_ascii_case(id) && is_virtual_audio_name(&d.name.to_lowercase()))
        };
        if s.virtual_master_output {
            if let Some(cable) = detect_virtual_bridge_cable(&cached_devs) {
                let cur_def = get_default_render_endpoint_id();
                {
                    let mut guard = self.saved_prev_default_render_id.lock().unwrap();
                    if !cur_def.is_empty() && !is_virtual_id(&cur_def) {
                        *guard = Some(cur_def.clone());
                    } else if guard.is_none()
                        && !s.virtual_master_prev_default_id.is_empty()
                        && !is_virtual_id(&s.virtual_master_prev_default_id)
                        && find_by_id(&cached_devs, &s.virtual_master_prev_default_id, Some("render"))
                            .map_or(false, |d| d.is_active())
                    {
                        *guard = Some(s.virtual_master_prev_default_id.clone());
                    }
                }
                if cur_def.is_empty() || !cur_def.eq_ignore_ascii_case(&cable.render_id) {
                    if set_default_render_endpoint(&cable.render_id).is_ok() {
                        unmute_render_endpoints(&[cable.render_id.clone()], 85);
                        thread::sleep(Duration::from_millis(180));
                        return true;
                    }
                }
                return false;
            }
        }
        if let Some(bt_id) = bt_first_live_default_target(s, targets) {
            let cur_def = get_default_render_endpoint_id();
            if !cur_def.is_empty() && !cur_def.eq_ignore_ascii_case(&bt_id) {
                {
                    let mut guard = self.saved_prev_default_render_id.lock().unwrap();
                    if guard.is_none() && !is_virtual_id(&cur_def) {
                        *guard = Some(cur_def);
                    }
                }
                if set_default_render_endpoint(&bt_id).is_ok() {
                    thread::sleep(Duration::from_millis(180));
                    return true;
                }
            }
        } else {
            let had = self.saved_prev_default_render_id.lock().unwrap().is_some();
            if had {
                self.restore_windows_default_render_if_saved();
                thread::sleep(Duration::from_millis(120));
                return true;
            }
        }
        false
    }

    fn worker_loop(&self) {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();

        let mut rt = EngineDspRuntime::new();

        while !self.stop_requested.load(Ordering::Relaxed) {
            if self.calibration_active.load(Ordering::Relaxed) {
                self.calibration_worker_idle.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            self.calibration_worker_idle.store(false, Ordering::Release);
            self.devices_changed.store(false, Ordering::Relaxed);
            let (s, mode) = {
                let g = self.shared.lock().unwrap();
                (g.settings.clone(), g.mode.clone())
            };
            let (mut ep, mut targets) = self.resolve_endpoints_and_targets(&s);
            if self.sync_windows_default_for_bt_first_live(&s, &mode, &targets) {
                let (ep2, targets2) = self.resolve_endpoints_and_targets(&s);
                ep = ep2;
                targets = targets2;
                self.devices_changed.store(false, Ordering::Relaxed);
            }

            if targets.is_empty() {
                let ms = build_media_state(&self.media.lock().unwrap());
                let (ext_aud_id, ext_aud_name) = self.probe_external_audio_source();
                {
                    let mut g = self.shared.lock().unwrap();
                    let mut t = EngineTelemetry::default();
                    t.running = true;
                    t.mode = mode;
                    t.status = "Waiting · No Speakers Connected".to_string();
                    t.sample_rate = TARGET_SAMPLE_RATE;
                    t.active_external_audio_dev_id = ext_aud_id;
                    t.active_external_audio_dev_name = ext_aud_name;
                    t.virtual_bridge_installed = ep.virtual_bridge_installed;
                    t.virtual_bridge_driver = ep.virtual_bridge_driver.clone();
                    t.virtual_bridge_active = ep.virtual_bridge_active;
                    t.warning = ep.virtual_bridge_warning.clone();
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
                while !self.stop_requested.load(Ordering::Relaxed)
                    && !self.devices_changed.load(Ordering::Relaxed)
                    && !self.calibration_active.load(Ordering::Relaxed)
                {
                    thread::sleep(Duration::from_millis(120));
                }
                continue;
            }

            let res = if mode == "live" {
                self.run_live_loopback(&ep, &targets, &mut rt)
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
                t.warning = ep.virtual_bridge_warning.clone();
                t.virtual_bridge_installed = ep.virtual_bridge_installed;
                t.virtual_bridge_driver = ep.virtual_bridge_driver.clone();
                t.virtual_bridge_active = ep.virtual_bridge_active;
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
                        || self.calibration_active.load(Ordering::Relaxed)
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
        let (pend, blocked_ids) = {
            let mut g = self.shared.lock().unwrap();
            if !g.pending_bt.pending {
                return;
            }
            g.pending_bt.pending = false;
            (std::mem::take(&mut g.pending_bt), g.adapter_blocked_bt_ids.clone())
        };
        let is_blocked = |id: &str| blocked_ids.iter().any(|b| b.eq_ignore_ascii_case(id));
        let mut active_bt_now = (if rt.bt_rear_out.is_ready() && rt.bt_rear_out.is_bluetooth() { 1usize } else { 0 })
            + (if rt.bt_rear_right_out.is_ready() && rt.bt_rear_right_out.is_bluetooth() { 1 } else { 0 })
            + (if rt.bt_woofer_out.is_ready() && rt.bt_woofer_out.is_bluetooth() { 1 } else { 0 });

        if s.enable_rear
            && !rt.bt_rear_out.is_ready()
            && !pend.rear_id.is_empty()
            && !is_blocked(&pend.rear_id)
            && !pend.rear_id.eq_ignore_ascii_case(avoid1)
            && !pend.rear_id.eq_ignore_ascii_case(avoid2)
        {
            ep.rear_id = pend.rear_id;
            ep.rear_name = pend.rear_name;
            match rt.bt_rear_out.open_res(en, &ep.rear_id, &s.latency_mode, TARGET_SAMPLE_RATE) {
                Ok(()) => active_bt_now += 1,
                Err(_) if active_bt_now >= 1 => {
                    self.shared.lock().unwrap().adapter_blocked_bt_ids.push(ep.rear_id.clone());
                }
                Err(_) => {}
            }
        }
        if s.enable_rear
            && !rt.bt_rear_right_out.is_ready()
            && !pend.rear_right_id.is_empty()
            && !is_blocked(&pend.rear_right_id)
            && !pend.rear_right_id.eq_ignore_ascii_case(avoid1)
            && !pend.rear_right_id.eq_ignore_ascii_case(avoid2)
            && !pend.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            ep.rear_right_id = pend.rear_right_id;
            ep.rear_right_name = pend.rear_right_name;
            match rt.bt_rear_right_out.open_res(en, &ep.rear_right_id, &s.latency_mode, TARGET_SAMPLE_RATE) {
                Ok(()) => active_bt_now += 1,
                Err(_) if active_bt_now >= 1 => {
                    self.shared.lock().unwrap().adapter_blocked_bt_ids.push(ep.rear_right_id.clone());
                }
                Err(_) => {}
            }
        }
        if s.enable_woofer
            && !rt.bt_woofer_out.is_ready()
            && !pend.woofer_id.is_empty()
            && !is_blocked(&pend.woofer_id)
            && !pend.woofer_id.eq_ignore_ascii_case(avoid1)
            && !pend.woofer_id.eq_ignore_ascii_case(avoid2)
            && !pend.woofer_id.eq_ignore_ascii_case(&ep.rear_id)
            && !pend.woofer_id.eq_ignore_ascii_case(&ep.rear_right_id)
        {
            ep.woofer_id = pend.woofer_id;
            ep.woofer_name = pend.woofer_name;
            match rt.bt_woofer_out.open_res(en, &ep.woofer_id, &s.latency_mode, TARGET_SAMPLE_RATE) {
                Ok(()) => { let _ = active_bt_now; }
                Err(_) if active_bt_now >= 1 => {
                    self.shared.lock().unwrap().adapter_blocked_bt_ids.push(ep.woofer_id.clone());
                }
                Err(_) => {}
            }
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
        if ep.cap_id.is_empty() || targets.is_empty() {
            return Err("No active audio output devices detected on this system.".to_string());
        }

        let is_loopback = ep.cap_id.contains("{0.0.0.");
        let cap_is_bt = is_loopback
            && targets
                .iter()
                .any(|t| t.device_id.eq_ignore_ascii_case(&ep.cap_id) && t.is_bluetooth);
        let split_front = has_split_front_speakers(targets);

        // Exclude the loopback capture source itself from render targets so Windows OS playback doesn't echo back into loopback
        let render_targets: Vec<ResolvedSpeakerTarget> = targets
            .iter()
            .filter(|t| !(is_loopback && t.device_id.eq_ignore_ascii_case(&ep.cap_id)))
            .cloned()
            .collect();

        // If the only enabled speaker IS Windows default playback loopback, monitor levels without re-rendering into it
        if render_targets.is_empty() {
            let passthrough_spk: Vec<ActiveSpeakerStatus> = targets
                .iter()
                .map(|t| ActiveSpeakerStatus {
                    device_id: t.device_id.clone(),
                    device_name: t.device_name.clone(),
                    role: t.role,
                    output_bus: t.output_bus,
                    is_bluetooth: t.is_bluetooth,
                    path_latency_ms: 0.0,
                    applied_delay_ms: 0.0,
                    drift_ppm: 0.0,
                    level: 0.0,
                    clipping: false,
                })
                .collect();
            let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
            let cap_meter = get_device_by_id(&en, &ep.cap_id).and_then(|d| meter_service(&d));
            let mut sm_lvl = 0.0_f64;
            while !self.stop_requested.load(Ordering::Relaxed)
                && !self.devices_changed.load(Ordering::Relaxed)
                && !self.calibration_active.load(Ordering::Relaxed)
            {
                if self.shared.lock().unwrap().mode != "live" {
                    break;
                }
                let raw_peak = cap_meter
                    .as_ref()
                    .and_then(|m| unsafe { m.GetPeakValue().ok() })
                    .unwrap_or(0.0) as f64;
                sm_lvl = smooth_meter(sm_lvl, raw_peak);
                let mut spk_rows = passthrough_spk.clone();
                for row in &mut spk_rows {
                    row.level = sm_lvl;
                }
                let ms = build_media_state(&self.media.lock().unwrap());
                let (ext_aud_id, ext_aud_name) = self.probe_external_audio_source();
                {
                    let mut g = self.shared.lock().unwrap();
                    let mut t = EngineTelemetry::default();
                    t.running = true;
                    t.mode = "live".to_string();
                    t.sample_rate = TARGET_SAMPLE_RATE;
                    t.signal_detected = sm_lvl > 0.002;
                    t.active_external_audio_dev_id = ext_aud_id;
                    t.active_external_audio_dev_name = ext_aud_name;
                    t.status = format!("Running · {} Active", spk_rows.len());
                    t.sync_note = "Playing directly through Windows default output".to_string();
                    t.capture_device_name = ep.cap_name.clone();
                    t.external_device_name = ep.ext_name.clone();
                    t.center_device_name = ep.lap_name.clone();
                    t.rear_device_name = ep.rear_name.clone();
                    t.rear_right_device_name = ep.rear_right_name.clone();
                    t.woofer_device_name = ep.woofer_name.clone();
                    t.active_capture_id = ep.cap_id.clone();
                    t.active_external_id = ep.ext_id.clone();
                    t.active_center_id = ep.lap_id.clone();
                    t.active_rear_id = ep.rear_id.clone();
                    t.active_rear_right_id = ep.rear_right_id.clone();
                    t.active_woofer_id = ep.woofer_id.clone();
                    t.in_left = sm_lvl;
                    t.in_right = sm_lvl;
                    t.ext_left = sm_lvl;
                    t.ext_right = sm_lvl;
                    t.lap_left = sm_lvl;
                    t.lap_right = sm_lvl;
                    t.any_bt_active = spk_rows.iter().any(|s| s.is_bluetooth);
                    t.bt_bypass_active = !t.any_bt_active;
                    t.active_speakers = spk_rows;
                    t.virtual_bridge_installed = ep.virtual_bridge_installed;
                    t.virtual_bridge_driver = ep.virtual_bridge_driver.clone();
                    t.virtual_bridge_active = ep.virtual_bridge_active;
                    t.warning = ep.virtual_bridge_warning.clone();
                    t.media = ms;
                    t.auto_sync = g.auto_sync.clone();
                    g.telemetry = t;
                }
                thread::sleep(Duration::from_millis(33));
            }
            return Ok(());
        }

        // Choose master WASAPI timing render device: prefer internal wired Center, else wired, else BT[0].
        // Mobile Wi-Fi speakers run in `extra_slots` cleanly via MobileBridge without opening WASAPI COM.
        let has_wasapi_render = render_targets.iter().any(|t| !t.is_mobile_dev());
        let primary_idx = render_targets
            .iter()
            .position(|t| !t.is_bluetooth && !t.is_mobile_dev() && t.role == SpeakerRole::Center)
            .or_else(|| render_targets.iter().position(|t| !t.is_bluetooth && !t.is_mobile_dev()))
            .or_else(|| render_targets.iter().position(|t| !t.is_mobile_dev()))
            .unwrap_or(0);
        let primary_target = render_targets[primary_idx].clone();
        let primary_is_wasapi = has_wasapi_render && !primary_target.is_mobile_dev();

        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let cap_dev = get_device_by_id(&en, &ep.cap_id).ok_or_else(|| format!("Capture device unavailable: {}", ep.cap_name))?;
        let s_init = self.shared.lock().unwrap().settings.clone();

        let lap_opened_opt = if primary_is_wasapi {
            let opened = open_low_latency_render_device(&en, &primary_target.device_id, &s_init.latency_mode, TARGET_SAMPLE_RATE, true)
                .ok_or_else(|| format!("Primary render speaker unavailable: {}", primary_target.device_name))?;
            unsafe {
                if opened.event.is_some() && opened.period_frames > 0 {
                    let prefill = opened.period_frames.min(opened.buf_frames);
                    if let Ok(p) = opened.render.GetBuffer(prefill) {
                        if !p.is_null() {
                            ptr::write_bytes(p, 0, (prefill as usize) * 8);
                            let _ = opened.render.ReleaseBuffer(prefill, 0);
                        }
                    }
                }
            }
            Some(opened)
        } else {
            None
        };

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

        let (
            lap_client_opt,
            lap_render_opt,
            lap_event,
            lap_buf_frames,
            lap_period_frames,
            lap_dev_sr,
            mut lap_stream_lat_ms,
            lap_is_bt,
        ) = match lap_opened_opt {
            Some(lo) => (
                Some(lo.client),
                Some(lo.render),
                lo.event,
                lo.buf_frames,
                lo.period_frames,
                lo.dev_sr,
                lo.reported_stream_latency_ms,
                lo.is_bluetooth,
            ),
            None => (None, None, None, 1920u32, 480u32, TARGET_SAMPLE_RATE, 0.0, false),
        };
        let mut lap_master_resamp = MasterResampler::new(lap_dev_sr);
        let mut lap_lat_ticks = 0u32;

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
        let mut live_blocked_bt_ids: Vec<String> = Vec::new();
        let mut live_blocked_retry_at: BTreeMap<String, Instant> = BTreeMap::new();
        let mut note_bt_open = |dev_id: &str, name: &str, is_bt: bool, res: Result<(), String>| {
            match res {
                Ok(()) => {
                    if is_bt {
                        live_bt_open_cnt += 1;
                        live_blocked_retry_at.remove(dev_id);
                    }
                }
                Err(err) => {
                    if is_bt {
                        if live_bt_open_cnt >= 1 {
                            live_bt_warn = format_adapter_limit_warning(name, &err);
                            if !dev_id.is_empty()
                                && !live_blocked_bt_ids.iter().any(|b| b.eq_ignore_ascii_case(dev_id))
                            {
                                live_blocked_bt_ids.push(dev_id.to_string());
                                live_blocked_retry_at.insert(dev_id.to_string(), Instant::now() + Duration::from_secs(10));
                            }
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

        let dev_bind_count = |dev_id: &str| -> usize {
            render_targets
                .iter()
                .filter(|t| t.device_id.eq_ignore_ascii_case(dev_id))
                .count()
        };
        let primary_bindings: Vec<(SpeakerRole, OutputBus)> = if primary_is_wasapi {
            render_targets
                .iter()
                .filter(|t| t.device_id.eq_ignore_ascii_case(&primary_target.device_id))
                .map(|t| (t.role, t.output_bus))
                .collect()
        } else {
            Vec::new()
        };
        let rear_is_shared = !ep.rear_id.is_empty() && dev_bind_count(&ep.rear_id) > 1;
        let rear_r_is_shared = !ep.rear_right_id.is_empty() && dev_bind_count(&ep.rear_right_id) > 1;
        let wf_is_shared = !ep.woofer_id.is_empty() && dev_bind_count(&ep.woofer_id) > 1;

        let sec_bt_lat_mode = if cap_is_bt && s_init.latency_mode == "smooth" {
            "balanced"
        } else {
            s_init.latency_mode.as_str()
        };
        if !ep.rear_id.is_empty()
            && !rear_is_shared
            && !ep.rear_id.eq_ignore_ascii_case(&primary_target.device_id)
            && !(is_loopback && ep.rear_id.eq_ignore_ascii_case(&ep.cap_id))
        {
            let r = rt.bt_rear_out.open_res_deferred(&en, &ep.rear_id, sec_bt_lat_mode, TARGET_SAMPLE_RATE);
            note_bt_open(&ep.rear_id, &ep.rear_name, true, r);
        }
        if !ep.rear_right_id.is_empty()
            && !rear_r_is_shared
            && !ep.rear_right_id.eq_ignore_ascii_case(&primary_target.device_id)
            && !(is_loopback && ep.rear_right_id.eq_ignore_ascii_case(&ep.cap_id))
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            let r = rt.bt_rear_right_out.open_res_deferred(&en, &ep.rear_right_id, sec_bt_lat_mode, TARGET_SAMPLE_RATE);
            note_bt_open(&ep.rear_right_id, &ep.rear_right_name, true, r);
        }
        if !ep.woofer_id.is_empty()
            && !wf_is_shared
            && !ep.woofer_id.eq_ignore_ascii_case(&primary_target.device_id)
            && !(is_loopback && ep.woofer_id.eq_ignore_ascii_case(&ep.cap_id))
        {
            let wf_is_bt = targets
                .iter()
                .find(|t| t.device_id.eq_ignore_ascii_case(&ep.woofer_id))
                .map(|t| t.is_bluetooth)
                .unwrap_or(false);
            let wf_lat = if wf_is_bt { sec_bt_lat_mode } else { s_init.latency_mode.as_str() };
            let r = rt.bt_woofer_out.open_res_deferred(&en, &ep.woofer_id, wf_lat, TARGET_SAMPLE_RATE);
            note_bt_open(&ep.woofer_id, &ep.woofer_name, wf_is_bt, r);
        }

        // Open every secondary physical/mobile render device ONCE (deferred DMA start until all endpoints initialize)
        let mut extra_slots: Vec<ManagedSlot> = Vec::new();
        for (t, binds) in group_targets_by_device(&render_targets) {
            if (primary_is_wasapi && t.device_id.eq_ignore_ascii_case(&primary_target.device_id))
                || (!rear_is_shared && t.device_id.eq_ignore_ascii_case(&ep.rear_id))
                || (!rear_r_is_shared && t.device_id.eq_ignore_ascii_case(&ep.rear_right_id))
                || (!wf_is_shared && t.device_id.eq_ignore_ascii_case(&ep.woofer_id))
            {
                continue;
            }
            let mut slot = if t.is_mobile_dev() {
                ManagedSlot::open_mobile(t.clone(), Arc::clone(&self.mobile_bridge))
            } else {
                let slot_lat = if t.is_bluetooth { sec_bt_lat_mode } else { s_init.latency_mode.as_str() };
                match ManagedSlot::open_secondary_deferred(&en, t.clone(), slot_lat) {
                    Ok(slot) => {
                        note_bt_open(&t.device_id, &t.device_name, t.is_bluetooth, Ok(()));
                        slot
                    }
                    Err(err) => {
                        note_bt_open(&t.device_id, &t.device_name, t.is_bluetooth, Err(err));
                        ManagedSlot::new_unopened(t.clone())
                    }
                }
            };
            slot.bindings = binds;
            extra_slots.push(slot);
        }
        if !live_blocked_bt_ids.is_empty() {
            let mut g = self.shared.lock().unwrap();
            for id in &live_blocked_bt_ids {
                if !g.adapter_blocked_bt_ids.iter().any(|b| b.eq_ignore_ascii_case(id)) {
                    g.adapter_blocked_bt_ids.push(id.clone());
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
                let is_blocked = live_blocked_bt_ids
                    .iter()
                    .any(|b| b.eq_ignore_ascii_case(&t.device_id));
                let active_in_core = t.device_id.eq_ignore_ascii_case(&ep.lap_id)
                    || (t.device_id.eq_ignore_ascii_case(&ep.rear_id) && rt.bt_rear_out.is_ready())
                    || (t.device_id.eq_ignore_ascii_case(&ep.rear_right_id) && rt.bt_rear_right_out.is_ready())
                    || (t.device_id.eq_ignore_ascii_case(&ep.woofer_id) && rt.bt_woofer_out.is_ready());
                let active_in_extra = extra_slots
                    .iter()
                    .any(|sl| sl.output.is_ready() && sl.target.device_id.eq_ignore_ascii_case(&t.device_id));
                !is_blocked && !(active_in_core || active_in_extra)
            })
            .map(|t| t.device_id.clone())
            .collect();
        let _ = cap_meter;
        let mut last_bt_wake_check = Instant::now();

        // Synchronized DMA start across every active physical speaker, followed immediately by
        // post-Start equilibrium lock (Windows A2DP Start() can drain/take 20-45ms per BT handle).
        rt.bt_rear_out.ensure_started();
        rt.bt_rear_right_out.ensure_started();
        rt.bt_woofer_out.ensure_started();
        for sl in &mut extra_slots {
            if sl.is_ready() {
                sl.ensure_started();
            }
        }
        unsafe {
            let _ = cap_client.Start();
            if let Some(ref lc) = lap_client_opt {
                let _ = lc.Start();
            }
        }
        rt.bt_rear_out.flush_to_equilibrium();
        rt.bt_rear_right_out.flush_to_equilibrium();
        rt.bt_woofer_out.flush_to_equilibrium();
        for sl in &mut extra_slots {
            if sl.is_ready() {
                sl.flush_to_equilibrium();
            }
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
        let mut mc_lfe_last_at: Option<Instant> = None;
        let mut mc_surr_last_at: Option<Instant> = None;
        let mut live_rear = LiveRearExtractor::default();
        let mut ring_primed = false;
        let mut was_pkt_flowing = false;
        let mut last_live_lap_ms = 0.0_f64;
        let mut last_live_rear_ms = 0.0_f64;
        let mut last_live_rr_ms = 0.0_f64;
        let mut last_live_w_ms = 0.0_f64;
        let mut last_live_floor_ms = 0.0_f64;
        let mut last_live_bt_active = false;
        let mut last_live_cal_rear = false;
        let mut window_raw_peak = 0.0_f32;
        let window_meter_peak = 0.0_f32;
        let mut window_frames = 0usize;
        let gain_window_ticks = 0usize;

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

                if (!offline_bt_ids.is_empty() || !live_blocked_retry_at.is_empty())
                    && last_bt_wake_check.elapsed() >= Duration::from_millis(2500)
                {
                    last_bt_wake_check = Instant::now();
                    // Promote expired cooldown BT devices back to retry queue (fixes permanent lockout on transient wake-up errors)
                    let now_inst = Instant::now();
                    let expired_ids: Vec<String> = live_blocked_retry_at
                        .iter()
                        .filter(|(_, &until)| now_inst >= until)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for exp_id in expired_ids {
                        live_blocked_retry_at.remove(&exp_id);
                        live_blocked_bt_ids.retain(|b| !b.eq_ignore_ascii_case(&exp_id));
                        self.shared
                            .lock()
                            .unwrap()
                            .adapter_blocked_bt_ids
                            .retain(|b| !b.eq_ignore_ascii_case(&exp_id));
                        if !offline_bt_ids.iter().any(|o| o.eq_ignore_ascii_case(&exp_id)) {
                            offline_bt_ids.push(exp_id);
                        }
                    }
                    let active_bt_now = (if lap_is_bt { 1usize } else { 0 })
                        + (if rt.bt_rear_out.is_ready() && rt.bt_rear_out.is_bluetooth() { 1 } else { 0 })
                        + (if rt.bt_rear_right_out.is_ready() && rt.bt_rear_right_out.is_bluetooth() { 1 } else { 0 })
                        + (if rt.bt_woofer_out.is_ready() && rt.bt_woofer_out.is_bluetooth() { 1 } else { 0 })
                        + extra_slots.iter().filter(|sl| sl.output.is_ready() && sl.target.is_bluetooth).count();
                    let mut still_offline = Vec::with_capacity(offline_bt_ids.len());
                    for id in offline_bt_ids.drain(..) {
                        if live_blocked_bt_ids.iter().any(|b| b.eq_ignore_ascii_case(&id)) {
                            continue;
                        }
                        if get_device_by_id(&en, &id).is_some() {
                            let res = if !ep.rear_id.is_empty() && ep.rear_id.eq_ignore_ascii_case(&id) && !rt.bt_rear_out.is_ready() {
                                let r = rt.bt_rear_out.open_res(&en, &id, &s.latency_mode, TARGET_SAMPLE_RATE);
                                if r.is_ok() { rt.rear_left_delay.clear(); rt.rear_lim_l.reset(); }
                                Some((ep.rear_name.clone(), r))
                            } else if !ep.rear_right_id.is_empty() && ep.rear_right_id.eq_ignore_ascii_case(&id) && !rt.bt_rear_right_out.is_ready() {
                                let r = rt.bt_rear_right_out.open_res(&en, &id, &s.latency_mode, TARGET_SAMPLE_RATE);
                                if r.is_ok() { rt.rear_right_delay.clear(); rt.rear_lim_r.reset(); }
                                Some((ep.rear_right_name.clone(), r))
                            } else if !ep.woofer_id.is_empty() && ep.woofer_id.eq_ignore_ascii_case(&id) && !rt.bt_woofer_out.is_ready() {
                                let r = rt.bt_woofer_out.open_res(&en, &id, &s.latency_mode, TARGET_SAMPLE_RATE);
                                if r.is_ok() { rt.woofer_delay.clear(); rt.woofer_lim.reset(); }
                                Some((ep.woofer_name.clone(), r))
                            } else if let Some(slot) = extra_slots.iter_mut().find(|sl| sl.target.device_id.eq_ignore_ascii_case(&id) && !sl.output.is_ready()) {
                                let r = slot.output.open_res(&en, &id, &s.latency_mode, TARGET_SAMPLE_RATE);
                                if r.is_ok() {
                                    slot.delay_l.clear();
                                    slot.delay_r.clear();
                                    slot.lim_l.reset();
                                    slot.lim_r.reset();
                                }
                                Some((slot.target.device_name.clone(), r))
                            } else {
                                None
                            };
                            match res {
                                Some((_, Ok(()))) => {
                                    self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
                                    self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
                                    self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);
                                    if live_blocked_bt_ids.is_empty() {
                                        live_bt_warn.clear();
                                    }
                                }
                                Some((nm, Err(err))) => {
                                    if active_bt_now >= 1 {
                                        live_bt_warn = format_adapter_limit_warning(&nm, &err);
                                        live_blocked_bt_ids.push(id.clone());
                                        live_blocked_retry_at.insert(id.clone(), Instant::now() + Duration::from_secs(10));
                                        self.shared.lock().unwrap().adapter_blocked_bt_ids.push(id);
                                    } else {
                                        still_offline.push(id);
                                    }
                                }
                                None => still_offline.push(id),
                            }
                        } else {
                            still_offline.push(id);
                        }
                    }
                    offline_bt_ids = still_offline;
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
                        let _ = cm.GetPeakValue();
                    }
                }
                // Unity loopback gain: avoid +14 dB dynamic AGC pumping distortion on BT & limiter
                let _ = (window_raw_peak, window_meter_peak, window_frames, gain_window_ticks);
                auto_loop_gain = 1.0;

                let pad_frames = if let Some(ref lc) = lap_client_opt {
                    let pf = unsafe {
                        lc.GetCurrentPadding()
                            .map_err(|_| "Laptop speaker endpoint lost.".to_string())?
                    };
                    lap_lat_ticks = lap_lat_ticks.wrapping_add(1);
                    if lap_lat_ticks % 24 == 1 {
                        unsafe {
                            if let Ok(lat_hns) = lc.GetStreamLatency() {
                                if lat_hns > 0 {
                                    lap_stream_lat_ms = (lat_hns as f64) / 10_000.0;
                                }
                            }
                        }
                    }
                    pf
                } else {
                    0
                };
                let avail_dev_frames = lap_buf_frames.saturating_sub(pad_frames) as usize;

                let min_reserve = if s.latency_mode == "ultra" { 96usize } else { 160usize };
                let ring_target = target_fill + min_reserve;
                if !ring_primed && rt.ring_fill >= ring_target {
                    ring_primed = true;
                    start_fade_mul = 0.0;
                }
                let pkt_flowing = last_audio_time.elapsed() < Duration::from_millis(1500);
                if !was_pkt_flowing && pkt_flowing {
                    rt.bt_rear_out.flush_to_equilibrium();
                    rt.bt_rear_right_out.flush_to_equilibrium();
                    rt.bt_woofer_out.flush_to_equilibrium();
                    for sl in &mut extra_slots {
                        sl.flush_to_equilibrium();
                    }
                    if rt.ring_fill > ring_target + 160 {
                        let drop = rt.ring_fill - ring_target;
                        rt.ring_read_pos = (rt.ring_read_pos + drop) & RING_MASK;
                        rt.ring_fill -= drop;
                    }
                }
                was_pkt_flowing = pkt_flowing;
                if ring_primed && rt.ring_fill == 0 && !pkt_flowing {
                    ring_primed = false;
                    start_fade_mul = 0.0;
                }

                let max_pad = if lap_is_bt {
                    bt_master_pad_frames(&s.latency_mode, lap_period_frames, lap_buf_frames, lap_dev_sr) as usize
                } else if lap_buf_frames <= lap_period_frames.saturating_mul(2) {
                    lap_buf_frames as usize
                } else {
                    max_render_pad_frames(&s.latency_mode)
                        .clamp(lap_period_frames.max(64), lap_buf_frames) as usize
                };
                let desired_dev_write = if lap_client_opt.is_some() {
                    max_pad.saturating_sub(pad_frames as usize).min(avail_dev_frames)
                } else {
                    avail_dev_frames.min(480)
                };
                let write_dev_frames = if ring_primed && rt.ring_fill > 0 {
                    if lap_master_resamp.needs_resample() {
                        desired_dev_write
                    } else if lap_client_opt.is_some() && pad_frames >= lap_period_frames.min(192) {
                        let cushion_avail = rt.ring_fill.saturating_sub(min_reserve);
                        desired_dev_write.min(cushion_avail)
                    } else {
                        desired_dev_write.min(rt.ring_fill)
                    }
                } else if !ring_primed && !pkt_flowing && last_in_l.abs().max(last_in_r.abs()) > 1e-5 {
                    avail_dev_frames.min(256)
                } else {
                    0
                };
                let write_frames = if lap_master_resamp.needs_resample() {
                    if write_dev_frames > 0 {
                        let needed = lap_master_resamp.src_frames_for_dev(write_dev_frames);
                        if ring_primed && rt.ring_fill > 0 {
                            needed.min(rt.ring_fill)
                        } else {
                            needed
                        }
                    } else {
                        0
                    }
                } else {
                    write_dev_frames
                };
                let algo_lat = match s.center_algorithm.as_str() {
                    "stft_center" => 10.7,
                    "gate_center" => 0.4,
                    _ => 0.0,
                };
                let primary_queue_ms = (max_pad as f64) * 1000.0 / (lap_dev_sr.max(8000) as f64);

                let rrr_ready_now = rt.bt_rear_right_out.is_ready();
                let rr_ready_now = rt.bt_rear_out.is_ready();
                let master_m = self.master_mute.load(Ordering::Relaxed);
                let master_vol = master_volume_linear(&s);
                let single_rear_blend = s.rear_mono_blend_single && (rr_ready_now ^ rrr_ready_now);
                let mirror_gain = db_to_linear(s.external_gain_db) * master_vol;
                let fr_gain = if split_front {
                    db_to_linear(s.front_right_gain_db) * master_vol
                } else {
                    mirror_gain
                };
                for slot in &mut extra_slots {
                    slot.rms_sq = 0.0;
                    slot.clipping = false;
                }

                let primary_role_active_now = primary_is_wasapi
                    && role_is_enabled_unmuted_for(&s, primary_target.role, master_m, split_front)
                    && !(primary_target.role == SpeakerRole::Center && s.center_algorithm == "off");
                let primary_ep_in = EndpointTimingInput {
                    active: primary_role_active_now,
                    device_id: primary_target.device_id.clone(),
                    is_bluetooth: lap_is_bt,
                    reported_stream_ms: lap_stream_lat_ms,
                    queue_ms: primary_queue_ms + algo_lat,
                };
                let (primary_extra_hw, _) = estimated_extra_hw_ms(&primary_ep_in, &s.calibrated_device_offsets_ms);
                let primary_path_ms = if primary_ep_in.active {
                    (primary_ep_in.queue_ms + primary_ep_in.reported_stream_ms + primary_extra_hw).max(0.0)
                } else {
                    0.0
                };
                // Align ALL active rendered outputs (primary + rear + subwoofer + extra wired/BT slots)
                // strictly to the slowest active device, with instant 0.0ms bypass when BT is off.
                let bt_rear_plan = compute_channel_alignment(
                    &s,
                    &EndpointTimingInput::default(),
                    &primary_ep_in,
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
                // When Windows default output IS a Bluetooth speaker (BT-first Live loopback!),
                // include the loopback BT device's calibrated air latency so wired/laptop speakers
                // are delayed to arrive at the exact same instant as Bluetooth!
                let cap_bt_floor_ms = compute_live_cap_bt_floor_ms(&s, &ep.cap_id, cap_is_bt, target_fill);
                let mut live_bt_floor_ms = bt_rear_plan.min_floor_delay_ms.max(cap_bt_floor_ms);
                for slot in &mut extra_slots {
                    slot.active = slot.is_ready()
                        && role_is_enabled_unmuted_for(&s, slot.target.role, master_m, split_front);
                    if slot.active {
                        if let Some(ref mb) = slot.mobile_bridge {
                            slot.queue_ms = mb.live_transport_buf_ms(&slot.target.device_id);
                            slot.stream_ms = mb.output_lat_ms(&slot.target.device_id);
                            slot.path_ms = compute_mobile_path_ms(&s, mb, &slot.target.device_id);
                        } else {
                            slot.queue_ms = slot.output.target_queue_ms();
                            slot.stream_ms = slot.output.reported_stream_ms();
                            let ep_in = EndpointTimingInput {
                                active: true,
                                device_id: slot.target.device_id.clone(),
                                is_bluetooth: slot.target.is_bluetooth,
                                reported_stream_ms: slot.stream_ms,
                                queue_ms: slot.queue_ms,
                            };
                            let (extra, _) = estimated_extra_hw_ms(&ep_in, &s.calibrated_device_offsets_ms);
                            slot.path_ms = (slot.queue_ms + slot.stream_ms + extra).max(0.0);
                        }
                        if slot.path_ms > live_bt_floor_ms {
                            live_bt_floor_ms = slot.path_ms;
                        }
                    } else {
                        slot.path_ms = 0.0;
                        slot.applied_ms = 0.0;
                    }
                }
                let align_to_floor = |active: bool, path_ms: f64, trim: f64| -> f64 {
                    if !active {
                        0.0
                    } else if s.auto_sync_enabled && live_bt_floor_ms > 0.0 {
                        ((live_bt_floor_ms - path_ms).max(0.0) + trim).clamp(0.0, 450.0)
                    } else {
                        trim.clamp(0.0, 450.0)
                    }
                };
                let effective_live_lap_ms = align_to_floor(
                    primary_ep_in.active,
                    primary_path_ms,
                    role_manual_trim_ms(&s, primary_target.role),
                );
                let lap_delay_s = (effective_live_lap_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let rear_eff_ms = align_to_floor(
                    rr_ready_now && s.enable_rear && !master_m && !s.mute_rear,
                    bt_rear_plan.path_rear_ms,
                    s.rear_delay_ms,
                );
                let rr_eff_ms = align_to_floor(
                    rrr_ready_now && s.enable_rear && !master_m && !s.mute_rear_right,
                    bt_rear_plan.path_rear_right_ms,
                    s.rear_right_delay_ms,
                );
                let w_eff_ms = align_to_floor(
                    rt.bt_woofer_out.is_ready() && s.enable_woofer && !master_m && !s.mute_woofer,
                    bt_rear_plan.path_woofer_ms,
                    s.woofer_delay_ms,
                );
                let rear_delay_s = (rear_eff_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let rear_right_delay_s = (rr_eff_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                let woofer_delay_s = (w_eff_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                for slot in &mut extra_slots {
                    let trim = role_manual_trim_ms(&s, slot.target.role);
                    slot.applied_ms = align_to_floor(slot.active, slot.path_ms, trim);
                }
                last_live_lap_ms = effective_live_lap_ms;
                last_live_rear_ms = rear_eff_ms;
                last_live_rr_ms = rr_eff_ms;
                last_live_w_ms = w_eff_ms;
                last_live_floor_ms = live_bt_floor_ms;
                last_live_bt_active = bt_rear_plan.any_bt_active
                    || cap_is_bt
                    || extra_slots.iter().any(|sl| sl.active && sl.target.is_bluetooth);
                last_live_cal_rear = bt_rear_plan.calibrated_rear || cap_bt_floor_ms > 0.0;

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

                    let center_gain = db_to_linear(s.center_gain_db) * master_vol;
                    let phase_sign = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };

                    let muted = master_m || s.mute_laptop || s.center_algorithm == "off";
                    let eq_on = s.laptop_eq.enabled;
                    let algo = s.center_algorithm.as_str();
                    let focus = s.center_focus.clamp(0.0, 1.0) as f32;
                    let extra_dup_roles: Vec<bool> = extra_slots
                        .iter()
                        .map(|sl| {
                            render_targets
                                .iter()
                                .filter(|t| t.role == sl.target.role)
                                .count()
                                > 1
                        })
                        .collect();

                    let fill_err = rt.ring_fill as isize - target_fill as isize;
                    let mut step_rate = 1.0_f64;
                    if pkt_flowing && rt.ring_fill > target_fill / 2 && fill_err.abs() > 80 {
                        let adj = (fill_err as f64 * 0.000002).clamp(-0.002, 0.002);
                        step_rate = 1.0 + adj;
                        rt.drift_ppm = rt.drift_ppm * 0.985 + (adj * 1_000_000.0) * 0.015;
                    } else {
                        rt.drift_ppm *= 0.95;
                    }

                    rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, effective_woofer_cutoff_hz(&s));
                    rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);
                    rt.lfe_fold_lp.configure(TARGET_SAMPLE_RATE as f64);
                    rt.stereo_bass_lp.configure(TARGET_SAMPLE_RATE as f64);
                    let rear_gain = db_to_linear(s.rear_gain_db) * master_vol;
                    let rear_right_gain = db_to_linear(s.rear_right_gain_db) * master_vol;
                    let woofer_gain = db_to_linear(s.woofer_gain_db) * master_vol;
                    let live_has_woo = rt.bt_woofer_out.is_ready()
                        || extra_slots.iter().any(|sl| sl.active && sl.target.role == SpeakerRole::Subwoofer);
                    let live_has_rear = (rr_ready_now || rrr_ready_now || extra_slots.iter().any(|sl| {
                        sl.active && matches!(sl.target.role, SpeakerRole::RearLeft | SpeakerRole::RearRight | SpeakerRole::SideLeft | SpeakerRole::SideRight)
                    })) && s.enable_rear && !master_m;
                    let live_has_center = targets
                        .iter()
                        .any(|t| t.role == SpeakerRole::Center && role_is_enabled_unmuted_for(&s, SpeakerRole::Center, master_m, split_front))
                        && algo != "off"
                        && algo != "mirror";

                    let amb = if s.rear_ambient_mix > 0.01 {
                        s.rear_ambient_mix.clamp(0.0, 1.0) as f32
                    } else if s.live_stereo_surround {
                        0.55_f32
                    } else {
                        0.0_f32
                    };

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

                        let (mut out_l, mut out_r, mut rl, mut rr, mut side_l, mut side_r, raw_sub, mono_mix);
                        let raw_c;
                        let lfe_fold_live;
                        let mut discrete_lfe_now = false;
                        let mut use_discrete_mc = false;
                        if cap_is_discrete_mc {
                            let lfe_in = mc[3];
                            if lfe_in.abs() > 1e-4 {
                                mc_lfe_last_at = Some(Instant::now());
                            }
                            if mc[2].abs().max(mc[4].abs()).max(mc[5].abs()) > 1e-4
                                || (cap_ch >= 7 && mc[6].abs().max(mc[7].abs()) > 1e-4)
                            {
                                mc_surr_last_at = Some(Instant::now());
                            }
                            discrete_lfe_now = mc_lfe_last_at
                                .map_or(false, |tm| tm.elapsed() < Duration::from_millis(1200));
                            use_discrete_mc = discrete_lfe_now
                                || mc_surr_last_at
                                    .map_or(false, |tm| tm.elapsed() < Duration::from_millis(1200));
                        }
                        if use_discrete_mc {
                            // True discrete multichannel loopback: preserve distinct 7.1 Side vs Back surround channels
                            let fc_in = mc[2];
                            let lfe_in = mc[3];
                            let discrete_mc_stream = true;
                            let has_back = cap_ch >= 7;
                            side_l = mc[4];
                            side_r = mc[5];
                            let bl_in = if has_back { mc[6] } else { mc[4] };
                            let br_in = if has_back { mc[7] } else { mc[5] };
                            let sl_in = mc[4] + mc[6];
                            let sr_in = mc[5] + mc[7];
                            raw_c = fc_in;
                            out_l = fc_in * center_gain * phase_sign;
                            out_r = out_l;
                            rl = bl_in.max(-1.0).min(1.0);
                            rr = br_in.max(-1.0).min(1.0);
                            if !has_back {
                                rl = sl_in;
                                rr = sr_in;
                            }
                            let front_sub = 0.5 * (in_l + in_r);
                            let front_gate = rt.sub_bass_gate.step(rt.stereo_bass_lp.process_mono(front_sub), front_sub, s.strict_sub_only);
                            let sub_in = if discrete_mc_stream {
                                lfe_in * 1.45 + front_sub * front_gate * 0.85
                            } else {
                                mid
                            };
                            if s.strict_isolation_v1 && discrete_mc_stream {
                                rl *= 1.65;
                                rr *= 1.65;
                            }
                            raw_sub = rt.woofer_crossover.process_mono_mode(sub_in, s.strict_sub_only);
                            lfe_fold_live = if !live_has_woo {
                                rt.lfe_fold_lp.process_mono(lfe_in) * 0.55
                            } else {
                                rt.lfe_fold_lp.process_mono(0.0);
                                0.0
                            };
                            mono_mix = (0.5 * (in_l + in_r) + 0.707 * fc_in + 0.40 * (sl_in + sr_in) + 0.30 * lfe_fold_live).clamp(-1.0, 1.0);
                        } else {
                            (raw_c, out_l, out_r) = if algo == "mirror" {
                                rt.center_extractor.process_sample(in_l, in_r, "mono", focus);
                                (0.0, in_l * center_gain * phase_sign, in_r * center_gain * phase_sign)
                            } else if matches!(
                                algo,
                                "mono" | "left_only" | "right_only" | "side_only" | "classic_mid" | "gate_center" | "fast_center" | "stft_center"
                            ) {
                                let c = rt.center_extractor.process_sample(in_l, in_r, algo, focus);
                                (c, c * center_gain * phase_sign, c * center_gain * phase_sign)
                            } else {
                                rt.center_extractor.process_sample(in_l, in_r, "off", focus);
                                (0.0, 0.0, 0.0)
                            };
                            let c_act = rt.center_extractor.last_center_activity();
                            (rl, rr) = live_rear.step(in_l, in_r, c_act, amb);
                            side_l = rl;
                            side_r = rr;
                            raw_sub = rt.woofer_crossover.process_mono_mode(mid, s.strict_sub_only);
                            rt.lfe_fold_lp.process_mono(0.0);
                            lfe_fold_live = 0.0;
                            mono_mix = mid;
                        }

                        // Subtract extracted Center from Front L/R so Center-only audio never leaks into Front speakers,
                        // and attenuate genuine out-of-phase Surround cues from Front L/R so Rear/Back cues isolate cleanly.
                        let surr_cancel = if !use_discrete_mc && live_has_rear && s.strict_isolation_v1 {
                            live_rear.surround_front_cancel()
                        } else {
                            0.0
                        };
                        let (mut front_l_iso, mut front_r_iso) = if !use_discrete_mc && live_has_center {
                            let (mut dl, mut dr) = (in_l, in_r);
                            if algo == "stft_center" {
                                rt.stft_align_delay.process(&mut dl, &mut dr, 511);
                            }
                            let strict_no_bleed = s.strict_isolation_v1 && s.center_bleed_ext <= 0.001;
                            let bleed = if strict_no_bleed { 0.0_f32 } else { s.center_bleed_ext.clamp(0.0, 1.0) as f32 };
                            let sub_c = raw_c * (1.0 - bleed);
                            let mut fl_i = dl - sub_c;
                            let mut fr_i = dr - sub_c;
                            if !live_has_woo && !strict_no_bleed {
                                let bass_c = rt.stereo_bass_lp.process_mono(raw_c);
                                fl_i += bass_c * (1.0 - bleed);
                                fr_i += bass_c * (1.0 - bleed);
                            } else {
                                rt.stereo_bass_lp.process_mono(0.0);
                            }
                            (fl_i, fr_i)
                        } else {
                            if !use_discrete_mc {
                                rt.stereo_bass_lp.process_mono(0.0);
                            }
                            (in_l, in_r)
                        };
                        if surr_cancel > 0.001 {
                            let keep = (1.0 - surr_cancel).clamp(0.0, 1.0);
                            front_l_iso *= keep;
                            front_r_iso *= keep;
                        }

                        if s.swap_laptop_lr {
                            std::mem::swap(&mut out_l, &mut out_r);
                        }

                        rt.laptop_eq.process_stereo(&mut out_l, &mut out_r, eq_on);
                        let raw_eq_l = out_l;
                        let raw_eq_r = out_r;
                        if muted {
                            // Silence only affects Center roles below via role_is_enabled_unmuted_for
                        }

                        rt.rear_filter.process_stereo(&mut rl, &mut rr);
                        rt.rear_filter.process_stereo(&mut side_l, &mut side_r);
                        let (rl_pre, rr_pre) = (rl * rear_gain, rr * rear_right_gain);
                        let (sl_pre, sr_pre) = (side_l * rear_gain, side_r * rear_right_gain);
                        let (rl_use, rr_use) = if single_rear_blend && !use_discrete_mc {
                            let mono_2ch = live_rear.mono_from_pair(in_l, in_r, amb, rl, rr);
                            (mono_2ch * rear_gain, mono_2ch * rear_right_gain)
                        } else {
                            (rl_pre, rr_pre)
                        };
                        // Render primary master output across ALL role/bus bindings assigned to this physical speaker
                        let (mut m_out_l, mut m_out_r) = (0.0_f32, 0.0_f32);
                        let mut any_primary_active = false;
                        for &(p_role, p_bus) in &primary_bindings {
                            let role_on = role_is_enabled_unmuted_for(&s, p_role, master_m, split_front)
                                && !(p_role == SpeakerRole::Center && s.center_algorithm == "off");
                            if !role_on {
                                continue;
                            }
                            any_primary_active = true;
                            let (rl_b, rr_b) = match p_role {
                                SpeakerRole::Center => (raw_eq_l, raw_eq_r),
                                SpeakerRole::MonoAll => {
                                    let m = mono_mix * mirror_gain;
                                    (m, m)
                                }
                                SpeakerRole::MirrorAll => (in_l * mirror_gain, in_r * mirror_gain),
                                SpeakerRole::FrontLR => (front_l_iso * mirror_gain, front_r_iso * fr_gain),
                                SpeakerRole::FrontLeft => {
                                    let f = front_l_iso * mirror_gain;
                                    (f, f)
                                }
                                SpeakerRole::FrontRight => {
                                    let f = front_r_iso * fr_gain;
                                    (f, f)
                                }
                                SpeakerRole::SideLeft => (sl_pre, sl_pre),
                                SpeakerRole::SideRight => (sr_pre, sr_pre),
                                SpeakerRole::RearLeft => {
                                    let src_r = if single_rear_blend && !use_discrete_mc {
                                        rl_use
                                    } else {
                                        rl * rear_gain
                                    };
                                    (src_r, src_r)
                                }
                                SpeakerRole::RearRight => {
                                    let src_r = if single_rear_blend && !use_discrete_mc {
                                        rr_use
                                    } else {
                                        rr * rear_right_gain
                                    };
                                    (src_r, src_r)
                                }
                                SpeakerRole::Subwoofer => {
                                    let w = raw_sub * woofer_gain;
                                    (w, w)
                                }
                            };
                            let (bl_o, br_o) = apply_output_bus(p_bus, rl_b, rr_b);
                            m_out_l += bl_o;
                            m_out_r += br_o;
                        }
                        if any_primary_active {
                            m_out_l = rt.center_delay_l.process(m_out_l, lap_delay_s);
                            m_out_r = rt.center_delay_r.process(m_out_r, lap_delay_s);
                            let lap_ceil = if lap_is_bt { 0.86 } else { 0.94 };
                            m_out_l = soft_limit(rt.lap_lim_l.process_with_ceil(m_out_l, lap_ceil), s.soft_limiter);
                            m_out_r = soft_limit(rt.lap_lim_r.process_with_ceil(m_out_r, lap_ceil), s.soft_limiter);
                            if m_out_l.abs() > 0.96 || m_out_r.abs() > 0.96 {
                                blk_clip = true;
                            }
                        } else {
                            m_out_l = 0.0;
                            m_out_r = 0.0;
                        }
                        tmp_ren[i * 2] = m_out_l;
                        tmp_ren[i * 2 + 1] = m_out_r;
                        blk_lap_l += (m_out_l * m_out_l) as f64;
                        blk_lap_r += (m_out_r * m_out_r) as f64;

                        let (rl_pre, rr_pre) = (rl_use, rr_use);
                        rl = rt.rear_left_delay.process(rl_pre, rear_delay_s);
                        rr = rt.rear_right_delay.process(rr_pre, rear_right_delay_s);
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
                        let (m_rl, m_rr) = if single_rear_blend {
                            let mono = if use_discrete_mc {
                                0.707 * (rl + rr)
                            } else if rr_ready_now {
                                rl
                            } else {
                                rr
                            };
                            if rr_ready_now {
                                tmp_rear[i * 2] = mono;
                                tmp_rear[i * 2 + 1] = mono;
                                tmp_rear_r[i * 2] = 0.0;
                                tmp_rear_r[i * 2 + 1] = 0.0;
                                (mono, 0.0)
                            } else {
                                tmp_rear[i * 2] = 0.0;
                                tmp_rear[i * 2 + 1] = 0.0;
                                tmp_rear_r[i * 2] = mono;
                                tmp_rear_r[i * 2 + 1] = mono;
                                (0.0, mono)
                            }
                        } else if rrr_ready_now {
                            tmp_rear[i * 2] = rl;
                            tmp_rear[i * 2 + 1] = rl;
                            tmp_rear_r[i * 2] = rr;
                            tmp_rear_r[i * 2 + 1] = rr;
                            (rl, rr)
                        } else {
                            tmp_rear[i * 2] = rl;
                            tmp_rear[i * 2 + 1] = rr;
                            tmp_rear_r[i * 2] = 0.0;
                            tmp_rear_r[i * 2 + 1] = 0.0;
                            (rl, rr)
                        };
                        blk_rear_l += (m_rl * m_rl) as f64;
                        blk_rear_r += (m_rr * m_rr) as f64;

                        let sub_gate = if discrete_lfe_now {
                            1.0
                        } else if use_discrete_mc {
                            1.0
                        } else {
                            rt.sub_bass_gate.step(raw_sub, mid, s.strict_sub_only)
                        };
                        let raw_sub_pre = raw_sub * sub_gate * woofer_gain;
                        let sub = rt.woofer_delay.process(raw_sub_pre, woofer_delay_s);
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

                        for (s_idx, slot) in extra_slots.iter_mut().enumerate() {
                            let active = slot.active;
                            let dup_mul = per_slot_gain_diff_mul(
                                &s,
                                slot.target.role,
                                &slot.target.device_id,
                                split_front,
                                extra_dup_roles.get(s_idx).copied().unwrap_or(false),
                            );
                            let (mut sl_o, mut sr_o) = if !active {
                                (0.0, 0.0)
                            } else {
                                let (mut acc_l, mut acc_r) = (0.0_f32, 0.0_f32);
                                let fallback_bind = [(slot.target.role, slot.target.output_bus)];
                                let binds_iter: &[(SpeakerRole, OutputBus)] = if slot.bindings.is_empty() {
                                    &fallback_bind
                                } else {
                                    &slot.bindings
                                };
                                for &(b_role, b_bus) in binds_iter {
                                    let (rl_s, rr_s) = match b_role {
                                        SpeakerRole::MonoAll => {
                                            let m = mono_mix * mirror_gain;
                                            (m, m)
                                        }
                                        SpeakerRole::MirrorAll => (in_l * mirror_gain, in_r * mirror_gain),
                                        SpeakerRole::SideLeft => (sl_pre, sl_pre),
                                        SpeakerRole::SideRight => (sr_pre, sr_pre),
                                        SpeakerRole::RearLeft => (rl_pre, rl_pre),
                                        SpeakerRole::RearRight => (rr_pre, rr_pre),
                                        SpeakerRole::Subwoofer => (raw_sub_pre, raw_sub_pre),
                                        SpeakerRole::FrontLeft => ((front_l_iso + lfe_fold_live) * mirror_gain, (front_l_iso + lfe_fold_live) * mirror_gain),
                                        SpeakerRole::FrontRight => ((front_r_iso + lfe_fold_live) * fr_gain, (front_r_iso + lfe_fold_live) * fr_gain),
                                        SpeakerRole::FrontLR => ((front_l_iso + lfe_fold_live) * mirror_gain, (front_r_iso + lfe_fold_live) * fr_gain),
                                        SpeakerRole::Center => (raw_eq_l, raw_eq_r),
                                    };
                                    let (bl_o, br_o) = apply_output_bus(b_bus, rl_s, rr_s);
                                    acc_l += bl_o;
                                    acc_r += br_o;
                                }
                                (acc_l, acc_r)
                            };
                            let extra_ds = (slot.applied_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                            sl_o = slot.delay_l.process(sl_o * dup_mul, extra_ds);
                            sr_o = slot.delay_r.process(sr_o * dup_mul, extra_ds);
                            if !active {
                                sl_o = 0.0;
                                sr_o = 0.0;
                            } else {
                                let out_ceil = match slot.target.role {
                                    SpeakerRole::RearLeft | SpeakerRole::RearRight => 0.86,
                                    _ => 0.90,
                                };
                                let out_mul = match slot.target.role {
                                    SpeakerRole::RearLeft | SpeakerRole::RearRight => 0.96,
                                    SpeakerRole::Subwoofer => 0.95,
                                    _ => 1.0,
                                };
                                sl_o = soft_limit(slot.lim_l.process_with_ceil(sl_o, out_ceil), s.soft_limiter) * out_mul;
                                sr_o = soft_limit(slot.lim_r.process_with_ceil(sr_o, out_ceil), s.soft_limiter) * out_mul;
                                if sl_o.abs() > 0.985 || sr_o.abs() > 0.985 {
                                    slot.clipping = true;
                                }
                            }
                            slot.out_buf[i * 2] = sl_o;
                            slot.out_buf[i * 2 + 1] = sr_o;
                            slot.rms_sq += (sl_o * sl_o + sr_o * sr_o) as f64 * 0.5;
                        }
                    }

                    if let Some(ref lap_render) = lap_render_opt {
                        if lap_master_resamp.needs_resample() {
                            lap_master_resamp.push_48k(&tmp_ren, avail_frames);
                            let dev_slice = lap_master_resamp.take_dev_slice(write_dev_frames);
                            let dev_cnt = dev_slice.len() / 2;
                            if dev_cnt > 0 {
                                unsafe {
                                    if let Ok(out_ptr) = lap_render.GetBuffer(dev_cnt as u32) {
                                        if !out_ptr.is_null() {
                                            ptr::copy_nonoverlapping(dev_slice.as_ptr(), out_ptr as *mut f32, dev_cnt * 2);
                                            let _ = lap_render.ReleaseBuffer(dev_cnt as u32, 0);
                                        }
                                    }
                                }
                                lap_master_resamp.consume_dev(dev_cnt);
                            }
                        } else {
                            unsafe {
                                if let Ok(out_ptr) = lap_render.GetBuffer(avail_frames as u32) {
                                    if !out_ptr.is_null() {
                                        ptr::copy_nonoverlapping(tmp_ren.as_ptr(), out_ptr as *mut f32, avail_frames * 2);
                                        let _ = lap_render.ReleaseBuffer(avail_frames as u32, 0);
                                    }
                                }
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
                    let inv_blk = 1.0 / (avail_frames as f64);
                    for slot in &mut extra_slots {
                        slot.rms_smooth = smooth_meter(slot.rms_smooth, (slot.rms_sq * inv_blk).sqrt());
                        slot.push_block(avail_frames);
                        if slot.take_stream_lost() {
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
                    // Protect BT against underrun without prematurely draining ring cushion during brief lap wait ticks
                    if !pkt_flowing || !ring_primed {
                        rt.bt_rear_out.push_and_drain(&[], 0);
                        rt.bt_rear_right_out.push_and_drain(&[], 0);
                        rt.bt_woofer_out.push_and_drain(&[], 0);
                        for slot in &mut extra_slots {
                            slot.push_block(0);
                        }
                    } else {
                        rt.bt_rear_out.service_if_low();
                        rt.bt_rear_right_out.service_if_low();
                        rt.bt_woofer_out.service_if_low();
                        for slot in &mut extra_slots {
                            slot.service_idle();
                        }
                    }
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
                        if slot.take_stream_lost() {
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

                    if !pkt_flowing {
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
                }

                telemetry_tick += 1;
                if telemetry_tick >= 6 {
                    telemetry_tick = 0;
                    let has_sig = last_audio_time.elapsed() < Duration::from_millis(450);
                    let buf_ms = ((rt.ring_fill + pad_frames as usize) as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                    rt.center_extractor.copy_spectrum16(&mut spec_copy);

                    let rr_ready = rt.bt_rear_out.is_ready();
                    let rrr_ready = rt.bt_rear_right_out.is_ready();
                    let wf_ready = rt.bt_woofer_out.is_ready();
                    let cap_spk_cnt = if is_loopback
                        && targets.iter().any(|tg| {
                            tg.device_id.eq_ignore_ascii_case(&ep.cap_id)
                                && !tg.device_id.eq_ignore_ascii_case(&primary_target.device_id)
                        })
                    {
                        1
                    } else {
                        0
                    };
                    let conn_count = (if primary_is_wasapi { 1 } else { 0 })
                        + cap_spk_cnt
                        + if rr_ready { 1 } else { 0 }
                        + if rrr_ready { 1 } else { 0 }
                        + if wf_ready { 1 } else { 0 }
                        + extra_slots.iter().filter(|sl| sl.is_ready()).count();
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
                        queue_ms: primary_queue_ms + algo_lat,
                    };
                    let rear_in = EndpointTimingInput {
                        active: rr_ready && s.enable_rear && !master_m && !s.mute_rear,
                        device_id: ep.rear_id.clone(),
                        is_bluetooth: rt.bt_rear_out.is_bluetooth(),
                        reported_stream_ms: rt.bt_rear_out.reported_stream_ms(),
                        queue_ms: rt.bt_rear_out.target_queue_ms(),
                    };
                    let rr_in = EndpointTimingInput {
                        active: rrr_ready && s.enable_rear && !master_m && !s.mute_rear_right,
                        device_id: ep.rear_right_id.clone(),
                        is_bluetooth: rt.bt_rear_right_out.is_bluetooth(),
                        reported_stream_ms: rt.bt_rear_right_out.reported_stream_ms(),
                        queue_ms: rt.bt_rear_right_out.target_queue_ms(),
                    };
                    let w_in = EndpointTimingInput {
                        active: wf_ready && s.enable_woofer && !master_m && !s.mute_woofer,
                        device_id: ep.woofer_id.clone(),
                        is_bluetooth: rt.bt_woofer_out.is_bluetooth(),
                        reported_stream_ms: rt.bt_woofer_out.reported_stream_ms(),
                        queue_ms: rt.bt_woofer_out.target_queue_ms(),
                    };
                    let plan = compute_channel_alignment(&s, &front_in, &center_in, &rear_in, &rr_in, &w_in);
                    let mut bt_drift = if rear_in.active {
                        rt.bt_rear_out.drift_ppm()
                    } else if rr_in.active {
                        rt.bt_rear_right_out.drift_ppm()
                    } else if w_in.active && rt.bt_woofer_out.is_bluetooth() {
                        rt.bt_woofer_out.drift_ppm()
                    } else {
                        0.0
                    };
                    let mut live_bt_floor = plan.min_floor_delay_ms;
                    for sl in &extra_slots {
                        if sl.output.is_ready() && sl.active && sl.target.is_bluetooth {
                            if sl.path_ms > live_bt_floor {
                                live_bt_floor = sl.path_ms;
                            }
                            let dr = sl.output.drift_ppm();
                            if dr.abs() > bt_drift.abs() {
                                bt_drift = dr;
                            }
                        }
                    }
                    if bt_drift == 0.0 && !plan.any_bt_active && !extra_slots.iter().any(|sl| sl.output.is_ready() && sl.target.is_bluetooth) {
                        bt_drift = rt.drift_ppm;
                    }

                    let mute_warn = self.build_windows_mute_warning(&[
                        &ep.cap_id,
                        &ep.ext_id,
                        &ep.lap_id,
                        if rr_ready { &ep.rear_id } else { "" },
                        if rrr_ready { &ep.rear_right_id } else { "" },
                        if wf_ready { &ep.woofer_id } else { "" },
                    ]);
                    let bt_default_tip_name = targets
                        .iter()
                        .find(|tg| tg.is_bluetooth && tg.role != SpeakerRole::Subwoofer)
                        .map(|tg| tg.device_name.as_str())
                        .unwrap_or("your Bluetooth speaker");
                    let loopback_sync_note = build_live_loopback_isolation_note(
                        is_loopback,
                        ep.virtual_bridge_active,
                        ep.virtual_bridge_installed,
                        &ep.cap_id,
                        ep.cap_name.trim_end_matches(" (Loopback)"),
                        cap_is_bt,
                        &targets,
                        &primary_target.device_id,
                        last_live_bt_active || plan.any_bt_active,
                        bt_default_tip_name,
                    );
                    let warn = combine_warnings(
                        &combine_warnings(&ep.virtual_bridge_warning, &live_bt_warn),
                        &combine_warnings(&mute_warn, &loopback_sync_note),
                    );
                    let ms = build_media_state(&self.media.lock().unwrap());
                    let (ext_aud_id, ext_aud_name) = self.probe_external_audio_source();
                    let mut g = self.shared.lock().unwrap();
                    let auto_sync_snap = g.auto_sync.clone();
                    let mut t = EngineTelemetry::default();
                    t.running = true;
                    t.mode = "live".to_string();
                    t.active_external_audio_dev_id = ext_aud_id;
                    t.active_external_audio_dev_name = ext_aud_name;
                    t.status = if ep.virtual_bridge_active {
                        if has_sig {
                            format!("Virtual Master · {conn_count} Active{gain_tag}")
                        } else {
                            format!("Virtual Master · {conn_count} Ready")
                        }
                    } else if has_sig {
                        format!("Running · {conn_count} Active{gain_tag}")
                    } else {
                        format!("Waiting · {conn_count} Connected")
                    };
                    t.sample_rate = TARGET_SAMPLE_RATE;
                    t.signal_detected = has_sig;
                    t.buffer_fill_ms = ((rt.ring_fill as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64) * 10.0).round() / 10.0;
                    let any_bt_live = last_live_bt_active || plan.any_bt_active;
                    t.estimated_latency_ms = ((buf_ms + algo_lat + last_live_lap_ms) * 10.0).round() / 10.0;
                    t.drift_ppm = (bt_drift * 10.0).round() / 10.0;
                    t.any_bt_active = any_bt_live;
                    t.bt_bypass_active = !any_bt_live;
                    t.min_floor_delay_ms = (live_bt_floor.max(last_live_floor_ms) * 10.0).round() / 10.0;
                    t.active_align_delay_ms = (last_live_lap_ms * 10.0).round() / 10.0;
                    t.calibrated_rear = last_live_cal_rear || plan.calibrated_rear;
                    t.sync_note = if ep.virtual_bridge_active {
                        if !any_bt_live {
                            format!(
                                "Virtual Master Bridge ({}) active (~{:.1} ms) — wired/laptop speakers synchronized",
                                ep.virtual_bridge_driver, buf_ms + algo_lat
                            )
                        } else {
                            format!(
                                "Virtual Master Bridge ({}) active — all Bluetooth & wired speakers timed by CenterStage (~{:.0} ms path)",
                                ep.virtual_bridge_driver, t.min_floor_delay_ms
                            )
                        }
                    } else if !any_bt_live {
                        format!(
                            "Wired-only ultra-low latency (~{:.1} ms) — Bluetooth compensation bypassed",
                            buf_ms + algo_lat
                        )
                    } else if cap_is_bt && last_live_lap_ms > 1.0 {
                        format!(
                            "BT-first Live sync active — Windows feeds Bluetooth first, fast wired speaker delayed +{:.1} ms to match (~{:.0} ms path)",
                            last_live_lap_ms, t.min_floor_delay_ms
                        )
                    } else if is_loopback && !ep.virtual_bridge_active && !cap_is_bt && !loopback_sync_note.is_empty() {
                        format!(
                            "Unsynced browser output: Windows plays {} directly before Bluetooth (~{:.0} ms gap) — use Cinema 5.1 for 0 ms Dolby sync",
                            ep.cap_name.trim_end_matches(" (Loopback)"),
                            t.min_floor_delay_ms
                        )
                    } else {
                        format!(
                            "BT synced (~{:.0} ms path) — faster wired/laptop speakers aligned (+{:.1} ms); disconnect BT for instant bypass",
                            t.min_floor_delay_ms, last_live_lap_ms
                        )
                    };
                    let primary_is_front_like = matches!(
                        primary_target.role,
                        SpeakerRole::FrontLR
                            | SpeakerRole::FrontLeft
                            | SpeakerRole::FrontRight
                            | SpeakerRole::MonoAll
                            | SpeakerRole::MirrorAll
                    );
                    let lap_applied_ms = (last_live_lap_ms.max(0.0) * 10.0).round() / 10.0;
                    let lap_path_ms = ((buf_ms + algo_lat) * 10.0).round() / 10.0;
                    t.applied_delay_front_ms = if primary_is_front_like { lap_applied_ms } else { 0.0 };
                    t.applied_delay_center_ms = if primary_is_front_like { 0.0 } else { lap_applied_ms };
                    t.applied_delay_rear_ms = (last_live_rear_ms.max(0.0) * 10.0).round() / 10.0;
                    t.applied_delay_rear_right_ms = (last_live_rr_ms.max(0.0) * 10.0).round() / 10.0;
                    t.applied_delay_woofer_ms = (last_live_w_ms.max(0.0) * 10.0).round() / 10.0;
                    t.path_latency_front_ms = if primary_is_front_like { lap_path_ms } else { 0.0 };
                    t.path_latency_center_ms = if primary_is_front_like { 0.0 } else { lap_path_ms };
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
                    t.ext_right = if (if split_front { s.mute_front_right } else { s.mute_external }) || master_m {
                        0.0
                    } else {
                        rms_in_r
                    };
                    t.lap_left = rms_lap_l;
                    t.lap_right = rms_lap_r;
                    t.rear_left = if rr_ready { rms_rear_l } else { 0.0 };
                    t.rear_right = if rrr_ready { rms_rear_r } else { 0.0 };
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
                    // Report primary master speaker across all its assigned role/bus bindings
                    for &(p_role, p_bus) in &primary_bindings {
                        let p_lvl = match p_bus {
                            OutputBus::Left => rms_lap_l,
                            OutputBus::Right => rms_lap_r,
                            OutputBus::Both => rms_lap_l.max(rms_lap_r),
                        };
                        spk_rows.push(ActiveSpeakerStatus {
                            device_id: primary_target.device_id.clone(),
                            device_name: primary_target.device_name.clone(),
                            role: p_role,
                            output_bus: p_bus,
                            is_bluetooth: lap_is_bt,
                            path_latency_ms: if p_role == SpeakerRole::Center {
                                t.path_latency_center_ms
                            } else {
                                ((buf_ms + lap_stream_lat_ms) * 10.0).round() / 10.0
                            },
                            applied_delay_ms: (last_live_lap_ms.max(0.0) * 10.0).round() / 10.0,
                            drift_ppm: 0.0,
                            level: p_lvl,
                            clipping: lap_clip,
                        });
                    }
                    // Include loopback capture target cleanly if it was also one of user's configured speakers
                    if is_loopback {
                        if let Some(cap_spk) = targets.iter().find(|tg| {
                            tg.device_id.eq_ignore_ascii_case(&ep.cap_id)
                                && !tg.device_id.eq_ignore_ascii_case(&primary_target.device_id)
                        }) {
                            let cap_lvl = match cap_spk.role {
                                SpeakerRole::FrontLeft => t.ext_left,
                                SpeakerRole::FrontRight => t.ext_right,
                                _ => rms_in_l.max(rms_in_r),
                            };
                            spk_rows.push(ActiveSpeakerStatus {
                                device_id: cap_spk.device_id.clone(),
                                device_name: cap_spk.device_name.clone(),
                                role: cap_spk.role,
                                is_bluetooth: cap_spk.is_bluetooth,
                                path_latency_ms: 0.0,
                                applied_delay_ms: 0.0,
                                drift_ppm: 0.0,
                                level: cap_lvl,
                                clipping: false,
                                output_bus: Default::default(),
                            });
                        }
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
                            output_bus: Default::default(),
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
                            output_bus: Default::default(),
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
                            output_bus: Default::default(),
                        });
                    }
                    for slot in &extra_slots {
                        if slot.is_ready() {
                            spk_rows.push(ActiveSpeakerStatus {
                                device_id: slot.target.device_id.clone(),
                                device_name: slot.target.device_name.clone(),
                                role: slot.target.role,
                                is_bluetooth: slot.target.is_bluetooth,
                                path_latency_ms: (slot.path_ms * 10.0).round() / 10.0,
                                applied_delay_ms: (slot.applied_ms * 10.0).round() / 10.0,
                                drift_ppm: (slot.drift_ppm() * 10.0).round() / 10.0,
                                level: slot.rms_smooth,
                                clipping: slot.clipping,
                                output_bus: slot.target.output_bus,
                            });
                            match slot.target.role {
                                SpeakerRole::FrontLeft => t.ext_left = slot.rms_smooth,
                                SpeakerRole::FrontRight => t.ext_right = slot.rms_smooth,
                                SpeakerRole::FrontLR | SpeakerRole::MirrorAll => {
                                    t.ext_left = slot.rms_smooth;
                                    t.ext_right = slot.rms_smooth;
                                }
                                SpeakerRole::Center => {
                                    t.lap_left = slot.rms_smooth;
                                    t.lap_right = slot.rms_smooth;
                                }
                                _ => {}
                            }
                        }
                    }
                    t.any_bt_active = plan.any_bt_active
                        || spk_rows.iter().any(|sp| sp.is_bluetooth);
                    t.bt_bypass_active = !t.any_bt_active;
                    if last_live_floor_ms > t.min_floor_delay_ms {
                        t.min_floor_delay_ms = (last_live_floor_ms * 10.0).round() / 10.0;
                    }
                    let cap_cal_air = if cap_is_bt {
                        lookup_calibrated_offset(&s.calibrated_device_offsets_ms, &ep.cap_id)
                    } else {
                        None
                    };
                    let bt_sw_ms = if t.bt_bypass_active {
                        0.0
                    } else {
                        let slot_q = [
                            if rr_ready { rt.bt_rear_out.target_queue_ms() } else { 0.0 },
                            if rrr_ready { rt.bt_rear_right_out.target_queue_ms() } else { 0.0 },
                            if wf_ready && rt.bt_woofer_out.is_bluetooth() {
                                rt.bt_woofer_out.target_queue_ms()
                            } else {
                                0.0
                            },
                            extra_slots
                                .iter()
                                .filter(|sl| sl.output.is_ready() && sl.target.is_bluetooth)
                                .map(|sl| sl.output.target_queue_ms())
                                .fold(0.0_f64, f64::max),
                            if cap_is_bt { 20.0 } else { 0.0 },
                        ]
                        .into_iter()
                        .fold(0.0_f64, f64::max);
                        (slot_q + buf_ms + algo_lat).max(0.0)
                    };
                    let bt_hw_ms = if t.bt_bypass_active {
                        0.0
                    } else if let Some(cal) = cap_cal_air {
                        cal
                    } else {
                        (last_live_floor_ms - bt_sw_ms).max(0.0)
                    };
                    t.bt_software_delay_ms = (bt_sw_ms * 10.0).round() / 10.0;
                    t.bt_hardware_floor_ms = (bt_hw_ms * 10.0).round() / 10.0;
                    t.active_speakers = spk_rows;
                    t.adapter_blocked_bt_ids = g.adapter_blocked_bt_ids.clone();
                    t.virtual_bridge_installed = ep.virtual_bridge_installed;
                    t.virtual_bridge_driver = ep.virtual_bridge_driver.clone();
                    t.virtual_bridge_active = ep.virtual_bridge_active;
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
            if let Some(ref lc) = lap_client_opt {
                let _ = lc.Stop();
            }
        }
        rt.bt_rear_out.close();
        rt.bt_rear_right_out.close();
        rt.bt_woofer_out.close();
        for slot in &mut extra_slots {
            slot.close_slot();
        }
        self.bt_rear_ready.store(false, Ordering::Relaxed);
        self.bt_rear_right_ready.store(false, Ordering::Relaxed);
        self.bt_woofer_ready.store(false, Ordering::Relaxed);
        res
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

        // Choose Master Clock endpoint: prefer wired low-latency WASAPI endpoint, else BT WASAPI;
        // if ONLY mobile Wi-Fi endpoints exist, run software 10 ms frame pacing cleanly.
        let grouped_targets = group_targets_by_device(targets);
        let has_wasapi_master = grouped_targets.iter().any(|(t, _)| !t.is_mobile_dev());
        let mut master_idx = grouped_targets
            .iter()
            .position(|(t, _)| !t.is_bluetooth && !t.is_mobile_dev())
            .or_else(|| grouped_targets.iter().position(|(t, _)| !t.is_mobile_dev()))
            .unwrap_or(0);
        let mut master_opt = None;
        if has_wasapi_master {
            if let Some((t, _)) = grouped_targets.get(master_idx) {
                if !t.is_mobile_dev() {
                    master_opt = open_low_latency_render_device(
                        &en,
                        &t.device_id,
                        &s_init.latency_mode,
                        TARGET_SAMPLE_RATE,
                        true,
                    );
                }
            }
            if master_opt.is_none() {
                for (idx, (t, _)) in grouped_targets.iter().enumerate() {
                    if t.is_mobile_dev() {
                        continue;
                    }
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
            if master_opt.is_none() {
                return Err("Could not initialize primary output speakers.".to_string());
            }
        }
        if let Some(ref master) = master_opt {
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
        }

        let mut slots: Vec<ManagedSlot> = Vec::with_capacity(grouped_targets.len());
        let mut split_bt_open_cnt = if master_opt.as_ref().map_or(false, |m| m.is_bluetooth) { 1usize } else { 0usize };
        let mut split_bt_warn = String::new();
        let mut split_blocked_bt_ids: Vec<String> = Vec::new();
        let mut split_offline_bt_ids: Vec<String> = Vec::new();
        for (idx, (t, binds)) in grouped_targets.iter().enumerate() {
            let mut slot = if has_wasapi_master && idx == master_idx {
                ManagedSlot::new_master(
                    t.clone(),
                    master_opt.as_ref().map_or(0.0, |m| m.reported_stream_latency_ms),
                )
            } else if t.is_mobile_dev() {
                ManagedSlot::open_mobile(t.clone(), Arc::clone(&self.mobile_bridge))
            } else {
                match ManagedSlot::open_secondary_deferred(&en, t.clone(), &s_init.latency_mode) {
                    Ok(sec) => {
                        if t.is_bluetooth {
                            split_bt_open_cnt += 1;
                        }
                        sec
                    }
                    Err(err) => {
                        if t.is_bluetooth {
                            if split_bt_open_cnt >= 1 {
                                split_bt_warn = format_adapter_limit_warning(&t.device_name, &err);
                                if !t.device_id.is_empty() {
                                    split_blocked_bt_ids.push(t.device_id.clone());
                                }
                            } else {
                                if split_bt_warn.is_empty() {
                                    split_bt_warn = format!(
                                        "Could not open Bluetooth audio stream for \"{}\": {}. Check Sound Settings or A2DP profile.",
                                        t.device_name, err
                                    );
                                }
                                if !t.device_id.is_empty() {
                                    split_offline_bt_ids.push(t.device_id.clone());
                                }
                            }
                        }
                        ManagedSlot::new_unopened(t.clone())
                    }
                }
            };
            slot.bindings = binds.clone();
            slots.push(slot);
        }
        if !split_blocked_bt_ids.is_empty() {
            let mut g = self.shared.lock().unwrap();
            for id in &split_blocked_bt_ids {
                if !g.adapter_blocked_bt_ids.iter().any(|b| b.eq_ignore_ascii_case(id)) {
                    g.adapter_blocked_bt_ids.push(id.clone());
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

        let (
            master_client_opt,
            master_render_opt,
            master_event,
            master_buf_frames,
            master_period_frames,
            master_dev_sr,
            mut master_live_stream_ms,
            master_is_bt,
        ) = match master_opt {
            Some(m) => (
                Some(m.client),
                Some(m.render),
                m.event,
                m.buf_frames,
                m.period_frames,
                m.dev_sr,
                m.reported_stream_latency_ms,
                m.is_bluetooth,
            ),
            None => (None, None, None, 1920u32, 480u32, TARGET_SAMPLE_RATE, 0.0, false),
        };
        let mut split_bt_wake_check = Instant::now();
        let mut master_lat_ticks = 0u32;
        let mut master_resamp = MasterResampler::new(master_dev_sr);
        let mut paused_flushed = false;
        let mut next_soft_tick = Instant::now();

        rt.clear_dsp_states();
        rt.clear_delays();
        rt.test_fade.configure(TARGET_SAMPLE_RATE as f64, 5.0);
        rt.test_fade.snap(0.0);
        rt.media_fade.configure(TARGET_SAMPLE_RATE as f64, 5.0);
        rt.media_fade.snap(0.0);
        for sl in &mut slots {
            if !sl.is_master && sl.is_ready() {
                sl.ensure_started();
            }
        }

        if let Some(ref mc) = master_client_opt {
            unsafe {
                let _ = mc.Start();
            }
        }
        for sl in &mut slots {
            if !sl.is_master && sl.is_ready() {
                sl.flush_to_equilibrium();
            }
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
                let (s, mode_cur, t_playing, t_channel, t_pan, t_vol, t_solo_id, t_solo_bus, t_epoch, m_epoch) = {
                    let g = self.shared.lock().unwrap();
                    (
                        g.settings.clone(),
                        g.mode.clone(),
                        g.tester_playing,
                        g.tester_channel.clone(),
                        g.tester_pan,
                        g.tester_volume,
                        g.solo_test_device_id.clone(),
                        g.solo_test_bus,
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
                        sl.flush_to_equilibrium();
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
                        sl.flush_to_equilibrium();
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
                    let active_bt_now = slots
                        .iter()
                        .filter(|sl| sl.is_ready() && sl.target.is_bluetooth)
                        .count();
                    let mut still_offline = Vec::with_capacity(split_offline_bt_ids.len());
                    for id in split_offline_bt_ids.drain(..) {
                        if split_blocked_bt_ids.iter().any(|b| b.eq_ignore_ascii_case(&id)) {
                            continue;
                        }
                        if get_device_by_id(&en, &id).is_some() {
                            if let Some(slot) = slots
                                .iter_mut()
                                .find(|sl| !sl.is_master && !sl.is_ready() && sl.target.device_id.eq_ignore_ascii_case(&id))
                            {
                                match slot.output.open_res(&en, &id, &s.latency_mode, TARGET_SAMPLE_RATE) {
                                    Ok(()) => {
                                        slot.delay_l.clear();
                                        slot.delay_r.clear();
                                        slot.lim_l.reset();
                                        slot.lim_r.reset();
                                        slot.output.flush_to_equilibrium();
                                        if split_blocked_bt_ids.is_empty() {
                                            split_bt_warn.clear();
                                        }
                                    }
                                    Err(err) => {
                                        if active_bt_now >= 1 {
                                            split_bt_warn = format_adapter_limit_warning(&slot.target.device_name, &err);
                                            split_blocked_bt_ids.push(id.clone());
                                            self.shared.lock().unwrap().adapter_blocked_bt_ids.push(id);
                                        } else {
                                            still_offline.push(id);
                                        }
                                    }
                                }
                            }
                        } else {
                            still_offline.push(id);
                        }
                    }
                    split_offline_bt_ids = still_offline;
                    update_bt_ready_flags(&slots);
                }

                let sleep_ms = sleep_ms_for_mode(&s.latency_mode);
                rt.laptop_eq.configure(TARGET_SAMPLE_RATE as f64, &s.laptop_eq);
                rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, effective_woofer_cutoff_hz(&s));
                rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);
                rt.lfe_fold_lp.configure(TARGET_SAMPLE_RATE as f64);
                rt.stereo_bass_lp.configure(TARGET_SAMPLE_RATE as f64);

                let (master_pad, dev_frames, frames) = if let Some(ref mc) = master_client_opt {
                    let mp = unsafe {
                        mc.GetCurrentPadding()
                            .map_err(|_| "Primary speakers disconnected.".to_string())?
                    };
                    master_lat_ticks = master_lat_ticks.wrapping_add(1);
                    if master_lat_ticks % 24 == 1 {
                        unsafe {
                            if let Ok(lat_hns) = mc.GetStreamLatency() {
                                if lat_hns > 0 {
                                    master_live_stream_ms = (lat_hns as f64) / 10_000.0;
                                }
                            }
                        }
                    }
                    let max_master_pad = if master_is_bt {
                        bt_master_pad_frames(&s.latency_mode, master_period_frames, master_buf_frames, master_dev_sr)
                    } else if master_buf_frames <= master_period_frames.saturating_mul(2) {
                        master_buf_frames
                    } else {
                        max_render_pad_frames(&s.latency_mode)
                            .clamp(master_period_frames.max(64), master_buf_frames)
                    };
                    let mut df = max_master_pad
                        .saturating_sub(mp)
                        .min(master_buf_frames.saturating_sub(mp));
                    if df > 2048 {
                        df = 2048;
                    }
                    let f = if master_resamp.needs_resample() {
                        master_resamp.src_frames_for_dev(df as usize) as u32
                    } else {
                        df
                    };
                    (mp, df, f)
                } else {
                    let now = Instant::now();
                    if now >= next_soft_tick {
                        next_soft_tick += Duration::from_millis(10);
                        if now.duration_since(next_soft_tick) > Duration::from_millis(40) {
                            next_soft_tick = now + Duration::from_millis(10);
                        }
                        (0, 480u32, 480u32)
                    } else {
                        (0, 0u32, 0u32)
                    }
                };
                let max_master_pad = if master_client_opt.is_none() {
                    480u32
                } else if master_is_bt {
                    bt_master_pad_frames(&s.latency_mode, master_period_frames, master_buf_frames, master_dev_sr)
                } else if master_buf_frames <= master_period_frames.saturating_mul(2) {
                    master_buf_frames
                } else {
                    max_render_pad_frames(&s.latency_mode)
                        .clamp(master_period_frames.max(64), master_buf_frames)
                };

                let master_m = self.master_mute.load(Ordering::Relaxed);
                let test_ramping_out = mode == "test" && !t_playing && !rt.test_fade.is_silent() && !last_test_ch.is_empty();
                let test_active_now = mode == "test" && (t_playing || test_ramping_out);
                let solo_active = ((!t_solo_id.is_empty() && t_playing) || (test_ramping_out && last_solo_active)) && test_active_now;
                let master_queue_ms = if master_client_opt.is_some() {
                    (max_master_pad as f64) * 1000.0 / (master_dev_sr.max(8000) as f64)
                } else {
                    0.0
                };

                let mut any_bt_active = false;
                let mut calibrated_rear = false;
                let mut floor_ms = 0.0_f64;

                let mut has_ext = false;
                let mut has_lap = false;
                let mut has_rear_l = false;
                let mut has_rear_r = false;
                let mut has_woofer = false;

                let split_front = has_split_front_speakers(targets);
                for slot in &mut slots {
                    slot.rms_sq = 0.0;
                    slot.rms_l_sq = 0.0;
                    slot.rms_r_sq = 0.0;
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
                        role_is_enabled_unmuted_for(&s, role, master_m, split_front)
                    };
                    slot.active = is_active;
                    if let Some(ref mb) = slot.mobile_bridge {
                        slot.queue_ms = mb.live_transport_buf_ms(&slot.target.device_id);
                        slot.stream_ms = mb.output_lat_ms(&slot.target.device_id);
                        slot.path_ms = if is_active {
                            compute_mobile_path_ms(&s, mb, &slot.target.device_id)
                        } else {
                            0.0
                        };
                    } else {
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
                        if is_active && slot.target.is_bluetooth {
                            any_bt_active = true;
                            if matches!(role, SpeakerRole::RearLeft | SpeakerRole::RearRight | SpeakerRole::Subwoofer) && cal {
                                calibrated_rear = true;
                            }
                        }
                    }

                    if is_active {
                        if slot.path_ms > floor_ms {
                            floor_ms = slot.path_ms;
                        }
                        match role {
                            SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight => has_ext = true,
                            SpeakerRole::Center => has_lap = true,
                            SpeakerRole::SideLeft | SpeakerRole::RearLeft => has_rear_l = true,
                            SpeakerRole::SideRight | SpeakerRole::RearRight => has_rear_r = true,
                            SpeakerRole::Subwoofer => has_woofer = true,
                            SpeakerRole::MonoAll | SpeakerRole::MirrorAll => {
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
                    if read_media {
                        paused_flushed = false;
                    } else if mode == "media" && !test_active_now && rt.media_fade.is_silent() && !paused_flushed {
                        paused_flushed = true;
                        for sl in &mut slots {
                            sl.delay_l.clear();
                            sl.delay_r.clear();
                        }
                    }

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
                        let mut mid_2ch_in = 0.0_f32;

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
                                mid_2ch_in = 0.5 * (l2 + r2);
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
                                    // Avoid double-bleeding c2 when Matrix.Ext*.FC already adds bleed; honor strict 0% Center bleed
                                    let strict_no_bleed = s.strict_isolation_v1 && s.center_bleed_ext <= 0.001 && has_lap;
                                    let net_bleed_l = if strict_no_bleed { 0.0 } else { s.center_bleed_ext.max(s.matrix.ext_left.fc).clamp(0.0, 1.0) as f32 };
                                    let net_bleed_r = if strict_no_bleed { 0.0 } else { s.center_bleed_ext.max(s.matrix.ext_right.fc).clamp(0.0, 1.0) as f32 };
                                    let sub_l = if strict_no_bleed || s.matrix.ext_left.fc > 0.001 { 1.0 } else { 1.0 - net_bleed_l };
                                    let sub_r = if strict_no_bleed || s.matrix.ext_right.fc > 0.001 { 1.0 } else { 1.0 - net_bleed_r };
                                    fl = dl - c2 * sub_l;
                                    fr = dr - c2 * sub_r;
                                    fc = c2;
                                    if !has_woofer && has_ext && !strict_no_bleed {
                                        let sub_c = rt.stereo_bass_lp.process_mono(c2);
                                        fl += sub_c * (1.0 - net_bleed_l);
                                        fr += sub_c * (1.0 - net_bleed_r);
                                    } else {
                                        rt.stereo_bass_lp.process_mono(0.0);
                                    }
                                }
                                if has_woofer && !solo_active {
                                    lfe = 0.5 * (l2 + r2);
                                }
                                if !solo_active && s.enable_rear && (s.rear_ambient_mix > 0.01 || s.live_stereo_surround) {
                                    let amb_m = if s.rear_ambient_mix > 0.01 {
                                        s.rear_ambient_mix.clamp(0.0, 1.0) as f32
                                    } else {
                                        0.55_f32
                                    };
                                    let (m_sl, m_sr) = rt.media_rear_extractor.step(
                                        l2,
                                        r2,
                                        rt.center_extractor.last_center_activity(),
                                        amb_m,
                                    );
                                    sl = m_sl;
                                    sr = m_sr;
                                    if s.strict_isolation_v1 && (has_rear_l || has_rear_r) {
                                        let keep = (1.0 - rt.media_rear_extractor.surround_front_cancel()).clamp(0.0, 1.0);
                                        fl *= keep;
                                        fr *= keep;
                                    }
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
                        let is_discrete_mc = is_strict_discrete_test || (read_media && m_ch >= 3);
                        let lfe_stem_in = if read_media && m_ch >= 3 && has_woofer && !solo_active && !is_strict_discrete_test {
                            let front_mid = 0.5 * (fl + fr);
                            let front_g = rt.sub_bass_gate.step(
                                rt.stereo_bass_lp.process_mono(front_mid),
                                front_mid,
                                s.strict_sub_only,
                            );
                            lfe * 1.45 + front_mid * front_g * 0.85
                        } else {
                            lfe
                        };
                        let stems = {
                            let mut st = compute_discrete_stem_outputs(
                                &s,
                                rt,
                                is_strict_discrete_test,
                                is_discrete_mc,
                                mode == "media" && !solo_active,
                                is_sync_or_solo,
                                solo_active,
                                has_ext,
                                has_lap,
                                has_rear_l,
                                has_rear_r,
                                has_woofer,
                                single_rear_blend,
                                [fl, fr, fc, lfe_stem_in, sl, sr, bl, br],
                            );
                            if read_media && m_ch == 2 && has_woofer && !solo_active {
                                let woo_g_cur = db_to_linear(s.woofer_gain_db).max(1e-4);
                                let g = rt.sub_bass_gate.step(
                                    st.wl / woo_g_cur,
                                    mid_2ch_in,
                                    s.strict_sub_only,
                                );
                                st.wl *= g;
                            }
                            if read_media && m_ch >= 3 && !is_strict_discrete_test && !solo_active {
                                st.rl *= 1.65;
                                st.rr *= 1.65;
                            }
                            st
                        };
                        let ml = (fl + 0.707 * fc + if !has_woofer { 0.50 * lfe } else { 0.30 * lfe } + 0.65 * (sl + bl)) * ext_gain;
                        let mr = (fr + 0.707 * fc + if !has_woofer { 0.50 * lfe } else { 0.30 * lfe } + 0.65 * (sr + br)) * ext_gain;

                        for slot in &mut slots {
                            let (mut ol, mut or_) = if !slot.active {
                                (0.0_f32, 0.0_f32)
                            } else if solo_active {
                                apply_output_bus(t_solo_bus, fl, fr)
                            } else {
                                let (mut acc_l, mut acc_r) = (0.0_f32, 0.0_f32);
                                let fallback_bind = [(slot.target.role, slot.target.output_bus)];
                                let binds_iter: &[(SpeakerRole, OutputBus)] = if slot.bindings.is_empty() {
                                    &fallback_bind
                                } else {
                                    &slot.bindings
                                };
                                for &(b_role, b_bus) in binds_iter {
                                    let (rl_s, rr_s) = match b_role {
                                        SpeakerRole::FrontLR => (stems.el, stems.er),
                                        SpeakerRole::FrontLeft => (stems.el, stems.el),
                                        SpeakerRole::FrontRight => {
                                            let fr_scale = if split_front {
                                                db_to_linear(s.front_right_gain_db) / ext_gain.max(1e-6)
                                            } else {
                                                1.0
                                            };
                                            (stems.er * fr_scale, stems.er * fr_scale)
                                        }
                                        SpeakerRole::Center => (stems.ll, stems.lr),
                                        SpeakerRole::SideLeft => (stems.sl_out, stems.sl_out),
                                        SpeakerRole::SideRight => (stems.sr_out, stems.sr_out),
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
                                        SpeakerRole::MonoAll => {
                                            let m = if mode == "test" && test_active_now && eff_ch_name == "sync" {
                                                fc
                                            } else {
                                                stems.mono_all
                                            };
                                            (m, m)
                                        }
                                        SpeakerRole::MirrorAll => {
                                            if mode == "test" && test_active_now && eff_ch_name != "sync" {
                                                (0.0, 0.0)
                                            } else {
                                                (ml, mr)
                                            }
                                        }
                                    };
                                    let (bl_o, br_o) = apply_output_bus(b_bus, rl_s, rr_s);
                                    acc_l += bl_o;
                                    acc_r += br_o;
                                }
                                (acc_l, acc_r)
                            };

                            let ds = (slot.applied_ms * TARGET_SAMPLE_RATE as f64) / 1000.0;
                            ol = slot.delay_l.process(ol, ds);
                            or_ = slot.delay_r.process(or_, ds);

                            if !slot.active {
                                ol = 0.0;
                                or_ = 0.0;
                            } else {
                                let m_mul = master_volume_linear(&s);
                                let dup_cnt = targets.iter().filter(|t| t.role == slot.target.role).count();
                                let d_mul = per_slot_gain_diff_mul(
                                    &s,
                                    slot.target.role,
                                    &slot.target.device_id,
                                    split_front,
                                    dup_cnt > 1,
                                );
                                ol *= m_mul * d_mul;
                                or_ *= m_mul * d_mul;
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
                            slot.rms_l_sq += (ol * ol) as f64;
                            slot.rms_r_sq += (or_ * or_) as f64;
                        }

                        let lr_sum = fl.abs() + fr.abs() + fc.abs() + 1e-6;
                        pan_acc += (fr.abs() - fl.abs()) / lr_sum;
                        c_act_acc += fc.abs() / lr_sum;
                    }

                    // Push synchronized audio frames cleanly to Master & all Secondary ASRC / Mobile endpoints
                    if let Some(ref master_render) = master_render_opt {
                        if let Some(m_slot) = slots.iter().find(|sl| sl.is_master) {
                            if master_resamp.needs_resample() {
                                master_resamp.push_48k(&m_slot.out_buf, nf);
                                let dev_slice = master_resamp.take_dev_slice(dev_frames as usize);
                                let dev_cnt = dev_slice.len() / 2;
                                if dev_cnt > 0 {
                                    unsafe {
                                        if let Ok(p) = master_render.GetBuffer(dev_cnt as u32) {
                                            if !p.is_null() {
                                                ptr::copy_nonoverlapping(dev_slice.as_ptr(), p as *mut f32, dev_cnt * 2);
                                                let _ = master_render.ReleaseBuffer(dev_cnt as u32, 0);
                                            }
                                        }
                                    }
                                    master_resamp.consume_dev(dev_cnt);
                                }
                            } else {
                                unsafe {
                                    if let Ok(p) = master_render.GetBuffer(frames) {
                                        if !p.is_null() {
                                            ptr::copy_nonoverlapping(m_slot.out_buf.as_ptr(), p as *mut f32, nf * 2);
                                            let _ = master_render.ReleaseBuffer(frames, 0);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let inv = 1.0 / (nf as f64);
                    for slot in &mut slots {
                        slot.rms_smooth = smooth_meter(slot.rms_smooth, (slot.rms_sq * inv).sqrt());
                        slot.rms_l_smooth = smooth_meter(slot.rms_l_smooth, (slot.rms_l_sq * inv).sqrt());
                        slot.rms_r_smooth = smooth_meter(slot.rms_r_smooth, (slot.rms_r_sq * inv).sqrt());
                        if !slot.is_master {
                            slot.push_block(nf);
                            if slot.take_stream_lost() {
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
                                let dr = sl.drift_ppm();
                                if sl.target.is_bluetooth && dr.abs() > bt_drift.abs() {
                                    bt_drift = dr;
                                } else if !sl.is_master && bt_drift == 0.0 {
                                    bt_drift = dr;
                                }
                                let emit_binds: Vec<(SpeakerRole, OutputBus)> = if sl.bindings.is_empty() {
                                    vec![(sl.target.role, sl.target.output_bus)]
                                } else {
                                    sl.bindings.clone()
                                };
                                for &(b_role, b_bus) in &emit_binds {
                                    let b_lvl = match b_bus {
                                        OutputBus::Left => sl.rms_l_smooth,
                                        OutputBus::Right => sl.rms_r_smooth,
                                        OutputBus::Both => sl.rms_smooth,
                                    };
                                    match b_role {
                                        SpeakerRole::FrontLR | SpeakerRole::MonoAll | SpeakerRole::MirrorAll => {
                                            rms_el = rms_el.max(sl.rms_l_smooth);
                                            rms_er = rms_er.max(sl.rms_r_smooth);
                                            ext_clip |= sl.clipping;
                                            app_front = app_front.max(sl.applied_ms);
                                            path_front = path_front.max(sl.path_ms);
                                        }
                                        SpeakerRole::FrontLeft => {
                                            rms_el = rms_el.max(b_lvl);
                                            ext_clip |= sl.clipping;
                                            app_front = app_front.max(sl.applied_ms);
                                            path_front = path_front.max(sl.path_ms);
                                        }
                                        SpeakerRole::FrontRight => {
                                            rms_er = rms_er.max(b_lvl);
                                            ext_clip |= sl.clipping;
                                            app_front = app_front.max(sl.applied_ms);
                                            path_front = path_front.max(sl.path_ms);
                                        }
                                        SpeakerRole::Center => {
                                            rms_ll = rms_ll.max(b_lvl);
                                            rms_lr = rms_lr.max(b_lvl);
                                            lap_clip |= sl.clipping;
                                            app_center = app_center.max(sl.applied_ms);
                                            path_center = path_center.max(sl.path_ms);
                                        }
                                        SpeakerRole::SideLeft | SpeakerRole::RearLeft => {
                                            rms_rl = rms_rl.max(b_lvl);
                                            if single_rear_blend && mode != "test" {
                                                rms_rr = rms_rr.max(b_lvl);
                                            }
                                            rear_clip |= sl.clipping;
                                            app_rear = app_rear.max(sl.applied_ms);
                                            path_rear = path_rear.max(sl.path_ms);
                                        }
                                        SpeakerRole::SideRight | SpeakerRole::RearRight => {
                                            rms_rr = rms_rr.max(b_lvl);
                                            if single_rear_blend && mode != "test" {
                                                rms_rl = rms_rl.max(b_lvl);
                                            }
                                            rear_clip |= sl.clipping;
                                            app_rr = app_rr.max(sl.applied_ms);
                                            path_rr = path_rr.max(sl.path_ms);
                                        }
                                        SpeakerRole::Subwoofer => {
                                            rms_w = rms_w.max(b_lvl);
                                            woofer_clip |= sl.clipping;
                                            app_w = app_w.max(sl.applied_ms);
                                            path_w = path_w.max(sl.path_ms);
                                        }
                                    }
                                    spk_statuses.push(ActiveSpeakerStatus {
                                        device_id: sl.target.device_id.clone(),
                                        device_name: sl.target.device_name.clone(),
                                        role: b_role,
                                        output_bus: b_bus,
                                        is_bluetooth: sl.target.is_bluetooth,
                                        path_latency_ms: (sl.path_ms * 10.0).round() / 10.0,
                                        applied_delay_ms: (sl.applied_ms * 10.0).round() / 10.0,
                                        drift_ppm: (dr * 10.0).round() / 10.0,
                                        level: b_lvl,
                                        clipping: sl.clipping,
                                    });
                                }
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
                        let mut bt_sw_ms = 0.0_f64;
                        let mut bt_hw_ms = 0.0_f64;
                        if any_bt_active {
                            for sl in &slots {
                                if sl.is_ready() && sl.active && sl.target.is_bluetooth {
                                    bt_sw_ms = bt_sw_ms.max(sl.queue_ms);
                                    let ep_in = EndpointTimingInput {
                                        active: true,
                                        device_id: sl.target.device_id.clone(),
                                        is_bluetooth: true,
                                        reported_stream_ms: sl.stream_ms,
                                        queue_ms: sl.queue_ms,
                                    };
                                    let (extra, _) = estimated_extra_hw_ms(&ep_in, &s.calibrated_device_offsets_ms);
                                    bt_hw_ms = bt_hw_ms.max((sl.stream_ms + extra).max(0.0));
                                }
                            }
                        }
                        let sync_note = if bt_bypass {
                            format!(
                                "Wired-only ultra-low latency active (~{:.0} ms) — Bluetooth compensation bypassed",
                                wired_fast_ms.max(master_queue_ms)
                            )
                        } else if calibrated_rear {
                            format!(
                                "Calibrated Bluetooth floor (~{:.0} ms = {:.1} ms sw + {:.1} ms air) — wired aligned across {} outputs",
                                floor_ms, bt_sw_ms, bt_hw_ms, active_count
                            )
                        } else {
                            format!(
                                "BT software buffer {:.1} ms + wireless hardware floor — disconnecting or muting restores instant wired latency",
                                bt_sw_ms
                            )
                        };

                        let sig_any = spk_statuses.iter().any(|st| st.level > 0.002);
                        let rr_ready = self.bt_rear_ready.load(Ordering::Relaxed);
                        let rrr_ready = self.bt_rear_right_ready.load(Ordering::Relaxed);
                        let wf_ready = self.bt_woofer_ready.load(Ordering::Relaxed);
                        let (ext_aud_id, ext_aud_name) = self.probe_external_audio_source();

                        let mut g = self.shared.lock().unwrap();
                        let auto_sync_snap = g.auto_sync.clone();
                        let mut t = EngineTelemetry::default();
                        t.running = true;
                        t.mode = mode.to_string();
                        t.active_external_audio_dev_id = ext_aud_id;
                        t.active_external_audio_dev_name = ext_aud_name;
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
                        t.bt_software_delay_ms = (bt_sw_ms * 10.0).round() / 10.0;
                        t.bt_hardware_floor_ms = (bt_hw_ms * 10.0).round() / 10.0;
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
                        t.adapter_blocked_bt_ids = g.adapter_blocked_bt_ids.clone();
                        t.virtual_bridge_installed = ep.virtual_bridge_installed;
                        t.virtual_bridge_driver = ep.virtual_bridge_driver.clone();
                        t.virtual_bridge_active = false;
                        g.telemetry = t;
                    }
                } else {
                    for slot in &mut slots {
                        if !slot.is_master {
                            slot.service_idle();
                            if slot.take_stream_lost() {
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

                if let Some(ref ev) = master_event {
                    ev.wait((sleep_ms as u32).max(4).min(16));
                } else {
                    thread::sleep(Duration::from_millis(if master_client_opt.is_none() { 2 } else { sleep_ms }));
                }
            }
            Ok(())
        })();

        if let Some(ref mc) = master_client_opt {
            unsafe {
                let _ = mc.Stop();
            }
        }
        for slot in &mut slots {
            slot.close_slot();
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

        // Wait for worker loop to release exclusive/active WASAPI audio devices cleanly
        self.wait_for_worker_idle(1600);
        thread::sleep(Duration::from_millis(45));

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

        // Inspect ALL unique Bluetooth endpoints across ALL assigned roles (Front, Center, Side, Rear, Sub, MonoAll)
        let devs_all = self.cached_devices();
        let (_, all_targets) = resolve_targets_from_settings(&s, &devs_all, "");
        let unique_bt_ids: Vec<String> = {
            let mut v = Vec::new();
            for t in &all_targets {
                if t.is_bluetooth && !t.device_id.is_empty() && !v.iter().any(|x: &String| x.eq_ignore_ascii_case(&t.device_id)) {
                    v.push(t.device_id.clone());
                }
            }
            for id in [&ep.rear_id, &ep.rear_right_id, &ep.woofer_id, &ep.ext_id] {
                if !id.is_empty() && !v.iter().any(|x: &String| x.eq_ignore_ascii_case(id)) {
                    if devs_all.iter().any(|d| d.id.eq_ignore_ascii_case(id) && d.is_bluetooth) {
                        v.push(id.clone());
                    }
                }
            }
            v
        };
        let opened_bt_clients: Vec<(String, OpenedRenderClient)> = unique_bt_ids
            .into_iter()
            .filter_map(|id| {
                let c = open_low_latency_render_device(&en, &id, &s.latency_mode, TARGET_SAMPLE_RATE, false)?;
                if c.is_bluetooth { Some((id, c)) } else { None }
            })
            .collect();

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

        // Gather all active Bluetooth + Mobile targets to calibrate via mic
        let bt_targets: Vec<(&str, &OpenedRenderClient)> = opened_bt_clients
            .iter()
            .map(|(id, c)| (id.as_str(), c))
            .collect();
        let unique_mobile_ids: Vec<String> = {
            let mut v = Vec::new();
            for t in &all_targets {
                if t.is_mobile_dev()
                    && !t.device_id.is_empty()
                    && self.mobile_bridge.is_client_connected(&t.device_id)
                    && !v.iter().any(|x: &String| x.eq_ignore_ascii_case(&t.device_id))
                {
                    v.push(t.device_id.clone());
                }
            }
            v
        };

        if bt_targets.is_empty() && unique_mobile_ids.is_empty() {
            step2_det = "No active Bluetooth or Mobile speakers — wired-only bypass keeps minimum latency".to_string();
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
                for mob_id in &unique_mobile_ids {
                    thread::sleep(Duration::from_millis(160));
                    if let Some(mob_arr) = probe_mobile_arrival(&self.mobile_bridge, mob_id, mic, &chirp, 740) {
                        let diff_ms = (mob_arr.arrival_samples - wired_arr.arrival_samples) * 1000.0
                            / (TARGET_SAMPLE_RATE as f64);
                        if (25.0..=550.0).contains(&diff_ms) {
                            let mob_live_buf = self.mobile_bridge.live_transport_buf_ms(mob_id);
                            let mob_out_lat = self.mobile_bridge.output_lat_ms(mob_id);
                            let total_mob = ((diff_ms + wired_arr.write_pad_ms + wired_ref_hw_ms).clamp(25.0, 550.0) * 10.0).round() / 10.0;
                            let hw_base = ((total_mob - mob_live_buf).clamp(15.0, 500.0) * 10.0).round() / 10.0;
                            new_offsets.insert(mobile_meta_key("mobile_hw", mob_id), hw_base);
                            new_offsets.insert(mobile_meta_key("mobile_cal_ol", mob_id), mob_out_lat);
                            new_offsets.insert(mobile_meta_key("mobile_trim", mob_id), 0.0);
                            new_offsets.insert(mob_id.clone(), total_mob);
                            total_measured_for_any.push(total_mob);
                        }
                    }
                }
                if !total_measured_for_any.is_empty() {
                    acoustic_ok = true;
                    measured_bt_total_ms = total_measured_for_any.iter().copied().fold(0.0_f64, f64::max);
                    st.used_mic = true;
                    st.measured_bt_ms = measured_bt_total_ms;
                    step2_det = format!(
                        "Measured wireless speakers via mic: {:.1} ms total ({:.1} ms above wired)",
                        measured_bt_total_ms,
                        (measured_bt_total_ms - wired_ref_hw_ms).max(0.0)
                    );
                }
            }

            if !acoustic_ok {
                if !bt_targets.is_empty() {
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
                        format!("Mic pulse quiet — keeping calibrated offset (~{measured_bt_total_ms:.1} ms); use SYNC CLAP below to fine-tune by ear")
                    } else {
                        format!("Mic pulse too quiet (closed headphones/low vol) — baseline ~{measured_bt_total_ms:.1} ms applied; tap SYNC CLAP to refine")
                    };
                } else {
                    for mob_id in &unique_mobile_ids {
                        measured_bt_total_ms = measured_bt_total_ms.max(compute_mobile_path_ms(&s, &self.mobile_bridge, mob_id));
                    }
                    st.used_mic = false;
                    st.needs_ear_guide = true;
                    st.measured_bt_ms = measured_bt_total_ms;
                    step2_det = format!("Mic quiet for mobile — using live phone timing (~{measured_bt_total_ms:.1} ms); refine anytime with Sync Trim");
                }
            }
        } else {
            if !bt_targets.is_empty() {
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
            }
            for mob_id in &unique_mobile_ids {
                measured_bt_total_ms = measured_bt_total_ms.max(compute_mobile_path_ms(&s, &self.mobile_bridge, mob_id));
            }
            st.used_mic = false;
            st.needs_ear_guide = true;
            st.measured_bt_ms = measured_bt_total_ms;
            step2_det = format!("No mic available — applied ~{measured_bt_total_ms:.1} ms wireless floor; tap SYNC CLAP for ear tuning");
        }

        let has_bt = !bt_targets.is_empty() || !unique_mobile_ids.is_empty();
        drop(bt_targets);
        drop(opened_bt_clients);
        drop(wired_ref_opt);
        drop(mic_opt);

        st.current_step = "Aligning Front, Center & Rear…".to_string();
        let step3_det = if !has_bt {
            "Front L/R & Center set to ultra-low wired alignment".to_string()
        } else {
            let align_ms = (measured_bt_total_ms - st.measured_front_ms.max(st.measured_center_ms)).max(0.0);
            format!(
                "Pushing Bluetooth FIRST (+{align_ms:.1} ms head start) and delaying fast wired/built-in speakers to hit your ears together ({measured_bt_total_ms:.1} ms floor)"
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

    fn set_test30_status(&self, st: Test30sStatus) {
        self.shared.lock().unwrap().test30_status = st;
    }

    fn write_30s_master_frames(
        master_c: &OpenedRenderClient,
        master_resamp: &mut MasterResampler,
        master_buf: &[f32],
        frames: usize,
        write_dev: usize,
    ) {
        unsafe {
            if master_resamp.needs_resample() {
                master_resamp.push_48k(master_buf, frames);
                let sl = master_resamp.take_dev_slice(write_dev);
                let cnt = sl.len() / 2;
                if cnt > 0 {
                    if let Ok(p) = master_c.render.GetBuffer(cnt as u32) {
                        if !p.is_null() {
                            ptr::copy_nonoverlapping(sl.as_ptr(), p as *mut f32, cnt * 2);
                            let _ = master_c.render.ReleaseBuffer(cnt as u32, 0);
                        }
                    }
                }
            } else if let Ok(p) = master_c.render.GetBuffer(frames as u32) {
                if !p.is_null() {
                    ptr::copy_nonoverlapping(master_buf.as_ptr(), p as *mut f32, frames * 2);
                    let _ = master_c.render.ReleaseBuffer(frames as u32, 0);
                }
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    fn extract_verified_bt_latency_rounds(
        mic_lat: &[f32],
        lap_chirp: &[f32],
        bt_chirp: &[f32],
        fire_ts: &[usize],
        bt_name: &str,
        is_mobile: bool,
        wired_q_ms: f64,
        wired_stream_ms: f64,
        bt_q_ms: f64,
        bt_stream_ms: f64,
    ) -> (Vec<Test30sLatencyRound>, Vec<f64>, Option<(f64, f64, usize)>) {
        Self::extract_verified_bt_latency_rounds_with_streams(
            mic_lat,
            lap_chirp,
            bt_chirp,
            fire_ts,
            bt_name,
            is_mobile,
            wired_q_ms,
            wired_stream_ms,
            bt_q_ms,
            bt_stream_ms,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_verified_bt_latency_rounds_with_streams(
        mic_lat: &[f32],
        lap_chirp: &[f32],
        bt_chirp: &[f32],
        fire_ts: &[usize],
        bt_name: &str,
        is_mobile: bool,
        wired_q_ms: f64,
        wired_stream_ms: f64,
        bt_q_ms: f64,
        bt_stream_ms: f64,
        round_bt_streams: &[f64],
    ) -> (Vec<Test30sLatencyRound>, Vec<f64>, Option<(f64, f64, usize)>) {
        // 1. Locate consistent wired/laptop chirp arrivals (must agree within +-18 ms across rounds)
        let mut raw_laps: Vec<Option<(f64, f64)>> = Vec::with_capacity(fire_ts.len());
        let mut rel_laps_ms: Vec<f64> = Vec::new();
        for &ft in fire_ts {
            let lo = ft.saturating_sub(2400);
            let hi = ft + 14400;
            let hit = detect_chirp_arrival_with_min_corr(mic_lat, lap_chirp, lo, hi, 0.0025, 4.0);
            if let Some((pk_idx, _)) = hit {
                let rel_ms = (pk_idx - (ft as f64)) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                if (-20.0..=220.0).contains(&rel_ms) {
                    rel_laps_ms.push(rel_ms);
                }
            }
            raw_laps.push(hit);
        }
        let med_lap_ms = if !rel_laps_ms.is_empty() {
            let mut sorted = rel_laps_ms.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            Some(sorted[sorted.len() / 2])
        } else {
            None
        };

        // 2. For each consistent wired round, search strictly after wired arrival for BT (>=70 ms) or Mobile (>=40 ms) chirp
        struct CandRound {
            idx: usize,
            d_ms: f64,
            extra: f64,
            lsnr: f64,
            bsnr: f64,
        }
        let (min_off_samples, max_search_samples, min_corr, min_snr, min_valid_ms, max_valid_ms) = if is_mobile {
            (1440usize, 28800usize, 0.0014_f64, 2.5_f64, 30.0_f64, 550.0_f64)
        } else {
            (3360usize, 24000usize, 0.0020_f64, 3.2_f64, 55.0_f64, 420.0_f64)
        };
        let mut cands: Vec<CandRound> = Vec::new();
        for (ri, &ft) in fire_ts.iter().enumerate() {
            let Some((l_idx, lsnr)) = raw_laps[ri] else {
                continue;
            };
            let rel_ms = (l_idx - (ft as f64)) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
            if med_lap_ms.map_or(true, |m| (rel_ms - m).abs() > 18.0) {
                continue;
            }
            let li = l_idx.round() as usize;
            let bt_hit = detect_chirp_arrival_with_min_corr(
                mic_lat,
                bt_chirp,
                li + min_off_samples,
                li + max_search_samples,
                min_corr,
                min_snr,
            );
            let Some((b_idx, bsnr)) = bt_hit else {
                continue;
            };
            let d_ms = (b_idx - l_idx) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
            let round_bt_s = round_bt_streams.get(ri).copied().unwrap_or(bt_stream_ms);
            let extra = d_ms + wired_q_ms + wired_stream_ms - bt_q_ms - round_bt_s;
            if (min_valid_ms..=max_valid_ms).contains(&extra) {
                cands.push(CandRound {
                    idx: ri,
                    d_ms,
                    extra,
                    lsnr,
                    bsnr,
                });
            }
        }

        // 3. Reject outlier detections outside +-22 ms of median extra; require >= 2 tight rounds
        let verified = if cands.len() >= 2 {
            let mut exs: Vec<f64> = cands.iter().map(|c| c.extra).collect();
            exs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let med_ex = exs[exs.len() / 2];
            let cluster: Vec<&CandRound> = cands
                .iter()
                .filter(|c| (c.extra - med_ex).abs() <= 22.0)
                .collect();
            if cluster.len() >= 2 {
                let min_e = cluster.iter().map(|c| c.extra).fold(f64::INFINITY, f64::min);
                let max_e = cluster.iter().map(|c| c.extra).fold(f64::NEG_INFINITY, f64::max);
                let spread = max_e - min_e;
                if spread <= 35.0 {
                    let mean_e = ((cluster.iter().map(|c| c.extra).sum::<f64>()
                        / (cluster.len() as f64))
                        * 10.0)
                        .round()
                        / 10.0;
                    Some((mean_e.clamp(min_valid_ms, max_valid_ms), spread, cluster.len()))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let med_keep: Option<f64> = if cands.len() >= 2 {
            let mut exs: Vec<f64> = cands.iter().map(|c| c.extra).collect();
            exs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            Some(exs[exs.len() / 2])
        } else {
            None
        };

        let mut rounds = Vec::with_capacity(fire_ts.len());
        let mut valid_diffs = Vec::new();
        for ri in 0..fire_ts.len() {
            if let Some(c) = cands.iter().find(|c| c.idx == ri) {
                let in_cluster = verified.is_some()
                    && med_keep.map_or(false, |m| (c.extra - m).abs() <= 22.0);
                if in_cluster {
                    valid_diffs.push(c.d_ms);
                }
                rounds.push(Test30sLatencyRound {
                    round: (ri + 1) as u8,
                    device_name: bt_name.to_string(),
                    diff_ms: (c.d_ms * 10.0).round() / 10.0,
                    extra_air_ms: (c.extra * 10.0).round() / 10.0,
                    snr_lap: (c.lsnr * 10.0).round() / 10.0,
                    snr_bt: (c.bsnr * 10.0).round() / 10.0,
                    valid: in_cluster,
                });
            } else {
                rounds.push(Test30sLatencyRound {
                    round: (ri + 1) as u8,
                    device_name: bt_name.to_string(),
                    valid: false,
                    ..Default::default()
                });
            }
        }

        (rounds, valid_diffs, verified)
    }

    fn run_30s_test_worker(&self) {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();

        let mut st = Test30sStatus {
            running: true,
            total_sec: 30.0,
            phase: "freq".to_string(),
            phase_label: "Preparing speakers…".to_string(),
            ..Default::default()
        };
        self.set_test30_status(st.clone());

        // Wait for active worker loop to release WASAPI streams cleanly
        self.wait_for_worker_idle(1600);
        thread::sleep(Duration::from_millis(45));
        if self.test30_cancel.load(Ordering::Relaxed) || self.stop_requested.load(Ordering::Relaxed) {
            st.running = false;
            st.cancelled = true;
            st.phase = "idle".to_string();
            st.phase_label = "Stopped".to_string();
            self.set_test30_status(st);
            self.calibration_active.store(false, Ordering::SeqCst);
            self.devices_changed.store(true, Ordering::Relaxed);
            return;
        }

        let s = self.shared.lock().unwrap().settings.clone();
        let devs = {
            let (mut fresh, def_id) = list_all_devices();
            let mob = self.mobile_bridge.connected_devices_info();
            if !mob.is_empty() {
                fresh.extend(mob);
            }
            apply_scanned_device_channels(&mut fresh, &s.scanned_device_channels);
            let mut g = self.shared.lock().unwrap();
            g.cached_devices = fresh.clone();
            g._default_render_id = def_id;
            fresh
        };
        let (_ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        let grouped = group_targets_by_device(&targets);
        if grouped.is_empty() {
            st.running = false;
            st.error = "No active speakers assigned. Pick speakers first.".to_string();
            st.phase = "idle".to_string();
            st.phase_label = "No speakers".to_string();
            self.set_test30_status(st);
            self.calibration_active.store(false, Ordering::SeqCst);
            self.devices_changed.store(true, Ordering::Relaxed);
            return;
        }

        let en = match create_enumerator() {
            Ok(e) => e,
            Err(e) => {
                st.running = false;
                st.error = format!("Audio enumerator error: {e}");
                st.phase = "idle".to_string();
                st.phase_label = "Error".to_string();
                self.set_test30_status(st);
                self.calibration_active.store(false, Ordering::SeqCst);
                self.devices_changed.store(true, Ordering::Relaxed);
                return;
            }
        };

        // Pick built-in laptop speaker (!is_bluetooth + is_laptop_hint) as acoustic chirp reference
        // whenever available so muffled 3.5mm headphones/earphones on the desk never skew mic timing.
        let master_idx = pick_calibration_master_index(&grouped, &devs);
        let master_target = grouped[master_idx].0.clone();
        if master_target.is_mobile_dev() {
            st.running = false;
            st.error = "Adaptive Mic Sync requires at least one PC/wired/Bluetooth speaker alongside mobile speakers. Use Room Pads or Sync Clap for mobile-only testing.".to_string();
            st.phase = "idle".to_string();
            st.phase_label = "PC speaker needed for mic sync".to_string();
            self.set_test30_status(st);
            self.calibration_active.store(false, Ordering::SeqCst);
            self.devices_changed.store(true, Ordering::Relaxed);
            return;
        }
        let master_c = match open_low_latency_render_device(
            &en,
            &master_target.device_id,
            &s.latency_mode,
            TARGET_SAMPLE_RATE,
            !master_target.is_bluetooth,
        ) {
            Some(c) => c,
            None => {
                st.running = false;
                st.error = format!("Could not open primary speaker \"{}\".", master_target.device_name);
                st.phase = "idle".to_string();
                st.phase_label = "Error".to_string();
                self.set_test30_status(st);
                self.calibration_active.store(false, Ordering::SeqCst);
                self.devices_changed.store(true, Ordering::Relaxed);
                return;
            }
        };
        let max_master_pad = if master_c.is_bluetooth {
            bt_master_pad_frames(&s.latency_mode, master_c.period_frames, master_c.buf_frames, master_c.dev_sr)
        } else {
            max_render_pad_frames(&s.latency_mode).clamp(master_c.period_frames.max(64), master_c.buf_frames)
        };
        let mut master_resamp = MasterResampler::new(master_c.dev_sr);

        let mut mic_opt = open_default_mic_capture(&en);
        st.used_mic = mic_opt.is_some();
        st.mic_name = mic_opt
            .as_ref()
            .map(|m| m.device_name.clone())
            .unwrap_or_else(|| "No mic (digital check)".to_string());

        unsafe {
            let _ = master_c.client.Start();
            if let Some(ref mut m) = mic_opt {
                let _ = m.client.Start();
            }
        }

        // Open non-BT/non-mobile wired secondaries cleanly; BT and Mobile secondaries isolate 1-at-a-time in Phase 1 & 2!
        struct TestSecDev {
            device_id: String,
            is_bt: bool,
            output: SyncedEndpointOutput,
            mobile_bridge: Option<Arc<MobileBridge>>,
            buf: Vec<f32>,
            delay_l: FractionalDelayLine,
            delay_r: FractionalDelayLine,
        }
        impl TestSecDev {
            fn push_block(&mut self, frames: usize) {
                if let Some(ref mb) = self.mobile_bridge {
                    let mut sum = 0.0_f64;
                    let cnt = frames.min(self.buf.len() / 2);
                    for i in 0..cnt {
                        let l = self.buf[i * 2] as f64;
                        let r = self.buf[i * 2 + 1] as f64;
                        sum += (l * l + r * r) * 0.5;
                    }
                    let rms = if cnt > 0 { (sum / cnt as f64).sqrt() } else { 0.0 };
                    mb.push_pcm(&self.device_id, &self.buf, cnt, rms);
                } else {
                    self.output.push_and_drain(&self.buf, frames);
                }
            }
            fn service_idle(&mut self) {
                if let Some(ref mb) = self.mobile_bridge {
                    let _ = mb.push_ping_or_keepalive(&self.device_id);
                } else {
                    self.output.service_if_low();
                }
            }
            fn close_sec(&mut self) {
                if let Some(ref mb) = self.mobile_bridge {
                    mb.flush_client(&self.device_id);
                } else {
                    self.output.close();
                }
            }
            fn target_queue_ms(&self) -> f64 {
                if self.mobile_bridge.is_some() { 0.0 } else { self.output.target_queue_ms() }
            }
            fn reported_stream_ms(&self) -> f64 {
                if let Some(ref mb) = self.mobile_bridge {
                    // Calibration subtracts live transport/JS queue so saved baseline isolates the phone's true audio HAL latency
                    mb.live_transport_buf_ms(&self.device_id)
                } else {
                    self.output.reported_stream_ms()
                }
            }
        }
        let mut wired_secs: Vec<TestSecDev> = Vec::new();
        for (idx, (t, _)) in grouped.iter().enumerate() {
            if idx == master_idx || t.is_bluetooth || t.is_mobile_dev() {
                continue;
            }
            let mut out = SyncedEndpointOutput::new();
            if out.open_res(&en, &t.device_id, &s.latency_mode, TARGET_SAMPLE_RATE).is_ok() {
                wired_secs.push(TestSecDev {
                    device_id: t.device_id.clone(),
                    is_bt: false,
                    output: out,
                    mobile_bridge: None,
                    buf: vec![0.0_f32; 4096],
                    delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                    delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                });
            }
        }
        let bt_sec_list: Vec<(String, String)> = grouped
            .iter()
            .enumerate()
            .filter(|(idx, (t, _))| *idx != master_idx && (t.is_bluetooth || t.is_mobile_dev()))
            .map(|(_, (t, _))| (t.device_id.clone(), t.device_name.clone()))
            .collect();
        let mut active_bt_sec: Option<TestSecDev> = None;

        // Build dynamic channel frequency test steps matching ONLY the user's actual assigned channels
        let mut steps: Vec<(String, String, String, String, OutputBus, f64, bool)> = Vec::new();
        for t in &targets {
            let short = short_label_for_dev(&t.device_name);
            let add = |v: &mut Vec<(String, String, String, String, OutputBus, f64, bool)>, lbl: &str, bus: OutputBus, hz: f64, sub: bool| {
                v.push((lbl.to_string(), t.device_id.clone(), short.clone(), t.role.short_label().to_string(), bus, hz, sub));
            };
            match t.role {
                SpeakerRole::FrontLR | SpeakerRole::MirrorAll => {
                    add(&mut steps, &format!("Front L ({short})"), OutputBus::Left, 523.25, false);
                    add(&mut steps, &format!("Front R ({short})"), OutputBus::Right, 659.25, false);
                }
                SpeakerRole::FrontLeft => add(&mut steps, &format!("Front L ({short})"), t.output_bus, 523.25, false),
                SpeakerRole::FrontRight => add(&mut steps, &format!("Front R ({short})"), t.output_bus, 659.25, false),
                SpeakerRole::Center => {
                    add(&mut steps, &format!("Center ({short}) · Low"), t.output_bus, 440.0, false);
                    add(&mut steps, &format!("Center ({short}) · Mid"), t.output_bus, 1000.0, false);
                    add(&mut steps, &format!("Center ({short}) · Air"), t.output_bus, 2500.0, false);
                }
                SpeakerRole::SideLeft | SpeakerRole::RearLeft => add(&mut steps, &format!("{} ({short})", t.role.short_label()), t.output_bus, 392.0, false),
                SpeakerRole::SideRight | SpeakerRole::RearRight => add(&mut steps, &format!("{} ({short})", t.role.short_label()), t.output_bus, 493.88, false),
                SpeakerRole::Subwoofer => add(&mut steps, &format!("Subwoofer ({short}) · Boom"), t.output_bus, 70.0, true),
                SpeakerRole::MonoAll => add(&mut steps, &format!("Mono All ({short})"), t.output_bus, 1000.0, false),
            }
        }
        if steps.len() > 14 {
            steps.truncate(14);
        }
        // Group Phase 1 steps so wired speakers test first and each Bluetooth device opens only ONCE
        // (eliminating unnecessary mid-sweep BT teardown/reopen glitches).
        let is_bt_step = |id: &str| -> bool {
            bt_sec_list.iter().any(|(bid, _)| bid.eq_ignore_ascii_case(id))
                || (master_target.is_bluetooth && master_target.device_id.eq_ignore_ascii_case(id))
        };
        let mut ordered_steps = Vec::with_capacity(steps.len());
        for stp in &steps {
            if !is_bt_step(&stp.1) {
                ordered_steps.push(stp.clone());
            }
        }
        let mut seen_bt_order: Vec<String> = Vec::new();
        for stp in &steps {
            if is_bt_step(&stp.1) && !seen_bt_order.iter().any(|id| id.eq_ignore_ascii_case(&stp.1)) {
                seen_bt_order.push(stp.1.clone());
            }
        }
        for bid in &seen_bt_order {
            for stp in &steps {
                if stp.1.eq_ignore_ascii_case(bid) {
                    ordered_steps.push(stp.clone());
                }
            }
        }
        steps = ordered_steps;
        let bt_eff_cnt = if master_target.is_bluetooth {
            bt_sec_list.len() + 1
        } else {
            bt_sec_list.len()
        };
        let test_plan = compute_adaptive_test_plan(steps.len(), bt_eff_cnt, wired_secs.len());
        let seg_dur_s = test_plan.seg_dur_s;
        st.total_sec = test_plan.estimated_total_sec;
        st.max_rounds_per_bt = test_plan.max_rounds_per_bt as u8;
        self.set_test30_status(st.clone());

        let mut sub_xo = SubwooferCrossover::default();
        sub_xo.configure(TARGET_SAMPLE_RATE as f64, effective_woofer_cutoff_hz(&s));
        let mut master_buf = vec![0.0_f32; 4096];
        let mut mic_raw = vec![0.0_f32; 8192];
        let mut mic_seg = Vec::with_capacity(48000 * 3);
        let mut phase_acc = 0.0_f64;
        let mut last_ui_push = Instant::now();
        let test_start = Instant::now();
        let (mut accum_u, mut accum_o, mut accum_z) = (0u32, 0u32, 0u32);
        let mut accum_max_ppm = 0.0_f64;

        let retire_bt = |slot: &mut Option<TestSecDev>, au: &mut u32, ao: &mut u32, az: &mut u32, ap: &mut f64| {
            if let Some(mut sd) = slot.take() {
                if sd.mobile_bridge.is_none() {
                    *au += sd.output.diag_underruns;
                    *ao += sd.output.diag_overruns;
                    *az += sd.output.diag_pad_zero;
                    let p = sd.output.drift_ppm();
                    if p.abs() > ap.abs() { *ap = p; }
                }
                sd.close_sec();
                thread::sleep(Duration::from_millis(35));
            }
        };

        let collect_health = |wired: &[TestSecDev], active_bt: &Option<TestSecDev>, au: u32, ao: u32, az: u32, ap: f64| -> (u32, u32, u32, f64) {
            let (mut u, mut o, mut z, mut max_abs_ppm) = (au, ao, az, ap);
            for sd in wired.iter().chain(active_bt.iter()) {
                if sd.is_bt && sd.mobile_bridge.is_none() {
                    u += sd.output.diag_underruns;
                    o += sd.output.diag_overruns;
                    z += sd.output.diag_pad_zero;
                    let p = sd.output.drift_ppm();
                    if p.abs() > max_abs_ppm.abs() { max_abs_ppm = p; }
                }
            }
            (u, o, z, max_abs_ppm)
        };

        let cancelled = |this: &AudioRouter| -> bool {
            this.test30_cancel.load(Ordering::Relaxed) || this.stop_requested.load(Ordering::Relaxed)
        };
        let mut dev_amps: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        let has_mic = mic_opt.is_some();

        // --- PHASE 1: Per-Channel Frequency & Noise Sweep (1 BT sink open at a time) ---
        st.phase = "freq".to_string();
        st.phase_label = "Phase 1/3 · Testing channels & frequencies…".to_string();
        self.set_test30_status(st.clone());

        let mut cur_seg = 0usize;
        let mut prepared_seg = usize::MAX;
        let mut seg_start = Instant::now();
        let mut prev_step_glitches = 0u32;

        while !cancelled(self) && cur_seg < steps.len() {
            if prepared_seg != cur_seg {
                let active_id = &steps[cur_seg].1;
                let need_bt_sec = bt_sec_list
                    .iter()
                    .find(|(bid, _)| bid.eq_ignore_ascii_case(active_id))
                    .cloned();
                match need_bt_sec {
                    Some((bid, _)) => {
                        if active_bt_sec
                            .as_ref()
                            .map(|sd| !sd.device_id.eq_ignore_ascii_case(&bid))
                            .unwrap_or(true)
                        {
                            retire_bt(
                                &mut active_bt_sec,
                                &mut accum_u,
                                &mut accum_o,
                                &mut accum_z,
                                &mut accum_max_ppm,
                            );
                            if is_mobile_device_id(&bid) {
                                if self.mobile_bridge.is_client_connected(&bid) {
                                    self.mobile_bridge.clear_accum(&bid);
                                    active_bt_sec = Some(TestSecDev {
                                        device_id: bid,
                                        is_bt: false,
                                        output: SyncedEndpointOutput::new(),
                                        mobile_bridge: Some(Arc::clone(&self.mobile_bridge)),
                                        buf: vec![0.0_f32; 4096],
                                        delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                                        delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                                    });
                                }
                            } else {
                                let mut out = SyncedEndpointOutput::new();
                                if out.open_res(&en, &bid, &s.latency_mode, TARGET_SAMPLE_RATE).is_ok() {
                                    active_bt_sec = Some(TestSecDev {
                                        device_id: bid,
                                        is_bt: true,
                                        output: out,
                                        mobile_bridge: None,
                                        buf: vec![0.0_f32; 4096],
                                        delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                                        delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                                    });
                                }
                            }
                        }
                    }
                    None => {
                        retire_bt(
                            &mut active_bt_sec,
                            &mut accum_u,
                            &mut accum_o,
                            &mut accum_z,
                            &mut accum_max_ppm,
                        );
                    }
                }
                if let Some(ref mut m) = mic_opt {
                    drain_mic_mono_48k(m, &mut mic_raw, &mut mic_seg);
                }
                mic_seg.clear();
                sub_xo.reset();
                let (u0, o0, z0, _) = collect_health(&wired_secs, &active_bt_sec, accum_u, accum_o, accum_z, accum_max_ppm);
                prev_step_glitches = u0 + o0 + z0;
                prepared_seg = cur_seg;
                seg_start = Instant::now();
                st.active_channel = steps[cur_seg].0.clone();
                st.active_target_hz = steps[cur_seg].5;
                self.set_test30_status(st.clone());
            }

            if let Some(ref mut m) = mic_opt {
                drain_mic_mono_48k(m, &mut mic_raw, &mut mic_seg);
            }

            let seg_pos = seg_start.elapsed().as_secs_f64();
            let pad = unsafe { master_c.client.GetCurrentPadding().unwrap_or(0) };
            let write_dev = max_master_pad.saturating_sub(pad).min(master_c.buf_frames.saturating_sub(pad)) as usize;
            let frames = if master_resamp.needs_resample() {
                if write_dev > 0 { master_resamp.src_frames_for_dev(write_dev) } else { 0 }
            } else {
                write_dev
            };
            if frames > 0 {
                if master_buf.len() < frames * 2 { master_buf.resize(frames * 4, 0.0); }
                master_buf[..frames * 2].fill(0.0);
                for sd in &mut wired_secs {
                    if sd.buf.len() < frames * 2 { sd.buf.resize(frames * 4, 0.0); }
                    sd.buf[..frames * 2].fill(0.0);
                }
                if let Some(ref mut btsd) = active_bt_sec {
                    if btsd.buf.len() < frames * 2 { btsd.buf.resize(frames * 4, 0.0); }
                    btsd.buf[..frames * 2].fill(0.0);
                }
                let (_lbl, active_id, _dname, _rs, active_bus, cur_hz, is_sub) = &steps[cur_seg];
                let ramp = if seg_pos < 0.03 {
                    (seg_pos / 0.03) as f32
                } else if seg_pos > seg_dur_s - 0.03 {
                    ((seg_dur_s - seg_pos) / 0.03).max(0.0) as f32
                } else {
                    1.0
                };
                for i in 0..frames {
                    phase_acc += 2.0 * PI * cur_hz / (TARGET_SAMPLE_RATE as f64);
                    let raw = (phase_acc.sin() * (if *is_sub { 0.55 } else { 0.62 }) * ramp as f64) as f32;
                    let sig = if *is_sub {
                        soft_limit(sub_xo.process_mono_mode(raw, s.strict_sub_only) * 1.45, true)
                    } else {
                        raw
                    };
                    let (ol, or_) = apply_output_bus(*active_bus, sig, sig);
                    if active_id.eq_ignore_ascii_case(&master_target.device_id) {
                        master_buf[i * 2] = ol;
                        master_buf[i * 2 + 1] = or_;
                    } else if let Some(ref mut btsd) = active_bt_sec {
                        if btsd.device_id.eq_ignore_ascii_case(active_id) {
                            btsd.buf[i * 2] = ol;
                            btsd.buf[i * 2 + 1] = or_;
                        }
                    } else {
                        for sd in &mut wired_secs {
                            if sd.device_id.eq_ignore_ascii_case(active_id) {
                                sd.buf[i * 2] = ol;
                                sd.buf[i * 2 + 1] = or_;
                            }
                        }
                    }
                }
                Self::write_30s_master_frames(&master_c, &mut master_resamp, &master_buf, frames, write_dev);
                for sd in &mut wired_secs {
                    sd.push_block(frames);
                }
                if let Some(ref mut btsd) = active_bt_sec {
                    btsd.push_block(frames);
                }
            } else {
                for sd in &mut wired_secs { sd.service_idle(); }
                if let Some(ref mut btsd) = active_bt_sec { btsd.service_idle(); }
            }

            if seg_pos >= seg_dur_s {
                let (lbl, did, dname, role_s, _bus, tgt_hz, is_sub) = &steps[cur_seg];
                let (u, o, z, _ppm) = collect_health(&wired_secs, &active_bt_sec, accum_u, accum_o, accum_z, accum_max_ppm);
                let cur_g = u + o + z;
                let seg_g = cur_g.saturating_sub(prev_step_glitches);
                let (meas_hz, snr_db, spikes, tone_amp) = if has_mic {
                    analyze_tone_48k_full(&mic_seg, *tgt_hz)
                } else {
                    (*tgt_hz, 0.0, 0, 0.0)
                };
                if has_mic && !*is_sub && tone_amp > 1e-5 {
                    dev_amps.entry(did.to_ascii_lowercase()).or_default().push(tone_amp);
                }
                let err_hz = (meas_hz - *tgt_hz).abs();
                let ok = if has_mic {
                    seg_g == 0 && ((err_hz <= 4.5 && snr_db >= 14.0) || snr_db >= 22.0)
                } else {
                    seg_g == 0
                };
                st.latest_measured_hz = (meas_hz * 100.0).round() / 100.0;
                st.latest_snr_db = (snr_db * 10.0).round() / 10.0;
                st.channel_results.push(Test30sChannelResult {
                    channel_label: lbl.clone(),
                    device_name: dname.clone(),
                    role_short: role_s.clone(),
                    target_hz: *tgt_hz,
                    measured_hz: st.latest_measured_hz,
                    freq_err_hz: (err_hz * 100.0).round() / 100.0,
                    snr_db: st.latest_snr_db,
                    spikes,
                    bt_glitches: seg_g,
                    passed: ok,
                    is_sub: *is_sub,
                });
                cur_seg += 1;
            } else if last_ui_push.elapsed() >= Duration::from_millis(80) {
                last_ui_push = Instant::now();
                let (u, o, z, ppm) = collect_health(&wired_secs, &active_bt_sec, accum_u, accum_o, accum_z, accum_max_ppm);
                st.elapsed_sec = test_start.elapsed().as_secs_f64().min(st.total_sec.max(45.0));
                st.underruns = u;
                st.overruns = o;
                st.pad_zero_hits = z;
                st.drift_ppm = (ppm * 10.0).round() / 10.0;
                self.set_test30_status(st.clone());
            }
            if let Some(ref ev) = master_c.event { ev.wait(8); } else { thread::sleep(Duration::from_millis(2)); }
        }
        retire_bt(&mut active_bt_sec, &mut accum_u, &mut accum_o, &mut accum_z, &mut accum_max_ppm);

        // --- PHASE 2: Isolated 1-BT-at-a-Time Early-Lock Latency Rounds (stop early on <= 4 ms spread) ---
        let mut new_offsets = s.calibrated_device_offsets_ms.clone();
        let mut per_dev_mean_diffs: Vec<f64> = Vec::new();
        let mut bt_verified_map: BTreeMap<String, (f64, f64, usize)> = BTreeMap::new();

        if !cancelled(self) && mic_opt.is_some() && !master_target.is_bluetooth && !bt_sec_list.is_empty() {
            st.phase = "latency".to_string();
            st.phase_label = "Phase 2/3 · Locking Bluetooth latency (stops early once tight)…".to_string();
            st.active_target_hz = 0.0;
            self.set_test30_status(st.clone());

            let make_chirp = |f0: f64, f1: f64, ms: usize, amp: f64| -> Vec<f32> {
                let n = (TARGET_SAMPLE_RATE as usize) * ms / 1000;
                let mut v = Vec::with_capacity(n);
                let mut ph = 0.0_f64;
                for i in 0..n {
                    let u = i as f64 / n as f64;
                    ph += 2.0 * PI * (f0 + (f1 - f0) * u) / (TARGET_SAMPLE_RATE as f64);
                    v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * amp) as f32);
                }
                v
            };
            let bt_chirp = make_chirp(600.0, 2300.0, 80, 0.94);
            let lap_chirp = make_chirp(2600.0, 5200.0, 45, 0.85);
            let rounds_per_bt = test_plan.max_rounds_per_bt.max(3);
            let wired_q_ms = (max_master_pad as f64 * 1000.0) / (TARGET_SAMPLE_RATE as f64);
            let wired_stream_ms = master_c.reported_stream_latency_ms;

            for (bt_id, bt_full_name) in &bt_sec_list {
                if cancelled(self) { break; }
                let bt_name = short_label_for_dev(bt_full_name);
                st.active_channel = format!("Locking: {bt_name}");
                self.set_test30_status(st.clone());

                // Reset mic capture & preallocate buffer BEFORE starting BT A2DP stream so BT never underruns during mic reset
                let mut mic_lat = Vec::with_capacity(48000 * 9);
                if let Some(ref mut m) = mic_opt {
                    unsafe {
                        let _ = m.client.Stop();
                        let _ = m.client.Reset();
                        let _ = m.client.Start();
                    }
                }

                let mut bt_sd = if is_mobile_device_id(bt_id) {
                    if !self.mobile_bridge.is_client_connected(bt_id) {
                        st.quiet_mic_bt_names.push(bt_name.clone());
                        for ri in 0..3 {
                            st.latency_rounds.push(Test30sLatencyRound {
                                round: (ri + 1) as u8,
                                device_name: bt_name.clone(),
                                valid: false,
                                ..Default::default()
                            });
                        }
                        self.set_test30_status(st.clone());
                        continue;
                    }
                    self.mobile_bridge.clear_accum(bt_id);
                    // Prime Wi-Fi/USB phone queue + force fresh RTT/buffer pong telemetry BEFORE Phase 2 starts
                    let warm_zeros = vec![0.0_f32; 480 * 2];
                    let _ = self.mobile_bridge.force_ping(bt_id);
                    for wi in 0..45usize {
                        if cancelled(self) {
                            break;
                        }
                        if wi == 22 {
                            let _ = self.mobile_bridge.force_ping(bt_id);
                        }
                        self.mobile_bridge.push_pcm(bt_id, &warm_zeros, 480, 0.0);
                        thread::sleep(Duration::from_millis(10));
                    }
                    // Reset mic after phone warmup so Phase 2 capture aligns cleanly with Round 1..N
                    if let Some(ref mut m) = mic_opt {
                        unsafe {
                            let _ = m.client.Stop();
                            let _ = m.client.Reset();
                            let _ = m.client.Start();
                        }
                        mic_lat.clear();
                    }
                    Some(TestSecDev {
                        device_id: bt_id.clone(),
                        is_bt: false,
                        output: SyncedEndpointOutput::new(),
                        mobile_bridge: Some(Arc::clone(&self.mobile_bridge)),
                        buf: vec![0.0_f32; 4096],
                        delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                        delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                    })
                } else {
                    let mut bt_out = SyncedEndpointOutput::new();
                    if bt_out.open_res(&en, bt_id, &s.latency_mode, TARGET_SAMPLE_RATE).is_err() {
                        st.quiet_mic_bt_names.push(bt_name.clone());
                        for ri in 0..3 {
                            st.latency_rounds.push(Test30sLatencyRound {
                                round: (ri + 1) as u8,
                                device_name: bt_name.clone(),
                                valid: false,
                                ..Default::default()
                            });
                        }
                        self.set_test30_status(st.clone());
                        continue;
                    }
                    Some(TestSecDev {
                        device_id: bt_id.clone(),
                        is_bt: true,
                        output: bt_out,
                        mobile_bridge: None,
                        buf: vec![0.0_f32; 4096],
                        delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                        delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                    })
                };
                let bt_q_ms = bt_sd.as_ref().unwrap().target_queue_ms();
                let bt_stream_ms = bt_sd.as_ref().unwrap().reported_stream_ms();

                let spacing = 45600usize; // 0.95s between rounds
                let first_ft = 57600usize; // 1.20s full A2DP radio + ASRC settle lead-in before Round 1
                let fire_ts: Vec<usize> = (0..rounds_per_bt).map(|k| first_ft + k * spacing).collect();
                let mut round_bt_streams = vec![bt_stream_ms; rounds_per_bt];
                let mut round_stream_captured = vec![false; rounds_per_bt];
                let mut round_ping_sent = vec![false; rounds_per_bt];
                let total_frames = first_ft + rounds_per_bt * spacing;
                let mut pos = 0usize;
                let p2_start = Instant::now();
                let max_p2_s = (total_frames as f64 / TARGET_SAMPLE_RATE as f64) + 2.2;
                let mut wake_phase = 0.0_f64;

                while !cancelled(self) && pos < total_frames && p2_start.elapsed().as_secs_f64() < max_p2_s {
                    if let Some(ref mut m) = mic_opt {
                        drain_mic_mono_48k(m, &mut mic_raw, &mut mic_lat);
                    }
                    if is_mobile_device_id(bt_id) {
                        if let Some(ref btsd_ref) = bt_sd {
                            for (ri, &ft) in fire_ts.iter().enumerate() {
                                if !round_ping_sent[ri] && pos + 9600 >= ft {
                                    round_ping_sent[ri] = true;
                                    let _ = self.mobile_bridge.force_ping(bt_id);
                                }
                                if !round_stream_captured[ri] && pos >= ft {
                                    round_stream_captured[ri] = true;
                                    round_bt_streams[ri] = btsd_ref.reported_stream_ms();
                                }
                            }
                        }
                    }
                    let pad = unsafe { master_c.client.GetCurrentPadding().unwrap_or(0) };
                    let write_dev = max_master_pad.saturating_sub(pad).min(master_c.buf_frames.saturating_sub(pad)) as usize;
                    let frames = if master_resamp.needs_resample() {
                        if write_dev > 0 { master_resamp.src_frames_for_dev(write_dev) } else { 0 }
                    } else { write_dev };
                    if frames > 0 {
                        if master_buf.len() < frames * 2 { master_buf.resize(frames * 4, 0.0); }
                        master_buf[..frames * 2].fill(0.0);
                        for sd in &mut wired_secs {
                            if sd.buf.len() < frames * 2 { sd.buf.resize(frames * 4, 0.0); }
                            sd.buf[..frames * 2].fill(0.0);
                        }
                        let btsd = bt_sd.as_mut().unwrap();
                        if btsd.buf.len() < frames * 2 { btsd.buf.resize(frames * 4, 0.0); }
                        for i in 0..frames {
                            let g = pos + i;
                            let mut lv = 0.0_f32;
                            let mut bv = 0.0_f32;
                            wake_phase += 2.0 * PI * 260.0 / (TARGET_SAMPLE_RATE as f64);
                            for &ft in &fire_ts {
                                if g >= ft && g < ft + lap_chirp.len() { lv = lap_chirp[g - ft]; }
                                // 280 ms 260 Hz pre-wake ending 25 ms before bt_chirp wakes BT Class-D amps cleanly
                                if g >= ft.saturating_sub(14640) && g < ft.saturating_sub(1200) {
                                    let env = (((g - ft.saturating_sub(14640)) as f64) / 960.0).min(1.0)
                                        * (((ft.saturating_sub(1200) - g) as f64) / 960.0).min(1.0);
                                    bv = (wake_phase.sin() * 0.34 * env) as f32;
                                }
                                if g >= ft && g < ft + bt_chirp.len() { bv = bt_chirp[g - ft]; }
                            }
                            master_buf[i * 2] = lv;
                            master_buf[i * 2 + 1] = lv;
                            btsd.buf[i * 2] = bv;
                            btsd.buf[i * 2 + 1] = bv;
                        }
                        Self::write_30s_master_frames(&master_c, &mut master_resamp, &master_buf, frames, write_dev);
                        for sd in &mut wired_secs { sd.push_block(frames); }
                        btsd.push_block(frames);
                        pos += frames;
                    } else {
                        for sd in &mut wired_secs { sd.service_idle(); }
                        if let Some(ref mut btsd) = bt_sd { btsd.service_idle(); }
                    }
                    if last_ui_push.elapsed() >= Duration::from_millis(80) {
                        last_ui_push = Instant::now();
                        let (u, o, z, ppm) = collect_health(&wired_secs, &bt_sd, accum_u, accum_o, accum_z, accum_max_ppm);
                        st.elapsed_sec = test_start.elapsed().as_secs_f64().min(st.total_sec.max(45.0));
                        st.underruns = u;
                        st.overruns = o;
                        st.pad_zero_hits = z;
                        st.drift_ppm = (ppm * 10.0).round() / 10.0;
                        self.set_test30_status(st.clone());
                    }
                    if let Some(ref ev) = master_c.event { ev.wait(8); } else { thread::sleep(Duration::from_millis(2)); }
                }

                // Drain trailing ~350 ms mic tail AFTER the last chirp before retiring BT stream cleanly
                if let Some(ref mut m) = mic_opt {
                    drain_mic_mono_48k(m, &mut mic_raw, &mut mic_lat);
                }
                retire_bt(&mut bt_sd, &mut accum_u, &mut accum_o, &mut accum_z, &mut accum_max_ppm);

                let used_cnt = fire_ts
                    .iter()
                    .filter(|&&ft| pos >= ft + 22000)
                    .count()
                    .max(1)
                    .min(fire_ts.len());
                let (mut dev_rounds, dev_diffs, verified_opt) = Self::extract_verified_bt_latency_rounds_with_streams(
                    &mic_lat,
                    &lap_chirp,
                    &bt_chirp,
                    &fire_ts[..used_cnt],
                    &bt_name,
                    is_mobile_device_id(bt_id),
                    wired_q_ms,
                    wired_stream_ms,
                    bt_q_ms,
                    bt_stream_ms,
                    &round_bt_streams[..used_cnt],
                );
                if let Some((mean_e, spread, cnt)) = verified_opt {
                    if cnt >= 3 && spread <= 6.0 {
                        st.converged_early = true;
                        st.phase_label = format!("Locked {bt_name} in {cnt} rounds (±{:.1} ms · {:.1} ms)!", spread * 0.5, mean_e);
                    }
                }
                st.latency_rounds.append(&mut dev_rounds);
                if !dev_diffs.is_empty() {
                    let dev_mean = dev_diffs.iter().sum::<f64>() / (dev_diffs.len() as f64);
                    per_dev_mean_diffs.push(dev_mean);
                }
                if let Some(ver) = verified_opt {
                    bt_verified_map.insert(bt_id.clone(), ver);
                } else {
                    st.quiet_mic_bt_names.push(bt_name.clone());
                }
                self.set_test30_status(st.clone());
            }
        } else if !cancelled(self) {
            st.phase = "latency".to_string();
            st.phase_label = "Phase 2/3 · Verifying clock & buffer stability…".to_string();
            st.active_channel = "All Connected".to_string();
            self.set_test30_status(st.clone());
            if master_target.is_bluetooth && !bt_sec_list.is_empty() {
                for (_, nm) in &bt_sec_list {
                    st.quiet_mic_bt_names.push(short_label_for_dev(nm));
                }
            }
            let p2 = Instant::now();
            while !cancelled(self) && p2.elapsed() < Duration::from_secs_f64(test_plan.wired_only_verify_s) {
                let pad = unsafe { master_c.client.GetCurrentPadding().unwrap_or(0) };
                let write_dev = max_master_pad.saturating_sub(pad).min(master_c.buf_frames.saturating_sub(pad)) as usize;
                let frames = if master_resamp.needs_resample() {
                    if write_dev > 0 { master_resamp.src_frames_for_dev(write_dev) } else { 0 }
                } else { write_dev };
                if frames > 0 {
                    if master_buf.len() < frames * 2 { master_buf.resize(frames * 4, 0.0); }
                    master_buf[..frames * 2].fill(0.0);
                    Self::write_30s_master_frames(&master_c, &mut master_resamp, &master_buf, frames, write_dev);
                    for sd in &mut wired_secs {
                        if sd.buf.len() < frames * 2 { sd.buf.resize(frames * 4, 0.0); }
                        sd.buf[..frames * 2].fill(0.0);
                        sd.output.push_and_drain(&sd.buf, frames);
                    }
                }
                st.elapsed_sec = test_start.elapsed().as_secs_f64().min(st.total_sec.max(45.0));
                self.set_test30_status(st.clone());
                thread::sleep(Duration::from_millis(6));
            }
        }

        // --- PHASE 3: Auto-Adjust Latency & Frequency Safety Settings ---
        let mut new_mode_opt: Option<String> = None;
        let mut new_xo_opt: Option<f64> = None;
        let mut any_offset_updated = false;
        let mut verify_secs: Vec<TestSecDev> = wired_secs;
        if !cancelled(self) {
            st.phase = "adjust".to_string();
            st.phase_label = "Phase 3/3 · Auto-adjusting latency & safety settings…".to_string();
            let (u, o, z, ppm) = collect_health(&verify_secs, &None, accum_u, accum_o, accum_z, accum_max_ppm);
            st.underruns = u;
            st.overruns = o;
            st.pad_zero_hits = z;
            st.drift_ppm = (ppm * 10.0).round() / 10.0;

            let (mean_diff_ms, jitter_ms) =
                summarize_verified_device_sync_stats(&bt_verified_map, &per_dev_mean_diffs);
            if mean_diff_ms > 0.0 {
                st.mean_diff_ms = mean_diff_ms;
                st.jitter_ms = jitter_ms;
            }
            for (bt_id, &(mean_e, spread, cnt)) in &bt_verified_map {
                let display_ms = if is_mobile_device_id(bt_id) {
                    let live_buf = self.mobile_bridge.live_transport_buf_ms(bt_id);
                    let out_lat = self.mobile_bridge.output_lat_ms(bt_id);
                    let hw_base = ((mean_e).clamp(15.0, 500.0) * 10.0).round() / 10.0;
                    let total_ms = (((hw_base + live_buf).clamp(25.0, 550.0)) * 10.0).round() / 10.0;
                    new_offsets.insert(mobile_meta_key("mobile_hw", bt_id), hw_base);
                    new_offsets.insert(mobile_meta_key("mobile_cal_ol", bt_id), out_lat);
                    new_offsets.insert(mobile_meta_key("mobile_trim", bt_id), 0.0);
                    new_offsets.insert(bt_id.clone(), total_ms);
                    total_ms
                } else {
                    new_offsets.insert(bt_id.clone(), mean_e);
                    mean_e
                };
                any_offset_updated = true;
                let nm = grouped
                    .iter()
                    .find(|(t, _)| t.device_id == *bt_id)
                    .map(|(t, _)| short_label_for_dev(&t.device_name))
                    .unwrap_or_else(|| "Bluetooth".to_string());
                st.adjustments.push(format!(
                    "Aligned {nm} offset → {display_ms:.1} ms ({cnt} clean rounds, ±{:.1} ms spread)",
                    spread * 0.5
                ));
            }
            if !st.quiet_mic_bt_names.is_empty() {
                st.adjustments.push(format!(
                    "Hold 1 earbud near mic or use BT Delay Fine-Tune with Sync Clap for: {}",
                    st.quiet_mic_bt_names.join(", ")
                ));
            } else if !bt_sec_list.is_empty() && !any_offset_updated {
                st.adjustments.push(
                    "Kept existing BT offset (mic chirp too quiet or noisy to verify cleanly)".to_string(),
                );
            }
            let total_glitches = u + o + z;
            if (u > 0 || total_glitches > 2) && !bt_sec_list.is_empty() {
                let upgraded = match s.latency_mode.as_str() {
                    "ultra" | "low" => Some("balanced"),
                    "balanced" => Some("smooth"),
                    _ => None,
                };
                if let Some(m) = upgraded {
                    new_mode_opt = Some(m.to_string());
                    st.recommended_latency_mode = m.to_string();
                    st.adjustments.push(format!("Upgraded sync buffer → {} (detected {total_glitches} BT glitches)", m));
                }
            } else if !bt_sec_list.is_empty() {
                st.recommended_latency_mode = s.latency_mode.clone();
                st.adjustments.push(format!("BT buffer {} clean (0 underruns, 0 drops)", s.latency_mode));
            }
            let has_sub = targets.iter().any(|t| t.role == SpeakerRole::Subwoofer);
            if has_sub && s.strict_sub_only && s.woofer_crossover_hz > 105.0 {
                new_xo_opt = Some(88.0);
                st.adjustments.push("Clamped strict subwoofer cutoff → 88 Hz (boom-only)".to_string());
            }

            let rec_routing = crate::models::recommended_routing_preset_for_setup(&s);
            st.adjustments.push(format!(
                "Matched 5.1/7.1 channel routing → {}",
                rec_routing.label()
            ));
            let split_fr = has_split_front_speakers(&targets);
            let lap_makeup_gain = compute_laptop_makeup_gain_db(&s, &devs, &targets, &dev_amps, split_fr);
            if let Some((_, _, boost_db)) = lap_makeup_gain {
                st.adjustments.push(format!(
                    "Balanced quiet laptop speaker → {boost_db:+.1} dB to match external/BT"
                ));
            }
            st.adjustments.push(
                "Locked calibrated Sync, Routing & Sub values against accidental edits".to_string(),
            );

            let pass_cnt = st.channel_results.iter().filter(|r| r.passed).count();
            let tot_cnt = st.channel_results.len();
            let lock_tag = if st.converged_early { " · Early Lock" } else { "" };
            let summary = if any_offset_updated {
                format!(
                    "Sync test done: {pass_cnt}/{tot_cnt} checks clean · {} · Synced BT ({:.1} ms jitter{lock_tag}) · {} glitches",
                    rec_routing.label(),
                    st.jitter_ms,
                    total_glitches
                )
            } else {
                format!(
                    "Sync test done: {pass_cnt}/{tot_cnt} checks clean · {} · {} glitches",
                    rec_routing.label(),
                    total_glitches
                )
            };
            st.summary = summary.clone();
            {
                let mut g = self.shared.lock().unwrap();
                if any_offset_updated {
                    g.settings.calibrated_device_offsets_ms = new_offsets.clone();
                    g.settings.external_delay_ms = 0.0;
                    g.settings.laptop_delay_ms = 0.0;
                    g.settings.rear_delay_ms = 0.0;
                    g.settings.rear_right_delay_ms = 0.0;
                    g.settings.auto_sync_enabled = true;
                }
                if let Some(ref m) = new_mode_opt {
                    g.settings.latency_mode = m.clone();
                }
                if let Some(xo) = new_xo_opt {
                    g.settings.woofer_crossover_hz = xo;
                }
                if let Some((ref lap_id, lap_role, gain_db)) = lap_makeup_gain {
                    apply_laptop_makeup_to_settings(&mut g.settings, lap_id, lap_role, gain_db, split_fr);
                }
                crate::models::apply_routing_preset_to_settings(&mut g.settings, rec_routing);
                g.settings.test_calibration_locked = true;
                g.settings.test_calibrated_summary = summary.clone();
                g.pending_test30 = Some(Test30sAdjustment {
                    calibrated_offsets_ms: new_offsets.clone(),
                    latency_mode: new_mode_opt.clone(),
                    woofer_crossover_hz: new_xo_opt,
                    routing_preset: Some(rec_routing),
                    laptop_makeup_gain: lap_makeup_gain,
                    lock_calibrated_values: true,
                    reset_manual_trims: any_offset_updated,
                    summary,
                });
            }
            self.set_test30_status(st.clone());

            // --- PHASE 4: Synchronized Confirmation Chime using Newly Calibrated Offsets! ---
            st.phase = "verify".to_string();
            st.phase_label = "Playing synchronized verification chimes on all channels…".to_string();
            st.active_channel = "All Channels (Synced)".to_string();
            st.active_target_hz = 659.25;
            self.set_test30_status(st.clone());

            for (bt_id, _) in &bt_sec_list {
                if is_mobile_device_id(bt_id) {
                    if self.mobile_bridge.is_client_connected(bt_id) {
                        verify_secs.push(TestSecDev {
                            device_id: bt_id.clone(),
                            is_bt: false,
                            output: SyncedEndpointOutput::new(),
                            mobile_bridge: Some(Arc::clone(&self.mobile_bridge)),
                            buf: vec![0.0_f32; 4096],
                            delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                            delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                        });
                    }
                } else {
                    let mut out = SyncedEndpointOutput::new();
                    if out.open_res(&en, bt_id, &s.latency_mode, TARGET_SAMPLE_RATE).is_ok() {
                        verify_secs.push(TestSecDev {
                            device_id: bt_id.clone(),
                            is_bt: true,
                            output: out,
                            mobile_bridge: None,
                            buf: vec![0.0_f32; 4096],
                            delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                            delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
                        });
                    }
                }
            }

            let master_q_ms = (max_master_pad as f64 * 1000.0) / (master_c.dev_sr.max(8000) as f64);
            let master_ep = EndpointTimingInput {
                active: true,
                device_id: master_target.device_id.clone(),
                is_bluetooth: master_c.is_bluetooth,
                reported_stream_ms: master_c.reported_stream_latency_ms,
                queue_ms: master_q_ms,
            };
            let (m_extra, _) = estimated_extra_hw_ms(&master_ep, &new_offsets);
            let mut floor_ms = master_ep.queue_ms + master_ep.reported_stream_ms + m_extra;
            let mut sec_paths = Vec::with_capacity(verify_secs.len());
            for sd in &verify_secs {
                let (ex, cal) = estimated_extra_hw_ms(
                    &EndpointTimingInput {
                        active: true,
                        device_id: sd.device_id.clone(),
                        is_bluetooth: sd.is_bt,
                        reported_stream_ms: sd.reported_stream_ms(),
                        queue_ms: sd.target_queue_ms(),
                    },
                    &new_offsets,
                );
                let p = if sd.mobile_bridge.is_some() && cal {
                    ex
                } else {
                    sd.target_queue_ms() + sd.reported_stream_ms() + ex
                };
                if p > floor_ms { floor_ms = p; }
                sec_paths.push(p);
            }
            let master_delay_s = (floor_ms - (master_ep.queue_ms + master_ep.reported_stream_ms + m_extra)).clamp(0.0, 450.0) * 48.0;
            let mut master_dl = FractionalDelayLine::new(MAX_DELAY_SAMPLES);
            let mut verify_pos = 0usize;
            let verify_start = Instant::now();
            let remain_s = 2.2_f64;
            let chimes: &[(usize, f64)] = &[(9600, 440.0), (43200, 659.25), (76800, 880.0)];
            while !cancelled(self) && verify_start.elapsed().as_secs_f64() < remain_s {
                let pad = unsafe { master_c.client.GetCurrentPadding().unwrap_or(0) };
                let write_dev = max_master_pad.saturating_sub(pad).min(master_c.buf_frames.saturating_sub(pad)) as usize;
                let frames = if master_resamp.needs_resample() {
                    if write_dev > 0 { master_resamp.src_frames_for_dev(write_dev) } else { 0 }
                } else { write_dev };
                if frames > 0 {
                    if master_buf.len() < frames * 2 { master_buf.resize(frames * 4, 0.0); }
                    for sd in &mut verify_secs {
                        if sd.buf.len() < frames * 2 { sd.buf.resize(frames * 4, 0.0); }
                    }
                    for i in 0..frames {
                        let g = verify_pos + i;
                        let mut sig = 0.0_f32;
                        for &(st_i, f) in chimes {
                            if g >= st_i && g < st_i + 12000 {
                                let u = (g - st_i) as f64 / 12000.0;
                                let env = (u * PI).sin() * (-u * 1.4).exp();
                                sig = ((2.0 * PI * f * (g - st_i) as f64 / 48000.0).sin() * env * 0.45) as f32;
                            }
                        }
                        let m_d = master_dl.process(sig, master_delay_s);
                        master_buf[i * 2] = m_d;
                        master_buf[i * 2 + 1] = m_d;
                        for (si, sd) in verify_secs.iter_mut().enumerate() {
                            let ds = (floor_ms - sec_paths[si]).clamp(0.0, 450.0) * 48.0;
                            let d_l = sd.delay_l.process(sig, ds);
                            let d_r = sd.delay_r.process(sig, ds);
                            sd.buf[i * 2] = d_l;
                            sd.buf[i * 2 + 1] = d_r;
                        }
                    }
                    Self::write_30s_master_frames(&master_c, &mut master_resamp, &master_buf, frames, write_dev);
                    for sd in &mut verify_secs { sd.push_block(frames); }
                    verify_pos += frames;
                }
                if last_ui_push.elapsed() >= Duration::from_millis(80) {
                    last_ui_push = Instant::now();
                    st.elapsed_sec = test_start.elapsed().as_secs_f64().min(st.total_sec.max(45.0));
                    self.set_test30_status(st.clone());
                }
                if let Some(ref ev) = master_c.event { ev.wait(8); } else { thread::sleep(Duration::from_millis(2)); }
            }
        }

        unsafe {
            let _ = master_c.client.Stop();
            if let Some(ref mut m) = mic_opt { let _ = m.client.Stop(); }
        }
        for sd in &mut verify_secs {
            sd.close_sec();
        }

        let was_cancelled = cancelled(self);
        let done_elapsed = (test_start.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        st.running = false;
        st.cancelled = was_cancelled;
        st.completed = !was_cancelled;
        st.elapsed_sec = done_elapsed;
        if !was_cancelled {
            st.total_sec = done_elapsed.max(1.0);
        }
        st.phase = if was_cancelled { "idle".to_string() } else { "done".to_string() };
        st.phase_label = if was_cancelled { "Stopped".to_string() } else { "Locked in sync".to_string() };
        st.active_channel.clear();
        self.set_test30_status(st);

        self.calibration_active.store(false, Ordering::SeqCst);
        self.devices_changed.store(true, Ordering::Relaxed);
    }
}

fn summarize_verified_device_sync_stats(
    bt_verified_map: &BTreeMap<String, (f64, f64, usize)>,
    per_dev_mean_diffs: &[f64],
) -> (f64, f64) {
    let mean_diff_ms = per_dev_mean_diffs
        .iter()
        .copied()
        .fold(0.0_f64, f64::max);
    let max_spread = bt_verified_map
        .values()
        .map(|&(_, spread, _)| spread)
        .fold(0.0_f64, f64::max);
    (
        (mean_diff_ms * 10.0).round() / 10.0,
        (max_spread * 10.0).round() / 10.0,
    )
}

fn analyze_tone_48k_full(samples: &[f32], target_hz: f64) -> (f64, f64, u32, f64) {
    if samples.len() < 2048 {
        return (0.0, 0.0, 0, 0.0);
    }
    // Skip trailing 50 ms fade-out ramp when full segment is available so steady-state plateau is FFT'd
    let end = if samples.len() >= 14000 {
        samples.len().saturating_sub(2400)
    } else {
        samples.len()
    };
    let n_use = end.min(8192);
    let start = end.saturating_sub(n_use);
    let seg = &samples[start..end];
    let mut fft_n = 1usize;
    while fft_n * 2 <= seg.len() && fft_n < 8192 {
        fft_n <<= 1;
    }
    let s_off = seg.len() - fft_n;
    let mut re = vec![0.0_f32; fft_n];
    let mut im = vec![0.0_f32; fft_n];
    for i in 0..fft_n {
        let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / (fft_n as f64)).cos()) as f32;
        re[i] = seg[s_off + i] * w;
    }
    let fft = crate::dsp::Radix2Fft::new(fft_n);
    fft.forward(&mut re, &mut im);
    let half = fft_n / 2;
    let mut mags = vec![0.0_f64; half];
    let mut best_k = 1usize;
    let mut best_m = 0.0_f64;
    // Reject <240 Hz laptop fan / PSU mains hum during mid/high-frequency speaker checks (>=280 Hz)
    let low_search = if target_hz < 150.0 {
        40.0
    } else if target_hz >= 280.0 {
        240.0
    } else {
        100.0
    };
    let min_k = ((low_search * fft_n as f64) / 48000.0).ceil().max(1.0) as usize;
    let max_k = ((8000.0 * fft_n as f64) / 48000.0).floor().min((half - 2) as f64) as usize;
    for k in min_k..=max_k {
        let m = ((re[k] as f64).powi(2) + (im[k] as f64).powi(2)).sqrt();
        mags[k] = m;
        if m > best_m {
            best_m = m;
            best_k = k;
        }
    }
    let y0 = mags[best_k.saturating_sub(1)];
    let y1 = mags[best_k];
    let y2 = mags[(best_k + 1).min(half - 1)];
    let denom = y0 - 2.0 * y1 + y2;
    let delta = if denom.abs() > 1e-12 { (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5) } else { 0.0 };
    let peak_hz = ((best_k as f64) + delta) * 48000.0 / (fft_n as f64);
    let tgt_k = ((target_hz * fft_n as f64) / 48000.0).round() as usize;
    let mut tgt_m = 0.0_f64;
    for k in tgt_k.saturating_sub(3)..=(tgt_k + 3).min(half - 1) {
        tgt_m = tgt_m.max(mags[k]);
    }
    let mut noise_bins = Vec::new();
    for k in min_k..=max_k {
        let near_f = (k as isize - tgt_k as isize).abs() <= 6;
        let near_h2 = (k as isize - (tgt_k * 2) as isize).abs() <= 5;
        let near_h3 = (k as isize - (tgt_k * 3) as isize).abs() <= 5;
        if !near_f && !near_h2 && !near_h3 {
            noise_bins.push(mags[k]);
        }
    }
    noise_bins.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med_noise = if noise_bins.is_empty() { 1e-9 } else { noise_bins[noise_bins.len() / 2].max(1e-9) };
    let snr_db = 20.0 * (tgt_m.max(1e-9) / med_noise).log10();
    let mut diffs: Vec<f32> = seg.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
    diffs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med_d = if diffs.is_empty() { 1e-5 } else { diffs[diffs.len() / 2].max(1e-4) };
    let spikes = seg.windows(2).filter(|w| (w[1] - w[0]).abs() > (med_d * 10.0).max(0.08)).count() as u32;
    let tone_amp = tgt_m / (fft_n as f64 * 0.25).max(1.0);
    (peak_hz, snr_db, spikes, tone_amp)
}

/// Applies built-in laptop makeup boost across `device_gains_db` and its active channel gain field.
pub fn apply_laptop_makeup_to_settings(
    s: &mut AppSettings,
    lap_dev_id: &str,
    lap_role: SpeakerRole,
    gain_db: f64,
    split_front: bool,
) {
    let g = gain_db.clamp(-24.0, 18.0);
    if !lap_dev_id.is_empty() {
        if let Some((_, val)) = s
            .device_gains_db
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(lap_dev_id))
        {
            *val = g;
        } else {
            s.device_gains_db.insert(lap_dev_id.to_string(), g);
        }
    }
    match lap_role {
        SpeakerRole::Center => s.center_gain_db = g,
        SpeakerRole::FrontRight if split_front => s.front_right_gain_db = g,
        SpeakerRole::RearLeft | SpeakerRole::SideLeft => s.rear_gain_db = g,
        SpeakerRole::RearRight | SpeakerRole::SideRight => s.rear_right_gain_db = g,
        _ => s.external_gain_db = g,
    }
}

fn compute_laptop_makeup_gain_db(
    s: &AppSettings,
    devs: &[AudioDeviceInfo],
    targets: &[ResolvedSpeakerTarget],
    dev_amps: &BTreeMap<String, Vec<f64>>,
    split_front: bool,
) -> Option<(String, SpeakerRole, f64)> {
    let lap_t = targets.iter().find(|t| {
        !t.is_bluetooth
            && t.role != SpeakerRole::Subwoofer
            && find_by_id(devs, &t.device_id, Some("render")).map_or(false, |d| d.is_laptop_hint)
    })?;
    let avg = |id: &str| -> Option<f64> {
        let vals = dev_amps.get(&id.to_ascii_lowercase())?;
        if vals.is_empty() {
            return None;
        }
        Some(vals.iter().sum::<f64>() / vals.len() as f64)
    };
    let lap_amp = avg(&lap_t.device_id)?;
    let ext_amp = targets
        .iter()
        .filter(|t| {
            t.role != SpeakerRole::Subwoofer
                && !t.device_id.eq_ignore_ascii_case(&lap_t.device_id)
                && (t.is_bluetooth
                    || find_by_id(devs, &t.device_id, Some("render"))
                        .map_or(false, |d| !d.is_laptop_hint))
        })
        .filter_map(|t| avg(&t.device_id))
        .fold(0.0_f64, f64::max);
    if lap_amp <= 1e-5 || ext_amp <= lap_amp * 1.25 {
        return None;
    }
    let gap_db = 20.0 * (ext_amp / lap_amp).log10();
    let cur_db = match lap_t.role {
        SpeakerRole::Center => s.center_gain_db,
        SpeakerRole::FrontRight if split_front => s.front_right_gain_db,
        SpeakerRole::RearLeft | SpeakerRole::SideLeft => s.rear_gain_db,
        SpeakerRole::RearRight | SpeakerRole::SideRight => s.rear_right_gain_db,
        _ => s.external_gain_db,
    };
    let next_db = (((cur_db + gap_db) * 2.0).round() * 0.5).clamp(2.5, 12.0);
    if next_db <= cur_db + 0.4 {
        return None;
    }
    Some((lap_t.device_id.clone(), lap_t.role, next_db))
}

fn format_windows_mute_warning_for_devices(devs: &[AudioDeviceInfo], ids: &[&str]) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut probs = Vec::new();
    for id in ids {
        if id.is_empty() || is_mobile_device_id(id) || seen.iter().any(|s| s.eq_ignore_ascii_case(id)) {
            continue;
        }
        seen.push((*id).to_string());
        if let Some(d) = find_by_id(devs, id, Some("render")) {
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
            "Windows audio is muted/low on: {}. Click Unmute Windows or turn volume up in Windows Sound.",
            probs.join(", ")
        )
    }
}

fn short_label_for_dev(name: &str) -> String {
    let s = name.trim();
    if let (Some(a), Some(b)) = (s.find('('), s.rfind(')')) {
        if b > a + 1 {
            let prefix = s[..a].trim();
            let inner = s[a + 1..b].trim();
            if inner.eq_ignore_ascii_case("mobile") && !prefix.is_empty() {
                return s.chars().take(24).collect();
            }
            // Keep Realtek jack prefix ("Headphones (Realtek)" vs "Speakers (Realtek)") distinct
            if inner.to_ascii_lowercase().contains("realtek") && !prefix.is_empty() {
                return format!("{prefix} (Realtek)");
            }
            return inner.to_string();
        }
    }
    s.chars().take(18).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct AdaptiveTestPlan {
    pub seg_dur_s: f64,
    pub max_rounds_per_bt: usize,
    pub wired_only_verify_s: f64,
    pub estimated_total_sec: f64,
}

pub fn compute_adaptive_test_plan(
    step_count: usize,
    bt_sec_count: usize,
    _wired_sec_count: usize,
) -> AdaptiveTestPlan {
    let n_steps = step_count.clamp(1, 14);
    let seg_dur_s = if bt_sec_count > 0 { 1.55 } else { 1.25 };
    let p1_s = (n_steps as f64) * seg_dur_s;
    let max_rounds_per_bt = match bt_sec_count {
        0 => 0,
        1 => 5,
        _ => 5,
    };
    let wired_only_verify_s = 1.8;
    let p2_budget_s = if bt_sec_count == 0 {
        wired_only_verify_s
    } else {
        (bt_sec_count as f64) * (1.2 + (max_rounds_per_bt as f64) * 0.95) + 0.5
    };
    let estimated_total_sec = (p1_s + p2_budget_s + 2.4).clamp(6.0, 45.0);
    AdaptiveTestPlan {
        seg_dur_s,
        max_rounds_per_bt,
        wired_only_verify_s,
        estimated_total_sec: (estimated_total_sec * 10.0).round() / 10.0,
    }
}

impl Drop for AudioRouter {
    fn drop(&mut self) {
        self.want_running.store(false, Ordering::SeqCst);
        self.stop_requested.store(true, Ordering::Relaxed);
        self.test30_cancel.store(true, Ordering::SeqCst);
        if let Some(tx) = self.com_tx.lock().unwrap().take() {
            let _ = tx.send(AsyncRouterCmd::Shutdown);
        }
        if let Some(h) = self.com_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        self.stop_engine_workers_sync();
        self.media.lock().unwrap().decoder = None;
    }
}

struct ManagedSlot {
    target: ResolvedSpeakerTarget,
    bindings: Vec<(SpeakerRole, OutputBus)>,
    is_master: bool,
    output: SyncedEndpointOutput,
    mobile_bridge: Option<Arc<MobileBridge>>,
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
    rms_l_sq: f64,
    rms_r_sq: f64,
    rms_smooth: f64,
    rms_l_smooth: f64,
    rms_r_smooth: f64,
    clipping: bool,
}

impl ManagedSlot {
    fn new_master(target: ResolvedSpeakerTarget, stream_ms: f64) -> Self {
        let init_bind = vec![(target.role, target.output_bus)];
        Self {
            target,
            bindings: init_bind,
            is_master: true,
            output: SyncedEndpointOutput::new(),
            mobile_bridge: None,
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
            rms_l_sq: 0.0,
            rms_r_sq: 0.0,
            rms_smooth: 0.0,
            rms_l_smooth: 0.0,
            rms_r_smooth: 0.0,
            clipping: false,
        }
    }

    fn new_unopened(target: ResolvedSpeakerTarget) -> Self {
        let init_bind = vec![(target.role, target.output_bus)];
        Self {
            target,
            bindings: init_bind,
            is_master: false,
            output: SyncedEndpointOutput::new(),
            mobile_bridge: None,
            delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            lim_l: CleanPeakLimiter::default(),
            lim_r: CleanPeakLimiter::default(),
            out_buf: vec![0.0; 4096],
            queue_ms: 0.0,
            stream_ms: 0.0,
            path_ms: 0.0,
            applied_ms: 0.0,
            active: false,
            rms_sq: 0.0,
            rms_l_sq: 0.0,
            rms_r_sq: 0.0,
            rms_smooth: 0.0,
            rms_l_smooth: 0.0,
            rms_r_smooth: 0.0,
            clipping: false,
        }
    }

    fn open_mobile(target: ResolvedSpeakerTarget, bridge: Arc<MobileBridge>) -> Self {
        let connected = bridge.is_client_connected(&target.device_id);
        let est_ms = bridge.estimated_path_ms(&target.device_id);
        let init_bind = vec![(target.role, target.output_bus)];
        Self {
            target,
            bindings: init_bind,
            is_master: false,
            output: SyncedEndpointOutput::new(),
            mobile_bridge: Some(bridge),
            delay_l: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            delay_r: FractionalDelayLine::new(MAX_DELAY_SAMPLES),
            lim_l: CleanPeakLimiter::default(),
            lim_r: CleanPeakLimiter::default(),
            out_buf: vec![0.0; 4096],
            queue_ms: 0.0,
            stream_ms: est_ms,
            path_ms: 0.0,
            applied_ms: 0.0,
            active: connected,
            rms_sq: 0.0,
            rms_l_sq: 0.0,
            rms_r_sq: 0.0,
            rms_smooth: 0.0,
            rms_l_smooth: 0.0,
            rms_r_smooth: 0.0,
            clipping: false,
        }
    }

    fn open_secondary_deferred(
        en: &IMMDeviceEnumerator,
        target: ResolvedSpeakerTarget,
        latency_mode: &str,
    ) -> Result<Self, String> {
        let mut output = SyncedEndpointOutput::new();
        output.open_res_mode(en, &target.device_id, latency_mode, TARGET_SAMPLE_RATE, false)?;
        let queue_ms = output.target_queue_ms();
        let stream_ms = output.reported_stream_ms();
        let init_bind = vec![(target.role, target.output_bus)];
        Ok(Self {
            target,
            bindings: init_bind,
            is_master: false,
            output,
            mobile_bridge: None,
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
            rms_l_sq: 0.0,
            rms_r_sq: 0.0,
            rms_smooth: 0.0,
            rms_l_smooth: 0.0,
            rms_r_smooth: 0.0,
            clipping: false,
        })
    }

    fn is_ready(&self) -> bool {
        if let Some(ref mb) = self.mobile_bridge {
            mb.is_client_connected(&self.target.device_id)
        } else {
            self.is_master || self.output.is_ready()
        }
    }

    fn ensure_started(&mut self) {
        if self.mobile_bridge.is_none() && !self.is_master {
            self.output.ensure_started();
        }
    }

    fn flush_to_equilibrium(&mut self) {
        if self.mobile_bridge.is_none() && !self.is_master {
            self.output.flush_to_equilibrium();
        }
    }

    fn push_block(&mut self, frames: usize) {
        if let Some(ref mb) = self.mobile_bridge {
            mb.update_role_state(
                &self.target.device_id,
                self.target.role,
                self.target.output_bus,
                self.applied_ms,
            );
            mb.update_applied_delay(&self.target.device_id, self.applied_ms);
            mb.push_pcm(&self.target.device_id, &self.out_buf, frames, self.rms_smooth);
        } else if !self.is_master {
            self.output.push_and_drain(&self.out_buf, frames);
        }
    }

    fn service_idle(&mut self) {
        if let Some(ref mb) = self.mobile_bridge {
            let _ = mb.push_ping_or_keepalive(&self.target.device_id);
        } else if !self.is_master {
            self.output.service_if_low();
        }
    }

    fn take_stream_lost(&mut self) -> bool {
        if let Some(ref mb) = self.mobile_bridge {
            !mb.is_client_connected(&self.target.device_id)
        } else if !self.is_master {
            self.output.take_stream_lost()
        } else {
            false
        }
    }

    fn drift_ppm(&self) -> f64 {
        if self.mobile_bridge.is_some() || self.is_master {
            0.0
        } else {
            self.output.drift_ppm()
        }
    }

    fn close_slot(&mut self) {
        if let Some(ref mb) = self.mobile_bridge {
            mb.flush_client(&self.target.device_id);
        } else if !self.is_master {
            self.output.close();
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LiveRearExtractor {
    rear_env_l: f32,
    rear_env_r: f32,
    rear_lr_dot: f32,
    rear_anti_e: f32,
    rear_mask_env: f32,
    front_cancel_env: f32,
    lp_l: f32,
    lp_r: f32,
}

impl Default for LiveRearExtractor {
    fn default() -> Self {
        Self {
            rear_env_l: 0.0,
            rear_env_r: 0.0,
            rear_lr_dot: 0.0,
            rear_anti_e: 0.0,
            rear_mask_env: 0.0,
            front_cancel_env: 0.0,
            lp_l: 0.0,
            lp_r: 0.0,
        }
    }
}

impl LiveRearExtractor {
    #[inline]
    fn surround_front_cancel(&self) -> f32 {
        self.front_cancel_env
    }

    #[inline]
    fn step(&mut self, in_l: f32, in_r: f32, c_act: f32, amb: f32) -> (f32, f32) {
        let side = 0.5 * (in_l - in_r);
        let anti = (-in_l * in_r).max(0.0);

        // Smooth RMS / cross-correlation tracking (~10-14 ms at 48 kHz) eliminates 80-300 Hz bass ripple
        // that otherwise amplitude-modulates the rear difference signal into audible static/buzz during music.
        self.rear_env_l = self.rear_env_l * 0.9980 + (in_l * in_l) * 0.0020;
        self.rear_env_r = self.rear_env_r * 0.9980 + (in_r * in_r) * 0.0020;
        self.rear_lr_dot = self.rear_lr_dot * 0.9980 + (in_l * in_r) * 0.0020;
        self.rear_anti_e = self.rear_anti_e * 0.9975 + anti * 0.0025;

        let lr_total = self.rear_env_l + self.rear_env_r + 1e-12;
        let strictness = if amb <= 0.05 { 1.0 } else { (1.0 - amb * 1.3).max(0.25) };
        let c_duck = if c_act <= 0.50 && amb > 0.05 {
            1.0 - c_act * 0.25
        } else {
            let edge = if amb <= 0.05 {
                (1.0 - c_act * 1.9).max(0.0)
            } else {
                (1.0 - (c_act - 0.50) / (0.36 - (strictness - 0.25) * 0.06)).clamp(0.0, 1.0) * 0.88
            };
            edge * edge
        };

        // Track anti-phase Dolby Surround AND genuine L/R decorrelation while keeping single-channel
        // Front Left (1,0), Front Right (0,1), Mono (1,1), and near-mono music clean.
        let both_active = self.rear_env_l > 1e-7 && self.rear_env_r > 1e-7;
        let corr = if both_active {
            (self.rear_lr_dot / ((self.rear_env_l * self.rear_env_r).sqrt() + 1e-12)).clamp(-1.0, 1.0)
        } else {
            1.0
        };
        let decorr = (1.0 - corr).max(0.0);
        let ch_bal = if both_active {
            ((2.0 * self.rear_env_l.min(self.rear_env_r)) / lr_total).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let co_ch_gate = if amb <= 0.05 {
            ((ch_bal - 0.05) / 0.12).clamp(0.0, 1.0)
        } else {
            ((ch_bal - 0.07) / 0.14).clamp(0.0, 1.0)
        };
        let decorr_gate = ((decorr - 0.10) / 0.22).clamp(0.0, 1.0) * co_ch_gate;
        let anti_ratio = ((self.rear_anti_e * 2.0) / lr_total).clamp(0.0, 1.0);
        let anti_gate = ((anti_ratio - 0.04) / 0.12).clamp(0.0, 1.0);
        let wide_immersion = if amb >= 0.45 {
            ((decorr - 0.09) / 0.18).clamp(0.0, 1.0) * co_ch_gate
        } else {
            0.0
        };
        let surr_gate = if amb <= 0.05 {
            anti_gate.max(((decorr - 0.35) / 0.35).clamp(0.0, 1.0) * co_ch_gate)
        } else {
            anti_gate.max(decorr_gate).max(wide_immersion)
        };

        let cancel_tgt = if both_active && anti_ratio > 0.25 && corr < -0.10 {
            (((anti_ratio - 0.25) / 0.35).clamp(0.0, 1.0)
                * (((-corr) - 0.10) / 0.30).clamp(0.0, 1.0))
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cancel_coeff = if cancel_tgt > self.front_cancel_env { 0.006 } else { 0.002 };
        self.front_cancel_env += (cancel_tgt - self.front_cancel_env) * cancel_coeff;
        if cancel_tgt == 0.0 && self.front_cancel_env < 1e-4 {
            self.front_cancel_env = 0.0;
        }

        let target_rear_mask = c_duck * surr_gate;
        let mask_coeff = if target_rear_mask > self.rear_mask_env { 0.004 } else { 0.0015 };
        self.rear_mask_env += (target_rear_mask - self.rear_mask_env) * mask_coeff;
        if target_rear_mask == 0.0 && self.rear_mask_env < 1e-4 {
            self.rear_mask_env = 0.0;
        }
        if self.rear_mask_env == 0.0 {
            self.lp_l *= 0.99;
            self.lp_r *= 0.99;
            return (0.0, 0.0);
        }

        if amb <= 0.05 {
            (side * self.rear_mask_env, side * self.rear_mask_env)
        } else {
            // Balanced headroom-safe directional rear steering (no upward noise-floor expansion or +19 dB clipping)
            // plus gentle codec-swish smoothing (~6.8 kHz @ 48 kHz) on stereo-extracted ambience.
            let dir_bias = ((self.rear_env_l - self.rear_env_r) / lr_total).clamp(-1.0, 1.0);
            let base_boost = 1.40 + amb.clamp(0.0, 1.0) * 0.50;
            let boost = base_boost + 0.55 * anti_gate;
            let pan_l = (0.50 + dir_bias * 0.42).clamp(0.08, 0.92) * boost;
            let pan_r = (0.50 - dir_bias * 0.42).clamp(0.08, 0.92) * boost;
            let raw_rl = side * self.rear_mask_env * pan_l;
            let raw_rr = side * self.rear_mask_env * pan_r;
            self.lp_l += (raw_rl - self.lp_l) * 0.56;
            self.lp_r += (raw_rr - self.lp_r) * 0.56;
            (self.lp_l, self.lp_r)
        }
    }

    /// Coherent mono rear feed for single-Rear-speaker setups (e.g., RearRight-only Bluetooth)
    /// without destructive anti-phase cancellation across asymmetrical surround signals.
    #[inline]
    fn mono_from_pair(&self, _in_l: f32, _in_r: f32, _amb: f32, rl: f32, rr: f32) -> f32 {
        0.707 * (rl + rr)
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
    sl_out: f32,
    sr_out: f32,
    rear_mono: f32,
    mono_all: f32,
    wl: f32,
}

#[allow(clippy::too_many_arguments)]
fn compute_discrete_stem_outputs(
    s: &AppSettings,
    rt: &mut EngineDspRuntime,
    is_strict_discrete_test: bool,
    is_discrete_multichannel: bool,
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
    } else if is_discrete_multichannel && s.strict_isolation_v1 {
        // Strict discrete 5.1/7.1 separation: prevent Music/stereo bleed matrix weights from leaking FC into FL/FR
        (fl, fr, fc, fc, sl + bl, sr + br, lfe)
    } else {
        let strict_no_bleed = s.strict_isolation_v1 && s.center_bleed_ext <= 0.001 && has_lap;
        let mut ext_l_mix = mat.ext_left.clone();
        let mut ext_r_mix = mat.ext_right.clone();
        if strict_no_bleed {
            ext_l_mix.fc = 0.0;
            ext_r_mix.fc = 0.0;
        }
        (
            mix_channel(&ext_l_mix, fl, fr, fc, lfe, sl, sr, bl, br, side),
            mix_channel(&ext_r_mix, fl, fr, fc, lfe, sl, sr, bl, br, side),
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
        rt.woofer_crossover.process_mono_mode(w_raw, s.strict_sub_only)
    };
    let wl = w_filt * woofer_gain;
    // Discrete 7.1 Side vs Back surround feeds (falling back to Side when Back is zero/5.1)
    let sl_out = (if is_sync_or_solo { fl } else { if sl != 0.0 { sl } else { rl } }) * rear_gain;
    let sr_out = (if is_sync_or_solo { fr } else { if sr != 0.0 { sr } else { rr } }) * rear_right_gain;
    let mono_all = if is_sync_or_solo {
        fc
    } else {
        (0.5 * (fl + fr) + 0.707 * fc + 0.40 * (sl + sr + bl + br) + 0.30 * lfe).clamp(-1.0, 1.0) * ext_gain
    };

    DiscreteStems { el, er, ll, lr, rl, rr, sl_out, sr_out, rear_mono, mono_all, wl }
}

struct EngineDspRuntime {
    center_extractor: CenterExtractor,
    laptop_eq: SpeakerEqChain,
    woofer_crossover: SubwooferCrossover,
    sub_bass_gate: SubBassGate,
    rear_filter: RearSurroundFilter,
    lfe_fold_lp: LfeFrontFoldFilter,
    stereo_bass_lp: LfeFrontFoldFilter,
    media_rear_extractor: LiveRearExtractor,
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
            sub_bass_gate: SubBassGate::default(),
            rear_filter: RearSurroundFilter::default(),
            lfe_fold_lp: LfeFrontFoldFilter::default(),
            stereo_bass_lp: LfeFrontFoldFilter::default(),
            media_rear_extractor: LiveRearExtractor::default(),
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
        self.sub_bass_gate.reset();
        self.rear_filter.reset();
        self.lfe_fold_lp.reset();
        self.stereo_bass_lp.reset();
        self.media_rear_extractor = LiveRearExtractor::default();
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
            // Crisp dual-hit studio block clap (~48ms sustain) for accurate ear sync & clear BT meter detection
            let m = self.test_env_clock % 0.78;
            let env_a = if m < 0.048 {
                let atk = (m / 0.004).min(1.0);
                (atk * (-m * 55.0).exp()) as f32
            } else {
                0.0
            };
            let m2 = m - 0.14;
            let env_b = if m2 >= 0.0 && m2 < 0.042 {
                let atk = (m2 / 0.004).min(1.0);
                (atk * (-m2 * 62.0).exp()) as f32 * 0.75
            } else {
                0.0
            };
            let env = env_a + env_b;
            self.test_phase = (self.test_phase + 2.0 * PI * 980.0 * dt) % (2.0 * PI);
            self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * 64.0 * dt) % (2.0 * PI);
            let sig = ((self.test_phase.sin() * 0.65 + (self.test_phase * 2.0).sin() * 0.25 + (self.test_sub_phase).sin() * 0.20) as f32) * env * vol * 1.30;
            *fl = sig; *fr = sig; *fc = sig; *sl = sig; *sr = sig;
            let lfe_env = if m < 0.14 { (-m * 22.0).exp() as f32 } else { 0.0 };
            *lfe = (self.test_sub_phase.sin() as f32) * lfe_env * vol * 1.35;
            return;
        }

        if ch == "lfe" {
            let beat = self.test_env_clock % 0.80;
            let f = if beat < 0.14 { 76.0 - 185.0 * beat } else { 50.0 };
            self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * f * dt) % (2.0 * PI);
            let env = if beat < 0.015 {
                (beat / 0.015) as f32
            } else if beat < 0.62 {
                (-(beat - 0.015) * 4.0).exp() as f32
            } else {
                0.0
            };
            *lfe = (self.test_sub_phase.sin() as f32) * env * vol * 1.40;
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
                self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * 60.0 * dt) % (2.0 * PI);
                *lfe = (self.test_sub_phase.sin() as f32) * env * vol * 1.40;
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

fn detect_chirp_arrival_with_min_corr(
    mic_sig: &[f32],
    chirp: &[f32],
    search_start: usize,
    search_end: usize,
    min_corr: f64,
    min_snr: f64,
) -> Option<(f64, f64)> {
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
    let coarse_len = (len + 1) / 2;
    let mut env = vec![0.0_f64; coarse_len];
    let mut sum_sq = 0.0_f64;
    let mut max_c = 0.0_f64;
    let mut max_ck = 0usize;
    for ck in 0..coarse_len {
        let i = search_start + ck * 2;
        let mut dot = 0.0_f64;
        let mut j = 0usize;
        while j < chirp.len() {
            dot += (mic_sig[i + j] as f64) * (chirp[j] as f64);
            j += 2;
        }
        // Account for stride-2 subsampling (~half terms) relative to full chirp_norm
        let v = (dot.abs() * 2.0_f64.sqrt()) / chirp_norm;
        env[ck] = v;
        sum_sq += v * v;
        if v > max_c {
            max_c = v;
            max_ck = ck;
        }
    }

    let rms = (sum_sq / (coarse_len.max(1) as f64)).sqrt();
    if max_c < (rms * min_snr) || max_c < min_corr {
        return None;
    }

    // Refine exact wavefront peak around global coarse hit over [peak - 48 .. peak + 24]
    let coarse_thresh = max_c * 0.55;
    let first_ck = env.iter().position(|&v| v >= coarse_thresh).unwrap_or(max_ck);
    let win_lo = (search_start + first_ck * 2).saturating_sub(24).max(search_start);
    let win_hi = (win_lo + 72).min(end);
    let mut fine_env = vec![0.0_f64; win_hi.saturating_sub(win_lo)];
    for (fk, i) in (win_lo..win_hi).enumerate() {
        let mut dot = 0.0_f64;
        for j in 0..chirp.len() {
            dot += (mic_sig[i + j] as f64) * (chirp[j] as f64);
        }
        fine_env[fk] = dot.abs() / chirp_norm;
    }
    let fmax = fine_env.iter().cloned().fold(0.0_f64, f64::max);
    let f_thresh = fmax * 0.55;
    let f_first = fine_env.iter().position(|&v| v >= f_thresh).unwrap_or(0);
    let f_end = (f_first + 28).min(fine_env.len());
    let mut peak_i = win_lo + f_first;
    let mut best_v = fine_env[f_first];
    for (fk, &v) in fine_env[f_first..f_end].iter().enumerate() {
        if v > best_v {
            best_v = v;
            peak_i = win_lo + f_first + fk;
        }
    }
    Some((peak_i as f64, (max_c / rms.max(1e-9)).max(fmax / rms.max(1e-9))))
}

/// Finds the leading direct-path acoustic wavefront matching `chirp` in `mic_sig` within `[search_start..search_end]`.
fn detect_chirp_arrival(mic_sig: &[f32], chirp: &[f32], search_start: usize, search_end: usize) -> Option<f64> {
    detect_chirp_arrival_with_min_corr(mic_sig, chirp, search_start, search_end, 0.008, 3.0)
        .map(|(pk, _)| pk)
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

    // Pre-roll silence (longer cushion for BT A2DP) so streams settle without dropping the probe chirp
    let pre_ms = if spk.is_bluetooth { 180 } else { 90 };
    let pre_target = if spk.is_bluetooth { (spk.buf_frames / 2).min(1600) } else { (spk.buf_frames / 3).min(480) };
    let pre_start = Instant::now();
    while pre_start.elapsed() < Duration::from_millis(pre_ms) {
        drain_mic_mono_48k(mic, &mut raw_tmp, &mut mic_48k);
        unsafe {
            if let Ok(pad) = spk.client.GetCurrentPadding() {
                if pad < pre_target {
                    let w = (pre_target - pad).min(960);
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

fn probe_mobile_arrival(
    mb: &MobileBridge,
    mobile_id: &str,
    mic: &mut crate::core_audio::OpenedCaptureClient,
    chirp: &[f32],
    listen_ms: u64,
) -> Option<ChirpProbeResult> {
    if !mb.is_client_connected(mobile_id) {
        return None;
    }
    mb.clear_accum(mobile_id);
    unsafe {
        let _ = mic.client.Stop();
        let _ = mic.client.Reset();
        let _ = mic.client.Start();
    }

    let mut raw_tmp = vec![0.0_f32; 8192];
    let mut mic_48k = Vec::with_capacity((TARGET_SAMPLE_RATE as usize) * 3);

    // Send 900 ms quiet 260 Hz pre-wake + 120 ms silence so Android AudioOut_D/Chrome wakes cleanly
    let _ = mb.force_ping(mobile_id);
    let mut wake_buf = vec![0.0_f32; 480 * 2];
    let mut w_ph = 0.0_f64;
    for blk in 0..90usize {
        drain_mic_mono_48k(mic, &mut raw_tmp, &mut mic_48k);
        if blk == 45 {
            let _ = mb.force_ping(mobile_id);
        }
        for i in 0..480 {
            w_ph += 2.0 * PI * 260.0 / (TARGET_SAMPLE_RATE as f64);
            let amp = if blk < 78 { 0.08_f32 } else { 0.0_f32 };
            let v = (w_ph.sin() as f32) * amp;
            wake_buf[i * 2] = v;
            wake_buf[i * 2 + 1] = v;
        }
        mb.push_pcm(mobile_id, &wake_buf, 480, 0.08);
        thread::sleep(Duration::from_millis(10));
    }

    let tx_idx = mic_48k.len();
    let mut chirp_stereo = Vec::with_capacity(chirp.len() * 2);
    for &s in chirp {
        chirp_stereo.push(s);
        chirp_stereo.push(s);
    }
    mb.push_pcm(mobile_id, &chirp_stereo, chirp.len(), 0.75);
    mb.flush_client(mobile_id);

    let zeros = vec![0.0_f32; 480 * 2];
    let listen_start = Instant::now();
    let mut sent_tail = 0u64;
    while listen_start.elapsed() < Duration::from_millis(listen_ms) {
        drain_mic_mono_48k(mic, &mut raw_tmp, &mut mic_48k);
        let el = listen_start.elapsed().as_millis() as u64;
        while sent_tail + 10 <= el {
            mb.push_pcm(mobile_id, &zeros, 480, 0.0);
            sent_tail += 10;
        }
        thread::sleep(Duration::from_millis(3));
    }
    mb.flush_client(mobile_id);
    unsafe {
        let _ = mic.client.Stop();
    }
    let peak = detect_chirp_arrival(&mic_48k, chirp, tx_idx, mic_48k.len())?;
    Some(ChirpProbeResult {
        arrival_samples: peak - (tx_idx as f64),
        write_pad_ms: 0.0,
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
    virtual_bridge_installed: bool,
    virtual_bridge_driver: String,
    virtual_bridge_active: bool,
    virtual_bridge_warning: String,
}

/// Detects an installed, signed virtual audio cable driver (e.g. VB-Audio Virtual Cable,
/// Hi-Fi Cable, or Voicemeeter) for optional Windows Master Output Bridge mode.
pub fn detect_virtual_bridge_cable(devs: &[AudioDeviceInfo]) -> Option<VirtualBridgeCableInfo> {
    let rank_driver = |lower: &str| -> u8 {
        if lower.contains("cable input") {
            0
        } else if lower.contains("vb-audio") && !lower.contains("16ch") {
            1
        } else if lower.contains("hi-fi cable") {
            2
        } else if lower.contains("voicemeeter") {
            3
        } else if lower.contains("16ch") {
            4
        } else {
            5
        }
    };
    let render_dev = devs
        .iter()
        .filter(|d| {
            d.flow == "render"
                && d.is_active()
                && is_virtual_audio_bridge_candidate(&d.name.to_lowercase())
        })
        .min_by_key(|d| (rank_driver(&d.name.to_lowercase()), d.name.to_lowercase()))?;

    let r_low = render_dev.name.to_lowercase();
    let r_rank = rank_driver(&r_low);
    let capture_dev = devs
        .iter()
        .filter(|d| {
            d.flow == "capture"
                && d.is_active()
                && is_virtual_audio_bridge_candidate(&d.name.to_lowercase())
        })
        .min_by_key(|d| {
            let cl = d.name.to_lowercase();
            let same_family = (r_rank == 0 && (cl.contains("cable output") || cl.contains("vb-audio")))
                || (r_rank == 1 && cl.contains("hi-fi cable"))
                || (r_rank == 2 && cl.contains("voicemeeter"))
                || (!render_dev.container_id.is_empty()
                    && d.container_id.eq_ignore_ascii_case(&render_dev.container_id));
            (!same_family as u8, rank_driver(&cl), cl)
        });

    let driver_label = if r_low.contains("hi-fi cable") {
        "VB-Audio Hi-Fi Cable".to_string()
    } else if r_low.contains("vb-audio") || r_low.contains("cable input") {
        "VB-Audio Virtual Cable".to_string()
    } else if r_low.contains("voicemeeter") {
        "Voicemeeter Virtual".to_string()
    } else {
        render_dev.name.clone()
    };

    Some(VirtualBridgeCableInfo {
        render_id: render_dev.id.clone(),
        render_name: render_dev.name.clone(),
        render_channels: render_dev.channels,
        capture_id: capture_dev.map(|c| c.id.clone()).unwrap_or_default(),
        capture_name: capture_dev.map(|c| c.name.clone()).unwrap_or_default(),
        driver_label,
    })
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

fn format_adapter_limit_warning(name: &str, err: &str) -> String {
    format!(
        "Your Bluetooth adapter only allows 1 active audio stream right now — \"{}\" could not start alongside an active Bluetooth speaker ({}). Connect a second USB Bluetooth adapter or enable Dual Audio / LE Audio in Windows to play both together.",
        name, err
    )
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
            || is_virtual_audio_name(&n))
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
        "ultra" | "low" => 36.0,
        "smooth" | "safe" => 68.0,
        _ => 48.0,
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
    let out = if v > prev {
        prev * 0.25 + v * 0.75
    } else {
        prev * 0.80 + v * 0.20
    };
    if val == 0.0 && out < 1e-5 {
        0.0
    } else {
        out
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
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "BT SPEAKER".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                role: SpeakerRole::RearLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "Sony SRS-XB23".to_string(),
                is_bluetooth: true,
                bt_mac: "112233445566".to_string(),
                role: SpeakerRole::RearRight,
                output_bus: Default::default(),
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
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "X1".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                role: SpeakerRole::RearRight,
                output_bus: Default::default(),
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
        assert!(bt_bal >= 1104, "Balanced BT master >=23ms ({bt_bal})");
        assert!(bt_smooth >= 1632, "Smooth BT master >=34ms ({bt_smooth})");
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
    fn test_combine_all_mono_routes_identical_mono_and_delays_wired_to_match_bt() {
        let mut s = AppSettings::default();
        s.layout_profile = LayoutProfile::CombineAllMono;
        s.configured_speakers.clear();
        s.enable_laptop_speaker = true;
        s.calibrated_device_offsets_ms.insert("bt-x1".to_string(), 220.0);

        let devs = vec![
            AudioDeviceInfo {
                id: "wired-hp".to_string(),
                name: "Headphones (HP DHS-2111)".to_string(),
                flow: "render".to_string(),
                is_external_hint: true,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "lap-int".to_string(),
                name: "Speakers (Realtek(R) Audio)".to_string(),
                flow: "render".to_string(),
                is_laptop_hint: true,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-x1".to_string(),
                name: "Headphones (X1)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
        ];

        let (_ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(targets.len(), 3, "Combine All (Mono) must include all active clean devices");
        assert!(targets.iter().all(|t| t.role == SpeakerRole::MonoAll));

        // Verify fast wired devices get delayed to match slow BT device
        let picks: Vec<ConfiguredSpeakerPick> = targets
            .iter()
            .map(|t| ConfiguredSpeakerPick {
                device_id: t.device_id.clone(),
                device_name: t.device_name.clone(),
                is_bluetooth: t.is_bluetooth,
                bt_mac: String::new(),
                role: t.role,
                output_bus: t.output_bus,
            })
            .collect();
        let timings = estimate_picks_alignment(&s, &devs, &picks);
        let wired_delay = timings.iter().find(|t| t.device_name.contains("HP")).unwrap().applied_delay_ms;
        let lap_delay = timings.iter().find(|t| t.device_name.contains("Realtek")).unwrap().applied_delay_ms;
        let bt_delay = timings.iter().find(|t| t.device_name.contains("X1")).unwrap().applied_delay_ms;
        assert!(wired_delay > 200.0, "Wired HP must delay to match BT, got {wired_delay}");
        assert!(lap_delay > 200.0, "Laptop speaker must delay to match BT, got {lap_delay}");
        assert_eq!(bt_delay, 0.0, "Slowest BT speaker should have 0 extra delay");

        // Verify hard-panned stereo produces equal non-zero mono stem
        let mut rt = EngineDspRuntime::new();
        let stems = compute_discrete_stem_outputs(
            &s,
            &mut rt,
            false,
            false,
            false,
            false,
            false,
            true,
            true,
            false,
            false,
            false,
            false,
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        );
        assert!((stems.mono_all - 0.5).abs() < 0.02, "Expected 0.5 mono downmix for hard-left input, got {}", stems.mono_all);
    }

    #[test]
    fn test_surround_71_and_stacked_multi_device_per_channel_resolution_and_sync() {
        let mut s = AppSettings::default();
        s.layout_profile = LayoutProfile::Surround71;
        s.enable_laptop_speaker = false;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "w-fl-1".to_string(),
                device_name: "HP Left".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "w-fl-2".to_string(),
                device_name: "USB Left Stacked".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLeft, // Stacked 2nd device on Front Left!
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt-sl".to_string(),
                device_name: "BT Side L".to_string(),
                is_bluetooth: true,
                bt_mac: "112233445566".to_string(),
                role: SpeakerRole::SideLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt-bl".to_string(),
                device_name: "TR Back L".to_string(),
                is_bluetooth: true,
                bt_mac: "AABBCCDDEEFF".to_string(),
                role: SpeakerRole::RearLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt-sub".to_string(),
                device_name: "X1 Woofer".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                role: SpeakerRole::Subwoofer,
                output_bus: Default::default(),
            },
        ];
        let devs = vec![
            AudioDeviceInfo { id: "w-fl-1".into(), name: "HP Left".into(), flow: "render".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "w-fl-2".into(), name: "USB Left Stacked".into(), flow: "render".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "bt-sl".into(), name: "BT Side L".into(), flow: "render".into(), is_bluetooth: true, bt_mac: "112233445566".into(), bt_profile: "A2DP Stereo".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "bt-bl".into(), name: "TR Back L".into(), flow: "render".into(), is_bluetooth: true, bt_mac: "AABBCCDDEEFF".into(), bt_profile: "A2DP Stereo".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "bt-sub".into(), name: "X1 Woofer".into(), flow: "render".into(), is_bluetooth: true, bt_mac: "3BC88E486C5D".into(), bt_profile: "A2DP Stereo".into(), state_bits: 1, ..Default::default() },
        ];
        let (_ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(targets.len(), 5, "All 5 targets including stacked FL x2 must resolve");
        assert_eq!(targets.iter().filter(|t| t.role == SpeakerRole::FrontLeft).count(), 2);
        assert!(targets.iter().any(|t| t.role == SpeakerRole::SideLeft));
        assert!(targets.iter().any(|t| t.role == SpeakerRole::RearLeft));
        assert!(targets.iter().any(|t| t.role == SpeakerRole::Subwoofer));

        // Verify strict_sub_only clamps cutoff cleanly without mutating user field
        s.woofer_crossover_hz = 175.0;
        s.strict_sub_only = true;
        assert_eq!(effective_woofer_cutoff_hz(&s), 105.0);
        s.strict_sub_only = false;
        assert_eq!(effective_woofer_cutoff_hz(&s), 175.0);
    }

    #[test]
    fn test_strict_sub_strips_conflicting_song_role_on_same_device_bus() {
        let mut s = AppSettings::default();
        s.strict_sub_only = true;
        s.enable_laptop_speaker = false;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "bt-x1".to_string(),
                device_name: "Headphones (X1)".to_string(),
                is_bluetooth: true,
                bt_mac: "C18585A7FFEA".to_string(),
                role: SpeakerRole::FrontLR,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: "bt-x1".to_string(),
                device_name: "Headphones (X1)".to_string(),
                is_bluetooth: true,
                bt_mac: "C18585A7FFEA".to_string(),
                role: SpeakerRole::Subwoofer,
                output_bus: OutputBus::Both,
            },
        ];
        let devs = vec![AudioDeviceInfo {
            id: "bt-x1".to_string(),
            name: "Headphones (X1)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            is_bluetooth: true,
            bt_mac: "C18585A7FFEA".to_string(),
            bt_profile: "A2DP Stereo".to_string(),
            state_bits: 1,
            ..Default::default()
        }];
        let (_ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(targets.len(), 1, "Strict subwoofer must drop conflicting FrontLR song role from same bus");
        assert_eq!(targets[0].role, SpeakerRole::Subwoofer);

        // Verify real song mix (vocals/guitar/hi-hat vs 55 Hz boom) passes ONLY boom
        let mut xo = SubwooferCrossover::default();
        xo.configure(48000.0, effective_woofer_cutoff_hz(&s));
        let mut sq_music_only = 0.0_f64;
        let mut sq_with_boom = 0.0_f64;
        for i in 0..14400 {
            let t = i as f64 / 48000.0;
            let song_no_sub = (0.25 * (2.0 * std::f64::consts::PI * 165.0 * t).sin()
                + 0.30 * (2.0 * std::f64::consts::PI * 330.0 * t).sin()
                + 0.25 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()
                + 0.15 * (2.0 * std::f64::consts::PI * 4000.0 * t).sin()) as f32;
            let y_no = xo.process_mono_mode(song_no_sub, true);
            if i >= 4800 {
                sq_music_only += (y_no * y_no) as f64;
            }
        }
        xo.reset();
        for i in 0..14400 {
            let t = i as f64 / 48000.0;
            let boom = (0.55 * (2.0 * std::f64::consts::PI * 55.0 * t).sin()) as f32;
            let y_b = xo.process_mono_mode(boom, true);
            if i >= 4800 {
                sq_with_boom += (y_b * y_b) as f64;
            }
        }
        let rms_music = (sq_music_only / 9600.0).sqrt();
        let rms_boom = (sq_with_boom / 9600.0).sqrt();
        assert!(rms_boom > 0.33, "55 Hz boom must pass strong: {rms_boom}");
        assert!(rms_music < 0.008, "Song vocals/bass-line/hi-hat must be dead quiet on Sub: {rms_music}");
    }

    #[test]
    fn test_multi_channel_single_device_lr_split_and_mix() {
        // Discrete L/R split onto ONE physical 2-ch laptop speaker (Realtek)
        assert_eq!(apply_output_bus(OutputBus::Left, 0.8, 0.8), (0.8, 0.0));
        assert_eq!(apply_output_bus(OutputBus::Right, 0.6, 0.6), (0.0, 0.6));
        assert_eq!(apply_output_bus(OutputBus::Both, 0.4, 0.9), (0.4, 0.9));
        // Stereo signal routed to Left bus collapses cleanly to Left speaker only
        assert_eq!(apply_output_bus(OutputBus::Left, 1.0, 0.2), (0.6, 0.0));
        assert_eq!(apply_output_bus(OutputBus::Right, 1.0, 0.2), (0.0, 0.6));

        let mut s = AppSettings::default();
        s.enable_laptop_speaker = false;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "realtek-int".to_string(),
                device_name: "Speakers (Realtek(R) Audio)".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLeft,
                output_bus: OutputBus::Left,
            },
            ConfiguredSpeakerPick {
                device_id: "realtek-int".to_string(),
                device_name: "Speakers (Realtek(R) Audio)".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontRight,
                output_bus: OutputBus::Right,
            },
            ConfiguredSpeakerPick {
                device_id: "realtek-int".to_string(),
                device_name: "Speakers (Realtek(R) Audio)".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::Center,
                output_bus: OutputBus::Both,
            },
        ];
        let devs = vec![AudioDeviceInfo {
            id: "realtek-int".to_string(),
            name: "Speakers (Realtek(R) Audio)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            is_laptop_hint: true,
            state_bits: 1,
            ..Default::default()
        }];

        let (_ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(targets.len(), 3, "All 3 role/bus bindings on ONE physical Realtek device must resolve");
        let grouped = group_targets_by_device(&targets);
        assert_eq!(grouped.len(), 1, "Must open ONLY ONE physical WASAPI stream for Realtek");
        assert_eq!(grouped[0].1.len(), 3, "Single WASAPI stream must carry FL[L], FR[R], and Center[L+R]");
    }

    #[test]
    #[ignore]
    fn test_measure_real_realtek_vs_x1_sync() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let (devs, def_id) = list_all_devices();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        let bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned();
        println!("DEF_RENDER_ID={def_id}");
        println!("LAP={:?} is_default={:?}", lap.as_ref().map(|d| &d.name), lap.as_ref().map(|d| d.is_default));
        println!("BT={:?} is_default={:?}", bt.as_ref().map(|d| &d.name), bt.as_ref().map(|d| d.is_default));
        let (Some(lap), Some(bt)) = (lap, bt) else {
            println!("SKIP: need both laptop speaker and BT speaker active");
            return;
        };
        let en = create_enumerator().unwrap();
        let lap_c = open_low_latency_render_device(&en, &lap.id, "balanced", TARGET_SAMPLE_RATE, false).unwrap();
        let bt_c = open_low_latency_render_device(&en, &bt.id, "balanced", TARGET_SAMPLE_RATE, false).unwrap();
        let mut mic = match open_default_mic_capture(&en) {
            Some(m) => m,
            None => { println!("NO_MIC"); return; }
        };
        let chirp = build_sync_chirp();
        let lap_arr = probe_speaker_arrival(&lap_c, &mut mic, &chirp, 380);
        thread::sleep(Duration::from_millis(160));
        let bt_arr = probe_speaker_arrival(&bt_c, &mut mic, &chirp, 650);
        println!("MIC={}", mic.device_name);
        println!("LAP_ARR={:?}", lap_arr.as_ref().map(|a| (a.arrival_samples * 1000.0 / 48000.0, a.write_pad_ms)));
        println!("BT_ARR={:?}", bt_arr.as_ref().map(|a| (a.arrival_samples * 1000.0 / 48000.0, a.write_pad_ms)));
        if let (Some(la), Some(ba)) = (lap_arr, bt_arr) {
            let diff_ms = (ba.arrival_samples - la.arrival_samples) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
            let (tot, extra) = compute_bt_extra_air_ms(la.write_pad_ms, lap_c.reported_stream_latency_ms, ba.write_pad_ms, bt_c.reported_stream_latency_ms, diff_ms);
            println!("MEASURED_DIFF_MS={diff_ms:.1} TOTAL_BT_MS={tot:.1} EXTRA_AIR_MS={extra:.1}");
        }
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

        // Discrete 5.1 media mode (strict_test=false, is_discrete_mc=true, strict_isolation_v1=true)
        // must keep FC isolated from FL/FR even if Music preset left matrix.ext_*.fc = 0.25
        s.strict_isolation_v1 = true;
        s.matrix.ext_left.fc = 0.25;
        s.matrix.ext_right.fc = 0.25;
        rt.clear_dsp_states();
        let mut fc_mc_acc = [0.0_f64; 5];
        for i in 0..2400 {
            let ph = 2.0 * PI * 440.0 * (i as f64) / 48000.0;
            let st = compute_discrete_stem_outputs(
                &s,
                &mut rt,
                false,
                true,
                true,
                false,
                false,
                true,
                true,
                true,
                true,
                false,
                false,
                [0.0, 0.0, 0.5 * (ph.sin() as f32), 0.0, 0.0, 0.0, 0.0, 0.0],
            );
            if i >= 480 {
                fc_mc_acc[0] += (st.el * st.el) as f64;
                fc_mc_acc[1] += (st.er * st.er) as f64;
                fc_mc_acc[2] += (st.ll * st.ll) as f64;
                fc_mc_acc[3] += (st.rl * st.rl) as f64;
                fc_mc_acc[4] += (st.rr * st.rr) as f64;
            }
        }
        assert!(fc_mc_acc[2] > 0.0, "Discrete media FC missing on Center");
        assert!(fc_mc_acc[0] == 0.0 && fc_mc_acc[1] == 0.0 && fc_mc_acc[3] == 0.0 && fc_mc_acc[4] == 0.0, "Discrete media FC bled: {fc_mc_acc:?}");
    }

    #[test]
    fn test_live_loopback_zero_front_to_rear_leak_and_canonical_71_order() {
        // Pure Front Left, Front Right, Center, and in-phase stereo must produce strict 0.0 on Rear
        // both in strict mode (amb=0.0) and Live Stereo Surround mode (amb=0.55)
        for &amb in &[0.0_f32, 0.55_f32] {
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
                    let (rl, rr) = ext.step(s * l_mul, s * r_mul, if (l_mul - r_mul).abs() < 0.01 { 0.9 } else { 0.0 }, amb);
                    max_rear = max_rear.max(rl.abs()).max(rr.abs());
                }
                assert!(max_rear == 0.0, "{label} (amb={amb}) leaked into Rear BT: max={max_rear}");
            }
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
                    &s, &mut rt, false, true, true, false, false, true, true, true, true, true, false, mc,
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
            "ultra" | "low" => (10.0, 6.0),
            "smooth" | "safe" => (24.0, 12.0),
            _ => (15.0, 9.0),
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
        // 400 Hz completes exact 4.0 cycles per 480-frame (10ms) tick so there is zero boundary phase jump
        let mut tone = vec![0.0_f32; 480 * 2];
        for i in 0..480 {
            let v = 0.25 * ((2.0 * PI * 400.0 * (i as f64) / 48000.0).sin() as f32);
            tone[i * 2] = v;
            tone[i * 2 + 1] = v;
        }

        // Verify equilibrium prefill gives ~0.0 startup error & glitch-proof ~43.0ms balanced software setpoint
        let mut out0 = make_sim_bt_output(44100, "balanced");
        let fixed_q_ms = out0.target_queue_ms_internal();
        assert!((fixed_q_ms - 43.0).abs() < 0.25, "unexpected balanced center setpoint: {fixed_q_ms}");
        let sim_pad = out0.target_cushion_frames;
        let expected_q = (sim_pad as f64) + (out0.fill as f64);
        assert!((expected_q - out0.center_target_frames()).abs() <= 1.0);

        // Phase jitter (±220 frames @ 44.1 kHz) around equilibrium must NOT trigger PI limit-cycle warble
        for tick in 0..200 {
            out0.resample_push(&tone, 480);
            let drain = (out0.fill).min(441);
            out0.rd = (out0.rd + drain) & RING_MASK;
            out0.fill -= drain;
            let phase_jitter_pad = if tick % 40 < 20 { 882 } else { 441 };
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
                let q_mid = pad - (take as f64) * 0.5 + (out.fill as f64);
                out.update_pi_tracker(q_mid, over);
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
        let sim_pad = out.target_cushion_frames;
        assert!(out.recover_overrun(sim_pad));
        let q_after_drop = (sim_pad as usize + out.fill) as f64;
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
        assert_eq!(bt_queue_setpoint_ms("ultra"), 36.0);
        assert_eq!(bt_queue_setpoint_ms("balanced"), 48.0);
        assert_eq!(bt_queue_setpoint_ms("smooth"), 68.0);

        // True BT wireless codec+air delay = 148.0 ms; write_pad at probe = 11.0 ms (different from 23.0 ms runtime setpoint!)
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
    fn test_bt_software_delay_reduction_flush_and_master_volume_limit() {
        let mut out_bal = make_sim_bt_output(44100, "balanced");
        let ultra_out = make_sim_bt_output(44100, "ultra");
        assert!(out_bal.target_queue_ms_internal() <= 44.0, "Expected <=44.0ms balanced BT software queue");
        assert!(ultra_out.target_queue_ms_internal() <= 32.0, "Expected <=32.0ms ultra BT software queue");

        // Push stale frames (>50ms), then flush cleanly back to equilibrium target
        let stale = vec![0.1_f32; 480 * 2];
        for _ in 0..6 {
            out_bal.resample_push(&stale, 480);
        }
        assert!(out_bal.fill > 2000);
        out_bal.flush_to_equilibrium();
        let target_ring = (out_bal.center_target_frames().round() as u32)
            .saturating_sub(out_bal.target_cushion_frames) as usize;
        assert_eq!(out_bal.fill, target_ring, "Stale queued frames must drop immediately on flush");

        let mut s = AppSettings::default();
        s.master_volume = 0.0;
        assert_eq!(master_volume_linear(&s), 0.0);
        s.master_volume = 1.0;
        assert!((master_volume_linear(&s) - 1.0).abs() < 1e-6);
        s.master_volume = 0.5;
        let half = master_volume_linear(&s);
        assert!(half > 0.25 && half < 0.45);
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

        unsafe {
            let prefill = master.period_frames.min(master.buf_frames);
            if prefill > 0 {
                if let Ok(p) = master.render.GetBuffer(prefill) {
                    if !p.is_null() {
                        ptr::write_bytes(p, 0, (prefill as usize) * 8);
                        let _ = master.render.ReleaseBuffer(prefill, 0);
                    }
                }
            }
            let _ = master.client.Start();
        }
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
        let bt_ready_at_end = bt0.is_ready();
        let end_fill = bt0.fill;
        let end_live_q = bt0.measured_queue_ms;
        unsafe { let _ = master.client.Stop(); }
        bt0.close();
        let jitter = max_bt_q - min_bt_q;
        println!(
            "LIVE_BT_SYNC_VERIFY dev={} dev_sr={} bt_ready={bt_ready_at_end} bt_q={min_bt_q:.2}..{max_bt_q:.2}ms jitter={jitter:.2}ms max_abs_ppm={max_abs_ppm:.1} fill={end_fill} live_q={end_live_q:.1}",
            bts[0].name,
            bt0.dev_sr,
        );
        assert!(bt_ready_at_end, "Bluetooth stream must remain open across entire sync test");
        assert!(jitter < 0.05, "Wired alignment target_queue_ms must stay rock-steady, got jitter={jitter}");
        assert!(max_abs_ppm < 250.0, "Unexpected startup/steady ASRC drift excursion: {max_abs_ppm}");
    }

    #[test]
    fn test_bt_only_and_bt_plus_laptop_no_wired_resolution_and_loopback() {
        let mut s = AppSettings::default();
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "BT SPEAKER".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                role: SpeakerRole::FrontLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt-2".to_string(),
                device_name: "X1".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                role: SpeakerRole::FrontRight,
                output_bus: Default::default(),
            },
        ];

        // 0 wired headphones plugged in; internal Laptop Speaker + 2 BT speakers active
        let devs = vec![
            AudioDeviceInfo {
                id: "lap-int".to_string(),
                name: "Speakers (Realtek(R) Audio)".to_string(),
                flow: "render".to_string(),
                is_laptop_hint: true,
                is_default: true,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-1".to_string(),
                name: "Headphones (BT SPEAKER)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-2".to_string(),
                name: "Headphones (X1)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
        ];

        // 1. 0 wired + 2 BT + Laptop Speaker enabled: exact roles & valid loopback capture
        let (ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert!(!ep.cap_id.is_empty(), "Loopback capture source must resolve without wired device");
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].device_name, "Headphones (BT SPEAKER)");
        assert_eq!(targets[0].role, SpeakerRole::FrontLeft);
        assert_eq!(targets[1].device_name, "Headphones (X1)");
        assert_eq!(targets[1].role, SpeakerRole::FrontRight);
        assert_eq!(targets[2].device_name, "Speakers (Realtek(R) Audio)");
        assert_eq!(targets[2].role, SpeakerRole::Center);

        // 2. Bluetooth-only mode (Laptop Speaker toggled off): Laptop Speaker excluded cleanly, loopback still valid
        s.enable_laptop_speaker = false;
        let (ep_bt_only, targets_bt_only) = resolve_targets_from_settings(&s, &devs, "");
        assert!(!ep_bt_only.cap_id.is_empty(), "BT-only mode must still select a valid loopback capture");
        assert!(ep_bt_only.lap_id.is_empty(), "Laptop Speaker disabled must not force Center target");
        assert_eq!(targets_bt_only.len(), 2);
        assert_eq!(targets_bt_only[0].role, SpeakerRole::FrontLeft);
        assert_eq!(targets_bt_only[1].role, SpeakerRole::FrontRight);

        // 3. Re-enable Laptop Speaker with Front L/R role while BT speakers are Rear Left / Rear Right
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::FrontLR;
        s.configured_speakers[0].role = SpeakerRole::RearLeft;
        s.configured_speakers[1].role = SpeakerRole::RearRight;
        let (_ep_lap_front, targets_lap_front) = resolve_targets_from_settings(&s, &devs, "");
        let lap_target = targets_lap_front
            .iter()
            .find(|t| t.device_id == "lap-int")
            .expect("laptop speaker target");
        assert_eq!(lap_target.role, SpeakerRole::FrontLR);

        // 4. Explicit BT Center pick (with stale enable_laptop_speaker=true + center_device_id=BT)
        // must NEVER pull in unselected Realtek default/laptop speaker!
        let mut s_bt_center = AppSettings::default();
        s_bt_center.layout_profile = LayoutProfile::Stereo20;
        s_bt_center.enable_laptop_speaker = true;
        s_bt_center.laptop_speaker_role = SpeakerRole::Center;
        s_bt_center.center_device_id = "bt-c".to_string();
        s_bt_center.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "Headphones (2- X1)".to_string(),
                is_bluetooth: true,
                bt_mac: "111111111111".to_string(),
                role: SpeakerRole::FrontLeft,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: "bt-2".to_string(),
                device_name: "Headphones (X1)".to_string(),
                is_bluetooth: true,
                bt_mac: "222222222222".to_string(),
                role: SpeakerRole::FrontRight,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: "bt-c".to_string(),
                device_name: "Headphones (BT SPEAKER)".to_string(),
                is_bluetooth: true,
                bt_mac: "333333333333".to_string(),
                role: SpeakerRole::Center,
                output_bus: OutputBus::Both,
            },
        ];
        let mut devs_bt3 = devs.clone();
        devs_bt3.push(AudioDeviceInfo {
            id: "bt-c".to_string(),
            name: "Headphones (BT SPEAKER)".to_string(),
            flow: "render".to_string(),
            is_bluetooth: true,
            bt_profile: "A2DP Stereo".to_string(),
            bt_mac: "333333333333".to_string(),
            state_bits: 1,
            ..Default::default()
        });
        let (ep_bt3, targets_bt3) = resolve_targets_from_settings(&s_bt_center, &devs_bt3, "");
        assert_eq!(targets_bt3.len(), 3);
        assert!(
            !targets_bt3.iter().any(|t| t.device_id == "lap-int"),
            "Must never inject unselected Realtek speaker when BT speaker occupies Center"
        );
        assert_eq!(ep_bt3.lap_id, "bt-c");
    }

    #[test]
    #[ignore]
    fn test_live_bt_no_wired_speakers_and_laptop_center_flows() {
        let _com = ComGuard::enter();
        let (devs, _) = list_all_devices();
        let bts: Vec<AudioDeviceInfo> = devs
            .iter()
            .filter(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d))
            .cloned()
            .collect();
        assert!(!bts.is_empty(), "Expected active Bluetooth speakers");
        let lap = devs
            .iter()
            .find(|d| d.flow == "render" && d.is_laptop_hint && !d.is_bluetooth && is_clean_render_speaker(d))
            .cloned();

        let mut s = AppSettings::default();
        s.enable_laptop_speaker = lap.is_some();
        s.laptop_speaker_role = SpeakerRole::Center;
        s.configured_speakers = bts
            .iter()
            .enumerate()
            .take(2)
            .map(|(i, b)| ConfiguredSpeakerPick {
                device_id: b.id.clone(),
                device_name: b.name.clone(),
                is_bluetooth: true,
                bt_mac: b.bt_mac.clone(),
                role: if i == 0 { SpeakerRole::FrontLeft } else { SpeakerRole::FrontRight },
                output_bus: OutputBus::Both,
            })
            .collect();

        let (ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert!(!ep.cap_id.is_empty());
        assert!(!targets.is_empty());
        let en = create_enumerator().unwrap();
        let bt0 = SyncedEndpointOutput::new();
        let mut bt0 = bt0;
        bt0.open_res(&en, &bts[0].id, &s.latency_mode, TARGET_SAMPLE_RATE).unwrap();
        assert!(bt0.is_ready());
        bt0.close();
        if let Some(ref ldev) = lap {
            let lap_open = open_low_latency_render_device_res(&en, &ldev.id, &s.latency_mode, TARGET_SAMPLE_RATE, true);
            assert!(lap_open.is_ok(), "Laptop speaker open failed: {:?}", lap_open.err());
        }
        println!(
            "LIVE_NO_WIRED_VERIFY cap={} targets={} lap={:?}",
            ep.cap_name,
            targets.iter().map(|t| format!("{}:{}", t.role.short_label(), t.device_name)).collect::<Vec<_>>().join(", "),
            lap.as_ref().map(|d| d.name.as_str())
        );
    }

    #[test]
    fn test_true_multi_bt_simultaneous_selection_resolution_and_diff_sync() {
        let mut s = AppSettings::default();
        assert!(s.allow_multi_bt, "Default settings must enable multi-BT playback without cap");
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "wired-lr".to_string(),
                device_name: "USB DAC Headphones".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLR,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "ep-bt1-hfp".to_string(), // Saved HFP ID should auto-upgrade to active A2DP Stereo
                device_name: "BT SPEAKER".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                role: SpeakerRole::RearLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "X1".to_string(),
                is_bluetooth: true,
                bt_mac: "3BC88E486C5D".to_string(),
                role: SpeakerRole::RearRight,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: String::new(),
                device_name: "BoomSub".to_string(),
                is_bluetooth: true,
                bt_mac: "AABBCCDDEEFF".to_string(),
                role: SpeakerRole::Subwoofer,
                output_bus: Default::default(),
            },
        ];

        let devs = vec![
            AudioDeviceInfo {
                id: "wired-lr".to_string(),
                name: "USB DAC Headphones".to_string(),
                flow: "render".to_string(),
                is_external_hint: true,
                min_period_ms: 3.0,
                default_period_ms: 10.0,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "lap-ctr".to_string(),
                name: "Speakers (Realtek(R) Audio)".to_string(),
                flow: "render".to_string(),
                is_laptop_hint: true,
                min_period_ms: 3.0,
                default_period_ms: 10.0,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "ep-bt1-hfp".to_string(),
                name: "Headset (BT SPEAKER Hands-Free)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                bt_profile: "HFP Hands-Free".to_string(),
                container_id: "{11111111-1111-1111-1111-111111111111}".to_string(),
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "ep-bt1-a2dp".to_string(),
                name: "Headphones (BT SPEAKER)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "B83BB0979A4A".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                container_id: "{11111111-1111-1111-1111-111111111111}".to_string(),
                default_period_ms: 10.0,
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
                default_period_ms: 10.0,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "ep-sub-bt".to_string(),
                name: "Headphones (BoomSub Stereo)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "AABBCCDDEEFF".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                default_period_ms: 10.0,
                state_bits: 1,
                ..Default::default()
            },
        ];

        // 1. Wired + Laptop Center + 3 simultaneous BT speakers resolve cleanly preferring A2DP
        let (ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(targets.len(), 5);
        assert_eq!(ep.ext_id, "wired-lr");
        assert_eq!(ep.lap_id, "lap-ctr");
        assert_eq!(ep.rear_id, "ep-bt1-a2dp", "Must upgrade saved HFP ID to A2DP Stereo by ContainerId/MAC");
        assert_eq!(ep.rear_right_id, "ep-x1-a2dp");
        assert_eq!(ep.woofer_id, "ep-sub-bt");

        // 2. Different real calibrated latencies across 2 BT devices -> faster BT + wired align strictly to slowest BT
        s.calibrated_device_offsets_ms.insert("ep-bt1-a2dp".to_string(), 145.0);
        s.calibrated_device_offsets_ms.insert("ep-x1-a2dp".to_string(), 185.0);
        s.calibrated_device_offsets_ms.insert("wired-lr".to_string(), 2.0);
        let plan = compute_channel_alignment(
            &s,
            &EndpointTimingInput { active: true, device_id: "wired-lr".into(), is_bluetooth: false, reported_stream_ms: 3.0, queue_ms: 4.0 },
            &EndpointTimingInput { active: true, device_id: "lap-ctr".into(), is_bluetooth: false, reported_stream_ms: 3.0, queue_ms: 4.0 },
            &EndpointTimingInput { active: true, device_id: "ep-bt1-a2dp".into(), is_bluetooth: true, reported_stream_ms: 0.0, queue_ms: 21.5 },
            &EndpointTimingInput { active: true, device_id: "ep-x1-a2dp".into(), is_bluetooth: true, reported_stream_ms: 0.0, queue_ms: 21.5 },
            &EndpointTimingInput::default(),
        );
        assert!(!plan.bt_bypass_active);
        assert_eq!(plan.applied_rear_right_ms, 0.0, "Slowest active BT runs with 0ms extra cushion");
        assert!((plan.applied_rear_ms - 40.0).abs() < 0.2, "Faster BT delays strictly by delta to slower BT: {}", plan.applied_rear_ms);
        assert!((plan.applied_front_ms - 197.5).abs() < 0.2, "Wired delays only to slowest BT: {}", plan.applied_front_ms);

        // 3. Duplicate role per-device volume difference
        s.device_gains_db.insert("ep-bt1-a2dp".to_string(), -4.0);
        let dup_mul = per_slot_gain_diff_mul(&s, SpeakerRole::RearLeft, "ep-bt1-a2dp", false, true);
        let single_mul = per_slot_gain_diff_mul(&s, SpeakerRole::RearLeft, "ep-bt1-a2dp", false, false);
        assert!((single_mul - 1.0).abs() < 1e-6);
        assert!(dup_mul < 0.7 && dup_mul > 0.5, "Duplicate role differential gain should scale -4dB cleanly: {dup_mul}");
    }

    #[test]
    fn test_bt_adapter_blocked_warning_format_and_unopened_slot_tracking() {
        let msg = format_adapter_limit_warning("Headphones (X1)", "0x8889000A AUDCLNT_E_DEVICE_IN_USE");
        assert!(msg.contains("Your Bluetooth adapter only allows 1 active audio stream right now"));
        assert!(msg.contains("Headphones (X1)"));
        assert!(msg.contains("second USB Bluetooth adapter"));
        assert!(msg.contains("Dual Audio / LE Audio"));

        let slot = ManagedSlot::new_unopened(ResolvedSpeakerTarget {
            device_id: "bt-x1".to_string(),
            device_name: "Headphones (X1)".to_string(),
            role: SpeakerRole::RearRight,
            output_bus: OutputBus::Both,
            is_bluetooth: true,
        });
        assert!(!slot.is_ready());
        assert!(!slot.active);
    }

    #[test]
    fn test_live_stereo_surround_rear_lr_separation_and_mono_safety() {
        let amb = 0.55_f32;
        // Pure Front Left / Front Right (zero surround phase content) must NOT leak to Rear
        for &(l_mul, r_mul, label) in &[(1.0_f32, 0.0_f32, "Front Left"), (0.0_f32, 1.0_f32, "Front Right")] {
            let mut ext = LiveRearExtractor::default();
            let mut leak = 0.0_f32;
            for i in 0..4800 {
                let s = 0.6 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
                let (rl, rr) = ext.step(s * l_mul, s * r_mul, 0.0, amb);
                leak = leak.max(rl.abs()).max(rr.abs());
            }
            assert_eq!(leak, 0.0, "{label} must keep Rear silent: leak={leak}");
        }

        // Pro Logic II Left Surround (-0.87*s, +0.49*s) steers cleanly to Rear Left
        let mut ext_l = LiveRearExtractor::default();
        let (mut peak_rl_on_l, mut peak_rr_on_l) = (0.0_f32, 0.0_f32);
        for i in 0..4800 {
            let s = 0.6 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            let (rl, rr) = ext_l.step(-0.87 * s, 0.49 * s, 0.0, amb);
            if i > 2000 {
                peak_rl_on_l = peak_rl_on_l.max(rl.abs());
                peak_rr_on_l = peak_rr_on_l.max(rr.abs());
            }
        }
        assert!(peak_rl_on_l > 0.25, "Rear Left surround cue failed to reach Rear Left: {peak_rl_on_l}");
        assert!(peak_rl_on_l > peak_rr_on_l * 2.0, "Rear Left surround must lead Rear Right: rl={peak_rl_on_l}, rr={peak_rr_on_l}");

        // Pro Logic II Right Surround (+0.49*s, -0.87*s) and weak-L Right Surround (+0.30*s, -0.90*s)
        // must steer cleanly to Rear Right and stay strong under single-Rear-Right mono blend
        for &(lm, rm, tag) in &[(0.49_f32, -0.87_f32, "PL2 Right"), (0.30_f32, -0.90_f32, "Asym Rear Right")] {
            let mut ext_r = LiveRearExtractor::default();
            let (mut peak_rl_on_r, mut peak_rr_on_r, mut mono_r) = (0.0_f32, 0.0_f32, 0.0_f32);
            for i in 0..4800 {
                let s = 0.6 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
                let (rl, rr) = ext_r.step(lm * s, rm * s, 0.0, amb);
                let m = ext_r.mono_from_pair(lm * s, rm * s, amb, rl, rr);
                if i > 2000 {
                    peak_rl_on_r = peak_rl_on_r.max(rl.abs());
                    peak_rr_on_r = peak_rr_on_r.max(rr.abs());
                    mono_r = mono_r.max(m.abs());
                }
            }
            assert!(peak_rr_on_r > 0.25, "{tag} dropped out on Rear Right: {peak_rr_on_r}");
            assert!(peak_rr_on_r > peak_rl_on_r * 2.0, "{tag} must lead Rear Left: rl={peak_rl_on_r}, rr={peak_rr_on_r}");
            assert!(mono_r > 0.22, "{tag} cancelled in single-Rear-Right mono blend: {mono_r}");
        }

        // Centered dialogue (L == R, c_act high) stays ducked from Rear so Center remains crisp
        let mut ext_c = LiveRearExtractor::default();
        let mut center_leak = 0.0_f32;
        for i in 0..4800 {
            let s = 0.6 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            let (rl, rr) = ext_c.step(s, s, 0.9, amb);
            if i > 2000 {
                center_leak = center_leak.max(rl.abs()).max(rr.abs());
            }
        }
        assert!(center_leak < 0.05, "Centered speech bled into Rear: {center_leak}");

        // Gentle decorrelated stereo ambience (in-phase main body + uncorrelated surround ambience, anti < 0.04)
        // must wake Rear speakers cleanly instead of going silent.
        let mut ext_wide = LiveRearExtractor::default();
        let mut wide_rl = 0.0_f32;
        let mut wide_rr = 0.0_f32;
        for i in 0..7200 {
            let t = (i as f64) / 48000.0;
            let body = (2.0 * PI * 320.0 * t).sin() as f32;
            let amb_r = (2.0 * PI * 517.0 * t).sin() as f32;
            let l_sig = 0.40 * body;
            let r_sig = 0.25 * body + 0.32 * amb_r;
            let (rl, rr) = ext_wide.step(l_sig, r_sig, 0.10, amb);
            if i > 2400 {
                wide_rl = wide_rl.max(rl.abs());
                wide_rr = wide_rr.max(rr.abs());
            }
        }
        assert!(wide_rl > 0.08 && wide_rr > 0.08, "Decorrelated surround SFX stayed too quiet: rl={wide_rl} rr={wide_rr}");

        // Anti-phase surround cue must assert strong front_cancel (>0.85), while loud stereo pop music
        // must stay clean without clipping/ring-modulation buzz and FL/FR front cues keep front_cancel=0.
        let mut ext_surr_cancel = LiveRearExtractor::default();
        for i in 0..4000 {
            let s = 0.6 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            let _ = ext_surr_cancel.step(-0.87 * s, 0.49 * s, 0.0, amb);
        }
        assert!(
            ext_surr_cancel.surround_front_cancel() > 0.85,
            "Anti-phase surround cue must cancel Front L/R cleanly: {}",
            ext_surr_cancel.surround_front_cancel()
        );

        let mut ext_music = LiveRearExtractor::default();
        let mut music_rear_peak = 0.0_f32;
        for i in 0..9600 {
            let t = (i as f64) / 48000.0;
            let bass = 0.35 * ((2.0 * PI * 80.0 * t).sin() as f32);
            let guitar_l = 0.25 * ((2.0 * PI * 330.0 * t).sin() as f32);
            let guitar_r = 0.25 * ((2.0 * PI * 335.0 * t + 0.7).sin() as f32);
            let (rl, rr) = ext_music.step(bass + guitar_l, bass + guitar_r, 0.55, amb);
            if i > 2400 {
                music_rear_peak = music_rear_peak.max(rl.abs()).max(rr.abs());
            }
        }
        assert!(
            music_rear_peak < 0.70,
            "Music rear ambience must never clip into limiter distortion: peak={music_rear_peak}"
        );
        assert!(
            ext_music.surround_front_cancel() < 0.05,
            "Normal stereo music must never cancel Front L/R: {}",
            ext_music.surround_front_cancel()
        );

        // Peer calibrated BT fallback prevents uncalibrated BT speakers from getting +300..400 ms double delay
        let mut cal_map = BTreeMap::new();
        cal_map.insert("bt-calibrated".to_string(), 275.0);
        let (peer_fb, exact_cal) = estimated_extra_hw_ms(&bt_ep("bt-new-uncal", 48.0, 15.0), &cal_map);
        assert!(!exact_cal);
        assert!((peer_fb - 275.0).abs() < 0.01, "Expected peer BT fallback 275ms, got {peer_fb}");

        // Anti-phase surround cancelled check above:
        // Single-rear mono blend on anti-phase surround (L = -R) must NOT cancel out to 0
        let mut ext_anti = LiveRearExtractor::default();
        let mut mono_peak = 0.0_f32;
        for i in 0..4800 {
            let s = 0.5 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            let (rl, rr) = ext_anti.step(s, -s, 0.0, amb);
            let m = ext_anti.mono_from_pair(s, -s, amb, rl, rr);
            if i > 2000 {
                mono_peak = mono_peak.max(m.abs());
            }
        }
        assert!(mono_peak > 0.28, "Anti-phase surround cancelled in single-rear mono blend: {mono_peak}");
    }

    #[test]
    fn test_master_resampler_44100_continuity_and_hfp_skipped_in_resolve() {
        // Verify MasterResampler converts 48kHz -> 44.1kHz smoothly across tiny chunk sizes without glitches
        let mut mr = MasterResampler::new(44100);
        assert!(mr.needs_resample());
        let mut out_all = Vec::new();
        let mut phase = 0usize;
        for &chunk in &[1usize, 3, 7, 19, 128, 256, 31, 5] {
            let mut src = Vec::with_capacity(chunk * 2);
            for _ in 0..chunk {
                let v = 0.5 * ((2.0 * PI * 1000.0 * (phase as f64) / 48000.0).sin() as f32);
                src.push(v);
                src.push(-v);
                phase += 1;
            }
            mr.push_48k(&src, chunk);
            let avail = mr.queued_dev_frames();
            out_all.extend_from_slice(mr.take_dev_slice(avail));
            mr.consume_dev(avail);
        }
        let out_frames = out_all.len() / 2;
        let expected = ((phase as f64) * 44100.0 / 48000.0).round() as isize;
        assert!((out_frames as isize - expected).abs() <= 4, "Unexpected resampled frame count: {out_frames} vs {expected}");
        for &s in &out_all {
            assert!(s.is_finite() && s.abs() <= 0.65, "Resampler spike/NaN: {s}");
        }

        // Verify BT endpoint resolution strictly skips Hands-Free (HFP) when only HFP is active
        let hfp_only = AudioDeviceInfo {
            id: "{0.0.0.0}.{hfp-only}".to_string(),
            name: "Headset (BT SPEAKER Hands-Free)".to_string(),
            flow: "render".to_string(),
            is_bluetooth: true,
            state_bits: 1,
            bt_mac: "B83BB0979A4A".to_string(),
            bt_profile: "HFP Hands-Free".to_string(),
            ..Default::default()
        };
        let pick = ConfiguredSpeakerPick {
            device_id: "{0.0.0.0}.{hfp-only}".to_string(),
            device_name: "BT SPEAKER".to_string(),
            is_bluetooth: true,
            bt_mac: "B83BB0979A4A".to_string(),
            role: SpeakerRole::RearLeft,
            output_bus: Default::default(),
        };
        assert!(resolve_pick_endpoint(&[hfp_only], &pick, None).is_none(), "Must reject telephony HFP endpoint for A2DP speaker");
    }

    #[test]
    #[ignore = "Requires live Windows audio endpoints + Bluetooth A2DP speakers"]
    fn test_live_end_to_end_realtime_youtube_media_and_sync() {
        let _com = ComGuard::enter();
        let (devs, def_id) = list_all_devices();
        let bt1 = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("BT SPEAKER")).cloned();
        let bt2 = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("X1")).cloned();
        let bts_any: Vec<AudioDeviceInfo> = devs.iter().filter(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned().collect();
        let wired = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_external_hint && d.is_active()).cloned();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        println!("LIVE_E2E_DEVS wired={:?} lap={:?} bt1={:?} bt2={:?} total_bt={}", wired.as_ref().map(|d| &d.name), lap.as_ref().map(|d| &d.name), bt1.as_ref().map(|d| &d.name), bt2.as_ref().map(|d| &d.name), bts_any.len());
        let (Some(w), Some(l)) = (wired, lap) else {
            return;
        };
        let b1 = bt1.or_else(|| bts_any.first().cloned());
        let b2 = bt2.filter(|x| b1.as_ref().map_or(true, |a| !a.id.eq_ignore_ascii_case(&x.id)));
        let Some(b1) = b1 else {
            return;
        };
        let dual_bt = b2.is_some();
        assert!(!def_id.is_empty());

        let mut s = AppSettings::default();
        s.device_configured = true;
        s.allow_multi_bt = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.enable_rear = true;
        s.live_stereo_surround = true;
        s.external_device_id = w.id.clone();
        s.center_device_id = l.id.clone();
        s.rear_device_id = b1.id.clone();
        s.rear_right_device_id = b2.as_ref().map(|x| x.id.clone()).unwrap_or_default();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick { device_id: w.id.clone(), device_name: w.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontLR, output_bus: Default::default() },
            ConfiguredSpeakerPick { device_id: b1.id.clone(), device_name: b1.name.clone(), is_bluetooth: true, bt_mac: b1.bt_mac.clone(), role: SpeakerRole::RearLeft, output_bus: Default::default() },
        ];
        if let Some(ref b2_dev) = b2 {
            s.configured_speakers.push(ConfiguredSpeakerPick { device_id: b2_dev.id.clone(), device_name: b2_dev.name.clone(), is_bluetooth: true, bt_mac: b2_dev.bt_mac.clone(), role: SpeakerRole::RearRight, output_bus: Default::default() });
        }

        let router = AudioRouter::new(s.clone());
        router.start();
        for _ in 0..30 {
            if router.get_telemetry().running { break; }
            thread::sleep(Duration::from_millis(80));
        }

        // Helper: render stereo signal into Windows Default device (exactly like YouTube / Chrome!)
        let en = create_enumerator().unwrap();
        let def_render = open_low_latency_render_device(&en, &def_id, "balanced", TARGET_SAMPLE_RATE, true).expect("default render");
        let b1_dev = get_device_by_id(&en, &b1.id).unwrap();
        let b1_meter = meter_service(&b1_dev);
        let b2_meter = b2.as_ref().and_then(|d| get_device_by_id(&en, &d.id)).and_then(|dev| meter_service(&dev));
        unsafe { let _ = def_render.client.Start(); }

        let pump_stereo = |duration_ms: u64, l_gain: f32, r_gain: f32| -> (EngineTelemetry, f32, f32) {
            let mut ph = 0usize;
            let start = Instant::now();
            let (mut pk1, mut pk2) = (0.0_f32, 0.0_f32);
            while start.elapsed() < Duration::from_millis(duration_ms) {
                unsafe {
                    if let Ok(pad) = def_render.client.GetCurrentPadding() {
                        let free = def_render.buf_frames.saturating_sub(pad).min(480);
                        if free > 0 {
                            if let Ok(ptr) = def_render.render.GetBuffer(free) {
                                if !ptr.is_null() {
                                    let slice = std::slice::from_raw_parts_mut(ptr as *mut f32, (free as usize) * 2);
                                    for i in 0..free as usize {
                                        let sig = 0.14 * ((2.0 * PI * 320.0 * (ph as f64) / 48000.0).sin() as f32);
                                        slice[i * 2] = sig * l_gain;
                                        slice[i * 2 + 1] = sig * r_gain;
                                        ph += 1;
                                    }
                                    let _ = def_render.render.ReleaseBuffer(free, 0);
                                }
                            }
                        }
                    }
                    if let Some(ref m) = b1_meter { pk1 = pk1.max(m.GetPeakValue().unwrap_or(0.0)); }
                    if let Some(ref m) = b2_meter { pk2 = pk2.max(m.GetPeakValue().unwrap_or(0.0)); }
                }
                thread::sleep(Duration::from_millis(6));
            }
            (router.get_telemetry(), pk1, pk2)
        };

        // Phase 1: Front Left (1.0, 0.0) -> ONLY Front Left plays; Rear must stay silent
        let (tl, fl_pk1, fl_pk2) = pump_stereo(700, 1.0, 0.0);
        println!("LIVE_YT_FL dual={dual_bt} ext=({:.4},{:.4}) rear_l={:.4} rear_r={:.4} bt1_hw_pk={fl_pk1:.4} bt2_hw_pk={fl_pk2:.4} drift={:+.1}ppm", tl.ext_left, tl.ext_right, tl.rear_left, tl.rear_right, tl.drift_ppm);
        assert!(tl.ext_left > 0.04 && tl.rear_left < 0.005 && tl.rear_right < 0.005, "Front Left must stay isolated from Rear: rl={} rr={}", tl.rear_left, tl.rear_right);

        // Phase 2: Front Right (0.0, 1.0) -> ONLY Front Right plays; Rear Right must stay silent
        let (tr, fr_pk1, fr_pk2) = pump_stereo(700, 0.0, 1.0);
        println!("LIVE_YT_FR dual={dual_bt} ext=({:.4},{:.4}) rear_l={:.4} rear_r={:.4} bt1_hw_pk={fr_pk1:.4} bt2_hw_pk={fr_pk2:.4} drift={:+.1}ppm", tr.ext_left, tr.ext_right, tr.rear_left, tr.rear_right, tr.drift_ppm);
        assert!(tr.ext_right > 0.04 && tr.rear_left < 0.005 && tr.rear_right < 0.005, "Front Right must NOT trigger Rear Right: rl={} rr={}", tr.rear_left, tr.rear_right);

        // Phase 3: Surround Right (+0.49, -0.87) -> Rear Right plays clearly (even with single Rear speaker!)
        let (tsr, sr_pk1, sr_pk2) = pump_stereo(850, 0.49, -0.87);
        println!("LIVE_YT_SR dual={dual_bt} ext=({:.4},{:.4}) rear_l={:.4} rear_r={:.4} bt1_hw_pk={sr_pk1:.4} bt2_hw_pk={sr_pk2:.4}", tsr.ext_left, tsr.ext_right, tsr.rear_left, tsr.rear_right);
        if dual_bt {
            assert!(tsr.rear_right > 0.025, "Surround Right cue must drive Rear Right cleanly: rr={}", tsr.rear_right);
            assert!(sr_pk2 > 0.02, "Physical secondary X1 BT WASAPI meter must show live audio on SR: {sr_pk2}");
        } else {
            assert!(tsr.rear_left > 0.025 && sr_pk1 > 0.02, "Surround Right cue must drive active BT Rear speaker cleanly: rl={} pk={sr_pk1}", tsr.rear_left);
        }

        // Phase 4: Centered Dialogue (L == R -> Center plays cleanly, Rear ducks away)
        let (tc, _, _) = pump_stereo(850, 1.0, 1.0);
        println!("LIVE_YT_CENTER lap_l={:.4} rear_l={:.4} rear_r={:.4}", tc.lap_left, tc.rear_left, tc.rear_right);
        assert!(tc.lap_left > 0.04, "Center speaker must play centered voice clearly: {}", tc.lap_left);
        assert!(tc.rear_left < 0.03 && tc.rear_right < 0.03, "Centered speech should duck cleanly from Rear: rl={} rr={}", tc.rear_left, tc.rear_right);

        unsafe { let _ = def_render.client.Stop(); }

        // Phase 5: Immediate BT bypass check when Rear is toggled off
        s.enable_rear = false;
        router.update_settings(s.clone());
        thread::sleep(Duration::from_millis(250));
        let tb = router.get_telemetry();
        println!("LIVE_BT_BYPASS any_bt={} bypass={} align_ms={:.1}", tb.any_bt_active, tb.bt_bypass_active, tb.applied_delay_center_ms);
        assert!(!tb.any_bt_active && tb.bt_bypass_active && tb.applied_delay_center_ms == 0.0);

        s.enable_rear = true;
        router.update_settings(s.clone());

        // Phase 6 & 7: Discrete 5.1 WAV in Media mode verifying play, seek, FR -> ONLY FrontRight and SR -> RearRight
        s.rear_device_id.clear();
        s.rear_right_device_id = b1.id.clone();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick { device_id: w.id.clone(), device_name: w.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontLR, output_bus: Default::default() },
            ConfiguredSpeakerPick { device_id: b1.id.clone(), device_name: b1.name.clone(), is_bluetooth: true, bt_mac: b1.bt_mac.clone(), role: SpeakerRole::RearRight, output_bus: Default::default() },
        ];
        router.update_settings(s.clone());

        let dir = std::env::temp_dir();
        let wav51 = dir.join("centerstage_live_e2e_51.wav");
        let n = 48000 * 3;
        // Cue A: FR only (ch 1)
        let mut pcm_fr = vec![0.0_f32; n * 6];
        for i in 0..n {
            pcm_fr[i * 6 + 1] = 0.22 * ((2.0 * PI * 659.25 * (i as f64) / 48000.0).sin() as f32);
        }
        write_test_multichannel_wav(&wav51, 6, 0x60F, &pcm_fr);
        let lfr = router.load_media(&wav51.to_string_lossy());
        assert!(lfr.loaded, "load 5.1 wav FR failed: {}", lfr.error);
        router.control_media("volume", 0.35);
        router.control_media("play", 0.0);
        thread::sleep(Duration::from_millis(650));
        let tfr = router.get_telemetry();
        println!("LIVE_51_FR ext_l={:.4} ext_r={:.4} lap_l={:.4} rear_l={:.4} rear_r={:.4} pos={:.2}s", tfr.ext_left, tfr.ext_right, tfr.lap_left, tfr.rear_left, tfr.rear_right, tfr.media.position_sec);
        assert!(tfr.media.playing && tfr.media.position_sec > 0.1);
        assert!(tfr.ext_right > 0.02, "Discrete 5.1 FR must play on FrontRight: {}", tfr.ext_right);
        assert!(tfr.rear_right < 0.001 && tfr.rear_left < 0.001, "Discrete 5.1 FR must NOT play RearRight: rl={} rr={}", tfr.rear_left, tfr.rear_right);
        router.control_media("seek", 1.5);
        thread::sleep(Duration::from_millis(350));
        let tseek = router.get_telemetry();
        println!("LIVE_51_SEEK pos={:.2}s err={}", tseek.media.position_sec, tseek.error);
        assert!(tseek.error.is_empty() && tseek.media.position_sec >= 1.2);
        router.control_media("pause", 0.0);

        // Cue B: SR only (ch 5)
        let mut pcm_sr = vec![0.0_f32; n * 6];
        for i in 0..n {
            pcm_sr[i * 6 + 5] = 0.22 * ((2.0 * PI * 493.88 * (i as f64) / 48000.0).sin() as f32);
        }
        write_test_multichannel_wav(&wav51, 6, 0x60F, &pcm_sr);
        let lsr = router.load_media(&wav51.to_string_lossy());
        assert!(lsr.loaded, "load 5.1 wav SR failed: {}", lsr.error);
        router.control_media("volume", 0.35);
        router.control_media("play", 0.0);
        thread::sleep(Duration::from_millis(650));
        let tsr51 = router.get_telemetry();
        println!("LIVE_51_SR ext_l={:.4} ext_r={:.4} lap_l={:.4} rear_l={:.4} rear_r={:.4}", tsr51.ext_left, tsr51.ext_right, tsr51.lap_left, tsr51.rear_left, tsr51.rear_right);
        assert!(tsr51.rear_right > 0.02, "Discrete 5.1 SR must play clearly on RearRight: {}", tsr51.rear_right);
        assert!(tsr51.ext_left < 0.001 && tsr51.ext_right < 0.001 && tsr51.lap_left < 0.001, "Discrete 5.1 SR must not bleed to Front/Center: ext=({}, {}) lap={}", tsr51.ext_left, tsr51.ext_right, tsr51.lap_left);
        router.control_media("pause", 0.0);
        let _ = std::fs::remove_file(&wav51);

        // Phase 8: Test-pad checks under RearRight assignment ("fr", "sr", "fl", "sl")
        router.set_tester(true, "fr", 0.0, 0.35);
        thread::sleep(Duration::from_millis(450));
        let tp_fr = router.get_telemetry();
        println!("LIVE_PAD_RR_FR ext_l={:.4} ext_r={:.4} rear_l={:.4} rear_r={:.4}", tp_fr.ext_left, tp_fr.ext_right, tp_fr.rear_left, tp_fr.rear_right);
        assert!(tp_fr.ext_right > 0.02 && tp_fr.lap_left < 0.001 && tp_fr.rear_right < 0.001 && tp_fr.rear_left < 0.001, "Test pad FR must keep Rear & Center silent: {:?}", (tp_fr.ext_left, tp_fr.ext_right, tp_fr.lap_left, tp_fr.rear_left, tp_fr.rear_right));

        router.set_tester(true, "sr", 0.0, 0.35);
        thread::sleep(Duration::from_millis(450));
        let tp_sr = router.get_telemetry();
        println!("LIVE_PAD_RR_SR ext_l={:.4} ext_r={:.4} lap_l={:.4} rear_r={:.4}", tp_sr.ext_left, tp_sr.ext_right, tp_sr.lap_left, tp_sr.rear_right);
        assert!(tp_sr.rear_right > 0.02 && tp_sr.ext_left < 0.001 && tp_sr.ext_right < 0.001 && tp_sr.lap_left < 0.001, "Test pad SR must isolate RearRight only: {:?}", (tp_sr.ext_left, tp_sr.ext_right, tp_sr.lap_left, tp_sr.rear_right));

        router.set_tester(true, "fl", 0.0, 0.35);
        thread::sleep(Duration::from_millis(450));
        let tp_fl = router.get_telemetry();
        println!("LIVE_PAD_RR_FL ext_l={:.4} ext_r={:.4} rear_l={:.4} rear_r={:.4}", tp_fl.ext_left, tp_fl.ext_right, tp_fl.rear_left, tp_fl.rear_right);
        assert!(tp_fl.ext_left > 0.02 && tp_fl.lap_left < 0.001 && tp_fl.rear_left < 0.001 && tp_fl.rear_right < 0.001, "Test pad FL must keep Rear & Center silent: {:?}", (tp_fl.ext_left, tp_fl.ext_right, tp_fl.lap_left, tp_fl.rear_left, tp_fl.rear_right));

        router.set_tester(true, "sl", 0.0, 0.35);
        thread::sleep(Duration::from_millis(450));
        let tp_sl = router.get_telemetry();
        println!("LIVE_PAD_RR_SL ext_l={:.4} ext_r={:.4} lap_l={:.4} rear_r={:.4}", tp_sl.ext_left, tp_sl.ext_right, tp_sl.lap_left, tp_sl.rear_right);
        assert!(tp_sl.ext_left < 0.001 && tp_sl.ext_right < 0.001 && tp_sl.lap_left < 0.001, "Test pad SL must not leak to Front/Center: {:?}", (tp_sl.ext_left, tp_sl.ext_right, tp_sl.lap_left));
        if s.rear_mono_blend_single {
            assert!(tp_sl.rear_right > 0.02, "Single RearRight with mono blend should carry SL cleanly: {}", tp_sl.rear_right);
        } else {
            assert!(tp_sl.rear_right < 0.001, "Single RearRight without mono blend must silence SL: {}", tp_sl.rear_right);
        }
        router.set_tester(false, "none", 0.0, 0.35);

        router.stop();
    }

    #[test]
    #[ignore = "Requires live 5 speakers + uploaded audio file"]
    fn test_live_5speaker_uploaded_mp3_and_isolation() {
        let _com = ComGuard::enter();
        let (devs, def_id) = list_all_devices();
        let store = crate::settings_store::SettingsStore::new(Path::new("."));
        let mut s = store.get();
        let wired = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_external_hint && d.is_active()).cloned();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        let bt1 = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("BT SPEAKER")).cloned();
        let bt2 = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("X1")).cloned();
        let (Some(w), Some(l), Some(b1), Some(b2)) = (wired, lap, bt1, bt2) else {
            println!("SKIP_5SPK missing endpoints");
            return;
        };
        s.device_configured = true;
        s.allow_multi_bt = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.enable_rear = true;
        s.mute_external = false;
        s.mute_front_right = false;
        s.mute_laptop = false;
        s.mute_rear = false;
        s.mute_rear_right = false;
        s.external_device_id = w.id.clone();
        s.center_device_id = l.id.clone();
        s.rear_device_id = b1.id.clone();
        s.rear_right_device_id = b2.id.clone();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick { device_id: w.id.clone(), device_name: w.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontLR, output_bus: Default::default() },
            ConfiguredSpeakerPick { device_id: b1.id.clone(), device_name: b1.name.clone(), is_bluetooth: true, bt_mac: b1.bt_mac.clone(), role: SpeakerRole::RearLeft, output_bus: Default::default() },
            ConfiguredSpeakerPick { device_id: b2.id.clone(), device_name: b2.name.clone(), is_bluetooth: true, bt_mac: b2.bt_mac.clone(), role: SpeakerRole::RearRight, output_bus: Default::default() },
        ];

        let router = AudioRouter::new(s.clone());
        router.start();
        for _ in 0..40 {
            if router.get_telemetry().running { break; }
            thread::sleep(Duration::from_millis(80));
        }

        let en = create_enumerator().unwrap();
        let w_dev = get_device_by_id(&en, &w.id).unwrap();
        let l_dev = get_device_by_id(&en, &l.id).unwrap();
        let b1_dev = get_device_by_id(&en, &b1.id).unwrap();
        let b2_dev = get_device_by_id(&en, &b2.id).unwrap();
        let w_m = meter_service(&w_dev).unwrap();
        let l_m = meter_service(&l_dev).unwrap();
        let b1_m = meter_service(&b1_dev).unwrap();
        let b2_m = meter_service(&b2_dev).unwrap();

        let to_db = |x: f32| -> f64 { if x <= 1e-6 { -120.0 } else { 20.0 * (x as f64).log10() } };
        let sample_hw = |dur_ms: u64| -> ([f32; 5], EngineTelemetry) {
            let start = Instant::now();
            let mut pk = [0.0_f32; 5]; // [FL, FC, FR, RL, RR]
            while start.elapsed() < Duration::from_millis(dur_ms) {
                unsafe {
                    let mut lr = [0.0_f32; 2];
                    if w_m.GetChannelsPeakValues(&mut lr).is_ok() {
                        pk[0] = pk[0].max(lr[0]);
                        pk[2] = pk[2].max(lr[1]);
                    }
                    pk[1] = pk[1].max(l_m.GetPeakValue().unwrap_or(0.0));
                    pk[3] = pk[3].max(b1_m.GetPeakValue().unwrap_or(0.0));
                    pk[4] = pk[4].max(b2_m.GetPeakValue().unwrap_or(0.0));
                }
                thread::sleep(Duration::from_millis(12));
            }
            (pk, router.get_telemetry())
        };

        // 1. Uploaded MP3 in Media mode (key segments across all 29s: 0-29s or key windows + full sweep)
        let uploaded = r"C:\Users\ACER\.gemini\antigravity\brain\40596127-2160-452b-886d-e64672f29651\.user_uploaded\uploaded_media_1798363841391.mp3";
        if Path::new(uploaded).exists() {
            let ms = router.load_media(uploaded);
            println!("UPLOADED_MEDIA loaded={} ch={} sr={} dur={:.2}s err={}", ms.loaded, ms.channels, ms.sample_rate, ms.duration_sec, ms.error);
            if ms.loaded {
                router.control_media("volume", 0.70);
                router.control_media("play", 0.0);
                let mut mp3_pk = [0.0_f32; 5];
                let mut max_drift = 0.0_f64;
                let mut any_clip = false;
                for &seek_s in &[0.0_f64, 3.0, 9.0, 13.0, 16.0, 20.5, 24.0, 26.0] {
                    router.control_media("seek", seek_s);
                    thread::sleep(Duration::from_millis(180));
                    let (pk, t) = sample_hw(900);
                    for k in 0..5 { mp3_pk[k] = mp3_pk[k].max(pk[k]); }
                    if t.drift_ppm.abs() > max_drift.abs() { max_drift = t.drift_ppm; }
                    any_clip |= t.ext_clipping || t.lap_clipping || t.rear_clipping;
                    let delays: Vec<String> = t.active_speakers.iter().map(|a| format!("{:?}:{:.1}/{:.1}ms/{:+.1}ppm", a.role, a.path_latency_ms, a.applied_delay_ms, a.drift_ppm)).collect();
                    println!("MP3_MEDIA t={:.1}s pk_db=[{:.1},{:.1},{:.1},{:.1},{:.1}] tel=({:.3},{:.3},{:.3},{:.3},{:.3}) clip={} dev={:?}",
                        seek_s, to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]),
                        t.ext_left, t.lap_left, t.ext_right, t.rear_left, t.rear_right,
                        t.ext_clipping || t.lap_clipping || t.rear_clipping, delays);
                }
                router.control_media("pause", 0.0);
                println!("MP3_MEDIA_TOTAL pk_db=[{:.1},{:.1},{:.1},{:.1},{:.1}] drift={:+.1}ppm clip={}",
                    to_db(mp3_pk[0]), to_db(mp3_pk[1]), to_db(mp3_pk[2]), to_db(mp3_pk[3]), to_db(mp3_pk[4]), max_drift, any_clip);
                assert!(!any_clip, "Uploaded MP3 clipped during Media playback");
                for (ch_i, &p) in mp3_pk.iter().enumerate() {
                    assert!(to_db(p) > -26.0, "Uploaded MP3 channel {ch_i} too quiet/dead in Media mode: {:.1}dB", to_db(p));
                }
            }
        }

        // 2. Discrete 5-channel cues in Media mode (FL, FC, FR, SL, SR)
        let dir = std::env::temp_dir();
        let wav = dir.join("centerstage_5ch_iso_diag.wav");
        let n = 48000 * 2;
        for &(name, target_idx, ch_idx, freq) in &[
            ("FL", 0usize, 0usize, 440.0),
            ("FC", 1, 2, 523.25),
            ("FR", 2, 1, 659.25),
            ("RL", 3, 4, 392.0),
            ("RR", 4, 5, 493.88),
        ] {
            let mut pcm = vec![0.0_f32; n * 6];
            for i in 0..n {
                pcm[i * 6 + ch_idx] = 0.25 * ((2.0 * PI * freq * (i as f64) / 48000.0).sin() as f32);
            }
            write_test_multichannel_wav(&wav, 6, 0x60F, &pcm);
            let loaded = router.load_media(&wav.to_string_lossy());
            assert!(loaded.loaded);
            router.control_media("volume", 0.50);
            router.control_media("play", 0.0);
            thread::sleep(Duration::from_millis(450));
            let (pk, t) = sample_hw(650);
            println!("DIAG_51_{} hw_pk_db=[{:.1},{:.1},{:.1},{:.1},{:.1}] tel=({:.4},{:.4},{:.4},{:.4},{:.4}) floor={:.1}ms fill={:.1}ms drift={:+.1}ppm",
                name, to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]),
                t.ext_left, t.lap_left, t.ext_right, t.rear_left, t.rear_right,
                t.min_floor_delay_ms, t.buffer_fill_ms, t.drift_ppm);
            assert!(to_db(pk[target_idx]) > -25.0, "Discrete 5.1 {name} target too quiet: {:.1}dB", to_db(pk[target_idx]));
            for idx in 0..5 {
                if idx != target_idx {
                    assert!(to_db(pk[idx]) < -85.0, "Discrete 5.1 {name} bled into ch {idx}: {:.1}dB", to_db(pk[idx]));
                }
            }
            router.control_media("pause", 0.0);
            thread::sleep(Duration::from_millis(120));
        }
        let _ = std::fs::remove_file(&wav);

        // 3. Test-mode pads (fl, fc, fr, sl, sr)
        for &(pad, target_idx) in &[("fl", 0usize), ("fc", 1), ("fr", 2), ("sl", 3), ("sr", 4)] {
            router.set_tester(true, pad, 0.0, 0.35);
            thread::sleep(Duration::from_millis(420));
            let (pk, t) = sample_hw(480);
            println!("DIAG_PAD_{} hw_pk_db=[{:.1},{:.1},{:.1},{:.1},{:.1}] tel=({:.4},{:.4},{:.4},{:.4},{:.4}) clip={}",
                pad, to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]),
                t.ext_left, t.lap_left, t.ext_right, t.rear_left, t.rear_right,
                t.ext_clipping || t.lap_clipping || t.rear_clipping);
            assert!(to_db(pk[target_idx]) > -25.0, "Test pad {pad} too quiet: {:.1}dB", to_db(pk[target_idx]));
            for idx in 0..5 {
                if idx != target_idx {
                    assert!(to_db(pk[idx]) < -85.0, "Test pad {pad} bled into ch {idx}: {:.1}dB", to_db(pk[idx]));
                }
            }
        }
        router.set_tester(false, "none", 0.0, 0.35);

        // 4. Uploaded MP3 rendered via Windows default endpoint into Live mode
        if !def_id.is_empty() && Path::new(uploaded).exists() {
            router.set_mode("live");
            thread::sleep(Duration::from_millis(450));
            if let Ok(mut dec) = crate::media_decoder::MediaDecoder::open(uploaded, 48000, -1) {
                let def_render = open_low_latency_render_device(&en, &def_id, "balanced", 48000, true).expect("def");
                unsafe { let _ = def_render.client.Start(); }
                let mut pcm = vec![0.0_f32; 48000 * 14 * 2];
                let got = dec.read_frames(&mut pcm, 48000 * 14);
                let mut pos = 0usize;
                let mut live_pk = [0.0_f32; 5];
                let start = Instant::now();
                let mut last_log = Instant::now();
                while start.elapsed() < Duration::from_secs(12) && pos < got {
                    unsafe {
                        if let Ok(pad) = def_render.client.GetCurrentPadding() {
                            let free = (def_render.buf_frames.saturating_sub(pad) as usize).min(480).min(got - pos);
                            if free > 0 {
                                if let Ok(ptr) = def_render.render.GetBuffer(free as u32) {
                                    if !ptr.is_null() {
                                        let sl = std::slice::from_raw_parts_mut(ptr as *mut f32, free * 2);
                                        for i in 0..free {
                                            sl[i * 2] = pcm[(pos + i) * 2] * 0.7;
                                            sl[i * 2 + 1] = pcm[(pos + i) * 2 + 1] * 0.7;
                                        }
                                        let _ = def_render.render.ReleaseBuffer(free as u32, 0);
                                        pos += free;
                                    }
                                }
                            }
                        }
                        let mut lr = [0.0_f32; 2];
                        if w_m.GetChannelsPeakValues(&mut lr).is_ok() {
                            live_pk[0] = live_pk[0].max(lr[0]);
                            live_pk[2] = live_pk[2].max(lr[1]);
                        }
                        live_pk[1] = live_pk[1].max(l_m.GetPeakValue().unwrap_or(0.0));
                        live_pk[3] = live_pk[3].max(b1_m.GetPeakValue().unwrap_or(0.0));
                        live_pk[4] = live_pk[4].max(b2_m.GetPeakValue().unwrap_or(0.0));
                    }
                    if last_log.elapsed() >= Duration::from_secs(2) {
                        last_log = Instant::now();
                        let t = router.get_telemetry();
                        println!("MP3_LIVE t={:.1}s tel=({:.3},{:.3},{:.3},{:.3},{:.3}) floor={:.1}ms drift={:+.1}ppm clip={}",
                            start.elapsed().as_secs_f32(), t.ext_left, t.lap_left, t.ext_right, t.rear_left, t.rear_right,
                            t.min_floor_delay_ms, t.drift_ppm, t.ext_clipping || t.lap_clipping || t.rear_clipping);
                    }
                    thread::sleep(Duration::from_millis(6));
                }
                unsafe { let _ = def_render.client.Stop(); }
                println!("MP3_LIVE_TOTAL hw_pk_db=[{:.1},{:.1},{:.1},{:.1},{:.1}]",
                    to_db(live_pk[0]), to_db(live_pk[1]), to_db(live_pk[2]), to_db(live_pk[3]), to_db(live_pk[4]));
            }
        }
        router.stop();
    }

    #[test]
    fn test_real_dolby_mp4_channel_isolation_and_sub_punch() {
        let Some(wav_path) = std::env::var("CENTERSTAGE_DOLBY_TEST_WAV").ok() else {
            println!("SKIP: CENTERSTAGE_DOLBY_TEST_WAV not set");
            return;
        };
        if !Path::new(&wav_path).exists() {
            println!("SKIP: test WAV missing at {wav_path}");
            return;
        }
        let mut dec = crate::media_decoder::MediaDecoder::open(&wav_path, 48000, -1).expect("open dolby_test_48k.wav");
        let total = 48000usize * 185;
        let mut pcm = vec![0.0_f32; total * 2];
        let got = dec.read_frames(&mut pcm, total);
        assert!(got > 48000 * 172, "short wav: {got}");

        let rms_db = |vals: &[f32]| -> f64 {
            if vals.is_empty() { return -120.0; }
            let sum_sq: f64 = vals.iter().map(|&v| (v as f64) * (v as f64)).sum();
            let r = (sum_sq / (vals.len() as f64)).sqrt();
            if r <= 1e-7 { -120.0 } else { 20.0 * r.log10() }
        };

        let mut all_failures = Vec::new();
        for algo in ["fast_center", "stft_center"] {
            let mut s = AppSettings::default();
            s.center_algorithm = algo.to_string();
            s.center_focus = 0.65;
            s.center_bleed_ext = 0.0;
            s.strict_isolation_v1 = true;
            s.strict_sub_only = true;
            s.woofer_crossover_hz = 88.0;
            s.woofer_gain_db = 4.0;
            s.matrix.ext_left.fc = 0.25; // Even with stale matrix bleed, strict_isolation_v1 must block it!
            s.matrix.ext_right.fc = 0.25;
            let mut rt = EngineDspRuntime::new();
            rt.laptop_eq.configure(48000.0, &s.laptop_eq);
            rt.woofer_crossover.configure(48000.0, effective_woofer_cutoff_hz(&s));
            rt.rear_filter.configure(48000.0, s.rear_low_pass_hz);
            let mut woo_xo = SubwooferCrossover::default();
            woo_xo.configure(48000.0, effective_woofer_cutoff_hz(&s));
            let mut sub_gate_fn = SubBassGate::default();
            let mut rear_ext = LiveRearExtractor::default();
            let woo_g = db_to_linear(s.woofer_gain_db);

            // Cues from dolby_test_48k.wav: (label, start_s, end_s)
            // Note: 18.85-20.30s is pure speech without the 20.50-20.90s bass hit; 168-171s has a real 38Hz cinema boom.
            let cues = [
                ("Vocal1_C", 18.85_f64, 20.30_f64),
                ("SurrFX1", 10.0, 12.0),
                ("SubSweep", 33.0, 45.0),
                ("FrontL", 56.0, 58.0),
                ("FrontR", 61.0, 63.0),
                ("PureCenter", 66.0, 68.0),
                ("RearL_ST", 71.0, 73.0),
                ("RearR_ST", 76.0, 78.0),
                ("SubSweep2", 104.0, 122.0),
                ("Vocal2_C", 168.0, 171.0),
                ("SurrFX2", 172.0, 184.0),
            ];
            let mut out_fl = vec![0.0_f32; got];
            let mut out_fr = vec![0.0_f32; got];
            let mut out_fc = vec![0.0_f32; got];
            let mut out_sub = vec![0.0_f32; got];
            let mut out_rl = vec![0.0_f32; got];
            let mut out_rr = vec![0.0_f32; got];

            for i in 0..got {
                let l2 = pcm[i * 2];
                let r2 = pcm[i * 2 + 1];
                let c2 = rt.center_extractor.process_sample(l2, r2, algo, s.center_focus as f32);
                let (mut dl, mut dr) = (l2, r2);
                if algo == "stft_center" {
                    rt.stft_align_delay.process(&mut dl, &mut dr, 511);
                }
                let fl = dl - c2;
                let fr = dr - c2;
                let (m_sl, m_sr) = rear_ext.step(l2, r2, rt.center_extractor.last_center_activity(), 0.55);
                let stems = compute_discrete_stem_outputs(
                    &s,
                    &mut rt,
                    false,
                    false,
                    true,
                    false,
                    false,
                    true,
                    true,
                    true,
                    true,
                    true,
                    false,
                    [fl, fr, c2, 0.0, m_sl, m_sr, 0.0, 0.0],
                );
                let sub_f = woo_xo.process_mono_mode(0.5 * (l2 + r2), true);
                let g = sub_gate_fn.step(sub_f, 0.5 * (l2 + r2), true);
                let sub_raw = sub_f * g * woo_g;
                out_fl[i] = stems.el;
                out_fr[i] = stems.er;
                out_fc[i] = stems.ll;
                out_sub[i] = soft_limit(sub_raw, true);
                out_rl[i] = stems.rl;
                out_rr[i] = stems.rr;
            }

            println!("=== DOLBY_MP4_VERIFY algo={algo} ===");
            let mut failures = Vec::new();
            for (name, st, en) in cues {
                // Skip first 0.25s of each cue so filters/gates settle cleanly
                let a = ((st + 0.25) * 48000.0) as usize;
                let b = ((en - 0.10) * 48000.0) as usize;
                let d_fl = rms_db(&out_fl[a..b]);
                let d_fr = rms_db(&out_fr[a..b]);
                let d_fc = rms_db(&out_fc[a..b]);
                let d_sub = rms_db(&out_sub[a..b]);
                let d_rl = rms_db(&out_rl[a..b]);
                let d_rr = rms_db(&out_rr[a..b]);
                println!("  {name:10} FL={d_fl:6.1} FR={d_fr:6.1} FC={d_fc:6.1} SUB={d_sub:6.1} RL={d_rl:6.1} RR={d_rr:6.1} dB");
                if name == "PureCenter" {
                    if d_fl >= d_fc - 25.0 { failures.push(format!("{algo} PureCenter bled into FL: FL={d_fl:.1} vs FC={d_fc:.1}")); }
                    if d_fr >= d_fc - 25.0 { failures.push(format!("{algo} PureCenter bled into FR: FR={d_fr:.1} vs FC={d_fc:.1}")); }
                } else if name == "FrontL" {
                    if d_fl <= -24.0 { failures.push(format!("{algo} FrontL too quiet: {d_fl:.1}")); }
                    if d_fr >= d_fl - 25.0 { failures.push(format!("{algo} FrontL bled into FR: FR={d_fr:.1} vs FL={d_fl:.1}")); }
                    if d_fc >= d_fl - 20.0 { failures.push(format!("{algo} FrontL bled into FC: FC={d_fc:.1} vs FL={d_fl:.1}")); }
                } else if name == "FrontR" {
                    if d_fr <= -24.0 { failures.push(format!("{algo} FrontR too quiet: {d_fr:.1}")); }
                    if d_fl >= d_fr - 20.0 { failures.push(format!("{algo} FrontR bled into FL: FL={d_fl:.1} vs FR={d_fr:.1}")); }
                    if d_fc >= d_fr - 20.0 { failures.push(format!("{algo} FrontR bled into FC: FC={d_fc:.1} vs FR={d_fr:.1}")); }
                } else if name == "SubSweep" || name == "SubSweep2" {
                    if d_sub <= -10.0 { failures.push(format!("{algo} {name} subwoofer too quiet: {d_sub:.1} dB")); }
                } else if name == "Vocal1_C" {
                    if d_sub >= d_fc - 25.0 { failures.push(format!("{algo} {name} speech leaked to SUB: SUB={d_sub:.1} vs FC={d_fc:.1}")); }
                } else if name == "Vocal2_C" {
                    if d_sub <= -10.0 { failures.push(format!("{algo} {name} 38Hz cinema boom too quiet: SUB={d_sub:.1} dB")); }
                }
            }
            all_failures.extend(failures);
        }
        assert!(all_failures.is_empty(), "{}", all_failures.join("\n"));
    }

    #[test]
    #[ignore]
    fn test_live_simultaneous_bt_first_sync_mic_check() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let (devs, _) = list_all_devices();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        let bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned();
        let (Some(lap), Some(bt)) = (lap, bt) else {
            println!("SKIP: need both laptop speaker and BT speaker active");
            return;
        };
        let en = create_enumerator().unwrap();
        let lap_c = open_low_latency_render_device(&en, &lap.id, "ultra", TARGET_SAMPLE_RATE, false).unwrap();
        let bt_c = open_low_latency_render_device(&en, &bt.id, "ultra", TARGET_SAMPLE_RATE, false).unwrap();
        let mut mic = match open_default_mic_capture(&en) {
            Some(m) => m,
            None => { println!("NO_MIC"); return; }
        };
        let chirp = build_sync_chirp();
        let mut lap_arr = None;
        for _ in 0..3 {
            lap_arr = probe_speaker_arrival(&lap_c, &mut mic, &chirp, 450);
            if lap_arr.is_some() { break; }
            thread::sleep(Duration::from_millis(160));
        }
        thread::sleep(Duration::from_millis(180));
        let mut bt_arr = None;
        for _ in 0..3 {
            bt_arr = probe_speaker_arrival(&bt_c, &mut mic, &chirp, 680);
            if bt_arr.is_some() { break; }
            thread::sleep(Duration::from_millis(180));
        }
        let (Some(lap_arr), Some(bt_arr)) = (lap_arr.as_ref(), bt_arr.as_ref()) else {
            println!("PROBE_INCOMPLETE lap={:?} bt={:?}", lap_arr.as_ref().map(|a| a.arrival_samples * 1000.0 / 48000.0), bt_arr.as_ref().map(|a| a.arrival_samples * 1000.0 / 48000.0));
            return;
        };
        let diff_ms = (bt_arr.arrival_samples - lap_arr.arrival_samples) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
        let (tot_bt_ms, extra_air_ms) = compute_bt_extra_air_ms(
            lap_arr.write_pad_ms,
            lap_c.reported_stream_latency_ms,
            bt_arr.write_pad_ms,
            bt_c.reported_stream_latency_ms,
            diff_ms,
        );
        println!(
            "PAIR_PROBE lap_arr={:.1}ms bt_arr={:.1}ms diff={:.1}ms tot_bt={:.1}ms extra_air={:.1}ms",
            lap_arr.arrival_samples * 1000.0 / 48000.0,
            bt_arr.arrival_samples * 1000.0 / 48000.0,
            diff_ms,
            tot_bt_ms,
            extra_air_ms
        );

        // Helper: run steady-state simultaneous BT-first + delayed-Laptop dual stream and record BOTH orthogonal chirps in ONE mic capture
        let bt_chirp = {
            let n = (TARGET_SAMPLE_RATE as usize) * 45 / 1000;
            let mut out = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = (i as f64) / (n.max(1) as f64);
                ph += 2.0 * PI * (700.0 + 1400.0 * u) / (TARGET_SAMPLE_RATE as f64);
                out.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * 0.85) as f32);
            }
            out
        };
        let lap_chirp = {
            let n = (TARGET_SAMPLE_RATE as usize) * 45 / 1000;
            let mut out = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = (i as f64) / (n.max(1) as f64);
                ph += 2.0 * PI * (2600.0 + 2600.0 * u) / (TARGET_SAMPLE_RATE as f64);
                out.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * 0.72) as f32);
            }
            out
        };
        let mut run_simul = |delay_ms: f64, label: &str| {
            let mut mic_buf: Vec<f32> = Vec::with_capacity(TARGET_SAMPLE_RATE as usize * 2);
            let mut raw_tmp = vec![0.0_f32; 8192];
            let mut bt_pos = 0usize;
            let mut lap_pos = 0usize;
            let mut lap_resamp = MasterResampler::new(lap_c.dev_sr);
            let mut bt_resamp = MasterResampler::new(bt_c.dev_sr);
            let mut lap_48 = vec![0.0_f32; 4096];
            let mut bt_48 = vec![0.0_f32; 4096];
            let bt_start = 0usize;
            let lap_start = (delay_ms * TARGET_SAMPLE_RATE as f64 / 1000.0).round() as usize;
            let max_bt_pad = bt_master_pad_frames("ultra", bt_c.period_frames, bt_c.buf_frames, bt_c.dev_sr);
            let max_lap_pad = max_render_pad_frames("ultra").clamp(lap_c.period_frames.max(64), lap_c.buf_frames);

            unsafe {
                let _ = mic.client.Stop(); let _ = mic.client.Reset();
                let _ = bt_c.client.Stop(); let _ = bt_c.client.Reset();
                let _ = lap_c.client.Stop(); let _ = lap_c.client.Reset();
                let _ = mic.client.Start();
                let _ = bt_c.client.Start();
                let _ = lap_c.client.Start();
            }
            // Match real engine: keep BOTH render queues full at their steady-state pad (so zero starvation!).
            let zeros = vec![0.0_f32; 4096];
            let pre_start = Instant::now();
            while pre_start.elapsed() < Duration::from_millis(140) {
                drain_mic_mono_48k(&mut mic, &mut raw_tmp, &mut mic_buf);
                for (c, max_p) in [(&bt_c, max_bt_pad), (&lap_c, max_lap_pad)] {
                    unsafe {
                        if let Ok(pad) = c.client.GetCurrentPadding() {
                            let w = max_p.min(c.buf_frames).saturating_sub(pad).min(1920);
                            if w > 0 {
                                if let Ok(p) = c.render.GetBuffer(w) {
                                    if !p.is_null() {
                                        ptr::copy_nonoverlapping(zeros.as_ptr(), p as *mut f32, (w as usize) * 2);
                                        let _ = c.render.ReleaseBuffer(w, 0);
                                    }
                                }
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
            let bt_pad_at_t0 = unsafe { bt_c.client.GetCurrentPadding().unwrap_or(0) } as f64 * 1000.0 / bt_c.dev_sr as f64;
            let lap_pad_at_t0 = unsafe { lap_c.client.GetCurrentPadding().unwrap_or(0) } as f64 * 1000.0 / lap_c.dev_sr as f64;
            let t0_mic_ms = mic_buf.len() as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64;
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(900) {
                drain_mic_mono_48k(&mut mic, &mut raw_tmp, &mut mic_buf);
                let feed = |c: &OpenedRenderClient, max_p: u32, resamp: &mut MasterResampler, pos: &mut usize, start_at: usize, sig: &[f32], buf48: &mut Vec<f32>| {
                    let pad = unsafe { c.client.GetCurrentPadding().unwrap_or(0) };
                    let write_dev = max_p.min(c.buf_frames).saturating_sub(pad).min(c.buf_frames.saturating_sub(pad)) as usize;
                    if write_dev == 0 { return; }
                    let need48 = if resamp.needs_resample() { resamp.src_frames_for_dev(write_dev) } else { write_dev };
                    if buf48.len() < need48 * 2 { buf48.resize(need48 * 4, 0.0); }
                    for i in 0..need48 {
                        let g = *pos + i;
                        let v = if g >= start_at && g < start_at + sig.len() { sig[g - start_at] } else { 0.0 };
                        buf48[i * 2] = v;
                        buf48[i * 2 + 1] = v;
                    }
                    *pos += need48;
                    unsafe {
                        if resamp.needs_resample() {
                            resamp.push_48k(buf48, need48);
                            let sl = resamp.take_dev_slice(write_dev);
                            let cnt = sl.len() / 2;
                            if cnt > 0 {
                                if let Ok(p) = c.render.GetBuffer(cnt as u32) {
                                    if !p.is_null() {
                                        ptr::copy_nonoverlapping(sl.as_ptr(), p as *mut f32, cnt * 2);
                                        let _ = c.render.ReleaseBuffer(cnt as u32, 0);
                                    }
                                }
                            }
                        } else if let Ok(p) = c.render.GetBuffer(need48 as u32) {
                            if !p.is_null() {
                                ptr::copy_nonoverlapping(buf48.as_ptr(), p as *mut f32, need48 * 2);
                                let _ = c.render.ReleaseBuffer(need48 as u32, 0);
                            }
                        }
                    }
                };
                feed(&bt_c, max_bt_pad, &mut bt_resamp, &mut bt_pos, bt_start, &bt_chirp, &mut bt_48);
                feed(&lap_c, max_lap_pad, &mut lap_resamp, &mut lap_pos, lap_start, &lap_chirp, &mut lap_48);
                thread::sleep(Duration::from_millis(2));
            }
            unsafe {
                let _ = lap_c.client.Stop();
                let _ = bt_c.client.Stop();
                let _ = mic.client.Stop();
            }
            // Normalized correlation so peak height is SNR-comparable
            let find_peak = |buf: &[f32], sig: &[f32], min_idx: usize| -> (usize, f64, f64) {
                let mut best = (0usize, 0.0_f64);
                let mut sum_sq = 0.0_f64;
                let mut cnt = 0usize;
                for i in (min_idx..buf.len().saturating_sub(sig.len())).step_by(4) {
                    let mut dot = 0.0_f64;
                    for j in (0..sig.len()).step_by(2) {
                        dot += (buf[i + j] as f64) * (sig[j] as f64);
                    }
                    let a = dot.abs();
                    sum_sq += a * a;
                    cnt += 1;
                    if a > best.1 { best = (i, a); }
                }
                let rms = if cnt > 0 { (sum_sq / cnt as f64).sqrt() } else { 1e-6 };
                (best.0, best.1, best.1 / rms.max(1e-6))
            };
            let min_i = (t0_mic_ms * TARGET_SAMPLE_RATE as f64 / 1000.0) as usize;
            let (bt_pk_i, bt_pk_v, bt_snr) = find_peak(&mic_buf, &bt_chirp, min_i);
            let (lap_pk_i, lap_pk_v, lap_snr) = find_peak(&mic_buf, &lap_chirp, min_i);
            let bt_rel = (bt_pk_i as f64) * 1000.0 / 48000.0 - t0_mic_ms;
            let lap_rel = (lap_pk_i as f64) * 1000.0 / 48000.0 - t0_mic_ms;
            let err_ms = bt_rel - lap_rel;
            println!(
                "SIMUL_{label} delay={delay_ms:.1}ms pads=(bt:{bt_pad_at_t0:.1},lap:{lap_pad_at_t0:.1})ms bt_rel={bt_rel:.1}ms(v={bt_pk_v:.2},snr={bt_snr:.1}) lap_rel={lap_rel:.1}ms(v={lap_pk_v:.2},snr={lap_snr:.1}) err_bt_minus_lap={err_ms:+.1}ms"
            );
            (bt_rel, lap_rel, err_ms, bt_snr, lap_snr)
        };
        let _ = run_simul(0.0, "CTRL_0MS");
        thread::sleep(Duration::from_millis(120));
        let target_delay = (tot_bt_ms - (lap_c.reported_stream_latency_ms + (max_render_pad_frames("ultra") as f64) * 1000.0 / 48000.0)).clamp(0.0, 450.0);
        let _ = run_simul(target_delay, "ENGINE_CALC");
        thread::sleep(Duration::from_millis(120));
        let _ = run_simul(diff_ms.clamp(0.0, 450.0), "RAW_DIFF");
    }

    #[test]
    #[ignore]
    fn test_30s_bt_noise_latency_freq_accuracy() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let mode = std::env::var("CS_BT_MODE").unwrap_or_else(|_| "ultra".to_string());
        let (devs, _) = list_all_devices();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        let bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned();
        let (Some(lap), Some(bt)) = (lap, bt) else {
            println!("SKIP: need both laptop speaker and BT speaker active");
            return;
        };
        println!("=== 30s BT SOAK & ACCURACY TEST mode={mode} lap={} bt={} ===", lap.name, bt.name);
        let en = create_enumerator().unwrap();
        let mut mic = open_default_mic_capture(&en);
        println!("MIC={}", mic.as_ref().map(|m| m.device_name.as_str()).unwrap_or("NONE"));

        let analyze_tone = |samples: &[f32], target_hz: f64| -> (f64, f64, f64, usize) {
            let n_use = samples.len().min(16384);
            if n_use < 2048 { return (0.0, 0.0, 0.0, 0); }
            let start = samples.len().saturating_sub(n_use);
            let seg = &samples[start..];
            let mut fft_n = 1usize;
            while fft_n * 2 <= seg.len() && fft_n < 16384 { fft_n <<= 1; }
            let s_off = seg.len() - fft_n;
            let mut re = vec![0.0_f32; fft_n];
            let mut im = vec![0.0_f32; fft_n];
            for i in 0..fft_n {
                let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / (fft_n as f64)).cos()) as f32;
                re[i] = seg[s_off + i] * w;
            }
            let fft = crate::dsp::Radix2Fft::new(fft_n);
            fft.forward(&mut re, &mut im);
            let half = fft_n / 2;
            let mut mags = vec![0.0_f64; half];
            let mut best_k = 1usize;
            let mut best_m = 0.0_f64;
            let low_search = if target_hz < 150.0 { 40.0 } else { 100.0 };
            let min_k = ((low_search * fft_n as f64) / 48000.0).ceil().max(1.0) as usize;
            let max_k = ((8000.0 * fft_n as f64) / 48000.0).floor().min((half - 2) as f64) as usize;
            for k in min_k..=max_k {
                let m = ((re[k] as f64).powi(2) + (im[k] as f64).powi(2)).sqrt();
                mags[k] = m;
                if m > best_m { best_m = m; best_k = k; }
            }
            let y0 = mags[best_k.saturating_sub(1)];
            let y1 = mags[best_k];
            let y2 = mags[(best_k + 1).min(half - 1)];
            let denom = y0 - 2.0 * y1 + y2;
            let delta = if denom.abs() > 1e-12 { (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5) } else { 0.0 };
            let peak_hz = ((best_k as f64) + delta) * 48000.0 / (fft_n as f64);
            let tgt_k = ((target_hz * fft_n as f64) / 48000.0).round() as usize;
            let mut tgt_m = 0.0_f64;
            for k in tgt_k.saturating_sub(3)..=(tgt_k + 3).min(half - 1) {
                tgt_m = tgt_m.max(mags[k]);
            }
            let mut noise_bins = Vec::new();
            for k in min_k..=max_k {
                let near_fund = (k as isize - tgt_k as isize).abs() <= 8;
                let near_h2 = (k as isize - (tgt_k * 2) as isize).abs() <= 6;
                let near_h3 = (k as isize - (tgt_k * 3) as isize).abs() <= 6;
                if !near_fund && !near_h2 && !near_h3 { noise_bins.push(mags[k]); }
            }
            noise_bins.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let med_noise = if noise_bins.is_empty() { 1e-9 } else { noise_bins[noise_bins.len() / 2].max(1e-9) };
            let snr_db = 20.0 * (tgt_m.max(1e-9) / med_noise).log10();
            let mut diffs: Vec<f32> = seg.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
            diffs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let med_d = if diffs.is_empty() { 1e-5 } else { diffs[diffs.len() / 2].max(1e-4) };
            let spikes = seg.windows(2).filter(|w| (w[1] - w[0]).abs() > (med_d * 10.0).max(0.08)).count();
            (peak_hz, snr_db, best_m, spikes)
        };

        // --- PART A: 24-second continuous dual-stream soak through real SyncedEndpointOutput ---
        // Check Windows per-channel scalar volume balance on both speakers first!
        {
            use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
            for (tag, id) in [("LAP", &lap.id), ("BT", &bt.id)] {
                if let Some(dev) = get_device_by_id(&en, id) {
                    unsafe {
                        if let Ok(vol) = dev.Activate::<IAudioEndpointVolume>(windows::Win32::System::Com::CLSCTX_ALL, None) {
                            let m = vol.GetMasterVolumeLevelScalar().unwrap_or(-1.0);
                            let c = vol.GetChannelCount().unwrap_or(0);
                            let mut chs = Vec::new();
                            for ci in 0..c {
                                chs.push(format!("ch{ci}={:.2}", vol.GetChannelVolumeLevelScalar(ci).unwrap_or(-1.0)));
                            }
                            println!("WIN_VOL {tag}: master={m:.2} muted={} {:?}", vol.GetMute().map(|b| b.as_bool()).unwrap_or(false), chs);
                        }
                    }
                }
            }
        }
        let lap_c = open_low_latency_render_device(&en, &lap.id, &mode, TARGET_SAMPLE_RATE, true).expect("open lap");
        unsafe {
            let _ = lap_c.client.Start();
            if let Some(ref mut m) = mic { let _ = m.client.Start(); }
        }
        let mut bt_out = SyncedEndpointOutput::new();
        bt_out.open_res(&en, &bt.id, &mode, TARGET_SAMPLE_RATE).expect("open bt");
        let max_lap_pad = max_render_pad_frames(&mode).clamp(lap_c.period_frames.max(64), lap_c.buf_frames);
        println!(
            "OPENED lap(sr={},buf={},per={},lat={:.1}ms,max_pad={}) bt(sr={},q_set={:.1}ms,cush={},floor={},tot={},per={},lat={:.1}ms)",
            lap_c.dev_sr, lap_c.buf_frames, lap_c.period_frames, lap_c.reported_stream_latency_ms, max_lap_pad,
            bt_out.dev_sr, bt_out.target_queue_ms(), bt_out.target_cushion_frames, bt_out.idle_floor_frames, bt_out.target_total_queued, bt_out.period_frames, bt_out.reported_stream_ms()
        );

        let freqs: &[(f64, &str)] = &[
            (250.0, "BT_250Hz"),
            (440.0, "BT_440Hz"),
            (1000.0, "BT_1000Hz"),
            (2500.0, "BT_2500Hz"),
            (4000.0, "BT_4000Hz"),
            (523.25, "LAP_FL_523Hz"),
            (659.25, "LAP_FR_659Hz"),
            (70.0, "SUB_70Hz"),
        ];
        let mut sub_xo = SubwooferCrossover::default();
        sub_xo.configure(48000.0, 88.0);
        let mut lap_buf = vec![0.0_f32; 4096];
        let mut bt_buf = vec![0.0_f32; 4096];
        let mut mic_raw = vec![0.0_f32; 8192];
        let mut mic_seg = Vec::with_capacity(48000 * 2);
        let mut phase_lap = 0.0_f64;
        let mut phase_bt = 0.0_f64;
        let mut max_tick_gap_ms = 0.0_f64;
        let mut last_tick = Instant::now();
        let mut last_seg_idx = 0usize;
        let mut prev_u = 0u32;
        let mut prev_o = 0u32;
        let mut prev_z = 0u32;
        let mut per_freq_ok = 0usize;
        let mut per_freq_tot = 0usize;
        let mut total_clicks = 0usize;

        let mut prev_step_seen = 0.0_f32;
        let mut saved_segs: Vec<(f64, f64, &'static str, Vec<f32>, u32, u32, u32, f64)> = Vec::new();
        let soak_start = Instant::now();
        let soak_dur = Duration::from_secs(24);
        let seg_ms = 1000.0_f64;
        let mut sec_report = Instant::now();
        while soak_start.elapsed() < soak_dur {
            let elapsed_ms = soak_start.elapsed().as_secs_f64() * 1000.0;
            let gap = last_tick.elapsed().as_secs_f64() * 1000.0;
            if gap > max_tick_gap_ms { max_tick_gap_ms = gap; }
            last_tick = Instant::now();

            let seg_idx = (elapsed_ms / seg_ms) as usize;
            let (cur_f, cur_name) = freqs[seg_idx % freqs.len()];
            if seg_idx != last_seg_idx {
                let (prev_f, prev_name) = freqs[last_seg_idx % freqs.len()];
                let du = bt_out.diag_underruns - prev_u;
                let do_ = bt_out.diag_overruns - prev_o;
                let dz = bt_out.diag_pad_zero - prev_z;
                prev_u = bt_out.diag_underruns;
                prev_o = bt_out.diag_overruns;
                prev_z = bt_out.diag_pad_zero;
                // Defer heavy FFT analysis until after the 24s soak so the real-time audio loop has 0ms test-induced stalls!
                saved_segs.push((elapsed_ms / 1000.0, prev_f, prev_name, std::mem::take(&mut mic_seg), du, do_, dz, bt_out.drift_ppm()));
                mic_seg.reserve(48000);
                last_seg_idx = seg_idx;
            }
            if let Some(ref mut m) = mic {
                drain_mic_mono_48k(m, &mut mic_raw, &mut mic_seg);
            }

            let pad = unsafe { lap_c.client.GetCurrentPadding().unwrap_or(0) };
            let frames = max_lap_pad.saturating_sub(pad).min(lap_c.buf_frames.saturating_sub(pad)) as usize;
            if frames > 0 {
                if lap_buf.len() < frames * 2 { lap_buf.resize(frames * 4, 0.0); }
                if bt_buf.len() < frames * 2 { bt_buf.resize(frames * 4, 0.0); }
                let seg_pos_ms = elapsed_ms % seg_ms;
                let ramp = if seg_pos_ms < 25.0 { (seg_pos_ms / 25.0) as f32 } else if seg_pos_ms > seg_ms - 25.0 { ((seg_ms - seg_pos_ms) / 25.0).max(0.0) as f32 } else { 1.0 };
                for i in 0..frames {
                    let s_lap = if cur_name == "LAP_FL_523Hz" || cur_name == "LAP_FR_659Hz" {
                        phase_lap += 2.0 * PI * cur_f / 48000.0;
                        (phase_lap.sin() * 0.42 * ramp as f64) as f32
                    } else { 0.0 };
                    let s_bt = if cur_name.starts_with("BT_") {
                        phase_bt += 2.0 * PI * cur_f / 48000.0;
                        (phase_bt.sin() * 0.50 * ramp as f64) as f32
                    } else if cur_name == "SUB_70Hz" {
                        phase_bt += 2.0 * PI * cur_f / 48000.0;
                        let raw = (phase_bt.sin() * 0.40 * ramp as f64) as f32;
                        soft_limit(sub_xo.process_mono_mode(raw, true) * 1.4, true)
                    } else { 0.0 };
                    lap_buf[i * 2] = if cur_name == "LAP_FL_523Hz" { s_lap } else { 0.0 };
                    lap_buf[i * 2 + 1] = if cur_name == "LAP_FR_659Hz" { s_lap } else { 0.0 };
                    bt_buf[i * 2] = s_bt;
                    bt_buf[i * 2 + 1] = s_bt;
                }
                unsafe {
                    if let Ok(p) = lap_c.render.GetBuffer(frames as u32) {
                        if !p.is_null() {
                            ptr::copy_nonoverlapping(lap_buf.as_ptr(), p as *mut f32, frames * 2);
                            let _ = lap_c.render.ReleaseBuffer(frames as u32, 0);
                        }
                    }
                }
                bt_out.push_and_drain(&bt_buf, frames);
                if bt_out.diag_max_step > prev_step_seen + 0.02 {
                    prev_step_seen = bt_out.diag_max_step;
                    println!("STEP_PEAK t={:5.2}s seg={cur_name} step={:.3} min_pad={} fill={} u={} o={} z={}",
                        elapsed_ms / 1000.0, bt_out.diag_max_step, bt_out.diag_min_pad, bt_out.fill,
                        bt_out.diag_underruns, bt_out.diag_overruns, bt_out.diag_pad_zero);
                }
            } else {
                bt_out.service_if_low();
            }
            if sec_report.elapsed() >= Duration::from_secs(6) {
                sec_report = Instant::now();
                println!(
                    "HEALTH t={:4.1}s bt_pad=[{}..{}]f ({:.1}..{:.1}ms) fill={}f u={} o={} z={} drift=[{:+.1}..{:+.1}]ppm max_dj={:.1}ppm max_step={:.3} max_gap={:.1}ms",
                    elapsed_ms / 1000.0,
                    bt_out.diag_min_pad, bt_out.diag_max_pad,
                    bt_out.diag_min_pad as f64 * 1000.0 / bt_out.dev_sr as f64,
                    bt_out.diag_max_pad as f64 * 1000.0 / bt_out.dev_sr as f64,
                    bt_out.fill, bt_out.diag_underruns, bt_out.diag_overruns, bt_out.diag_pad_zero,
                    bt_out.diag_drift_min, bt_out.diag_drift_max, bt_out.diag_max_drift_jump,
                    bt_out.diag_max_step, max_tick_gap_ms
                );
            }
            if let Some(ref ev) = lap_c.event {
                ev.wait(8);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        unsafe {
            let _ = lap_c.client.Stop();
            if let Some(ref mut m) = mic { let _ = m.client.Stop(); }
        }
        let bt_u = bt_out.diag_underruns;
        let bt_o = bt_out.diag_overruns;
        let bt_z = bt_out.diag_pad_zero;
        let bt_min_ms = bt_out.diag_min_pad as f64 * 1000.0 / bt_out.dev_sr as f64;
        let bt_max_ms = bt_out.diag_max_pad as f64 * 1000.0 / bt_out.dev_sr as f64;
        let bt_max_step = bt_out.diag_max_step;
        let bt_dmin = bt_out.diag_drift_min;
        let bt_dmax = bt_out.diag_drift_max;
        let bt_dj = bt_out.diag_max_drift_jump;
        let bt_q_ms = bt_out.target_queue_ms();
        bt_out.close();

        // Now run offline FFT analysis on every recorded segment (0ms impact on real-time soak!)
        if mic.is_some() {
            for (t_s, prev_f, prev_name, samples, du, do_, dz, ppm) in saved_segs {
                let (pk_hz, snr, _mag, spikes) = analyze_tone(&samples, prev_f);
                let err_hz = (pk_hz - prev_f).abs();
                let pass = err_hz <= 2.0 && snr >= 15.0;
                per_freq_tot += 1;
                if pass { per_freq_ok += 1; }
                total_clicks += spikes;
                println!(
                    "SOAK t={t_s:4.1}s {prev_name:12} target={prev_f:7.2}Hz mic_pk={pk_hz:7.2}Hz err={err_hz:5.2}Hz snr={snr:5.1}dB spikes={spikes} | BT u={du} o={do_} z={dz} ppm={ppm:+.1}"
                );
            }
        }

        println!(
            "SOAK_SUMMARY mode={mode} q_set={bt_q_ms:.1}ms bt_pad=[{bt_min_ms:.1}..{bt_max_ms:.1}]ms underruns={bt_u} overruns={bt_o} pad_zero={bt_z} max_step={bt_max_step:.3} drift=[{bt_dmin:+.1}..{bt_dmax:+.1}]ppm max_drift_jump={bt_dj:.1}ppm max_gap={max_tick_gap_ms:.1}ms freq_ok={per_freq_ok}/{per_freq_tot} total_mic_spikes={total_clicks}"
        );

        // --- PART B: 5 continuous steady-state latency rounds (no Stop/Reset/Start dropouts!) ---
        let mut diffs = Vec::new();
        let mut extras = Vec::new();
        if let Some(ref mut m) = mic {
            let mut bt_lat_out = SyncedEndpointOutput::new();
            bt_lat_out.open_res(&en, &bt.id, &mode, TARGET_SAMPLE_RATE).expect("bt lat stream");
            let bt_q_ms_steady = bt_lat_out.target_queue_ms();
            let bt_chirp = {
                let n = (TARGET_SAMPLE_RATE as usize) * 45 / 1000;
                let mut v = Vec::with_capacity(n);
                let mut ph = 0.0_f64;
                for i in 0..n {
                    let u = i as f64 / n as f64;
                    ph += 2.0 * PI * (700.0 + 1400.0 * u) / 48000.0;
                    v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * 0.80) as f32);
                }
                v
            };
            let lap_chirp = {
                let n = (TARGET_SAMPLE_RATE as usize) * 45 / 1000;
                let mut v = Vec::with_capacity(n);
                let mut ph = 0.0_f64;
                for i in 0..n {
                    let u = i as f64 / n as f64;
                    ph += 2.0 * PI * (2600.0 + 2600.0 * u) / 48000.0;
                    v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * 0.65) as f32);
                }
                v
            };
            unsafe {
                let _ = lap_c.client.Start();
                let _ = m.client.Start();
            }
            let mut mic_all = Vec::with_capacity(48000 * 8);
            let mut raw_tmp = vec![0.0_f32; 8192];
            let mut lb = vec![0.0_f32; 4096];
            let mut bb = vec![0.0_f32; 4096];
            // Fire 5 simultaneous chirp pairs at t = 0.6, 1.8, 3.0, 4.2, 5.4 s on live uninterrupted streams!
            let fire_ts: [usize; 5] = [28800, 86400, 144000, 201600, 259200];
            let mut pos = 0usize;
            let total_run = 310000usize; // ~6.46 s
            let t_start = Instant::now();
            while pos < total_run && t_start.elapsed() < Duration::from_secs(9) {
                drain_mic_mono_48k(m, &mut raw_tmp, &mut mic_all);
                let pad = unsafe { lap_c.client.GetCurrentPadding().unwrap_or(0) };
                let frames = max_lap_pad.saturating_sub(pad).min(lap_c.buf_frames.saturating_sub(pad)) as usize;
                if frames > 0 {
                    if lb.len() < frames * 2 { lb.resize(frames * 4, 0.0); }
                    if bb.len() < frames * 2 { bb.resize(frames * 4, 0.0); }
                    for i in 0..frames {
                        let g = pos + i;
                        let mut lv = 0.0_f32;
                        let mut bv = 0.0_f32;
                        for &ft in &fire_ts {
                            if g >= ft && g < ft + lap_chirp.len() { lv = lap_chirp[g - ft]; }
                            if g >= ft && g < ft + bt_chirp.len() { bv = bt_chirp[g - ft]; }
                        }
                        lb[i * 2] = 0.0; lb[i * 2 + 1] = lv; // Right laptop speaker faces mic cleanest!
                        bb[i * 2] = bv; bb[i * 2 + 1] = bv;
                    }
                    unsafe {
                        if let Ok(p) = lap_c.render.GetBuffer(frames as u32) {
                            if !p.is_null() {
                                ptr::copy_nonoverlapping(lb.as_ptr(), p as *mut f32, frames * 2);
                                let _ = lap_c.render.ReleaseBuffer(frames as u32, 0);
                            }
                        }
                    }
                    bt_lat_out.push_and_drain(&bb, frames);
                    pos += frames;
                } else {
                    bt_lat_out.service_if_low();
                }
                if let Some(ref ev) = lap_c.event { ev.wait(8); } else { thread::sleep(Duration::from_millis(2)); }
            }
            unsafe {
                let _ = lap_c.client.Stop();
                let _ = m.client.Stop();
            }
            let bt_u2 = bt_lat_out.diag_underruns;
            let bt_o2 = bt_lat_out.diag_overruns;
            let bt_z2 = bt_lat_out.diag_pad_zero;
            let bt_stream_ms = bt_lat_out.reported_stream_ms();
            bt_lat_out.close();
            println!("LAT_STREAM_HEALTH u={bt_u2} o={bt_o2} z={bt_z2} mic_frames={} bt_q_ms={bt_q_ms_steady:.1}", mic_all.len());

            // Find exact arrival peak within [ft .. ft + 42000] for each of the 5 chirp rounds
            let find_in_win = |buf: &[f32], sig: &[f32], lo: usize, hi: usize| -> Option<(f64, f64)> {
                let hi = hi.min(buf.len().saturating_sub(sig.len()));
                if lo >= hi { return None; }
                let mut best = (lo, 0.0_f64);
                let mut sum_sq = 0.0_f64;
                let mut cnt = 0usize;
                for i in (lo..hi).step_by(4) {
                    let mut dot = 0.0_f64;
                    for j in (0..sig.len()).step_by(2) {
                        dot += (buf[i + j] as f64) * (sig[j] as f64);
                    }
                    let a = dot.abs();
                    sum_sq += a * a;
                    cnt += 1;
                    if a > best.1 { best = (i, a); }
                }
                let rms = if cnt > 0 { (sum_sq / cnt as f64).sqrt() } else { 1e-6 };
                let snr = best.1 / rms.max(1e-6);
                if snr < 3.5 { return None; }
                Some((best.0 as f64 * 1000.0 / 48000.0, snr))
            };
            // Measure relative to each window's laptop peak (so zero dependence on mic start offset!)
            for (ri, &ft) in fire_ts.iter().enumerate() {
                let lo = ft.saturating_sub(14400);
                let hi = ft + 36000;
                let lap_hit = find_in_win(&mic_all, &lap_chirp, lo, hi);
                let bt_hit = if let Some((l_ms, _)) = lap_hit {
                    let l_idx = (l_ms * 48.0) as usize;
                    find_in_win(&mic_all, &bt_chirp, l_idx, l_idx + 24000)
                } else {
                    None
                };
                match (lap_hit, bt_hit) {
                    (Some((l_ms, l_snr)), Some((b_ms, b_snr))) => {
                        let d_ms = b_ms - l_ms;
                        let extra = (d_ms + (max_lap_pad as f64 * 1000.0 / 48000.0) + lap_c.reported_stream_latency_ms - bt_q_ms_steady - bt_stream_ms).clamp(15.0, 420.0);
                        diffs.push(d_ms);
                        extras.push(extra);
                        println!("LAT_ROUND_{}: lap={l_ms:.1}ms(snr={l_snr:.1}) bt={b_ms:.1}ms(snr={b_snr:.1}) diff={d_ms:.1}ms extra_air={extra:.1}ms", ri + 1);
                    }
                    _ => println!("LAT_ROUND_{}: INCOMPLETE lap={lap_hit:?} bt={bt_hit:?}", ri + 1),
                }
            }
            if !diffs.is_empty() {
                let min_d = diffs.iter().cloned().fold(f64::INFINITY, f64::min);
                let max_d = diffs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                let mean_d = diffs.iter().sum::<f64>() / diffs.len() as f64;
                let mean_e = extras.iter().sum::<f64>() / extras.len() as f64;
                println!("LAT_SUMMARY n={} diff_mean={mean_d:.1}ms diff_range=[{min_d:.1}..{max_d:.1}]ms jitter={:.1}ms extra_air_mean={mean_e:.1}ms", diffs.len(), max_d - min_d);
            }
        }
    }

    #[test]
    fn test_bt_default_loopback_floor_delays_wired_speaker() {
        let mut s = AppSettings::default();
        s.calibrated_device_offsets_ms.insert("bt-x1".to_string(), 305.9);
        // When BT is Windows default loopback, wired laptop speaker is delayed by cal_ms - 20ms (OS loopback tap) - ring_ms
        let floor = compute_live_cap_bt_floor_ms(&s, "bt-x1", true, 320); // 6.7ms ring @ 48kHz -> 279.2ms
        assert!((floor - 279.2).abs() < 0.2, "Expected ~279.2ms floor, got {floor}");
        // When Windows default is wired (!cap_is_bt), helper returns 0.0
        assert_eq!(compute_live_cap_bt_floor_ms(&s, "lap-1", false, 320), 0.0);
        // Unknown/uncalibrated BT returns 0.0
        assert_eq!(compute_live_cap_bt_floor_ms(&s, "bt-other", true, 320), 0.0);

        // BT-first default auto-switching applies ONLY when BT carries full-range roles + wired companion
        let full_range = vec![
            ResolvedSpeakerTarget { device_id: "lap-1".into(), device_name: "Realtek".into(), role: SpeakerRole::MonoAll, output_bus: OutputBus::Both, is_bluetooth: false },
            ResolvedSpeakerTarget { device_id: "bt-x1".into(), device_name: "X1".into(), role: SpeakerRole::MonoAll, output_bus: OutputBus::Both, is_bluetooth: true },
        ];
        assert_eq!(bt_first_live_default_target(&s, &full_range).as_deref(), Some("bt-x1"));

        // Never hijack Windows default when BT is Subwoofer or discrete Center/Rear!
        let bt_sub = vec![
            ResolvedSpeakerTarget { device_id: "lap-1".into(), device_name: "Realtek".into(), role: SpeakerRole::FrontLR, output_bus: OutputBus::Both, is_bluetooth: false },
            ResolvedSpeakerTarget { device_id: "bt-x1".into(), device_name: "X1".into(), role: SpeakerRole::Subwoofer, output_bus: OutputBus::Both, is_bluetooth: true },
        ];
        assert_eq!(bt_first_live_default_target(&s, &bt_sub), None);
        let bt_ctr = vec![
            ResolvedSpeakerTarget { device_id: "lap-1".into(), device_name: "Realtek".into(), role: SpeakerRole::FrontLR, output_bus: OutputBus::Both, is_bluetooth: false },
            ResolvedSpeakerTarget { device_id: "bt-x1".into(), device_name: "X1".into(), role: SpeakerRole::Center, output_bus: OutputBus::Both, is_bluetooth: true },
        ];
        assert_eq!(bt_first_live_default_target(&s, &bt_ctr), None);

        // Live loopback isolation warning fires loudly when X1 (cap_id) is isolated FrontRight without Virtual Master Bridge
        let split_lr = vec![
            ResolvedSpeakerTarget { device_id: "lap-1".into(), device_name: "Realtek".into(), role: SpeakerRole::FrontLeft, output_bus: OutputBus::Both, is_bluetooth: false },
            ResolvedSpeakerTarget { device_id: "bt-x1".into(), device_name: "X1".into(), role: SpeakerRole::FrontRight, output_bus: OutputBus::Both, is_bluetooth: true },
        ];
        let note_no_vb = build_live_loopback_isolation_note(
            true, false, false, "bt-x1", "Headphones (X1)", true, &split_lr, "lap-1", true, "Headphones (X1)",
        );
        assert!(note_no_vb.contains("Browser Audio Note"), "Unexpected note: {note_no_vb}");
        let note_with_vb = build_live_loopback_isolation_note(
            true, true, true, "bt-x1", "Headphones (X1)", true, &split_lr, "lap-1", true, "Headphones (X1)",
        );
        assert!(note_with_vb.is_empty(), "Virtual Master Bridge should silence bleed warning: {note_with_vb}");

        // Muted capture endpoint (X1 at 0% mute) must trigger deduplicated Windows mute warning
        let devs_mute = vec![
            AudioDeviceInfo {
                id: "bt-x1".into(),
                name: "Headphones (X1)".into(),
                flow: "render".into(),
                win_muted: true,
                win_volume_pct: 0,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "lap-1".into(),
                name: "Speakers (Realtek(R) Audio)".into(),
                flow: "render".into(),
                win_muted: false,
                win_volume_pct: 88,
                state_bits: 1,
                ..Default::default()
            },
        ];
        let mw = format_windows_mute_warning_for_devices(&devs_mute, &["bt-x1", "lap-1", "bt-x1"]);
        assert!(mw.contains("Headphones (X1) (Muted)"), "Missing muted cap warning: {mw}");
        assert_eq!(mw.matches("Headphones (X1)").count(), 1, "Duplicate device in mute warn: {mw}");

        // Quiet laptop speaker acoustic makeup calculation
        let mut amps = BTreeMap::new();
        amps.insert("lap-1".to_string(), vec![0.04_f64]);
        amps.insert("bt-x1".to_string(), vec![0.12_f64]); // ~9.5 dB louder
        let makeup = compute_laptop_makeup_gain_db(
            &s,
            &[devs_mute[0].clone(), AudioDeviceInfo { is_laptop_hint: true, ..devs_mute[1].clone() }],
            &split_lr,
            &amps,
            true,
        );
        assert!(makeup.is_some());
        let (_, _, db) = makeup.unwrap();
        assert!((8.0..=11.0).contains(&db), "Expected +9.5dB makeup, got {db}");

        // Solo test target must isolate strictly to the tested earbuds so saved BT (X1) never blocks it,
        // and newly connected default BT captures live system audio even before saving.
        let p20i = AudioDeviceInfo {
            id: "bt-p20i".into(),
            name: "Headphones (soundcore P20i)".into(),
            flow: "render".into(),
            is_bluetooth: true,
            is_default: true,
            state_bits: 1,
            ..Default::default()
        };
        let x1_saved = AudioDeviceInfo {
            id: "bt-x1".into(),
            name: "Headphones (X1)".into(),
            flow: "render".into(),
            is_bluetooth: true,
            is_default: false,
            state_bits: 1,
            ..Default::default()
        };
        let realtek = AudioDeviceInfo {
            id: "lap-1".into(),
            name: "Speakers (Realtek(R) Audio)".into(),
            flow: "render".into(),
            is_laptop_hint: true,
            state_bits: 1,
            ..Default::default()
        };
        let mut s_solo = AppSettings::default();
        s_solo.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "lap-1".into(),
                device_name: "Speakers (Realtek(R) Audio)".into(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLR,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: "bt-x1".into(),
                device_name: "Headphones (X1)".into(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::Subwoofer,
                output_bus: OutputBus::Both,
            },
        ];
        let devs_mix = vec![realtek, x1_saved, p20i];
        let (ep_live, _) = resolve_targets_from_settings(&s_solo, &devs_mix, "");
        assert_eq!(ep_live.cap_id, "bt-p20i", "Must capture newly-default BT system audio");
        let (_ep_solo, solo_targets) = resolve_targets_from_settings(&s_solo, &devs_mix, "bt-p20i");
        assert_eq!(solo_targets.len(), 1, "Solo test must NOT open other BT speakers");
        assert_eq!(solo_targets[0].device_id, "bt-p20i");
    }

    #[test]
    #[ignore]
    fn test_bt_first_0ms_ear_sync_mic_verify() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let (devs, _) = list_all_devices();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        let bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned();
        let (Some(lap), Some(bt)) = (lap, bt) else {
            println!("SKIP: need both laptop speaker and BT speaker active");
            return;
        };
        let en = create_enumerator().unwrap();
        let lap_c = open_low_latency_render_device(&en, &lap.id, "balanced", TARGET_SAMPLE_RATE, true).expect("lap");
        let mut mic = open_default_mic_capture(&en).expect("mic");
        unsafe {
            let _ = lap_c.client.Start();
            let _ = mic.client.Start();
        }
        let mut bt_out = SyncedEndpointOutput::new();
        bt_out.open_res(&en, &bt.id, "balanced", TARGET_SAMPLE_RATE).expect("bt");
        let max_lap_pad = max_render_pad_frames("balanced").clamp(lap_c.period_frames.max(64), lap_c.buf_frames);
        let lap_q_ms = max_lap_pad as f64 * 1000.0 / 48000.0;
        let bt_q_ms = bt_out.target_queue_ms();
        let cal_air_ms = 305.9_f64;
        // Exact engine delay math: BT sent at 0.0 ms; laptop delayed by (bt_q + bt_stream + cal_air) - (lap_q + lap_stream)!
        let lap_delay_ms = ((bt_q_ms + bt_out.reported_stream_ms() + cal_air_ms) - (lap_q_ms + lap_c.reported_stream_latency_ms)).clamp(0.0, 450.0);
        let lap_delay_s = lap_delay_ms * 48.0;
        println!("BT_FIRST_SYNC_TEST lap_q={lap_q_ms:.1}ms bt_q={bt_q_ms:.1}ms cal_air={cal_air_ms:.1}ms -> delay_lap={lap_delay_ms:.1}ms delay_bt=0.0ms");

        let make_chirp = |f0: f64, f1: f64, amp: f64| -> Vec<f32> {
            let n = 48000 * 45 / 1000;
            let mut v = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = i as f64 / n as f64;
                ph += 2.0 * PI * (f0 + (f1 - f0) * u) / 48000.0;
                v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * amp) as f32);
            }
            v
        };
        let bt_chirp = make_chirp(700.0, 2100.0, 0.85);
        let lap_chirp = make_chirp(2600.0, 5200.0, 0.70);
        let mut dl = FractionalDelayLine::new(MAX_DELAY_SAMPLES);
        let mut mic_buf = Vec::with_capacity(48000 * 8);
        let mut mic_raw = vec![0.0_f32; 8192];
        let mut lb = vec![0.0_f32; 4096];
        let mut bb = vec![0.0_f32; 4096];
        let fire_ts: [usize; 5] = [28800, 86400, 144000, 201600, 259200];
        let mut pos = 0usize;
        let t0 = Instant::now();
        while pos < 330000 && t0.elapsed() < Duration::from_secs(9) {
            drain_mic_mono_48k(&mut mic, &mut mic_raw, &mut mic_buf);
            let pad = unsafe { lap_c.client.GetCurrentPadding().unwrap_or(0) };
            let frames = max_lap_pad.saturating_sub(pad).min(lap_c.buf_frames.saturating_sub(pad)) as usize;
            if frames > 0 {
                if lb.len() < frames * 2 { lb.resize(frames * 4, 0.0); }
                if bb.len() < frames * 2 { bb.resize(frames * 4, 0.0); }
                for i in 0..frames {
                    let g = pos + i;
                    let mut lv = 0.0_f32;
                    let mut bv = 0.0_f32;
                    for &ft in &fire_ts {
                        if g >= ft && g < ft + lap_chirp.len() { lv = lap_chirp[g - ft]; }
                        if g >= ft && g < ft + bt_chirp.len() { bv = bt_chirp[g - ft]; }
                    }
                    let ld = dl.process(lv, lap_delay_s);
                    lb[i * 2] = 0.0; lb[i * 2 + 1] = ld;
                    bb[i * 2] = bv; bb[i * 2 + 1] = bv;
                }
                unsafe {
                    if let Ok(p) = lap_c.render.GetBuffer(frames as u32) {
                        if !p.is_null() {
                            ptr::copy_nonoverlapping(lb.as_ptr(), p as *mut f32, frames * 2);
                            let _ = lap_c.render.ReleaseBuffer(frames as u32, 0);
                        }
                    }
                }
                bt_out.push_and_drain(&bb, frames);
                pos += frames;
            } else {
                bt_out.service_if_low();
            }
            if let Some(ref ev) = lap_c.event { ev.wait(8); } else { thread::sleep(Duration::from_millis(2)); }
        }
        unsafe {
            let _ = lap_c.client.Stop();
            let _ = mic.client.Stop();
        }
        let (u, o, z) = (bt_out.diag_underruns, bt_out.diag_overruns, bt_out.diag_pad_zero);
        bt_out.close();

        let find_win = |buf: &[f32], sig: &[f32], lo: usize, hi: usize| -> Option<(f64, f64)> {
            let hi = hi.min(buf.len().saturating_sub(sig.len()));
            if lo >= hi { return None; }
            let mut best = (lo, 0.0_f64);
            let mut sum_sq = 0.0_f64;
            let mut cnt = 0usize;
            for i in (lo..hi).step_by(4) {
                let mut dot = 0.0_f64;
                for j in (0..sig.len()).step_by(2) { dot += (buf[i + j] as f64) * (sig[j] as f64); }
                let a = dot.abs();
                sum_sq += a * a;
                cnt += 1;
                if a > best.1 { best = (i, a); }
            }
            let rms = if cnt > 0 { (sum_sq / cnt as f64).sqrt() } else { 1e-6 };
            let snr = best.1 / rms.max(1e-6);
            if snr < 3.5 { return None; }
            Some((best.0 as f64 * 1000.0 / 48000.0, snr))
        };
        let mut errs = Vec::new();
        for (ri, &ft) in fire_ts.iter().enumerate() {
            // Both chirps should now land near ft + ~340ms (within +-30ms if synced!)
            let lo = ft.saturating_sub(4800);
            let hi = ft + 42000;
            let lh = find_win(&mic_buf, &lap_chirp, lo, hi);
            let bh = find_win(&mic_buf, &bt_chirp, lo, hi);
            match (lh, bh) {
                (Some((lm, lsnr)), Some((bm, bsnr))) => {
                    let err = bm - lm;
                    errs.push(err);
                    println!("SYNC_CHECK_R{}: lap={lm:.1}ms(snr={lsnr:.1}) bt={bm:.1}ms(snr={bsnr:.1}) ERR_BT_MINUS_LAP={err:+.1}ms", ri + 1);
                }
                _ => println!("SYNC_CHECK_R{}: INCOMPLETE lap={lh:?} bt={bh:?}", ri + 1),
            }
        }
        println!("SYNC_CHECK_HEALTH u={u} o={o} z={z} valid={}/5", errs.len());
        if !errs.is_empty() {
            let mean_err = errs.iter().sum::<f64>() / errs.len() as f64;
            println!("SYNC_CHECK_MEAN_ERR={mean_err:+.1}ms (0.0ms = perfect acoustic lock!)");
        }
    }

    #[test]
    #[ignore]
    fn test_live_loopback_bt_first_system_sync() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let orig_def = crate::core_audio::get_default_render_endpoint_id();
        struct RestoreDef(String);
        impl Drop for RestoreDef {
            fn drop(&mut self) {
                if !self.0.is_empty() {
                    let _ = crate::core_audio::set_default_render_endpoint(&self.0);
                }
            }
        }
        let _guard = RestoreDef(orig_def.clone());

        let (devs, _) = list_all_devices();
        let lap = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.is_laptop_hint && d.is_active()).cloned();
        let bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned();
        let (Some(lap), Some(bt)) = (lap, bt) else {
            println!("SKIP: need both lap and bt");
            return;
        };
        let mut s = AppSettings::default();
        s.device_configured = true;
        s.layout_profile = LayoutProfile::CombineAllMono;
        s.preferred_mode = "live".to_string();
        s.latency_mode = "balanced".to_string();
        s.auto_sync_enabled = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::MonoAll;
        s.calibrated_device_offsets_ms.insert(bt.id.clone(), 305.9);
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: lap.id.clone(),
                device_name: lap.name.clone(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: bt.id.clone(),
                device_name: bt.name.clone(),
                is_bluetooth: true,
                bt_mac: bt.bt_mac.clone(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
            },
        ];

        // Start from original Windows default (Speakers Realtek) and let AudioRouter automatically
        // route Windows system sound -> Headphones (X1) FIRST and delay Realtek to match!
        let _ = crate::core_audio::set_default_render_endpoint(&lap.id);
        thread::sleep(Duration::from_millis(200));

        let router = AudioRouter::new(s.clone());
        router.set_mode("live");
        router.start();
        for _ in 0..40 {
            let t = router.get_telemetry();
            if t.running && t.capture_device_name.contains("X1") { break; }
            thread::sleep(Duration::from_millis(80));
        }
        let auto_def = crate::core_audio::get_default_render_endpoint_id();
        println!("AUTO_SWITCHED_DEF={auto_def} is_bt={}", auto_def.eq_ignore_ascii_case(&bt.id));
        assert!(auto_def.eq_ignore_ascii_case(&bt.id), "AudioRouter must auto-switch Windows default to BT for CombineAllMono");

        let en = create_enumerator().unwrap();
        let def_render = open_low_latency_render_device(&en, &bt.id, "balanced", TARGET_SAMPLE_RATE, false).expect("open default bt render");
        let mut mic = open_default_mic_capture(&en).expect("mic");
        unsafe {
            let _ = def_render.client.Start();
            let _ = mic.client.Start();
        }
        let chirp = build_sync_chirp();
        let mut mic_raw = vec![0.0_f32; 8192];
        let mut mic_bt_only = Vec::new();
        let mut mic_both = Vec::new();
        let max_bt_pad = bt_master_pad_frames("balanced", def_render.period_frames, def_render.buf_frames, def_render.dev_sr);
        let mut bt_resamp = MasterResampler::new(def_render.dev_sr);
        let mut b48 = vec![0.0_f32; 4096];

        let mut push_chirp_phase = |mic_out: &mut Vec<f32>| -> EngineTelemetry {
            unsafe {
                let _ = mic.client.Stop();
                let _ = mic.client.Reset();
                let _ = mic.client.Start();
            }
            let mut pos = 0usize;
            let fire_at = 24000usize; // 0.5s
            let mut tel_peak = EngineTelemetry::default();
            let t0 = Instant::now();
            while pos < 86400 && t0.elapsed() < Duration::from_millis(2400) {
                drain_mic_mono_48k(&mut mic, &mut mic_raw, mic_out);
                let pad = unsafe { def_render.client.GetCurrentPadding().unwrap_or(0) };
                let w_dev = max_bt_pad.min(def_render.buf_frames).saturating_sub(pad) as usize;
                let n48 = if bt_resamp.needs_resample() { bt_resamp.src_frames_for_dev(w_dev) } else { w_dev };
                if n48 > 0 {
                    if b48.len() < n48 * 2 { b48.resize(n48 * 4, 0.0); }
                    for i in 0..n48 {
                        let g = pos + i;
                        let v = if g >= fire_at && g < fire_at + chirp.len() { chirp[g - fire_at] * 0.80 } else { 0.0 };
                        b48[i * 2] = v; b48[i * 2 + 1] = v;
                    }
                    pos += n48;
                    unsafe {
                        if bt_resamp.needs_resample() {
                            bt_resamp.push_48k(&b48, n48);
                            let sl = bt_resamp.take_dev_slice(w_dev);
                            let cnt = sl.len() / 2;
                            if cnt > 0 {
                                if let Ok(p) = def_render.render.GetBuffer(cnt as u32) {
                                    if !p.is_null() {
                                        ptr::copy_nonoverlapping(sl.as_ptr(), p as *mut f32, cnt * 2);
                                        let _ = def_render.render.ReleaseBuffer(cnt as u32, 0);
                                    }
                                }
                                bt_resamp.consume_dev(cnt);
                            }
                        } else if let Ok(p) = def_render.render.GetBuffer(n48 as u32) {
                            if !p.is_null() {
                                ptr::copy_nonoverlapping(b48.as_ptr(), p as *mut f32, n48 * 2);
                                let _ = def_render.render.ReleaseBuffer(n48 as u32, 0);
                            }
                        }
                    }
                }
                let t = router.get_telemetry();
                if t.in_left > tel_peak.in_left { tel_peak = t; }
                thread::sleep(Duration::from_millis(4));
            }
            tel_peak
        };

        let mut mic_unsync = Vec::new();
        // Pass 1: Mute laptop in CenterStage -> measure pure Windows-default BT arrival
        s.mute_external = true; s.mute_laptop = true;
        router.update_settings(s.clone());
        thread::sleep(Duration::from_millis(450));
        let tel_p1 = push_chirp_phase(&mut mic_bt_only);

        // Pass 2: Unmute laptop WITH auto_sync -> BT (Windows default) + Delayed Laptop (CenterStage Live loopback)!
        s.mute_external = false; s.mute_laptop = false; s.auto_sync_enabled = true;
        router.update_settings(s.clone());
        thread::sleep(Duration::from_millis(550));
        let tel_p2 = push_chirp_phase(&mut mic_both);

        // Pass 3: Unmute laptop WITHOUT auto_sync -> confirms early-laptop echo ~300ms earlier when unaligned!
        s.auto_sync_enabled = false;
        router.update_settings(s.clone());
        thread::sleep(Duration::from_millis(550));
        let _ = push_chirp_phase(&mut mic_unsync);

        let tel = router.get_telemetry();
        println!("LIVE_BT_FIRST_TEL mode={} cap={} note={} floor={:.1}ms align={:.1}ms lap_delay={:.1}ms in_p1={:.4} in_p2={:.4} lap_p2={:.4} drift={:+.1}ppm",
            tel_p2.mode, tel_p2.capture_device_name, tel_p2.sync_note, tel_p2.min_floor_delay_ms, tel_p2.active_align_delay_ms, tel_p2.applied_delay_center_ms,
            tel_p1.in_left, tel_p2.in_left, tel_p2.lap_left, tel.drift_ppm);

        unsafe {
            let _ = def_render.client.Stop();
            let _ = mic.client.Stop();
        }
        router.stop();
        thread::sleep(Duration::from_millis(180));
        let restored_def = crate::core_audio::get_default_render_endpoint_id();
        println!("RESTORED_DEF_ON_STOP={restored_def} matches_lap={}", restored_def.eq_ignore_ascii_case(&lap.id));
        assert!(restored_def.eq_ignore_ascii_case(&lap.id), "router.stop() must restore previous Windows default!");

        // Analyze top correlation peaks (with SNR above floor) in all 3 passes!
        let top_peaks = |buf: &[f32]| -> Vec<(f64, f64, f64)> {
            let n = buf.len().saturating_sub(chirp.len());
            if n < 100 { return vec![]; }
            let mut env = vec![0.0_f64; n];
            let mut sum_sq = 0.0_f64;
            let mut cnt = 0usize;
            for i in (0..n).step_by(4) {
                let mut dot = 0.0_f64;
                for j in (0..chirp.len()).step_by(2) { dot += (buf[i + j] as f64) * (chirp[j] as f64); }
                let a = dot.abs();
                env[i] = a;
                sum_sq += a * a;
                cnt += 1;
            }
            let rms = if cnt > 0 { (sum_sq / cnt as f64).sqrt() } else { 1e-6 };
            let max_v = env.iter().cloned().fold(0.0_f64, f64::max);
            let mut found = Vec::new();
            let mut mask = env;
            for _ in 0..3 {
                let (idx, val) = mask.iter().enumerate().fold((0usize, 0.0_f64), |a, (i, &v)| if v > a.1 { (i, v) } else { a });
                let snr = val / rms.max(1e-6);
                if snr < 3.5 || val < max_v * 0.25 { break; }
                found.push(((idx as f64 * 1000.0 / 48000.0 * 10.0).round() / 10.0, (val * 100.0).round() / 100.0, (snr * 10.0).round() / 10.0));
                let lo = idx.saturating_sub(1440); // suppress +-30ms around found peak
                let hi = (idx + 1440).min(mask.len());
                mask[lo..hi].fill(0.0);
            }
            found
        };
        let p_bt = top_peaks(&mic_bt_only);
        let p_both = top_peaks(&mic_both);
        let p_unsync = top_peaks(&mic_unsync);
        println!("LIVE_BT_ONLY_PEAKS={p_bt:?}");
        println!("LIVE_BOTH_SYNCED_PEAKS={p_both:?}");
        println!("LIVE_BOTH_UNSYNCED_PEAKS={p_unsync:?}");
    }

    #[test]
    fn test_virtual_bridge_detection_prefers_vbcable_and_skips_steam_oculus() {
        let steam = AudioDeviceInfo {
            id: "steam-in".to_string(),
            name: "Steam Streaming Speakers".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };
        let oculus = AudioDeviceInfo {
            id: "oculus-in".to_string(),
            name: "Oculus Virtual Audio Device".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };
        let vm = AudioDeviceInfo {
            id: "vm-in".to_string(),
            name: "Voicemeeter Input (VB-Audio Voicemeeter VAIO)".to_string(),
            flow: "render".to_string(),
            channels: 8,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };
        let cable_16ch = AudioDeviceInfo {
            id: "cable-16ch".to_string(),
            name: "CABLE In 16ch (VB-Audio Virtual Cable)".to_string(),
            flow: "render".to_string(),
            channels: 16,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };
        let cable_in = AudioDeviceInfo {
            id: "cable-in".to_string(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_string(),
            flow: "render".to_string(),
            channels: 6,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };
        let cable_out = AudioDeviceInfo {
            id: "cable-out".to_string(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_string(),
            flow: "capture".to_string(),
            channels: 6,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };
        assert!(detect_virtual_bridge_cable(&[steam.clone(), oculus.clone()]).is_none());
        let found = detect_virtual_bridge_cable(&[steam, oculus, vm, cable_16ch, cable_in, cable_out])
            .expect("should detect VB-Audio Virtual Cable");
        assert_eq!(found.render_id, "cable-in");
        assert_eq!(found.capture_id, "cable-out");
        assert_eq!(found.driver_label, "VB-Audio Virtual Cable");
        assert_eq!(found.render_channels, 6);
    }

    #[test]
    fn test_virtual_master_routing_off_on_and_missing_fallback() {
        let lap = AudioDeviceInfo {
            id: "{0.0.0.00000000}.{lap}".to_string(),
            name: "Speakers (Realtek(R) Audio)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            is_laptop_hint: true,
            is_default: true,
            ..Default::default()
        };
        let bt1 = AudioDeviceInfo {
            id: "{0.0.0.00000000}.{bt1}".to_string(),
            name: "Headphones (X1)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            is_bluetooth: true,
            bt_profile: "A2DP Stereo".to_string(),
            ..Default::default()
        };
        let bt2 = AudioDeviceInfo {
            id: "{0.0.0.00000000}.{bt2}".to_string(),
            name: "Headphones (BT SPEAKER)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            is_bluetooth: true,
            bt_profile: "A2DP Stereo".to_string(),
            ..Default::default()
        };
        let cable_in = AudioDeviceInfo {
            id: "{0.0.0.00000000}.{vbc}".to_string(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_string(),
            flow: "render".to_string(),
            channels: 6,
            sample_rate: 48000,
            bits_per_sample: 32,
            ..Default::default()
        };

        let mut s = AppSettings::default();
        s.device_configured = true;
        s.layout_profile = LayoutProfile::CombineAllMono;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: bt1.id.clone(),
                device_name: bt1.name.clone(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: bt2.id.clone(),
                device_name: bt2.name.clone(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
            },
        ];

        // Case 1: OFF -> normal zero-driver loopback ignores CABLE Input even if installed
        let devs_with_cable = vec![lap.clone(), bt1.clone(), bt2.clone(), cable_in.clone()];
        let (ep_off, tg_off) = resolve_targets_from_settings(&s, &devs_with_cable, "");
        assert!(ep_off.virtual_bridge_installed);
        assert!(!ep_off.virtual_bridge_active);
        assert_ne!(ep_off.cap_id, cable_in.id);
        assert!(!tg_off.iter().any(|t| t.device_id == cable_in.id));

        // Case 2: ON -> routes capture from CABLE Input while keeping Laptop + BT1 + BT2 active
        s.virtual_master_output = true;
        let (ep_on, tg_on) = resolve_targets_from_settings(&s, &devs_with_cable, "");
        assert!(ep_on.virtual_bridge_active);
        assert_eq!(ep_on.cap_id, cable_in.id);
        assert!(ep_on.virtual_bridge_warning.is_empty());
        assert_eq!(tg_on.len(), 3, "Laptop + BT1 + BT2 must all stay active render targets");
        assert!(!tg_on.iter().any(|t| t.device_id == cable_in.id));

        // Case 3: ON without virtual cable installed -> clean fallback to physical speakers + warning
        let devs_no_cable = vec![lap.clone(), bt1, bt2];
        let (ep_miss, tg_miss) = resolve_targets_from_settings(&s, &devs_no_cable, "");
        assert!(!ep_miss.virtual_bridge_installed);
        assert!(!ep_miss.virtual_bridge_active);
        assert!(!ep_miss.virtual_bridge_warning.is_empty());
        assert_eq!(tg_miss.len(), 3);
    }

    #[test]
    fn discrete_test_channel_isolates_single_bt_and_supports_mono_all() {
        let mk = |id: &str, name: &str, is_bt: bool, role: SpeakerRole, bus: OutputBus| ResolvedSpeakerTarget {
            device_id: id.to_string(),
            device_name: name.to_string(),
            is_bluetooth: is_bt,
            role,
            output_bus: bus,
        };
        let all = vec![
            mk("bt1", "realme Buds T110", true, SpeakerRole::FrontLR, OutputBus::Both),
            mk("lap", "Speakers (Realtek(R) Audio)", false, SpeakerRole::Center, OutputBus::Both),
            mk("bt3", "X1", true, SpeakerRole::RearLeft, OutputBus::Both),
            mk("bt2", "soundcore P20i", true, SpeakerRole::RearRight, OutputBus::Both),
        ];

        let fl = filter_targets_for_discrete_test_channel(&all, true, "fl");
        assert_eq!(fl.len(), 1);
        assert_eq!(fl[0].device_id, "bt1");

        let fc = filter_targets_for_discrete_test_channel(&all, true, "fc");
        assert_eq!(fc.len(), 1);
        assert_eq!(fc[0].device_id, "lap");

        let sl = filter_targets_for_discrete_test_channel(&all, true, "sl");
        assert_eq!(sl.len(), 1);
        assert_eq!(sl[0].device_id, "bt3");

        let sync_all = filter_targets_for_discrete_test_channel(&all, true, "sync");
        assert_eq!(sync_all.len(), 4);

        let idle_none = filter_targets_for_discrete_test_channel(&all, false, "none");
        assert_eq!(idle_none.len(), 4);

        let mono_all = vec![mk("bt1", "realme Buds T110", true, SpeakerRole::MonoAll, OutputBus::Both)];
        let mono_fl = filter_targets_for_discrete_test_channel(&mono_all, true, "fl");
        assert_eq!(mono_fl.len(), 1);
    }

    #[test]
    fn phase2_latency_extraction_rejects_early_bleed_and_noisy_outliers() {
        let mk = |f0: f64, f1: f64, amp: f64| -> Vec<f32> {
            let n = (TARGET_SAMPLE_RATE as usize) * 45 / 1000;
            let mut v = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = i as f64 / n as f64;
                ph += 2.0 * PI * (f0 + (f1 - f0) * u) / (TARGET_SAMPLE_RATE as f64);
                v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * amp) as f32);
            }
            v
        };
        let bt_chirp = mk(700.0, 2100.0, 0.85);
        let lap_chirp = mk(2600.0, 5200.0, 0.85);
        let fire_ts: [usize; 5] = [24000, 81600, 139200, 196800, 254400];
        let mut mic = vec![0.0_f32; 320000];

        let lap_off = 960usize; // 20 ms wired delay
        let bt_off_true = 15840usize; // 330 ms later => diff = 310 ms
        for (ri, &ft) in fire_ts.iter().enumerate() {
            let l_idx = ft + lap_off;
            for j in 0..lap_chirp.len() {
                mic[l_idx + j] += lap_chirp[j] * 0.5;
            }
            // Inject an early 25 ms acoustic bleed right after lap on ALL rounds (must be ignored!)
            let bleed_idx = l_idx + 1200;
            for j in 0..bt_chirp.len() {
                mic[bleed_idx + j] += bt_chirp[j] * 0.45;
            }
            // True BT chirp on rounds 0, 1, 3, 4; corrupt outlier on round 2
            let bt_delay = if ri == 2 { 5500usize } else { bt_off_true };
            let b_idx = l_idx + bt_delay;
            for j in 0..bt_chirp.len() {
                mic[b_idx + j] += bt_chirp[j] * 0.35;
            }
        }

        // wired_q=14 + wired_stream=4 - bt_q=68 - bt_stream=10 = -60 => true extra = 330 - 60 = 270.0 ms
        let (rounds, diffs, verified) = AudioRouter::extract_verified_bt_latency_rounds(
            &mic,
            &lap_chirp,
            &bt_chirp,
            &fire_ts,
            "X1",
            false,
            14.0,
            4.0,
            68.0,
            10.0,
        );
        assert_eq!(rounds.len(), 5);
        assert_eq!(diffs.len(), 4);
        let (mean_ex, spread, cnt) = verified.expect("should reject bleed & outlier and verify clean BT cluster");
        assert_eq!(cnt, 4);
        assert!(spread <= 2.0, "expected <2ms spread, got {spread}");
        assert!((mean_ex - 270.0).abs() <= 2.0, "expected ~270ms, got {mean_ex}");

        // Quiet noisy mic with only early <55ms bleeds -> must refuse to emit bogus offset
        let mut bad_mic = vec![0.0_f32; 320000];
        for &ft in &fire_ts {
            let l_idx = ft + lap_off;
            for j in 0..lap_chirp.len() {
                bad_mic[l_idx + j] += lap_chirp[j] * 0.4;
            }
            let early_bt = l_idx + 3800; // 79ms diff -> extra = 79 - 60 = 19ms (<55ms)
            for j in 0..bt_chirp.len() {
                bad_mic[early_bt + j] += bt_chirp[j] * 0.3;
            }
        }
        let (_, _, bad_ver) = AudioRouter::extract_verified_bt_latency_rounds(
            &bad_mic,
            &lap_chirp,
            &bt_chirp,
            &fire_ts,
            "X1",
            false,
            14.0,
            4.0,
            68.0,
            10.0,
        );
        assert!(bad_ver.is_none(), "must reject <55ms BT calibration artifact");
    }

    #[test]
    fn bt_first_live_default_target_picks_slowest_calibrated_bt_including_bt_only_pairs() {
        let mut s = AppSettings::default();
        s.calibrated_device_offsets_ms.insert("bt-earbuds".to_string(), 195.0);
        s.calibrated_device_offsets_ms.insert("bt-x1".to_string(), 305.9);

        // Even when faster earbuds appear BEFORE slow X1, slowest BT (X1) must win (with Laptop)
        let with_lap = vec![
            ResolvedSpeakerTarget {
                device_id: "lap-1".into(),
                device_name: "Realtek".into(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
                is_bluetooth: false,
            },
            ResolvedSpeakerTarget {
                device_id: "bt-earbuds".into(),
                device_name: "realme Buds T110".into(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
                is_bluetooth: true,
            },
            ResolvedSpeakerTarget {
                device_id: "bt-x1".into(),
                device_name: "Headphones (X1)".into(),
                role: SpeakerRole::MonoAll,
                output_bus: OutputBus::Both,
                is_bluetooth: true,
            },
        ];
        assert_eq!(bt_first_live_default_target(&s, &with_lap).as_deref(), Some("bt-x1"));

        // Also when ONLY 2 Bluetooth speakers exist (no laptop/wired speaker), X1 (slowest) must still be picked!
        let bt_only_pair = vec![with_lap[1].clone(), with_lap[2].clone()];
        assert_eq!(bt_first_live_default_target(&s, &bt_only_pair).as_deref(), Some("bt-x1"));
    }

    #[test]
    fn adaptive_test_plan_scales_with_channel_count_and_multi_bt() {
        let wired_2ch = compute_adaptive_test_plan(2, 0, 1);
        assert_eq!(wired_2ch.max_rounds_per_bt, 0);
        assert!(wired_2ch.estimated_total_sec < 10.0);

        let one_bt_2ch = compute_adaptive_test_plan(2, 1, 0);
        assert_eq!(one_bt_2ch.max_rounds_per_bt, 5);
        assert!(one_bt_2ch.estimated_total_sec <= 16.0);

        let surround_3bt = compute_adaptive_test_plan(7, 3, 1);
        assert_eq!(surround_3bt.max_rounds_per_bt, 5);
        assert!(surround_3bt.estimated_total_sec >= 30.0);
        assert!(surround_3bt.estimated_total_sec <= 45.0);
    }

    #[test]
    #[ignore = "Requires live 5-speaker Dolby 5.1 hardware (Realtek Headphones + Speakers + BT SPEAKER + 2x X1)"]
    fn test_live_user_51_dolby_all_5_speakers_and_subwoofer() {
        let _com = ComGuard::enter();
        let (devs, _) = list_all_devices();
        let headphones = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.name.contains("Headphones (Realtek") && d.is_active()).cloned();
        let speakers = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.name.contains("Speakers (Realtek") && d.is_active()).cloned();
        let sub_bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("BT SPEAKER")).cloned();
        let rl_bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("2- X1")).cloned();
        let rr_bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.ends_with("(X1)")).cloned();

        println!("HW_51_ENDPOINTS hp={:?} spk={:?} sub={:?} rl={:?} rr={:?}",
            headphones.as_ref().map(|d| (&d.name, d.win_volume_pct, d.win_muted)),
            speakers.as_ref().map(|d| (&d.name, d.win_volume_pct, d.win_muted)),
            sub_bt.as_ref().map(|d| (&d.name, d.win_volume_pct, d.win_muted)),
            rl_bt.as_ref().map(|d| (&d.name, d.win_volume_pct, d.win_muted)),
            rr_bt.as_ref().map(|d| (&d.name, d.win_volume_pct, d.win_muted)),
        );
        let (Some(hp), Some(spk), Some(sub), Some(rl), Some(rr)) = (headphones, speakers, sub_bt, rl_bt, rr_bt) else {
            panic!("Missing one of the 5 speakers!");
        };

        let mut s = AppSettings::default();
        s.device_configured = true;
        s.seen_instruction_screen = true;
        s.layout_profile = LayoutProfile::Surround51;
        s.preferred_speaker_count = 5;
        s.strict_sub_only = true;
        s.strict_isolation_v1 = true;
        s.allow_multi_bt = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.enable_rear = true;
        s.enable_woofer = true;
        s.woofer_crossover_hz = 88.0;
        s.woofer_gain_db = 4.0;
        s.external_gain_db = 0.0;
        s.front_right_gain_db = 0.0;
        s.center_gain_db = 0.0;
        s.rear_gain_db = 0.0;
        s.rear_right_gain_db = 0.0;
        s.master_volume = 1.0;
        s.external_device_id = hp.id.clone();
        s.center_device_id = spk.id.clone();
        s.rear_device_id = rl.id.clone();
        s.rear_right_device_id = rr.id.clone();
        s.woofer_device_id = sub.id.clone();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick { device_id: hp.id.clone(), device_name: hp.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontLeft, output_bus: OutputBus::Left },
            ConfiguredSpeakerPick { device_id: hp.id.clone(), device_name: hp.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontRight, output_bus: OutputBus::Right },
            ConfiguredSpeakerPick { device_id: spk.id.clone(), device_name: spk.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::Center, output_bus: OutputBus::Both },
            ConfiguredSpeakerPick { device_id: sub.id.clone(), device_name: sub.name.clone(), is_bluetooth: true, bt_mac: sub.bt_mac.clone(), role: SpeakerRole::Subwoofer, output_bus: OutputBus::Both },
            ConfiguredSpeakerPick { device_id: rl.id.clone(), device_name: rl.name.clone(), is_bluetooth: true, bt_mac: rl.bt_mac.clone(), role: SpeakerRole::RearLeft, output_bus: OutputBus::Both },
            ConfiguredSpeakerPick { device_id: rr.id.clone(), device_name: rr.name.clone(), is_bluetooth: true, bt_mac: rr.bt_mac.clone(), role: SpeakerRole::RearRight, output_bus: OutputBus::Both },
        ];
        s.calibrated_device_offsets_ms.insert(sub.id.clone(), 287.9);
        s.calibrated_device_offsets_ms.insert(rl.id.clone(), 278.5);
        s.calibrated_device_offsets_ms.insert(rr.id.clone(), 279.7);

        let router = AudioRouter::new(s);
        router.set_mode("test");
        router.start();
        for _ in 0..40 {
            let t = router.get_telemetry();
            if t.running && !t.active_speakers.is_empty() { break; }
            thread::sleep(Duration::from_millis(80));
        }
        thread::sleep(Duration::from_millis(450));
        let t_init = router.get_telemetry();
        println!("HW_51_INIT active_count={} err={:?} blocked={:?}", t_init.active_speakers.len(), t_init.error, t_init.adapter_blocked_bt_ids);
        for sp in &t_init.active_speakers {
            println!("  SLOT: {} role={:?} bus={:?} bt={} path={:.1}ms delay={:.1}ms drift={:+.1}ppm",
                sp.device_name, sp.role, sp.output_bus, sp.is_bluetooth, sp.path_latency_ms, sp.applied_delay_ms, sp.drift_ppm);
        }

        let en = create_enumerator().unwrap();
        let hp_m = meter_service(&get_device_by_id(&en, &hp.id).unwrap()).unwrap();
        let spk_m = meter_service(&get_device_by_id(&en, &spk.id).unwrap()).unwrap();
        let sub_m = meter_service(&get_device_by_id(&en, &sub.id).unwrap()).unwrap();
        let rl_m = meter_service(&get_device_by_id(&en, &rl.id).unwrap()).unwrap();
        let rr_m = meter_service(&get_device_by_id(&en, &rr.id).unwrap()).unwrap();
        let hp_lb = crate::core_audio::open_loopback_capture(&en, &hp.id);
        let spk_lb = crate::core_audio::open_loopback_capture(&en, &spk.id);
        let sub_lb = crate::core_audio::open_loopback_capture(&en, &sub.id);
        for lb in [&hp_lb, &spk_lb, &sub_lb].into_iter().flatten() {
            unsafe { let _ = lb.client.Start(); }
        }
        let drain_lb_lr = |lb_opt: &Option<crate::core_audio::OpenedCaptureClient>, clear_only: bool| -> [f32; 2] {
            let Some(lb) = lb_opt else { return [0.0, 0.0]; };
            let mut pk = [0.0_f32; 2];
            unsafe {
                while let Ok(pkt) = lb.capture.GetNextPacketSize() {
                    if pkt == 0 { break; }
                    let mut ptr_u8: *mut u8 = ptr::null_mut();
                    let mut fr = 0u32;
                    let mut flags = 0u32;
                    if lb.capture.GetBuffer(&mut ptr_u8, &mut fr, &mut flags, None, None).is_err() {
                        break;
                    }
                    if !clear_only && fr > 0 && !ptr_u8.is_null() && (flags & 0x2) == 0 && lb.is_float {
                        let sl = std::slice::from_raw_parts(ptr_u8 as *const f32, (fr as usize) * lb.channels);
                        for f in sl.chunks_exact(lb.channels) {
                            let l = f[0].abs();
                            let r = if lb.channels > 1 { f[1].abs() } else { l };
                            if l > pk[0] { pk[0] = l; }
                            if r > pk[1] { pk[1] = r; }
                        }
                    }
                    let _ = lb.capture.ReleaseBuffer(fr);
                }
            }
            pk
        };
        let clear_all_lb = || {
            drain_lb_lr(&hp_lb, true);
            drain_lb_lr(&spk_lb, true);
            drain_lb_lr(&sub_lb, true);
        };
        let to_db = |x: f32| -> f64 { if x <= 1e-6 { -120.0 } else { 20.0 * (x as f64).log10() } };
        let sample_all = |ms_dur: u64| -> ([f32; 6], [f32; 4], EngineTelemetry) {
            clear_all_lb();
            let start = Instant::now();
            let mut pk = [0.0_f32; 6]; // [FL, FR, FC, SUB, RL, RR]
            let mut lb_pk = [0.0_f32; 4]; // [HP_L, HP_R, SPK_MAX, SUB_MAX]
            while start.elapsed() < Duration::from_millis(ms_dur) {
                unsafe {
                    let mut lr = [0.0_f32; 2];
                    if hp_m.GetChannelsPeakValues(&mut lr).is_ok() {
                        pk[0] = pk[0].max(lr[0]);
                        pk[1] = pk[1].max(lr[1]);
                    }
                    pk[2] = pk[2].max(spk_m.GetPeakValue().unwrap_or(0.0));
                    pk[3] = pk[3].max(sub_m.GetPeakValue().unwrap_or(0.0));
                    pk[4] = pk[4].max(rl_m.GetPeakValue().unwrap_or(0.0));
                    pk[5] = pk[5].max(rr_m.GetPeakValue().unwrap_or(0.0));
                }
                let h = drain_lb_lr(&hp_lb, false);
                let sp = drain_lb_lr(&spk_lb, false);
                let sb = drain_lb_lr(&sub_lb, false);
                lb_pk[0] = lb_pk[0].max(h[0]);
                lb_pk[1] = lb_pk[1].max(h[1]);
                lb_pk[2] = lb_pk[2].max(sp[0].max(sp[1]));
                lb_pk[3] = lb_pk[3].max(sb[0].max(sb[1]));
                thread::sleep(Duration::from_millis(12));
            }
            (pk, lb_pk, router.get_telemetry())
        };

        // 1. Test & Sync discrete pads including LFE subwoofer pad
        let settle_pause = |router: &AudioRouter| {
            router.control_media("pause", 0.0);
            thread::sleep(Duration::from_millis(1200));
        };
        let mut pad_results = Vec::new();
        for &(pad, expected_idx) in &[("fl", 0usize), ("fr", 1), ("fc", 2), ("lfe", 3), ("sl", 4), ("sr", 5)] {
            router.set_tester(true, pad, 0.0, 0.45);
            thread::sleep(Duration::from_millis(700));
            let (pk, lb_pk, t) = sample_all(550);
            println!(
                "PAD_{:3} hw=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}] lb=[{:5.1},{:5.1},{:5.1},{:5.1}] tel=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}] target={:5.1}",
                pad,
                to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]), to_db(pk[5]),
                to_db(lb_pk[0]), to_db(lb_pk[1]), to_db(lb_pk[2]), to_db(lb_pk[3]),
                to_db(t.ext_left as f32), to_db(t.ext_right as f32), to_db(t.lap_left as f32),
                to_db(t.woofer_level as f32), to_db(t.rear_left as f32), to_db(t.rear_right as f32),
                to_db(pk[expected_idx])
            );
            assert!(to_db(pk[expected_idx]) > -16.0, "Pad {pad} target too quiet: {:.1} dB", to_db(pk[expected_idx]));
            let tel_arr = [t.ext_left, t.ext_right, t.lap_left, t.woofer_level, t.rear_left, t.rear_right];
            for idx in 0..6 {
                if idx != expected_idx {
                    assert!(to_db(tel_arr[idx] as f32) < -60.0, "Pad {pad} telemetry leaked into ch {idx}: {:.1} dB", to_db(tel_arr[idx] as f32));
                }
            }
            pad_results.push((pad, pk[expected_idx]));
            router.set_tester(false, "none", 0.0, 0.45);
            thread::sleep(Duration::from_millis(950));
        }

        // 2. Discrete 5.1 WAV cues in Cinema 5.1 Media mode (including LFE 60Hz boom vs LFE accidental 1kHz voice!)
        let wav = std::env::temp_dir().join("cs_hw51_dolby_diag.wav");
        let n = 48000 * 2;
        for &(label, ch_idx, freq, expected_idx) in &[
            ("51_FL", 0usize, 440.0_f64, 0usize),
            ("51_FR", 1, 659.25, 1),
            ("51_FC", 2, 523.25, 2),
            ("51_LFE_60HZ", 3, 60.0, 3),
            ("51_LFE_1KHZ_BLOCKED", 3, 1000.0, 3),
            ("51_RL", 4, 392.0, 4),
            ("51_RR", 5, 493.88, 5),
        ] {
            let mut pcm = vec![0.0_f32; n * 6];
            for i in 0..n {
                pcm[i * 6 + ch_idx] = 0.28 * ((2.0 * PI * freq * (i as f64) / 48000.0).sin() as f32);
            }
            write_test_multichannel_wav(&wav, 6, 0x60F, &pcm);
            let ms = router.load_media(&wav.to_string_lossy());
            assert!(ms.loaded, "load failed: {}", ms.error);
            router.control_media("volume", 0.55);
            router.control_media("play", 0.0);
            thread::sleep(Duration::from_millis(750));
            let (pk, lb_pk, t) = sample_all(650);
            println!(
                "{:20} hw=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}] lb=[{:5.1},{:5.1},{:5.1},{:5.1}] tel=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}] slot={}",
                label,
                to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]), to_db(pk[5]),
                to_db(lb_pk[0]), to_db(lb_pk[1]), to_db(lb_pk[2]), to_db(lb_pk[3]),
                to_db(t.ext_left as f32), to_db(t.ext_right as f32), to_db(t.lap_left as f32),
                to_db(t.woofer_level as f32), to_db(t.rear_left as f32), to_db(t.rear_right as f32),
                expected_idx
            );
            let tel_arr = [t.ext_left, t.ext_right, t.lap_left, t.woofer_level, t.rear_left, t.rear_right];
            if label == "51_LFE_1KHZ_BLOCKED" {
                assert!(to_db(pk[3]) < -65.0 && to_db(tel_arr[3] as f32) < -65.0, "1kHz must stay blocked on LFE subwoofer!");
            } else {
                assert!(to_db(pk[expected_idx]) > -25.0, "{label} hardware target quiet: {:.1} dB", to_db(pk[expected_idx]));
                assert!(to_db(tel_arr[expected_idx] as f32) > -28.0, "{label} telemetry target quiet: {:.1} dB", to_db(tel_arr[expected_idx] as f32));
                for idx in 0..6 {
                    if idx != expected_idx {
                        assert!(to_db(tel_arr[idx] as f32) < -60.0, "{label} bled into telemetry ch {idx}: {:.1} dB", to_db(tel_arr[idx] as f32));
                    }
                }
            }
            settle_pause(&router);
        }

        // 3. Stereo 2ch Cinema 5.1 cues: loud 60Hz boom vs quiet 58Hz boom vs 400Hz + 145Hz voice (must block subwoofer!)
        for &(label, freq, amp) in &[
            ("2CH_BOOM_60HZ_LOUD", 60.0_f64, 0.35_f32),
            ("2CH_BOOM_58HZ_QUIET", 58.0, 0.06),
            ("2CH_VOICE_400HZ", 400.0, 0.35),
            ("2CH_VOICE_145HZ", 145.0, 0.35),
        ] {
            let mut pcm = vec![0.0_f32; n * 2];
            for i in 0..n {
                let s0 = amp * ((2.0 * PI * freq * (i as f64) / 48000.0).sin() as f32);
                pcm[i * 2] = s0;
                pcm[i * 2 + 1] = s0;
            }
            write_test_multichannel_wav(&wav, 2, 0x3, &pcm);
            let _ = router.load_media(&wav.to_string_lossy());
            router.control_media("volume", 0.65);
            router.control_media("play", 0.0);
            thread::sleep(Duration::from_millis(750));
            let (pk, lb_pk, t) = sample_all(650);
            println!(
                "{:20} hw=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}] lb=[{:5.1},{:5.1},{:5.1},{:5.1}] tel=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}]",
                label,
                to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]), to_db(pk[5]),
                to_db(lb_pk[0]), to_db(lb_pk[1]), to_db(lb_pk[2]), to_db(lb_pk[3]),
                to_db(t.ext_left as f32), to_db(t.ext_right as f32), to_db(t.lap_left as f32),
                to_db(t.woofer_level as f32), to_db(t.rear_left as f32), to_db(t.rear_right as f32),
            );
            if label.contains("BOOM") {
                assert!(to_db(pk[3]) > -22.0 && to_db(t.woofer_level as f32) > -24.0, "{label} subwoofer too quiet: hw={:.1} tel={:.1}", to_db(pk[3]), to_db(t.woofer_level as f32));
            } else {
                assert!(to_db(pk[3]) < -65.0 && to_db(t.woofer_level as f32) < -65.0, "{label} leaked vocals/voice onto subwoofer: hw={:.1} tel={:.1}", to_db(pk[3]), to_db(t.woofer_level as f32));
            }
            settle_pause(&router);
        }

        // 4. Real 6-channel AC3 5.1 MKV decoded through FFmpeg MediaDecoder
        let mkv = r"C:\Users\JeyK\.gemini\antigravity\brain\de6cb728-2e62-44eb-917e-1dbc5667b571\scratch\dolby51_test.mkv";
        if std::path::Path::new(mkv).exists() {
            let ms = router.load_media(mkv);
            assert!(ms.loaded && ms.channels == 6, "MKV 5.1 load failed: loaded={} ch={} err={}", ms.loaded, ms.channels, ms.error);
            router.control_media("volume", 0.70);
            router.control_media("play", 0.0);
            for sec_idx in 0..6 {
                thread::sleep(Duration::from_millis(250));
                let (pk, lb_pk, t) = sample_all(650);
                println!(
                    "MKV51_SEC_{} hw=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}] lb=[{:5.1},{:5.1},{:5.1},{:5.1}] tel=[{:5.1},{:5.1},{:5.1},{:5.1},{:5.1},{:5.1}]",
                    sec_idx,
                    to_db(pk[0]), to_db(pk[1]), to_db(pk[2]), to_db(pk[3]), to_db(pk[4]), to_db(pk[5]),
                    to_db(lb_pk[0]), to_db(lb_pk[1]), to_db(lb_pk[2]), to_db(lb_pk[3]),
                    to_db(t.ext_left as f32), to_db(t.ext_right as f32), to_db(t.lap_left as f32),
                    to_db(t.woofer_level as f32), to_db(t.rear_left as f32), to_db(t.rear_right as f32),
                );
                thread::sleep(Duration::from_millis(100));
            }
        }
        let _ = std::fs::remove_file(&wav);
        router.stop();
    }

    #[test]
    fn async_com_refresh_and_revision_monotonic() {
        let router = AudioRouter::new(AppSettings::default());
        let rev0 = router.device_snapshot_revision();
        assert!(rev0 >= 1, "initial router setup must populate snapshot revision");
        router.refresh_devices_async();
        router.refresh_devices_async();
        let start = Instant::now();
        while router.device_snapshot_revision() == rev0
            && start.elapsed() < Duration::from_secs(3)
        {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            router.device_snapshot_revision() > rev0,
            "async refresh worker must bump snapshot revision off UI thread"
        );
    }

    #[test]
    fn async_volume_and_lifecycle_non_blocking() {
        let router = AudioRouter::new(AppSettings::default());
        let rev_before = router.device_snapshot_revision();
        router.set_render_endpoint_volume_pct_async("nonexistent-dev".to_string(), 42, true);
        router.set_render_endpoint_volume_pct_async("nonexistent-dev".to_string(), 75, true);
        assert!(router.device_snapshot_revision() >= rev_before);

        router.start_async();
        assert!(router.is_running());
        router.stop_async();
        assert!(!router.is_running());
        assert_eq!(router.get_telemetry().status, "Stopped");
    }

    #[test]
    fn test_calibration_master_prefers_built_in_laptop_speaker() {
        let mk_dev = |id: &str, name: &str, bt: bool, lap: bool| AudioDeviceInfo {
            id: id.to_string(),
            name: name.to_string(),
            flow: "render".to_string(),
            is_bluetooth: bt,
            is_laptop_hint: lap,
            state_bits: 1,
            ..Default::default()
        };
        let mk_tgt = |id: &str, name: &str, bt: bool, role: SpeakerRole| ResolvedSpeakerTarget {
            device_id: id.to_string(),
            device_name: name.to_string(),
            role,
            output_bus: OutputBus::Both,
            is_bluetooth: bt,
        };
        let devs = vec![
            mk_dev("bt1", "Headphones (BT SPEAKER)", true, false),
            mk_dev("hp", "Headphones (Realtek(R) Audio)", false, false),
            mk_dev("spk", "Speakers (Realtek(R) Audio)", false, true),
        ];
        let grouped = group_targets_by_device(&[
            mk_tgt("bt1", "Headphones (BT SPEAKER)", true, SpeakerRole::MonoAll),
            mk_tgt("hp", "Headphones (Realtek(R) Audio)", false, SpeakerRole::MonoAll),
            mk_tgt("spk", "Speakers (Realtek(R) Audio)", false, SpeakerRole::MonoAll),
        ]);
        assert_eq!(pick_calibration_master_index(&grouped, &devs), 2);
        assert_eq!(short_label_for_dev("Headphones (Realtek(R) Audio)"), "Headphones (Realtek)");
        assert_eq!(short_label_for_dev("Speakers (Realtek(R) Audio)"), "Speakers (Realtek)");
        assert_eq!(short_label_for_dev("Headphones (BT SPEAKER)"), "BT SPEAKER");

        // Single unverified noisy hit (<2 agreeing rounds) must NEVER be marked valid or skew diffs/jitter
        let mk_c = |f0: f64, f1: f64| -> Vec<f32> {
            let n = 48000 * 45 / 1000;
            let mut v = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = i as f64 / n as f64;
                ph += 2.0 * PI * (f0 + (f1 - f0) * u) / 48000.0;
                v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * 0.85) as f32);
            }
            v
        };
        let l_c = mk_c(2600.0, 5200.0);
        let b_c = mk_c(800.0, 2200.0);
        let fts: [usize; 3] = [24000, 74400, 124800];
        let mut mic_lone = vec![0.0_f32; 190000];
        for (ri, &ft) in fts.iter().enumerate() {
            let li = ft + 960;
            for j in 0..l_c.len() { mic_lone[li + j] += l_c[j] * 0.5; }
            if ri == 2 {
                let bi = li + 8900; // Single 185 ms outlier only on round 3
                for j in 0..b_c.len() { mic_lone[bi + j] += b_c[j] * 0.4; }
            }
        }
        let (l_rounds, l_diffs, l_ver) = AudioRouter::extract_verified_bt_latency_rounds(
            &mic_lone, &l_c, &b_c, &fts, "X1", false, 14.0, 4.0, 68.0, 10.0,
        );
        assert!(l_ver.is_none());
        assert!(l_diffs.is_empty(), "lone unverified hit must not enter diffs: {l_diffs:?}");
        assert!(l_rounds.iter().all(|r| !r.valid));
    }

    #[test]
    #[ignore]
    fn test_diag_all5_mic_sync() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let (devs, def_id) = list_all_devices();
        let hp = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.name.contains("Headphones (Realtek") && d.is_active()).cloned().unwrap();
        let spk = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.name.contains("Speakers (Realtek") && d.is_active()).cloned().unwrap();
        let sub_bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("BT SPEAKER")).cloned().unwrap();
        let rl_bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.contains("2- X1")).cloned().unwrap();
        let rr_bt = devs.iter().find(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d) && d.name.ends_with("(X1)")).cloned().unwrap();
        println!("DIAG_DEF_ID={def_id}");

        let mut s = AppSettings::default();
        s.device_configured = true;
        s.seen_instruction_screen = true;
        s.layout_profile = LayoutProfile::Surround51;
        s.preferred_speaker_count = 5;
        s.strict_sub_only = true;
        s.strict_isolation_v1 = true;
        s.allow_multi_bt = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.enable_rear = true;
        s.enable_woofer = true;
        s.latency_mode = "smooth".to_string();
        s.auto_sync_enabled = true;
        s.master_volume = 1.0;
        s.external_device_id = hp.id.clone();
        s.center_device_id = spk.id.clone();
        s.rear_device_id = rl_bt.id.clone();
        s.rear_right_device_id = rr_bt.id.clone();
        s.woofer_device_id = sub_bt.id.clone();
        s.configured_speakers = vec![
            ConfiguredSpeakerPick { device_id: hp.id.clone(), device_name: hp.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontLeft, output_bus: OutputBus::Left },
            ConfiguredSpeakerPick { device_id: hp.id.clone(), device_name: hp.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::FrontRight, output_bus: OutputBus::Right },
            ConfiguredSpeakerPick { device_id: spk.id.clone(), device_name: spk.name.clone(), is_bluetooth: false, bt_mac: String::new(), role: SpeakerRole::Center, output_bus: OutputBus::Both },
            ConfiguredSpeakerPick { device_id: sub_bt.id.clone(), device_name: sub_bt.name.clone(), is_bluetooth: true, bt_mac: sub_bt.bt_mac.clone(), role: SpeakerRole::Subwoofer, output_bus: OutputBus::Both },
            ConfiguredSpeakerPick { device_id: rl_bt.id.clone(), device_name: rl_bt.name.clone(), is_bluetooth: true, bt_mac: rl_bt.bt_mac.clone(), role: SpeakerRole::RearLeft, output_bus: OutputBus::Both },
            ConfiguredSpeakerPick { device_id: rr_bt.id.clone(), device_name: rr_bt.name.clone(), is_bluetooth: true, bt_mac: rr_bt.bt_mac.clone(), role: SpeakerRole::RearRight, output_bus: OutputBus::Both },
        ];

        let router = AudioRouter::new(s.clone());
        router.start();
        thread::sleep(Duration::from_millis(300));
        router.start_30s_test();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(90) {
            let st = router.get_30s_test_status();
            if st.completed || st.cancelled || (!st.running && t0.elapsed() > Duration::from_secs(2)) {
                println!("DIAG_TEST30_DONE completed={} summary={} u={} o={} z={} jitter={:.1} mean={:.1} elapsed={:.1}s",
                    st.completed, st.summary, st.underruns, st.overruns, st.pad_zero_hits, st.jitter_ms, st.mean_diff_ms, st.elapsed_sec);
                for r in &st.latency_rounds {
                    println!("  ROUND r{} dev={} valid={} diff={:.1} air={:.1} snr=({:.1},{:.1})",
                        r.round, r.device_name, r.valid, r.diff_ms, r.extra_air_ms, r.snr_lap, r.snr_bt);
                }
                for a in &st.adjustments {
                    println!("  ADJ: {a}");
                }
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }

        // Now measure actual Cinema 5.1 acoustic arrival at laptop mic across Center, RearL, RearR, and Sub!
        if let Some(adj) = router.take_pending_30s_adjustment() {
            println!("  PENDING_OFFSETS={:?} lat_mode={:?}", adj.calibrated_offsets_ms, adj.latency_mode);
            s.calibrated_device_offsets_ms = adj.calibrated_offsets_ms;
            if let Some(m) = adj.latency_mode { s.latency_mode = m; }
        }
        s.strict_sub_only = false;
        s.woofer_crossover_hz = 250.0;
        s.woofer_gain_db = 8.0;
        s.rear_gain_db = 8.0;
        s.rear_right_gain_db = 8.0;
        s.center_gain_db = 4.0;
        router.update_settings(s.clone());
        let mk_c = |f0: f64, f1: f64, ms: usize, amp: f32| -> Vec<f32> {
            let n = 48000 * ms / 1000;
            let mut v = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = i as f64 / n as f64;
                ph += 2.0 * PI * (f0 + (f1 - f0) * u) / 48000.0;
                v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos())) as f32 * amp);
            }
            v
        };
        // Note Subwoofer passes through 250Hz LP, so use 70..210 Hz chirp on LFE!
        let c_fc = mk_c(2700.0, 5200.0, 45, 0.70);
        let c_rl = mk_c(700.0, 1450.0, 60, 0.90);
        let c_rr = mk_c(1550.0, 2400.0, 60, 0.90);
        let c_sub = mk_c(85.0, 220.0, 90, 0.95);
        let wav = std::env::temp_dir().join("cs_diag_all5_sync.wav");
        let n = 48000 * 3;
        let mut pcm = vec![0.0_f32; n * 6];
        for &ft in &[38400usize, 86400usize] {
            for j in 0..c_fc.len() { pcm[(ft + j) * 6 + 2] += c_fc[j]; }
            for j in 0..c_rl.len() { pcm[(ft + j) * 6 + 4] += c_rl[j]; }
            for j in 0..c_rr.len() { pcm[(ft + j) * 6 + 5] += c_rr[j]; }
            for j in 0..c_sub.len() { pcm[(ft + j) * 6 + 3] += c_sub[j]; }
        }
        write_test_multichannel_wav(&wav, 6, 0x60F, &pcm);
        let ms = router.load_media(&wav.to_string_lossy());
        assert!(ms.loaded);
        for _ in 0..50 {
            let t = router.get_telemetry();
            if t.mode == "media" && t.active_speakers.len() >= 5 { break; }
            thread::sleep(Duration::from_millis(80));
        }
        thread::sleep(Duration::from_millis(400));

        let en = create_enumerator().unwrap();
        let mut mic = open_default_mic_capture(&en).unwrap();
        let mut mic_raw = vec![0.0_f32; 8192];
        let mut mic_buf = Vec::with_capacity(48000 * 4);
        unsafe { let _ = mic.client.Start(); }
        router.control_media("seek", 0.0);
        router.control_media("volume", 1.0);
        router.control_media("play", 0.0);
        let t_play = Instant::now();
        while t_play.elapsed() < Duration::from_secs(3) {
            drain_mic_mono_48k(&mut mic, &mut mic_raw, &mut mic_buf);
            thread::sleep(Duration::from_millis(4));
        }
        let tel = router.get_telemetry();
        println!("CINEMA51_ACTIVE_SLOTS:");
        for sp in &tel.active_speakers {
            println!("  {} role={:?} delay={:.1}ms path={:.1}ms drift={:+.1}ppm",
                sp.device_name, sp.role, sp.applied_delay_ms, sp.path_latency_ms, sp.drift_ppm);
        }
        unsafe { let _ = mic.client.Stop(); }
        router.stop();
        let _ = std::fs::remove_file(&wav);

        for (r_idx, &ft) in [38400usize, 86400usize].iter().enumerate() {
            let lo = ft.saturating_sub(2400);
            let hi = (ft + 48000).min(mic_buf.len());
            let h_fc = detect_chirp_arrival_with_min_corr(&mic_buf, &c_fc, lo, hi, 0.001, 3.0);
            let h_rl = detect_chirp_arrival_with_min_corr(&mic_buf, &c_rl, lo, hi, 0.001, 3.0);
            let h_rr = detect_chirp_arrival_with_min_corr(&mic_buf, &c_rr, lo, hi, 0.001, 3.0);
            let h_sub = detect_chirp_arrival_with_min_corr(&mic_buf, &c_sub, lo, hi, 0.001, 2.5);
            let to_ms = |o: Option<(f64, f64)>| o.map(|(i, s)| format!("{:.1}ms(snr={s:.1})", (i - ft as f64) * 1000.0 / 48000.0));
            println!("CINEMA51_ARRIVAL_R{}: FC={:?} SUB={:?} RL={:?} RR={:?}",
                r_idx + 1, to_ms(h_fc), to_ms(h_sub), to_ms(h_rl), to_ms(h_rr));
        }
    }

    #[test]
    #[ignore]
    fn test_live_vbcable_5speaker_bridge() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let orig_def = crate::core_audio::get_default_render_endpoint_id();
        struct RestoreDef(String);
        impl Drop for RestoreDef {
            fn drop(&mut self) {
                if !self.0.is_empty() {
                    let _ = crate::core_audio::set_default_render_endpoint(&self.0);
                }
            }
        }
        let _guard = RestoreDef(orig_def.clone());

        let (devs, _) = list_all_devices();
        let cable = detect_virtual_bridge_cable(&devs).expect("VB-Audio Virtual Cable must be detected");
        println!("VBCABLE_DETECTED render={} (ch={}, sr={}) cap={} driver={}",
            cable.render_name,
            cable.render_channels,
            devs.iter().find(|d| d.id == cable.render_id).map(|d| d.sample_rate).unwrap_or(0),
            cable.capture_name,
            cable.driver_label
        );
        assert_eq!(cable.render_name, "CABLE Input (VB-Audio Virtual Cable)", "Must pick CABLE Input over CABLE In 16ch");

        let spk = devs.iter().find(|d| d.flow == "render" && !d.is_bluetooth && d.name.contains("Speakers (Realtek") && d.is_active()).cloned().expect("Speakers active");
        let active_bts: Vec<AudioDeviceInfo> = devs.iter().filter(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d)).cloned().collect();
        println!("VBCABLE_ACTIVE_DEVS wired={} bts={:?}", spk.name, active_bts.iter().map(|d| &d.name).collect::<Vec<_>>());

        let mut s = AppSettings::default();
        s.device_configured = true;
        s.layout_profile = if active_bts.len() >= 2 { LayoutProfile::Surround51 } else { LayoutProfile::CombineAllMono };
        s.preferred_mode = "live".to_string();
        s.virtual_master_output = true;
        s.latency_mode = "smooth".to_string();
        s.auto_sync_enabled = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.enable_rear = true;
        s.enable_woofer = true;
        s.center_device_id = spk.id.clone();
        s.configured_speakers.push(ConfiguredSpeakerPick {
            device_id: spk.id.clone(),
            device_name: spk.name.clone(),
            is_bluetooth: false,
            bt_mac: String::new(),
            role: if active_bts.len() >= 2 { SpeakerRole::Center } else { SpeakerRole::MonoAll },
            output_bus: OutputBus::Both,
        });
        for (i, bt) in active_bts.iter().enumerate() {
            let role = match (active_bts.len(), i) {
                (0..=1, _) => SpeakerRole::MonoAll,
                (_, 0) => SpeakerRole::Subwoofer,
                (_, 1) => SpeakerRole::RearLeft,
                _ => SpeakerRole::RearRight,
            };
            s.configured_speakers.push(ConfiguredSpeakerPick {
                device_id: bt.id.clone(),
                device_name: bt.name.clone(),
                is_bluetooth: true,
                bt_mac: bt.bt_mac.clone(),
                role,
                output_bus: OutputBus::Both,
            });
            s.calibrated_device_offsets_ms.insert(bt.id.clone(), 285.0);
        }

        let router = AudioRouter::new(s);
        router.set_mode("live");
        router.start();
        for _ in 0..50 {
            let t = router.get_telemetry();
            if t.running && t.virtual_bridge_active && !t.active_speakers.is_empty() { break; }
            thread::sleep(Duration::from_millis(80));
        }
        thread::sleep(Duration::from_millis(300));
        let tel = router.get_telemetry();
        let def_now = crate::core_audio::get_default_render_endpoint_id();
        println!("VBCABLE_LIVE_TEL mode={} vb_active={} def_matches_cable={} cap={} warn={:?} sync={:?} active={}",
            tel.mode, tel.virtual_bridge_active, def_now.eq_ignore_ascii_case(&cable.render_id),
            tel.capture_device_name, tel.warning, tel.sync_note, tel.active_speakers.len());
        for sp in &tel.active_speakers {
            println!("  VBC_SLOT: {} role={:?} delay={:.1}ms path={:.1}ms", sp.device_name, sp.role, sp.applied_delay_ms, sp.path_latency_ms);
        }
        assert!(tel.virtual_bridge_active, "Virtual Bridge must be active");
        assert!(def_now.eq_ignore_ascii_case(&cable.render_id), "Windows Default must switch to CABLE Input");
        assert!(
            !tel.warning.contains("bleed")
                && !tel.warning.contains("Unsynced")
                && !tel.warning.contains("adapter"),
            "Unexpected isolation/sync warning when Virtual Master is active: {}",
            tel.warning
        );
        router.stop();
        thread::sleep(Duration::from_millis(200));
        let restored = crate::core_audio::get_default_render_endpoint_id();
        println!("VBCABLE_RESTORED_DEF matches_orig={}", restored.eq_ignore_ascii_case(&orig_def));
    }

    #[test]
    fn test_flush_to_equilibrium_caps_total_queue_on_bt_cushion_excess() {
        let mut out = make_sim_bt_output(44100, "smooth");
        let center = out.center_target_frames();
        out.fill += 900; // Simulate stalled ring accumulation
        out.flush_to_equilibrium();
        let total = (out.target_cushion_frames as f64) + (out.fill as f64);
        assert!(
            (total - center).abs() <= 2.0,
            "flush_to_equilibrium left misaligned queue: total={total} vs center={center}"
        );
    }

    #[test]
    #[ignore = "Requires live BT speakers (runs digitally silent 0.0 buffer stability check)"]
    fn test_live_3bt_silent_sync_and_glitches() {
        let _com = ComGuard::enter();
        let _pro = ProAudioGuard::enter();
        let (devs, _) = list_all_devices();
        let bts: Vec<AudioDeviceInfo> = devs
            .iter()
            .filter(|d| d.flow == "render" && d.is_bluetooth && is_clean_render_speaker(d))
            .cloned()
            .collect();
        assert!(!bts.is_empty(), "No active BT devices");
        let en = create_enumerator().unwrap();
        let mut outs: Vec<(String, SyncedEndpointOutput)> = Vec::new();
        for bt in &bts {
            let mut o = SyncedEndpointOutput::new();
            match o.open_res_deferred(&en, &bt.id, "smooth", TARGET_SAMPLE_RATE) {
                Ok(()) => outs.push((bt.name.clone(), o)),
                Err(e) => println!("BT_3_OPEN_FAIL {}: {e}", bt.name),
            }
        }
        for (_, o) in &mut outs {
            o.ensure_started();
        }
        for (_, o) in &mut outs {
            o.flush_to_equilibrium();
        }
        let silence = vec![0.0_f32; 2048 * 2];
        let t0 = Instant::now();
        let mut pushed_48k: u64 = 0;
        while t0.elapsed() < Duration::from_secs(4) {
            let want_48k = ((t0.elapsed().as_secs_f64()) * 48000.0).round() as u64;
            let delta = (want_48k.saturating_sub(pushed_48k) as usize).min(2048);
            if delta > 0 {
                for (_, o) in &mut outs {
                    o.push_and_drain(&silence[..delta * 2], delta);
                }
                pushed_48k += delta as u64;
            }
            thread::sleep(Duration::from_millis(5));
        }
        for (name, o) in &outs {
            let buf_f = o.stream.as_ref().map(|s| s.buf_frames).unwrap_or(0);
            println!(
                "LIVE_3BT_SILENT {:30} sr={} period={} buf={} stream={:.1}ms tgt_q={:.1}ms meas_q={:.1}ms pad_range=[{}..{}] under={} over={} zero={} drift={:+.1}ppm",
                name,
                o.dev_sr,
                o.period_frames,
                buf_f,
                o.reported_stream_ms(),
                o.target_queue_ms(),
                o.measured_queue_ms,
                o.diag_min_pad,
                o.diag_max_pad,
                o.diag_underruns,
                o.diag_overruns,
                o.diag_pad_zero,
                o.drift_ppm(),
            );
            assert_eq!(o.diag_pad_zero, 0, "Hardware pad==0 dropout on {name}");
            assert_eq!(o.diag_overruns, 0, "Queue overrun jump on {name}");
        }
        for (_, mut o) in outs {
            o.close();
        }
    }

    #[test]
    fn test_60min_dolby_51_full_channel_soak_and_sub_punch() {
        // 1) Full 60-minute (3,600s = 360,000 x 10ms ticks; 180,000 = 30-min checkpoint) 3-BT ASRC soak
        // modeling BT SPEAKER (+210 ppm), 2- X1 (-195 ppm), and X1 (+85 ppm) with periodic BT radio bursts.
        let bt_specs = [
            ("BT_SPEAKER_SUB", 210.0_f64),
            ("2_X1_REAR_LEFT", -195.0_f64),
            ("X1_REAR_RIGHT", 85.0_f64),
        ];
        // 400 Hz completes exact 4.0 cycles per 480-frame (10ms) tick so there is zero boundary phase jump
        let mut tone = vec![0.0_f32; 480 * 2];
        for i in 0..480 {
            let v = 0.25 * ((2.0 * PI * 400.0 * (i as f64) / 48000.0).sin() as f32);
            tone[i * 2] = v;
            tone[i * 2 + 1] = v;
        }
        let mut bt_outs = [
            make_sim_bt_output(44100, "smooth"),
            make_sim_bt_output(44100, "smooth"),
            make_sim_bt_output(44100, "smooth"),
        ];
        let mut pads = [0.0_f64; 3];
        let mut consume_accs = [0.0_f64; 3];
        let mut underruns = [0usize; 3];
        let mut max_errs_30 = [0.0_f64; 3];
        let mut max_errs_60 = [0.0_f64; 3];
        let mut sum_abs_30 = [0.0_f64; 3];
        let mut sum_abs_60 = [0.0_f64; 3];
        let mut cnt_30 = 0usize;
        let mut cnt_60 = 0usize;
        for (k, o) in bt_outs.iter_mut().enumerate() {
            o.target_cushion_frames = (((o.dev_sr as f64) * 54.0) / 1000.0).round() as u32;
            o.idle_floor_frames = (((o.dev_sr as f64) * 28.0) / 1000.0).round() as u32;
            o.prefill_ring_equilibrium();
            o.flush_to_equilibrium();
            pads[k] = o.target_cushion_frames as f64;
        }

        let center_frames = bt_outs[0].center_target_frames();
        let bt_period = 441.0_f64;
        for tick in 0..360_000usize {
            for (k, &skew_ppm) in bt_specs.iter().enumerate().map(|(i, (_, s))| (i, s)) {
                let o = &mut bt_outs[k];
                // Periodic 2-packet BT radio stall every ~8 seconds on Back Left / Sub to stress recovery
                let hold_stall = (k == 1 || k == 0) && (tick % 800 == 120 || tick % 800 == 121);
                consume_accs[k] += bt_period * (1.0 + skew_ppm * 1e-6);
                if !hold_stall {
                    while consume_accs[k] >= bt_period {
                        consume_accs[k] -= bt_period;
                        pads[k] = (pads[k] - bt_period).max(0.0);
                        if pads[k] == 0.0 {
                            underruns[k] += 1;
                        }
                    }
                }
                let pad_u32 = pads[k].round() as u32;
                o.resample_push(&tone, 480);
                let over = o.recover_overrun(pad_u32);
                let wasapi_cap = o.target_total_queued.saturating_add(o.period_frames);
                let room = (6174usize.saturating_sub(pad_u32 as usize)).min(wasapi_cap.saturating_sub(pad_u32) as usize);
                let take = o.fill.min(room);
                if take > 0 {
                    let first_l = o.ring_l[o.rd];
                    let step0 = (first_l - o.diag_prev_out_l).abs();
                    if step0 > o.diag_max_step { o.diag_max_step = step0; }
                    let last_l = o.ring_l[(o.rd + take - 1) & RING_MASK];
                    o.diag_prev_out_l = last_l;
                    o.rd = (o.rd + take) & RING_MASK;
                }
                o.fill -= take;
                pads[k] += take as f64;
                let queued_mid = (pad_u32 as f64) + (take as f64) * 0.5 + (o.fill as f64);
                o.update_pi_tracker(queued_mid, over);
                if tick > 3000 {
                    let err_ms = ((queued_mid - center_frames).abs() * 1000.0) / 44100.0;
                    if tick < 180_000 {
                        if err_ms > max_errs_30[k] { max_errs_30[k] = err_ms; }
                        sum_abs_30[k] += err_ms;
                        if k == 2 { cnt_30 += 1; }
                    } else {
                        if err_ms > max_errs_60[k] { max_errs_60[k] = err_ms; }
                        sum_abs_60[k] += err_ms;
                        if k == 2 { cnt_60 += 1; }
                    }
                }
            }
            if tick == 179_999 || tick == 359_999 {
                let mins = (tick + 1) / 6000;
                for (k, (nm, skew)) in bt_specs.iter().enumerate() {
                    let err_max = if mins == 30 { max_errs_30[k] } else { max_errs_60[k] };
                    let avg_abs = if mins == 30 {
                        sum_abs_30[k] / (cnt_30.max(1) as f64)
                    } else {
                        sum_abs_60[k] / (cnt_60.max(1) as f64)
                    };
                    let tgt_ms = bt_outs[k].target_queue_ms_internal();
                    println!(
                        "SOAK_{mins}MIN {nm:16}: skew={skew:+.0}ppm drift={:+.1}ppm meas_q={:.2}ms tgt={:.2}ms avg_err={:.2}ms max_err={:.2}ms under={} max_step={:.4}",
                        bt_outs[k].drift_ppm(),
                        bt_outs[k].measured_queue_ms,
                        tgt_ms,
                        avg_abs,
                        err_max,
                        underruns[k],
                        bt_outs[k].diag_max_step
                    );
                    assert_eq!(underruns[k], 0, "{nm} underran at {mins} min");
                    assert!(err_max < 42.0, "{nm} queue drifted too far at {mins} min: {err_max:.2} ms");
                    assert!(avg_abs < 5.5, "{nm} mean sync error exceeded 5.5ms at {mins} min: {avg_abs:.2} ms");
                    assert!(
                        (bt_outs[k].measured_queue_ms - tgt_ms).abs() < 6.5,
                        "{nm} mean queue drifted from target at {mins} min: {:.2} vs {:.2}",
                        bt_outs[k].measured_queue_ms,
                        tgt_ms
                    );
                    assert!(bt_outs[k].diag_max_step < 0.08, "{nm} click/step glitch: {}", bt_outs[k].diag_max_step);
                }
            }
        }

        // 2) Full Dolby 5.1 6-channel isolation, subwoofer punch, and Live 2-ch surround soak
        let mut s = AppSettings::default();
        s.layout_profile = LayoutProfile::Surround51;
        s.strict_sub_only = true;
        s.strict_isolation_v1 = true;
        s.enable_rear = true;
        s.enable_woofer = true;
        s.live_stereo_surround = true;
        s.woofer_crossover_hz = 88.0;
        s.woofer_gain_db = 4.0;
        s.center_algorithm = "fast_center".to_string();
        let mut rt = EngineDspRuntime::new();
        rt.laptop_eq.configure(48000.0, &s.laptop_eq);
        rt.woofer_crossover.configure(48000.0, effective_woofer_cutoff_hz(&s));
        rt.rear_filter.configure(48000.0, s.rear_low_pass_hz);
        rt.lfe_fold_lp.configure(48000.0);
        rt.stereo_bass_lp.configure(48000.0);

        let rms_db = |vals: &[f32]| -> f64 {
            let r = (vals.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / (vals.len().max(1) as f64)).sqrt();
            if r <= 1e-7 { -120.0 } else { 20.0 * r.log10() }
        };

        for checkpoint_min in [0usize, 30, 60] {
            // Discrete 5.1 cues (FL, FR, FC, LFE 60Hz boom, LFE 1kHz vocal block, RL, RR)
            for &(label, ch_idx, freq, target_idx) in &[
                ("51_FL", 0usize, 440.0_f64, 0usize),
                ("51_FR", 1, 659.25, 1),
                ("51_FC", 2, 523.25, 2),
                ("51_SUB_60", 3, 60.0, 3),
                ("51_SUB_VOCAL_1K", 3, 1000.0, 3),
                ("51_RL", 4, 392.0, 4),
                ("51_RR", 5, 493.88, 5),
            ] {
                let mut outs = [vec![], vec![], vec![], vec![], vec![], vec![]];
                for i in 0..12000 {
                    let mut mc = [0.0_f32; 8];
                    mc[ch_idx] = 0.35 * ((2.0 * PI * freq * (i as f64) / 48000.0).sin() as f32);
                    let st = compute_discrete_stem_outputs(
                        &s, &mut rt, false, true, true, false, false,
                        true, true, true, true, true, false, mc,
                    );
                    if i >= 6000 {
                        outs[0].push(st.el);
                        outs[1].push(st.er);
                        outs[2].push(st.ll);
                        outs[3].push(st.wl);
                        outs[4].push(st.rl);
                        outs[5].push(st.rr);
                    }
                }
                let dbs = [
                    rms_db(&outs[0]), rms_db(&outs[1]), rms_db(&outs[2]),
                    rms_db(&outs[3]), rms_db(&outs[4]), rms_db(&outs[5]),
                ];
                println!(
                    "SOAK_51_T{checkpoint_min} {:16}: FL={:6.1} FR={:6.1} FC={:6.1} SUB={:6.1} RL={:6.1} RR={:6.1} dB",
                    label, dbs[0], dbs[1], dbs[2], dbs[3], dbs[4], dbs[5]
                );
                if label == "51_SUB_VOCAL_1K" {
                    assert!(dbs[3] < -70.0, "Vocal on LFE leaked to sub: {:.1} dB", dbs[3]);
                } else {
                    assert!(dbs[target_idx] > -18.0, "{label} too quiet at {checkpoint_min}m: {:.1}", dbs[target_idx]);
                    for idx in 0..6 {
                        if idx != target_idx {
                            assert!(dbs[idx] < -80.0, "{label} bled into ch {idx} at {checkpoint_min}m: {:.1}", dbs[idx]);
                        }
                    }
                }
            }

            // Live 2-ch Pro Logic Surround & Music cleanliness check at this checkpoint
            let mut rear_ext = LiveRearExtractor::default();
            for &(cue, lm, rm, expect_front_muted, expect_rear_active) in &[
                ("LIVE_FRONT_L", 1.0_f32, 0.0_f32, false, false),
                ("LIVE_FRONT_R", 0.0, 1.0, false, false),
                ("LIVE_PL2_RL", -0.87, 0.49, true, true),
                ("LIVE_PL2_RR", 0.49, -0.87, true, true),
            ] {
                let (mut fls, mut frs, mut rls, mut rrs) = (vec![], vec![], vec![], vec![]);
                for i in 0..9600 {
                    let s0 = 0.45 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
                    let l2 = s0 * lm;
                    let r2 = s0 * rm;
                    let c2 = rt.center_extractor.process_sample(l2, r2, "fast_center", 0.65);
                    let (rl, rr) = rear_ext.step(l2, r2, rt.center_extractor.last_center_activity(), 0.55);
                    let keep = (1.0 - rear_ext.surround_front_cancel()).clamp(0.0, 1.0);
                    if i >= 3200 {
                        fls.push((l2 - c2) * keep);
                        frs.push((r2 - c2) * keep);
                        rls.push(rl);
                        rrs.push(rr);
                    }
                }
                let (d_fl, d_fr, d_rl, d_rr) = (rms_db(&fls), rms_db(&frs), rms_db(&rls), rms_db(&rrs));
                println!(
                    "SOAK_LIVE_T{checkpoint_min} {:13}: FL={:6.1} FR={:6.1} RL={:6.1} RR={:6.1} dB",
                    cue, d_fl, d_fr, d_rl, d_rr
                );
                if expect_front_muted {
                    assert!(d_fl < -30.0 && d_fr < -30.0, "{cue} leaked to Front L/R: FL={d_fl:.1} FR={d_fr:.1}");
                }
                if expect_rear_active {
                    assert!(d_rl.max(d_rr) > -14.0, "{cue} rear too quiet: RL={d_rl:.1} RR={d_rr:.1}");
                } else {
                    assert!(d_rl < -80.0 && d_rr < -80.0, "{cue} front leaked to rear: RL={d_rl:.1} RR={d_rr:.1}");
                }
                // Cool down envelope between cues
                for _ in 0..4800 {
                    let _ = rt.center_extractor.process_sample(0.0, 0.0, "fast_center", 0.65);
                    let _ = rear_ext.step(0.0, 0.0, rt.center_extractor.last_center_activity(), 0.55);
                }
            }
        }
    }

    #[test]
    fn test_mobile_speaker_resolves_without_touching_wasapi_or_bt_defaults() {
        let mut s = AppSettings::default();
        assert!(!s.mobile_bridge_enabled);
        s.device_configured = true;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::Center;
        s.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "hp-1".to_string(),
                device_name: "Headphones (Realtek)".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLR,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "Headphones (BT SPEAKER)".to_string(),
                is_bluetooth: true,
                bt_mac: "AABBCCDDEEFF".to_string(),
                role: SpeakerRole::RearRight,
                output_bus: OutputBus::Both,
            },
            ConfiguredSpeakerPick {
                device_id: "mobile:p_galaxy".to_string(),
                device_name: "Galaxy Phone (Mobile)".to_string(),
                is_bluetooth: false,
                bt_mac: "192.168.1.55".to_string(),
                role: SpeakerRole::RearLeft,
                output_bus: OutputBus::Both,
            },
        ];

        let devs = vec![
            AudioDeviceInfo {
                id: "hp-1".to_string(),
                name: "Headphones (Realtek)".to_string(),
                flow: "render".to_string(),
                is_default: true,
                is_external_hint: true,
                win_volume_pct: 100,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "lap-1".to_string(),
                name: "Speakers (Realtek)".to_string(),
                flow: "render".to_string(),
                is_laptop_hint: true,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-1".to_string(),
                name: "Headphones (BT SPEAKER)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_mac: "AABBCCDDEEFF".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "mobile:p_galaxy".to_string(),
                name: "Galaxy Phone (Mobile)".to_string(),
                flow: "render".to_string(),
                is_mobile: true,
                win_muted: true,
                win_volume_pct: 0,
                state_bits: 1,
                ..Default::default()
            },
        ];

        let (ep, targets) = resolve_targets_from_settings(&s, &devs, "");
        assert_eq!(targets.len(), 4);
        assert!(targets.iter().any(|t| t.device_id == "mobile:p_galaxy" && t.role == SpeakerRole::RearLeft));
        assert!(!is_mobile_device_id(&ep.cap_id));
        assert!(!is_mobile_device_id(&ep.rear_id));
        assert!(!is_mobile_device_id(&ep.rear_right_id));
        assert!(!is_mobile_device_id(&ep.woofer_id));
        assert_eq!(ep.rear_right_id, "bt-1");

        // Mute warning must ignore mobile device's remote phone mute state
        assert_eq!(
            format_windows_mute_warning_for_devices(&devs, &["hp-1", "mobile:p_galaxy"]),
            ""
        );

        // Mobile bridge remains dormant by default (zero sockets bound until user turns ON)
        let router = AudioRouter::new(AppSettings::default());
        assert!(!router.mobile_bridge().is_running());
    }

    #[test]
    fn test_mobile_latency_calibration_extracts_exact_end_to_end_ms() {
        let mk_swept = |f0: f64, f1: f64, ms: usize, amp: f64| -> Vec<f32> {
            let n = 48000usize * ms / 1000;
            let mut v = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = i as f64 / n as f64;
                ph += 2.0 * PI * (f0 + (f1 - f0) * u) / 48000.0;
                v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * amp) as f32);
            }
            v
        };
        let mut mic = vec![0.0_f32; 48000 * 3];
        let lap_chirp = mk_swept(2600.0, 5200.0, 45, 0.85);
        let mob_chirp = mk_swept(600.0, 2300.0, 80, 0.90);
        let fire_ts = [24000usize, 69600usize, 115200usize];
        let wired_arrival_offset = 600usize; // 12.5 ms wired delay
        let mobile_extra_offset = 8640usize; // +180 ms later -> ~192.5 ms end-to-end mobile latency
        for &ft in &fire_ts {
            let li = ft + wired_arrival_offset;
            for (k, &v) in lap_chirp.iter().enumerate() {
                mic[li + k] += v;
            }
            let mi = li + mobile_extra_offset;
            for (k, &v) in mob_chirp.iter().enumerate() {
                mic[mi + k] += v;
            }
        }
        let (rounds, diffs, verified) = AudioRouter::extract_verified_bt_latency_rounds(
            &mic,
            &lap_chirp,
            &mob_chirp,
            &fire_ts,
            "Lg (Mobile)",
            true,
            7.0,
            5.5,
            0.0,
            0.0,
        );
        assert_eq!(rounds.len(), 3);
        assert_eq!(diffs.len(), 3);
        let (mean_e, spread, cnt) = verified.expect("Mobile rounds should verify cleanly");
        assert_eq!(cnt, 3);
        assert!(spread < 2.0, "Expected tight mobile chirp spread, got {spread}");
        assert!(
            (mean_e - 192.5).abs() <= 2.5,
            "Expected ~192.5 ms calibrated mobile offset, got {mean_e}"
        );
    }

    #[test]
    fn test_sync_stats_never_mixes_bt_and_mobile_offsets_as_jitter_and_rejects_171hz_hum() {
        let mut verified = BTreeMap::new();
        verified.insert("bt_2x1".to_string(), (314.5, 2.4, 5));
        verified.insert("mobile:lg".to_string(), (195.0, 3.2, 5));
        let (mean_floor, jitter) = summarize_verified_device_sync_stats(&verified, &[359.0, 203.8]);
        assert!((mean_floor - 359.0).abs() < 0.2);
        assert!(jitter <= 3.3, "Expected max within-device spread <=3.3ms, got {jitter}");

        // 171 Hz laptop fan rumble louder than 1000 Hz quiet phone speaker must not steal peak_hz
        let mut mic = vec![0.0_f32; 48000];
        for (i, s) in mic.iter_mut().enumerate() {
            let t = (i as f64) / 48000.0;
            let hum = (2.0 * PI * 171.0 * t).sin() * 0.28;
            let tone = (2.0 * PI * 1000.0 * t).sin() * 0.15;
            *s = (hum + tone) as f32;
        }
        let (peak_hz, snr_db, spikes, _) = analyze_tone_48k_full(&mic, 1000.0);
        assert!((peak_hz - 1000.0).abs() <= 5.0, "Expected ~1000 Hz peak, got {peak_hz}");
        assert!(snr_db >= 25.0, "Expected strong 1kHz SNR, got {snr_db}");
        assert_eq!(spikes, 0);
    }

    #[test]
    fn test_mobile_meta_keys_excluded_from_bt_fallback_and_compute_mobile_path_ms_general() {
        assert!(is_mobile_meta_key("mobile_hw::mobile:p_any"));
        assert!(is_mobile_meta_key("mobile_cal_ol::mobile:p_any"));
        assert!(is_mobile_meta_key("mobile_trim::mobile:p_any"));
        assert!(!is_mobile_meta_key("mobile:p_any"));
        assert!(!is_mobile_meta_key("bt-earbuds"));

        // BT peer median fallback must NEVER be polluted by mobile calibration or negative trims
        let mut cal_map = BTreeMap::new();
        cal_map.insert("bt-known".to_string(), 295.0);
        cal_map.insert("mobile:p_phone1".to_string(), 190.0);
        cal_map.insert("mobile_hw::mobile:p_phone1".to_string(), 120.0);
        cal_map.insert("mobile_cal_ol::mobile:p_phone1".to_string(), 29.0);
        cal_map.insert("mobile_trim::mobile:p_phone1".to_string(), -120.0);
        let (peer_fb, exact_cal) = estimated_extra_hw_ms(&bt_ep("bt-uncal-new", 48.0, 15.0), &cal_map);
        assert!(!exact_cal);
        assert!(
            (peer_fb - 295.0).abs() < 0.01,
            "Mobile keys/trims must not affect BT peer fallback: got {peer_fb}"
        );

        // Uncalibrated any-phone fallback + signed Ear Trim behavior
        let mut s = AppSettings::default();
        let router = AudioRouter::new(s.clone());
        let mb = router.mobile_bridge();
        let base_uncal = compute_mobile_path_ms(&s, mb, "mobile:p_uncal_any");
        assert!(
            (100.0..=320.0).contains(&base_uncal),
            "Unexpected uncalibrated phone fallback: {base_uncal}"
        );
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_uncal_any".to_string(), 25.0);
        let trimmed_earlier = compute_mobile_path_ms(&s, mb, "mobile:p_uncal_any");
        assert!(
            (trimmed_earlier - (base_uncal + 25.0)).abs() < 0.2,
            "Positive trim should increase path by +25ms (move earlier): base={base_uncal}, got={trimmed_earlier}"
        );
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_uncal_any".to_string(), -40.0);
        let trimmed_later = compute_mobile_path_ms(&s, mb, "mobile:p_uncal_any");
        assert!(
            (trimmed_later - (base_uncal - 40.0)).abs() < 0.2,
            "Negative trim -40ms should reduce path by 40ms (add PC delay): base={base_uncal}, got={trimmed_later}"
        );
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_uncal_any".to_string(), -120.0);
        let trimmed_floor = compute_mobile_path_ms(&s, mb, "mobile:p_uncal_any");
        assert!(
            (trimmed_floor - (base_uncal - 120.0).max(15.0)).abs() < 0.2,
            "Large negative trim clamps cleanly to >=15ms floor: base={base_uncal}, got={trimmed_floor}"
        );

        // Split calibrated mobile_hw baseline + live transport buffer + trim (including slow >450ms phones)
        let live_buf = mb.live_transport_buf_ms("mobile:p_cal");
        assert!(live_buf >= 30.0 && live_buf <= 120.0, "Unexpected live_buf fallback: {live_buf}");
        s.calibrated_device_offsets_ms
            .insert("mobile_hw::mobile:p_cal".to_string(), 185.0);
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_cal".to_string(), -15.0);
        let split_cal = compute_mobile_path_ms(&s, mb, "mobile:p_cal");
        assert!(
            (split_cal - (185.0 + live_buf - 15.0)).abs() < 0.2,
            "Expected calibrated mobile_hw(185) + live_buf({live_buf}) + trim(-15), got {split_cal}"
        );
        s.calibrated_device_offsets_ms
            .insert("mobile_hw::mobile:p_slow".to_string(), 500.0);
        let slow_cal = compute_mobile_path_ms(&s, mb, "mobile:p_slow");
        assert!(
            (slow_cal - (500.0 + mb.live_transport_buf_ms("mobile:p_slow"))).abs() < 0.2,
            "Expected slow phone >450ms preserved at 500.0 + live_buf, got {slow_cal}"
        );

        // Extreme trim values clamp to +/-250ms
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_cal".to_string(), 900.0);
        let clamped_hi = compute_mobile_path_ms(&s, mb, "mobile:p_cal");
        assert!(
            (clamped_hi - (185.0 + live_buf + 250.0)).abs() < 0.2,
            "Expected trim clamped to +250ms -> {}ms, got {clamped_hi}",
            185.0 + live_buf + 250.0
        );
    }

    #[test]
    fn test_mobile_calibration_per_round_stream_compensates_wifi_queue_swings() {
        let mk_swept = |f0: f64, f1: f64, ms: usize, amp: f64| -> Vec<f32> {
            let n = 48000usize * ms / 1000;
            let mut v = Vec::with_capacity(n);
            let mut ph = 0.0_f64;
            for i in 0..n {
                let u = i as f64 / n as f64;
                ph += 2.0 * PI * (f0 + (f1 - f0) * u) / 48000.0;
                v.push((ph.sin() * 0.5 * (1.0 - (2.0 * PI * u).cos()) * amp) as f32);
            }
            v
        };
        let mut mic = vec![0.0_f32; 48000 * 3];
        let lap_chirp = mk_swept(2600.0, 5200.0, 45, 0.85);
        let mob_chirp = mk_swept(600.0, 2300.0, 80, 0.90);
        let fire_ts = [24000usize, 69600usize, 115200usize];
        let round_streams_ms = [75.0_f64, 125.0_f64, 90.0_f64];
        let true_hw_ms = 210.0_f64;
        let wired_arrival = 600usize; // 12.5 ms wired arrival

        for (ri, &ft) in fire_ts.iter().enumerate() {
            let li = ft + wired_arrival;
            for (k, &v) in lap_chirp.iter().enumerate() {
                mic[li + k] += v;
            }
            let total_mob_ms = true_hw_ms + round_streams_ms[ri];
            let extra_samples = ((total_mob_ms - 12.5) * 48.0).round() as usize;
            let mi = li + extra_samples;
            for (k, &v) in mob_chirp.iter().enumerate() {
                mic[mi + k] += v;
            }
        }

        let (rounds, _, verified) = AudioRouter::extract_verified_bt_latency_rounds_with_streams(
            &mic,
            &lap_chirp,
            &mob_chirp,
            &fire_ts,
            "WiFi Phone",
            true,
            7.0,
            5.5,
            0.0,
            75.0,
            &round_streams_ms,
        );
        assert_eq!(rounds.len(), 3);
        let (mean_hw, spread, cnt) = verified.expect("Per-round stream compensation should keep tight cluster despite 50ms queue swing");
        assert_eq!(cnt, 3);
        assert!(spread < 2.5, "Expected <2.5ms hw spread after per-round subtraction, got {spread}");
        assert!(
            (mean_hw - true_hw_ms).abs() <= 2.5,
            "Expected recovered mobile_hw ~210.0ms, got {mean_hw}"
        );
    }
}
