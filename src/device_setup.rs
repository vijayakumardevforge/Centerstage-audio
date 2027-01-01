use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::mem::size_of;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, FontFamily, FontId, Frame, Id, Label, Layout, Margin, Pos2,
    Rect, RichText, Rounding, ScrollArea, Sense, Shadow, Shape, Stroke, Ui, Vec2,
};
use windows::core::PCWSTR;
use windows::Win32::Devices::Bluetooth::{
    BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
    BluetoothFindNextDevice, BluetoothFindNextRadio, BluetoothFindRadioClose,
    BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BLUETOOTH_FIND_RADIO_PARAMS,
};
use windows::Win32::Foundation::{CloseHandle, BOOL, ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

use crate::app_ui::{
    dark_tooltip, paint_ambient_silk_waves, ACCENT_AMBER, ACCENT_CYAN, BG_APP, BG_CARD,
    BG_CARD_LOW, BG_CONTROL, BG_HOVER, BG_SUBCARD, BG_WELL, BORDER_LINE, ON_PRIMARY, STATUS_RED,
    STATUS_SUCCESS, TEXT_DIM, TEXT_MUTED, TEXT_PRIMARY,
};
use crate::audio_router::estimate_picks_alignment;
use crate::core_audio::{
    classify_bt_from_metadata, create_enumerator, enable_bluetooth_a2dp_profile,
    list_all_devices, list_all_render_endpoints_any_state, normalize_guid_str,
    open_windows_sound_settings, state_bits_label, to_wide, ComGuard,
};
use crate::models::{AppSettings, AudioDeviceInfo, ConfiguredSpeakerPick, SpeakerRole};

const CARD_BG_LAYERED: Color32 = BG_CARD;
const CARD_BORDER_CRISP: Color32 = BORDER_LINE;
const ROW_BG_IDLE: Color32 = BG_CARD_LOW;
const ROW_BG_HOVER: Color32 = BG_HOVER;
const ROW_BG_SELECTED: Color32 = Color32::from_rgb(44, 34, 24);
const TEAL_SUBTLE: Color32 = STATUS_SUCCESS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScanStatus {
    ReadyToScan,
    Scanning,
    Detected,
    PermissionNeeded,
    NotSupported,
    NoDevicesFound,
}

impl ScanStatus {
    pub fn label(self) -> &'static str {
        match self {
            ScanStatus::ReadyToScan => "Ready to Scan",
            ScanStatus::Scanning => "Scanning",
            ScanStatus::Detected => "Detected",
            ScanStatus::PermissionNeeded => "Permission Needed",
            ScanStatus::NotSupported => "Not Supported",
            ScanStatus::NoDevicesFound => "No Devices Found",
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            ScanStatus::ReadyToScan => TEXT_MUTED,
            ScanStatus::Scanning => ACCENT_AMBER,
            ScanStatus::Detected => ACCENT_CYAN,
            ScanStatus::PermissionNeeded => ACCENT_AMBER,
            ScanStatus::NotSupported => STATUS_RED,
            ScanStatus::NoDevicesFound => TEXT_MUTED,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LaptopDetails {
    pub manufacturer: String,
    pub os_name: String,
    pub os_version: String,
    pub architecture: String,
    pub status: Option<ScanStatus>,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct BuiltinLaptopSpeaker {
    pub device_id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct WiredOutputDevice {
    pub id: String,
    pub name: String,
    pub kind_label: String,
    pub short_chip: String,
    pub channels: i32,
    pub sample_rate: i32,
    pub is_default: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BluetoothDeviceEntry {
    pub name: String,
    pub endpoint_id: Option<String>,
    pub connected: bool,
    #[allow(dead_code)]
    pub paired: bool,
    pub source: String,
    pub mac_address: String,
    pub container_id: String,
    pub diag_endpoint_name: String,
    pub diag_profile: String,
    pub diag_sample_rate: i32,
    pub diag_channels: i32,
    pub diag_state: String,
}

struct BtScanOutcome {
    status: ScanStatus,
    message: String,
    devices: Vec<BluetoothDeviceEntry>,
    radio_count: usize,
    all_render: Vec<AudioDeviceInfo>,
    active_devices: Vec<AudioDeviceInfo>,
}

struct BtEnableOutcome {
    device_name: String,
    message: String,
    ok: bool,
    scan: BtScanOutcome,
}

struct BgDeviceRefresh {
    active_devices: Vec<AudioDeviceInfo>,
    full_devices: Vec<AudioDeviceInfo>,
    bt_scan: Option<BtScanOutcome>,
    feedback: Option<(String, bool)>,
    usb_phone: Option<crate::mobile_bridge::UsbPhoneStatus>,
}

pub enum SetupAction {
    None,
    PlayDeviceTone(String, SpeakerRole),
    StopTone,
    SaveAndContinue,
    SaveAndGoToTestSync,
    CancelReconfigure,
    OpenMobileConnect,
    #[allow(dead_code)]
    OpenAdvancedSettings,
}

pub fn suggest_default_role(
    is_bluetooth: bool,
    device_name: &str,
    used_roles: &[SpeakerRole],
) -> SpeakerRole {
    let low = device_name.to_ascii_lowercase();
    let sub_hint = low.contains("woofer") || low.contains("sub") || low.contains("lfe");
    if sub_hint && !used_roles.contains(&SpeakerRole::Subwoofer) {
        return SpeakerRole::Subwoofer;
    }
    let prefs: &[SpeakerRole] = if is_bluetooth {
        &[
            SpeakerRole::RearLeft,
            SpeakerRole::RearRight,
            SpeakerRole::FrontLR,
            SpeakerRole::Center,
            SpeakerRole::FrontLeft,
            SpeakerRole::FrontRight,
        ]
    } else {
        &[
            SpeakerRole::FrontLR,
            SpeakerRole::Center,
            SpeakerRole::FrontLeft,
            SpeakerRole::FrontRight,
            SpeakerRole::RearLeft,
            SpeakerRole::RearRight,
        ]
    };
    prefs
        .iter()
        .copied()
        .find(|r| !used_roles.contains(r))
        .unwrap_or(SpeakerRole::MirrorAll)
}

#[allow(dead_code)]
pub fn detect_role_conflicts<'a>(
    picks: impl Iterator<Item = &'a ConfiguredSpeakerPick>,
) -> Vec<(SpeakerRole, usize)> {
    let mut counts: Vec<(SpeakerRole, usize)> = Vec::new();
    for p in picks {
        if p.role == SpeakerRole::MirrorAll || p.device_id.is_empty() {
            continue;
        }
        if let Some((_, c)) = counts.iter_mut().find(|(r, _)| *r == p.role) {
            *c += 1;
        } else {
            counts.push((p.role, 1));
        }
    }
    counts.into_iter().filter(|(_, c)| *c >= 2).collect()
}

pub struct DeviceSetupState {
    pub visible: bool,
    pub allow_cancel: bool,
    pub reduced_motion: bool,
    pub show_review_card: bool,

    // Card 1: System Platform
    pub laptop: LaptopDetails,
    pub laptop_status: ScanStatus,

    // Card 2: Built-in & Wired Audio Outputs
    pub wired_status: ScanStatus,
    pub wired_message: String,
    pub wired_devices: Vec<WiredOutputDevice>,
    pub disconnected_saved_wired_names: Vec<String>,
    pub builtin_laptop: Option<BuiltinLaptopSpeaker>,
    pub laptop_speaker_enabled: bool,
    pub laptop_speaker_role: SpeakerRole,
    pub laptop_speaker_muted: bool,
    pub laptop_speaker_gain_db: f64,

    // Card 3: Bluetooth Devices
    pub bt_status: ScanStatus,
    pub bt_message: String,
    pub bt_devices: Vec<BluetoothDeviceEntry>,
    pub disconnected_saved_bt_names: Vec<String>,
    pub bt_radio_count: usize,
    pub bt_enabling_name: String,
    pub bt_action_feedback: Option<(String, bool)>,
    pub expanded_bt_diag: Vec<String>,
    bt_scan_rx: Option<Receiver<BtScanOutcome>>,
    bt_enable_rx: Option<Receiver<BtEnableOutcome>>,
    bg_refresh_rx: Option<Receiver<BgDeviceRefresh>>,
    pending_dev_event: bool,
    last_dev_event_at: Option<Instant>,
    cached_settings_snap: AppSettings,

    // Unified Multi-Select Picks + Per-Device Saved Volume + Solo Test
    pub selected_picks: Vec<ConfiguredSpeakerPick>,
    pub device_gains_db: BTreeMap<String, f64>,
    pub cached_audio_devices: Vec<AudioDeviceInfo>,
    pub usb_phone_hint: Option<crate::mobile_bridge::UsbPhoneStatus>,
    pub testing_device_id: String,
    pub testing_until: Option<Instant>,
    seeded_initial: bool,

    // Animation timestamps
    opened_at: Instant,
    laptop_scan_until: Option<Instant>,
    wired_scan_until: Option<Instant>,
    laptop_glow_until: Option<Instant>,
    wired_glow_until: Option<Instant>,
    bt_glow_until: Option<Instant>,
}

impl DeviceSetupState {
    pub fn new(settings: &AppSettings, initial_devices: &[AudioDeviceInfo]) -> Self {
        let reduced_motion = detect_reduced_motion();
        let mut st = Self {
            visible: false,
            allow_cancel: settings.device_configured,
            reduced_motion,
            show_review_card: false,
            laptop: LaptopDetails::default(),
            laptop_status: ScanStatus::ReadyToScan,
            wired_status: ScanStatus::ReadyToScan,
            wired_message: String::new(),
            wired_devices: Vec::new(),
            disconnected_saved_wired_names: Vec::new(),
            builtin_laptop: detect_builtin_laptop_speaker(initial_devices),
            laptop_speaker_enabled: settings.enable_laptop_speaker,
            laptop_speaker_role: settings.laptop_speaker_role,
            laptop_speaker_muted: settings.mute_laptop,
            laptop_speaker_gain_db: settings.center_gain_db,
            bt_status: ScanStatus::ReadyToScan,
            bt_message: "Click \"Scan Bluetooth Device\" to check paired and nearby Bluetooth speakers.".to_string(),
            bt_devices: Vec::new(),
            disconnected_saved_bt_names: Vec::new(),
            bt_radio_count: 1,
            bt_enabling_name: String::new(),
            bt_action_feedback: None,
            expanded_bt_diag: Vec::new(),
            bt_scan_rx: None,
            bt_enable_rx: None,
            bg_refresh_rx: None,
            pending_dev_event: false,
            last_dev_event_at: None,
            cached_settings_snap: settings.clone(),
            selected_picks: Vec::new(),
            device_gains_db: settings.device_gains_db.clone(),
            cached_audio_devices: initial_devices.to_vec(),
            usb_phone_hint: None,
            testing_device_id: String::new(),
            testing_until: None,
            seeded_initial: false,
            opened_at: Instant::now(),
            laptop_scan_until: None,
            wired_scan_until: None,
            laptop_glow_until: None,
            wired_glow_until: None,
            bt_glow_until: None,
        };
        st.seed_picks_from_settings(settings, initial_devices);
        st.rescan_all(initial_devices, settings);
        st.laptop_scan_until = None;
        st.wired_scan_until = None;
        st
    }

    pub fn open_reconfigure(&mut self, settings: &AppSettings, devices: &[AudioDeviceInfo]) {
        self.reduced_motion = detect_reduced_motion();
        self.visible = true;
        self.allow_cancel = settings.device_configured;
        self.show_review_card = false;
        self.bt_action_feedback = None;
        self.opened_at = Instant::now();
        self.testing_device_id.clear();
        self.testing_until = None;
        self.cached_settings_snap = settings.clone();
        self.seed_picks_from_settings(settings, devices);
        // Instant UI open from cached device snapshot; heavy WASAPI + Bluetooth radio scan runs off UI thread
        self.rescan_all(devices, settings);
        self.start_background_refresh(true, None);
    }

    fn seed_picks_from_settings(&mut self, settings: &AppSettings, devices: &[AudioDeviceInfo]) {
        self.selected_picks.clear();
        self.cached_settings_snap = settings.clone();
        self.device_gains_db = settings.device_gains_db.clone();
        self.laptop_speaker_enabled = settings.enable_laptop_speaker;
        self.laptop_speaker_role = if settings.laptop_role_unlocked {
            settings.laptop_speaker_role
        } else {
            SpeakerRole::Center
        };
        self.laptop_speaker_muted = settings.mute_laptop;
        self.builtin_laptop = detect_builtin_laptop_speaker(devices);
        self.laptop_speaker_gain_db = self
            .builtin_laptop
            .as_ref()
            .and_then(|l| self.lookup_device_gain_db(&l.device_id))
            .unwrap_or(settings.center_gain_db);
        if !settings.configured_speakers.is_empty() {
            for pick in &settings.configured_speakers {
                let mut cloned = pick.clone();
                if cloned.device_id.is_empty() && !cloned.device_name.is_empty() {
                    if let Some(d) = devices.iter().find(|d| {
                        d.flow == "render" && names_match(&d.name, &cloned.device_name)
                    }) {
                        cloned.device_id = d.id.clone();
                    }
                }
                if !cloned.device_id.is_empty() || !cloned.device_name.is_empty() {
                    self.selected_picks.push(cloned);
                }
            }
            self.seeded_initial = true;
            return;
        }

        let mut push_if_missing = |id: &str, name_hint: &str, is_bt: bool, role: SpeakerRole| {
            if id.is_empty() && name_hint.is_empty() {
                return;
            }
            if self.selected_picks.iter().any(|p| {
                (!id.is_empty() && p.device_id.eq_ignore_ascii_case(id))
                    || (!name_hint.is_empty() && names_match(&p.device_name, name_hint))
            }) {
                return;
            }
            let dev = devices
                .iter()
                .find(|d| d.flow == "render" && !id.is_empty() && d.id.eq_ignore_ascii_case(id))
                .or_else(|| {
                    devices
                        .iter()
                        .find(|d| d.flow == "render" && !name_hint.is_empty() && names_match(&d.name, name_hint))
                });
            let real_name = dev
                .map(|d| d.name.clone())
                .unwrap_or_else(|| name_hint.to_string());
            let real_bt = dev.map(|d| d.is_bluetooth).unwrap_or(is_bt);
            if !real_name.is_empty() || !id.is_empty() {
                self.selected_picks.push(ConfiguredSpeakerPick {
                    device_id: dev.map(|d| d.id.clone()).unwrap_or_else(|| id.to_string()),
                    device_name: real_name,
                    is_bluetooth: real_bt,
                    bt_mac: dev.map(|d| d.bt_mac.clone()).unwrap_or_default(),
                    role,
                    output_bus: Default::default(),
                });
            }
        };

        let wired_id = if !settings.selected_wired_output_id.is_empty() {
            &settings.selected_wired_output_id
        } else {
            &settings.external_device_id
        };
        push_if_missing(
            wired_id,
            &settings.selected_wired_output_name,
            false,
            SpeakerRole::FrontLR,
        );
        if !settings.center_device_id.is_empty() {
            let is_builtin = devices.iter().any(|d| {
                d.id.eq_ignore_ascii_case(&settings.center_device_id) && d.is_laptop_hint
            });
            if !is_builtin {
                push_if_missing(&settings.center_device_id, "", false, SpeakerRole::Center);
            }
        }
        push_if_missing(
            &settings.rear_device_id,
            &settings.selected_bluetooth_device,
            true,
            SpeakerRole::RearLeft,
        );
        push_if_missing(&settings.rear_right_device_id, "", true, SpeakerRole::RearRight);
        push_if_missing(&settings.woofer_device_id, "", true, SpeakerRole::Subwoofer);

        self.seeded_initial = !self.selected_picks.is_empty() || settings.device_configured;
    }

    pub fn rescan_all(&mut self, devices: &[AudioDeviceInfo], settings: &AppSettings) {
        self.cached_settings_snap = settings.clone();
        self.scan_laptop();
        self.refresh_wired_and_bt_audio_with_saved(devices, settings);
    }

    pub fn trigger_full_rescan(&mut self, _devices: &[AudioDeviceInfo], settings: &AppSettings) {
        let now = Instant::now();
        self.cached_settings_snap = settings.clone();
        self.show_review_card = false;
        self.bt_action_feedback = None;
        if !self.reduced_motion {
            self.laptop_scan_until = Some(now + Duration::from_millis(420));
            self.wired_scan_until = Some(now + Duration::from_millis(520));
        }
        self.scan_laptop();
        self.start_background_refresh(true, None);
    }

    pub fn trigger_wired_verify(&mut self, _devices: &[AudioDeviceInfo], settings: &AppSettings) {
        let now = Instant::now();
        self.cached_settings_snap = settings.clone();
        if !self.reduced_motion {
            self.wired_scan_until = Some(now + Duration::from_millis(480));
        }
        self.start_background_refresh(false, None);
    }

    pub fn recheck_bt_endpoints(&mut self, settings: &AppSettings) {
        self.cached_settings_snap = settings.clone();
        self.start_background_refresh(true, Some("Rechecking WASAPI Bluetooth audio endpoints...".to_string()));
    }

    pub fn on_os_device_change(&mut self, settings: &AppSettings) {
        self.cached_settings_snap = settings.clone();
        self.pending_dev_event = true;
        self.last_dev_event_at = Some(Instant::now());
    }

    pub fn start_background_refresh(&mut self, scan_bt_radio: bool, pending_msg: Option<String>) {
        if self.bg_refresh_rx.is_some() {
            return;
        }
        if let Some(msg) = pending_msg {
            self.bt_action_feedback = Some((msg, false));
        }
        let (tx, rx) = mpsc::channel();
        self.bg_refresh_rx = Some(rx);
        thread::spawn(move || {
            let _com = ComGuard::enter();
            let (active_devices, _) = list_all_devices();
            let full_devices = merge_with_all_render_endpoints(&active_devices);
            let bt_scan = if scan_bt_radio {
                let mut sc = scan_windows_bt_radios_with_endpoints(&full_devices, false);
                sc.active_devices = active_devices.clone();
                Some(sc)
            } else {
                None
            };
            let feedback = bt_scan.as_ref().map(|sc| {
                let ready = sc.devices.iter().filter(|b| b.endpoint_id.is_some()).count();
                if ready > 0 {
                    (
                        format!("Found {ready} Bluetooth audio output(s) ready."),
                        false,
                    )
                } else {
                    (
                        "Checked WASAPI endpoints — no active Bluetooth A2DP/HFP stream found yet.".to_string(),
                        true,
                    )
                }
            });
            let usb_phone = Some(crate::mobile_bridge::detect_usb_phone_status(48250, ""));
            let _ = tx.send(BgDeviceRefresh {
                active_devices,
                full_devices,
                bt_scan,
                feedback,
                usb_phone,
            });
        });
    }

    pub fn start_enable_bt_audio(&mut self, dev: &BluetoothDeviceEntry) {
        if self.bt_enable_rx.is_some() {
            return;
        }
        self.bt_enabling_name = dev.name.clone();
        self.bt_action_feedback = Some((
            format!("Requesting Bluetooth audio stream activation for \"{}\"...", dev.name),
            false,
        ));
        let mac = dev.mac_address.clone();
        let dev_name = dev.name.clone();
        let (tx, rx) = mpsc::channel();
        self.bt_enable_rx = Some(rx);
        thread::spawn(move || {
            let outcome = if mac.is_empty() {
                Err("Bluetooth MAC address unavailable — click Open Sound Settings to connect audio profile.".to_string())
            } else {
                enable_bluetooth_a2dp_profile(&mac)
            };
            if outcome.is_ok() {
                thread::sleep(Duration::from_millis(650));
            }
            let scan = scan_windows_bt_radios(false);
            let matched = scan.devices.iter().find(|b| {
                (!mac.is_empty() && b.mac_address.eq_ignore_ascii_case(&mac))
                    || names_match(&b.name, &dev_name)
            });
            let (ok, message) = if matched.and_then(|b| b.endpoint_id.as_ref()).is_some() {
                (
                    true,
                    format!("\"{dev_name}\" audio stream is now Active and Audio Ready."),
                )
            } else {
                match outcome {
                    Ok(msg) => (
                        false,
                        format!("{msg}, but Windows has not exposed an active audio endpoint yet. Click Open Sound Settings to verify Output / A2DP profile."),
                    ),
                    Err(e) => (
                        false,
                        format!("{e}. Click Open Sound Settings to connect \"{dev_name}\" for audio."),
                    ),
                }
            };
            let _ = tx.send(BtEnableOutcome {
                device_name: dev_name,
                message,
                ok,
                scan,
            });
        });
    }

    pub fn is_animating(&self) -> bool {
        if self.reduced_motion {
            return self.bt_scan_rx.is_some()
                || self.bt_enable_rx.is_some()
                || self.bg_refresh_rx.is_some()
                || !self.testing_device_id.is_empty();
        }
        let now = Instant::now();
        self.opened_at.elapsed() < Duration::from_millis(520)
            || !self.testing_device_id.is_empty()
            || self.bt_scan_rx.is_some()
            || self.bt_enable_rx.is_some()
            || self.bg_refresh_rx.is_some()
            || self.laptop_scan_until.map_or(false, |d| now < d)
            || self.wired_scan_until.map_or(false, |d| now < d)
            || self.laptop_glow_until.map_or(false, |d| now < d)
            || self.wired_glow_until.map_or(false, |d| now < d)
            || self.bt_glow_until.map_or(false, |d| now < d)
    }

    pub fn scan_laptop(&mut self) {
        self.laptop_status = ScanStatus::Scanning;
        let details = detect_laptop_details();
        self.laptop_status = details.status.unwrap_or(ScanStatus::NoDevicesFound);
        self.laptop = details;
    }

    fn find_wired_pick_idx(&self, dev_id: &str) -> Option<usize> {
        self.selected_picks
            .iter()
            .position(|p| !p.is_bluetooth && p.device_id.eq_ignore_ascii_case(dev_id))
    }

    fn find_bt_pick_idx(&self, bt: &BluetoothDeviceEntry) -> Option<usize> {
        self.selected_picks.iter().position(|p| {
            p.is_bluetooth
                && (!(!p.bt_mac.is_empty()
                    && !bt.mac_address.is_empty()
                    && !p.bt_mac.eq_ignore_ascii_case(&bt.mac_address)))
                && ((!p.bt_mac.is_empty()
                    && !bt.mac_address.is_empty()
                    && p.bt_mac.eq_ignore_ascii_case(&bt.mac_address))
                    || bt
                        .endpoint_id
                        .as_ref()
                        .map_or(false, |ep| !ep.is_empty() && p.device_id.eq_ignore_ascii_case(ep))
                    || names_match(&p.device_name, &bt.name))
        })
    }

    fn used_active_roles(&self) -> Vec<SpeakerRole> {
        let mut roles: Vec<SpeakerRole> = self
            .selected_picks
            .iter()
            .filter(|p| !p.device_id.is_empty())
            .map(|p| p.role)
            .collect();
        if self.laptop_speaker_enabled && self.builtin_laptop.is_some() {
            roles.push(self.laptop_speaker_role);
        }
        roles
    }

    pub fn wired_selected_count(&self) -> usize {
        self.selected_picks.iter().filter(|p| !p.is_bluetooth).count()
    }

    pub fn bt_selected_count(&self) -> usize {
        self.selected_picks.iter().filter(|p| p.is_bluetooth).count()
    }

    pub fn ready_speaker_count(&self, blocked_bt_ids: &[String]) -> usize {
        self.build_configured_picks()
            .into_iter()
            .filter(|p| {
                !p.device_id.is_empty()
                    && !blocked_bt_ids
                        .iter()
                        .any(|b| b.eq_ignore_ascii_case(&p.device_id))
            })
            .count()
            + usize::from(self.laptop_speaker_enabled && self.builtin_laptop.is_some())
    }

    pub fn toggle_wired_device(&mut self, dev: &WiredOutputDevice) -> Option<SetupAction> {
        self.seeded_initial = true;
        if let Some(idx) = self.find_wired_pick_idx(&dev.id) {
            let removed = self.selected_picks.remove(idx);
            if !self.testing_device_id.is_empty()
                && self.testing_device_id.eq_ignore_ascii_case(&removed.device_id)
            {
                self.testing_device_id.clear();
                self.testing_until = None;
                return Some(SetupAction::StopTone);
            }
        } else {
            let used = self.used_active_roles();
            let role = suggest_default_role(false, &dev.name, &used);
            self.selected_picks.push(ConfiguredSpeakerPick {
                device_id: dev.id.clone(),
                device_name: dev.name.clone(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role,
                output_bus: Default::default(),
            });
        }
        None
    }

    pub fn toggle_mobile_device(&mut self, dev: &AudioDeviceInfo) -> Option<SetupAction> {
        self.seeded_initial = true;
        if let Some(idx) = self
            .selected_picks
            .iter()
            .position(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
        {
            let removed = self.selected_picks.remove(idx);
            if !self.testing_device_id.is_empty()
                && self.testing_device_id.eq_ignore_ascii_case(&removed.device_id)
            {
                self.testing_device_id.clear();
                self.testing_until = None;
                return Some(SetupAction::StopTone);
            }
        } else {
            let used = self.used_active_roles();
            let role = suggest_default_role(true, &dev.name, &used);
            self.selected_picks.push(ConfiguredSpeakerPick {
                device_id: dev.id.clone(),
                device_name: dev.name.clone(),
                is_bluetooth: false,
                bt_mac: dev.bt_mac.clone(),
                role,
                output_bus: Default::default(),
            });
        }
        None
    }

    pub fn lookup_device_gain_db(&self, dev_id: &str) -> Option<f64> {
        if dev_id.is_empty() {
            return None;
        }
        self.device_gains_db
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(dev_id))
            .map(|(_, &v)| v.clamp(-24.0, 15.0))
    }

    pub fn set_device_gain_db(&mut self, dev_id: &str, gain_db: f64) {
        if dev_id.trim().is_empty() {
            return;
        }
        let clamped = gain_db.clamp(-24.0, 15.0);
        if let Some(existing_key) = self
            .device_gains_db
            .keys()
            .find(|k| k.eq_ignore_ascii_case(dev_id))
            .cloned()
        {
            self.device_gains_db.insert(existing_key, clamped);
        } else {
            self.device_gains_db.insert(dev_id.to_ascii_lowercase(), clamped);
        }
    }

    pub fn default_gain_for_role(&self, settings: &AppSettings, dev_id: &str, role: SpeakerRole) -> f64 {
        if let Some(saved) = self.lookup_device_gain_db(dev_id) {
            return saved;
        }
        match role {
            SpeakerRole::FrontLR
            | SpeakerRole::FrontLeft
            | SpeakerRole::MonoAll
            | SpeakerRole::MirrorAll => settings.external_gain_db,
            SpeakerRole::FrontRight => settings.front_right_gain_db,
            SpeakerRole::Center => settings.center_gain_db,
            SpeakerRole::SideLeft | SpeakerRole::RearLeft => settings.rear_gain_db,
            SpeakerRole::SideRight | SpeakerRole::RearRight => settings.rear_right_gain_db,
            SpeakerRole::Subwoofer => settings.woofer_gain_db,
        }
    }

    pub fn toggle_bt_device(&mut self, entry: &BluetoothDeviceEntry) -> Option<SetupAction> {
        self.toggle_bt_device_with_limit(entry, true)
    }

    pub fn toggle_bt_device_with_limit(
        &mut self,
        entry: &BluetoothDeviceEntry,
        allow_multi_bt: bool,
    ) -> Option<SetupAction> {
        self.seeded_initial = true;
        if let Some(idx) = self.find_bt_pick_idx(entry) {
            let removed = self.selected_picks.remove(idx);
            if !self.testing_device_id.is_empty()
                && !removed.device_id.is_empty()
                && self.testing_device_id.eq_ignore_ascii_case(&removed.device_id)
            {
                self.testing_device_id.clear();
                self.testing_until = None;
                return Some(SetupAction::StopTone);
            }
        } else {
            let mut stop_action = None;
            if !allow_multi_bt {
                let mut stop_test = false;
                if !self.testing_device_id.is_empty()
                    && self
                        .selected_picks
                        .iter()
                        .any(|p| p.is_bluetooth && p.device_id.eq_ignore_ascii_case(&self.testing_device_id))
                {
                    stop_test = true;
                }
                self.selected_picks.retain(|p| !p.is_bluetooth);
                if stop_test {
                    self.testing_device_id.clear();
                    self.testing_until = None;
                    stop_action = Some(SetupAction::StopTone);
                }
            }
            let used = self.used_active_roles();
            let role = suggest_default_role(true, &entry.name, &used);
            self.selected_picks.push(ConfiguredSpeakerPick {
                device_id: entry.endpoint_id.clone().unwrap_or_default(),
                device_name: entry.name.clone(),
                is_bluetooth: true,
                bt_mac: entry.mac_address.clone(),
                role,
                output_bus: Default::default(),
            });
            return stop_action;
        }
        None
    }

    pub fn clear_wired_selections(&mut self) -> Option<SetupAction> {
        self.seeded_initial = true;
        let stop_test = !self.testing_device_id.is_empty()
            && self
                .selected_picks
                .iter()
                .any(|p| !p.is_bluetooth && p.device_id.eq_ignore_ascii_case(&self.testing_device_id));
        self.selected_picks.retain(|p| p.is_bluetooth || p.is_mobile_dev());
        if stop_test {
            self.testing_device_id.clear();
            self.testing_until = None;
            Some(SetupAction::StopTone)
        } else {
            None
        }
    }

    pub fn clear_bt_selections(&mut self) -> Option<SetupAction> {
        self.seeded_initial = true;
        let stop_test = !self.testing_device_id.is_empty()
            && self
                .selected_picks
                .iter()
                .any(|p| p.is_bluetooth && p.device_id.eq_ignore_ascii_case(&self.testing_device_id));
        self.selected_picks.retain(|p| !p.is_bluetooth);
        if stop_test {
            self.testing_device_id.clear();
            self.testing_until = None;
            Some(SetupAction::StopTone)
        } else {
            None
        }
    }

    pub fn build_configured_picks(&self) -> Vec<ConfiguredSpeakerPick> {
        self.selected_picks
            .iter()
            .filter_map(|p| {
                let mut copy = p.clone();
                if copy.is_mobile_dev() {
                    let m = self
                        .cached_audio_devices
                        .iter()
                        .find(|d| d.id.eq_ignore_ascii_case(&copy.device_id))?;
                    copy.device_name = m.name.clone();
                    return Some(copy);
                }
                if copy.is_bluetooth {
                    let bt = self.bt_devices.iter().find(|b| {
                        let mac_conflict = !copy.bt_mac.is_empty()
                            && !b.mac_address.is_empty()
                            && !copy.bt_mac.eq_ignore_ascii_case(&b.mac_address);
                        if mac_conflict {
                            return false;
                        }
                        (!copy.bt_mac.is_empty()
                            && !b.mac_address.is_empty()
                            && b.mac_address.eq_ignore_ascii_case(&copy.bt_mac))
                            || (!copy.device_id.is_empty()
                                && b.endpoint_id
                                    .as_ref()
                                    .map_or(false, |ep| ep.eq_ignore_ascii_case(&copy.device_id)))
                            || names_match(&b.name, &copy.device_name)
                    })?;
                    copy.device_id = bt.endpoint_id.clone().unwrap_or_default();
                    if copy.bt_mac.is_empty() && !bt.mac_address.is_empty() {
                        copy.bt_mac = bt.mac_address.clone();
                    }
                    if copy.device_id.is_empty() {
                        return None;
                    }
                } else {
                    let w = self
                        .wired_devices
                        .iter()
                        .find(|w| w.id.eq_ignore_ascii_case(&copy.device_id))?;
                    copy.device_name = w.name.clone();
                }
                Some(copy)
            })
            .collect()
    }

    pub fn build_review_picks(&self) -> Vec<ConfiguredSpeakerPick> {
        let mut list = self.build_configured_picks();
        if self.laptop_speaker_enabled {
            if let Some(ref lap) = self.builtin_laptop {
                if !list.iter().any(|p| p.device_id.eq_ignore_ascii_case(&lap.device_id)) {
                    list.push(ConfiguredSpeakerPick {
                        device_id: lap.device_id.clone(),
                        device_name: lap.name.clone(),
                        is_bluetooth: false,
                        bt_mac: String::new(),
                        role: self.laptop_speaker_role,
                        output_bus: Default::default(),
                    });
                }
            }
        }
        list
    }

    pub fn refresh_wired_and_bt_audio_with_saved(
        &mut self,
        devices: &[AudioDeviceInfo],
        settings: &AppSettings,
    ) {
        self.cached_audio_devices = devices.to_vec();
        self.builtin_laptop = detect_builtin_laptop_speaker(devices);
        self.cached_settings_snap = settings.clone();
        let _com = ComGuard::enter();
        if let Err(err) = create_enumerator() {
            let msg = format!(
                "Audio output access is currently blocked ({err}). Check Windows Sound privacy permissions."
            );
            self.wired_status = if err.code().0 as u32 == 0x80070005 {
                ScanStatus::PermissionNeeded
            } else {
                ScanStatus::NotSupported
            };
            self.wired_message = msg;
            self.wired_devices.clear();
            return;
        }

        let known_bt_names: Vec<String> = self
            .bt_devices
            .iter()
            .map(|b| b.name.to_ascii_lowercase())
            .collect();
        let known_bt_macs: Vec<String> = self
            .bt_devices
            .iter()
            .filter(|b| !b.mac_address.is_empty())
            .map(|b| b.mac_address.to_ascii_uppercase())
            .collect();

        self.wired_devices = filter_wired_outputs_with_macs(devices, &known_bt_names, &known_bt_macs);

        if self.wired_devices.is_empty() && self.builtin_laptop.is_none() {
            self.wired_status = ScanStatus::NoDevicesFound;
            self.wired_message =
                "No built-in speakers or wired audio outputs were detected."
                    .to_string();
        } else {
            self.wired_status = ScanStatus::Detected;
            self.wired_message = if self.wired_devices.is_empty() {
                "Built-in Laptop Speaker ready · No external wired jacks plugged in."
                    .to_string()
            } else {
                format!(
                    "Found {} external wired output{} ready on your PC.",
                    self.wired_devices.len(),
                    if self.wired_devices.len() == 1 { "" } else { "s" }
                )
            };
        }

        let mut bt_audio = filter_bluetooth_audio_outputs(devices);
        bt_audio.retain(|b| b.endpoint_id.is_some() || b.connected);
        if self.bt_scan_rx.is_none() {
            if self.bt_devices.is_empty() {
                self.bt_devices = bt_audio;
                if self.bt_devices.is_empty() {
                    self.bt_status = ScanStatus::ReadyToScan;
                    self.bt_message =
                        "No connected Bluetooth speakers detected right now. Connect one in Windows or click \"Scan Bluetooth Device\"."
                            .to_string();
                } else {
                    self.bt_status = ScanStatus::Detected;
                    self.bt_message = format!(
                        "Found {} connected Bluetooth device{}.",
                        self.bt_devices.len(),
                        if self.bt_devices.len() == 1 { "" } else { "s" }
                    );
                }
            } else {
                for entry in &mut self.bt_devices {
                    apply_wasapi_match(entry, devices);
                }
                self.bt_devices.retain(|b| b.endpoint_id.is_some() || b.connected);
                for audio_entry in bt_audio {
                    let already = self.bt_devices.iter().any(|b| {
                        bt_identity_match(
                            &b.name,
                            &b.mac_address,
                            &b.container_id,
                            &audio_entry.name,
                            &audio_entry.mac_address,
                            &audio_entry.container_id,
                        )
                    });
                    if !already {
                        self.bt_devices.push(audio_entry);
                    }
                }
            }
        }

        self.sync_picks_and_disconnected(settings);
    }

    fn sync_picks_and_disconnected(&mut self, settings: &AppSettings) {
        // Keep ONLY currently available connected devices on Configure Device (prune disconnected/offline entries)
        for pick in &mut self.selected_picks {
            if pick.is_bluetooth {
                if let Some(bt) = self.bt_devices.iter().find(|b| {
                    let mac_conflict = !pick.bt_mac.is_empty()
                        && !b.mac_address.is_empty()
                        && !pick.bt_mac.eq_ignore_ascii_case(&b.mac_address);
                    !mac_conflict
                        && ((!pick.bt_mac.is_empty()
                            && !b.mac_address.is_empty()
                            && b.mac_address.eq_ignore_ascii_case(&pick.bt_mac))
                            || (!pick.device_id.is_empty()
                                && b.endpoint_id
                                    .as_ref()
                                    .map_or(false, |ep| ep.eq_ignore_ascii_case(&pick.device_id)))
                            || names_match(&b.name, &pick.device_name))
                }) {
                    pick.device_id = bt.endpoint_id.clone().unwrap_or_default();
                    if pick.bt_mac.is_empty() && !bt.mac_address.is_empty() {
                        pick.bt_mac = bt.mac_address.clone();
                    }
                } else {
                    pick.device_id.clear();
                }
            } else if let Some(w) = self
                .wired_devices
                .iter()
                .find(|w| w.id.eq_ignore_ascii_case(&pick.device_id))
            {
                pick.device_name = w.name.clone();
            } else {
                pick.device_id.clear();
            }
        }
        self.selected_picks.retain(|p| {
            if p.is_bluetooth {
                self.bt_devices.iter().any(|b| {
                    let mac_conflict = !p.bt_mac.is_empty()
                        && !b.mac_address.is_empty()
                        && !p.bt_mac.eq_ignore_ascii_case(&b.mac_address);
                    !mac_conflict
                        && ((!p.bt_mac.is_empty()
                            && !b.mac_address.is_empty()
                            && b.mac_address.eq_ignore_ascii_case(&p.bt_mac))
                            || names_match(&b.name, &p.device_name))
                })
            } else {
                !p.device_id.is_empty()
            }
        });

        // First unconfigured launch: suggest the default wired output once so user starts smoothly
        if !self.seeded_initial && self.selected_picks.is_empty() && !settings.device_configured {
            if let Some(def_w) = self
                .wired_devices
                .iter()
                .find(|d| d.is_default)
                .or_else(|| self.wired_devices.first())
            {
                self.selected_picks.push(ConfiguredSpeakerPick {
                    device_id: def_w.id.clone(),
                    device_name: def_w.name.clone(),
                    is_bluetooth: false,
                    bt_mac: String::new(),
                    role: SpeakerRole::FrontLR,
                    output_bus: Default::default(),
                });
            }
            self.seeded_initial = true;
        }

        // Configure Device strictly lists currently available hardware only (zero offline standby clutter)
        self.disconnected_saved_wired_names.clear();
        self.disconnected_saved_bt_names.clear();
    }

    pub fn start_bluetooth_scan(&mut self) {
        if self.bt_scan_rx.is_some() {
            return;
        }
        self.bt_status = ScanStatus::Scanning;
        self.bt_message = "Scanning Bluetooth speakers & headphones nearby...".to_string();
        self.bt_glow_until = None;

        let (tx, rx) = mpsc::channel();
        self.bt_scan_rx = Some(rx);
        thread::spawn(move || {
            let outcome = run_windows_bluetooth_scan();
            let _ = tx.send(outcome);
        });
    }

    pub fn poll(&mut self) -> bool {
        let now = Instant::now();
        let mut stop_tone = false;
        if !self.testing_device_id.is_empty() {
            if let Some(deadline) = self.testing_until {
                if now >= deadline {
                    self.testing_device_id.clear();
                    self.testing_until = None;
                    stop_tone = true;
                }
            }
        }

        // Debounce rapid Windows PnP device-change events before triggering one async background rescan
        if self.pending_dev_event && self.bg_refresh_rx.is_none() {
            if let Some(at) = self.last_dev_event_at {
                if now.saturating_duration_since(at) >= Duration::from_millis(350) {
                    self.pending_dev_event = false;
                    self.start_background_refresh(self.visible, None);
                }
            }
        }

        if let Some(until) = self.laptop_scan_until {
            if now >= until {
                self.laptop_scan_until = None;
                if self.laptop_status == ScanStatus::Detected {
                    self.laptop_glow_until = Some(now + Duration::from_millis(650));
                }
            }
        }
        if let Some(until) = self.wired_scan_until {
            if now >= until {
                self.wired_scan_until = None;
                if self.wired_status == ScanStatus::Detected {
                    self.wired_glow_until = Some(now + Duration::from_millis(650));
                }
            }
        }
        if self.laptop_glow_until.map_or(false, |d| now >= d) {
            self.laptop_glow_until = None;
        }
        if self.wired_glow_until.map_or(false, |d| now >= d) {
            self.wired_glow_until = None;
        }
        if self.bt_glow_until.map_or(false, |d| now >= d) {
            self.bt_glow_until = None;
        }

        if let Some(ref rx) = self.bg_refresh_rx {
            if let Ok(res) = rx.try_recv() {
                self.bg_refresh_rx = None;
                let s_snap = self.cached_settings_snap.clone();
                if let Some(mut sc) = res.bt_scan {
                    self.bt_radio_count = sc.radio_count.max(1);
                    sc.devices.retain(|b| b.endpoint_id.is_some() || b.connected);
                    if !sc.devices.is_empty() || sc.status != ScanStatus::ReadyToScan {
                        self.bt_status = if sc.devices.is_empty() && sc.status == ScanStatus::Detected {
                            ScanStatus::NoDevicesFound
                        } else {
                            sc.status
                        };
                        self.bt_message = if sc.devices.is_empty() && sc.status == ScanStatus::Detected {
                            "No connected Bluetooth audio devices found right now.".to_string()
                        } else {
                            sc.message
                        };
                        self.bt_devices = sc.devices;
                    }
                    if self.bt_status == ScanStatus::Detected {
                        self.bt_glow_until = Some(now + Duration::from_millis(650));
                    }
                }
                if let Some(fb) = res.feedback {
                    if self.bt_action_feedback.is_some() {
                        self.bt_action_feedback = Some(fb);
                    }
                }
                self.refresh_wired_and_bt_audio_with_saved(&res.full_devices, &s_snap);
                if self.wired_status == ScanStatus::Detected {
                    self.wired_glow_until = Some(now + Duration::from_millis(650));
                }
                if let Some(usb) = res.usb_phone {
                    self.usb_phone_hint = Some(usb);
                }
                if !res.active_devices.is_empty() {
                    let preserved_mobile: Vec<AudioDeviceInfo> = self
                        .cached_audio_devices
                        .iter()
                        .filter(|d| d.is_mobile)
                        .cloned()
                        .collect();
                    let mut next = res.active_devices;
                    for m in preserved_mobile {
                        if !next.iter().any(|d| d.id.eq_ignore_ascii_case(&m.id)) {
                            next.push(m);
                        }
                    }
                    self.cached_audio_devices = next;
                }
            }
        }

        if let Some(ref rx) = self.bt_scan_rx {
            if let Ok(outcome) = rx.try_recv() {
                self.bt_scan_rx = None;
                self.apply_bt_scan_outcome(outcome, now);
            }
        }

        if let Some(ref rx) = self.bt_enable_rx {
            if let Ok(outcome) = rx.try_recv() {
                self.bt_enable_rx = None;
                if self.bt_enabling_name == outcome.device_name {
                    self.bt_enabling_name.clear();
                }
                self.bt_action_feedback = Some((outcome.message, !outcome.ok));
                self.apply_bt_scan_outcome(outcome.scan, now);
            }
        }

        stop_tone
    }

    fn apply_bt_scan_outcome(&mut self, mut outcome: BtScanOutcome, now: Instant) {
        outcome.devices.retain(|b| b.endpoint_id.is_some() || b.connected);
        self.bt_status = if outcome.devices.is_empty() && outcome.status == ScanStatus::Detected {
            ScanStatus::NoDevicesFound
        } else {
            outcome.status
        };
        self.bt_message = if outcome.devices.is_empty() && outcome.status == ScanStatus::Detected {
            "No connected Bluetooth audio devices found right now.".to_string()
        } else {
            outcome.message
        };
        self.bt_devices = outcome.devices;
        self.bt_radio_count = outcome.radio_count.max(1);
        if self.bt_status == ScanStatus::Detected {
            self.bt_glow_until = Some(now + Duration::from_millis(650));
        }

        let mut combined = if !outcome.active_devices.is_empty() {
            outcome.active_devices
        } else {
            self.cached_audio_devices.clone()
        };
        for ep in outcome.all_render {
            if !combined.iter().any(|d| d.id.eq_ignore_ascii_case(&ep.id)) {
                combined.push(ep);
            }
        }
        for m in self.cached_audio_devices.iter().filter(|d| d.is_mobile) {
            if !combined.iter().any(|d| d.id.eq_ignore_ascii_case(&m.id)) {
                combined.push(m.clone());
            }
        }
        self.cached_audio_devices = combined.clone();

        let bt_names: Vec<String> = self
            .bt_devices
            .iter()
            .map(|b| b.name.to_ascii_lowercase())
            .collect();
        let bt_macs: Vec<String> = self
            .bt_devices
            .iter()
            .filter(|b| !b.mac_address.is_empty())
            .map(|b| b.mac_address.to_ascii_uppercase())
            .collect();
        self.wired_devices = filter_wired_outputs_with_macs(&combined, &bt_names, &bt_macs);
        self.builtin_laptop = detect_builtin_laptop_speaker(&combined);
        if self.wired_devices.is_empty() && self.builtin_laptop.is_none() && self.wired_status == ScanStatus::Detected {
            self.wired_status = ScanStatus::NoDevicesFound;
        }
        for pick in &mut self.selected_picks {
            if pick.is_bluetooth {
                if let Some(bt) = self.bt_devices.iter().find(|b| {
                    (!pick.bt_mac.is_empty()
                        && !b.mac_address.is_empty()
                        && b.mac_address.eq_ignore_ascii_case(&pick.bt_mac))
                        || names_match(&b.name, &pick.device_name)
                }) {
                    pick.device_id = bt.endpoint_id.clone().unwrap_or_default();
                    if pick.bt_mac.is_empty() && !bt.mac_address.is_empty() {
                        pick.bt_mac = bt.mac_address.clone();
                    }
                } else {
                    pick.device_id.clear();
                }
            }
        }
    }

    pub fn can_save(&self) -> bool {
        !self.selected_picks.is_empty()
            || (self.laptop_speaker_enabled && self.builtin_laptop.is_some())
            || (self.wired_devices.is_empty() && self.bt_devices.is_empty())
    }

    pub fn render(
        &mut self,
        ctx: &egui::Context,
        settings: &AppSettings,
        runtime_warning: &str,
        blocked_bt_ids: &[String],
    ) -> SetupAction {
        let mut action = SetupAction::None;
        let now = Instant::now();
        let time_s = ctx.input(|i| i.time) as f32;
        let laptop_scanning = self.laptop_scan_until.map_or(false, |d| now < d);
        let wired_scanning = self.wired_scan_until.map_or(false, |d| now < d);
        let bt_scanning = self.bt_scan_rx.is_some();
        let any_scanning = laptop_scanning || wired_scanning || bt_scanning;

        egui::TopBottomPanel::bottom("setup_bottom_panel")
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(20.0, 8.0)))
            .show_separator_line(false)
            .show(ctx, |ui| {
                let avail_w = ui.available_width();
                let container_w = avail_w.min(1160.0).max(320.0);
                let side_pad = ((avail_w - container_w) * 0.5).max(0.0);
                ui.horizontal(|ui| {
                    if side_pad > 0.0 {
                        ui.add_space(side_pad);
                    }
                    ui.allocate_ui_with_layout(
                        Vec2::new(container_w, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            let (f_alpha, f_slide) =
                                stagger_anim(self.opened_at, 220, 240, self.reduced_motion);
                            if f_slide > 0.1 {
                                ui.add_space(f_slide);
                            }
                            ui.scope(|ui| {
                                ui.multiply_opacity(f_alpha);
                                if let Some(act) = self.render_bottom_bar(ui, time_s) {
                                    action = act;
                                }
                            });
                        },
                    );
                });
            });

        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(20.0, 12.0)))
            .show(ctx, |ui| {
                let avail = ui.available_size();
                let container_w = avail.x.min(1160.0).max(320.0);
                let side_by_side = container_w >= 880.0;
                let min_card_h = if side_by_side { 280.0_f32 } else { 220.0_f32 };
                // Use independent inner card lists when wide + tall enough; fall back to single outer page scroll on small/stacked viewports so scrolling never conflicts.
                let use_inner_scroll = side_by_side && !self.show_review_card && avail.y >= 460.0;
                let side_pad = ((avail.x - container_w) * 0.5).max(0.0);

                if use_inner_scroll {
                    ui.horizontal(|ui| {
                        if side_pad > 0.0 {
                            ui.add_space(side_pad);
                        }
                        ui.allocate_ui_with_layout(
                            Vec2::new(container_w, avail.y),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                let (h_alpha, h_slide) =
                                    stagger_anim(self.opened_at, 0, 220, self.reduced_motion);
                                if h_slide > 0.1 {
                                    ui.add_space(h_slide);
                                }
                                ui.scope(|ui| {
                                    ui.multiply_opacity(h_alpha);
                                    self.render_header_bar(
                                        ui,
                                        any_scanning,
                                        time_s,
                                        settings,
                                        blocked_bt_ids,
                                    );
                                });
                                if h_slide > 0.1 {
                                    ui.add_space(-h_slide);
                                }

                                ui.add_space(12.0);
                                let fixed_h = Some((ui.available_height() - 14.0).max(300.0));
                                ui.columns(3, |cols| {
                                    let (a1, s1) =
                                        stagger_anim(self.opened_at, 55, 240, self.reduced_motion);
                                    render_stagger_wrapper(&mut cols[0], a1, s1, |ui| {
                                        self.render_system_card(
                                            ui,
                                            fixed_h,
                                            min_card_h,
                                            laptop_scanning,
                                            time_s,
                                            settings.show_technical_details,
                                        );
                                    });

                                    let (a2, s2) =
                                        stagger_anim(self.opened_at, 110, 240, self.reduced_motion);
                                    render_stagger_wrapper(&mut cols[1], a2, s2, |ui| {
                                        if let Some(act) = self.render_wired_card(
                                            ui,
                                            fixed_h,
                                            min_card_h,
                                            true,
                                            wired_scanning,
                                            time_s,
                                            settings,
                                        ) {
                                            action = act;
                                        }
                                    });

                                    let (a3, s3) =
                                        stagger_anim(self.opened_at, 165, 240, self.reduced_motion);
                                    render_stagger_wrapper(&mut cols[2], a3, s3, |ui| {
                                        if let Some(act) = self.render_bluetooth_card(
                                            ui,
                                            fixed_h,
                                            min_card_h,
                                            true,
                                            bt_scanning,
                                            time_s,
                                            settings,
                                            runtime_warning,
                                            blocked_bt_ids,
                                        ) {
                                            action = act;
                                        }
                                    });
                                });
                            },
                        );
                    });
                } else {
                    ScrollArea::vertical()
                        .id_salt("setup_outer_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if side_pad > 0.0 {
                                    ui.add_space(side_pad);
                                }

                                ui.allocate_ui_with_layout(
                                    Vec2::new(container_w, 0.0),
                                    Layout::top_down(Align::LEFT),
                                    |ui| {
                                        let (h_alpha, h_slide) =
                                            stagger_anim(self.opened_at, 0, 220, self.reduced_motion);
                                        if h_slide > 0.1 {
                                            ui.add_space(h_slide);
                                        }
                                        ui.scope(|ui| {
                                            ui.multiply_opacity(h_alpha);
                                            self.render_header_bar(
                                                ui,
                                                any_scanning,
                                                time_s,
                                                settings,
                                                blocked_bt_ids,
                                            );
                                        });
                                        if h_slide > 0.1 {
                                            ui.add_space(-h_slide);
                                        }

                                        ui.add_space(12.0);

                                        if side_by_side {
                                            ui.columns(3, |cols| {
                                                let (a1, s1) =
                                                    stagger_anim(self.opened_at, 55, 240, self.reduced_motion);
                                                render_stagger_wrapper(&mut cols[0], a1, s1, |ui| {
                                                    self.render_system_card(
                                                        ui,
                                                        None,
                                                        min_card_h,
                                                        laptop_scanning,
                                                        time_s,
                                                        settings.show_technical_details,
                                                    );
                                                });

                                                let (a2, s2) =
                                                    stagger_anim(self.opened_at, 110, 240, self.reduced_motion);
                                                render_stagger_wrapper(&mut cols[1], a2, s2, |ui| {
                                                    if let Some(act) = self.render_wired_card(
                                                        ui,
                                                        None,
                                                        min_card_h,
                                                        false,
                                                        wired_scanning,
                                                        time_s,
                                                        settings,
                                                    ) {
                                                        action = act;
                                                    }
                                                });

                                                let (a3, s3) =
                                                    stagger_anim(self.opened_at, 165, 240, self.reduced_motion);
                                                render_stagger_wrapper(&mut cols[2], a3, s3, |ui| {
                                                    if let Some(act) = self.render_bluetooth_card(
                                                        ui,
                                                        None,
                                                        min_card_h,
                                                        false,
                                                        bt_scanning,
                                                        time_s,
                                                        settings,
                                                        runtime_warning,
                                                        blocked_bt_ids,
                                                    ) {
                                                        action = act;
                                                    }
                                                });
                                            });
                                        } else {
                                            self.render_system_card(
                                                ui,
                                                None,
                                                min_card_h,
                                                laptop_scanning,
                                                time_s,
                                                settings.show_technical_details,
                                            );
                                            ui.add_space(12.0);
                                            if let Some(act) = self.render_wired_card(
                                                ui,
                                                None,
                                                min_card_h,
                                                false,
                                                wired_scanning,
                                                time_s,
                                                settings,
                                            ) {
                                                action = act;
                                            }
                                            ui.add_space(12.0);
                                            if let Some(act) = self.render_bluetooth_card(
                                                ui,
                                                None,
                                                min_card_h,
                                                false,
                                                bt_scanning,
                                                time_s,
                                                settings,
                                                runtime_warning,
                                                blocked_bt_ids,
                                            ) {
                                                action = act;
                                            }
                                        }

                                        if self.show_review_card {
                                            ui.add_space(10.0);
                                            if let Some(act) = self.render_review_approval_card(ui, settings) {
                                                action = act;
                                            }
                                        }
                                        ui.add_space(16.0);
                                    },
                                );
                            });
                        });
                }
            });

        action
    }

    fn render_header_bar(
        &mut self,
        ui: &mut Ui,
        any_scanning: bool,
        time_s: f32,
        settings: &AppSettings,
        blocked_bt_ids: &[String],
    ) {
        let ready_spks_cnt = self.ready_speaker_count(blocked_bt_ids);

        studio_elevated_frame(false, false, 0.0).show(ui, |ui| {
            let hdr_r = ui.max_rect();
            paint_ambient_silk_waves(ui.painter_at(hdr_r), hdr_r, false);
            ui.horizontal(|ui| {
                crate::brand_icon::paint_studio_brand_mark(
                    ui,
                    "setup_hdr_logo",
                    Vec2::new(30.0, 30.0),
                    any_scanning || !self.testing_device_id.is_empty(),
                    time_s,
                    self.reduced_motion,
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new("CenterStage Audio")
                        .size(16.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if refresh_action_button(
                        ui,
                        "rescan_all_btn",
                        if any_scanning { "Scanning..." } else { "Rescan" },
                        any_scanning,
                        time_s,
                        self.reduced_motion,
                        "Rescan system platform, wired audio outputs, and Bluetooth speakers",
                    ) {
                        self.trigger_full_rescan(&self.cached_audio_devices.clone(), settings);
                    }
                    ui.add_space(8.0);
                    Frame::none()
                        .fill(BG_CARD_LOW)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::symmetric(10.0, 5.0))
                        .rounding(Rounding::same(99.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (dr, _) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                                let dot_c = if ready_spks_cnt > 0 { STATUS_SUCCESS } else { ACCENT_AMBER };
                                ui.painter().circle_filled(dr.center(), 3.6_f32, dot_c);
                                ui.label(
                                    RichText::new(format!(
                                        "{ready_spks_cnt} speaker{} ready",
                                        if ready_spks_cnt == 1 { "" } else { "s" }
                                    ))
                                    .size(11.5)
                                    .color(TEXT_PRIMARY),
                                );
                            });
                        });
                });
            });
        });
    }

    fn render_system_card(
        &mut self,
        ui: &mut Ui,
        fixed_card_h: Option<f32>,
        min_card_h: f32,
        scanning: bool,
        time_s: f32,
        show_technical: bool,
    ) {
        let display_status = if scanning {
            ScanStatus::Scanning
        } else {
            self.laptop_status
        };
        let glow_t = glow_factor(self.laptop_glow_until, self.reduced_motion);

        let resp = studio_elevated_frame(scanning, false, glow_t).show(ui, |ui| {
            if let Some(fh) = fixed_card_h {
                let ih = (fh - 34.0).max(200.0);
                ui.set_min_height(ih);
                ui.set_max_height(ih);
            } else {
                ui.set_min_height(min_card_h);
            }

            card_header_animated(
                ui,
                "1. System Platform",
                display_status,
                None,
                time_s,
                glow_t,
                self.reduced_motion,
            );
            ui.add_space(2.0);
            ui.add(
                Label::new(
                    RichText::new("Real hardware manufacturer, OS, and architecture")
                        .size(11.8)
                        .color(TEXT_MUTED),
                )
                .wrap(),
            );
            ui.add_space(14.0);

            info_well_row(
                ui,
                "Manufacturer",
                if self.laptop.manufacturer.is_empty() {
                    "Unavailable / Hidden"
                } else {
                    &self.laptop.manufacturer
                },
            );
            ui.add_space(6.0);
            info_well_row(
                ui,
                "OS & Version",
                if self.laptop.os_version.is_empty() {
                    &self.laptop.os_name
                } else {
                    &self.laptop.os_version
                },
            );
            ui.add_space(6.0);
            info_well_row(ui, "Architecture", &self.laptop.architecture);

            // Grounded wrapped status note inside Card 1 (no right-edge overflow!)
            ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                Frame::none()
                    .fill(ROW_BG_IDLE)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::symmetric(12.0, 9.0))
                    .rounding(Rounding::same(9.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let friendly_msg = if show_technical {
                            self.laptop.message.as_str()
                        } else if display_status == ScanStatus::Detected {
                            "Your PC details are verified and ready."
                        } else {
                            "Platform details are limited on this PC."
                        };
                        ui.horizontal_top(|ui| {
                            let dot_col = if display_status == ScanStatus::Detected {
                                TEAL_SUBTLE
                            } else {
                                TEXT_MUTED
                            };
                            let (dr, _) =
                                ui.allocate_exact_size(Vec2::new(8.0, 14.0), Sense::hover());
                            ui.painter().circle_filled(dr.center(), 3.2_f32, dot_col);
                            ui.add(
                                Label::new(
                                    RichText::new(friendly_msg)
                                        .size(11.5)
                                        .color(TEXT_MUTED),
                                )
                                .wrap(),
                            );
                        });
                    });
            });
        });

        if scanning && !self.reduced_motion {
            paint_card_shimmer(ui.painter(), resp.response.rect, time_s);
        }
    }

    fn render_wired_card(
        &mut self,
        ui: &mut Ui,
        fixed_card_h: Option<f32>,
        min_card_h: f32,
        inner_scroll: bool,
        scanning: bool,
        time_s: f32,
        settings: &AppSettings,
    ) -> Option<SetupAction> {
        let mut out_action = None;
        let display_status = if scanning {
            ScanStatus::Scanning
        } else {
            self.wired_status
        };
        let glow_t = glow_factor(self.wired_glow_until, self.reduced_motion);
        let lap_selected = usize::from(self.laptop_speaker_enabled && self.builtin_laptop.is_some());
        let wired_sel_cnt = self.wired_selected_count();
        let card2_sel_cnt = wired_sel_cnt + lap_selected;
        let lap_testing = self.builtin_laptop.as_ref().map_or(false, |l| {
            !self.testing_device_id.is_empty() && l.device_id.eq_ignore_ascii_case(&self.testing_device_id)
        });
        let wired_testing = lap_testing
            || self
                .wired_devices
                .iter()
                .any(|w| !self.testing_device_id.is_empty() && w.id.eq_ignore_ascii_case(&self.testing_device_id));

        let resp = studio_elevated_frame(scanning, wired_testing, glow_t).show(ui, |ui| {
            if let Some(fh) = fixed_card_h {
                let ih = (fh - 34.0).max(200.0);
                ui.set_min_height(ih);
                ui.set_max_height(ih);
            } else {
                ui.set_min_height(min_card_h);
            }

            card_header_animated(
                ui,
                "2. Built-in & Wired Outputs",
                display_status,
                Some(card2_sel_cnt),
                time_s,
                glow_t,
                self.reduced_motion,
            );
            ui.add_space(4.0);

            // Built-in Laptop Speaker Control Panel
            let lap_snap = self.builtin_laptop.clone();
            let lap_active = self.laptop_speaker_enabled && lap_snap.is_some();
            let lap_border = if lap_testing || lap_active {
                ACCENT_CYAN.linear_multiply(if lap_testing { 0.9 } else { 0.55 })
            } else {
                BORDER_LINE
            };
            Frame::none()
                .fill(if lap_active { ROW_BG_SELECTED } else { ROW_BG_IDLE })
                .stroke(Stroke::new(1.0_f32, lap_border))
                .inner_margin(Margin::symmetric(10.0, 8.0))
                .rounding(Rounding::same(10.0))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.5;
                            ui.label(
                                RichText::new("Laptop Speaker (Built-in)")
                                    .size(11.0)
                                    .strong()
                                    .color(TEXT_MUTED),
                            );
                            let name_txt = lap_snap
                                .as_ref()
                                .map(|l| l.name.as_str())
                                .unwrap_or("No internal speaker detected");
                            ui.add(
                                Label::new(
                                    RichText::new(name_txt)
                                        .size(12.2)
                                        .strong()
                                        .color(if lap_active { TEXT_PRIMARY } else { TEXT_MUTED }),
                                )
                                .wrap(),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let enabled_ui = lap_snap.is_some();
                            ui.add_enabled_ui(enabled_ui, |ui| {
                                if setup_toggle_switch(
                                    ui,
                                    "lap_spkr_toggle",
                                    self.laptop_speaker_enabled,
                                    ACCENT_CYAN,
                                    "Enable or disable built-in Laptop Speaker (turn off for Bluetooth-only playback)",
                                ) {
                                    self.laptop_speaker_enabled = !self.laptop_speaker_enabled;
                                    if !self.laptop_speaker_enabled && lap_testing {
                                        self.testing_device_id.clear();
                                        self.testing_until = None;
                                        out_action = Some(SetupAction::StopTone);
                                    }
                                }
                            });
                            ui.add_space(4.0);
                            let (badge_lbl, badge_bg, badge_bd, badge_fg) = if lap_snap.is_none() {
                                (
                                    "Unavailable",
                                    BG_CONTROL,
                                    TEXT_DIM,
                                    TEXT_MUTED,
                                )
                            } else if !self.laptop_speaker_enabled {
                                (
                                    "Disabled",
                                    BG_CONTROL,
                                    TEXT_DIM,
                                    TEXT_MUTED,
                                )
                            } else if self.laptop_speaker_muted {
                                (
                                    "Muted",
                                    Color32::from_rgb(48, 32, 16),
                                    ACCENT_AMBER,
                                    Color32::from_rgb(245, 224, 184),
                                )
                            } else {
                                (
                                    "Active",
                                    Color32::from_rgb(44, 34, 24),
                                    ACCENT_CYAN,
                                    ACCENT_CYAN,
                                )
                            };
                            Frame::none()
                                .fill(badge_bg)
                                .stroke(Stroke::new(1.0_f32, badge_bd))
                                .inner_margin(Margin::symmetric(7.0, 2.0))
                                .rounding(Rounding::same(6.0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(badge_lbl).size(10.0).strong().color(badge_fg));
                                });
                        });
                    });

                    if let Some(ref lap) = lap_snap {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let m_lbl = if self.laptop_speaker_muted { "Unmute" } else { "Mute" };
                            let m_tint = if self.laptop_speaker_muted { ACCENT_AMBER } else { TEXT_MUTED };
                            if compact_inline_btn(ui, "lap_mute_btn", m_lbl, m_tint) {
                                self.laptop_speaker_muted = !self.laptop_speaker_muted;
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add_enabled_ui(self.laptop_speaker_enabled, |ui| {
                                    if row_test_tone_button(
                                        ui,
                                        "lap_spkr_test",
                                        lap_testing,
                                        time_s,
                                        self.reduced_motion,
                                        "Play verification chime strictly on built-in Laptop Speaker",
                                    ) {
                                        if lap_testing {
                                            self.testing_device_id.clear();
                                            self.testing_until = None;
                                            out_action = Some(SetupAction::StopTone);
                                        } else {
                                            self.testing_device_id = lap.device_id.clone();
                                            self.testing_until =
                                                Some(Instant::now() + Duration::from_millis(2200));
                                            out_action = Some(SetupAction::PlayDeviceTone(
                                                lap.device_id.clone(),
                                                self.laptop_speaker_role,
                                            ));
                                        }
                                    }
                                });
                            });
                        });

                        ui.add_space(4.0);
                        ui.add_enabled_ui(self.laptop_speaker_enabled && !self.laptop_speaker_muted, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Volume").size(10.5).color(TEXT_MUTED));
                                let mut gdb = self.laptop_speaker_gain_db as f32;
                                ui.scope(|ui| {
                                    ui.visuals_mut().widgets.inactive.bg_fill = BG_CONTROL;
                                    ui.visuals_mut().widgets.hovered.bg_fill = ROW_BG_HOVER;
                                    ui.visuals_mut().selection.bg_fill = ACCENT_CYAN;
                                    ui.spacing_mut().slider_width = (ui.available_width() - 96.0).clamp(72.0, 180.0);
                                    let sl = ui.add(
                                        egui::Slider::new(&mut gdb, -24.0..=12.0)
                                            .show_value(false),
                                    );
                                    if sl.changed() {
                                        self.laptop_speaker_gain_db = gdb as f64;
                                        self.set_device_gain_db(&lap.device_id, gdb as f64);
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("{:+.1} dB", self.laptop_speaker_gain_db))
                                        .size(10.5)
                                        .family(FontFamily::Monospace)
                                        .color(TEXT_MUTED),
                                );
                            });
                        });
                    }
                });

            ui.add_space(8.0);
            ui.label(
                RichText::new("External Wired Outputs (3.5mm, USB DAC, HDMI)")
                    .size(11.2)
                    .strong()
                    .color(TEXT_MUTED),
            );
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                if refresh_action_button(
                    ui,
                    "verify_wired_btn",
                    if scanning { "Checking..." } else { "Verify Audio Access" },
                    scanning,
                    time_s,
                    self.reduced_motion,
                    "Check Windows audio outputs and refresh real device names",
                ) {
                    self.trigger_wired_verify(&self.cached_audio_devices.clone(), settings);
                }

                if wired_sel_cnt > 0
                    && micro_button(
                        ui,
                        "wired_clear_btn",
                        "Clear Wired",
                        false,
                        TEXT_MUTED,
                        "Uncheck external wired speaker selections",
                    )
                {
                    if let Some(act) = self.clear_wired_selections() {
                        out_action = Some(act);
                    }
                }
            });

            ui.add_space(6.0);
            if self.wired_devices.is_empty() {
                let empty_msg = if self.wired_status == ScanStatus::PermissionNeeded {
                    "Audio permission or Windows Sound access is needed to read your output names."
                } else {
                    "No wired headphones, USB DAC, or HDMI outputs connected right now — optional when using Laptop or Bluetooth speakers."
                };
                empty_state_box(ui, empty_msg);
            } else {
                let wired_snapshot = self.wired_devices.clone();
                let time_s = time_s;
                let reduced = self.reduced_motion;
                let mut render_wired_list = |ui: &mut Ui| {
                    Frame::none()
                        .inner_margin(Margin {
                            left: 2.0,
                            right: 10.0,
                            top: 6.0,
                            bottom: 20.0,
                        })
                        .show(ui, |ui| {
                            let mut toggle_target: Option<WiredOutputDevice> = None;
                            for dev in &wired_snapshot {
                                let pick_idx = self.find_wired_pick_idx(&dev.id);
                                let selected = pick_idx.is_some();
                                let current_role = pick_idx
                                    .map(|i| self.selected_picks[i].role)
                                    .unwrap_or(SpeakerRole::FrontLR);
                                let is_testing = selected
                                    && !self.testing_device_id.is_empty()
                                    && self.testing_device_id.eq_ignore_ascii_case(&dev.id);

                                let subtitle = if settings.show_technical_details {
                                    format!(
                                        "{} · {} Hz · {} ch{}",
                                        dev.kind_label,
                                        dev.sample_rate,
                                        dev.channels,
                                        if dev.is_default { " · Default" } else { "" }
                                    )
                                } else if dev.is_default {
                                    format!("{} · System Default", dev.kind_label)
                                } else {
                                    dev.kind_label.clone()
                                };

                                let mut test_clicked = false;
                                let mut dev_gain = self.default_gain_for_role(settings, &dev.id, current_role);
                                let mut gain_changed = false;
                                let row_clicked = studio_multi_device_row(
                                    ui,
                                    &format!("wrow_{}", dev.id),
                                    &dev.name,
                                    &subtitle,
                                    &dev.short_chip,
                                    BadgeTone::Cyan,
                                    selected,
                                    true,
                                    is_testing,
                                    None,
                                    None,
                                    false,
                                    None,
                                    Some((&mut dev_gain, &mut gain_changed)),
                                    &mut test_clicked,
                                    ACCENT_CYAN,
                                    time_s,
                                    reduced,
                                );
                                if row_clicked {
                                    toggle_target = Some(dev.clone());
                                }
                                if pick_idx.is_some() {
                                    if gain_changed {
                                        self.set_device_gain_db(&dev.id, dev_gain);
                                    }
                                    if test_clicked {
                                        if is_testing {
                                            self.testing_device_id.clear();
                                            self.testing_until = None;
                                            out_action = Some(SetupAction::StopTone);
                                        } else {
                                            self.testing_device_id = dev.id.clone();
                                            self.testing_until =
                                                Some(Instant::now() + Duration::from_millis(2200));
                                            out_action = Some(SetupAction::PlayDeviceTone(
                                                dev.id.clone(),
                                                current_role,
                                            ));
                                        }
                                    }
                                }
                                ui.add_space(7.0);
                            }
                            if let Some(dev) = toggle_target {
                                if let Some(act) = self.toggle_wired_device(&dev) {
                                    out_action = Some(act);
                                }
                            }
                        });
                };

                if inner_scroll {
                    let list_h = (ui.available_height() - 4.0).max(96.0);
                    ScrollArea::vertical()
                        .id_salt("wired_dev_scroll")
                        .auto_shrink([false, false])
                        .max_height(list_h)
                        .show(ui, render_wired_list);
                } else {
                    render_wired_list(ui);
                }
            }
        });

        if scanning && !self.reduced_motion {
            paint_card_shimmer(ui.painter(), resp.response.rect, time_s);
        }
        out_action
    }

    fn render_bluetooth_card(
        &mut self,
        ui: &mut Ui,
        fixed_card_h: Option<f32>,
        min_card_h: f32,
        inner_scroll: bool,
        scanning: bool,
        time_s: f32,
        settings: &AppSettings,
        runtime_warning: &str,
        blocked_bt_ids: &[String],
    ) -> Option<SetupAction> {
        let mut out_action = None;
        let glow_t = glow_factor(self.bt_glow_until, self.reduced_motion);
        let bt_sel_cnt = self.bt_selected_count();
        let bt_testing = self.bt_devices.iter().any(|b| {
            b.endpoint_id.as_ref().map_or(false, |ep| {
                !self.testing_device_id.is_empty() && ep.eq_ignore_ascii_case(&self.testing_device_id)
            })
        });
        let enabling = self.bt_enable_rx.is_some();

        let resp = studio_elevated_frame(scanning || enabling, bt_testing, glow_t).show(ui, |ui| {
            if let Some(fh) = fixed_card_h {
                let ih = (fh - 34.0).max(200.0);
                ui.set_min_height(ih);
                ui.set_max_height(ih);
            } else {
                ui.set_min_height(min_card_h);
            }

            card_header_animated(
                ui,
                "3. Bluetooth Devices",
                self.bt_status,
                Some(bt_sel_cnt),
                time_s,
                glow_t,
                self.reduced_motion,
            );
            ui.add_space(2.0);
            let active_bt_count = self
                .bt_devices
                .iter()
                .filter(|b| {
                    b.endpoint_id.as_ref().map_or(false, |ep| {
                        !blocked_bt_ids.iter().any(|blk| blk.eq_ignore_ascii_case(ep))
                    })
                })
                .count();
            let avail_bt_count = self.bt_devices.len();
            let bt_sub = if avail_bt_count == 0 {
                "Showing only connected Bluetooth audio devices".to_string()
            } else {
                format!("{avail_bt_count} connected ({active_bt_count} audio ready)")
            };
            ui.add(
                Label::new(
                    RichText::new(bt_sub)
                        .size(11.6)
                        .color(TEXT_MUTED),
                )
                .wrap(),
            );
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                ui.add_enabled_ui(!scanning && !enabling, |ui| {
                    if refresh_action_button(
                        ui,
                        "scan_bt_btn",
                        if scanning {
                            "Scanning..."
                        } else {
                            "Scan Bluetooth Device"
                        },
                        scanning,
                        time_s,
                        self.reduced_motion,
                        "Scan currently connected Bluetooth speakers and audio endpoints",
                    ) {
                        self.start_bluetooth_scan();
                    }
                });
                if micro_button(
                    ui,
                    "bt_recheck_top_btn",
                    "Recheck",
                    false,
                    TEAL_SUBTLE,
                    "Re-scan all active and disabled Windows audio render endpoints right now",
                ) {
                    self.recheck_bt_endpoints(settings);
                }
                let mob_cnt = self.cached_audio_devices.iter().filter(|d| d.is_mobile).count();
                let mob_lbl = if mob_cnt > 0 {
                    format!("Mobile ({mob_cnt})")
                } else {
                    "+ Mobile Phone".to_string()
                };
                if micro_button(
                    ui,
                    "bt_mobile_btn",
                    &mob_lbl,
                    mob_cnt > 0,
                    if mob_cnt > 0 { STATUS_SUCCESS } else { ACCENT_CYAN },
                    "Connect a mobile phone / tablet speaker over Wi-Fi or USB via QR code",
                ) {
                    out_action = Some(SetupAction::OpenMobileConnect);
                }
                if bt_sel_cnt > 0
                    && micro_button(
                        ui,
                        "bt_clear_btn",
                        "Clear Selection",
                        false,
                        TEXT_MUTED,
                        "Uncheck all Bluetooth selections without clearing the live list",
                    )
                {
                    if let Some(act) = self.clear_bt_selections() {
                        out_action = Some(act);
                    }
                }
            });

            ui.add_space(6.0);
            let adapter_limit_warn = !blocked_bt_ids.is_empty()
                || runtime_warning.contains("1 active audio stream");
            if adapter_limit_warn && !runtime_warning.is_empty() {
                notice_pill(ui, runtime_warning, ACCENT_AMBER);
                ui.add_space(5.0);
            } else if let Some((ref fb_msg, is_err)) = self.bt_action_feedback {
                notice_pill(
                    ui,
                    fb_msg,
                    if is_err { ACCENT_AMBER } else { ACCENT_CYAN },
                );
                ui.add_space(5.0);
            }

            if !self.bt_message.is_empty() {
                let msg_col = if self.bt_status == ScanStatus::NotSupported {
                    STATUS_RED
                } else {
                    TEXT_MUTED
                };
                ui.add(Label::new(RichText::new(&self.bt_message).size(11.5).color(msg_col)).wrap());
                ui.add_space(6.0);
            }

            let mob_devs: Vec<AudioDeviceInfo> = self
                .cached_audio_devices
                .iter()
                .filter(|d| d.is_mobile)
                .cloned()
                .collect();
            let usb_present = self
                .usb_phone_hint
                .as_ref()
                .map_or(false, |u| u.is_any_usb_connected());

            if self.bt_devices.is_empty() && mob_devs.is_empty() && !usb_present {
                let box_msg = match self.bt_status {
                    ScanStatus::Scanning => {
                        "Checking connected Bluetooth speakers..."
                    }
                    ScanStatus::NotSupported => {
                        "Bluetooth seems to be turned off or unavailable. Turn on Bluetooth in Windows Settings and retry."
                    }
                    _ => {
                        "No Bluetooth speakers connected right now. Connect your Bluetooth speaker in Windows (or click + Mobile Phone to pair your phone)."
                    }
                };
                empty_state_box(ui, box_msg);
            } else {
                let bt_snapshot = self.bt_devices.clone();
                let reduced = self.reduced_motion;
                let mut render_bt_list = |ui: &mut Ui| {
                    Frame::none()
                        .inner_margin(Margin {
                            left: 2.0,
                            right: 10.0,
                            top: 6.0,
                            bottom: 20.0,
                        })
                        .show(ui, |ui| {
                            let mut toggle_target: Option<BluetoothDeviceEntry> = None;
                            let mut toggle_mob_target: Option<AudioDeviceInfo> = None;
                            let mut enable_target: Option<BluetoothDeviceEntry> = None;
                            let mut do_recheck = false;
                            let mut do_open_sound = false;
                            let mut toggle_diag_name: Option<String> = None;

                            for dev in &bt_snapshot {
                                let pick_idx = self.find_bt_pick_idx(dev);
                                let selected = pick_idx.is_some();
                                let audio_ready = dev.endpoint_id.is_some();
                                let current_role = pick_idx
                                    .map(|i| self.selected_picks[i].role)
                                    .unwrap_or(SpeakerRole::RearLeft);
                                let is_testing = selected
                                    && dev.endpoint_id.as_ref().map_or(false, |ep| {
                                        !self.testing_device_id.is_empty()
                                            && ep.eq_ignore_ascii_case(&self.testing_device_id)
                                    });

                                let dev_blocked_by_adapter = dev.endpoint_id.as_ref().map_or(false, |ep| {
                                    blocked_bt_ids.iter().any(|b| b.eq_ignore_ascii_case(ep))
                                }) || (adapter_limit_warn
                                    && (runtime_warning.contains(&dev.name)
                                        || (!dev.diag_endpoint_name.is_empty()
                                            && runtime_warning.contains(&dev.diag_endpoint_name))));
                                let prof_tag = if dev.diag_profile.is_empty() {
                                    "Audio"
                                } else {
                                    dev.diag_profile.as_str()
                                };
                                let (state_text, chip, badge_tone, accent, standby_note) = if dev_blocked_by_adapter {
                                    (
                                        "Blocked by Bluetooth Adapter Limit".to_string(),
                                        "Adapter Limit",
                                        BadgeTone::Amber,
                                        ACCENT_AMBER,
                                        Some("Your Bluetooth adapter only allows 1 active audio stream right now — connect a second USB Bluetooth adapter or enable Dual Audio / LE Audio in Windows to play both together."),
                                    )
                                } else if audio_ready {
                                    let sub = if settings.show_technical_details {
                                        format!("Audio Ready · {prof_tag} · {}", dev.source)
                                    } else {
                                        format!("Audio Ready · {prof_tag}")
                                    };
                                    (sub, "Audio Ready", BadgeTone::Cyan, ACCENT_CYAN, None)
                                } else {
                                    let note = if active_bt_count >= 1 && self.bt_radio_count <= 1 {
                                        "Another Bluetooth audio stream is already active on this adapter — click Enable Audio Stream to switch, or use Dual Audio / a second USB Bluetooth adapter."
                                    } else if dev.diag_state == "Disabled" {
                                        "Audio endpoint exists in Windows but is Disabled. Click Enable Audio Stream or Open Sound Settings."
                                    } else {
                                        "Connected at Bluetooth level, but Windows A2DP stereo stream is inactive (Hands-Free alone cannot play high-quality audio)."
                                    };
                                    (
                                        "Connected — No A2DP Audio".to_string(),
                                        "No A2DP",
                                        BadgeTone::Amber,
                                        ACCENT_AMBER,
                                        Some(note),
                                    )
                                };

                                let diag_expanded = self
                                    .expanded_bt_diag
                                    .iter()
                                    .any(|n| n.eq_ignore_ascii_case(&dev.name));
                                let diag_summary = format_bt_diag_summary(dev);

                                let recovery_actions = if dev.connected && !audio_ready {
                                    Some(BtRecoveryResult {
                                        show_enable: true,
                                        ..Default::default()
                                    })
                                } else if dev_blocked_by_adapter {
                                    Some(BtRecoveryResult {
                                        show_enable: false,
                                        ..Default::default()
                                    })
                                } else {
                                    None
                                };
                                let mut rec_out = recovery_actions;
                                let mut diag_toggled = false;
                                let mut test_clicked = false;
                                let bt_ep_str = dev.endpoint_id.as_deref().unwrap_or("");
                                let mut dev_gain = self.default_gain_for_role(settings, bt_ep_str, current_role);
                                let mut gain_changed = false;
                                let is_enabling_this = enabling
                                    && self.bt_enabling_name.eq_ignore_ascii_case(&dev.name);

                                let row_clicked = studio_multi_device_row(
                                    ui,
                                    &format!("brow_{}", dev.name),
                                    &dev.name,
                                    &state_text,
                                    chip,
                                    badge_tone,
                                    selected,
                                    audio_ready && !dev_blocked_by_adapter,
                                    is_testing,
                                    standby_note,
                                    Some((diag_expanded, diag_summary.as_str(), &mut diag_toggled)),
                                    is_enabling_this,
                                    rec_out.as_mut(),
                                    Some((&mut dev_gain, &mut gain_changed)),
                                    &mut test_clicked,
                                    accent,
                                    time_s,
                                    reduced,
                                );
                                if row_clicked {
                                    toggle_target = Some(dev.clone());
                                }
                                if diag_toggled {
                                    toggle_diag_name = Some(dev.name.clone());
                                }
                                if let Some(rec) = rec_out {
                                    if rec.enable_clicked && !enabling {
                                        enable_target = Some(dev.clone());
                                    }
                                    if rec.recheck_clicked {
                                        do_recheck = true;
                                    }
                                    if rec.sound_settings_clicked {
                                        do_open_sound = true;
                                    }
                                }
                                if pick_idx.is_some() {
                                    if gain_changed && !bt_ep_str.is_empty() {
                                        self.set_device_gain_db(bt_ep_str, dev_gain);
                                    }
                                    if test_clicked {
                                        if let Some(ref ep_id) = dev.endpoint_id {
                                            if is_testing {
                                                self.testing_device_id.clear();
                                                self.testing_until = None;
                                                out_action = Some(SetupAction::StopTone);
                                            } else {
                                                self.testing_device_id = ep_id.clone();
                                                self.testing_until = Some(
                                                    Instant::now() + Duration::from_millis(2200),
                                                );
                                                out_action = Some(SetupAction::PlayDeviceTone(
                                                    ep_id.clone(),
                                                    current_role,
                                                ));
                                            }
                                        }
                                    }
                                }
                                ui.add_space(7.0);
                            }

                            for mob in &mob_devs {
                                let pick_idx = self
                                    .selected_picks
                                    .iter()
                                    .position(|p| p.device_id.eq_ignore_ascii_case(&mob.id));
                                let selected = pick_idx.is_some();
                                let cur_role = pick_idx
                                    .map(|i| self.selected_picks[i].role)
                                    .unwrap_or(SpeakerRole::RearLeft);
                                let is_testing = selected
                                    && !self.testing_device_id.is_empty()
                                    && mob.id.eq_ignore_ascii_case(&self.testing_device_id);
                                let mut dev_gain = self.default_gain_for_role(settings, &mob.id, cur_role);
                                let mut gain_changed = false;
                                let mut test_clicked = false;
                                let row_clicked = studio_multi_device_row(
                                    ui,
                                    &format!("mrow_{}", mob.id),
                                    &mob.name,
                                    &mob.interface_name,
                                    "Wi-Fi Audio",
                                    BadgeTone::Cyan,
                                    selected,
                                    true,
                                    is_testing,
                                    None,
                                    None,
                                    false,
                                    None,
                                    Some((&mut dev_gain, &mut gain_changed)),
                                    &mut test_clicked,
                                    ACCENT_CYAN,
                                    time_s,
                                    reduced,
                                );
                                if row_clicked {
                                    toggle_mob_target = Some(mob.clone());
                                }
                                if pick_idx.is_some() {
                                    if gain_changed {
                                        self.set_device_gain_db(&mob.id, dev_gain);
                                    }
                                    if test_clicked {
                                        if is_testing {
                                            self.testing_device_id.clear();
                                            self.testing_until = None;
                                            out_action = Some(SetupAction::StopTone);
                                        } else {
                                            self.testing_device_id = mob.id.clone();
                                            self.testing_until = Some(
                                                Instant::now() + Duration::from_millis(2200),
                                            );
                                            out_action = Some(SetupAction::PlayDeviceTone(
                                                mob.id.clone(),
                                                cur_role,
                                            ));
                                        }
                                    }
                                }
                                ui.add_space(7.0);
                            }

                            if mob_devs.is_empty() && usb_present {
                                if let Some(ref usb) = self.usb_phone_hint {
                                    Frame::none()
                                        .fill(BG_CARD_LOW)
                                        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.65)))
                                        .inner_margin(Margin::symmetric(10.0, 8.0))
                                        .rounding(Rounding::same(9.0))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.vertical(|ui| {
                                                    ui.set_max_width((ui.available_width() - 125.0).max(110.0));
                                                    ui.label(
                                                        RichText::new("USB Phone Cable Detected")
                                                            .size(12.2)
                                                            .strong()
                                                            .color(ACCENT_AMBER),
                                                    );
                                                    ui.add(
                                                        Label::new(
                                                            RichText::new(&usb.summary)
                                                                .size(10.5)
                                                                .color(TEXT_MUTED),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                    if micro_button(
                                                        ui,
                                                        "usb_mob_setup_btn",
                                                        "Connect USB",
                                                        true,
                                                        ACCENT_CYAN,
                                                        "Open USB/Wi-Fi Mobile Speaker bridge & auto-configure ADB/USB Tethering",
                                                    ) {
                                                        out_action = Some(SetupAction::OpenMobileConnect);
                                                    }
                                                });
                                            });
                                        });
                                    ui.add_space(7.0);
                                }
                            }

                            if let Some(name) = toggle_diag_name {
                                if let Some(pos) = self
                                    .expanded_bt_diag
                                    .iter()
                                    .position(|n| n.eq_ignore_ascii_case(&name))
                                {
                                    self.expanded_bt_diag.remove(pos);
                                } else {
                                    self.expanded_bt_diag.push(name);
                                }
                            }
                            if let Some(dev) = enable_target {
                                self.start_enable_bt_audio(&dev);
                            }
                            if do_recheck {
                                self.recheck_bt_endpoints(settings);
                            }
                            if do_open_sound {
                                open_windows_sound_settings();
                            }
                            if let Some(bt) = toggle_target {
                                if let Some(act) = self.toggle_bt_device(&bt) {
                                    out_action = Some(act);
                                }
                            }
                            if let Some(mob) = toggle_mob_target {
                                if let Some(act) = self.toggle_mobile_device(&mob) {
                                    out_action = Some(act);
                                }
                            }
                        });
                };

                if inner_scroll {
                    let list_h = (ui.available_height() - 4.0).max(96.0);
                    ScrollArea::vertical()
                        .id_salt("bt_dev_scroll")
                        .auto_shrink([false, false])
                        .max_height(list_h)
                        .show(ui, render_bt_list);
                } else {
                    render_bt_list(ui);
                }
            }
        });

        if (scanning || enabling) && !self.reduced_motion {
            paint_card_shimmer(ui.painter(), resp.response.rect, time_s);
        }
        out_action
    }

    fn render_review_approval_card(
        &mut self,
        ui: &mut Ui,
        settings: &AppSettings,
    ) -> Option<SetupAction> {
        let mut act = None;
        let picks = self.build_review_picks();
        let preview_rows: Vec<_> = estimate_picks_alignment(settings, &self.cached_audio_devices, &picks)
            .into_iter()
            .filter(|r| r.online)
            .collect();

        Frame::none()
            .fill(BG_SUBCARD)
            .stroke(Stroke::new(1.0_f32, ACCENT_CYAN.linear_multiply(0.75)))
            .inner_margin(Margin::symmetric(16.0, 12.0))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Review Active Speaker Setup")
                                .size(13.5)
                                .strong()
                                .color(ACCENT_CYAN),
                        );
                        let ready_cnt = preview_rows.len();
                        let sub = if ready_cnt > 0 {
                            format!("{ready_cnt} available speaker(s) synchronized from a shared master clock · adjust roles anytime in Speakers & Sync")
                        } else {
                            "Built-in PC speakers remain active until an external speaker is selected".to_string()
                        };
                        ui.label(RichText::new(sub).size(11.5).color(TEXT_MUTED));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary_save_button(ui, "Save & Test Sync", true) {
                            self.show_review_card = false;
                            act = Some(SetupAction::SaveAndGoToTestSync);
                        }
                        ui.add_space(6.0);
                        if micro_button(
                            ui,
                            "review_edit_btn",
                            "Adjust Devices",
                            false,
                            TEXT_PRIMARY,
                            "Return to device cards to select or test devices",
                        ) {
                            self.show_review_card = false;
                        }
                        if self.allow_cancel {
                            ui.add_space(6.0);
                            if micro_button(
                                ui,
                                "review_cancel_btn",
                                "Cancel",
                                false,
                                TEXT_MUTED,
                                "Discard setup changes and return to the app",
                            ) {
                                self.show_review_card = false;
                                act = Some(SetupAction::CancelReconfigure);
                            }
                        }
                    });
                });

                ui.add_space(8.0);
                if preview_rows.is_empty() {
                    empty_state_box(ui, "No external wired or Bluetooth speakers selected — built-in speakers remain available.");
                } else {
                    ScrollArea::vertical()
                        .id_salt("review_picks_scroll")
                        .max_height(110.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for row in &preview_rows {
                                Frame::none()
                                    .fill(ROW_BG_IDLE)
                                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                    .inner_margin(Margin::symmetric(10.0, 5.5))
                                    .rounding(Rounding::same(7.0))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(&row.device_name)
                                                    .size(12.0)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                            let st_txt = if row.is_bluetooth {
                                                "Bluetooth · Audio Ready"
                                            } else {
                                                "Wired / Built-in · Audio Ready"
                                            };
                                            ui.label(
                                                RichText::new(st_txt)
                                                    .size(11.0)
                                                    .color(TEAL_SUBTLE),
                                            );
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                let delay_txt = if row.applied_delay_ms <= 0.1 {
                                                    format!("~{:.1} ms path · Reference", row.path_latency_ms)
                                                } else {
                                                    format!(
                                                        "~{:.1} ms path · +{:.1} ms sync",
                                                        row.path_latency_ms, row.applied_delay_ms
                                                    )
                                                };
                                                ui.label(
                                                    RichText::new(delay_txt)
                                                        .size(11.0)
                                                        .family(FontFamily::Monospace)
                                                        .color(TEXT_MUTED),
                                                );
                                            });
                                        });
                                    });
                                ui.add_space(4.0);
                            }
                        });
                }
            });
        act
    }

    fn render_bottom_bar(&mut self, ui: &mut Ui, _time_s: f32) -> Option<SetupAction> {
        let mut out_action = None;
        studio_elevated_frame(false, false, 0.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let ready = self.can_save();
                    ui.add_enabled_ui(ready, |ui| {
                        let btn_lbl = if self.show_review_card {
                            "Approve & Open Mixer"
                        } else {
                            "Save & Continue"
                        };
                        if primary_save_button(ui, btn_lbl, ready) {
                            if self.show_review_card {
                                self.show_review_card = false;
                                out_action = Some(SetupAction::SaveAndContinue);
                            } else {
                                self.show_review_card = true;
                            }
                        }
                    });
                    if ready {
                        ui.add_space(4.0);
                        if micro_button(
                            ui,
                            "next_test_sync_btn",
                            "Save & Test Sync",
                            false,
                            ACCENT_CYAN,
                            "Save configuration and open Test & Sync Audio",
                        ) {
                            self.show_review_card = false;
                            out_action = Some(SetupAction::SaveAndGoToTestSync);
                        }
                    }
                    if self.allow_cancel {
                        ui.add_space(6.0);
                        let (sep_r, _) =
                            ui.allocate_exact_size(Vec2::new(1.0, 22.0), Sense::hover());
                        ui.painter().line_segment(
                            [sep_r.center_top(), sep_r.center_bottom()],
                            Stroke::new(1.0_f32, CARD_BORDER_CRISP),
                        );
                        ui.add_space(6.0);
                        if micro_button(
                            ui,
                            "back_to_app_btn",
                            "Back to App",
                            false,
                            TEXT_MUTED,
                            "Return to CenterStage Audio without saving changes",
                        ) {
                            self.show_review_card = false;
                            out_action = Some(SetupAction::CancelReconfigure);
                        }
                    }
                });
            });
        });
        out_action
    }
}

