use std::f64::consts::PI;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    WAVEFORMATEX, AUDCLNT_BUFFERFLAGS_SILENT,
};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

use crate::core_audio::{
    capture_service, create_enumerator, get_device_by_id, is_float_format, list_all_devices,
    make_float_stereo_format, meter_service, render_service, share_mode_shared,
    stream_flag_loopback, stream_flags_autoconvert, ComGuard, ProAudioGuard,
};
use crate::dsp::{
    db_to_linear, mix_channel, soft_limit, CenterExtractor, CleanPeakLimiter, RearSurroundFilter,
    SpeakerEqChain, StereoDelayLine, SubwooferCrossover,
};
use crate::media_decoder::MediaDecoder;
use crate::models::{
    AppSettings, AudioDeviceInfo, EngineTelemetry, MediaState, TesterState,
};

const TARGET_SAMPLE_RATE: i32 = 48000;
const MAX_DELAY_SAMPLES: usize = 32768;
const RING_CAPACITY: usize = 32768;
const RING_MASK: usize = RING_CAPACITY - 1;

struct BtA2dpOutput {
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
    _dev: Option<IMMDevice>,
    client: Option<IAudioClient>,
    render: Option<IAudioRenderClient>,
    buf_frames: u32,
    target_cushion_frames: u32,
    idle_floor_frames: u32,
    target_total_queued: u32,
    dev_sr: i32,
    base_ratio: f64,
    open_ok: bool,
}

