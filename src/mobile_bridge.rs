use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::models::{is_mobile_device_id, AudioDeviceInfo, OutputBus, SpeakerRole};

pub const DEFAULT_MOBILE_PORT: u16 = 48250;
const WS_MAGIC: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const AUDIO_PKT_MAGIC: [u8; 4] = *b"CSM1";
const MOBILE_CHUNK_FRAMES: usize = 480; // Fixed 10 ms stereo frames @ 48 kHz (low latency, zero TCP stall bloat)
const MAX_QUEUED_PCM_PKTS: usize = 4; // Cap queued PCM to <= 40 ms so Wi-Fi never builds lag backlog

#[derive(Clone, Debug, Default)]
pub struct UsbPhoneStatus {
    pub adb_exe_found: bool,
    pub adb_device_models: Vec<String>,
    pub usb_tether_ips: Vec<String>,
    pub usb_mtp_names: Vec<String>,
    pub summary: String,
}

impl UsbPhoneStatus {
    pub fn has_authorized_adb(&self) -> bool {
        self.adb_device_models
            .iter()
            .any(|m| !m.contains("Allow USB debugging"))
    }

    pub fn is_any_usb_connected(&self) -> bool {
        !self.adb_device_models.is_empty()
            || !self.usb_tether_ips.is_empty()
            || !self.usb_mtp_names.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct LanEndpointUrl {
    pub adapter: String,
    pub url: String,
}

#[derive(Clone, Debug)]
pub struct ConnectedMobileClient {
    pub device_id: String,
    pub name: String,
    pub remote_ip: String,
    pub user_agent_short: String,
    pub volume_pct: i32,
    pub muted: bool,
    pub rtt_ms: f64,
    pub phone_buf_ms: f64,
    pub output_lat_ms: f64,
    pub base_lat_ms: f64,
    pub est_path_ms: f64,
    pub applied_delay_ms: f64,
    pub role_label: String,
    pub live_level: f64,
}

#[derive(Clone, Debug)]
pub struct MobileRoleState {
    pub role: SpeakerRole,
    pub bus: OutputBus,
}

enum MobileOutbound {
    Pcm(Vec<u8>),
    Text(String),
    Close,
}

#[derive(Default)]
struct MobileTxInner {
    ctrl: VecDeque<String>,
    pcm: VecDeque<Vec<u8>>,
    closed: bool,
}

#[derive(Clone, Default)]
struct MobileTxQueue {
    inner: Arc<(Mutex<MobileTxInner>, Condvar)>,
}

impl MobileTxQueue {
    fn new() -> Self {
        Self::default()
    }

    fn try_send(&self, msg: MobileOutbound) -> Result<(), ()> {
        let (lock, cv) = &*self.inner;
        let mut g = lock.lock().unwrap();
        if g.closed {
            return Err(());
        }
        match msg {
            MobileOutbound::Text(t) => {
                if g.ctrl.len() < 24 {
                    g.ctrl.push_back(t);
                }
            }
            MobileOutbound::Pcm(p) => {
                // Drop oldest stale PCM when Wi-Fi TCP backs up >60 ms so audio never drifts seconds late
                while g.pcm.len() >= MAX_QUEUED_PCM_PKTS {
                    g.pcm.pop_front();
                }
                g.pcm.push_back(p);
            }
            MobileOutbound::Close => {
                g.closed = true;
            }
        }
        cv.notify_one();
        Ok(())
    }

    fn recv_timeout(&self, wait: Duration) -> Option<MobileOutbound> {
        let (lock, cv) = &*self.inner;
        let mut g = lock.lock().unwrap();
        if g.ctrl.is_empty() && g.pcm.is_empty() && !g.closed {
            let (ng, _) = cv.wait_timeout(g, wait).unwrap();
            g = ng;
        }
        // Control & RTT pings jump ahead of PCM frames so ping RTT stays true on Wi-Fi
        if let Some(t) = g.ctrl.pop_front() {
            return Some(MobileOutbound::Text(t));
        }
        if let Some(p) = g.pcm.pop_front() {
            return Some(MobileOutbound::Pcm(p));
        }
        if g.closed {
            return Some(MobileOutbound::Close);
        }
        None
    }
}

struct ClientSlot {
    device_id: String,
    client_token: String,
    name: String,
    remote_ip: String,
    user_agent_short: String,
    volume_pct: i32,
    muted: bool,
    rtt_ms: f64,
    phone_buf_ms: f64,
    target_lead_ms: f64,
    steady_buf_ms: f64,
    steady_rtt_ms: f64,
    pong_count: u32,
    output_lat_ms: f64,
    base_lat_ms: f64,
    applied_delay_ms: f64,
    sample_rate: i32,
    role_label: String,
    live_level: f64,
    tx: MobileTxQueue,
    conn_seq: u64,
    pkt_seq: u32,
    pcm_accum: Vec<f32>,
    last_state_sent: Instant,
    last_ping_sent: Instant,
    pending_ping_srv_ms: u64,
}

struct BridgeState {
    clients: BTreeMap<String, ClientSlot>,
    role_states: HashMap<String, MobileRoleState>,
    last_error: String,
    bound_port: u16,
    pin: String,
    adb_reverse_active: bool,
}

pub struct MobileBridge {
    running: AtomicBool,
    stop_flag: AtomicBool,
    port: AtomicU16,
    conn_counter: AtomicU64,
    snapshot_rev: AtomicU64,
    state: Arc<Mutex<BridgeState>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl MobileBridge {
    pub fn new(on_change: Option<Arc<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        let auto_pin = generate_4digit_pin();
        Arc::new(Self {
            running: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            port: AtomicU16::new(DEFAULT_MOBILE_PORT),
            conn_counter: AtomicU64::new(1),
            snapshot_rev: AtomicU64::new(0),
            state: Arc::new(Mutex::new(BridgeState {
                clients: BTreeMap::new(),
                role_states: HashMap::new(),
                last_error: String::new(),
                bound_port: 0,
                pin: auto_pin,
                adb_reverse_active: false,
            })),
            worker: Mutex::new(None),
            on_change,
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn bound_port(&self) -> u16 {
        let p = self.state.lock().unwrap().bound_port;
        if p > 0 { p } else { self.port.load(Ordering::Relaxed) }
    }

    pub fn pin(&self) -> String {
        self.state.lock().unwrap().pin.clone()
    }

    pub fn set_pin_if_nonempty(&self, pin: &str) {
        let clean: String = pin.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
        if !clean.is_empty() {
            let mut g = self.state.lock().unwrap();
            g.pin = clean;
        }
    }

    pub fn last_error(&self) -> String {
        self.state.lock().unwrap().last_error.clone()
    }

    pub fn adb_reverse_active(&self) -> bool {
        self.state.lock().unwrap().adb_reverse_active
    }

    pub fn snapshot_revision(&self) -> u64 {
        self.snapshot_rev.load(Ordering::Acquire)
    }

    pub fn start(self: &Arc<Self>, preferred_port: u16) -> Result<u16, String> {
        if self.running.load(Ordering::Acquire) {
            return Ok(self.bound_port());
        }
        let base_port = if preferred_port >= 1024 { preferred_port } else { DEFAULT_MOBILE_PORT };
        let mut listener_opt: Option<(TcpListener, u16)> = None;
        let mut last_err = String::new();
        for p in base_port..=base_port.saturating_add(10) {
            match TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], p))) {
                Ok(l) => {
                    let _ = l.set_nonblocking(true);
                    listener_opt = Some((l, p));
                    break;
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        let (listener, actual_port) = listener_opt.ok_or_else(|| {
            let msg = format!("Could not bind mobile audio port ({base_port}..): {last_err}");
            self.state.lock().unwrap().last_error = msg.clone();
            msg
        })?;

        self.stop_flag.store(false, Ordering::SeqCst);
        self.port.store(actual_port, Ordering::Relaxed);
        {
            let mut g = self.state.lock().unwrap();
            g.bound_port = actual_port;
            g.last_error.clear();
        }
        self.running.store(true, Ordering::Release);

        let weak = Arc::downgrade(self);
        let h = thread::Builder::new()
            .name("CenterStageMobileHost".to_string())
            .spawn(move || {
                Self::accept_loop(weak, listener);
            })
            .map_err(|e| format!("Failed to start mobile host thread: {e}"))?;
        *self.worker.lock().unwrap() = Some(h);
        self.snapshot_rev.fetch_add(1, Ordering::Release);
        Ok(actual_port)
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::Release);
        {
            let mut g = self.state.lock().unwrap();
            for (_, c) in g.clients.drain_filter_compat() {
                let _ = c.tx.try_send(MobileOutbound::Close);
            }
            g.bound_port = 0;
            g.adb_reverse_active = false;
        }
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
        self.snapshot_rev.fetch_add(1, Ordering::Release);
        if let Some(ref cb) = self.on_change {
            cb();
        }
    }

    pub fn connected_clients(&self) -> Vec<ConnectedMobileClient> {
        let g = self.state.lock().unwrap();
        g.clients
            .values()
            .map(|c| ConnectedMobileClient {
                device_id: c.device_id.clone(),
                name: c.name.clone(),
                remote_ip: c.remote_ip.clone(),
                user_agent_short: c.user_agent_short.clone(),
                volume_pct: c.volume_pct,
                muted: c.muted,
                rtt_ms: (c.steady_rtt_ms * 10.0).round() / 10.0,
                phone_buf_ms: (c.steady_buf_ms * 10.0).round() / 10.0,
                output_lat_ms: c.output_lat_ms,
                base_lat_ms: c.base_lat_ms,
                est_path_ms: Self::slot_estimated_path_ms(c),
                applied_delay_ms: c.applied_delay_ms,
                role_label: c.role_label.clone(),
                live_level: c.live_level,
            })
            .collect()
    }

    pub fn connected_devices_info(&self) -> Vec<AudioDeviceInfo> {
        let g = self.state.lock().unwrap();
        g.clients
            .values()
            .map(|c| AudioDeviceInfo {
                id: c.device_id.clone(),
                name: format!("{} (Mobile)", c.name),
                flow: "render".to_string(),
                channels: 2,
                sample_rate: c.sample_rate.max(44100),
                bits_per_sample: 16,
                is_default: false,
                min_period_ms: 10.0,
                default_period_ms: Self::slot_estimated_path_ms(c),
                is_external_hint: true,
                is_laptop_hint: false,
                is_bluetooth: false,
                is_mobile: true,
                win_volume_pct: c.volume_pct.clamp(0, 100),
                win_muted: c.muted,
                state_bits: 1,
                state_label: "Active".to_string(),
                container_id: format!("mobile:{}", c.client_token),
                instance_id: c.remote_ip.clone(),
                interface_name: format!(
                    "Wi-Fi Audio · {} · ~{:.0} ms",
                    c.user_agent_short,
                    Self::slot_estimated_path_ms(c)
                ),
                bt_mac: c.remote_ip.clone(),
                bt_profile: "Wi-Fi PCM Stereo".to_string(),
            })
            .collect()
    }

    fn slot_transport_buf_ms(c: &ClientSlot) -> f64 {
        (c.steady_buf_ms.clamp(25.0, 145.0) + (c.steady_rtt_ms * 0.5).clamp(1.0, 90.0) + 8.0).max(30.0)
    }

    fn slot_estimated_path_ms(c: &ClientSlot) -> f64 {
        let total = c.output_lat_ms.clamp(20.0, 450.0) + Self::slot_transport_buf_ms(c);
        (total * 10.0).round() / 10.0
    }

    pub fn is_client_connected(&self, device_id: &str) -> bool {
        if !is_mobile_device_id(device_id) {
            return false;
        }
        let key = device_id.to_ascii_lowercase();
        self.state.lock().unwrap().clients.contains_key(&key)
    }

    /// Live dynamic transport + browser queue latency (excludes fixed phone audio HAL baseline).
    pub fn live_transport_buf_ms(&self, device_id: &str) -> f64 {
        let key = device_id.to_ascii_lowercase();
        let g = self.state.lock().unwrap();
        if let Some(c) = g.clients.get(&key) {
            (Self::slot_transport_buf_ms(c) * 10.0).round() / 10.0
        } else {
            65.0
        }
    }

    pub fn output_lat_ms(&self, device_id: &str) -> f64 {
        let key = device_id.to_ascii_lowercase();
        let g = self.state.lock().unwrap();
        if let Some(c) = g.clients.get(&key) {
            c.output_lat_ms.clamp(20.0, 450.0)
        } else {
            45.0
        }
    }

    pub fn update_applied_delay(&self, device_id: &str, delay_ms: f64) {
        let key = device_id.to_ascii_lowercase();
        if let Ok(mut g) = self.state.try_lock() {
            if let Some(c) = g.clients.get_mut(&key) {
                c.applied_delay_ms = delay_ms;
            }
        }
    }

    pub fn estimated_path_ms(&self, device_id: &str) -> f64 {
        let key = device_id.to_ascii_lowercase();
        let g = self.state.lock().unwrap();
        if let Some(c) = g.clients.get(&key) {
            Self::slot_estimated_path_ms(c)
        } else {
            125.0
        }
    }

    pub fn set_client_volume(&self, device_id: &str, pct: i32, unmute_if_pos: bool) {
        let key = device_id.to_ascii_lowercase();
        let clamped = pct.clamp(0, 100);
        let msg_opt = {
            let mut g = self.state.lock().unwrap();
            if let Some(c) = g.clients.get_mut(&key) {
                c.volume_pct = clamped;
                if unmute_if_pos && clamped > 0 {
                    c.muted = false;
                }
                let json = format!(
                    "{{\"type\":\"ctrl\",\"volPct\":{},\"muted\":{},\"role\":\"{}\"}}",
                    c.volume_pct,
                    c.muted,
                    escape_json(&c.role_label)
                );
                Some((c.tx.clone(), json))
            } else {
                None
            }
        };
        if let Some((tx, json)) = msg_opt {
            let _ = tx.try_send(MobileOutbound::Text(json));
            self.snapshot_rev.fetch_add(1, Ordering::Release);
        }
    }

    pub fn set_client_mute(&self, device_id: &str, muted: bool) {
        let key = device_id.to_ascii_lowercase();
        let msg_opt = {
            let mut g = self.state.lock().unwrap();
            if let Some(c) = g.clients.get_mut(&key) {
                c.muted = muted;
                let json = format!(
                    "{{\"type\":\"ctrl\",\"volPct\":{},\"muted\":{},\"role\":\"{}\"}}",
                    c.volume_pct,
                    c.muted,
                    escape_json(&c.role_label)
                );
                Some((c.tx.clone(), json))
            } else {
                None
            }
        };
        if let Some((tx, json)) = msg_opt {
            let _ = tx.try_send(MobileOutbound::Text(json));
            self.snapshot_rev.fetch_add(1, Ordering::Release);
        }
    }

    pub fn update_role_state(&self, device_id: &str, role: SpeakerRole, bus: OutputBus, _delay_ms: f64) {
        let key = device_id.to_ascii_lowercase();
        let label = format!("{} [{}]", role.short_label(), bus.short_label());
        let mut g = self.state.lock().unwrap();
        g.role_states.insert(
            key.clone(),
            MobileRoleState {
                role,
                bus,
            },
        );
        if let Some(c) = g.clients.get_mut(&key) {
            c.role_label = label;
        }
    }

    /// Builds one `CSM1` binary packet from `frame_count` interleaved stereo samples.
    fn encode_csm1_packet(seq: u32, interleaved_stereo: &[f32], frame_count: usize, muted: bool, rms_level: f64) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(12 + frame_count * 4);
        pkt.extend_from_slice(&AUDIO_PKT_MAGIC);
        pkt.extend_from_slice(&seq.to_le_bytes());
        pkt.extend_from_slice(&(480u16).to_le_bytes());
        let mut flags = 0u16;
        if muted || rms_level < 1e-6 {
            flags |= 1;
        }
        pkt.extend_from_slice(&flags.to_le_bytes());
        for i in 0..frame_count {
            let l = interleaved_stereo[i * 2].clamp(-1.0, 1.0);
            let r = interleaved_stereo[i * 2 + 1].clamp(-1.0, 1.0);
            let il = (l * 32767.0).round() as i16;
            let ir = (r * 32767.0).round() as i16;
            pkt.extend_from_slice(&il.to_le_bytes());
            pkt.extend_from_slice(&ir.to_le_bytes());
        }
        pkt
    }

    /// Non-blocking PCM dispatch from real-time WASAPI / Media / Test loops.
    /// Accumulates irregular WASAPI blocks into uniform 960-frame (20 ms) `CSM1` stereo packets
    /// so Wi-Fi playback never suffers fragmented packet jitter.
    pub fn push_pcm(&self, device_id: &str, interleaved_stereo_f32: &[f32], frames: usize, rms_level: f64) -> bool {
        if frames == 0 || interleaved_stereo_f32.len() < frames * 2 {
            return true;
        }
        let key = device_id.to_ascii_lowercase();
        let (tx, pkts, ping_due, state_json_opt) = {
            let mut g = self.state.lock().unwrap();
            let pin_esc = escape_json(&g.pin);
            let Some(c) = g.clients.get_mut(&key) else {
                return false;
            };
            c.live_level = rms_level.clamp(0.0, 1.0);
            let vol = if c.muted { 0.0_f32 } else { (c.volume_pct.clamp(0, 100) as f32) / 100.0 };
            for i in 0..frames {
                c.pcm_accum.push(interleaved_stereo_f32[i * 2] * vol);
                c.pcm_accum.push(interleaved_stereo_f32[i * 2 + 1] * vol);
            }

            let chunk_floats = MOBILE_CHUNK_FRAMES * 2;
            let mut pkts: Vec<Vec<u8>> = Vec::new();
            while c.pcm_accum.len() >= chunk_floats {
                c.pkt_seq = c.pkt_seq.wrapping_add(1);
                let pkt = Self::encode_csm1_packet(
                    c.pkt_seq,
                    &c.pcm_accum[..chunk_floats],
                    MOBILE_CHUNK_FRAMES,
                    c.muted,
                    rms_level,
                );
                c.pcm_accum.drain(..chunk_floats);
                pkts.push(pkt);
            }

            let now = Instant::now();
            let ping_due = now.duration_since(c.last_ping_sent) >= Duration::from_millis(250);
            if ping_due {
                c.last_ping_sent = now;
                c.pending_ping_srv_ms = now_epoch_ms();
            }
            let st_due = now.duration_since(c.last_state_sent) >= Duration::from_millis(250);
            let state_json = if st_due {
                c.last_state_sent = now;
                Some(format!(
                    "{{\"type\":\"state\",\"role\":\"{}\",\"volPct\":{},\"muted\":{},\"level\":{:.3},\"rttMs\":{:.1},\"pin\":\"{}\"}}",
                    escape_json(&c.role_label),
                    c.volume_pct,
                    c.muted,
                    c.live_level,
                    c.steady_rtt_ms,
                    pin_esc
                ))
            } else {
                None
            };
            (c.tx.clone(), pkts, ping_due, state_json)
        };

        for pkt in pkts {
            let _ = tx.try_send(MobileOutbound::Pcm(pkt));
        }
        if ping_due {
            let ms = now_epoch_ms();
            let _ = tx.try_send(MobileOutbound::Text(format!("{{\"type\":\"ping\",\"t\":{ms}}}")));
        }
        if let Some(st) = state_json_opt {
            let _ = tx.try_send(MobileOutbound::Text(st));
        }
        true
    }

    /// Clears any leftover un-emitted accumulator tail before a clean phase/chirp measurement.
    pub fn clear_accum(&self, device_id: &str) {
        let key = device_id.to_ascii_lowercase();
        let mut g = self.state.lock().unwrap();
        if let Some(c) = g.clients.get_mut(&key) {
            c.pcm_accum.clear();
        }
    }

    /// Flushes any partial (<1440 frame) accumulated stereo samples for a mobile device immediately.
    pub fn flush_client(&self, device_id: &str) {
        let key = device_id.to_ascii_lowercase();
        let opt = {
            let mut g = self.state.lock().unwrap();
            let Some(c) = g.clients.get_mut(&key) else {
                return;
            };
            let frames = c.pcm_accum.len() / 2;
            if frames == 0 {
                return;
            }
            c.pkt_seq = c.pkt_seq.wrapping_add(1);
            let pkt = Self::encode_csm1_packet(
                c.pkt_seq,
                &c.pcm_accum[..frames * 2],
                frames,
                c.muted,
                c.live_level,
            );
            c.pcm_accum.clear();
            Some((c.tx.clone(), pkt))
        };
        if let Some((tx, pkt)) = opt {
            let _ = tx.try_send(MobileOutbound::Pcm(pkt));
        }
    }

    pub fn push_ping_or_keepalive(&self, device_id: &str) -> bool {
        let key = device_id.to_ascii_lowercase();
        let opt = {
            let mut g = self.state.lock().unwrap();
            let Some(c) = g.clients.get_mut(&key) else {
                return false;
            };
            let now = Instant::now();
            if now.duration_since(c.last_ping_sent) >= Duration::from_millis(250) {
                c.last_ping_sent = now;
                let ms = now_epoch_ms();
                c.pending_ping_srv_ms = ms;
                Some((c.tx.clone(), ms))
            } else {
                None
            }
        };
        if let Some((tx, ms)) = opt {
            let _ = tx.try_send(MobileOutbound::Text(format!("{{\"type\":\"ping\",\"t\":{ms}}}")));
        }
        true
    }

    /// Forces an immediate priority RTT/buffer ping so calibration rounds always use fresh phone queue telemetry.
    pub fn force_ping(&self, device_id: &str) -> bool {
        let key = device_id.to_ascii_lowercase();
        let opt = {
            let mut g = self.state.lock().unwrap();
            let Some(c) = g.clients.get_mut(&key) else {
                return false;
            };
            let now = Instant::now();
            c.last_ping_sent = now;
            let ms = now_epoch_ms();
            c.pending_ping_srv_ms = ms;
            Some((c.tx.clone(), ms))
        };
        if let Some((tx, ms)) = opt {
            let _ = tx.try_send(MobileOutbound::Text(format!("{{\"type\":\"ping\",\"t\":{ms}}}")));
            true
        } else {
            false
        }
    }

    pub fn try_enable_adb_usb_reverse(&self) -> (bool, String) {
        let port = self.bound_port();
        let Some(adb) = find_adb_binary() else {
            self.state.lock().unwrap().adb_reverse_active = false;
            return (
                false,
                "adb.exe not found — turn ON USB Tethering on phone (Settings -> Hotspot -> USB Tethering) or Wi-Fi instead!".to_string(),
            );
        };
        let mut dev_cmd = Command::new(&adb);
        dev_cmd.args(["devices", "-l"]);
        #[cfg(windows)]
        dev_cmd.creation_flags(0x0800_0000);
        let dev_out = dev_cmd.output().ok();
        let attached: Vec<String> = dev_out
            .as_ref()
            .map(|o| parse_adb_devices_output(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();

        let mut cmd = Command::new(&adb);
        cmd.args(["reverse", &format!("tcp:{port}"), &format!("tcp:{port}")]);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        match cmd.output() {
            Ok(out) if out.status.success() => {
                self.state.lock().unwrap().adb_reverse_active = true;
                let who = if attached.is_empty() {
                    "Android USB phone".to_string()
                } else {
                    attached.join(", ")
                };
                (
                    true,
                    format!("USB ADB reverse ready for {who}! Open http://127.0.0.1:{port} on phone or click Open on Phone."),
                )
            }
            Ok(out) => {
                self.state.lock().unwrap().adb_reverse_active = false;
                let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout_msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let detail = if !msg.is_empty() { msg } else { stdout_msg };
                if detail.to_ascii_lowercase().contains("unauthorized") {
                    (
                        false,
                        "USB phone needs authorization: check phone screen and tap 'Allow USB debugging'!".to_string(),
                    )
                } else if detail.is_empty() || detail.to_ascii_lowercase().contains("no devices") {
                    (
                        false,
                        "USB debugging not enabled on phone yet — enable Developer Options -> USB Debugging OR turn ON USB Tethering on phone.".to_string(),
                    )
                } else {
                    (false, format!("ADB USB check: {detail}"))
                }
            }
            Err(e) => {
                self.state.lock().unwrap().adb_reverse_active = false;
                (false, format!("ADB launch error: {e}"))
            }
        }
    }

    /// Sets `adb reverse tcp:<port>` and opens the mobile speaker player directly in the USB phone's browser.
    pub fn launch_url_on_usb_phone(&self) -> (bool, String) {
        let (ok, msg) = self.try_enable_adb_usb_reverse();
        if !ok {
            return (false, msg);
        }
        let Some(adb) = find_adb_binary() else {
            return (false, msg);
        };
        let port = self.bound_port();
        let pin = self.pin();
        let url = if pin.is_empty() {
            format!("http://127.0.0.1:{port}/")
        } else {
            format!("http://127.0.0.1:{port}/?pin={pin}")
        };
        let mut cmd = Command::new(&adb);
        cmd.args([
            "shell",
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            &url,
        ]);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        match cmd.output() {
            Ok(out) if out.status.success() => (
                true,
                format!("Opened CenterStage player on your USB phone ({url})! Tap 'Connect & Activate Phone Speaker' on phone."),
            ),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                (false, format!("ADB reverse is active ({url}), but browser launch failed: {err}"))
            }
            Err(e) => (false, format!("ADB launch error: {e}")),
        }
    }

    pub fn allow_windows_firewall_port(&self) -> (bool, String) {
        let port = self.bound_port();
        let mut cmd = Command::new("netsh");
        cmd.args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            "name=CenterStage Mobile Audio",
            "dir=in",
            "action=allow",
            "protocol=TCP",
            &format!("localport={port}"),
        ]);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        match cmd.output() {
            Ok(out) if out.status.success() => (
                true,
                format!("Allowed Windows Firewall TCP port {port} for mobile speakers."),
            ),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let err2 = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let detail = if !err2.is_empty() { err2 } else { err };
                // Fallback: request clean UAC netsh rule prompt once
                let _ = detail;
                let arg = format!(
                    "advfirewall firewall add rule name=\\\"CenterStage Mobile Audio\\\" dir=in action=allow protocol=TCP localport={port}"
                );
                let mut elev = Command::new("powershell");
                elev.args([
                    "-NoProfile",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &format!("Start-Process netsh -ArgumentList '{arg}' -Verb RunAs -Wait"),
                ]);
                #[cfg(windows)]
                elev.creation_flags(0x0800_0000);
                match elev.status() {
                    Ok(st) if st.success() => (
                        true,
                        format!("Windows Firewall allowed incoming TCP port {port}."),
                    ),
                    _ => (
                        false,
                        format!("If phone cannot reach PC, allow TCP port {port} in Windows Firewall or run CenterStage on Private Wi-Fi."),
                    ),
                }
            }
            Err(e) => (false, format!("Firewall helper error: {e}")),
        }
    }

    fn accept_loop(weak: std::sync::Weak<Self>, listener: TcpListener) {
        while let Some(srv) = weak.upgrade() {
            if srv.stop_flag.load(Ordering::Relaxed) {
                break;
            }
            match listener.accept() {
                Ok((stream, addr)) => {
                    let srv_c = Arc::clone(&srv);
                    thread::Builder::new()
                        .name("CenterStageMobileConn".to_string())
                        .spawn(move || {
                            srv_c.handle_connection(stream, addr);
                        })
                        .ok();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(35));
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(60));
                }
            }
        }
    }

    fn handle_connection(&self, mut stream: TcpStream, addr: SocketAddr) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(6)));

        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });

        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        if method != "GET" && method != "HEAD" {
            let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n");
            return;
        }

        let mut headers: HashMap<String, String> = HashMap::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap_or(0);
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target, ""),
        };

        let is_ws = headers
            .get("upgrade")
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false)
            && headers.contains_key("sec-websocket-key");

        if is_ws && path == "/ws" {
            let ws_key = headers.get("sec-websocket-key").cloned().unwrap_or_default();
            let accept = ws_accept_key(&ws_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if stream.write_all(resp.as_bytes()).is_err() {
                return;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
            let _ = reader.get_ref().set_read_timeout(Some(Duration::from_millis(1500)));
            self.handle_ws_session(stream, reader, addr, query);
            return;
        }

        if path == "/" || path == "/index.html" {
            let body = MOBILE_PLAYER_HTML.as_bytes();
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            if method == "GET" {
                let _ = stream.write_all(body);
            }
            return;
        }

        if path == "/api/info" {
            let g = self.state.lock().unwrap();
            let json = format!(
                "{{\"app\":\"CenterStage Audio\",\"port\":{},\"clients\":{}}}",
                g.bound_port,
                g.clients.len()
            );
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                json.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            if method == "GET" {
                let _ = stream.write_all(json.as_bytes());
            }
            return;
        }

        if path == "/api/clients" {
            let g = self.state.lock().unwrap();
            let items: Vec<String> = g
                .clients
                .values()
                .map(|c| {
                    format!(
                        "{{\"id\":\"{}\",\"name\":\"{}\",\"ip\":\"{}\",\"sr\":{},\"volPct\":{},\"muted\":{},\"rttMs\":{:.1},\"bufMs\":{:.1},\"rawBufMs\":{:.1},\"outLatMs\":{:.1},\"baseLatMs\":{:.1},\"pathMs\":{:.1},\"delayMs\":{:.1},\"role\":\"{}\"}}",
                        escape_json(&c.device_id),
                        escape_json(&c.name),
                        escape_json(&c.remote_ip),
                        c.sample_rate,
                        c.volume_pct,
                        c.muted,
                        c.steady_rtt_ms,
                        c.steady_buf_ms,
                        c.phone_buf_ms,
                        c.output_lat_ms,
                        c.base_lat_ms,
                        Self::slot_estimated_path_ms(c),
                        c.applied_delay_ms,
                        escape_json(&c.role_label)
                    )
                })
                .collect();
            let json = format!("[{}]", items.join(","));
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                json.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            if method == "GET" {
                let _ = stream.write_all(json.as_bytes());
            }
            return;
        }

        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }

    fn handle_ws_session(
        &self,
        stream: TcpStream,
        mut reader: BufReader<TcpStream>,
        addr: SocketAddr,
        query: &str,
    ) {
        let query_pin = query_param(query, "pin");
        let expected_pin = self.state.lock().unwrap().pin.clone();
        if !expected_pin.is_empty() && !query_pin.is_empty() && query_pin != expected_pin {
            let _ = write_ws_frame(&mut stream.try_clone().unwrap_or(stream), 0x8, b"Invalid PIN");
            return;
        }

        let tx = MobileTxQueue::new();
        let tx_w = tx.clone();
        let mut write_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        };
        let stop_arc = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop_arc);
        let writer_handle = thread::Builder::new()
            .name("CenterStageMobileTx".to_string())
            .spawn(move || {
                while !stop_w.load(Ordering::Relaxed) {
                    match tx_w.recv_timeout(Duration::from_millis(350)) {
                        Some(MobileOutbound::Pcm(data)) => {
                            if write_ws_frame(&mut write_stream, 0x2, &data).is_err() {
                                break;
                            }
                        }
                        Some(MobileOutbound::Text(txt)) => {
                            if write_ws_frame(&mut write_stream, 0x1, txt.as_bytes()).is_err() {
                                break;
                            }
                        }
                        Some(MobileOutbound::Close) => {
                            let _ = write_ws_frame(&mut write_stream, 0x8, b"");
                            break;
                        }
                        None => continue,
                    }
                }
            })
            .ok();

        let conn_seq = self.conn_counter.fetch_add(1, Ordering::Relaxed);
        let fallback_token = format!("ip_{}", addr.ip().to_string().replace('.', "_"));
        let mut reg_key: Option<String> = None;

        while !self.stop_flag.load(Ordering::Relaxed) {
            match read_ws_frame(&mut reader) {
                Ok(Some((opcode, payload))) => match opcode {
                    0x8 => break,
                    0x9 => {
                        let _ = tx.try_send(MobileOutbound::Text("{\"type\":\"pong\"}".to_string()));
                    }
                    0xA => {}
                    0x1 => {
                        if let Ok(text) = std::str::from_utf8(&payload) {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
                                let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                if msg_type == "hello" {
                                    let req_pin = val.get("pin").and_then(|v| v.as_str()).unwrap_or("");
                                    let exp = self.state.lock().unwrap().pin.clone();
                                    if !exp.is_empty() && !req_pin.is_empty() && req_pin != exp {
                                        let _ = tx.try_send(MobileOutbound::Text(
                                            "{\"type\":\"error\",\"msg\":\"PIN does not match CenterStage Audio desktop\"}".to_string(),
                                        ));
                                        break;
                                    }
                                    let raw_tok = val.get("token").and_then(|v| v.as_str()).unwrap_or("");
                                    let tok = sanitize_token(raw_tok, &fallback_token);
                                    let dev_id = format!("mobile:{tok}");
                                    let key = dev_id.to_ascii_lowercase();
                                    let name_raw = val.get("name").and_then(|v| v.as_str()).unwrap_or("Mobile Phone");
                                    let name_clean = if name_raw.trim().is_empty() {
                                        "Mobile Phone".to_string()
                                    } else {
                                        name_raw.trim().chars().take(36).collect()
                                    };
                                    let ua_raw = val.get("ua").and_then(|v| v.as_str()).unwrap_or("Browser");
                                    let ua_short = summarize_ua(ua_raw);
                                    let sr = val.get("sr").and_then(|v| v.as_i64()).unwrap_or(48000) as i32;
                                    let out_lat = val.get("outputLatMs").and_then(|v| v.as_f64()).unwrap_or(20.0);
                                    let base_lat = val.get("baseLatMs").and_then(|v| v.as_f64()).unwrap_or(20.0);
                                    let init_lead = val.get("targetLeadMs").and_then(|v| v.as_f64()).unwrap_or(75.0).clamp(25.0, 160.0);
                                    let vol_pct = val.get("volPct").and_then(|v| v.as_i64()).unwrap_or(100).clamp(0, 100) as i32;
                                    let muted = val.get("muted").and_then(|v| v.as_bool()).unwrap_or(false);

                                    {
                                        let mut g = self.state.lock().unwrap();
                                        let role_lbl = g
                                            .role_states
                                            .get(&key)
                                            .map(|rs| format!("{} [{}]", rs.role.short_label(), rs.bus.short_label()))
                                            .unwrap_or_else(|| "Unassigned · Assign in Desktop".to_string());
                                        g.clients.insert(
                                            key.clone(),
                                            ClientSlot {
                                                device_id: dev_id.clone(),
                                                client_token: tok.clone(),
                                                name: name_clean.clone(),
                                                remote_ip: addr.ip().to_string(),
                                                user_agent_short: ua_short,
                                                volume_pct: vol_pct,
                                                muted,
                                                rtt_ms: 8.0,
                                                phone_buf_ms: init_lead,
                                                target_lead_ms: init_lead,
                                                steady_buf_ms: init_lead,
                                                steady_rtt_ms: 8.0,
                                                pong_count: 0,
                                                output_lat_ms: out_lat.clamp(5.0, 450.0),
                                                base_lat_ms: base_lat.clamp(2.0, 200.0),
                                                applied_delay_ms: 0.0,
                                                sample_rate: sr,
                                                role_label: role_lbl.clone(),
                                                live_level: 0.0,
                                                tx: tx.clone(),
                                                conn_seq,
                                                pkt_seq: 0,
                                                pcm_accum: Vec::with_capacity(MOBILE_CHUNK_FRAMES * 4),
                                                last_state_sent: Instant::now(),
                                                last_ping_sent: Instant::now(),
                                                pending_ping_srv_ms: now_epoch_ms(),
                                            },
                                        );
                                        let ack = format!(
                                            "{{\"type\":\"welcome\",\"deviceId\":\"{}\",\"name\":\"{}\",\"role\":\"{}\",\"volPct\":{},\"muted\":{}}}",
                                            escape_json(&dev_id),
                                            escape_json(&name_clean),
                                            escape_json(&role_lbl),
                                            vol_pct,
                                            muted
                                        );
                                        let _ = tx.try_send(MobileOutbound::Text(ack));
                                    }
                                    reg_key = Some(key);
                                    self.snapshot_rev.fetch_add(1, Ordering::Release);
                                    if let Some(ref cb) = self.on_change {
                                        cb();
                                    }
                                } else if msg_type == "pong" {
                                    if let Some(ref k) = reg_key {
                                        let srv_t = val.get("t").and_then(|v| v.as_u64()).unwrap_or(0);
                                        let q_ms = val.get("queuedMs").and_then(|v| v.as_f64()).unwrap_or(75.0);
                                        let ol_ms = val.get("outputLatMs").and_then(|v| v.as_f64()).unwrap_or(20.0);
                                        let bl_ms = val.get("baseLatMs").and_then(|v| v.as_f64()).unwrap_or(20.0);
                                        let tgt_opt = val.get("targetLeadMs").and_then(|v| v.as_f64());
                                        let now_ms = now_epoch_ms();
                                        let mut g = self.state.lock().unwrap();
                                        if let Some(c) = g.clients.get_mut(k) {
                                            if let Some(tl) = tgt_opt {
                                                c.target_lead_ms = tl.clamp(25.0, 160.0);
                                            }
                                            c.pong_count = c.pong_count.saturating_add(1);
                                            if srv_t > 0 && now_ms >= srv_t {
                                                let rtt = (now_ms - srv_t).min(800) as f64;
                                                c.rtt_ms = c.rtt_ms * 0.65 + rtt * 0.35;
                                                let rtt_cap = rtt.min(c.steady_rtt_ms * 1.35 + 10.0);
                                                let alpha_r = if c.pong_count <= 3 { 0.45 } else { 0.22 };
                                                c.steady_rtt_ms = c.steady_rtt_ms * (1.0 - alpha_r) + rtt_cap * alpha_r;
                                            }
                                            let raw_q = q_ms.clamp(0.0, 260.0);
                                            c.phone_buf_ms = raw_q;
                                            if raw_q <= 2.0 && c.pong_count >= 4 {
                                                // Transient Wi-Fi underrun spike: never slam PC delay +100ms up
                                                let floor_pull = (c.target_lead_ms * 0.85).max(c.steady_buf_ms * 0.82);
                                                c.steady_buf_ms = c.steady_buf_ms * 0.88 + floor_pull * 0.12;
                                            } else {
                                                let q_bounded = if c.pong_count <= 3 {
                                                    raw_q
                                                } else {
                                                    raw_q.clamp(c.steady_buf_ms - 22.0, c.steady_buf_ms + 22.0)
                                                };
                                                let alpha_b = if c.pong_count <= 3 { 0.55 } else { 0.24 };
                                                c.steady_buf_ms = c.steady_buf_ms * (1.0 - alpha_b) + q_bounded * alpha_b;
                                            }
                                            if ol_ms > 1.0 {
                                                c.output_lat_ms = ol_ms.clamp(5.0, 450.0);
                                            }
                                            if bl_ms > 1.0 {
                                                c.base_lat_ms = bl_ms.clamp(2.0, 200.0);
                                            }
                                        }
                                    }
                                } else if msg_type == "ctrl" {
                                    if let Some(ref k) = reg_key {
                                        let vol = val.get("volPct").and_then(|v| v.as_i64());
                                        let m = val.get("muted").and_then(|v| v.as_bool());
                                        let rename = val.get("name").and_then(|v| v.as_str());
                                        let mut g = self.state.lock().unwrap();
                                        let mut changed_meta = false;
                                        if let Some(c) = g.clients.get_mut(k) {
                                            if let Some(vp) = vol {
                                                c.volume_pct = vp.clamp(0, 100) as i32;
                                                changed_meta = true;
                                            }
                                            if let Some(mb) = m {
                                                c.muted = mb;
                                                changed_meta = true;
                                            }
                                            if let Some(rn) = rename {
                                                let clean: String = rn.trim().chars().take(36).collect();
                                                if !clean.is_empty() && clean != c.name {
                                                    c.name = clean;
                                                    changed_meta = true;
                                                }
                                            }
                                        }
                                        if changed_meta {
                                            // Sync volume/mute/rename cleanly without firing `on_change()`
                                            // (never set devices_changed on volume drags — avoids 2-3s audio engine restarts!)
                                            self.snapshot_rev.fetch_add(1, Ordering::Release);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Ok(None) => {
                    // Keep idle/screen-off phone WebSockets alive even when PC audio is paused
                    if let Some(ref k) = reg_key {
                        let now = Instant::now();
                        let ping_opt = {
                            let mut g = self.state.lock().unwrap();
                            if let Some(c) = g.clients.get_mut(k) {
                                if now.duration_since(c.last_ping_sent) >= Duration::from_millis(1200) {
                                    c.last_ping_sent = now;
                                    let ms = now_epoch_ms();
                                    c.pending_ping_srv_ms = ms;
                                    Some((c.tx.clone(), ms))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some((ptx, ms)) = ping_opt {
                            let _ = ptx.try_send(MobileOutbound::Text(format!("{{\"type\":\"ping\",\"t\":{ms}}}")));
                        }
                    }
                    continue;
                }
                Err(_) => break,
            }
        }

        stop_arc.store(true, Ordering::Relaxed);
        let _ = tx.try_send(MobileOutbound::Close);
        if let Some(k) = reg_key {
            let mut removed = false;
            {
                let mut g = self.state.lock().unwrap();
                if g.clients.get(&k).map(|c| c.conn_seq) == Some(conn_seq) {
                    g.clients.remove(&k);
                    removed = true;
                }
            }
            if removed {
                self.snapshot_rev.fetch_add(1, Ordering::Release);
                if let Some(ref cb) = self.on_change {
                    cb();
                }
            }
        }
        if let Some(h) = writer_handle {
            let _ = h.join();
        }
    }
}

impl Drop for MobileBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

trait DrainAllCompat<K, V> {
    fn drain_filter_compat(&mut self) -> Vec<(K, V)>;
}

impl<K: Ord + Clone, V> DrainAllCompat<K, V> for BTreeMap<K, V> {
    fn drain_filter_compat(&mut self) -> Vec<(K, V)> {
        let mut out = Vec::new();
        while let Some((k, v)) = self.pop_first() {
            out.push((k, v));
        }
        out
    }
}

pub fn find_adb_binary() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("adb"), PathBuf::from("adb.exe")];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("Android").join("Sdk").join("platform-tools").join("adb.exe"));
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        candidates.push(
            PathBuf::from(home)
                .join("AppData")
                .join("Local")
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join("adb.exe"),
        );
    }
    candidates.push(PathBuf::from(r"C:\platform-tools\adb.exe"));
    candidates.push(PathBuf::from(r"C:\Android\platform-tools\adb.exe"));
    candidates.push(PathBuf::from(r"C:\Program Files (x86)\Android\android-sdk\platform-tools\adb.exe"));

    for c in candidates {
        if c.is_absolute() && c.exists() {
            return Some(c);
        }
        if !c.is_absolute() {
            let mut probe = Command::new(&c);
            probe.arg("version");
            #[cfg(windows)]
            probe.creation_flags(0x0800_0000);
            if probe.output().map(|o| o.status.success()).unwrap_or(false) {
                return Some(c);
            }
        }
    }
    None
}

fn parse_adb_devices_output(text: &str) -> Vec<String> {
    let mut devs = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("List of devices") || t.starts_with('*') {
            continue;
        }
        let mut parts = t.split_whitespace();
        let serial = parts.next().unwrap_or("");
        let state = parts.next().unwrap_or("");
        if serial.is_empty() || (state != "device" && state != "unauthorized" && state != "authorizing") {
            continue;
        }
        let model = t
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("model:"))
            .map(|m| m.replace('_', " "))
            .unwrap_or_else(|| serial.to_string());
        if state == "unauthorized" || state == "authorizing" {
            devs.push(format!("{model} (Allow USB debugging on phone)"));
        } else {
            devs.push(model);
        }
    }
    devs
}

pub fn detect_usb_phone_status(port: u16, pin: &str) -> UsbPhoneStatus {
    let mut st = UsbPhoneStatus::default();
    if let Some(adb) = find_adb_binary() {
        st.adb_exe_found = true;
        let mut cmd = Command::new(adb);
        cmd.args(["devices", "-l"]);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        if let Ok(out) = cmd.output() {
            st.adb_device_models = parse_adb_devices_output(&String::from_utf8_lossy(&out.stdout));
        }
    }

    for ep in discover_lan_urls(port, pin) {
        let low = ep.adapter.to_ascii_lowercase();
        if low.contains("usb") || low.contains("rndis") || low.contains("tether") {
            st.usb_tether_ips.push(ep.url);
        }
    }

    // Also inspect present USB phones (WPD, AndroidUsbDeviceClass, USBDevice OEM VIDs, RNDIS) so bare USB cables show immediately
    let mut ps = Command::new("powershell");
    ps.args([
        "-NoProfile",
        "-WindowStyle",
        "Hidden",
        "-Command",
        "Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object { ($_.Class -eq 'WPD' -or $_.Class -eq 'AndroidUsbDeviceClass' -or $_.FriendlyName -match 'Android|RNDIS|MTP|ADB|Phone|LG|LM-[A-Z0-9]|Galaxy|SM-[A-Z0-9]|Pixel|Moto|OnePlus|Xiaomi|Redmi|POCO|OPPO|vivo|Realme|Nokia|Nothing|Apple Mobile' -or $_.InstanceId -match 'VID_1004|VID_04E8|VID_18D1|VID_22B8|VID_2717|VID_2A70|VID_12D1|VID_0FCE|VID_0BB4|VID_22D9|VID_2D95|VID_2B0E|VID_05AC') -and $_.FriendlyName -notmatch 'Bluetooth|Root Hub|Host Controller|Camera|Mouse|Keyboard|Audio|PS4' } | Select-Object -ExpandProperty FriendlyName",
    ]);
    #[cfg(windows)]
    ps.creation_flags(0x0800_0000);
    if let Ok(out) = ps.output() {
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            let clean = l.trim().to_string();
            if !clean.is_empty() && !st.usb_mtp_names.contains(&clean) {
                st.usb_mtp_names.push(clean);
            }
        }
    }

    st.summary = if st.has_authorized_adb() {
        format!(
            "USB ADB ready ({}) — click 'Open on USB Phone' or open http://127.0.0.1:{port}",
            st.adb_device_models.join(", ")
        )
    } else if !st.usb_tether_ips.is_empty() {
        format!("USB Tethering ready (<2 ms): {}", st.usb_tether_ips[0])
    } else if !st.adb_device_models.is_empty() {
        format!(
            "USB phone plugged in ({}) — tap 'Allow USB debugging' on phone screen, or turn ON USB Tethering",
            st.adb_device_models.join(", ")
        )
    } else if !st.usb_mtp_names.is_empty() {
        format!(
            "USB phone plugged in ({}) — turn ON 'USB Tethering' (Hotspot settings) or 'USB Debugging' on phone",
            st.usb_mtp_names[0]
        )
    } else {
        "Plug in USB phone cable and enable USB Tethering (Settings -> Hotspot -> USB Tethering) or USB Debugging".to_string()
    };
    st
}