// =============================================================================
// ANIMATION & STUDIO VISUAL PRIMITIVES
// =============================================================================

fn detect_reduced_motion() -> bool {
    unsafe {
        let mut enabled = BOOL(1);
        if SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut BOOL as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            !enabled.as_bool()
        } else {
            false
        }
    }
}

fn stagger_anim(opened_at: Instant, delay_ms: u64, dur_ms: u64, reduced_motion: bool) -> (f32, f32) {
    if reduced_motion {
        return (1.0, 0.0);
    }
    let elapsed_ms = opened_at.elapsed().as_secs_f32() * 1000.0;
    let raw = ((elapsed_ms - delay_ms as f32) / (dur_ms.max(1) as f32)).clamp(0.0, 1.0);
    let ease = 1.0 - (1.0 - raw).powi(3);
    (ease, (1.0 - ease) * 10.0)
}

fn render_stagger_wrapper(ui: &mut Ui, alpha: f32, y_slide: f32, add: impl FnOnce(&mut Ui)) {
    if y_slide > 0.1 {
        ui.add_space(y_slide);
    }
    ui.scope(|ui| {
        ui.multiply_opacity(alpha);
        add(ui);
    });
}

fn glow_factor(until: Option<Instant>, reduced_motion: bool) -> f32 {
    if reduced_motion {
        return 0.0;
    }
    match until {
        Some(end) => {
            let now = Instant::now();
            if now >= end {
                0.0
            } else {
                let rem = (end - now).as_secs_f32() / 0.65;
                (rem * std::f32::consts::PI).sin().max(0.0)
            }
        }
        None => 0.0,
    }
}