impl BtA2dpOutput {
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
            _dev: None,
            client: None,
            render: None,
            buf_frames: 0,
            target_cushion_frames: 0,
            idle_floor_frames: 0,
            target_total_queued: 0,
            dev_sr: 44100,
            base_ratio: 48000.0 / 44100.0,
            open_ok: false,
        }
    }

    fn is_ready(&self) -> bool {
        self.open_ok && self.render.is_some() && self.client.is_some()
    }

    fn open(&mut self, en: &IMMDeviceEnumerator, dev_id: &str, src_sr: i32) -> bool {
        self.close();
        if dev_id.is_empty() {
            return false;
        }
        let Some(dev) = get_device_by_id(en, dev_id) else {
            return false;
        };
        unsafe {
            let Ok(client) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                return false;
            };
            let mut flags = 0u32;
            let mut dev_sr = 44100i32;
            let mut use_fallback = true;
            let mut mix_ptr: *mut WAVEFORMATEX = ptr::null_mut();

            if let Ok(p) = client.GetMixFormat() {
                if !p.is_null() {
                    let wf = &*p;
                    if wf.nChannels == 2 && wf.wBitsPerSample == 32 && is_float_format(p) {
                        dev_sr = (wf.nSamplesPerSec as i32).max(8000);
                        mix_ptr = p;
                        use_fallback = false;
                    } else {
                        CoTaskMemFree(Some(p as *const _));
                    }
                }
            }

            let fallback_ext = make_float_stereo_format(src_sr as u32, 2);
            let fmt_to_init = if use_fallback {
                dev_sr = src_sr;
                flags = stream_flags_autoconvert();
                &fallback_ext.Format as *const WAVEFORMATEX
            } else {
                mix_ptr as *const WAVEFORMATEX
            };

            let init_hr = client.Initialize(share_mode_shared(), flags, 1_800_000, 0, fmt_to_init, None);
            if !mix_ptr.is_null() {
                CoTaskMemFree(Some(mix_ptr as *const _));
            }
            if init_hr.is_err() {
                return false;
            }

            let Ok(buf_frames) = client.GetBufferSize() else {
                return false;
            };
            let Some(render) = render_service(&client) else {
                return false;
            };

            self.dev_sr = dev_sr;
            self.buf_frames = buf_frames;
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
            self.rd = 0;
            self.wr = 0;
            self.fill = 0;

            let max_safe = if buf_frames > 128 { buf_frames - 128 } else { buf_frames };
            self.target_cushion_frames = max_safe.min(((dev_sr as u32) * 34) / 1000);
            self.idle_floor_frames = self.target_cushion_frames.min(((dev_sr as u32) * 16) / 1000);
            self.target_total_queued = ((dev_sr as u32) * 40) / 1000;

            if self.target_cushion_frames > 0 {
                if let Ok(p) = render.GetBuffer(self.target_cushion_frames) {
                    if !p.is_null() {
                        ptr::write_bytes(p, 0, (self.target_cushion_frames as usize) * 8);
                        let _ = render.ReleaseBuffer(self.target_cushion_frames, 0);
                    }
                }
            }

            if client.Start().is_err() {
                return false;
            }
            self._dev = Some(dev);
            self.client = Some(client);
            self.render = Some(render);
            self.open_ok = true;
            true
        }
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
        self.ring_l[self.wr] = l;
        self.ring_r[self.wr] = r;
        self.wr = (self.wr + 1) & RING_MASK;
        self.fill += 1;
    }

    fn push_and_drain(&mut self, src: &[f32], src_frames: usize) {
        if !self.open_ok {
            return;
        }
        let Some(client) = self.client.clone() else { return; };
        let Some(render) = self.render.clone() else { return; };

        unsafe {
            let Ok(pad) = client.GetCurrentPadding() else {
                self.close();
                return;
            };
            if self.buf_frames <= pad {
                return;
            }
            let free = self.buf_frames - pad;

            if src_frames > 0 {
                let queue_err = (pad as isize + self.fill as isize - self.target_total_queued as isize) as f64;
                let trim = (queue_err * 0.0000025).clamp(-0.0035, 0.0035);
                let ratio = self.base_ratio * (1.0 + trim);

                if (ratio - 1.0).abs() < 0.0002 {
                    for i in 0..src_frames {
                        self.push_sample(src[i * 2], src[i * 2 + 1]);
                    }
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
            }

            let max_emergency = ((self.dev_sr as usize) * 150) / 1000;
            if self.fill > max_emergency {
                let drop = self.fill - (self.target_total_queued as usize);
                self.rd = (self.rd + drop) & RING_MASK;
                self.fill -= drop;
            }

            let pad_before_ring = if self.fill == 0 && pad < self.idle_floor_frames {
                free.min(self.target_cushion_frames.saturating_sub(pad))
            } else {
                0
            };
            let take_from_ring = self.fill.min((free - pad_before_ring) as usize) as u32;
            let total_write = pad_before_ring + take_from_ring;
            if total_write == 0 {
                return;
            }

            let Ok(out_ptr) = render.GetBuffer(total_write) else {
                self.close();
                return;
            };
            if out_ptr.is_null() {
                self.close();
                return;
            }

            let mut out_idx = 0usize;
            for _ in 0..pad_before_ring {
                self.last_out_l *= 0.94;
                self.last_out_r *= 0.94;
                let ol = if self.last_out_l.abs() < 1e-5 { 0.0 } else { self.last_out_l };
                let or_ = if self.last_out_r.abs() < 1e-5 { 0.0 } else { self.last_out_r };
                self.scratch[out_idx] = ol;
                self.scratch[out_idx + 1] = or_;
                out_idx += 2;
            }
            for _ in 0..take_from_ring {
                let l = self.ring_l[self.rd];
                let r = self.ring_r[self.rd];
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
                self.close();
            }
        }
    }

    fn close(&mut self) {
        self.open_ok = false;
        if let Some(ref c) = self.client {
            unsafe { let _ = c.Stop(); }
        }
        self.render = None;
        self.client = None;
        self._dev = None;
        self.buf_frames = 0;
        self.fill = 0;
        self.rd = 0;
        self.wr = 0;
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
    tester_playing: bool,
    tester_channel: String,
    tester_pan: f32,
    tester_volume: f32,
}

pub struct AudioRouter {
    shared: Arc<Mutex<SharedState>>,
    media: Arc<Mutex<MediaHolder>>,
    stop_requested: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    master_mute: Arc<AtomicBool>,
    devices_changed: Arc<AtomicBool>,
    tester_epoch: Arc<AtomicU64>,
    bt_rear_ready: Arc<AtomicBool>,
    bt_rear_right_ready: Arc<AtomicBool>,
    bt_woofer_ready: Arc<AtomicBool>,
    threads: Mutex<(Option<JoinHandle<()>>, Option<JoinHandle<()>>)>,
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
            tester_playing: false,
            tester_channel: "none".to_string(),
            tester_pan: 0.0,
            tester_volume: 0.55,
        };
        let router = Arc::new(Self {
            shared: Arc::new(Mutex::new(state)),
            media: Arc::new(Mutex::new(MediaHolder::default())),
            stop_requested: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            master_mute: Arc::new(AtomicBool::new(false)),
            devices_changed: Arc::new(AtomicBool::new(false)),
            tester_epoch: Arc::new(AtomicU64::new(0)),
            bt_rear_ready: Arc::new(AtomicBool::new(false)),
            bt_rear_right_ready: Arc::new(AtomicBool::new(false)),
            bt_woofer_ready: Arc::new(AtomicBool::new(false)),
            threads: Mutex::new((None, None)),
        });
        router.refresh_devices();
        router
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
            || prev.latency_mode != incoming.latency_mode;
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
            g.tester_channel = ch.to_string();
            g.tester_pan = pan.clamp(-1.0, 1.0) as f32;
            g.tester_volume = volume.clamp(0.0, 1.0) as f32;
            g.tester_playing = active;
            if active {
                self.tester_epoch.fetch_add(1, Ordering::Relaxed);
                if g.mode != "test" {
                    g.mode = "test".to_string();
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
            }
            "seek" => {
                if let Some(d) = mh.decoder.as_mut() {
                    d.seek(value);
                }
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
        let mut ep = ResolvedEndpoints::default();

        let ext_dev = find_by_id(&devs, &s.external_device_id, Some("render"))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d) && d.name.to_lowercase().contains("headphone") && d.name.to_lowercase().contains("realtek")))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d) && d.is_external_hint && !d.is_bluetooth))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d) && d.is_default))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d)));
        if let Some(d) = &ext_dev {
            ep.ext_id = d.id.clone();
            ep.ext_name = d.name.clone();
        }

        let lap_dev = find_by_id(&devs, &s.center_device_id, Some("render"))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d) && d.name.to_lowercase().contains("speaker") && d.name.to_lowercase().contains("realtek") && d.id != ep.ext_id))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d) && d.is_laptop_hint && !d.is_bluetooth && d.id != ep.ext_id))
            .or_else(|| find_by_hint(&devs, "render", |d| is_clean_render_speaker(d) && !d.is_bluetooth && d.id != ep.ext_id));
        if let Some(d) = &lap_dev {
            ep.lap_id = d.id.clone();
            ep.lap_name = d.name.clone();
        }

        if s.enable_woofer {
            let w_dev = find_by_id(&devs, &s.woofer_device_id, Some("render")).or_else(|| {
                if !s.woofer_device_id.is_empty() {
                    return None;
                }
                find_by_hint(&devs, "render", |d| {
                    let l = d.name.to_lowercase();
                    is_clean_render_speaker(d)
                        && d.id != ep.ext_id
                        && d.id != ep.lap_id
                        && (l.contains("x1") || l.contains("woofer") || l.contains("sub"))
                })
            });
            if let Some(d) = w_dev {
                if d.id != ep.ext_id && d.id != ep.lap_id {
                    ep.woofer_id = d.id;
                    ep.woofer_name = d.name;
                }
            }
        }

        if s.enable_rear {
            let r_dev = find_by_id(&devs, &s.rear_device_id, Some("render")).or_else(|| {
                if !s.rear_device_id.is_empty() {
                    return None;
                }
                find_by_hint(&devs, "render", |d| {
                    is_clean_render_speaker(d)
                        && d.id != ep.ext_id
                        && d.id != ep.lap_id
                        && d.id != ep.woofer_id
                        && d.name.to_lowercase().contains("bt speaker")
                })
                .or_else(|| {
                    find_by_hint(&devs, "render", |d| {
                        is_clean_render_speaker(d)
                            && d.id != ep.ext_id
                            && d.id != ep.lap_id
                            && d.id != ep.woofer_id
                            && d.name.to_lowercase().contains("rear left")
                    })
                })
                .or_else(|| {
                    find_by_hint(&devs, "render", |d| {
                        is_clean_render_speaker(d)
                            && d.is_bluetooth
                            && d.id != ep.ext_id
                            && d.id != ep.lap_id
                            && d.id != ep.woofer_id
                            && !d.name.to_lowercase().contains("tr-sp")
                    })
                })
            });
            if let Some(d) = r_dev {
                if d.id != ep.ext_id && d.id != ep.lap_id && d.id != ep.woofer_id {
                    ep.rear_id = d.id;
                    ep.rear_name = d.name;
                }
            }

            let rr_dev = find_by_id(&devs, &s.rear_right_device_id, Some("render")).or_else(|| {
                if !s.rear_right_device_id.is_empty() {
                    return None;
                }
                find_by_hint(&devs, "render", |d| {
                    let l = d.name.to_lowercase();
                    is_clean_render_speaker(d)
                        && d.id != ep.ext_id
                        && d.id != ep.lap_id
                        && d.id != ep.woofer_id
                        && d.id != ep.rear_id
                        && (l.contains("tr-sp") || l.contains("tr speaker") || l.contains("rear right"))
                })
            });
            if let Some(d) = rr_dev {
                if d.id != ep.ext_id && d.id != ep.lap_id && d.id != ep.woofer_id && d.id != ep.rear_id {
                    ep.rear_right_id = d.id;
                    ep.rear_right_name = d.name;
                }
            }
        }

        if !s.capture_device_id.is_empty() {
            if let Some(cap) = find_by_id(&devs, &s.capture_device_id, None) {
                ep.cap_id = cap.id;
                ep.cap_name = if cap.flow == "render" {
                    format!("{} (Loopback)", cap.name)
                } else {
                    cap.name
                };
            }
        }
        if ep.cap_id.is_empty() && !ep.ext_id.is_empty() {
            ep.cap_id = ep.ext_id.clone();
            ep.cap_name = format!("{} (Loopback)", ep.ext_name);
        }

        ep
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
            self.devices_changed.store(false, Ordering::Relaxed);
            let (s, mode) = {
                let g = self.shared.lock().unwrap();
                (g.settings.clone(), g.mode.clone())
            };
            let ep = self.resolve_endpoints(&s);

            let res = if mode == "live" {
                let cap_lower = ep.cap_name.to_lowercase();
                let is_virtual = ep.cap_id.contains("{0.0.1.")
                    && (cap_lower.contains("cable")
                        || cap_lower.contains("voicemeeter")
                        || cap_lower.contains("virtual"));
                if is_virtual {
                    self.run_virtual_bridge_4ch(&ep, &mut rt)
                } else {
                    self.run_live_loopback(&ep, &mut rt)
                }
            } else {
                self.run_dual_split(&mode, &ep, &mut rt)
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
            rt.bt_rear_out.open(en, &ep.rear_id, TARGET_SAMPLE_RATE);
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
            rt.bt_rear_right_out.open(en, &ep.rear_right_id, TARGET_SAMPLE_RATE);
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
            rt.bt_woofer_out.open(en, &ep.woofer_id, TARGET_SAMPLE_RATE);
        }

        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);
    }

    fn run_live_loopback(&self, initial_ep: &ResolvedEndpoints, rt: &mut EngineDspRuntime) -> Result<(), String> {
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
                g.telemetry = w;
            }
            while !self.stop_requested.load(Ordering::Relaxed) && !self.devices_changed.load(Ordering::Relaxed) {
                if self.shared.lock().unwrap().mode != "live" {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            return Ok(());
        }

        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let cap_dev = get_device_by_id(&en, &ep.cap_id).ok_or_else(|| format!("Capture device unavailable: {}", ep.cap_name))?;
        let lap_dev = get_device_by_id(&en, &ep.lap_id).ok_or_else(|| format!("Laptop Center device unavailable: {}", ep.lap_name))?;
        let is_loopback = ep.cap_id.contains("{0.0.0.");

        let (cap_client, lap_client, cap_ch, cap_sr, cap_float, cap_bits, lap_buf_frames, capture, lap_render, cap_meter):
            (IAudioClient, IAudioClient, usize, i32, bool, u16, u32, IAudioCaptureClient, IAudioRenderClient, Option<IAudioMeterInformation>) = unsafe {
            let cap_c = cap_dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| format!("Capture activate failed: {e}"))?;
            let lap_c = lap_dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| format!("Laptop activate failed: {e}"))?;

            let s_init = self.shared.lock().unwrap().settings.clone();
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

            let ren_ext = make_float_stereo_format(TARGET_SAMPLE_RATE as u32, 2);
            lap_c
                .Initialize(share_mode_shared(), stream_flags_autoconvert(), buf_hns, 0, &ren_ext.Format, None)
                .map_err(|e| format!("Laptop Initialize failed: {e}"))?;
            let lap_bf = lap_c.GetBufferSize().map_err(|e| format!("GetBufferSize failed: {e}"))?;
            let cap_svc = capture_service(&cap_c).ok_or_else(|| "GetService(IAudioCaptureClient) failed.".to_string())?;
            let ren_svc = render_service(&lap_c).ok_or_else(|| "GetService(IAudioRenderClient) failed.".to_string())?;
            let c_meter = if is_loopback { meter_service(&cap_dev) } else { None };
            (cap_c, lap_c, c_ch, c_sr, c_flt, c_bits, lap_bf, cap_svc, ren_svc, c_meter)
        };

        rt.clear_ring();
        rt.center_extractor.reset();
        rt.laptop_eq.reset();
        rt.woofer_crossover.reset();
        rt.rear_filter.reset();
        rt.lap_delay.clear();
        rt.rear_delay.clear();
        rt.rear_right_delay.clear();
        rt.woofer_delay.clear();
        rt.lap_lim_l.reset();
        rt.lap_lim_r.reset();
        rt.rear_lim_l.reset();
        rt.rear_lim_r.reset();
        rt.woofer_lim.reset();

        if !ep.rear_id.is_empty() && !ep.rear_id.eq_ignore_ascii_case(&ep.cap_id) {
            rt.bt_rear_out.open(&en, &ep.rear_id, TARGET_SAMPLE_RATE);
        }
        if !ep.rear_right_id.is_empty()
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.cap_id)
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            rt.bt_rear_right_out.open(&en, &ep.rear_right_id, TARGET_SAMPLE_RATE);
        }
        if !ep.woofer_id.is_empty() && !ep.woofer_id.eq_ignore_ascii_case(&ep.cap_id) {
            rt.bt_woofer_out.open(&en, &ep.woofer_id, TARGET_SAMPLE_RATE);
        }

        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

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

        // Start at unity 1.0x so normal audio never slams into the limiter; ramp up only if APO attenuates loopback
        let init_gain = 1.0_f32;
        let mut auto_loop_gain = init_gain;
        let mut smooth_auto_gain = init_gain;
        let (mut last_in_l, mut last_in_r) = (0.0_f32, 0.0_f32);
        let mut start_fade_mul = 0.0_f32;
        let mut sub_env = 0.0_f32;
        let (mut rear_mid_e, mut rear_side_e, mut rear_env_l, mut rear_env_r) = (1e-6_f32, 1e-6_f32, 1e-6_f32, 1e-6_f32);
        let mut rear_mask_env = 0.0_f32;
        let mut ring_primed = false;
        let mut window_raw_peak = 0.0_f32;
        let mut window_meter_peak = 0.0_f32;
        let mut window_frames = 0usize;
        let mut gain_window_ticks = 0usize;

        let res: Result<(), String> = (|| {
            while !self.stop_requested.load(Ordering::Relaxed) && !self.devices_changed.load(Ordering::Relaxed) {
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
                                    let mut fl = tmp_cap[i * cap_ch];
                                    let mut fr = if cap_ch > 1 { tmp_cap[i * cap_ch + 1] } else { fl };
                                    if cap_ch >= 6 {
                                        let fc = tmp_cap[i * cap_ch + 2];
                                        let lfe = tmp_cap[i * cap_ch + 3];
                                        let sl = tmp_cap[i * cap_ch + 4];
                                        let sr = tmp_cap[i * cap_ch + 5];
                                        fl += 0.707 * fc + 0.5 * lfe + 0.7 * sl;
                                        fr += 0.707 * fc + 0.5 * lfe + 0.7 * sr;
                                    }
                                    let abs_max = fl.abs().max(fr.abs());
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
                                    rt.push_ring(fl * smooth_auto_gain, fr * smooth_auto_gain);
                                }
                            } else if rf > 0 {
                                let lim = (rf as f64) - 1.0;
                                while src_pos < lim {
                                    let idx0 = src_pos.floor() as isize;
                                    let frac = (src_pos - idx0 as f64) as f32;
                                    let (s0l, s0r) = if idx0 < 0 {
                                        (prev_l, prev_r)
                                    } else {
                                        let u0 = idx0 as usize;
                                        let l0 = tmp_cap[u0 * cap_ch];
                                        let r0 = if cap_ch > 1 { tmp_cap[u0 * cap_ch + 1] } else { l0 };
                                        (l0, r0)
                                    };
                                    let u1 = (idx0 + 1) as usize;
                                    let s1l = tmp_cap[u1 * cap_ch];
                                    let s1r = if cap_ch > 1 { tmp_cap[u1 * cap_ch + 1] } else { s1l };
                                    let out_l = s0l + (s1l - s0l) * frac;
                                    let out_r = s0r + (s1r - s0r) * frac;
                                    let abs_max = out_l.abs().max(out_r.abs());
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
                                    rt.push_ring(out_l * smooth_auto_gain, out_r * smooth_auto_gain);
                                    src_pos += src_ratio;
                                }
                                src_pos = (src_pos - rf as f64).max(-1.0);
                                let tail = rf - 1;
                                prev_l = tmp_cap[tail * cap_ch];
                                prev_r = if cap_ch > 1 { tmp_cap[tail * cap_ch + 1] } else { prev_l };
                            }

                            if any_sig {
                                last_audio_time = Instant::now();
                            }
                        }
                        let _ = capture.ReleaseBuffer(read_frames);
                    }
                }

                if rt.ring_fill > 5760 {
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

                let ring_target = target_fill + 240; // Keep >= 5ms cushion in ring while draining 10ms loopback bursts
                if !ring_primed && rt.ring_fill >= ring_target {
                    ring_primed = true;
                    start_fade_mul = 0.0;
                }
                let pkt_flowing = last_audio_time.elapsed() < Duration::from_millis(250);
                if ring_primed && rt.ring_fill == 0 && !pkt_flowing {
                    ring_primed = false;
                    start_fade_mul = 0.0;
                }

                // Feed hardware buffer smoothly while preserving a 5ms ring reserve to prevent WASAPI underruns
                let max_pad = max_render_pad_frames(&s.latency_mode) as usize;
                let desired_write = max_pad.saturating_sub(pad_frames as usize).min(avail_frames);
                let write_frames = if ring_primed && rt.ring_fill > 0 {
                    if pad_frames >= 240 {
                        let cushion_avail = rt.ring_fill.saturating_sub(240);
                        desired_write.min(cushion_avail)
                    } else {
                        avail_frames.min(rt.ring_fill)
                    }
                } else if !ring_primed && !pkt_flowing && last_in_l.abs().max(last_in_r.abs()) > 1e-5 {
                    avail_frames.min(256)
                } else {
                    0
                };

                if write_frames > 0 {
                    let avail_frames = write_frames;
                    if tmp_ren.len() < avail_frames * 2 {
                        tmp_ren.resize(avail_frames * 4, 0.0);
                    }
                    if tmp_rear.len() < avail_frames * 2 {
                        tmp_rear.resize(avail_frames * 4, 0.0);
                    }
                    if tmp_rear_r.len() < avail_frames * 2 {
                        tmp_rear_r.resize(avail_frames * 4, 0.0);
                    }
                    if tmp_woofer.len() < avail_frames * 2 {
                        tmp_woofer.resize(avail_frames * 4, 0.0);
                    }

                    let center_gain = db_to_linear(s.center_gain_db);
                    let phase_sign = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };
                    let lap_delay_s = ((effective_live_lap_ms * TARGET_SAMPLE_RATE as f64) / 1000.0)
                        .clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let master_m = self.master_mute.load(Ordering::Relaxed);
                    let muted = master_m || s.mute_laptop || s.center_algorithm == "off";
                    let eq_on = s.laptop_eq.enabled;
                    let algo = s.center_algorithm.as_str();
                    let focus = s.center_focus.clamp(0.0, 1.0) as f32;

                    let fill_err = rt.ring_fill as isize - target_fill as isize;
                    let mut step_rate = 1.0_f64;
                    if pkt_flowing && rt.ring_fill > target_fill / 2 && fill_err.abs() > 96 {
                        let adj = (fill_err as f64 * 0.000002).clamp(-0.002, 0.002);
                        step_rate = 1.0 + adj;
                        rt.drift_ppm = rt.drift_ppm * 0.985 + (adj * 1_000_000.0) * 0.015;
                    } else {
                        rt.drift_ppm *= 0.95;
                    }

                    rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, s.woofer_crossover_hz);
                    rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);
                    let rear_gain = db_to_linear(s.rear_gain_db);
                    let rear_right_gain = db_to_linear(s.rear_right_gain_db);
                    let woofer_gain = db_to_linear(s.woofer_gain_db);
                    let rear_delay_s = ((s.rear_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0)
                        .clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let rear_right_delay_s = ((s.rear_right_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0)
                        .clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let woofer_delay_s = ((s.woofer_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0)
                        .clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let amb = s.rear_ambient_mix.clamp(0.0, 1.0) as f32;

                    let (mut blk_in_l, mut blk_in_r, mut blk_in_c, mut blk_in_s, mut blk_lap_l, mut blk_lap_r) =
                        (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                    let (mut blk_rear_l, mut blk_rear_r, mut blk_w) = (0.0_f64, 0.0_f64, 0.0_f64);
                    let (mut blk_clip, mut blk_r_clip, mut blk_w_clip) = (false, false, false);

                    for i in 0..avail_frames {
                        let (mut in_l, mut in_r) = if ring_primed && rt.ring_fill > 2 {
                            let (mut l, mut r) = rt.pop_ring(step_rate);
                            if start_fade_mul < 1.0 {
                                start_fade_mul = (start_fade_mul + 1.0 / 256.0).min(1.0);
                                l *= start_fade_mul;
                                r *= start_fade_mul;
                            }
                            last_in_l = l;
                            last_in_r = r;
                            (l, r)
                        } else if ring_primed && rt.ring_fill > 0 {
                            let (mut l, mut r) = rt.pop_ring(1.0);
                            if start_fade_mul < 1.0 {
                                start_fade_mul = (start_fade_mul + 1.0 / 256.0).min(1.0);
                                l *= start_fade_mul;
                                r *= start_fade_mul;
                            }
                            last_in_l = l;
                            last_in_r = r;
                            (l, r)
                        } else {
                            last_in_l *= 0.94;
                            last_in_r *= 0.94;
                            let l = if last_in_l.abs() < 1e-5 { 0.0 } else { last_in_l };
                            let r = if last_in_r.abs() < 1e-5 { 0.0 } else { last_in_r };
                            (l, r)
                        };

                        if s.swap_external_lr {
                            std::mem::swap(&mut in_l, &mut in_r);
                        }

                        let mid = 0.5 * (in_l + in_r);
                        let side = 0.5 * (in_l - in_r);
                        blk_in_l += (in_l * in_l) as f64;
                        blk_in_r += (in_r * in_r) as f64;
                        blk_in_c += (mid * mid) as f64;
                        blk_in_s += (side * side) as f64;

                        let (mut out_l, mut out_r) = if algo == "mirror" {
                            rt.center_extractor.process_sample(in_l, in_r, "mono", focus);
                            (in_l * center_gain * phase_sign, in_r * center_gain * phase_sign)
                        } else if matches!(
                            algo,
                            "mono" | "left_only" | "right_only" | "side_only" | "classic_mid" | "gate_center" | "stft_center"
                        ) {
                            let c = rt.center_extractor.process_sample(in_l, in_r, algo, focus);
                            (c * center_gain * phase_sign, c * center_gain * phase_sign)
                        } else {
                            rt.center_extractor.process_sample(in_l, in_r, "off", focus);
                            (0.0, 0.0)
                        };

                        if s.swap_laptop_lr {
                            std::mem::swap(&mut out_l, &mut out_r);
                        }

                        rt.laptop_eq.process_stereo(&mut out_l, &mut out_r, eq_on);
                        rt.lap_delay.process(&mut out_l, &mut out_r, lap_delay_s);

                        if muted {
                            out_l = 0.0;
                            out_r = 0.0;
                        } else {
                            // -3 dBFS clean headroom for IdeaPad internal speakers so Realtek/Dolby speaker APO never clips
                            out_l = soft_limit(rt.lap_lim_l.process_with_ceil(out_l, 0.70), s.soft_limiter);
                            out_r = soft_limit(rt.lap_lim_r.process_with_ceil(out_r, 0.70), s.soft_limiter);
                            if out_l.abs() > 0.95 || out_r.abs() > 0.95 {
                                blk_clip = true;
                            }
                        }

                        tmp_ren[i * 2] = out_l;
                        tmp_ren[i * 2 + 1] = out_r;
                        blk_lap_l += (out_l * out_l) as f64;
                        blk_lap_r += (out_r * out_r) as f64;

                        rear_mid_e = rear_mid_e * 0.992 + (mid * mid) * 0.008;
                        rear_side_e = rear_side_e * 0.992 + (side * side) * 0.008;
                        rear_env_l = rear_env_l * 0.992 + (in_l * in_l) * 0.008;
                        rear_env_r = rear_env_r * 0.992 + (in_r * in_r) * 0.008;
                        let ms_total = rear_mid_e + rear_side_e + 1e-9;
                        let lr_total = rear_env_l + rear_env_r + 1e-9;
                        let c_act = rt.center_extractor.last_center_activity();
                        let strictness = if amb <= 0.05 { 1.0 } else { (1.0 - amb * 1.3).max(0.25) };
                        let mut c_duck = (1.0 - c_act * (1.8 + strictness * 1.6)).max(0.0);
                        c_duck *= c_duck;
                        let surr_coh = ((rear_side_e - rear_mid_e * if amb <= 0.05 { 1.08 } else { 0.35 }) / ms_total).max(0.0);
                        let surr_gate = (surr_coh * if amb <= 0.05 { 3.5 } else { 2.5 }).min(1.0);
                        let target_rear_mask = if amb > 0.05 { c_duck } else { c_duck * surr_gate };
                        let mask_coeff = if target_rear_mask > rear_mask_env { 0.04 } else { 0.012 };
                        rear_mask_env += (target_rear_mask - rear_mask_env) * mask_coeff;

                        let (mut rl, mut rr) = if amb > 0.05 {
                            let dir_bias = (rear_env_l - rear_env_r) / lr_total;
                            let pan_l = (0.58 + dir_bias * 0.42).clamp(0.18, 1.0);
                            let pan_r = (0.58 - dir_bias * 0.42).clamp(0.18, 1.0);
                            (
                                (side + (in_l - mid * 0.72) * (amb * 1.45)) * rear_mask_env * pan_l,
                                (side + (in_r - mid * 0.72) * (amb * 1.45)) * rear_mask_env * pan_r,
                            )
                        } else {
                            (side * rear_mask_env, side * rear_mask_env)
                        };

                        rt.rear_filter.process_stereo(&mut rl, &mut rr);
                        rl *= rear_gain;
                        rr *= rear_right_gain;
                        let mut dz = 0.0_f32;
                        rt.rear_delay.process(&mut rl, &mut dz, rear_delay_s);
                        dz = 0.0;
                        rt.rear_right_delay.process(&mut rr, &mut dz, rear_right_delay_s);
                        if master_m || s.mute_rear || !s.enable_rear {
                            rl = 0.0;
                        } else {
                            rl = soft_limit(rt.rear_lim_l.process(rl), s.soft_limiter) * 0.94;
                            if rl.abs() > 0.985 {
                                blk_r_clip = true;
                            }
                        }
                        if master_m || s.mute_rear_right || !s.enable_rear {
                            rr = 0.0;
                        } else {
                            rr = soft_limit(rt.rear_lim_r.process(rr), s.soft_limiter) * 0.94;
                            if rr.abs() > 0.985 {
                                blk_r_clip = true;
                            }
                        }
                        if rt.bt_rear_right_out.is_ready() {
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

                        let raw_sub = rt.woofer_crossover.process_mono(mid);
                        let sub_abs = raw_sub.abs();
                        sub_env = if sub_abs > sub_env {
                            sub_env + (sub_abs - sub_env) * 0.08
                        } else {
                            sub_env * 0.9992
                        };
                        let sub_gate = if sub_env > 0.042 {
                            1.0
                        } else if sub_env > 0.022 {
                            (sub_env - 0.022) / 0.020
                        } else {
                            0.0
                        };
                        let sub = raw_sub * sub_gate * woofer_gain;
                        let (mut sub_l, mut sub_r) = (sub, sub);
                        rt.woofer_delay.process(&mut sub_l, &mut sub_r, woofer_delay_s);
                        if master_m || s.mute_woofer || !s.enable_woofer {
                            sub_l = 0.0;
                        } else {
                            sub_l = soft_limit(rt.woofer_lim.process(sub_l), s.soft_limiter) * 0.95;
                            if sub_l.abs() > 0.985 {
                                blk_w_clip = true;
                            }
                        }
                        tmp_woofer[i * 2] = sub_l;
                        tmp_woofer[i * 2 + 1] = sub_l;
                        blk_w += (sub_l * sub_l) as f64;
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
                        "gate_center" => 0.5,
                        _ => 0.0,
                    };
                    let buf_ms = ((rt.ring_fill + pad_frames as usize) as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                    rt.center_extractor.copy_spectrum16(&mut spec_copy);

                    let rr_ready = rt.bt_rear_out.is_ready();
                    let rrr_ready = rt.bt_rear_right_out.is_ready();
                    let wf_ready = rt.bt_woofer_out.is_ready();
                    let conn_count = 1
                        + if !ep.ext_id.is_empty() { 1 } else { 0 }
                        + if rr_ready { 1 } else { 0 }
                        + if rrr_ready { 1 } else { 0 }
                        + if wf_ready { 1 } else { 0 };
                    let gain_tag = if auto_loop_gain > 1.35 {
                        format!(" · +{} dB Auto-Gain", (20.0 * (auto_loop_gain as f64).log10()).round())
                    } else {
                        String::new()
                    };

                    let warn = self.build_windows_mute_warning(&[
                        &ep.ext_id,
                        &ep.lap_id,
                        if rr_ready { &ep.rear_id } else { "" },
                        if rrr_ready { &ep.rear_right_id } else { "" },
                        if wf_ready { &ep.woofer_id } else { "" },
                    ]);
                    let ms = build_media_state(&self.media.lock().unwrap());
                    let mut g = self.shared.lock().unwrap();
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
                    t.drift_ppm = (rt.drift_ppm * 10.0).round() / 10.0;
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
                    t.ext_left = if s.mute_external || self.master_mute.load(Ordering::Relaxed) { 0.0 } else { rms_in_l };
                    t.ext_right = if s.mute_external || self.master_mute.load(Ordering::Relaxed) { 0.0 } else { rms_in_r };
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
                    g.telemetry = t;
                }

                thread::sleep(Duration::from_millis(sleep_ms));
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
        self.bt_rear_ready.store(false, Ordering::Relaxed);
        self.bt_rear_right_ready.store(false, Ordering::Relaxed);
        self.bt_woofer_ready.store(false, Ordering::Relaxed);
        res
    }

    fn run_virtual_bridge_4ch(&self, ep: &ResolvedEndpoints, rt: &mut EngineDspRuntime) -> Result<(), String> {
        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let cap_dev = get_device_by_id(&en, &ep.cap_id).ok_or_else(|| format!("Virtual bridge capture unavailable: {}", ep.cap_name))?;
        let ext_dev = get_device_by_id(&en, &ep.ext_id);
        let lap_dev = if !ep.lap_id.eq_ignore_ascii_case(&ep.ext_id) {
            get_device_by_id(&en, &ep.lap_id)
        } else {
            None
        };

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

        let ren_ext = make_float_stereo_format(TARGET_SAMPLE_RATE as u32, 2);
        let (mut ext_c, mut ext_bf, mut ext_r) = (None, 0u32, None);
        if let Some(d) = ext_dev {
            unsafe {
                if let Ok(c) = d.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                    if c.Initialize(share_mode_shared(), stream_flags_autoconvert(), buf_hns, 0, &ren_ext.Format, None).is_ok() {
                        ext_bf = c.GetBufferSize().unwrap_or(0);
                        ext_r = render_service(&c);
                        ext_c = Some(c);
                    }
                }
            }
        }
        let (mut lap_c, mut lap_bf, mut lap_r) = (None, 0u32, None);
        if let Some(d) = lap_dev {
            unsafe {
                if let Ok(c) = d.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                    if c.Initialize(share_mode_shared(), stream_flags_autoconvert(), buf_hns, 0, &ren_ext.Format, None).is_ok() {
                        lap_bf = c.GetBufferSize().unwrap_or(0);
                        lap_r = render_service(&c);
                        lap_c = Some(c);
                    }
                }
            }
        }

        const MCAP: usize = 16384;
        const MMASK: usize = MCAP - 1;
        let ch_store = cap_ch.clamp(2, 8);
        let mut m_ring = vec![0.0_f32; MCAP * ch_store];
        let (mut m_read, mut m_write, mut m_fill) = (0usize, 0usize, 0usize);

        rt.ext_delay.clear();
        rt.lap_delay.clear();
        rt.laptop_eq.reset();
        rt.center_extractor.reset();

        unsafe {
            let _ = cap_client.Start();
            if let Some(ref c) = ext_c { let _ = c.Start(); }
            if let Some(ref c) = lap_c { let _ = c.Start(); }
        }

        let mut tmp_cap = vec![0.0_f32; 16384];
        let mut ext_out = vec![0.0_f32; 4096];
        let mut lap_out = vec![0.0_f32; 4096];
        let (mut rms_el, mut rms_er, mut rms_ll, mut rms_lr) = (0.0, 0.0, 0.0, 0.0);
        let mut rms_src = [0.0_f64; 6];
        let mut tick = 4;

        while !self.stop_requested.load(Ordering::Relaxed) && !self.devices_changed.load(Ordering::Relaxed) {
            let (s, mode_cur) = {
                let g = self.shared.lock().unwrap();
                (g.settings.clone(), g.mode.clone())
            };
            if mode_cur != "live" {
                break;
            }
            let sleep_ms = sleep_ms_for_mode(&s.latency_mode);
            rt.laptop_eq.configure(TARGET_SAMPLE_RATE as f64, &s.laptop_eq);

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

            let max_pad = max_render_pad_frames(&s.latency_mode);
            let mut ext_pad = 0u32;
            let mut lap_pad = 0u32;
            let mut ext_av = u32::MAX;
            let mut lap_av = u32::MAX;
            unsafe {
                if let Some(ref c) = ext_c {
                    ext_pad = c.GetCurrentPadding().unwrap_or(0);
                    ext_av = ext_bf.saturating_sub(ext_pad).min(max_pad.saturating_sub(ext_pad));
                }
                if let Some(ref c) = lap_c {
                    lap_pad = c.GetCurrentPadding().unwrap_or(0);
                    lap_av = lap_bf.saturating_sub(lap_pad).min(max_pad.saturating_sub(lap_pad));
                }
            }
            let frames = ext_av.min(lap_av);
            if frames != u32::MAX && frames > 0 {
                let nf = frames as usize;
                if ext_out.len() < nf * 2 { ext_out.resize(nf * 4, 0.0); }
                if lap_out.len() < nf * 2 { lap_out.resize(nf * 4, 0.0); }
                let ext_g = db_to_linear(s.external_gain_db);
                let lap_g = db_to_linear(s.center_gain_db);
                let phase = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };
                let ext_ds = ((s.external_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                let lap_ds = ((s.laptop_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                let eq_on = s.laptop_eq.enabled;
                let master_m = self.master_mute.load(Ordering::Relaxed);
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
                                "gate_center"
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
                            fl = m_ring[off];
                            fr = m_ring[off + 1];
                            if ch_store >= 3 { fc = m_ring[off + 2]; }
                            if ch_store >= 4 { lfe = m_ring[off + 3]; }
                            if ch_store >= 6 { sl = m_ring[off + 4]; sr = m_ring[off + 5]; }
                            if ch_store >= 8 { bl = m_ring[off + 6]; br = m_ring[off + 7]; }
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
                    rt.ext_delay.process(&mut el, &mut er, ext_ds);
                    rt.lap_delay.process(&mut ll, &mut lr, lap_ds);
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
                }

                unsafe {
                    if let Some(ref r) = ext_r {
                        if let Ok(p) = r.GetBuffer(frames) {
                            ptr::copy_nonoverlapping(ext_out.as_ptr(), p as *mut f32, nf * 2);
                            let _ = r.ReleaseBuffer(frames, 0);
                        }
                    }
                    if let Some(ref r) = lap_r {
                        if let Ok(p) = r.GetBuffer(frames) {
                            ptr::copy_nonoverlapping(lap_out.as_ptr(), p as *mut f32, nf * 2);
                            let _ = r.ReleaseBuffer(frames, 0);
                        }
                    }
                }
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
                let mut t = EngineTelemetry::default();
                t.running = true;
                t.mode = "live".to_string();
                t.status = "4-Ch Sync Bridge · Zero Echo".to_string();
                t.sample_rate = TARGET_SAMPLE_RATE;
                t.signal_detected = (rms_el + rms_er + rms_ll + rms_lr) > 0.002;
                t.buffer_fill_ms = ((m_fill as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64) * 10.0).round() / 10.0;
                t.estimated_latency_ms = (((ext_pad.max(lap_pad) as f64) * 1000.0 / TARGET_SAMPLE_RATE as f64) * 10.0).round() / 10.0;
                t.capture_device_name = ep.cap_name.clone();
                t.external_device_name = ep.ext_name.clone();
                t.center_device_name = ep.lap_name.clone();
                t.active_capture_id = ep.cap_id.clone();
                t.active_external_id = ep.ext_id.clone();
                t.active_center_id = ep.lap_id.clone();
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
            thread::sleep(Duration::from_millis(sleep_ms));
        }

        unsafe {
            let _ = cap_client.Stop();
            if let Some(ref c) = ext_c { let _ = c.Stop(); }
            if let Some(ref c) = lap_c { let _ = c.Stop(); }
        }
        Ok(())
    }

    fn run_dual_split(&self, mode: &str, initial_ep: &ResolvedEndpoints, rt: &mut EngineDspRuntime) -> Result<(), String> {
        let mut ep = initial_ep.clone();
        if ep.ext_id.is_empty() && ep.lap_id.is_empty() {
            return Err("No active render audio devices found.".to_string());
        }

        let en = create_enumerator().map_err(|e| format!("COM enumerator failed: {e}"))?;
        let s_init = self.shared.lock().unwrap().settings.clone();
        let buf_hns = buffer_hns_for_mode(&s_init.latency_mode);
        let ren_ext = make_float_stereo_format(TARGET_SAMPLE_RATE as u32, 2);

        let (mut ext_client, mut ext_bf, mut ext_render) = (None, 0u32, None);
        if !ep.ext_id.is_empty() {
            if let Some(dev) = get_device_by_id(&en, &ep.ext_id) {
                unsafe {
                    if let Ok(c) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                        if c.Initialize(share_mode_shared(), stream_flags_autoconvert(), buf_hns, 0, &ren_ext.Format, None).is_ok() {
                            ext_bf = c.GetBufferSize().unwrap_or(0);
                            ext_render = render_service(&c);
                            ext_client = Some(c);
                        }
                    }
                }
            }
        }

        let (mut lap_client, mut lap_bf, mut lap_render) = (None, 0u32, None);
        if !ep.lap_id.is_empty() && !ep.lap_id.eq_ignore_ascii_case(&ep.ext_id) {
            if let Some(dev) = get_device_by_id(&en, &ep.lap_id) {
                unsafe {
                    if let Ok(c) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                        if c.Initialize(share_mode_shared(), stream_flags_autoconvert(), buf_hns, 0, &ren_ext.Format, None).is_ok() {
                            lap_bf = c.GetBufferSize().unwrap_or(0);
                            lap_render = render_service(&c);
                            lap_client = Some(c);
                        }
                    }
                }
            }
        }

        if ext_render.is_none() && lap_render.is_none() {
            return Err("Could not initialize output speakers.".to_string());
        }

        if !ep.rear_id.is_empty() && !ep.rear_id.eq_ignore_ascii_case(&ep.ext_id) && !ep.rear_id.eq_ignore_ascii_case(&ep.lap_id) {
            rt.bt_rear_out.open(&en, &ep.rear_id, TARGET_SAMPLE_RATE);
        }
        if !ep.rear_right_id.is_empty()
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.ext_id)
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.lap_id)
            && !ep.rear_right_id.eq_ignore_ascii_case(&ep.rear_id)
        {
            rt.bt_rear_right_out.open(&en, &ep.rear_right_id, TARGET_SAMPLE_RATE);
        }
        if !ep.woofer_id.is_empty()
            && !ep.woofer_id.eq_ignore_ascii_case(&ep.ext_id)
            && !ep.woofer_id.eq_ignore_ascii_case(&ep.lap_id)
            && !ep.woofer_id.eq_ignore_ascii_case(&ep.rear_id)
            && !ep.woofer_id.eq_ignore_ascii_case(&ep.rear_right_id)
        {
            rt.bt_woofer_out.open(&en, &ep.woofer_id, TARGET_SAMPLE_RATE);
        }

        self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
        self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
        self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

        rt.ext_delay.clear();
        rt.lap_delay.clear();
        rt.rear_delay.clear();
        rt.rear_right_delay.clear();
        rt.woofer_delay.clear();
        rt.stft_align_delay.clear();
        rt.laptop_eq.reset();
        rt.woofer_crossover.reset();
        rt.rear_filter.reset();
        rt.center_extractor.reset();
        rt.ext_lim_l.reset();
        rt.ext_lim_r.reset();
        rt.lap_lim_l.reset();
        rt.lap_lim_r.reset();
        rt.rear_lim_l.reset();
        rt.rear_lim_r.reset();
        rt.woofer_lim.reset();

        unsafe {
            if let Some(ref c) = ext_client { let _ = c.Start(); }
            if let Some(ref c) = lap_client { let _ = c.Start(); }
        }

        let mut ext_out = vec![0.0_f32; 8192];
        let mut lap_out = vec![0.0_f32; 8192];
        let mut rear_out = vec![0.0_f32; 8192];
        let mut rear_right_out = vec![0.0_f32; 8192];
        let mut woofer_out = vec![0.0_f32; 8192];
        let mut media_buf = vec![0.0_f32; 32768];
        let mut spec = [0.0_f64; 16];
        let (mut rms_ext_l, mut rms_ext_r, mut rms_lap_l, mut rms_lap_r, mut rms_rear_l, mut rms_rear_r, mut rms_woofer) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let mut rms_src = [0.0_f64; 6];
        let mut telemetry_tick = 4;
        let mut seen_tester_epoch = 0u64;

        let res: Result<(), String> = (|| {
            while !self.stop_requested.load(Ordering::Relaxed) && !self.devices_changed.load(Ordering::Relaxed) {
                let (s, mode_cur, t_playing, t_channel, t_pan, t_vol, t_epoch) = {
                    let g = self.shared.lock().unwrap();
                    (
                        g.settings.clone(),
                        g.mode.clone(),
                        g.tester_playing,
                        g.tester_channel.clone(),
                        g.tester_pan,
                        g.tester_volume,
                        self.tester_epoch.load(Ordering::Relaxed),
                    )
                };
                if mode_cur != mode {
                    break;
                }
                if t_epoch != seen_tester_epoch {
                    seen_tester_epoch = t_epoch;
                    rt.test_env_clock = 0.0;
                }

                let sleep_ms = sleep_ms_for_mode(&s.latency_mode);
                rt.laptop_eq.configure(TARGET_SAMPLE_RATE as f64, &s.laptop_eq);
                rt.woofer_crossover.configure(TARGET_SAMPLE_RATE as f64, s.woofer_crossover_hz);
                rt.rear_filter.configure(TARGET_SAMPLE_RATE as f64, s.rear_low_pass_hz);

                let ext_id_snap = ep.ext_id.clone();
                let lap_id_snap = ep.lap_id.clone();
                self.try_auto_reconnect_bt(&en, &s, &ext_id_snap, &lap_id_snap, &mut ep, rt);

                let (mut ext_pad, mut lap_pad) = (0u32, 0u32);
                let mut ext_avail = u32::MAX;
                let mut lap_avail = u32::MAX;

                unsafe {
                    if let Some(ref c) = ext_client {
                        ext_pad = c.GetCurrentPadding().map_err(|_| "External speakers disconnected.".to_string())?;
                        ext_avail = ext_bf.saturating_sub(ext_pad);
                    }
                    if let Some(ref c) = lap_client {
                        lap_pad = c.GetCurrentPadding().map_err(|_| "Laptop speakers disconnected.".to_string())?;
                        lap_avail = lap_bf.saturating_sub(lap_pad);
                    }
                }

                let mut frames = ext_avail.min(lap_avail);
                if frames == u32::MAX {
                    frames = 0;
                }
                if frames > 2048 {
                    frames = 2048;
                }

                if frames > 0 {
                    let nf = frames as usize;
                    if ext_out.len() < nf * 2 { ext_out.resize(nf * 4, 0.0); }
                    if lap_out.len() < nf * 2 { lap_out.resize(nf * 4, 0.0); }
                    if rear_out.len() < nf * 2 { rear_out.resize(nf * 4, 0.0); }
                    if rear_right_out.len() < nf * 2 { rear_right_out.resize(nf * 4, 0.0); }
                    if woofer_out.len() < nf * 2 { woofer_out.resize(nf * 4, 0.0); }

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
                                let got = dec.read_frames(&mut media_buf, nf);
                                if got == 0 && dec.end_of_stream {
                                    mh.playing = false;
                                }
                                read_media = true;
                            }
                        }
                    }

                    let master_m = self.master_mute.load(Ordering::Relaxed);
                    let ext_gain = db_to_linear(s.external_gain_db);
                    let lap_gain = db_to_linear(s.center_gain_db);
                    let rear_gain = db_to_linear(s.rear_gain_db);
                    let rear_right_gain = db_to_linear(s.rear_right_gain_db);
                    let woofer_gain = db_to_linear(s.woofer_gain_db);
                    let lap_phase = if s.invert_center_phase { -1.0_f32 } else { 1.0_f32 };

                    let has_ext = ext_render.is_some() && !master_m && !s.mute_external;
                    let has_lap = lap_render.is_some() && !master_m && !s.mute_laptop;
                    let has_rear_l = rt.bt_rear_out.is_ready() && s.enable_rear && !master_m && !s.mute_rear;
                    let has_rear_r = rt.bt_rear_right_out.is_ready() && s.enable_rear && !master_m && !s.mute_rear_right;
                    let has_woofer = rt.bt_woofer_out.is_ready() && s.enable_woofer && !master_m && !s.mute_woofer;
                    let any_bt_active =
                        rt.bt_rear_out.is_ready() || rt.bt_rear_right_out.is_ready() || rt.bt_woofer_out.is_ready();

                    let eff_ext_delay_ms = if any_bt_active { s.external_delay_ms } else { 0.0 };
                    let eff_lap_delay_ms = if any_bt_active {
                        s.laptop_delay_ms
                    } else {
                        (s.laptop_delay_ms - s.external_delay_ms).max(0.0)
                    };
                    let ext_delay_s = ((eff_ext_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let lap_delay_s = ((eff_lap_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let rear_delay_s = ((s.rear_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let rear_right_delay_s = ((s.rear_right_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;
                    let woofer_delay_s = ((s.woofer_delay_ms * TARGET_SAMPLE_RATE as f64) / 1000.0).clamp(0.0, (MAX_DELAY_SAMPLES - 2) as f64) as usize;

                    let eq_on = s.laptop_eq.enabled;
                    let mat = &s.matrix;

                    let (mut b_el, mut b_er, mut b_ll, mut b_lr, mut b_rl, mut b_rr, mut b_w) =
                        (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                    let mut b_src = [0.0_f64; 6];
                    let (mut ext_clip, mut lap_clip, mut rear_clip, mut woofer_clip) =
                        (false, false, false, false);
                    let (mut pan_acc, mut c_act_acc) = (0.0_f32, 0.0_f32);

                    for i in 0..nf {
                        let (mut fl, mut fr, mut fc, mut lfe, mut sl, mut sr, mut bl, mut br) =
                            (0.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

                        if mode == "test" && t_playing {
                            rt.generate_test_sample(&t_channel, t_pan, t_vol, &mut fl, &mut fr, &mut fc, &mut lfe, &mut sl, &mut sr);
                        } else if read_media && m_ch > 0 {
                            let off = i * m_ch;
                            if m_ch == 1 {
                                fc = media_buf[off] * m_vol;
                            } else if m_ch == 2 {
                                let l2 = media_buf[off] * m_vol;
                                let r2 = media_buf[off + 1] * m_vol;
                                let eff_algo = if s.center_algorithm.is_empty() {
                                    "stft_center"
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
                                fl = media_buf[off] * m_vol;
                                fr = media_buf[off + 1] * m_vol;
                                fc = media_buf[off + 2] * m_vol;
                                if m_ch >= 4 { lfe = media_buf[off + 3] * m_vol; }
                                if m_ch >= 6 { sl = media_buf[off + 4] * m_vol; sr = media_buf[off + 5] * m_vol; }
                                if m_ch >= 8 { bl = media_buf[off + 6] * m_vol; br = media_buf[off + 7] * m_vol; }
                            }
                        }

                        let side = 0.5 * (fl - fr);
                        b_src[0] += (fl * fl) as f64;
                        b_src[1] += (fr * fr) as f64;
                        b_src[2] += (fc * fc) as f64;
                        b_src[3] += (lfe * lfe) as f64;
                        b_src[4] += (sl * sl) as f64;
                        b_src[5] += (sr * sr) as f64;

                        let mut el = mix_channel(&mat.ext_left, fl, fr, fc, lfe, sl, sr, bl, br, side);
                        let mut er = mix_channel(&mat.ext_right, fl, fr, fc, lfe, sl, sr, bl, br, side);
                        let mut ll = mix_channel(&mat.lap_left, fl, fr, fc, lfe, sl, sr, bl, br, side);
                        let mut lr = mix_channel(&mat.lap_right, fl, fr, fc, lfe, sl, sr, bl, br, side);

                        if mode == "media" {
                            if !has_woofer && lfe != 0.0 {
                                if has_ext {
                                    el += 0.55 * lfe;
                                    er += 0.55 * lfe;
                                } else if has_lap {
                                    ll += 0.45 * lfe;
                                    lr += 0.45 * lfe;
                                }
                            }
                            if !has_rear_l && (sl != 0.0 || bl != 0.0) {
                                let left_sur = sl + bl;
                                if has_ext { el += 0.62 * left_sur; } else if has_lap { ll += 0.55 * left_sur; }
                            }
                            if !has_rear_r && (sr != 0.0 || br != 0.0) {
                                let right_sur = sr + br;
                                if has_ext { er += 0.62 * right_sur; } else if has_lap { lr += 0.55 * right_sur; }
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
                        if s.swap_external_lr { std::mem::swap(&mut el, &mut er); }
                        if s.swap_laptop_lr { std::mem::swap(&mut ll, &mut lr); }

                        rt.laptop_eq.process_stereo(&mut ll, &mut lr, eq_on);
                        rt.ext_delay.process(&mut el, &mut er, ext_delay_s);
                        rt.lap_delay.process(&mut ll, &mut lr, lap_delay_s);

                        if master_m || s.mute_external {
                            el = 0.0;
                            er = 0.0;
                        } else {
                            el = soft_limit(rt.ext_lim_l.process(el), s.soft_limiter);
                            er = soft_limit(rt.ext_lim_r.process(er), s.soft_limiter);
                            if el.abs() > 0.985 || er.abs() > 0.985 {
                                ext_clip = true;
                            }
                        }

                        if master_m || s.mute_laptop {
                            ll = 0.0;
                            lr = 0.0;
                        } else {
                            ll = soft_limit(rt.lap_lim_l.process_with_ceil(ll, 0.72), s.soft_limiter);
                            lr = soft_limit(rt.lap_lim_r.process_with_ceil(lr, 0.72), s.soft_limiter);
                            if ll.abs() > 0.95 || lr.abs() > 0.95 {
                                lap_clip = true;
                            }
                        }

                        ext_out[i * 2] = el;
                        ext_out[i * 2 + 1] = er;
                        lap_out[i * 2] = ll;
                        lap_out[i * 2 + 1] = lr;
                        b_el += (el * el) as f64;
                        b_er += (er * er) as f64;
                        b_ll += (ll * ll) as f64;
                        b_lr += (lr * lr) as f64;

                        let mut rl = mix_channel(&mat.rear_left, fl, fr, fc, lfe, sl, sr, bl, br, side);
                        let mut rr = mix_channel(&mat.rear_right, fl, fr, fc, lfe, sl, sr, bl, br, side);
                        if mode == "test" && t_playing && t_channel == "sync" {
                            rl = fl;
                            rr = fr;
                        } else {
                            rt.rear_filter.process_stereo(&mut rl, &mut rr);
                        }
                        rl *= rear_gain;
                        rr *= rear_right_gain;
                        let mut dz = 0.0_f32;
                        rt.rear_delay.process(&mut rl, &mut dz, rear_delay_s);
                        dz = 0.0;
                        rt.rear_right_delay.process(&mut rr, &mut dz, rear_right_delay_s);

                        if master_m || s.mute_rear || !s.enable_rear {
                            rl = 0.0;
                        } else {
                            rl = soft_limit(rt.rear_lim_l.process(rl), s.soft_limiter) * 0.94;
                            if rl.abs() > 0.985 {
                                rear_clip = true;
                            }
                        }
                        if master_m || s.mute_rear_right || !s.enable_rear {
                            rr = 0.0;
                        } else {
                            rr = soft_limit(rt.rear_lim_r.process(rr), s.soft_limiter) * 0.94;
                            if rr.abs() > 0.985 {
                                rear_clip = true;
                            }
                        }

                        if rt.bt_rear_right_out.is_ready() {
                            rear_out[i * 2] = rl;
                            rear_out[i * 2 + 1] = rl;
                            rear_right_out[i * 2] = rr;
                            rear_right_out[i * 2 + 1] = rr;
                        } else {
                            rear_out[i * 2] = rl;
                            rear_out[i * 2 + 1] = rr;
                            rear_right_out[i * 2] = 0.0;
                            rear_right_out[i * 2 + 1] = 0.0;
                        }
                        b_rl += (rl * rl) as f64;
                        b_rr += (rr * rr) as f64;

                        let w_raw = mix_channel(&mat.woofer, fl, fr, fc, lfe, sl, sr, bl, br, side);
                        let w_filt = if mode == "test" && t_playing && t_channel == "sync" {
                            fc
                        } else {
                            rt.woofer_crossover.process_mono(w_raw)
                        };
                        let (mut wl, mut wr) = (w_filt * woofer_gain, w_filt * woofer_gain);
                        rt.woofer_delay.process(&mut wl, &mut wr, woofer_delay_s);
                        if master_m || s.mute_woofer || !s.enable_woofer {
                            wl = 0.0;
                        } else {
                            wl = soft_limit(rt.woofer_lim.process(wl), s.soft_limiter) * 0.95;
                            if wl.abs() > 0.985 {
                                woofer_clip = true;
                            }
                        }
                        woofer_out[i * 2] = wl;
                        woofer_out[i * 2 + 1] = wl;
                        b_w += (wl * wl) as f64;

                        let lr_sum = fl.abs() + fr.abs() + fc.abs() + 1e-6;
                        pan_acc += (fr.abs() - fl.abs()) / lr_sum;
                        c_act_acc += fc.abs() / lr_sum;
                    }

                    unsafe {
                        if let Some(ref r) = ext_render {
                            if let Ok(p) = r.GetBuffer(frames) {
                                ptr::copy_nonoverlapping(ext_out.as_ptr(), p as *mut f32, nf * 2);
                                let _ = r.ReleaseBuffer(frames, 0);
                            }
                        }
                        if let Some(ref r) = lap_render {
                            if let Ok(p) = r.GetBuffer(frames) {
                                ptr::copy_nonoverlapping(lap_out.as_ptr(), p as *mut f32, nf * 2);
                                let _ = r.ReleaseBuffer(frames, 0);
                            }
                        }
                    }

                    rt.bt_rear_out.push_and_drain(&rear_out, nf);
                    rt.bt_rear_right_out.push_and_drain(&rear_right_out, nf);
                    rt.bt_woofer_out.push_and_drain(&woofer_out, nf);

                    self.bt_rear_ready.store(rt.bt_rear_out.is_ready(), Ordering::Relaxed);
                    self.bt_rear_right_ready.store(rt.bt_rear_right_out.is_ready(), Ordering::Relaxed);
                    self.bt_woofer_ready.store(rt.bt_woofer_out.is_ready(), Ordering::Relaxed);

                    let inv = 1.0 / (nf as f64);
                    rms_ext_l = smooth_meter(rms_ext_l, (b_el * inv).sqrt());
                    rms_ext_r = smooth_meter(rms_ext_r, (b_er * inv).sqrt());
                    rms_lap_l = smooth_meter(rms_lap_l, (b_ll * inv).sqrt());
                    rms_lap_r = smooth_meter(rms_lap_r, (b_lr * inv).sqrt());
                    rms_rear_l = smooth_meter(rms_rear_l, (b_rl * inv).sqrt());
                    rms_rear_r = smooth_meter(rms_rear_r, (b_rr * inv).sqrt());
                    rms_woofer = smooth_meter(rms_woofer, (b_w * inv).sqrt());
                    for k in 0..6 {
                        rms_src[k] = smooth_meter(rms_src[k], (b_src[k] * inv).sqrt());
                    }

                    telemetry_tick += 1;
                    if telemetry_tick >= 5 {
                        telemetry_tick = 0;
                        rt.center_extractor.copy_spectrum16(&mut spec);
                        for b in 0..16 {
                            let curve = 1.0 - (b as f64 - 6.0).abs() / 10.0;
                            spec[b] = (spec[b] * 0.85).max(((rms_lap_l + rms_lap_r) * 0.9 * curve).min(1.0));
                        }
                        let rr_ready = rt.bt_rear_out.is_ready();
                        let rrr_ready = rt.bt_rear_right_out.is_ready();
                        let wf_ready = rt.bt_woofer_out.is_ready();
                        let active_count = (if ext_render.is_some() { 1 } else { 0 })
                            + (if lap_render.is_some() { 1 } else { 0 })
                            + (if rr_ready { 1 } else { 0 })
                            + (if rrr_ready { 1 } else { 0 })
                            + (if wf_ready { 1 } else { 0 });

                        let mut ms = build_media_state(&self.media.lock().unwrap());
                        let pad_ms = (ext_pad.max(lap_pad) as f64) * 1000.0 / (TARGET_SAMPLE_RATE as f64);
                        if ms.loaded && ms.playing {
                            let out_lat_sec = (eff_ext_delay_ms.max(eff_lap_delay_ms) + pad_ms) / 1000.0;
                            ms.position_sec = (ms.position_sec - out_lat_sec).max(0.0);
                        }

                        let warn = self.build_windows_mute_warning(&[
                            &ep.ext_id,
                            &ep.lap_id,
                            if rr_ready { &ep.rear_id } else { "" },
                            if rrr_ready { &ep.rear_right_id } else { "" },
                            if wf_ready { &ep.woofer_id } else { "" },
                        ]);

                        let mut g = self.shared.lock().unwrap();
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
                        t.signal_detected = (rms_ext_l + rms_ext_r + rms_lap_l + rms_lap_r + rms_rear_l + rms_rear_r + rms_woofer) > 0.002;
                        t.estimated_latency_ms = ((pad_ms + eff_ext_delay_ms.max(eff_lap_delay_ms)) * 10.0).round() / 10.0;
                        t.buffer_fill_ms = (pad_ms * 10.0).round() / 10.0;
                        t.external_device_name = ep.ext_name.clone();
                        t.center_device_name = ep.lap_name.clone();
                        t.rear_device_name = if rr_ready { ep.rear_name.clone() } else { "Not connected".to_string() };
                        t.rear_right_device_name = if rrr_ready { ep.rear_right_name.clone() } else { "Not connected".to_string() };
                        t.woofer_device_name = if wf_ready { ep.woofer_name.clone() } else { "Not connected".to_string() };
                        t.warning = warn;
                        t.active_external_id = ep.ext_id.clone();
                        t.active_center_id = ep.lap_id.clone();
                        t.active_rear_id = if rr_ready { ep.rear_id.clone() } else { String::new() };
                        t.active_rear_right_id = if rrr_ready { ep.rear_right_id.clone() } else { String::new() };
                        t.active_woofer_id = if wf_ready { ep.woofer_id.clone() } else { String::new() };
                        t.in_left = rms_src[0]; t.in_right = rms_src[1]; t.in_center = rms_src[2];
                        t.in_side = rms_src[4].max(rms_src[5]);
                        t.ext_left = if ext_render.is_some() { rms_ext_l } else { 0.0 };
                        t.ext_right = if ext_render.is_some() { rms_ext_r } else { 0.0 };
                        t.lap_left = if lap_render.is_some() { rms_lap_l } else { 0.0 };
                        t.lap_right = if lap_render.is_some() { rms_lap_r } else { 0.0 };
                        t.rear_left = if rr_ready { rms_rear_l } else { 0.0 };
                        t.rear_right = if rrr_ready { rms_rear_r } else { 0.0 };
                        t.woofer_level = if wf_ready { rms_woofer } else { 0.0 };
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
                }

                thread::sleep(Duration::from_millis(sleep_ms));
            }
            Ok(())
        })();

        unsafe {
            if let Some(ref c) = ext_client { let _ = c.Stop(); }
            if let Some(ref c) = lap_client { let _ = c.Stop(); }
        }
        rt.bt_rear_out.close();
        rt.bt_rear_right_out.close();
        rt.bt_woofer_out.close();
        self.bt_rear_ready.store(false, Ordering::Relaxed);
        self.bt_rear_right_ready.store(false, Ordering::Relaxed);
        self.bt_woofer_ready.store(false, Ordering::Relaxed);
        res
    }
}

impl Drop for AudioRouter {
    fn drop(&mut self) {
        self.stop();
        self.media.lock().unwrap().decoder = None;
    }
}

struct EngineDspRuntime {
    center_extractor: CenterExtractor,
    laptop_eq: SpeakerEqChain,
    woofer_crossover: SubwooferCrossover,
    rear_filter: RearSurroundFilter,
    ext_delay: StereoDelayLine,
    lap_delay: StereoDelayLine,
    rear_delay: StereoDelayLine,
    rear_right_delay: StereoDelayLine,
    woofer_delay: StereoDelayLine,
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
    ring_read_pos: usize,
    ring_write_pos: usize,
    ring_fill: usize,
    drift_frac: f64,
    drift_ppm: f64,
    bt_rear_out: BtA2dpOutput,
    bt_rear_right_out: BtA2dpOutput,
    bt_woofer_out: BtA2dpOutput,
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
            ext_delay: StereoDelayLine::new(MAX_DELAY_SAMPLES),
            lap_delay: StereoDelayLine::new(MAX_DELAY_SAMPLES),
            rear_delay: StereoDelayLine::new(MAX_DELAY_SAMPLES),
            rear_right_delay: StereoDelayLine::new(MAX_DELAY_SAMPLES),
            woofer_delay: StereoDelayLine::new(MAX_DELAY_SAMPLES),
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
            ring_read_pos: 0,
            ring_write_pos: 0,
            ring_fill: 0,
            drift_frac: 0.0,
            drift_ppm: 0.0,
            bt_rear_out: BtA2dpOutput::new(),
            bt_rear_right_out: BtA2dpOutput::new(),
            bt_woofer_out: BtA2dpOutput::new(),
            test_phase: 0.0,
            test_sub_phase: 0.0,
            test_env_clock: 0.0,
            noise_seed: 2463534242,
            pink_b0: 0.0,
            pink_b1: 0.0,
            pink_b2: 0.0,
        }
    }

    fn clear_ring(&mut self) {
        self.ring_l.fill(0.0);
        self.ring_r.fill(0.0);
        self.ring_read_pos = 0;
        self.ring_write_pos = 0;
        self.ring_fill = 0;
        self.drift_frac = 0.0;
        self.drift_ppm = 0.0;
    }

    #[inline]
    fn push_ring(&mut self, l: f32, r: f32) {
        if self.ring_fill >= RING_CAPACITY - 2 {
            self.ring_read_pos = (self.ring_read_pos + 1) & RING_MASK;
            self.ring_fill -= 1;
        }
        self.ring_l[self.ring_write_pos] = l;
        self.ring_r[self.ring_write_pos] = r;
        self.ring_write_pos = (self.ring_write_pos + 1) & RING_MASK;
        self.ring_fill += 1;
    }

    #[inline]
    fn pop_ring(&mut self, step: f64) -> (f32, f32) {
        let idx0 = self.ring_read_pos;
        if (step - 1.0).abs() < 1e-6 {
            // Bit-exact integer sample passthrough when clocks match (zero SRC distortion)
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
            let m = self.test_env_clock % 0.75;
            let env = if m < 0.024 { (-m * 160.0).exp() as f32 } else { 0.0 };
            self.test_phase = (self.test_phase + 2.0 * PI * 1450.0 * dt) % (2.0 * PI);
            self.test_sub_phase = (self.test_sub_phase + 2.0 * PI * 138.0 * dt) % (2.0 * PI);
            let sig = ((self.test_phase.sin() * 0.75 + (self.test_phase * 2.0).sin() * 0.25) as f32) * env * vol * 1.25;
            *fl = sig; *fr = sig; *fc = sig; *sl = sig; *sr = sig;
            let lfe_env = if m < 0.14 { (-m * 20.0).exp() as f32 } else { 0.0 };
            *lfe = (self.test_sub_phase.sin() as f32) * lfe_env * vol * 1.35;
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

fn is_clean_render_speaker(d: &AudioDeviceInfo) -> bool {
    let n = d.name.to_lowercase();
    !(n.contains("hands-free")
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
        "ultra" | "low" => 140_000,
        "smooth" | "safe" => 360_000,
        _ => 180_000,
    }
}

fn target_ring_frames(latency_mode: &str) -> usize {
    match latency_mode {
        "ultra" | "low" => 384,
        "smooth" | "safe" => 960,
        _ => 480,
    }
}

fn max_render_pad_frames(latency_mode: &str) -> u32 {
    match latency_mode {
        "ultra" | "low" => 480,
        "smooth" | "safe" => 1152,
        _ => 640,
    }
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