pub fn discover_lan_urls(port: u16, pin: &str) -> Vec<LanEndpointUrl> {
    discover_lan_urls_with_adb(port, pin, false)
}

pub fn discover_lan_urls_with_adb(port: u16, pin: &str, adb_active: bool) -> Vec<LanEndpointUrl> {
    let mut found: Vec<(u8, String, String)> = Vec::new();
    let mut add_ip = |prio: u8, adapter: String, ip: String| {
        if let Ok(parsed) = ip.parse::<Ipv4Addr>() {
            let oct = parsed.octets();
            if parsed.is_unspecified() || (oct[0] == 169 && oct[1] == 254) {
                return;
            }
            if parsed.is_loopback() && prio != 0 {
                return;
            }
            if !found.iter().any(|(_, _, x)| x == &ip) {
                found.push((prio, adapter, ip));
            }
        }
    };

    if adb_active {
        add_ip(0, "USB Cable (ADB)".to_string(), "127.0.0.1".to_string());
    }

    // Parse ipconfig on Windows for USB RNDIS Tethering (prio 0/1), Wi-Fi / Hotspot (prio 2), Ethernet (prio 3)
    let mut cmd = Command::new("ipconfig");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    if let Ok(out) = cmd.output() {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut cur_adapter = "Network Adapter".to_string();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if !raw_line.starts_with(' ') && line.ends_with(':') {
                cur_adapter = line.trim_end_matches(':').to_string();
                continue;
            }
            if line.contains("IPv4 Address") || line.contains("IPv4-Address") || line.contains("IP Address") {
                if let Some((_, rhs)) = line.split_once(':') {
                    let clean_ip = rhs.split('(').next().unwrap_or("").trim().to_string();
                    let low = cur_adapter.to_ascii_lowercase();
                    let prio = if low.contains("remote ndis") || low.contains("usb") || low.contains("tether") || low.contains("android") {
                        0
                    } else if low.contains("wi-fi") || low.contains("wlan") || low.contains("local area connection*") {
                        2
                    } else if low.contains("ethernet") {
                        3
                    } else if low.contains("vethernet") || low.contains("virtual") || low.contains("wsl") || low.contains("vmware") {
                        9
                    } else {
                        5
                    };
                    add_ip(prio, cur_adapter.clone(), clean_ip);
                }
            }
        }
    }

    // Fallback route-table default interface check
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
                add_ip(4, "Primary Wi-Fi / LAN".to_string(), v4.ip().to_string());
            }
        }
    }

    found.sort_by_key(|(p, _, _)| *p);
    let q = if pin.is_empty() {
        String::new()
    } else {
        format!("/?pin={pin}")
    };
    found
        .into_iter()
        .map(|(_, adapter, ip)| LanEndpointUrl {
            adapter,
            url: format!("http://{ip}:{port}{q}"),
        })
        .collect()
}