fn studio_elevated_frame(scanning: bool, tone_active: bool, glow_t: f32) -> Frame {
    let border = if scanning {
        ACCENT_AMBER.linear_multiply(0.70)
    } else if tone_active {
        ACCENT_CYAN.linear_multiply(0.85)
    } else if glow_t > 0.01 {
        lerp_color(CARD_BORDER_CRISP, ACCENT_CYAN, glow_t * 0.75)
    } else {
        CARD_BORDER_CRISP
    };

    Frame::none()
        .fill(CARD_BG_LAYERED)
        .stroke(Stroke::new(1.0_f32, border))
        .inner_margin(Margin::same(16.0))
        .rounding(Rounding::same(14.0))
        .shadow(Shadow {
            offset: Vec2::new(0.0, 10.0),
            blur: 24.0,
            spread: 0.0,
            color: Color32::from_black_alpha(105),
        })
}

fn paint_card_shimmer(p: &egui::Painter, rect: Rect, time_s: f32) {
    let phase = (time_s * 1.15) % 1.4 - 0.2;
    let band_w = rect.width() * 0.36;
    let cx = rect.left() + phase * rect.width();
    let clipped = p.with_clip_rect(rect);
    for i in 0..8 {
        let t = (i as f32) / 7.0;
        let x0 = cx - band_w * 0.5 + t * band_w;
        let strip = Rect::from_min_max(
            Pos2::new(x0, rect.top() + 1.0),
            Pos2::new(x0 + band_w / 7.0 + 1.0, rect.bottom() - 1.0),
        );
        let bell = (t * std::f32::consts::PI).sin();
        let alpha = (bell * 18.0).round() as u8;
        clipped.rect_filled(
            strip,
            Rounding::ZERO,
            Color32::from_rgba_unmultiplied(234, 200, 158, alpha),
        );
    }
}