fn generate_4digit_pin() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let pin = 1000 + (nanos % 9000);
    format!("{pin:04}")
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sanitize_token(raw: &str, fallback: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

fn summarize_ua(ua: &str) -> String {
    let l = ua.to_ascii_lowercase();
    if l.contains("iphone") {
        "iPhone Safari".to_string()
    } else if l.contains("ipad") {
        "iPad Safari".to_string()
    } else if l.contains("android") && l.contains("edg") {
        "Android Edge".to_string()
    } else if l.contains("android") && l.contains("samsungbrowser") {
        "Samsung Internet".to_string()
    } else if l.contains("android") {
        "Android Chrome".to_string()
    } else if l.contains("windows") {
        "Desktop Browser".to_string()
    } else {
        "Mobile Browser".to_string()
    }
}

fn query_param(query: &str, name: &str) -> String {
    for kv in query.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == name {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 0x3F) as usize] as char);
        out.push(TBL[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TBL[((n >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TBL[(n & 0x3F) as usize] as char } else { '=' });
    }
    out
}

pub fn ws_accept_key(sec_ws_key: &str) -> String {
    let mut concat = String::with_capacity(sec_ws_key.len() + WS_MAGIC.len());
    concat.push_str(sec_ws_key.trim());
    concat.push_str(WS_MAGIC);
    let dig = sha1_digest(concat.as_bytes());
    base64_encode(&dig)
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = Vec::with_capacity(10);
    hdr.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        hdr.push(len as u8);
    } else if len <= 65535 {
        hdr.push(126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&hdr)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    Ok(())
}

fn read_exact_retry(reader: &mut BufReader<TcpStream>, buf: &mut [u8], stop: Option<&AtomicBool>) -> std::io::Result<()> {
    let mut off = 0usize;
    let mut idle_timeouts = 0u32;
    while off < buf.len() {
        if stop.map_or(false, |s| s.load(Ordering::Relaxed)) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "stopped"));
        }
        match reader.read(&mut buf[off..]) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "EOF")),
            Ok(n) => {
                off += n;
                idle_timeouts = 0;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                idle_timeouts += 1;
                if idle_timeouts > 6 {
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "WS mid-frame timeout"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_ws_frame(reader: &mut BufReader<TcpStream>) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut b2 = [0u8; 2];
    match reader.read(&mut b2[..1]) {
        Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "EOF")),
        Ok(1) => {}
        Ok(_) => {}
        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    read_exact_retry(reader, &mut b2[1..2], None)?;
    let opcode = b2[0] & 0x0F;
    let masked = (b2[1] & 0x80) != 0;
    let mut len = (b2[1] & 0x7F) as u64;
    if len == 126 {
        let mut ext = [0u8; 2];
        read_exact_retry(reader, &mut ext, None)?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        read_exact_retry(reader, &mut ext, None)?;
        len = u64::from_be_bytes(ext);
    }
    if len > 256 * 1024 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "WS frame too large"));
    }
    let mut mask = [0u8; 4];
    if masked {
        read_exact_retry(reader, &mut mask, None)?;
    }
    let mut data = vec![0u8; len as usize];
    if len > 0 {
        read_exact_retry(reader, &mut data, None)?;
    }
    if masked {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Ok(Some((opcode, data)))
}