fn card_header_animated(
    ui: &mut Ui,
    title: &str,
    status: ScanStatus,
    selected_count: Option<usize>,
    time_s: f32,
    glow_t: f32,
    reduced_motion: bool,
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        ui.add(
            Label::new(
                RichText::new(title)
                    .size(15.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            )
            .wrap(),
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            let base_col = status.color();
            let pulse = if status == ScanStatus::Scanning && !reduced_motion {
                0.55 + 0.45 * (time_s * 6.0).sin()
            } else {
                1.0
            };
            let pill_col = base_col.linear_multiply(pulse);
            let badge_resp = Frame::none()
                .fill(BG_WELL)
                .stroke(Stroke::new(
                    1.0_f32,
                    if glow_t > 0.01 {
                        ACCENT_CYAN
                    } else {
                        pill_col.linear_multiply(0.75)
                    },
                ))
                .inner_margin(Margin::symmetric(8.0, 3.0))
                .rounding(Rounding::same(99.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let (dr, _) = ui.allocate_exact_size(Vec2::new(7.0, 7.0), Sense::hover());
                        ui.painter().circle_filled(dr.center(), 3.2_f32, pill_col);
                        ui.label(RichText::new(status.label()).size(10.8).strong().color(pill_col));
                    });
                });

            if glow_t > 0.01 {
                ui.painter().rect_stroke(
                    badge_resp.response.rect.expand(2.5),
                    Rounding::same(99.0),
                    Stroke::new(2.0_f32, ACCENT_CYAN.linear_multiply(glow_t * 0.55)),
                );
            }

            if let Some(cnt) = selected_count {
                let sel_col = if cnt > 0 { ACCENT_CYAN } else { TEXT_MUTED };
                let sel_bg = if cnt > 0 {
                    Color32::from_rgba_unmultiplied(234, 200, 158, 26)
                } else {
                    BG_WELL
                };
                Frame::none()
                    .fill(sel_bg)
                    .stroke(Stroke::new(1.0_f32, sel_col.linear_multiply(0.65)))
                    .inner_margin(Margin::symmetric(8.0, 3.0))
                    .rounding(Rounding::same(99.0))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{cnt} selected"))
                                .size(10.6)
                                .strong()
                                .color(sel_col),
                        );
                    });
            }
        });
    });
}