// ---------- Pure-Rust ISO/IEC 18004 QR Code Generator (Byte mode, EC-L, Ver 1..=5) ----------

pub fn generate_qr_matrix(text: &str) -> Option<(usize, Vec<bool>)> {
    let bytes = text.as_bytes();
    // Version table (EC Level L, single RS block): (version, size, total_cw, data_cw, ec_cw, align_pos)
    struct QrVer {
        ver: usize,
        size: usize,
        data_cw: usize,
        ec_cw: usize,
        align: &'static [usize],
    }
    const VERSIONS: [QrVer; 5] = [
        QrVer { ver: 1, size: 21, data_cw: 19, ec_cw: 7, align: &[] },
        QrVer { ver: 2, size: 25, data_cw: 34, ec_cw: 10, align: &[6, 18] },
        QrVer { ver: 3, size: 29, data_cw: 55, ec_cw: 15, align: &[6, 22] },
        QrVer { ver: 4, size: 33, data_cw: 80, ec_cw: 20, align: &[6, 26] },
        QrVer { ver: 5, size: 37, data_cw: 108, ec_cw: 26, align: &[6, 30] },
    ];
    let spec = VERSIONS.iter().find(|v| bytes.len() + 2 <= v.data_cw)?;

    let mut bits: Vec<bool> = Vec::with_capacity(spec.data_cw * 8);
    let push_bits = |dst: &mut Vec<bool>, val: u32, cnt: usize| {
        for i in (0..cnt).rev() {
            dst.push(((val >> i) & 1) != 0);
        }
    };
    push_bits(&mut bits, 0b0100, 4); // Byte mode
    push_bits(&mut bits, bytes.len() as u32, 8);
    for &b in bytes {
        push_bits(&mut bits, b as u32, 8);
    }
    let rem = spec.data_cw * 8 - bits.len();
    push_bits(&mut bits, 0, rem.min(4));
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut pad_idx = 0usize;
    while bits.len() < spec.data_cw * 8 {
        push_bits(&mut bits, if pad_idx % 2 == 0 { 0xEC } else { 0x11 }, 8);
        pad_idx += 1;
    }

    let mut data_cw = Vec::with_capacity(spec.data_cw);
    for c in 0..spec.data_cw {
        let mut byte = 0u8;
        for b in 0..8 {
            byte = (byte << 1) | (bits[c * 8 + b] as u8);
        }
        data_cw.push(byte);
    }
    let ec_cw = rs_remainder(&data_cw, spec.ec_cw);
    let mut all_cw = data_cw;
    all_cw.extend_from_slice(&ec_cw);

    let mut all_bits = Vec::with_capacity(all_cw.len() * 8 + 7);
    for cw in all_cw {
        for b in (0..8).rev() {
            all_bits.push(((cw >> b) & 1) != 0);
        }
    }

    let n = spec.size;
    let mut base_mods = vec![false; n * n];
    let mut is_func = vec![false; n * n];

    let set_fn = |mods: &mut [bool], func: &mut [bool], r: usize, c: usize, val: bool| {
        mods[r * n + c] = val;
        func[r * n + c] = true;
    };

    // Finder patterns + separators
    let finders = [(0usize, 0usize), (0, n - 7), (n - 7, 0)];
    for &(fr, fc) in &finders {
        for dr in -1i32..=7 {
            for dc in -1i32..=7 {
                let r = fr as i32 + dr;
                let c = fc as i32 + dc;
                if r >= 0 && r < n as i32 && c >= 0 && c < n as i32 {
                    let dist = dr.abs().max(dc.abs());
                    let ring = (dr - 3).abs().max((dc - 3).abs());
                    let black = if dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6 {
                        ring == 0 || ring == 1 || ring == 3
                    } else {
                        false
                    };
                    let _ = dist;
                    set_fn(&mut base_mods, &mut is_func, r as usize, c as usize, black);
                }
            }
        }
    }

    // Timing patterns
    for i in 8..(n - 8) {
        let v = (i % 2) == 0;
        if !is_func[6 * n + i] {
            set_fn(&mut base_mods, &mut is_func, 6, i, v);
        }
        if !is_func[i * n + 6] {
            set_fn(&mut base_mods, &mut is_func, i, 6, v);
        }
    }

    // Alignment patterns
    for &ar in spec.align {
        for &ac in spec.align {
            if is_func[ar * n + ac] {
                continue;
            }
            for dr in -2i32..=2 {
                for dc in -2i32..=2 {
                    let r = (ar as i32 + dr) as usize;
                    let c = (ac as i32 + dc) as usize;
                    let d = dr.abs().max(dc.abs());
                    set_fn(&mut base_mods, &mut is_func, r, c, d == 0 || d == 2);
                }
            }
        }
    }

    // Dark module + reserve format info cells
    set_fn(&mut base_mods, &mut is_func, 4 * spec.ver + 9, 8, true);
    for i in 0..9 {
        if i != 6 {
            is_func[8 * n + i] = true;
            is_func[i * n + 8] = true;
        }
    }
    for i in 0..8 {
        is_func[8 * n + (n - 1 - i)] = true;
        if i < 7 {
            is_func[(n - 1 - i) * n + 8] = true;
        }
    }

    // Zig-zag bit placement
    let mut bit_idx = 0usize;
    let mut right_col = (n as i32) - 1;
    let mut up = true;
    while right_col >= 1 {
        if right_col == 6 {
            right_col -= 1;
        }
        for step in 0..n {
            let r = if up { n - 1 - step } else { step };
            for offset in 0..=1 {
                let c = (right_col - offset) as usize;
                if !is_func[r * n + c] {
                    let b = all_bits.get(bit_idx).copied().unwrap_or(false);
                    base_mods[r * n + c] = b;
                    bit_idx += 1;
                }
            }
        }
        right_col -= 2;
        up = !up;
    }

    // Pick lowest-penalty mask 0..8
    let mut best_mods = Vec::new();
    let mut best_score = u32::MAX;
    for mask in 0..8usize {
        let mut mods = base_mods.clone();
        for r in 0..n {
            for c in 0..n {
                if is_func[r * n + c] {
                    continue;
                }
                let invert = match mask {
                    0 => (r + c) % 2 == 0,
                    1 => r % 2 == 0,
                    2 => c % 3 == 0,
                    3 => (r + c) % 3 == 0,
                    4 => (r / 2 + c / 3) % 2 == 0,
                    5 => ((r * c) % 2) + ((r * c) % 3) == 0,
                    6 => (((r * c) % 2) + ((r * c) % 3)) % 2 == 0,
                    _ => (((r + c) % 2) + ((r * c) % 3)) % 2 == 0,
                };
                if invert {
                    mods[r * n + c] = !mods[r * n + c];
                }
            }
        }
        apply_format_bits(&mut mods, n, mask);
        let sc = qr_penalty(&mods, n);
        if sc < best_score {
            best_score = sc;
            best_mods = mods;
        }
    }

    Some((n, best_mods))
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            res ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    res
}