fn setup_toggle_switch(
    ui: &mut Ui,
    id_salt: &str,
    on: bool,
    accent: Color32,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(36.0, 20.0), Sense::click());
    let t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), on, 0.14);
    let track_col = lerp_color(BG_CONTROL, accent, t);
    ui.painter()
        .rect_filled(rect, Rounding::same(10.0), track_col);
    ui.painter().rect_stroke(
        rect,
        Rounding::same(10.0),
        Stroke::new(1.0_f32, lerp_color(CARD_BORDER_CRISP, accent, t)),
    );
    let knob_x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
    ui.painter()
        .circle_filled(Pos2::new(knob_x, rect.center().y), 7.2, BG_APP);
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn refresh_action_button(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    spinning: bool,
    time_s: f32,
    reduced_motion: bool,
    tooltip: &str,
) -> bool {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), TEXT_PRIMARY);
    let w = 20.0 + galley.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), resp.hovered(), 0.14);
    let press_offset = if resp.is_pointer_button_down_on() && !reduced_motion {
        1.0
    } else {
        0.0
    };
    let draw_rect = rect.translate(Vec2::new(0.0, press_offset));

    let fill = if spinning {
        Color32::from_rgb(42, 34, 25)
    } else {
        lerp_color(BG_CONTROL, ROW_BG_HOVER, hover_t)
    };
    let border = if spinning {
        ACCENT_CYAN
    } else {
        lerp_color(CARD_BORDER_CRISP, ACCENT_CYAN, hover_t * 0.85)
    };
    ui.painter().rect_filled(draw_rect, Rounding::same(8.0), fill);
    ui.painter()
        .rect_stroke(draw_rect, Rounding::same(8.0), Stroke::new(1.0_f32, border));

    let icon_center = Pos2::new(draw_rect.left() + 17.0, draw_rect.center().y);
    let angle = if spinning && !reduced_motion {
        time_s * 6.5
    } else {
        0.0
    };
    draw_rotating_refresh_icon(
        ui.painter(),
        icon_center,
        5.5,
        angle,
        if spinning || resp.hovered() {
            ACCENT_CYAN
        } else {
            TEXT_PRIMARY
        },
    );
    ui.painter().galley(
        Pos2::new(
            draw_rect.left() + 29.0,
            draw_rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        TEXT_PRIMARY,
    );
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn draw_rotating_refresh_icon(
    p: &egui::Painter,
    center: Pos2,
    radius: f32,
    angle_rad: f32,
    col: Color32,
) {
    let mut arc_pts = Vec::with_capacity(14);
    let steps = 12;
    let span = TAU * 0.72;
    for i in 0..=steps {
        let a = angle_rad + (i as f32 / steps as f32) * span;
        arc_pts.push(Pos2::new(
            center.x + radius * a.cos(),
            center.y + radius * a.sin(),
        ));
    }
    p.add(Shape::line(arc_pts, Stroke::new(1.6_f32, col)));

    let head_a = angle_rad + span;
    let tip = Pos2::new(
        center.x + radius * head_a.cos(),
        center.y + radius * head_a.sin(),
    );
    let back_a1 = head_a - 0.55;
    let back_a2 = head_a + 0.15;
    p.line_segment(
        [
            tip,
            Pos2::new(
                center.x + (radius - 2.6) * back_a1.cos(),
                center.y + (radius - 2.6) * back_a1.sin(),
            ),
        ],
        Stroke::new(1.5_f32, col),
    );
    p.line_segment(
        [
            tip,
            Pos2::new(
                center.x + (radius + 2.4) * back_a2.cos(),
                center.y + (radius + 2.4) * back_a2.sin(),
            ),
        ],
        Stroke::new(1.5_f32, col),
    );
}

fn row_test_tone_button(
    ui: &mut Ui,
    id_salt: &str,
    playing: bool,
    time_s: f32,
    reduced_motion: bool,
    tooltip: &str,
) -> bool {
    let label = if playing { "Stop" } else { "Test" };
    let text_col = if playing { BG_APP } else { TEXT_PRIMARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(11.2), text_col);
    let w = 18.0 + galley.size().x + 16.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), resp.hovered(), 0.14);

    let fill = if playing {
        ACCENT_CYAN
    } else {
        lerp_color(BG_CONTROL, ROW_BG_HOVER, hover_t)
    };
    let border = if playing {
        ACCENT_CYAN
    } else {
        lerp_color(CARD_BORDER_CRISP, ACCENT_CYAN, hover_t * 0.85)
    };
    ui.painter().rect_filled(rect, Rounding::same(6.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, border));

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 13.0, rect.center().y),
        Vec2::new(11.0, 10.0),
    );
    if playing {
        let phases = [0.0_f32, 1.4, 2.7, 0.8];
        let speeds = [10.5_f32, 14.0, 11.8, 13.2];
        for i in 0..4 {
            let amp = if reduced_motion {
                0.65
            } else {
                0.28 + 0.72 * (time_s * speeds[i] + phases[i]).sin().abs()
            };
            let bh = icon_rect.height() * amp;
            let bx = icon_rect.left() + (i as f32) * 2.8;
            let bar = Rect::from_min_max(
                Pos2::new(bx, icon_rect.bottom() - bh),
                Pos2::new(bx + 1.8, icon_rect.bottom()),
            );
            ui.painter().rect_filled(bar, Rounding::same(1.0), BG_APP);
        }
    } else {
        let c = icon_rect.center();
        let rad = 4.2_f32;
        let tri = vec![
            Pos2::new(c.x - rad * 0.45, c.y - rad * 0.75),
            Pos2::new(c.x + rad * 0.75, c.y),
            Pos2::new(c.x - rad * 0.45, c.y + rad * 0.75),
        ];
        ui.painter()
            .add(Shape::convex_polygon(tri, ACCENT_CYAN, Stroke::NONE));
    }

    ui.painter().galley(
        Pos2::new(
            rect.left() + 23.0,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        text_col,
    );
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn micro_button(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    active: bool,
    accent: Color32,
    tooltip: &str,
) -> bool {
    let text_col = if active { BG_APP } else { TEXT_PRIMARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), text_col);
    let w = galley.size().x + 24.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), resp.hovered(), 0.14);
    let fill = if active {
        accent
    } else {
        lerp_color(BG_CONTROL, ROW_BG_HOVER, hover_t)
    };
    let border = if active {
        accent
    } else {
        lerp_color(CARD_BORDER_CRISP, accent, hover_t * 0.8)
    };
    ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, border));
    ui.painter().galley(
        Pos2::new(rect.center().x - galley.size().x * 0.5, rect.center().y - galley.size().y * 0.5),
        galley,
        text_col,
    );
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn primary_save_button(ui: &mut Ui, label: &str, enabled: bool) -> bool {
    let fg = ON_PRIMARY;
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), fg);
    let w = galley.size().x + 28.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_with_time(Id::new("setup_save_btn"), enabled && resp.hovered(), 0.14);
    let base = if enabled { ACCENT_CYAN } else { TEXT_DIM };
    let fill = lerp_color(base, Color32::from_rgb(248, 218, 178), hover_t * 0.65);
    if enabled && hover_t > 0.01 {
        ui.painter().rect_stroke(
            rect.expand(1.5),
            Rounding::same(99.0),
            Stroke::new(1.5_f32, ACCENT_CYAN.linear_multiply(hover_t * 0.45)),
        );
    }
    ui.painter().rect_filled(rect, Rounding::same(99.0), fill);
    ui.painter().galley(
        Pos2::new(rect.center().x - galley.size().x * 0.5, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    } else {
        false
    }
}