fn rs_remainder(data: &[u8], ec_len: usize) -> Vec<u8> {
    let mut gen = vec![0u8; ec_len];
    gen[ec_len - 1] = 1;
    let mut root = 1u8;
    for _ in 0..ec_len {
        for j in 0..ec_len {
            let prev = gen[j];
            let next = if j + 1 < ec_len { gen[j + 1] } else { 0 };
            gen[j] = gf_mul(prev, root) ^ next;
        }
        root = gf_mul(root, 0x02);
    }

    let mut rem = vec![0u8; ec_len];
    for &b in data {
        let factor = b ^ rem[0];
        rem.copy_within(1.., 0);
        rem[ec_len - 1] = 0;
        for j in 0..ec_len {
            rem[j] ^= gf_mul(gen[j], factor);
        }
    }
    rem
}

fn apply_format_bits(mods: &mut [bool], n: usize, mask: usize) {
    // EC Level L = 01
    let data = (0b01 << 3) | (mask & 7);
    let mut rem = data << 10;
    for i in (10..=14).rev() {
        if ((rem >> i) & 1) != 0 {
            rem ^= 0b101_0011_0111 << (i - 10);
        }
    }
    let fmt = ((data << 10) | rem) ^ 0b101010000010010;
    let bit = |k: usize| ((fmt >> k) & 1) != 0;

    for i in 0..=5 {
        mods[8 * n + i] = bit(14 - i);
    }
    mods[8 * n + 7] = bit(8);
    mods[8 * n + 8] = bit(7);
    mods[7 * n + 8] = bit(6);
    for i in 9..=14 {
        mods[(14 - i) * n + 8] = bit(14 - i);
    }
    for i in 0..=7 {
        mods[8 * n + (n - 1 - i)] = bit(i);
    }
    for i in 8..=14 {
        mods[(n - 15 + i) * n + 8] = bit(i);
    }
}

fn qr_penalty(mods: &[bool], n: usize) -> u32 {
    let mut score = 0u32;
    let line_penalty = |get: &dyn Fn(usize) -> bool| -> u32 {
        let mut s = 0u32;
        let mut prev = get(0);
        let mut run = 1u32;
        for i in 1..n {
            let cur = get(i);
            if cur == prev {
                run += 1;
            } else {
                if run >= 5 {
                    s += 3 + (run - 5);
                }
                prev = cur;
                run = 1;
            }
        }
        if run >= 5 {
            s += 3 + (run - 5);
        }
        s
    };
    for r in 0..n {
        score += line_penalty(&|c| mods[r * n + c]);
    }
    for c in 0..n {
        score += line_penalty(&|r| mods[r * n + c]);
    }
    for r in 0..(n - 1) {
        for c in 0..(n - 1) {
            let a = mods[r * n + c];
            if a == mods[r * n + c + 1] && a == mods[(r + 1) * n + c] && a == mods[(r + 1) * n + c + 1] {
                score += 3;
            }
        }
    }
    let dark = mods.iter().filter(|&&b| b).count();
    let pct = (dark * 100) / (n * n);
    let diff = (pct as i32 - 50).abs() / 5;
    score + (diff as u32) * 10
}

const MOBILE_PLAYER_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no" />
<title>CenterStage Audio — Mobile Speaker</title>
<style>
  :root {
    --bg: #0c0907;
    --card: #17120e;
    --border: #32271d;
    --gold: #e6bf86;
    --gold-dim: #9c7e52;
    --green: #5bd48b;
    --amber: #f0aa55;
    --red: #e46c6c;
    --text: #f3ede4;
    --muted: #9b8e7e;
  }
  * { box-sizing: border-box; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; }
  body {
    margin: 0; padding: 18px; min-height: 100dvh;
    background: radial-gradient(circle at top center, #261b10 0%, var(--bg) 60%);
    color: var(--text); display: flex; flex-direction: column; align-items: center; justify-content: center;
  }
  .wrap { width: 100%; max-width: 410px; display: flex; flex-direction: column; gap: 14px; }
  .card {
    background: var(--card); border: 1px solid var(--border); border-radius: 16px; padding: 18px;
    box-shadow: 0 10px 30px rgba(0,0,0,0.45);
  }
  .brand { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
  .brand-title { font-size: 19px; font-weight: 700; color: var(--gold); letter-spacing: 0.2px; }
  .pill {
    font-size: 12px; font-weight: 600; padding: 5px 11px; border-radius: 999px;
    border: 1px solid var(--border); background: #211a14; color: var(--muted);
  }
  .pill.live { border-color: rgba(91,212,139,0.5); color: var(--green); background: rgba(91,212,139,0.12); }
  .pill.wait { border-color: rgba(240,170,85,0.45); color: var(--amber); background: rgba(240,170,85,0.1); }
  label { display: block; font-size: 12px; color: var(--muted); margin-bottom: 6px; }
  input[type=text] {
    width: 100%; padding: 11px 12px; border-radius: 10px; border: 1px solid var(--border);
    background: #100c09; color: var(--text); font-size: 15px; outline: none;
  }
  input[type=text]:focus { border-color: var(--gold); }
  .row { display: flex; gap: 10px; align-items: center; }
  .btn {
    width: 100%; padding: 15px 16px; border-radius: 12px; border: none; font-size: 16px; font-weight: 700;
    cursor: pointer; background: linear-gradient(135deg, #f0cf9b, #d2a463); color: #161008;
    transition: transform 0.08s ease;
  }
  .btn:active { transform: scale(0.985); }
  .btn.secondary {
    background: #231b14; color: var(--text); border: 1px solid var(--border); font-size: 14px; padding: 11px 12px;
  }
  .btn.muted { background: #3b1e1e; color: #ffb4b4; border: 1px solid #753939; }
  .role-box {
    padding: 12px; border-radius: 12px; background: #120e0a; border: 1px solid var(--border);
    display: flex; justify-content: space-between; align-items: center;
  }
  .role-val { font-size: 16px; font-weight: 700; color: var(--gold); }
  .meter-bg { width: 100%; height: 10px; background: #100c09; border-radius: 99px; overflow: hidden; border: 1px solid var(--border); }
  .meter-fill { width: 0%; height: 100%; background: linear-gradient(90deg, var(--gold), var(--green)); }
  input[type=range] { width: 100%; accent-color: var(--gold); height: 28px; }
  .stats { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; margin-top: 8px; }
  .stat { background: #120e0a; border: 1px solid var(--border); border-radius: 10px; padding: 9px 11px; }
  .stat-k { font-size: 11px; color: var(--muted); }
  .stat-v { font-size: 14px; font-weight: 700; margin-top: 2px; }
  .hint { font-size: 12px; line-height: 1.45; color: var(--muted); text-align: center; }
</style>
</head>
<body>
<div class="wrap">
  <div class="card">
    <div class="brand">
      <div>
        <div class="brand-title">CenterStage Audio</div>
        <div style="font-size:12px;color:var(--muted);">Mobile Wireless Speaker</div>
      </div>
      <div id="statusPill" class="pill">Ready</div>
    </div>
  </div>

  <div class="card" style="display:flex;flex-direction:column;gap:12px;">
    <div>
      <label for="devName">Speaker Name (Shown on PC)</label>
      <input id="devName" type="text" maxlength="32" placeholder="My Phone Speaker" />
    </div>
    <div class="row">
      <div style="flex:1;">
        <label for="pinInput">Pairing PIN</label>
        <input id="pinInput" type="text" maxlength="8" placeholder="4-digit PIN" />
      </div>
      <div style="flex:1;">
        <label for="bufPreset">Audio Buffer</label>
        <select id="bufPreset" style="width:100%;padding:11px;border-radius:10px;border:1px solid var(--border);background:#100c09;color:var(--text);font-size:14px;">
          <option value="0.045">USB Safe Low (45 ms)</option>
          <option value="0.075" selected>Balanced Wi-Fi (75 ms)</option>
          <option value="0.105">High-Jitter Wi-Fi (105 ms)</option>
        </select>
      </div>
    </div>
    <button id="connectBtn" class="btn">Connect &amp; Activate Phone Speaker</button>
    <div id="errBox" style="display:none;font-size:13px;color:var(--red);text-align:center;"></div>
  </div>

  <div class="card" style="display:flex;flex-direction:column;gap:12px;">
    <div class="role-box">
      <div>
        <div style="font-size:11px;color:var(--muted);">ASSIGNED PC CHANNEL</div>
        <div id="roleLabel" class="role-val">Waiting to connect</div>
      </div>
      <button id="muteBtn" class="btn secondary" style="width:auto;min-width:86px;">Mute</button>
    </div>

    <div>
      <div class="row" style="justify-content:space-between;">
        <label style="margin:0;">Phone Volume</label>
        <span id="volText" style="font-size:13px;font-weight:700;color:var(--gold);">100%</span>
      </div>
      <input id="volSlider" type="range" min="0" max="100" value="100" />
    </div>

    <div>
      <div class="row" style="justify-content:space-between;margin-bottom:5px;">
        <label style="margin:0;">Live Audio Level</label>
        <span id="wakeText" style="font-size:11px;color:var(--muted);">Background lock-screen audio ready</span>
      </div>
      <div class="meter-bg"><div id="meterFill" class="meter-fill"></div></div>
    </div>

    <div class="stats">
      <div class="stat"><div class="stat-k">Network RTT</div><div id="statLat" class="stat-v">-- ms</div></div>
      <div class="stat"><div class="stat-k">Audio Buffer</div><div id="statBuf" class="stat-v">-- ms</div></div>
    </div>
  </div>

  <div class="hint">Screen-off playback anchor active cleanly via OS Media Controls. Use PC hardware/phone buttons or sliders anytime without interrupting playback.</div>
</div>

<audio id="bgKeepAlive" loop playsinline style="display:none;"></audio>

<script>
(() => {
  const qs = new URLSearchParams(location.search);
  const nameEl = document.getElementById('devName');
  const pinEl = document.getElementById('pinInput');
  const bufEl = document.getElementById('bufPreset');
  const btn = document.getElementById('connectBtn');
  const muteBtn = document.getElementById('muteBtn');
  const volEl = document.getElementById('volSlider');
  const volText = document.getElementById('volText');
  const statusPill = document.getElementById('statusPill');
  const roleLabel = document.getElementById('roleLabel');
  const meterFill = document.getElementById('meterFill');
  const statLat = document.getElementById('statLat');
  const statBuf = document.getElementById('statBuf');
  const errBox = document.getElementById('errBox');
  const wakeText = document.getElementById('wakeText');
  const bgEl = document.getElementById('bgKeepAlive');

  let tok = localStorage.getItem('cs_mob_tok');
  if (!tok) {
    tok = 'p_' + Math.random().toString(36).slice(2, 10);
    localStorage.setItem('cs_mob_tok', tok);
  }
  const savedName = localStorage.getItem('cs_mob_name');
  if (savedName) {
    nameEl.value = savedName;
  } else {
    const ua = navigator.userAgent;
    nameEl.value = /iPhone/i.test(ua) ? 'iPhone Speaker' : /iPad/i.test(ua) ? 'iPad Speaker' : /Android/i.test(ua) ? 'Android Phone' : 'Mobile Device';
  }
  if (qs.get('pin')) pinEl.value = qs.get('pin');
  else if (localStorage.getItem('cs_mob_pin')) pinEl.value = localStorage.getItem('cs_mob_pin');

  const isUsbLink = location.hostname === '127.0.0.1' || location.hostname.startsWith('192.168.42.') || location.hostname.startsWith('172.20.');
  if (isUsbLink) {
    bufEl.value = '0.045';
  }

  let ws = null;
  let actx = null;
  let gainNode = null;
  let workletNode = null;
  let workletUrl = null;
  let workletQMs = 0;
  let kaOsc = null;
  let kaGain = null;
  let scheduledEnd = 0;
  let clkOffset = null;
  let lastRawCtx = -1;
  let obsQuantum = 0.04;
  let smoothQMs = 0;
  let coalL = [];
  let coalR = [];
  let coalFrames = 0;
  let isMuted = false;
  let volPct = 100;
  let targetLead = parseFloat(bufEl.value) || 0.075;
  let connected = false;
  let wantConnected = false;
  let reconTimer = null;
  let watchdogTimer = null;
  let ctrlTimer = null;
  let wakeLock = null;
  let keepAliveUrl = null;
  let userMediaPause = false;
  let bgPlaybackConfirmed = false;
  let lastReconMs = 0;
  let reconAttempts = 0;
  let lastDomRms = -1;
  let lastUiPaintMs = 0;

  // Build valid 2-second 48 kHz mono 23 Hz sub-audible WAV anchor (46 exact integer cycles -> 0 loop click):
  // -39 dBFS peak / -42 dBFS RMS clears Chromium & OEM SilenceFilter (-50 dBFS) on LG, Samsung, Xiaomi, iOS,
  // holding Android Foreground MediaPlaybackService active when screen turns OFF while staying inaudible.
  function ensureSilentWavUrl() {
    if (keepAliveUrl) return keepAliveUrl;
    const sr = 48000;
    const samples = sr * 2;
    const dataLen = samples * 2;
    const buf = new ArrayBuffer(44 + dataLen);
    const dv = new DataView(buf);
    const ws4 = (o, s) => { for (let i = 0; i < 4; i++) dv.setUint8(o + i, s.charCodeAt(i)); };
    ws4(0, 'RIFF'); dv.setUint32(4, 36 + dataLen, true);
    ws4(8, 'WAVE'); ws4(12, 'fmt '); dv.setUint32(16, 16, true);
    dv.setUint16(20, 1, true); dv.setUint16(22, 1, true);
    dv.setUint32(24, sr, true); dv.setUint32(28, sr * 2, true);
    dv.setUint16(32, 2, true); dv.setUint16(34, 16, true);
    ws4(36, 'data'); dv.setUint32(40, dataLen, true);
    const w = (2 * Math.PI * 23.0) / sr;
    for (let i = 0; i < samples; i++) {
      dv.setInt16(44 + i * 2, Math.round(Math.sin(w * i) * 560), true);
    }
    keepAliveUrl = URL.createObjectURL(new Blob([buf], { type: 'audio/wav' }));
    return keepAliveUrl;
  }

  function refreshWakeStatusText() {
    if (!wantConnected) return;
    if (bgPlaybackConfirmed && wakeLock) {
      wakeText.textContent = 'Screen-off Lockscreen Media + WakeLock active';
    } else if (bgPlaybackConfirmed) {
      wakeText.textContent = 'Screen-off Lockscreen Media active';
    } else if (wakeLock) {
      wakeText.textContent = 'WakeLock active · Lockscreen service starting...';
    } else {
      wakeText.textContent = 'Background media audio active';
    }
  }

  function startBackgroundMediaSession() {
    userMediaPause = false;
    try {
      if (bgEl) {
        if (!bgEl.src) bgEl.src = ensureSilentWavUrl();
        bgEl.volume = 0.65;
        const p = bgEl.play();
        if (p && typeof p.then === 'function') {
          p.then(() => {
            bgPlaybackConfirmed = true;
            refreshWakeStatusText();
          }).catch(() => {
            bgPlaybackConfirmed = false;
          });
        } else {
          bgPlaybackConfirmed = true;
        }
      }
      if ('mediaSession' in navigator) {
        navigator.mediaSession.metadata = new MediaMetadata({
          title: 'CenterStage Mobile Speaker',
          artist: nameEl.value.trim() || 'Live Surround Sync',
          album: 'CenterStage Audio',
        });
        navigator.mediaSession.playbackState = 'playing';
        navigator.mediaSession.setActionHandler('play', () => {
          userMediaPause = false;
          if (actx && actx.state === 'suspended') actx.resume().catch(() => {});
          if (bgEl && bgEl.paused) bgEl.play().catch(() => {});
          isMuted = false; applyGain(); sendCtrlImmediate();
        });
        navigator.mediaSession.setActionHandler('pause', () => {
          userMediaPause = true;
          isMuted = true; applyGain(); sendCtrlImmediate();
        });
      }
    } catch (_) {}
  }

  function stopBackgroundMediaSession() {
    userMediaPause = true;
    bgPlaybackConfirmed = false;
    try {
      if (bgEl && !bgEl.paused) bgEl.pause();
      if ('mediaSession' in navigator) {
        navigator.mediaSession.playbackState = 'none';
      }
    } catch (_) {}
  }

  function smoothNow() {
    if (!actx) return 0;
    const raw = actx.currentTime;
    const perf = performance.now() / 1000.0;
    if (raw > lastRawCtx && raw > 0) {
      if (lastRawCtx > 0) {
        const dt = raw - lastRawCtx;
        if (dt >= 0.015 && dt <= 0.14) {
          obsQuantum = Math.max(obsQuantum * 0.92, dt);
        }
      }
      lastRawCtx = raw;
      const est = raw - perf;
      if (clkOffset === null || est > clkOffset) {
        clkOffset = est;
      } else {
        clkOffset = clkOffset * 0.96 + est * 0.04;
      }
    }
    if (clkOffset === null) return raw;
    const base = Math.max(0.02, actx.baseLatency || 0.04, obsQuantum);
    return Math.max(raw, Math.min(raw + base, perf + clkOffset));
  }

  function resetTimeline() {
    scheduledEnd = actx ? (smoothNow() + targetLead) : 0;
    workletQMs = targetLead * 1000;
    smoothQMs = targetLead * 1000;
    coalL = [];
    coalR = [];
    coalFrames = 0;
    if (workletNode) {
      workletNode.port.postMessage({ t: 'reset', targetLead });
    }
  }

  function applyGain() {
    if (gainNode && actx) {
      gainNode.gain.setTargetAtTime(isMuted ? 0.0 : (volPct / 100.0), actx.currentTime, 0.015);
    }
    volEl.value = String(volPct);
    volText.textContent = isMuted ? 'Muted' : (volPct + '%');
    muteBtn.textContent = isMuted ? 'Unmute' : 'Mute';
    muteBtn.className = isMuted ? 'btn secondary muted' : 'btn secondary';
  }

  function sendCtrlImmediate(extra) {
    if (ws && ws.readyState === 1) {
      ws.send(JSON.stringify(Object.assign({ type: 'ctrl', volPct, muted: isMuted, name: nameEl.value.trim() }, extra || {})));
    }
  }

  function sendCtrlThrottled() {
    if (ctrlTimer) return;
    ctrlTimer = setTimeout(() => {
      ctrlTimer = null;
      sendCtrlImmediate();
    }, 45);
  }

  bufEl.addEventListener('change', () => {
    targetLead = parseFloat(bufEl.value) || 0.075;
    if (workletNode) {
      workletNode.port.postMessage({ t: 'cfg', targetLead });
    } else {
      resetTimeline();
    }
  });

  volEl.addEventListener('input', () => {
    volPct = parseInt(volEl.value, 10) || 0;
    if (volPct > 0) isMuted = false;
    applyGain();
    sendCtrlThrottled();
  });

  volEl.addEventListener('change', () => {
    if (ctrlTimer) { clearTimeout(ctrlTimer); ctrlTimer = null; }
    sendCtrlImmediate();
  });

  muteBtn.addEventListener('click', () => {
    isMuted = !isMuted;
    applyGain();
    sendCtrlImmediate();
  });

  nameEl.addEventListener('change', () => {
    localStorage.setItem('cs_mob_name', nameEl.value.trim());
    sendCtrlImmediate();
  });

  function backgroundKeepAliveTick() {
    if (!wantConnected) return;
    if (actx && actx.state === 'suspended') { actx.resume().catch(() => {}); }
    if (bgEl && bgEl.paused && !userMediaPause) { bgEl.play().catch(() => {}); }
    if ('mediaSession' in navigator) {
      navigator.mediaSession.playbackState = userMediaPause ? 'paused' : 'playing';
    }
    const nowMs = Date.now();
    if ((!ws || ws.readyState > 1) && (nowMs - lastReconMs) >= 1200) {
      openWsConnection();
    }
  }

  async function reqWakeLock() {
    try {
      if (navigator.wakeLock) {
        wakeLock = await navigator.wakeLock.request('screen');
        wakeLock.addEventListener('release', () => { wakeLock = null; refreshWakeStatusText(); });
        refreshWakeStatusText();
      }
    } catch (_) {
      refreshWakeStatusText();
    }
  }

  if (bgEl) {
    // HTMLAudio timeupdate fires on Chromium's foreground MediaPlayback thread even while screen-off JS timers freeze
    bgEl.addEventListener('timeupdate', backgroundKeepAliveTick);
    bgEl.addEventListener('pause', () => {
      if (wantConnected && !userMediaPause) {
        setTimeout(() => {
          if (wantConnected && !userMediaPause && bgEl.paused) bgEl.play().catch(() => {});
        }, 80);
      }
    });
  }
  document.addEventListener('visibilitychange', () => {
    if (wantConnected) {
      backgroundKeepAliveTick();
      if (document.visibilityState === 'visible' && !wakeLock) { reqWakeLock(); }
    }
  });
  document.addEventListener('resume', backgroundKeepAliveTick);
  window.addEventListener('pageshow', backgroundKeepAliveTick);

  function setStatus(txt, cls) {
    statusPill.textContent = txt;
    statusPill.className = 'pill ' + (cls || '');
  }

  // Dual playback path:
  // 1) AudioWorklet circular ring buffer on USB/HTTPS (zero per-packet GC, zero overlap, 0 AudioFlinger underruns)
  // 2) Strictly monotonic non-overlapping AudioBufferSourceNode scheduler on HTTP Wi-Fi fallback
  function schedulePcm(buf) {
    if (!actx || !gainNode) return;
    if (buf.byteLength < 16) return;
    const view = new DataView(buf);
    if (view.getUint8(0) !== 0x43 || view.getUint8(1) !== 0x53 || view.getUint8(2) !== 0x4D || view.getUint8(3) !== 0x31) return;
    const sr = Math.max(8000, view.getUint16(8, true) * 100);
    const flags = view.getUint16(10, true);
    const frames = (buf.byteLength - 12) >> 2;
    if (frames <= 0) return;

    let sumSq = 0;
    let off = 12;
    const inv = 1.0 / 32768.0;

    if (workletNode) {
      const lArr = new Float32Array(frames);
      const rArr = new Float32Array(frames);
      for (let i = 0; i < frames; i++) {
        const l = view.getInt16(off, true) * inv;
        const r = view.getInt16(off + 2, true) * inv;
        off += 4;
        lArr[i] = l;
        rArr[i] = r;
        sumSq += l * l + r * r;
      }
      workletNode.port.postMessage({ t: 'pcm', l: lArr, r: rArr }, [lArr.buffer, rArr.buffer]);
    } else {
      const now = smoothNow();
      const gapNow = (scheduledEnd - now) < 0.002;
      const chunkL = new Float32Array(frames);
      const chunkR = new Float32Array(frames);
      for (let i = 0; i < frames; i++) {
        const l = view.getInt16(off, true) * inv;
        const r = view.getInt16(off + 2, true) * inv;
        off += 4;
        chunkL[i] = l;
        chunkR[i] = r;
        sumSq += l * l + r * r;
      }
      coalL.push(chunkL);
      coalR.push(chunkR);
      coalFrames += frames;
      // Flush immediately on startup/gap; otherwise batch 10ms packets into 20ms (960) nodes for crisp low-overhead Wi-Fi
      if (!gapNow && coalFrames < 960) {
        return;
      }

      const totFrames = coalFrames;
      const lead = scheduledEnd - now;
      const dur = totFrames / sr;

      // Tighter burst cap: never stack +85ms Wi-Fi lag backlog; flush and drop stale TCP burst excess cleanly
      if (lead > targetLead + 0.032) {
        coalL = [];
        coalR = [];
        coalFrames = 0;
        return;
      }

      const ab = actx.createBuffer(2, totFrames, sr);
      const chL = ab.getChannelData(0);
      const chR = ab.getChannelData(1);
      let wp = 0;
      for (let k = 0; k < coalL.length; k++) {
        chL.set(coalL[k], wp);
        chR.set(coalR[k], wp);
        wp += coalL[k].length;
      }
      coalL = [];
      coalR = [];
      coalFrames = 0;

      let startAt = scheduledEnd;
      let rate = 1.0;
      if (lead < 0.002) {
        startAt = now + targetLead;
        const fadeN = Math.min(totFrames, 144);
        for (let i = 0; i < fadeN; i++) {
          const g = 0.5 * (1.0 - Math.cos(Math.PI * i / fadeN));
          chL[i] *= g;
          chR[i] *= g;
        }
      } else {
        const err = lead - targetLead;
        rate = Math.max(0.986, Math.min(1.018, 1.0 + err * 0.28));
      }

      const src = actx.createBufferSource();
      src.buffer = ab;
      if (rate !== 1.0) {
        src.playbackRate.value = rate;
      }
      src.connect(gainNode);
      src.start(startAt);
      scheduledEnd = startAt + dur / rate;
      const instQ = Math.max(0, (scheduledEnd - now) * 1000);
      smoothQMs = smoothQMs <= 0 ? instQ : (smoothQMs * 0.7 + instQ * 0.3);
    }

    const latestRms = (flags & 1) ? 0 : Math.sqrt(sumSq / (frames * 2));
    const nowPerf = performance.now();
    if (nowPerf - lastUiPaintMs >= 65) {
      lastUiPaintMs = nowPerf;
      const pct = Math.min(100, Math.round(latestRms * 240));
      if (pct !== lastDomRms) {
        lastDomRms = pct;
        meterFill.style.width = pct + '%';
      }
    }
  }

  function clearRecon() {
    if (reconTimer) { clearTimeout(reconTimer); reconTimer = null; }
  }

  function disconnectWs() {
    wantConnected = false;
    connected = false;
    clearRecon();
    if (watchdogTimer) { clearInterval(watchdogTimer); watchdogTimer = null; }
    if (kaOsc) { try { kaOsc.stop(); kaOsc.disconnect(); } catch (_) {} kaOsc = null; }
    if (kaGain) { try { kaGain.disconnect(); } catch (_) {} kaGain = null; }
    stopBackgroundMediaSession();
    resetTimeline();
    if (ws) { try { ws.close(); } catch (_) {} ws = null; }
    if (wakeLock) { try { wakeLock.release(); } catch (_) {} wakeLock = null; }
    btn.textContent = 'Connect & Activate Phone Speaker';
    setStatus('Disconnected', '');
  }

  function openWsConnection() {
    if (!wantConnected) return;
    clearRecon();
    lastReconMs = Date.now();
    const pin = pinEl.value.trim();
    localStorage.setItem('cs_mob_pin', pin);
    localStorage.setItem('cs_mob_name', nameEl.value.trim());
    const wsUrl = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws' + (pin ? ('?pin=' + encodeURIComponent(pin)) : '');
    setStatus('Connecting...', 'wait');
    btn.textContent = 'Disconnect Mobile Speaker';

    const curWs = new WebSocket(wsUrl);
    ws = curWs;
    curWs.binaryType = 'arraybuffer';
    curWs.onopen = () => {
      errBox.style.display = 'none';
      connected = true;
      reconAttempts = 0;
      resetTimeline();
      btn.textContent = 'Disconnect Mobile Speaker';
      setStatus('Live Connected', 'live');
      const outLatSec = actx ? (actx.outputLatency > 0 ? actx.outputLatency : (actx.baseLatency || 0.04)) : 0.04;
      const outLatMs = Math.round(outLatSec * 1000);
      const baseLatMs = Math.round(((actx && actx.baseLatency) ? actx.baseLatency : 0.04) * 1000);
      curWs.send(JSON.stringify({
        type: 'hello',
        token: tok,
        pin,
        name: nameEl.value.trim() || 'Mobile Phone',
        ua: navigator.userAgent,
        sr: actx.sampleRate || 48000,
        outputLatMs: outLatMs,
        baseLatMs: baseLatMs,
        targetLeadMs: Math.round(targetLead * 1000),
        volPct,
        muted: isMuted
      }));
    };
    curWs.onmessage = (ev) => {
      if (typeof ev.data !== 'string') {
        schedulePcm(ev.data);
        return;
      }
      try {
        const msg = JSON.parse(ev.data);
        if (msg.type === 'welcome' || msg.type === 'state' || msg.type === 'ctrl') {
          if (typeof msg.role === 'string' && msg.role) roleLabel.textContent = msg.role;
          if (msg.type === 'ctrl') {
            if (typeof msg.volPct === 'number') volPct = msg.volPct;
            if (typeof msg.muted === 'boolean') isMuted = msg.muted;
            applyGain();
          }
          if (typeof msg.rttMs === 'number') statLat.textContent = Math.round(msg.rttMs) + ' ms RTT';
        } else if (msg.type === 'ping') {
          const rawQ = actx ? Math.max(0, (scheduledEnd - smoothNow()) * 1000) : 0;
          const qMs = workletNode ? workletQMs : rawQ;
          const outLatSec = actx ? (actx.outputLatency > 0 ? actx.outputLatency : (actx.baseLatency || 0.04)) : 0.04;
          const outMs = outLatSec * 1000;
          const baseMs = ((actx && actx.baseLatency) ? actx.baseLatency : 0.04) * 1000;
          statBuf.textContent = 'Audio ' + Math.round(outMs) + 'ms · ' + Math.round(qMs) + 'ms q';
          curWs.send(JSON.stringify({
            type: 'pong',
            t: msg.t,
            queuedMs: qMs,
            outputLatMs: outMs,
            baseLatMs: baseMs,
            targetLeadMs: Math.round(targetLead * 1000)
          }));
        } else if (msg.type === 'error') {
          errBox.textContent = msg.msg || 'Connection rejected';
          errBox.style.display = 'block';
          disconnectWs();
        }
      } catch (_) {}
    };
    curWs.onclose = () => {
      if (ws === curWs) ws = null;
      connected = false;
      if (wantConnected) {
        setStatus('Reconnecting...', 'wait');
        resetTimeline();
        clearRecon();
        const delayMs = reconAttempts === 0 ? 450 : 1400;
        reconAttempts++;
        reconTimer = setTimeout(openWsConnection, delayMs);
      } else {
        setStatus('Disconnected', '');
        btn.textContent = 'Connect & Activate Phone Speaker';
      }
    };
    curWs.onerror = () => {
      if (!wantConnected) {
        errBox.textContent = 'Cannot reach PC. Check same Wi-Fi network and allow TCP port in Windows Firewall.';
        errBox.style.display = 'block';
      }
    };
  }

  btn.addEventListener('click', async () => {
    errBox.style.display = 'none';
    if (wantConnected || connected) {
      disconnectWs();
      return;
    }
    wantConnected = true;
    // CRITICAL FOR ANDROID/iOS SCREEN-OFF: Start <audio> MediaPlayback anchor + MediaSession
    // SYNCHRONOUSLY inside the user click gesture BEFORE any await (otherwise strict browsers fail bgEl.play()).
    startBackgroundMediaSession();
    try {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (!actx) {
        try {
          // Use 'balanced' so Android Chrome opens FastMixer AudioOut_D (~29 ms HAL) with ZERO hardware underruns
          // (whereas latencyHint: 0 starves 2.67 ms AAudio callbacks and causes crackling/stutter).
          actx = new Ctx({ latencyHint: 'balanced' });
        } catch (_) {
          try {
            actx = new Ctx({ latencyHint: 'interactive' });
          } catch (__) {
            actx = new Ctx();
          }
        }
        actx.onstatechange = () => {
          if (wantConnected && actx.state === 'suspended') {
            actx.resume().catch(() => {});
          }
        };
        gainNode = actx.createGain();
        gainNode.connect(actx.destination);

        if (actx.audioWorklet && !workletNode) {
          try {
            const wCode = [
              "class CSRing extends AudioWorkletProcessor {",
              "  constructor(){",
              "    super();",
              "    this.S=32768; this.M=32767;",
              "    this.L=new Float32Array(this.S); this.R=new Float32Array(this.S);",
              "    this.w=0; this.r=0; this.primed=false; this.fade=0; this.tl=" + targetLead + "; this.tick=0;",
              "    this.port.onmessage=(e)=>{",
              "      const d=e.data;",
              "      if(d.t==='pcm'){",
              "        const l=d.l, r=d.r, n=l.length;",
              "        if(this.w - this.r > this.S - 2048){ this.r = this.w - Math.round(this.tl * sampleRate); this.fade=96; }",
              "        for(let i=0;i<n;i++){ const idx=(this.w++)&this.M; this.L[idx]=l[i]; this.R[idx]=r[i]; }",
              "      } else if(d.t==='reset'){ this.tl=d.targetLead||0.045; this.r=this.w; this.primed=false; this.fade=96; }",
              "      else if(d.t==='cfg'){ this.tl=d.targetLead||0.045; }",
              "    };",
              "  }",
              "  process(ins,outs){",
              "    const oL=outs[0][0], oR=outs[0][1];",
              "    if(!oL) return true;",
              "    const len=oL.length, tgt=Math.max(256, Math.round(this.tl*sampleRate));",
              "    let av=this.w - this.r;",
              "    if(!this.primed){ if(av>=tgt){ this.primed=true; this.fade=96; } else { oL.fill(0); if(oR)oR.fill(0); return true; } }",
              "    const maxAv=tgt + Math.round(0.036*sampleRate);",
              "    if(av>maxAv){ this.r=this.w-tgt; av=tgt; this.fade=96; }",
              "    let rate=1.0;",
              "    if(av>16){ rate=Math.max(0.986, Math.min(1.018, 1.0 + (av - tgt)*0.000022)); }",
              "    for(let i=0;i<len;i++){",
              "      if(this.r+2>=this.w){ this.primed=false; oL[i]=0; if(oR)oR[i]=0; continue; }",
              "      const i0=Math.floor(this.r), f=this.r-i0, a=i0&this.M, b=(i0+1)&this.M;",
              "      let g=1.0; if(this.fade>0){ g=1.0-(this.fade/96.0); this.fade--; }",
              "      const sL=(this.L[a]+(this.L[b]-this.L[a])*f)*g;",
              "      const sR=(this.R[a]+(this.R[b]-this.R[a])*f)*g;",
              "      oL[i]=sL; if(oR) oR[i]=sR;",
              "      this.r+=rate;",
              "    }",
              "    if((++this.tick & 7)===0){ this.port.postMessage({ q: Math.max(0, (this.w - this.r)*1000/sampleRate) }); }",
              "    return true;",
              "  }",
              "}",
              "registerProcessor('cs-ring', CSRing);"
            ].join("\n");
            workletUrl = URL.createObjectURL(new Blob([wCode], { type: 'application/javascript' }));
            await actx.audioWorklet.addModule(workletUrl);
            workletNode = new AudioWorkletNode(actx, 'cs-ring', {
              numberOfInputs: 0,
              numberOfOutputs: 1,
              outputChannelCount: [2]
            });
            workletNode.port.onmessage = (ev) => {
              if (ev.data && typeof ev.data.q === 'number') workletQMs = ev.data.q;
            };
            workletNode.connect(gainNode);
          } catch (_) {
            workletNode = null;
          }
        }
      }
      if (actx.state === 'suspended') await actx.resume();
      if (!kaOsc) {
        try {
          kaGain = actx.createGain();
          kaGain.gain.value = 0.003;
          kaGain.connect(actx.destination);
          kaOsc = actx.createOscillator();
          kaOsc.frequency.value = 23;
          kaOsc.connect(kaGain);
          kaOsc.start(0);
        } catch (_) {}
      }
      resetTimeline();
      applyGain();
      reqWakeLock();
      startBackgroundMediaSession();
      if (!watchdogTimer) {
        watchdogTimer = setInterval(backgroundKeepAliveTick, 1000);
      }
    } catch (e) {
      wantConnected = false;
      stopBackgroundMediaSession();
      errBox.textContent = 'Browser WebAudio init failed: ' + e;
      errBox.style.display = 'block';
      return;
    }

    openWsConnection();
  });
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ws_accept_key_rfc6455_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn test_qr_matrix_generates_valid_finders_and_timing() {
        let (n, mods) = generate_qr_matrix("http://192.168.1.45:48250/?pin=4821").expect("QR must encode LAN URL");
        assert!(n >= 21 && mods.len() == n * n);
        // Top-left finder corners + center must be dark
        assert!(mods[0]);
        assert!(mods[3 * n + 3]);
        // Top-right and bottom-left centers dark
        assert!(mods[3 * n + (n - 4)]);
        assert!(mods[(n - 4) * n + 3]);
        // Timing line alternation at row 6 col 8..10
        assert_eq!(mods[6 * n + 8], true);
        assert_eq!(mods[6 * n + 9], false);
        assert_eq!(mods[6 * n + 10], true);
        // Copy 1 & Copy 2 of 15-bit Format Information must match bit-for-bit around finders
        let copy1: Vec<bool> = vec![
            mods[0 * n + 8], mods[1 * n + 8], mods[2 * n + 8], mods[3 * n + 8], mods[4 * n + 8],
            mods[5 * n + 8], mods[7 * n + 8], mods[8 * n + 8], mods[8 * n + 7], mods[8 * n + 5],
            mods[8 * n + 4], mods[8 * n + 3], mods[8 * n + 2], mods[8 * n + 1], mods[8 * n + 0],
        ];
        let copy2: Vec<bool> = vec![
            mods[8 * n + (n - 1)], mods[8 * n + (n - 2)], mods[8 * n + (n - 3)], mods[8 * n + (n - 4)],
            mods[8 * n + (n - 5)], mods[8 * n + (n - 6)], mods[8 * n + (n - 7)], mods[8 * n + (n - 8)],
            mods[(n - 7) * n + 8], mods[(n - 6) * n + 8], mods[(n - 5) * n + 8], mods[(n - 4) * n + 8],
            mods[(n - 3) * n + 8], mods[(n - 2) * n + 8], mods[(n - 1) * n + 8],
        ];
        assert_eq!(copy1, copy2, "Format info copy 1 and copy 2 must match ISO/IEC 18004");
        assert!(mods[(n - 8) * n + 8], "Dark module must stay true");
    }

    #[test]
    fn test_mobile_bridge_http_ws_local_loopback_stream() {
        let bridge = MobileBridge::new(None);
        bridge.set_pin_if_nonempty("4242");
        let port = bridge.start(48265).expect("bind mobile loopback");

        let mut ws = TcpStream::connect(("127.0.0.1", port)).expect("connect ws");
        ws.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!(
            "GET /ws?pin=4242 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).unwrap();
        let mut rdr = BufReader::new(ws.try_clone().unwrap());
        let mut hdrs = String::new();
        loop {
            let mut l = String::new();
            rdr.read_line(&mut l).unwrap();
            hdrs.push_str(&l);
            if l == "\r\n" || l.is_empty() {
                break;
            }
        }
        assert!(hdrs.contains("101 Switching Protocols"));
        assert!(hdrs.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        // Send masked hello
        let hello = br#"{"type":"hello","token":"unit1","pin":"4242","name":"Galaxy Test","ua":"Android","sr":48000,"volPct":85,"muted":false}"#;
        let mut f = Vec::new();
        f.push(0x81);
        f.push(0x80 | 126);
        f.extend_from_slice(&(hello.len() as u16).to_be_bytes());
        f.extend_from_slice(&[0u8; 4]);
        f.extend_from_slice(hello);
        ws.write_all(&f).unwrap();

        let (op, welcome) = read_ws_frame(&mut rdr).unwrap().expect("welcome frame");
        assert_eq!(op, 0x1);
        assert!(String::from_utf8_lossy(&welcome).contains("mobile:unit1"));

        // Verify audio push packetizer emits clean 1440-frame (30 ms) CSM1 binary frames,
        // preserves pure 1000 Hz sine waveform fidelity across irregular push chunks, and flush_client sends tail
        let mut phase = 0.0_f64;
        let mut gen = |n: usize| -> Vec<f32> {
            let mut v = Vec::with_capacity(n * 2);
            for _ in 0..n {
                phase += 2.0 * std::f64::consts::PI * 1000.0 / 48000.0;
                let s = (phase.sin() * 0.5) as f32;
                v.push(s);
                v.push(s);
            }
            v
        };
        for chunk_len in [144usize, 317, 499] {
            let p = gen(chunk_len);
            assert!(bridge.push_pcm("mobile:unit1", &p, chunk_len, 0.35));
        }
        let (op2, bin) = read_ws_frame(&mut rdr).unwrap().expect("pcm binary frame 1");
        assert_eq!(op2, 0x2);
        assert_eq!(&bin[0..4], &AUDIO_PKT_MAGIC);
        assert_eq!(bin.len(), 12 + MOBILE_CHUNK_FRAMES * 4);
        let (op2b, bin2b) = read_ws_frame(&mut rdr).unwrap().expect("pcm binary frame 2");
        assert_eq!(op2b, 0x2);
        assert_eq!(bin2b.len(), 12 + MOBILE_CHUNK_FRAMES * 4);

        // Also assert that sending a 'ctrl' volume/mute update from phone updates volPct & snapshot_rev
        // cleanly WITHOUT triggering on_change() (which would restart audio streams for 2-3 seconds!)
        let cb_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cb_hits_c = Arc::clone(&cb_hits);
        let br_ctrl = MobileBridge::new(Some(Arc::new(move || {
            cb_hits_c.fetch_add(1, Ordering::Relaxed);
        })));
        let cp = br_ctrl.start(48266).expect("bind ctrl check");
        let mut ws_c = TcpStream::connect(("127.0.0.1", cp)).unwrap();
        ws_c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req_c = format!("GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{cp}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n");
        ws_c.write_all(req_c.as_bytes()).unwrap();
        let mut rdr_c = BufReader::new(ws_c.try_clone().unwrap());
        loop { let mut l = String::new(); rdr_c.read_line(&mut l).unwrap(); if l == "\r\n" || l.is_empty() { break; } }
        let send_txt = |s: &mut TcpStream, txt: &[u8]| {
            let mut fr = vec![0x81, 0x80 | 126];
            fr.extend_from_slice(&(txt.len() as u16).to_be_bytes());
            fr.extend_from_slice(&[0u8; 4]);
            fr.extend_from_slice(txt);
            s.write_all(&fr).unwrap();
        };
        send_txt(&mut ws_c, br#"{"type":"hello","token":"v1","name":"Lg","sr":48000,"volPct":50,"muted":false}"#);
        let _ = read_ws_frame(&mut rdr_c).unwrap();
        assert_eq!(cb_hits.load(Ordering::Relaxed), 1);
        send_txt(&mut ws_c, br#"{"type":"ctrl","volPct":72,"muted":false,"name":"Lg"}"#);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(br_ctrl.connected_clients()[0].volume_pct, 72);
        assert_eq!(cb_hits.load(Ordering::Relaxed), 1, "ctrl volume change must NEVER restart audio router");
        br_ctrl.stop();

        // Verify reconstructed 1000 Hz stereo sine waveform continuity (zero quantization glitches or jumps)
        let mut max_step_err = 0.0_f32;
        let mut prev_s = 0.0_f32;
        for i in 0..MOBILE_CHUNK_FRAMES {
            let l = i16::from_le_bytes([bin[12 + i * 4], bin[13 + i * 4]]) as f32 / 32768.0 * 0.85; // 85% vol -> raw ~0.425
            let r = i16::from_le_bytes([bin[14 + i * 4], bin[15 + i * 4]]) as f32 / 32768.0 * 0.85;
            assert!((l - r).abs() < 0.002);
            if i > 0 {
                max_step_err = max_step_err.max((l - prev_s).abs());
            }
            prev_s = l;
        }
        assert!(max_step_err < 0.12, "Expected smooth 1kHz sine derivative without robotic jumps, got {max_step_err}");

        let tail = gen(240);
        assert!(bridge.push_pcm("mobile:unit1", &tail, 240, 0.35));
        bridge.flush_client("mobile:unit1");
        let (op3, bin3) = read_ws_frame(&mut rdr).unwrap().expect("flushed remainder binary frame");
        assert_eq!(op3, 0x2);
        assert_eq!(&bin3[0..4], &AUDIO_PKT_MAGIC);
        assert_eq!(bin3.len(), 12 + 240 * 4);

        bridge.stop();
    }

    #[test]
    fn test_usb_phone_status_distinguishes_unauthorized_vs_authorized_and_mtp() {
        let mut st = UsbPhoneStatus::default();
        assert!(!st.has_authorized_adb());
        assert!(!st.is_any_usb_connected());

        st.adb_device_models = parse_adb_devices_output(
            "List of devices attached\nLMG900VM78a8cfa1       authorizing model:LM_G900 transport_id:1\n",
        );
        assert!(!st.has_authorized_adb());
        assert!(st.is_any_usb_connected());
        assert!(st.adb_device_models[0].contains("Allow USB debugging"));

        st.adb_device_models = parse_adb_devices_output(
            "List of devices attached\nLMG900VM78a8cfa1       unauthorized transport_id:1\n",
        );
        assert!(!st.has_authorized_adb());
        assert!(st.is_any_usb_connected());
        assert!(st.adb_device_models[0].contains("Allow USB debugging"));

        st.adb_device_models = parse_adb_devices_output(
            "List of devices attached\nLMG900VM78a8cfa1       device product:timelm model:LM_G900 device:timelm transport_id:1\n",
        );
        assert!(st.has_authorized_adb());
        assert_eq!(st.adb_device_models, vec!["LM G900".to_string()]);

        let mut mtp = UsbPhoneStatus::default();
        mtp.usb_mtp_names.push("LM-G900".to_string());
        assert!(mtp.is_any_usb_connected());
        assert!(!mtp.has_authorized_adb());
    }

    #[test]
    fn test_mobile_tx_queue_prioritizes_ctrl_and_drops_stale_pcm_backlog() {
        let q = MobileTxQueue::new();
        for seq in 0..12u8 {
            assert!(q.try_send(MobileOutbound::Pcm(vec![seq; 8])).is_ok());
        }
        assert!(q.try_send(MobileOutbound::Text("{\"type\":\"ping\",\"t\":99}".to_string())).is_ok());
        match q.recv_timeout(Duration::from_millis(50)) {
            Some(MobileOutbound::Text(t)) => assert!(t.contains("\"type\":\"ping\"")),
            other => panic!("expected priority ctrl ping first, got {:?}", other.is_some()),
        }
        let mut drained = Vec::new();
        while let Some(MobileOutbound::Pcm(v)) = q.recv_timeout(Duration::from_millis(5)) {
            drained.push(v[0]);
        }
        assert_eq!(drained, vec![8, 9, 10, 11], "must keep only newest MAX_QUEUED_PCM_PKTS=4");
    }

    #[test]
    fn test_mobile_client_outlier_filter_ignores_transient_wifi_zero_and_rtt_spikes() {
        let bridge = MobileBridge::new(None);
        let port = bridge.start(48268).expect("bind outlier test port");
        let mut ws = TcpStream::connect(("127.0.0.1", port)).unwrap();
        ws.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).unwrap();
        let mut rdr = BufReader::new(ws.try_clone().unwrap());
        loop {
            let mut l = String::new();
            rdr.read_line(&mut l).unwrap();
            if l == "\r\n" || l.is_empty() {
                break;
            }
        }
        let send_txt = |s: &mut TcpStream, txt: &[u8]| {
            let mut fr = vec![0x81, 0x80 | 126];
            fr.extend_from_slice(&(txt.len() as u16).to_be_bytes());
            fr.extend_from_slice(&[0u8; 4]);
            fr.extend_from_slice(txt);
            s.write_all(&fr).unwrap();
        };
        send_txt(
            &mut ws,
            br#"{"type":"hello","token":"lg_wifi","name":"LG Wifi","ua":"Chrome Android","sr":48000,"outputLatMs":184,"baseLatMs":20,"targetLeadMs":75,"volPct":70,"muted":false}"#,
        );
        let _ = read_ws_frame(&mut rdr).unwrap();

        // Settle initial pongs around 75 ms queue
        let srv_now = now_epoch_ms().saturating_sub(8);
        for _ in 0..4 {
            let msg = format!(
                "{{\"type\":\"pong\",\"t\":{srv_now},\"queuedMs\":75.0,\"outputLatMs\":184.0,\"baseLatMs\":20.0,\"targetLeadMs\":75}}"
            );
            send_txt(&mut ws, msg.as_bytes());
        }
        std::thread::sleep(Duration::from_millis(60));
        let before = bridge.connected_clients()[0].clone();
        assert!((before.phone_buf_ms - 75.0).abs() <= 2.0, "Expected settled buf ~75ms, got {}", before.phone_buf_ms);

        // Simulate 1 transient Wi-Fi underrun (queuedMs=0.0) + high RTT spike (t 180ms ago)
        let spike_srv = now_epoch_ms().saturating_sub(180);
        let spike_msg = format!(
            "{{\"type\":\"pong\",\"t\":{spike_srv},\"queuedMs\":0.0,\"outputLatMs\":184.0,\"baseLatMs\":20.0,\"targetLeadMs\":75}}"
        );
        send_txt(&mut ws, spike_msg.as_bytes());
        std::thread::sleep(Duration::from_millis(60));
        let after = bridge.connected_clients()[0].clone();
        assert!(
            after.phone_buf_ms >= 68.0,
            "Transient 0ms Wi-Fi stall must NEVER collapse steady_buf_ms to 0ms (got {})",
            after.phone_buf_ms
        );
        assert!(
            after.rtt_ms <= 30.0,
            "Single-packet 180ms RTT spike must be outlier-capped cleanly (got {})",
            after.rtt_ms
        );
        assert!(bridge.force_ping("mobile:lg_wifi"));
        let (op, frame) = read_ws_frame(&mut rdr).unwrap().expect("force_ping emits immediate ping");
        assert_eq!(op, 0x1);
        assert!(String::from_utf8_lossy(&frame).contains("\"type\":\"ping\""));

        // Verify idle keepalive ping also fires automatically (~1.5s) when PC audio isn't pushing PCM
        rdr.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (op_idle, frame_idle) = read_ws_frame(&mut rdr)
            .unwrap()
            .expect("idle WS connection must receive keepalive ping automatically during screen-off/paused idle");
        assert_eq!(op_idle, 0x1);
        assert!(String::from_utf8_lossy(&frame_idle).contains("\"type\":\"ping\""));

        bridge.stop();
    }
}