/// Clean 2-line or non-crowding metadata well so OS & Version never crowds its label.
fn info_well_row(ui: &mut Ui, label: &str, val: &str) {
    Frame::none()
        .fill(ROW_BG_IDLE)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::symmetric(12.0, 8.0))
        .rounding(Rounding::same(9.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(label).size(10.5).color(TEXT_MUTED));
                ui.add(
                    Label::new(
                        RichText::new(val)
                            .size(12.5)
                            .strong()
                            .family(FontFamily::Monospace)
                            .color(TEXT_PRIMARY),
                    )
                    .wrap(),
                );
            });
        });
}

fn notice_pill(ui: &mut Ui, msg: &str, accent: Color32) {
    Frame::none()
        .fill(Color32::from_rgb(38, 28, 16))
        .stroke(Stroke::new(1.0_f32, accent.linear_multiply(0.65)))
        .inner_margin(Margin::symmetric(10.0, 6.0))
        .rounding(Rounding::same(8.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(Label::new(RichText::new(msg).size(11.5).color(accent)).wrap());
        });
}

fn empty_state_box(ui: &mut Ui, msg: &str) {
    Frame::none()
        .fill(ROW_BG_IDLE)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::same(14.0))
        .rounding(Rounding::same(10.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(Label::new(RichText::new(msg).size(12.0).color(TEXT_MUTED)).wrap());
        });
}

#[derive(Clone, Copy)]
enum BadgeTone {
    Cyan,
    Amber,
    #[allow(dead_code)]
    Slate,
}

#[derive(Default)]
struct BtRecoveryResult {
    show_enable: bool,
    enable_clicked: bool,
    recheck_clicked: bool,
    sound_settings_clicked: bool,
}

fn compact_inline_btn(ui: &mut Ui, id_salt: &str, label: &str, tint: Color32) -> bool {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(10.6), tint);
    let w = galley.size().x + 14.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), Sense::click());
    let hov = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), resp.hovered(), 0.12);
    let fill = lerp_color(BG_CONTROL, tint.linear_multiply(0.22), hov);
    let border = lerp_color(tint.linear_multiply(0.45), tint, hov);
    ui.painter().rect_filled(rect, Rounding::same(5.5), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(5.5), Stroke::new(1.0_f32, border));
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        tint,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn format_bt_diag_summary(dev: &BluetoothDeviceEntry) -> String {
    let ep_str = if dev.diag_endpoint_name.is_empty() {
        "Endpoint: None detected".to_string()
    } else {
        format!("Endpoint: {}", dev.diag_endpoint_name)
    };
    let prof_str = if dev.diag_profile.is_empty() {
        "Profile: None active".to_string()
    } else {
        format!("Profile: {}", dev.diag_profile)
    };
    let fmt_str = if dev.diag_sample_rate > 0 {
        format!("{} Hz · {} ch", dev.diag_sample_rate, dev.diag_channels.max(1))
    } else {
        "—".to_string()
    };
    let state_str = if dev.diag_state.is_empty() {
        "No WASAPI endpoint"
    } else {
        dev.diag_state.as_str()
    };
    if dev.mac_address.is_empty() {
        format!("{ep_str}  |  {prof_str}  |  {fmt_str}  |  State: {state_str}")
    } else {
        format!(
            "{ep_str}  |  {prof_str}  |  {fmt_str}  |  State: {state_str}  |  MAC: {}",
            dev.mac_address
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn studio_multi_device_row(
    ui: &mut Ui,
    id_salt: &str,
    name: &str,
    subtitle: &str,
    chip_label: &str,
    badge_tone: BadgeTone,
    selected: bool,
    audio_ready: bool,
    playing_tone: bool,
    standby_note: Option<&str>,
    diag_opt: Option<(bool, &str, &mut bool)>,
    enabling_stream: bool,
    recovery_opt: Option<&mut BtRecoveryResult>,
    gain_opt: Option<(&mut f64, &mut bool)>,
    test_clicked: &mut bool,
    accent: Color32,
    time_s: f32,
    reduced_motion: bool,
) -> bool {
    let sel_t = ui
        .ctx()
        .animate_bool_with_time(Id::new((id_salt, "sel")), selected, 0.16);
    let hover_id = Id::new((id_salt, "hov"));
    let prev_hover = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(hover_id).unwrap_or(false));
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(hover_id, prev_hover, 0.12);

    let fill = lerp_color(
        lerp_color(ROW_BG_IDLE, ROW_BG_HOVER, hov_t),
        ROW_BG_SELECTED,
        sel_t,
    );
    let border = lerp_color(lerp_color(BORDER_LINE, CARD_BORDER_CRISP, hov_t), accent, sel_t);

    let (badge_bg, badge_border, badge_text) = match badge_tone {
        BadgeTone::Cyan => (
            Color32::from_rgb(24, 40, 32),
            STATUS_SUCCESS,
            Color32::from_rgb(167, 243, 208),
        ),
        BadgeTone::Amber => (
            Color32::from_rgb(48, 32, 16),
            ACCENT_AMBER,
            Color32::from_rgb(245, 220, 178),
        ),
        BadgeTone::Slate => (
            BG_WELL,
            BORDER_LINE,
            TEXT_MUTED,
        ),
    };

    let mut header_rect = Rect::NOTHING;
    let frame_resp = Frame::none()
        .fill(fill)
        .stroke(Stroke::new(1.0 + 0.5 * sel_t, border))
        .inner_margin(Margin::symmetric(10.0, 8.0))
        .rounding(Rounding::same(10.0))
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0).max(160.0));
            let hdr_resp = ui.horizontal(|ui| {
                ui.set_min_width((ui.available_width() - 2.0).max(140.0));
                let (rr, _) = ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::hover());
                if playing_tone && !reduced_motion {
                    let wave = (time_s * 3.0).fract();
                    let wave_alpha = ((1.0 - wave) * 140.0) as u8;
                    ui.painter().circle_stroke(
                        rr.center(),
                        7.5 + wave * 5.0,
                        Stroke::new(
                            1.4_f32,
                            Color32::from_rgba_unmultiplied(234, 200, 158, wave_alpha),
                        ),
                    );
                }

                // Multi-select checkbox (animated fill + crisp checkmark)
                let box_rect = Rect::from_center_size(rr.center(), Vec2::new(14.0, 14.0));
                if sel_t > 0.02 {
                    ui.painter().rect_filled(
                        box_rect,
                        Rounding::same(3.5),
                        accent.linear_multiply(sel_t),
                    );
                }
                ui.painter().rect_stroke(
                    box_rect,
                    Rounding::same(3.5),
                    Stroke::new(1.4_f32, lerp_color(TEXT_DIM, accent, sel_t)),
                );
                if sel_t > 0.25 {
                    let c = box_rect.center();
                    let ck_col = ON_PRIMARY.linear_multiply(sel_t);
                    ui.painter().line_segment(
                        [Pos2::new(c.x - 3.6, c.y + 0.3), Pos2::new(c.x - 1.0, c.y + 3.0)],
                        Stroke::new(1.9_f32, ck_col),
                    );
                    ui.painter().line_segment(
                        [Pos2::new(c.x - 1.0, c.y + 3.0), Pos2::new(c.x + 3.8, c.y - 2.8)],
                        Stroke::new(1.9_f32, ck_col),
                    );
                }

                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.5;
                    ui.add(Label::new(RichText::new(name).size(12.2).strong().color(TEXT_PRIMARY)).wrap());
                    let sub_col = match badge_tone {
                        BadgeTone::Cyan => STATUS_SUCCESS,
                        BadgeTone::Amber => ACCENT_AMBER,
                        BadgeTone::Slate => TEXT_MUTED,
                    };
                    ui.add(Label::new(RichText::new(subtitle).size(10.8).color(sub_col)).wrap());
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    Frame::none()
                        .fill(badge_bg)
                        .stroke(Stroke::new(1.0_f32, badge_border))
                        .inner_margin(Margin::symmetric(8.0, 2.5))
                        .rounding(Rounding::same(6.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(chip_label)
                                    .size(10.2)
                                    .strong()
                                    .color(badge_text),
                            );
                        });
                });
            });
            header_rect = hdr_resp.response.rect;

            if selected {
                ui.add_space(6.0);
                if audio_ready {
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        if let Some((gain_db, g_changed)) = gain_opt {
                            ui.label(RichText::new("Volume").size(10.5).color(TEXT_MUTED));
                            let mut gdb = *gain_db as f32;
                            ui.scope(|ui| {
                                ui.visuals_mut().widgets.inactive.bg_fill = BG_CONTROL;
                                ui.visuals_mut().widgets.hovered.bg_fill = ROW_BG_HOVER;
                                ui.visuals_mut().selection.bg_fill = accent;
                                ui.spacing_mut().slider_width = (ui.available_width() - 150.0).clamp(64.0, 150.0);
                                let sl = ui.add(
                                    egui::Slider::new(&mut gdb, -24.0..=12.0).show_value(false),
                                );
                                if sl.changed() {
                                    *gain_db = gdb as f64;
                                    *g_changed = true;
                                }
                            });
                            ui.label(
                                RichText::new(format!("{:+.1} dB", *gain_db))
                                    .size(10.2)
                                    .family(FontFamily::Monospace)
                                    .color(TEXT_MUTED),
                            );
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if row_test_tone_button(
                                ui,
                                &format!("{id_salt}_test"),
                                playing_tone,
                                time_s,
                                reduced_motion,
                                "Play a short verification tone strictly on this physical speaker",
                            ) {
                                *test_clicked = true;
                            }
                        });
                    });
                } else if let Some(note) = standby_note {
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        ui.add(Label::new(RichText::new(note).size(10.6).color(ACCENT_AMBER)).wrap());
                    });
                }
            }

            if audio_ready && standby_note.is_some() && recovery_opt.is_some() {
                if let Some(note) = standby_note {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        ui.add(Label::new(RichText::new(note).size(10.6).color(ACCENT_AMBER)).wrap());
                    });
                }
            }

            if let Some(rec) = recovery_opt {
                ui.add_space(5.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(20.0);
                    if rec.show_enable {
                        let en_lbl = if enabling_stream {
                            "Enabling..."
                        } else {
                            "Enable Audio Stream"
                        };
                        if compact_inline_btn(ui, &format!("{id_salt}_en_bt"), en_lbl, ACCENT_CYAN) {
                            rec.enable_clicked = true;
                        }
                    }
                    if compact_inline_btn(ui, &format!("{id_salt}_rechk"), "Recheck", TEAL_SUBTLE) {
                        rec.recheck_clicked = true;
                    }
                    if compact_inline_btn(
                        ui,
                        &format!("{id_salt}_snd_set"),
                        "Open Sound Settings",
                        TEXT_PRIMARY,
                    ) {
                        rec.sound_settings_clicked = true;
                    }
                });
            }

            if let Some((expanded, diag_line, toggled)) = diag_opt {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    let arrow = if expanded { "v" } else { ">" };
                    let link_resp = ui
                        .add(
                            Label::new(
                                RichText::new(format!("{arrow} Audio Diagnostics"))
                                    .size(10.4)
                                    .color(TEXT_MUTED),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if link_resp.clicked() {
                        *toggled = true;
                    }
                });
                if expanded {
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        Frame::none()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                            .inner_margin(Margin::symmetric(8.0, 4.0))
                            .rounding(Rounding::same(5.0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.add(
                                    Label::new(
                                        RichText::new(diag_line)
                                            .size(10.2)
                                            .family(FontFamily::Monospace)
                                            .color(TEXT_MUTED),
                                    )
                                    .wrap(),
                                );
                            });
                    });
                }
            }
        });

    let full_rect = frame_resp.response.rect;
    if sel_t > 0.05 {
        ui.painter().rect_stroke(
            full_rect.expand(1.0),
            Rounding::same(11.0),
            Stroke::new(1.5_f32, accent.linear_multiply(sel_t * 0.28)),
        );
    }

    let hdr_resp = ui
        .interact(header_rect, Id::new((id_salt, "hdr_click")), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let is_hov = hdr_resp.hovered();
    ui.ctx().data_mut(|d| d.insert_temp(hover_id, is_hov));
    hdr_resp.clicked()
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((x as f32) + ((y as f32) - (x as f32)) * t).round().clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

// =============================================================================
// WINDOWS NATIVE DETECTION LOGIC (STRICTLY SCOPED TO 3 CATEGORIES)
// =============================================================================

pub fn detect_laptop_details() -> LaptopDetails {
    let raw_mfg = read_hklm_string(r"HARDWARE\DESCRIPTION\System\BIOS", "SystemManufacturer");
    let manufacturer = sanitize_oem_string(&raw_mfg);

    let raw_prod = read_hklm_string(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "ProductName",
    );
    let display_ver = read_hklm_string(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "DisplayVersion",
    );
    let build_str = {
        let b = read_hklm_string(
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "CurrentBuildNumber",
        );
        if b.is_empty() {
            read_hklm_string(
                r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                "CurrentBuild",
            )
        } else {
            b
        }
    };

    let os_name = normalize_windows_os_name(&raw_prod, &build_str);
    let os_version = format_os_summary(&os_name, &display_ver, &build_str);
    let architecture = std::env::consts::ARCH.to_string();

    let (status, message) = if !manufacturer.is_empty() || !os_version.is_empty() {
        (
            Some(ScanStatus::Detected),
            "System metadata verified natively from Windows firmware & OS.".to_string(),
        )
    } else {
        (
            Some(ScanStatus::NoDevicesFound),
            "Platform metadata is hidden or unavailable on this system.".to_string(),
        )
    };

    LaptopDetails {
        manufacturer,
        os_name,
        os_version,
        architecture,
        status,
        message,
    }
}

pub fn sanitize_oem_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let placeholders = [
        "default string",
        "to be filled by o.e.m.",
        "to be filled by oem",
        "system product name",
        "system manufacturer",
        "system version",
        "not specified",
        "not applicable",
        "invalid",
        "none",
        "unknown",
        "sku",
        "o.e.m.",
    ];
    if placeholders.iter().any(|p| lower == *p) {
        String::new()
    } else {
        trimmed.to_string()
    }
}

pub fn normalize_windows_os_name(product_name: &str, build_str: &str) -> String {
    let base = if product_name.trim().is_empty() {
        "Windows".to_string()
    } else {
        product_name.trim().to_string()
    };
    let build_num: u32 = build_str.trim().parse().unwrap_or(0);
    if build_num >= 22000 && base.starts_with("Windows 10") {
        base.replacen("Windows 10", "Windows 11", 1)
    } else {
        base
    }
}

fn format_os_summary(os_name: &str, display_ver: &str, build: &str) -> String {
    let mut parts = vec![os_name.to_string()];
    if !display_ver.is_empty() {
        parts.push(display_ver.to_string());
    }
    if !build.is_empty() {
        parts.push(format!("Build {build}"));
    }
    parts.join(" · ")
}

fn read_hklm_string(subkey: &str, value_name: &str) -> String {
    let subkey_w = to_wide(subkey);
    let value_w = to_wide(value_name);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return String::new();
        }

        let mut val_type = REG_VALUE_TYPE(0);
        let mut byte_len = 0u32;
        let query_res = RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        );
        if query_res != ERROR_SUCCESS || byte_len == 0 || (val_type != REG_SZ && val_type != REG_EXPAND_SZ) {
            let _ = RegCloseKey(hkey);
            return String::new();
        }

        let mut buf = vec![0u16; (byte_len as usize / 2) + 2];
        let mut actual_len = (buf.len() * 2) as u32;
        let read_res = RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut actual_len),
        );
        let _ = RegCloseKey(hkey);
        if read_res != ERROR_SUCCESS {
            return String::new();
        }

        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end]).trim().to_string()
    }
}

pub fn detect_builtin_laptop_speaker(devices: &[AudioDeviceInfo]) -> Option<BuiltinLaptopSpeaker> {
    let best = devices
        .iter()
        .filter(|d| {
            d.flow == "render"
                && d.is_active()
                && !d.is_bluetooth
                && !is_virtual_audio_name(&d.name.to_ascii_lowercase())
                && classify_wired_kind(d).is_none()
        })
        .max_by_key(|d| {
            let low = d.name.to_ascii_lowercase();
            let lap_score = if d.is_laptop_hint {
                2u8
            } else if low.contains("speaker") || low.contains("internal") || low.contains("realtek") {
                1u8
            } else {
                0u8
            };
            (lap_score, d.is_default as u8)
        })
        .filter(|d| d.is_laptop_hint || d.name.to_ascii_lowercase().contains("speaker"))?;

    Some(BuiltinLaptopSpeaker {
        device_id: best.id.clone(),
        name: best.name.clone(),
    })
}

#[cfg(test)]
pub fn filter_wired_outputs(
    devices: &[AudioDeviceInfo],
    known_bt_names_lower: &[String],
) -> Vec<WiredOutputDevice> {
    filter_wired_outputs_with_macs(devices, known_bt_names_lower, &[])
}

pub fn filter_wired_outputs_with_macs(
    devices: &[AudioDeviceInfo],
    known_bt_names_lower: &[String],
    known_bt_macs_upper: &[String],
) -> Vec<WiredOutputDevice> {
    let mut out = Vec::new();
    for d in devices {
        if d.flow != "render" || !d.is_active() {
            continue;
        }
        let lower = d.name.to_ascii_lowercase();
        if is_virtual_audio_name(&lower) {
            continue;
        }
        let inst_up = d.instance_id.to_ascii_uppercase();
        if d.is_bluetooth
            || d.is_mobile
            || crate::models::is_mobile_device_id(&d.id)
            || inst_up.contains("BTHENUM")
            || inst_up.contains("BTHHFENUM")
            || inst_up.contains("BTHLE")
            || (!d.bt_mac.is_empty()
                && known_bt_macs_upper
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(&d.bt_mac)))
            || known_bt_names_lower.iter().any(|bt| names_match(&lower, bt))
        {
            continue;
        }
        if let Some((kind_label, short_chip)) = classify_wired_kind(d) {
            out.push(WiredOutputDevice {
                id: d.id.clone(),
                name: d.name.clone(),
                kind_label: kind_label.to_string(),
                short_chip: short_chip.to_string(),
                channels: d.channels,
                sample_rate: d.sample_rate,
                is_default: d.is_default,
            });
        }
    }
    out
}

pub fn classify_wired_kind(d: &AudioDeviceInfo) -> Option<(&'static str, &'static str)> {
    let lower = d.name.to_ascii_lowercase();
    if lower.contains("usb") || lower.contains("dac") {
        return Some(("USB Audio / DAC", "USB"));
    }
    if lower.contains("hdmi")
        || lower.contains("displayport")
        || lower.contains("nvidia")
        || lower.contains("amd high")
        || lower.contains("intel(r) display")
    {
        return Some(("HDMI / DisplayPort", "HDMI"));
    }
    if lower.contains("spdif") || lower.contains("s/pdif") || lower.contains("optical") || lower.contains("toslink") {
        return Some(("S/PDIF / Optical", "S/PDIF"));
    }
    if lower.contains("line out") {
        return Some(("Line Out", "Line"));
    }
    if d.is_external_hint
        || lower.contains("headphone")
        || lower.contains("earpod")
        || lower.contains("3.5")
        || lower.contains("jack")
        || lower.contains("aux")
    {
        return Some(("3.5mm / Headphones", "3.5mm"));
    }
    None
}

fn strip_wrapper_and_bt_suffix(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = if let (Some(l), Some(r)) = (trimmed.find('('), trimmed.rfind(')')) {
        if r > l + 1 {
            &trimmed[l + 1..r]
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let mut low = inner.trim().to_ascii_lowercase();
    for suffix in [
        " hands-free ag audio",
        " hands-free",
        " stereo",
        " a2dp",
        " avrcp",
        " audio",
    ] {
        if low.ends_with(suffix) && low.len() > suffix.len() + 1 {
            low = low[..low.len() - suffix.len()].trim().to_string();
        }
    }
    low
}

fn normalized_bt_match(ep_name: &str, ep_iface: &str, bt_name: &str) -> bool {
    let norm_bt = strip_wrapper_and_bt_suffix(bt_name);
    if norm_bt.is_empty() {
        return false;
    }
    if !ep_iface.trim().is_empty() {
        let ni = strip_wrapper_and_bt_suffix(ep_iface);
        if ni == norm_bt || names_match(&ni, &norm_bt) {
            return true;
        }
    }
    let ne = strip_wrapper_and_bt_suffix(ep_name);
    ne == norm_bt || names_match(&ne, &norm_bt)
}

fn is_hfp_endpoint(ep: &AudioDeviceInfo) -> bool {
    let inst = ep.instance_id.to_ascii_uppercase();
    let lower = ep.name.to_ascii_lowercase();
    let prof = ep.bt_profile.to_ascii_lowercase();
    prof.contains("hfp")
        || prof.contains("hands-free")
        || inst.contains("BTHHFENUM")
        || inst.contains("BTHHFPAUDIO")
        || lower.contains("hands-free")
}

/// Hardware-first matching of a Bluetooth device against ALL Windows WASAPI render endpoints
/// (Active, Disabled, Unplugged), preferring A2DP Stereo over HFP Hands-Free.
pub fn apply_wasapi_match(bt: &mut BluetoothDeviceEntry, endpoints: &[AudioDeviceInfo]) {
    let render_eps: Vec<&AudioDeviceInfo> = endpoints
        .iter()
        .filter(|d| d.flow == "render" && !is_virtual_audio_name(&d.name.to_ascii_lowercase()))
        .collect();

    let mut matched: Vec<&AudioDeviceInfo> = Vec::new();
    for ep in &render_eps {
        let ctr_hit = !bt.container_id.is_empty()
            && !ep.container_id.is_empty()
            && ep.container_id.eq_ignore_ascii_case(&bt.container_id);
        let mac_hit = !bt.mac_address.is_empty()
            && !ep.bt_mac.is_empty()
            && ep.bt_mac.eq_ignore_ascii_case(&bt.mac_address);
        if ctr_hit || mac_hit {
            matched.push(*ep);
        }
    }

    if matched.is_empty() {
        for ep in &render_eps {
            let allow_by_flag = ep.is_bluetooth
                || (bt.mac_address.is_empty()
                    && bt.container_id.is_empty()
                    && ep.instance_id.is_empty());
            if allow_by_flag && normalized_bt_match(&ep.name, &ep.interface_name, &bt.name) {
                matched.push(*ep);
            }
        }
    }

    if matched.is_empty() {
        bt.endpoint_id = None;
        bt.diag_endpoint_name.clear();
        bt.diag_profile = if bt.connected {
            "A2DP/HFP not started".to_string()
        } else {
            "Offline".to_string()
        };
        bt.diag_sample_rate = 0;
        bt.diag_channels = 0;
        bt.diag_state = "No WASAPI endpoint".to_string();
        return;
    }

    let best = matched
        .iter()
        .copied()
        .max_by_key(|ep| {
            let active = ep.is_active() as u8;
            let not_hfp = (!is_hfp_endpoint(ep)) as u8;
            let not_unplugged = (ep.state_bits != 8) as u8;
            (active, not_hfp, not_unplugged, ep.state_bits == 2)
        })
        .unwrap();

    let hfp_only_while_a2dp_inactive = is_hfp_endpoint(best)
        && matched
            .iter()
            .any(|ep| !is_hfp_endpoint(ep) && !ep.is_active());

    let raw_prof = if !best.bt_profile.is_empty() {
        best.bt_profile.clone()
    } else {
        let (_, cl) = classify_bt_from_metadata(&best.instance_id, &best.name);
        if cl.is_empty() {
            "Bluetooth Audio".to_string()
        } else {
            cl.to_string()
        }
    };

    bt.diag_endpoint_name = best.name.clone();
    bt.diag_profile = if hfp_only_while_a2dp_inactive {
        format!("{raw_prof} (A2DP disabled)")
    } else {
        raw_prof
    };
    bt.diag_sample_rate = if best.is_active() { best.sample_rate } else { 0 };
    bt.diag_channels = if best.is_active() { best.channels } else { 0 };
    bt.diag_state = if !best.state_label.is_empty() {
        best.state_label.clone()
    } else {
        state_bits_label(if best.state_bits == 0 { 1 } else { best.state_bits }).to_string()
    };
    if bt.mac_address.is_empty() && !best.bt_mac.is_empty() {
        bt.mac_address = best.bt_mac.clone();
    }
    if bt.container_id.is_empty() && !best.container_id.is_empty() {
        bt.container_id = best.container_id.clone();
    }

    if best.is_active() && !is_hfp_endpoint(best) {
        bt.endpoint_id = Some(best.id.clone());
        bt.connected = true;
    } else {
        bt.endpoint_id = None;
        if best.is_active() && is_hfp_endpoint(best) {
            bt.connected = true;
            if !hfp_only_while_a2dp_inactive {
                bt.diag_profile = "HFP Hands-Free (A2DP needed)".to_string();
            }
            bt.diag_state = "A2DP Inactive / HFP Only".to_string();
        }
    }
}

fn bt_identity_match(
    name_a: &str,
    mac_a: &str,
    cid_a: &str,
    name_b: &str,
    mac_b: &str,
    cid_b: &str,
) -> bool {
    if !cid_a.is_empty() && !cid_b.is_empty() {
        return cid_a.eq_ignore_ascii_case(cid_b);
    }
    if !mac_a.is_empty() && !mac_b.is_empty() {
        return mac_a.eq_ignore_ascii_case(mac_b);
    }
    names_match(name_a, name_b)
}

fn lookup_bt_container_id(mac_hex: &str) -> String {
    if mac_hex.len() != 12 {
        return String::new();
    }
    for prefix in [
        format!(r"SYSTEM\CurrentControlSet\Enum\BTHENUM\DEV_{mac_hex}"),
        format!(r"SYSTEM\CurrentControlSet\Enum\BTHLE\DEV_{mac_hex}"),
    ] {
        let sub_w = to_wide(&prefix);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(sub_w.as_ptr()),
                0,
                KEY_READ,
                &mut hkey,
            ) != ERROR_SUCCESS
            {
                continue;
            }
            let mut idx = 0u32;
            loop {
                let mut name_buf = [0u16; 256];
                let mut name_len = name_buf.len() as u32;
                let res = RegEnumKeyExW(
                    hkey,
                    idx,
                    windows::core::PWSTR(name_buf.as_mut_ptr()),
                    &mut name_len,
                    None,
                    windows::core::PWSTR::null(),
                    None,
                    None,
                );
                if res != ERROR_SUCCESS {
                    break;
                }
                let child = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let ctr = read_hklm_string(&format!(r"{prefix}\{child}"), "ContainerID");
                if !ctr.is_empty() {
                    let _ = RegCloseKey(hkey);
                    return normalize_guid_str(&ctr);
                }
                idx += 1;
            }
            let _ = RegCloseKey(hkey);
        }
    }
    String::new()
}

fn merge_with_all_render_endpoints(devices: &[AudioDeviceInfo]) -> Vec<AudioDeviceInfo> {
    let mut out = devices.to_vec();
    if cfg!(test) {
        return out;
    }
    for ep in list_all_render_endpoints_any_state() {
        if let Some(pos) = out.iter().position(|d| d.id.eq_ignore_ascii_case(&ep.id)) {
            out[pos] = ep;
        } else {
            out.push(ep);
        }
    }
    out
}

pub fn filter_bluetooth_audio_outputs(devices: &[AudioDeviceInfo]) -> Vec<BluetoothDeviceEntry> {
    // Group active and inactive BT render endpoints by hardware identity (ContainerId / MAC / normalized name)
    let mut grouped: Vec<BluetoothDeviceEntry> = Vec::new();
    for d in devices {
        if d.flow != "render" || !d.is_bluetooth {
            continue;
        }
        let lower = d.name.to_ascii_lowercase();
        if is_virtual_audio_name(&lower) {
            continue;
        }
        let already = grouped.iter().any(|g| {
            let distinct_hw = (!g.container_id.is_empty()
                && !d.container_id.is_empty()
                && !g.container_id.eq_ignore_ascii_case(&d.container_id))
                || (!g.mac_address.is_empty()
                    && !d.bt_mac.is_empty()
                    && !g.mac_address.eq_ignore_ascii_case(&d.bt_mac));
            if distinct_hw {
                return false;
            }
            (!g.container_id.is_empty()
                && !d.container_id.is_empty()
                && g.container_id.eq_ignore_ascii_case(&d.container_id))
                || (!g.mac_address.is_empty()
                    && !d.bt_mac.is_empty()
                    && g.mac_address.eq_ignore_ascii_case(&d.bt_mac))
                || (!d.interface_name.is_empty()
                    && normalized_bt_match(&g.name, &d.interface_name, &d.interface_name))
        });
        if already {
            continue;
        }
        let display = if !d.interface_name.trim().is_empty()
            && !d.interface_name.to_ascii_lowercase().contains("hands-free")
        {
            d.interface_name.clone()
        } else {
            d.name.clone()
        };
        let mut entry = BluetoothDeviceEntry {
            name: display,
            endpoint_id: None,
            connected: d.is_active(),
            paired: true,
            source: "WASAPI Endpoint".to_string(),
            mac_address: d.bt_mac.clone(),
            container_id: d.container_id.clone(),
            ..Default::default()
        };
        apply_wasapi_match(&mut entry, devices);
        grouped.push(entry);
    }
    grouped
}

fn run_windows_bluetooth_scan() -> BtScanOutcome {
    scan_windows_bt_radios(true)
}

fn scan_windows_bt_radios(issue_inquiry: bool) -> BtScanOutcome {
    let _com = ComGuard::enter();
    let (active_devices, _) = list_all_devices();
    let all_render = list_all_render_endpoints_any_state();
    let mut out = scan_windows_bt_radios_with_endpoints(&all_render, issue_inquiry);
    out.active_devices = active_devices;
    out
}

fn scan_windows_bt_radios_with_endpoints(
    all_render: &[AudioDeviceInfo],
    issue_inquiry: bool,
) -> BtScanOutcome {
    let _com = ComGuard::enter();
    let bt_audio = filter_bluetooth_audio_outputs(all_render);

    unsafe {
        let radio_params = BLUETOOTH_FIND_RADIO_PARAMS {
            dwSize: size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32,
        };
        let mut radio_handle = HANDLE::default();
        let Ok(radio_find) = BluetoothFindFirstRadio(&radio_params, &mut radio_handle) else {
            return if bt_audio.is_empty() {
                BtScanOutcome {
                    status: ScanStatus::NotSupported,
                    message: "Bluetooth radio is turned off or unavailable. Enable Bluetooth in Windows Settings and retry.".to_string(),
                    devices: Vec::new(),
                    radio_count: 0,
                    all_render: all_render.to_vec(),
                    active_devices: Vec::new(),
                }
            } else {
                BtScanOutcome {
                    status: ScanStatus::Detected,
                    message: format!("{} Bluetooth speaker{} found.", bt_audio.len(), if bt_audio.len() == 1 { "" } else { "s" }),
                    devices: bt_audio,
                    radio_count: 1,
                    all_render: all_render.to_vec(),
                    active_devices: Vec::new(),
                }
            };
        };

        let mut radio_count = 0usize;
        let mut found: Vec<BluetoothDeviceEntry> = Vec::new();
        loop {
            radio_count += 1;
            let search_params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
                dwSize: size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
                fReturnAuthenticated: true.into(),
                fReturnRemembered: true.into(),
                fReturnUnknown: issue_inquiry.into(),
                fReturnConnected: true.into(),
                fIssueInquiry: issue_inquiry.into(),
                cTimeoutMultiplier: if issue_inquiry { 2 } else { 1 },
                hRadio: radio_handle,
            };

            let mut dev_info = BLUETOOTH_DEVICE_INFO {
                dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                ..Default::default()
            };

            if let Ok(dev_find) = BluetoothFindFirstDevice(&search_params, &mut dev_info) {
                loop {
                    let end = dev_info
                        .szName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(dev_info.szName.len());
                    let raw_name = String::from_utf16_lossy(&dev_info.szName[..end])
                        .trim()
                        .to_string();
                    let mac_u64 = dev_info.Address.Anonymous.ullLong;
                    let mac_hex = if mac_u64 != 0 {
                        format!("{:012X}", mac_u64)
                    } else {
                        String::new()
                    };
                    if !raw_name.is_empty()
                        && !found.iter().any(|e| {
                            (!mac_hex.is_empty() && e.mac_address.eq_ignore_ascii_case(&mac_hex))
                                || e.name.eq_ignore_ascii_case(&raw_name)
                        })
                    {
                        let container_id = lookup_bt_container_id(&mac_hex);
                        let mut entry = BluetoothDeviceEntry {
                            name: raw_name,
                            endpoint_id: None,
                            connected: dev_info.fConnected.as_bool(),
                            paired: dev_info.fAuthenticated.as_bool() || dev_info.fRemembered.as_bool(),
                            source: "Bluetooth Radio".to_string(),
                            mac_address: mac_hex,
                            container_id,
                            ..Default::default()
                        };
                        apply_wasapi_match(&mut entry, all_render);
                        found.push(entry);
                    }

                    dev_info = BLUETOOTH_DEVICE_INFO {
                        dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                        ..Default::default()
                    };
                    if BluetoothFindNextDevice(dev_find, &mut dev_info).is_err() {
                        break;
                    }
                }
                let _ = BluetoothFindDeviceClose(dev_find);
            }

            if !radio_handle.is_invalid() {
                let _ = CloseHandle(radio_handle);
            }
            radio_handle = HANDLE::default();
            if BluetoothFindNextRadio(radio_find, &mut radio_handle).is_err() {
                break;
            }
        }
        let _ = BluetoothFindRadioClose(radio_find);

        for audio in bt_audio {
            let already = found.iter().any(|e| {
                bt_identity_match(
                    &e.name,
                    &e.mac_address,
                    &e.container_id,
                    &audio.name,
                    &audio.mac_address,
                    &audio.container_id,
                )
            });
            if !already {
                found.push(audio);
            }
        }

        found.retain(|d| d.endpoint_id.is_some() || d.connected);
        found.sort_by(|a, b| {
            let ka = (a.endpoint_id.is_some(), a.connected);
            let kb = (b.endpoint_id.is_some(), b.connected);
            kb.cmp(&ka).then_with(|| a.name.cmp(&b.name))
        });

        let ready_cnt = found.iter().filter(|d| d.endpoint_id.is_some()).count();
        if found.is_empty() {
            BtScanOutcome {
                status: ScanStatus::NoDevicesFound,
                message: "No connected Bluetooth audio devices detected right now.".to_string(),
                devices: found,
                radio_count: radio_count.max(1),
                all_render: all_render.to_vec(),
                active_devices: Vec::new(),
            }
        } else {
            BtScanOutcome {
                status: ScanStatus::Detected,
                message: format!(
                    "Found {} connected Bluetooth device{} ({ready_cnt} audio ready).",
                    found.len(),
                    if found.len() == 1 { "" } else { "s" }
                ),
                devices: found,
                radio_count: radio_count.max(1),
                all_render: all_render.to_vec(),
                active_devices: Vec::new(),
            }
        }
    }
}

fn is_virtual_audio_name(lower: &str) -> bool {
    crate::core_audio::is_virtual_audio_name(lower)
}

fn names_match(a: &str, b: &str) -> bool {
    let al = a.trim().to_ascii_lowercase();
    let bl = b.trim().to_ascii_lowercase();
    if al.is_empty() || bl.is_empty() {
        return false;
    }
    al == bl || al.contains(&bl) || bl.contains(&al)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dev(id: &str, name: &str, is_ext: bool, is_lap: bool, is_bt: bool) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: id.to_string(),
            name: name.to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            is_default: false,
            min_period_ms: 0.0,
            default_period_ms: 0.0,
            is_external_hint: is_ext,
            is_laptop_hint: is_lap,
            is_bluetooth: is_bt,
            win_volume_pct: 100,
            win_muted: false,
            ..Default::default()
        }
    }

    #[test]
    fn test_sanitize_oem_placeholders() {
        assert_eq!(sanitize_oem_string("Default string"), "");
        assert_eq!(sanitize_oem_string("To be filled by O.E.M."), "");
        assert_eq!(sanitize_oem_string("  Acer  "), "Acer");
    }

    #[test]
    fn test_windows_11_build_normalization() {
        assert_eq!(
            normalize_windows_os_name("Windows 10 Home", "26300"),
            "Windows 11 Home"
        );
        assert_eq!(
            normalize_windows_os_name("Windows 10 Pro", "19045"),
            "Windows 10 Pro"
        );
    }

    #[test]
    fn test_filter_wired_outputs_excludes_bt_laptop_and_virtual() {
        let devs = vec![
            mk_dev("1", "Headphones (Realtek(R) Audio)", true, false, false),
            mk_dev("2", "Speakers (Realtek(R) Audio)", false, true, false),
            mk_dev("3", "Headphones (BT SPEAKER)", true, false, true),
            mk_dev("4", "Headphones (soundcore R50i NC)", true, false, false),
            mk_dev("5", "Speakers (USB Audio DAC)", true, false, false),
            mk_dev("6", "NVIDIA High Definition Audio (HDMI)", true, false, false),
            mk_dev("7", "Steam Streaming Speakers", false, false, false),
        ];
        let known_bt = vec!["soundcore r50i nc".to_string()];
        let wired = filter_wired_outputs(&devs, &known_bt);
        let names: Vec<&str> = wired.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Headphones (Realtek(R) Audio)",
                "Speakers (USB Audio DAC)",
                "NVIDIA High Definition Audio (HDMI)",
            ]
        );
        assert_eq!(wired[0].kind_label, "3.5mm / Headphones");
        assert_eq!(wired[1].kind_label, "USB Audio / DAC");
        assert_eq!(wired[2].kind_label, "HDMI / DisplayPort");
    }

    #[test]
    fn test_settings_backward_compat_defaults_unconfigured() {
        let parsed: AppSettings = serde_json::from_str(r#"{"PreferredMode":"live"}"#).unwrap();
        assert!(!parsed.device_configured);
        assert!(!parsed.show_technical_details);
        assert_eq!(parsed.preferred_mode, "live");
    }

    #[test]
    fn test_detect_laptop_details_reads_os_and_arch() {
        let info = detect_laptop_details();
        assert!(!info.architecture.is_empty());
        assert!(!info.os_name.is_empty());
    }

    #[test]
    fn test_suggest_default_role_non_conflicting() {
        let mut used = Vec::new();
        let r1 = suggest_default_role(false, "Headphones (Realtek(R) Audio)", &used);
        assert_eq!(r1, SpeakerRole::FrontLR);
        used.push(r1);

        let r2 = suggest_default_role(true, "JBL Flip 6", &used);
        assert_eq!(r2, SpeakerRole::RearLeft);
        used.push(r2);

        let r3 = suggest_default_role(true, "Sony SRS-XB13", &used);
        assert_eq!(r3, SpeakerRole::RearRight);
        used.push(r3);

        let r4 = suggest_default_role(true, "Polk Wireless Subwoofer", &used);
        assert_eq!(r4, SpeakerRole::Subwoofer);
    }

    #[test]
    fn test_detect_role_conflicts_ignores_mirror_all() {
        let picks = vec![
            ConfiguredSpeakerPick {
                device_id: "w1".to_string(),
                device_name: "DAC".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLR,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "w2".to_string(),
                device_name: "HDMI".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLR,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt1".to_string(),
                device_name: "BT 1".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::MirrorAll,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt2".to_string(),
                device_name: "BT 2".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::MirrorAll,
                output_bus: Default::default(),
            },
        ];
        let conflicts = detect_role_conflicts(picks.iter());
        assert_eq!(conflicts, vec![(SpeakerRole::FrontLR, 2)]);
    }

    #[test]
    fn test_multi_select_wired_and_bt_clear_preserves_scan_list() {
        let devs = vec![
            mk_dev("w1", "Headphones (Realtek(R) Audio)", true, false, false),
            mk_dev("bt1", "Headphones (soundcore R50i)", false, false, true),
        ];
        let settings = AppSettings::default();
        let mut st = DeviceSetupState::new(&settings, &devs);
        assert_eq!(st.wired_devices.len(), 1);
        assert_eq!(st.bt_devices.len(), 1);
        assert_eq!(st.wired_selected_count(), 1);

        let bt_entry = st.bt_devices[0].clone();
        st.toggle_bt_device(&bt_entry);
        assert_eq!(st.bt_selected_count(), 1);
        assert_eq!(st.selected_picks.len(), 2);

        st.clear_bt_selections();
        assert_eq!(st.bt_selected_count(), 0);
        assert_eq!(st.bt_devices.len(), 1);
        st.clear_wired_selections();
        assert_eq!(st.wired_selected_count(), 0);
        assert_eq!(st.wired_devices.len(), 1);
        assert!(!st.can_save());
    }

    #[test]
    fn test_apply_wasapi_match_prefers_a2dp_by_container_and_mac_over_hfp() {
        let mut x1 = BluetoothDeviceEntry {
            name: "X1".to_string(),
            connected: true,
            paired: true,
            source: "Bluetooth Radio".to_string(),
            mac_address: "3BC88E486C5D".to_string(),
            container_id: "E04CA94B5259537AB97CD4BCD7862C8F".to_string(),
            ..Default::default()
        };
        let eps = vec![
            AudioDeviceInfo {
                id: "{0.0.0.0}.{hfp-id}".to_string(),
                name: "Headset (X1 Hands-Free)".to_string(),
                flow: "render".to_string(),
                channels: 1,
                sample_rate: 16000,
                is_bluetooth: true,
                state_bits: 1,
                state_label: "Active".to_string(),
                container_id: "E04CA94B5259537AB97CD4BCD7862C8F".to_string(),
                instance_id: "{1}.BTHHFENUM\\BTHHFPAUDIO\\9&9064E8&0&97".to_string(),
                bt_profile: "HFP Hands-Free".to_string(),
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "{0.0.0.0}.{a2dp-id}".to_string(),
                name: "Headphones (X1)".to_string(),
                flow: "render".to_string(),
                channels: 2,
                sample_rate: 48000,
                is_bluetooth: true,
                state_bits: 1,
                state_label: "Active".to_string(),
                container_id: "E04CA94B5259537AB97CD4BCD7862C8F".to_string(),
                instance_id: "{1}.BTHENUM\\{0000110B-0000-1000-8000-00805F9B34FB}_VID&000105D6_PID&000A\\8&1F4C6EF2&0&3BC88E486C5D_C00000000".to_string(),
                interface_name: "X1".to_string(),
                bt_mac: "3BC88E486C5D".to_string(),
                bt_profile: "A2DP Stereo".to_string(),
                ..Default::default()
            },
        ];
        apply_wasapi_match(&mut x1, &eps);
        assert_eq!(x1.endpoint_id.as_deref(), Some("{0.0.0.0}.{a2dp-id}"));
        assert_eq!(x1.diag_profile, "A2DP Stereo");
        assert_eq!(x1.diag_sample_rate, 48000);
        assert_eq!(x1.diag_state, "Active");
    }

    #[test]
    fn test_apply_wasapi_match_reports_disabled_a2dp_when_only_disabled_exists() {
        let mut x1 = BluetoothDeviceEntry {
            name: "X1".to_string(),
            connected: true,
            paired: true,
            source: "Bluetooth Radio".to_string(),
            mac_address: "3BC88E486C5D".to_string(),
            container_id: "E04CA94B5259537AB97CD4BCD7862C8F".to_string(),
            ..Default::default()
        };
        let eps = vec![AudioDeviceInfo {
            id: "{0.0.0.0}.{a2dp-disabled}".to_string(),
            name: "Headphones (X1 Stereo)".to_string(),
            flow: "render".to_string(),
            is_bluetooth: true,
            state_bits: 2,
            state_label: "Disabled".to_string(),
            container_id: "E04CA94B5259537AB97CD4BCD7862C8F".to_string(),
            bt_mac: "3BC88E486C5D".to_string(),
            bt_profile: "A2DP Stereo".to_string(),
            ..Default::default()
        }];
        apply_wasapi_match(&mut x1, &eps);
        assert_eq!(x1.endpoint_id, None);
        assert!(x1.connected);
        assert_eq!(x1.diag_state, "Disabled");
        assert_eq!(x1.diag_endpoint_name, "Headphones (X1 Stereo)");
    }

    #[test]
    fn test_builtin_laptop_speaker_detection_toggle_and_role() {
        let lap = AudioDeviceInfo {
            id: "lap-realtek".to_string(),
            name: "Speakers (Realtek(R) Audio)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            is_laptop_hint: true,
            is_default: true,
            state_bits: 1,
            ..Default::default()
        };
        let bt1 = mk_dev("bt-1", "Headphones (BT SPEAKER)", false, false, true);
        let bt2 = mk_dev("bt-2", "Headphones (X1)", false, false, true);
        let devs = vec![lap.clone(), bt1, bt2];

        let detected = detect_builtin_laptop_speaker(&devs).expect("internal laptop speaker");
        assert_eq!(detected.device_id, "lap-realtek");
        assert_eq!(detected.name, "Speakers (Realtek(R) Audio)");
        assert!(filter_wired_outputs(&devs, &[]).is_empty(), "0 external wired devices");

        let mut settings = AppSettings::default();
        settings.enable_laptop_speaker = true;
        settings.laptop_role_unlocked = true;
        settings.laptop_speaker_role = SpeakerRole::FrontLR;
        settings.mute_laptop = true;
        settings.center_gain_db = 3.5;

        let mut st = DeviceSetupState::new(&settings, &devs);
        assert!(st.builtin_laptop.is_some());
        assert!(st.laptop_speaker_enabled);
        assert_eq!(st.laptop_speaker_role, SpeakerRole::FrontLR);
        assert!(st.laptop_speaker_muted);
        assert!((st.laptop_speaker_gain_db - 3.5).abs() < 1e-6);
        assert!(st.can_save(), "Enabled Laptop Speaker with 0 wired must allow Save & Continue");

        let review = st.build_review_picks();
        assert_eq!(review.len(), 1);
        assert_eq!(review[0].device_id, "lap-realtek");
        assert_eq!(review[0].role, SpeakerRole::FrontLR);

        // Default allow_multi_bt = true allows selecting multiple BT speakers simultaneously; explicit cap still works if requested
        assert!(settings.allow_multi_bt, "Default settings must enable multi-Bluetooth selection");
        let bt1_entry = BluetoothDeviceEntry {
            name: "BT SPEAKER".to_string(),
            endpoint_id: Some("bt-1".to_string()),
            connected: true,
            paired: true,
            mac_address: "B83BB0979A4A".to_string(),
            ..Default::default()
        };
        let bt2_entry = BluetoothDeviceEntry {
            name: "X1".to_string(),
            endpoint_id: Some("bt-2".to_string()),
            connected: true,
            paired: true,
            mac_address: "3BC88E486C5D".to_string(),
            ..Default::default()
        };
        st.toggle_bt_device(&bt1_entry);
        st.toggle_bt_device(&bt2_entry);
        assert_eq!(st.bt_selected_count(), 2, "Default toggle must allow selecting 2+ BT speakers simultaneously");
        st.toggle_bt_device_with_limit(&bt1_entry, false);
        assert_eq!(st.bt_selected_count(), 1, "Explicit single-BT mode keeps at most 1 active BT speaker");
        st.toggle_bt_device_with_limit(&bt1_entry, true);
        assert_eq!(st.bt_selected_count(), 2, "Multi-BT mode allows 2+ simultaneous BT speakers");

        st.clear_bt_selections();
        st.laptop_speaker_enabled = false;
        assert!(st.build_review_picks().is_empty());
    }

    #[test]
    fn test_configure_device_shows_only_currently_available_devices() {
        let lap = AudioDeviceInfo {
            id: "lap-1".to_string(),
            name: "Speakers (Realtek(R) Audio)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            is_laptop_hint: true,
            state_bits: 1,
            ..Default::default()
        };
        let bt_online = mk_dev("bt-live", "Headphones (X1)", false, false, true);
        let mut bt_offline = mk_dev("bt-off", "Headphones (Old Offline Speaker)", false, false, true);
        bt_offline.state_bits = 8; // DEVICE_STATE_UNPLUGGED
        bt_offline.state_label = "Unplugged".to_string();

        let mut settings = AppSettings::default();
        settings.configured_speakers = vec![
            ConfiguredSpeakerPick {
                device_id: "bt-live".to_string(),
                device_name: "Headphones (X1)".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::RearLeft,
                output_bus: Default::default(),
            },
            ConfiguredSpeakerPick {
                device_id: "bt-off".to_string(),
                device_name: "Headphones (Old Offline Speaker)".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::RearRight,
                output_bus: Default::default(),
            },
        ];

        let st = DeviceSetupState::new(&settings, &[lap, bt_online, bt_offline]);
        assert_eq!(st.bt_devices.len(), 1, "Configure Device must show ONLY currently available/connected BT devices");
        assert_eq!(st.bt_devices[0].name, "Headphones (X1)");
        assert!(st.disconnected_saved_wired_names.is_empty());
        assert!(st.disconnected_saved_bt_names.is_empty());
        let picks = st.build_configured_picks();
        assert_eq!(picks.len(), 1, "Offline/disconnected saved devices must not remain active on Configure page");
        assert_eq!(picks[0].device_id, "bt-live");
        assert_eq!(picks[0].role, SpeakerRole::RearLeft, "Preserves user-assigned role silently without dropdown on Configure page");
    }

    #[test]
    fn test_hfp_only_bt_endpoint_never_promoted_as_audio_ready() {
        let mut hfp = mk_dev("bt-hfp", "Headset (BT SPEAKER Hands-Free)", false, false, true);
        hfp.instance_id = r"BTHHFENUM\BTHHFPAUDIO\8&1234&0".to_string();
        hfp.bt_profile = "HFP Hands-Free".to_string();
        hfp.bt_mac = "B83BB0979A4A".to_string();
        hfp.container_id = "11111111-1111-1111-1111-111111111111".to_string();
        hfp.state_bits = 1; // Active

        let mut a2dp_disabled = mk_dev("bt-a2dp", "Headphones (BT SPEAKER)", false, false, true);
        a2dp_disabled.instance_id = r"BTHENUM\DEV_B83BB0979A4A\7&5678&0".to_string();
        a2dp_disabled.bt_profile = "A2DP Stereo".to_string();
        a2dp_disabled.bt_mac = "B83BB0979A4A".to_string();
        a2dp_disabled.container_id = "11111111-1111-1111-1111-111111111111".to_string();
        a2dp_disabled.state_bits = 2; // Disabled

        let mut entry = BluetoothDeviceEntry {
            name: "BT SPEAKER".to_string(),
            mac_address: "B83BB0979A4A".to_string(),
            container_id: "11111111-1111-1111-1111-111111111111".to_string(),
            connected: true,
            paired: true,
            ..Default::default()
        };
        apply_wasapi_match(&mut entry, &[hfp, a2dp_disabled]);
        assert!(
            entry.endpoint_id.is_none(),
            "HFP-only active endpoint must NOT become audio-ready endpoint_id when A2DP is disabled"
        );
        assert!(entry.connected);
        assert!(entry.diag_profile.contains("A2DP"));
    }

    #[test]
    fn test_distinct_mac_or_container_bt_devices_stay_separate() {
        let mut bt1 = mk_dev("bt-a", "Headphones (X1)", false, false, true);
        bt1.interface_name = "BT Audio".to_string();
        bt1.bt_mac = "111111111111".to_string();
        bt1.container_id = "aaaa-0001".to_string();

        let mut bt2 = mk_dev("bt-b", "Headphones (X1)", false, false, true);
        bt2.interface_name = "BT Audio".to_string();
        bt2.bt_mac = "222222222222".to_string();
        bt2.container_id = "bbbb-0002".to_string();

        let grouped = filter_bluetooth_audio_outputs(&[bt1, bt2]);
        assert_eq!(grouped.len(), 2, "Two distinct BT hardware devices must never collapse together");
    }

    #[test]
    fn test_multi_bt_toggle_keeps_previous_and_avoids_laptop_center_role() {
        let lap = AudioDeviceInfo {
            id: "lap-realtek".to_string(),
            name: "Speakers (Realtek(R) Audio)".to_string(),
            flow: "render".to_string(),
            channels: 2,
            sample_rate: 48000,
            is_laptop_hint: true,
            state_bits: 1,
            ..Default::default()
        };
        let bt1_dev = mk_dev("bt-1", "Headphones (X1)", false, false, true);
        let bt2_dev = mk_dev("bt-2", "Headphones (BT SPEAKER)", false, false, true);
        let mut settings = AppSettings::default();
        settings.allow_multi_bt = false; // Regression guard: Configure page multi-select must ignore old single-BT flag
        settings.enable_laptop_speaker = true;
        settings.laptop_speaker_role = SpeakerRole::Center;

        let mut st = DeviceSetupState::new(&settings, &[lap, bt1_dev, bt2_dev]);
        let bt1_entry = BluetoothDeviceEntry {
            name: "X1".to_string(),
            endpoint_id: Some("bt-1".to_string()),
            connected: true,
            paired: true,
            mac_address: "3BC88E486C5D".to_string(),
            ..Default::default()
        };
        let bt2_entry = BluetoothDeviceEntry {
            name: "BT SPEAKER".to_string(),
            endpoint_id: Some("bt-2".to_string()),
            connected: true,
            paired: true,
            mac_address: "B83BB0979A4A".to_string(),
            ..Default::default()
        };
        st.toggle_bt_device(&bt1_entry);
        st.toggle_bt_device(&bt2_entry);
        assert_eq!(st.bt_selected_count(), 2, "Second BT click must never deselect the first BT speaker");
        assert_eq!(st.ready_speaker_count(&[]), 3, "Laptop + 2 active BT speakers => 3 speakers ready");
        assert_eq!(
            st.ready_speaker_count(&["bt-2".to_string()]),
            2,
            "Adapter-blocked BT endpoint must be subtracted from speakers-ready count so it matches active streams"
        );
        let picks = st.build_configured_picks();
        assert_eq!(picks.len(), 2);
        assert!(
            picks.iter().all(|p| p.role != SpeakerRole::Center),
            "External BT picks must avoid Center when Laptop Speaker owns Center"
        );
    }
}
