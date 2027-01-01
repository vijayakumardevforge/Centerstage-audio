use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{implement, w, Interface, GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Devices::Bluetooth::{
    BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
    BluetoothFindNextDevice, BluetoothFindNextRadio, BluetoothFindRadioClose,
    BluetoothSetServiceState, BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS,
    BLUETOOTH_FIND_RADIO_PARAMS, BLUETOOTH_SERVICE_ENABLE,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole,
    IAudioCaptureClient, IAudioClient, IAudioClient2, IAudioClient3, IAudioRenderClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceCollection,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, ISimpleAudioVolume,
    MMDeviceEnumerator, AudioCategory_Other, AudioClientProperties, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDCLNT_STREAMOPTIONS_RAW, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED,
    DEVICE_STATE_UNPLUGGED, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::models::AudioDeviceInfo;

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

const PKEY_DEVICE_CONTAINER_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c),
    pid: 2,
};

const PKEY_MMDEVICE_INSTANCE_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc),
    pid: 2,
};

const PKEY_MMDEVICE_INTERFACE_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc),
    pid: 6,
};

const PKEY_DEVICEINTERFACE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x026e516e_b814_414b_83cd_856d6fef4822),
    pid: 2,
};

const A2DP_SINK_SERVICE_UUID: GUID = GUID::from_u128(0x0000110b_0000_1000_8000_00805f9b34fb);

pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub fn enter() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize(); }
        }
    }
}

pub struct ProAudioGuard {
    avrt_handle: HANDLE,
}

impl ProAudioGuard {
    pub fn enter() -> Self {
        unsafe {
            timeBeginPeriod(1);
            let name = to_wide("Pro Audio");
            let mut task_idx = 0u32;
            let handle = AvSetMmThreadCharacteristicsW(PCWSTR(name.as_ptr()), &mut task_idx)
                .unwrap_or(HANDLE::default());
            Self { avrt_handle: handle }
        }
    }
}

impl Drop for ProAudioGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.avrt_handle.is_invalid() && self.avrt_handle.0 != ptr::null_mut() {
                let _ = AvRevertMmThreadCharacteristics(self.avrt_handle);
            }
            timeEndPeriod(1);
        }
    }
}

pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub unsafe fn pwstr_to_string_and_free(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

pub fn create_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

pub fn get_device_by_id(en: &IMMDeviceEnumerator, id: &str) -> Option<IMMDevice> {
    if id.is_empty() {
        return None;
    }
    let wide = to_wide(id);
    unsafe {
        let dev = en.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
        let state = dev.GetState().ok()?;
        if state == DEVICE_STATE_ACTIVE {
            Some(dev)
        } else {
            None
        }
    }
}

fn read_store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> String {
    unsafe {
        let Ok(mut pv) = store.GetValue(key) else {
            return String::new();
        };
        let out = match PropVariantToStringAlloc(&pv) {
            Ok(pwstr) => pwstr_to_string_and_free(pwstr),
            Err(_) => String::new(),
        };
        let _ = PropVariantClear(&mut pv);
        out.trim().to_string()
    }
}

pub fn normalize_guid_str(s: &str) -> String {
    let clean: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_uppercase();
    if clean.len() == 32 {
        clean
    } else {
        s.trim().to_ascii_uppercase()
    }
}

pub fn extract_bt_mac_from_str(s: &str) -> Option<String> {
    let up = s.to_ascii_uppercase();
    let is_valid_hex12 = |slice: &str| -> bool {
        slice.len() == 12
            && slice.bytes().all(|b| b.is_ascii_hexdigit())
            && slice != "000000000000"
            && slice != "FFFFFFFFFFFF"
    };

    for prefix in ["BLUETOOTHDEVICE_", "DEV_"] {
        if let Some(pos) = up.find(prefix) {
            let tail = &up[pos + prefix.len()..];
            if tail.len() >= 12 {
                let cand = &tail[..12];
                if is_valid_hex12(cand) {
                    return Some(cand.to_string());
                }
            }
        }
    }

    // Look for BTHENUM suffix segment like &3BC88E486C5D_C00000000 or &3BC88E486C5D
    for seg in up.split('&') {
        let trimmed = seg.split(['_', '\\', '/']).next().unwrap_or("");
        if is_valid_hex12(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub fn classify_bt_from_metadata(instance_id: &str, friendly_name: &str) -> (bool, &'static str) {
    let inst = instance_id.to_ascii_uppercase();
    let lower = friendly_name.to_ascii_lowercase();

    let hw_bt = inst.contains("BTHENUM")
        || inst.contains("BTHHFENUM")
        || inst.contains("BTHHFPAUDIO")
        || inst.contains("BTHLE")
        || inst.contains("0000110B-")
        || inst.contains("0000111E-")
        || inst.contains("00001108-")
        || inst.contains("0000110A-");

    let name_bt = endpoint_name_is_bluetooth(friendly_name);
    if !hw_bt && !name_bt {
        return (false, "");
    }

    if inst.contains("BTHHFENUM")
        || inst.contains("BTHHFPAUDIO")
        || inst.contains("0000111E-")
        || inst.contains("00001108-")
        || lower.contains("hands-free")
        || lower.contains("hfp")
        || lower.contains("ag audio")
    {
        (true, "HFP Hands-Free")
    } else if inst.contains("0000110B-")
        || inst.contains("BTHENUM")
        || lower.contains("a2dp")
        || lower.contains("stereo")
    {
        (true, "A2DP Stereo")
    } else if inst.contains("BTHLE") {
        (true, "BLE Audio")
    } else {
        (true, "Bluetooth Audio")
    }
}

pub fn state_bits_label(state_bits: u32) -> &'static str {
    if state_bits == DEVICE_STATE_ACTIVE.0 {
        "Active"
    } else if state_bits == DEVICE_STATE_DISABLED.0 {
        "Disabled"
    } else if state_bits == DEVICE_STATE_UNPLUGGED.0 {
        "Unplugged"
    } else if state_bits == 4 {
        "Not Present"
    } else {
        "Inactive"
    }
}

pub fn get_friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store): windows::core::Result<IPropertyStore> = dev.OpenPropertyStore(STGM_READ) else {
            return "Audio Device".to_string();
        };
        let out = read_store_string(&store, &PKEY_DEVICE_FRIENDLY_NAME);
        if out.is_empty() {
            "Audio Device".to_string()
        } else {
            out
        }
    }
}

#[allow(dead_code)]
pub fn is_mmdevice_bluetooth(dev: &IMMDevice, friendly_name: &str) -> bool {
    let instance_id = unsafe {
        dev.OpenPropertyStore(STGM_READ)
            .ok()
            .map(|st| read_store_string(&st, &PKEY_MMDEVICE_INSTANCE_ID))
            .unwrap_or_default()
    };
    classify_bt_from_metadata(&instance_id, friendly_name).0
}

pub fn list_all_devices() -> (Vec<AudioDeviceInfo>, String) {
    let _com = ComGuard::enter();
    let mut results = Vec::new();
    let mut default_id = String::new();

    let Ok(en) = create_enumerator() else {
        return (results, default_id);
    };

    unsafe {
        if let Ok(def_dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) {
            if let Ok(pw) = def_dev.GetId() {
                default_id = pwstr_to_string_and_free(pw);
            }
        }
    }

    enum_flow(&en, eRender, DEVICE_STATE_ACTIVE, "render", &default_id, &mut results);
    enum_flow(&en, eCapture, DEVICE_STATE_ACTIVE, "capture", "", &mut results);
    (results, default_id)
}

/// Scans ALL Windows WASAPI render endpoints across Active, Disabled, and Unplugged states
/// (not only the default playback device) so Bluetooth profiles can be matched & diagnosed accurately.
pub fn list_all_render_endpoints_any_state() -> Vec<AudioDeviceInfo> {
    let _com = ComGuard::enter();
    let mut results = Vec::new();
    let Ok(en) = create_enumerator() else {
        return results;
    };
    let mut default_id = String::new();
    unsafe {
        if let Ok(def_dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) {
            if let Ok(pw) = def_dev.GetId() {
                default_id = pwstr_to_string_and_free(pw);
            }
        }
    }
    let mask = DEVICE_STATE(
        DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_DISABLED.0 | DEVICE_STATE_UNPLUGGED.0,
    );
    enum_flow(&en, eRender, mask, "render", &default_id, &mut results);
    results
}

fn enum_flow(
    en: &IMMDeviceEnumerator,
    flow: windows::Win32::Media::Audio::EDataFlow,
    state_mask: DEVICE_STATE,
    flow_name: &str,
    default_id: &str,
    list: &mut Vec<AudioDeviceInfo>,
) {
    unsafe {
        let Ok(col): windows::core::Result<IMMDeviceCollection> =
            en.EnumAudioEndpoints(flow, state_mask)
        else {
            return;
        };
        let count = col.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = col.Item(i) else { continue; };
            if let Some(info) = describe_device(&dev, flow_name, default_id) {
                list.push(info);
            }
        }
    }
}

fn describe_device(dev: &IMMDevice, flow_name: &str, default_id: &str) -> Option<AudioDeviceInfo> {
    unsafe {
        let pw = dev.GetId().ok()?;
        let id = pwstr_to_string_and_free(pw);
        if id.is_empty() {
            return None;
        }
        let state_bits = dev.GetState().map(|s| s.0).unwrap_or(DEVICE_STATE_ACTIVE.0);
        let is_active_ep = state_bits == DEVICE_STATE_ACTIVE.0;
        let state_label = state_bits_label(state_bits).to_string();

        let (name, container_id, instance_id, interface_name) =
            if let Ok(store) = dev.OpenPropertyStore(STGM_READ) {
                let fn_str = {
                    let s = read_store_string(&store, &PKEY_DEVICE_FRIENDLY_NAME);
                    if s.is_empty() { "Audio Device".to_string() } else { s }
                };
                let ctr = normalize_guid_str(&read_store_string(&store, &PKEY_DEVICE_CONTAINER_ID));
                let inst = read_store_string(&store, &PKEY_MMDEVICE_INSTANCE_ID);
                let mut iface = read_store_string(&store, &PKEY_MMDEVICE_INTERFACE_NAME);
                if iface.is_empty() {
                    iface = read_store_string(&store, &PKEY_DEVICEINTERFACE_FRIENDLY_NAME);
                }
                (fn_str, ctr, inst, iface)
            } else {
                ("Audio Device".to_string(), String::new(), String::new(), String::new())
            };

        let lower = name.to_lowercase();
        let (is_bt, bt_prof) = if flow_name == "render" {
            classify_bt_from_metadata(&instance_id, &name)
        } else {
            (false, "")
        };
        let bt_mac = extract_bt_mac_from_str(&instance_id).unwrap_or_default();

        let is_ext = flow_name == "render"
            && !is_bt
            && (lower.contains("headphone")
                || lower.contains("usb")
                || lower.contains("hdmi")
                || lower.contains("displayport")
                || lower.contains("dac")
                || lower.contains("earpod")
                || lower.contains("line out")
                || lower.contains("spdif")
                || lower.contains("optical"));
        let is_lap = flow_name == "render" && lower.contains("speaker") && !is_ext && !is_bt;

        let mut info = AudioDeviceInfo {
            id: id.clone(),
            name,
            flow: flow_name.to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            is_default: is_active_ep && !default_id.is_empty() && id.eq_ignore_ascii_case(default_id),
            min_period_ms: 0.0,
            default_period_ms: 0.0,
            is_external_hint: is_ext,
            is_laptop_hint: is_lap,
            is_bluetooth: is_bt,
            is_mobile: false,
            win_volume_pct: 100,
            win_muted: false,
            state_bits,
            state_label,
            container_id,
            instance_id,
            interface_name,
            bt_mac,
            bt_profile: bt_prof.to_string(),
        };

        if is_active_ep {
            if let Ok(ev) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                if let Ok(scalar) = ev.GetMasterVolumeLevelScalar() {
                    info.win_volume_pct = (scalar.clamp(0.0, 1.0) * 100.0).round() as i32;
                }
                if let Ok(muted) = ev.GetMute() {
                    info.win_muted = muted.as_bool();
                }
            }

            if let Ok(ac) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                if let Ok(fmt_ptr) = ac.GetMixFormat() {
                    if !fmt_ptr.is_null() {
                        let wf = &*fmt_ptr;
                        info.channels = infer_physical_channel_count(
                            info.is_bluetooth,
                            wf.nChannels as i32,
                            &info.name,
                            &info.bt_profile,
                        );
                        info.sample_rate = wf.nSamplesPerSec as i32;
                        info.bits_per_sample = wf.wBitsPerSample as i32;
                        CoTaskMemFree(Some(fmt_ptr as *const _));
                    }
                }
                let mut def_p = 0i64;
                let mut min_p = 0i64;
                if ac.GetDevicePeriod(Some(&mut def_p), Some(&mut min_p)).is_ok() {
                    info.default_period_ms = ((def_p as f64 / 10000.0) * 100.0).round() / 100.0;
                    info.min_period_ms = ((min_p as f64 / 10000.0) * 100.0).round() / 100.0;
                }
            }
        }

        Some(info)
    }
}

/// Attempts to activate A2DP Stereo service on a paired/connected Bluetooth device via Win32 Bluetooth API.
pub fn enable_bluetooth_a2dp_profile(mac_hex: &str) -> Result<String, String> {
    let target_mac = u64::from_str_radix(mac_hex.trim(), 16)
        .map_err(|_| "No Bluetooth MAC address available for profile activation".to_string())?;
    if target_mac == 0 {
        return Err("Invalid Bluetooth MAC address".to_string());
    }

    unsafe {
        let radio_params = BLUETOOTH_FIND_RADIO_PARAMS {
            dwSize: size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32,
        };
        let mut radio_handle = HANDLE::default();
        let Ok(radio_find) = BluetoothFindFirstRadio(&radio_params, &mut radio_handle) else {
            return Err("No active Windows Bluetooth radio found".to_string());
        };

        let mut last_err: Option<u32> = None;
        let mut matched_any = false;
        loop {
            let search_params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
                dwSize: size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
                fReturnAuthenticated: true.into(),
                fReturnRemembered: true.into(),
                fReturnUnknown: false.into(),
                fReturnConnected: true.into(),
                fIssueInquiry: false.into(),
                cTimeoutMultiplier: 1,
                hRadio: radio_handle,
            };
            let mut dev_info = BLUETOOTH_DEVICE_INFO {
                dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                ..Default::default()
            };
            if let Ok(dev_find) = BluetoothFindFirstDevice(&search_params, &mut dev_info) {
                loop {
                    let dev_mac = dev_info.Address.Anonymous.ullLong;
                    if dev_mac == target_mac {
                        matched_any = true;
                        let code = BluetoothSetServiceState(
                            radio_handle,
                            &dev_info,
                            &A2DP_SINK_SERVICE_UUID,
                            BLUETOOTH_SERVICE_ENABLE,
                        );
                        if code == 0 {
                            let _ = BluetoothFindDeviceClose(dev_find);
                            if !radio_handle.is_invalid() {
                                let _ = CloseHandle(radio_handle);
                            }
                            let _ = BluetoothFindRadioClose(radio_find);
                            return Ok("Requested Windows Bluetooth Stereo (A2DP) audio activation".to_string());
                        }
                        last_err = Some(code);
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

        if !matched_any {
            Err("Device was not found on active Bluetooth radios".to_string())
        } else if let Some(code) = last_err {
            Err(format!("Windows Bluetooth profile request returned code 0x{code:X}"))
        } else {
            Err("Could not start Bluetooth audio profile".to_string())
        }
    }
}

pub fn open_windows_sound_settings() {
    unsafe {
        let r = ShellExecuteW(None, w!("open"), w!("ms-settings:sound"), None, None, SW_SHOWNORMAL);
        if (r.0 as isize) <= 32 {
            let _ = ShellExecuteW(None, w!("open"), w!("control.exe"), w!("mmsys.cpl,,0"), None, SW_SHOWNORMAL);
        }
    }
}

const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

#[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfigWin7: windows_core::IUnknown {
    fn get_mix_format(&self, _id: PCWSTR, _fmt: *mut *mut WAVEFORMATEX) -> HRESULT;
    fn get_device_format(&self, _id: PCWSTR, _def: i32, _fmt: *mut *mut WAVEFORMATEX) -> HRESULT;
    fn reset_device_format(&self, _id: PCWSTR) -> HRESULT;
    fn set_device_format(&self, _id: PCWSTR, _a: *const WAVEFORMATEX, _b: *const WAVEFORMATEX) -> HRESULT;
    fn get_processing_period(&self, _id: PCWSTR, _def: i32, _p1: *mut i64, _p2: *mut i64) -> HRESULT;
    fn set_processing_period(&self, _id: PCWSTR, _p: *const i64) -> HRESULT;
    fn get_share_mode(&self, _id: PCWSTR, _m: *mut u8) -> HRESULT;
    fn set_share_mode(&self, _id: PCWSTR, _m: *const u8) -> HRESULT;
    fn get_property_value(&self, _id: PCWSTR, _b: i32, _k: *const PROPERTYKEY, _v: *mut u8) -> HRESULT;
    fn set_property_value(&self, _id: PCWSTR, _b: i32, _k: *const PROPERTYKEY, _v: *const u8) -> HRESULT;
    fn set_default_endpoint(&self, wsz_device_id: PCWSTR, e_role: ERole) -> HRESULT;
    fn set_endpoint_visibility(&self, _wsz_device_id: PCWSTR, _b_visible: i32) -> HRESULT;
}

pub fn get_default_render_endpoint_id() -> String {
    let _com = ComGuard::enter();
    let Ok(en) = create_enumerator() else {
        return String::new();
    };
    unsafe {
        if let Ok(dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) {
            if let Ok(pw) = dev.GetId() {
                return pwstr_to_string_and_free(pw);
            }
        }
    }
    String::new()
}

pub fn set_default_render_endpoint(dev_id: &str) -> Result<(), String> {
    if dev_id.is_empty() {
        return Err("Empty endpoint ID".to_string());
    }
    let _com = ComGuard::enter();
    let wide = to_wide(dev_id);
    unsafe {
        let cfg: IPolicyConfigWin7 = CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)
            .map_err(|e| format!("PolicyConfig unavailable: {e}"))?;
        for role in [eConsole, eMultimedia, eCommunications] {
            let hr = cfg.set_default_endpoint(PCWSTR(wide.as_ptr()), role);
            if hr.is_err() {
                return Err(format!("SetDefaultEndpoint failed: 0x{:08X}", hr.0));
            }
        }
    }
    Ok(())
}

pub fn unmute_render_endpoints(device_ids: &[String], min_volume_pct: i32) -> i32 {
    let _com = ComGuard::enter();
    let Ok(en) = create_enumerator() else {
        return 0;
    };
    let mut changed = 0;
    let min_scalar = (min_volume_pct as f32 / 100.0).clamp(0.1, 1.0);

    for id in device_ids {
        let Some(dev) = get_device_by_id(&en, id) else { continue; };
        unsafe {
            let Ok(ev) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else { continue; };
            if let Ok(muted) = ev.GetMute() {
                if muted.as_bool() && ev.SetMute(false, &GUID::zeroed()).is_ok() {
                    changed += 1;
                }
            }
            if let Ok(cur_vol) = ev.GetMasterVolumeLevelScalar() {
                if cur_vol < min_scalar && ev.SetMasterVolumeLevelScalar(min_scalar, &GUID::zeroed()).is_ok() {
                    changed += 1;
                }
            }
        }
    }
    changed += restore_own_process_session_volumes(device_ids);
    changed
}

/// Ensures Windows does not choke `CenterStageAudio.exe`'s own WASAPI session volume
/// (e.g. a stuck 10% slider in Volume Mixer or Windows Communications -14 dB ducking).
unsafe fn ensure_client_session_unity(client: &IAudioClient) {
    if let Ok(sav) = client.GetService::<ISimpleAudioVolume>() {
        if let Ok(cur) = sav.GetMasterVolume() {
            if cur < 0.99 {
                let _ = sav.SetMasterVolume(1.0, &GUID::zeroed());
            }
        }
        if let Ok(muted) = sav.GetMute() {
            if muted.as_bool() {
                let _ = sav.SetMute(false, &GUID::zeroed());
            }
        }
    }
    if let Ok(ctl2) = client.GetService::<IAudioSessionControl2>() {
        let _ = ctl2.SetDuckingPreference(true);
    }
}

/// Restores unity `1.0` volume and unmutes this process's own persisted per-app audio
/// sessions across active Windows render endpoints (`ISimpleAudioVolume`).
pub fn restore_own_process_session_volumes(device_ids: &[String]) -> i32 {
    let _com = ComGuard::enter();
    let Ok(en) = create_enumerator() else {
        return 0;
    };
    let my_pid = std::process::id();
    let mut fixed = 0;

    for id in device_ids {
        let Some(dev) = get_device_by_id(&en, id) else { continue; };
        unsafe {
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue; };
            let Ok(sess_enum) = mgr.GetSessionEnumerator() else { continue; };
            let Ok(count) = sess_enum.GetCount() else { continue; };
            for i in 0..count {
                let Ok(ctl) = sess_enum.GetSession(i) else { continue; };
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue; };
                let pid_match = ctl2.GetProcessId().map_or(false, |p| p == my_pid);
                let sid_match = ctl2
                    .GetSessionIdentifier()
                    .ok()
                    .and_then(|pw| {
                        let s = pwstr_to_string_and_free(pw).to_lowercase();
                        Some(s.contains("centerstageaudio"))
                    })
                    .unwrap_or(false);
                if !pid_match && !sid_match {
                    continue;
                }
                let _ = ctl2.SetDuckingPreference(true);
                if let Ok(sav) = ctl.cast::<ISimpleAudioVolume>() {
                    if sav.GetMute().map_or(false, |m| m.as_bool())
                        && sav.SetMute(false, &GUID::zeroed()).is_ok()
                    {
                        fixed += 1;
                    }
                    if sav.GetMasterVolume().map_or(false, |v| v < 0.99)
                        && sav.SetMasterVolume(1.0, &GUID::zeroed()).is_ok()
                    {
                        fixed += 1;
                    }
                }
            }
        }
    }
    fixed
}

/// Sets the Windows endpoint hardware/mixer volume (`0..=100%`) on a render speaker.
pub fn set_render_endpoint_volume_pct(device_id: &str, pct: i32) -> Result<(), String> {
    if device_id.trim().is_empty() {
        return Err("Empty device ID".to_string());
    }
    let _com = ComGuard::enter();
    let en = create_enumerator().map_err(|e| format!("Enumerator error: {e}"))?;
    let dev = get_device_by_id(&en, device_id)
        .ok_or_else(|| "Audio device not found".to_string())?;
    let scalar = (pct.clamp(0, 100) as f32) / 100.0;
    unsafe {
        let ev = dev
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate(IAudioEndpointVolume) failed: {e}"))?;
        ev.SetMasterVolumeLevelScalar(scalar, &GUID::zeroed())
            .map_err(|e| format!("SetMasterVolumeLevelScalar failed: {e}"))?;
    }
    Ok(())
}

/// Mutes or unmutes a Windows render speaker directly via `IAudioEndpointVolume`.
pub fn set_render_endpoint_mute(device_id: &str, muted: bool) -> Result<(), String> {
    if device_id.trim().is_empty() {
        return Err("Empty device ID".to_string());
    }
    let _com = ComGuard::enter();
    let en = create_enumerator().map_err(|e| format!("Enumerator error: {e}"))?;
    let dev = get_device_by_id(&en, device_id)
        .ok_or_else(|| "Audio device not found".to_string())?;
    unsafe {
        let ev = dev
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate(IAudioEndpointVolume) failed: {e}"))?;
        ev.SetMute(muted, &GUID::zeroed())
            .map_err(|e| format!("SetMute failed: {e}"))?;
    }
    Ok(())
}

/// Checks active Windows render endpoints for non-CenterStage audio playback (e.g. Chrome/YouTube)
/// so the UI can surface which Windows output is currently carrying system audio during testing.
pub fn find_other_process_active_render_device(devs: &[AudioDeviceInfo]) -> Option<(String, String)> {
    let self_pid = std::process::id();
    let _com = ComGuard::enter();
    let en = create_enumerator().ok()?;

    // Prioritize non-default / active render endpoints with real meter signal from another app
    let mut active_session_fallback: Option<(String, String)> = None;
    for d in devs.iter().filter(|d| d.flow == "render" && d.is_active()) {
        let Some(dev) = get_device_by_id(&en, &d.id) else {
            continue;
        };
        unsafe {
            let mut has_other_active_sess = false;
            if let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                if let Ok(se) = mgr.GetSessionEnumerator() {
                    let cnt = se.GetCount().unwrap_or(0);
                    for si in 0..cnt {
                        let Ok(sc) = se.GetSession(si) else { continue; };
                        let Ok(state) = sc.GetState() else { continue; };
                        if state.0 != 1 {
                            continue;
                        }
                        let pid = sc
                            .cast::<IAudioSessionControl2>()
                            .ok()
                            .and_then(|c| c.GetProcessId().ok())
                            .unwrap_or(0);
                        if pid == 0 || pid == self_pid {
                            continue;
                        }
                        let not_muted = sc
                            .cast::<ISimpleAudioVolume>()
                            .ok()
                            .map(|v| {
                                let m = v.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                                let mv = v.GetMasterVolume().unwrap_or(1.0);
                                !m && mv > 0.01
                            })
                            .unwrap_or(true);
                        if not_muted {
                            has_other_active_sess = true;
                            break;
                        }
                    }
                }
            }
            if !has_other_active_sess {
                continue;
            }
            let peak = meter_service(&dev)
                .and_then(|m| m.GetPeakValue().ok())
                .unwrap_or(0.0);
            if peak > 0.0004 {
                return Some((d.id.clone(), d.name.clone()));
            }
            if active_session_fallback.is_none() {
                active_session_fallback = Some((d.id.clone(), d.name.clone()));
            }
        }
    }
    active_session_fallback
}

pub fn make_float_stereo_format(sample_rate: u32, channels: u16) -> WAVEFORMATEXTENSIBLE {
    let block_align = channels * 4;
    let channel_mask = match channels {
        1 => 0x4,
        6 => 0x3F,
        _ => 0x3,
    };
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: 22,
        },
        Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: channel_mask,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

pub unsafe fn is_float_format(fmt: *const WAVEFORMATEX) -> bool {
    if fmt.is_null() {
        return false;
    }
    let wf = &*fmt;
    if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT as u16 {
        return true;
    }
    if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 {
        let ext = &*(fmt as *const WAVEFORMATEXTENSIBLE);
        let sub = ptr::read_unaligned(ptr::addr_of!(ext.SubFormat));
        return sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    }
    false
}

pub fn stream_flags_autoconvert() -> u32 {
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
}

pub fn stream_flag_loopback() -> u32 {
    AUDCLNT_STREAMFLAGS_LOOPBACK
}

pub fn share_mode_shared() -> windows::Win32::Media::Audio::AUDCLNT_SHAREMODE {
    AUDCLNT_SHAREMODE_SHARED
}

pub fn render_service(ac: &IAudioClient) -> Option<IAudioRenderClient> {
    unsafe { ac.GetService::<IAudioRenderClient>().ok() }
}

pub fn capture_service(ac: &IAudioClient) -> Option<IAudioCaptureClient> {
    unsafe { ac.GetService::<IAudioCaptureClient>().ok() }
}

pub fn meter_service(dev: &IMMDevice) -> Option<IAudioMeterInformation> {
    unsafe { dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok() }
}

/// RAII Win32 auto-reset event handle for event-driven WASAPI audio callbacks.
pub struct AudioEvent {
    handle: HANDLE,
}

impl AudioEvent {
    pub fn create() -> Option<Self> {
        unsafe {
            let h = CreateEventW(None, false, false, None).ok()?;
            if h.is_invalid() || h.0.is_null() {
                None
            } else {
                Some(Self { handle: h })
            }
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.handle
    }

    pub fn wait(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.handle, timeout_ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for AudioEvent {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_invalid() && !self.handle.0.is_null() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub struct OpenedRenderClient {
    pub _dev: IMMDevice,
    pub client: IAudioClient,
    pub render: IAudioRenderClient,
    pub event: Option<AudioEvent>,
    pub buf_frames: u32,
    pub period_frames: u32,
    pub dev_sr: i32,
    pub is_bluetooth: bool,
    pub reported_stream_latency_ms: f64,
    pub period_ms: f64,
}

pub fn endpoint_name_is_bluetooth(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("bt ")
        || lower.contains("bluetooth")
        || lower.contains("hands-free")
        || lower.contains("a2dp")
        || lower.contains("wireless")
}

/// Returns true for virtual/loopback software endpoints that should never appear as physical speakers.
pub fn is_virtual_audio_name(lower: &str) -> bool {
    lower.contains("steam streaming")
        || lower.contains("oculus")
        || lower.contains("virtual")
        || lower.contains("vb-audio")
        || lower.contains("voicemeeter")
        || lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("hi-fi cable")
}

/// Returns true when an endpoint belongs to an installable general virtual audio bridge driver
/// (e.g. VB-Audio Virtual Cable, Hi-Fi Cable, Voicemeeter), excluding VR/game-streaming sinks.
pub fn is_virtual_audio_bridge_candidate(lower: &str) -> bool {
    let bridge = lower.contains("vb-audio")
        || lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("hi-fi cable")
        || lower.contains("voicemeeter")
        || lower.contains("virtual");
    bridge
        && !lower.contains("steam streaming")
        && !lower.contains("oculus")
        && !lower.contains("hands-free")
}

pub fn open_low_latency_render_device(
    en: &IMMDeviceEnumerator,
    dev_id: &str,
    latency_mode: &str,
    target_sr: i32,
    prefer_event_callback: bool,
) -> Option<OpenedRenderClient> {
    open_low_latency_render_device_res(en, dev_id, latency_mode, target_sr, prefer_event_callback).ok()
}

/// Opens a WASAPI shared render endpoint with lowest safe latency (`IAudioClient3` low-latency
/// shared period + event callback where supported, cleanly falling back to standard shared mode),
/// returning a descriptive error reason on failure.
pub fn open_low_latency_render_device_res(
    en: &IMMDeviceEnumerator,
    dev_id: &str,
    latency_mode: &str,
    target_sr: i32,
    prefer_event_callback: bool,
) -> Result<OpenedRenderClient, String> {
    if dev_id.is_empty() {
        return Err("Empty endpoint ID".to_string());
    }
    let dev = get_device_by_id(en, dev_id)
        .ok_or_else(|| "Audio endpoint is disabled or disconnected".to_string())?;
    let friendly = get_friendly_name(&dev);
    let inst_id = unsafe {
        dev.OpenPropertyStore(STGM_READ)
            .ok()
            .map(|st| read_store_string(&st, &PKEY_MMDEVICE_INSTANCE_ID))
            .unwrap_or_default()
    };
    let (is_bt, bt_prof) = classify_bt_from_metadata(&inst_id, &friendly);
    if is_bt && bt_prof == "HFP Hands-Free" {
        return Err("Hands-Free (HFP) telephony endpoint skipped to keep A2DP Stereo clear".to_string());
    }

    unsafe {
        // Path A: Try IAudioClient3 low-latency period for wired / built-in outputs
        if !is_bt {
            if let Ok(c3) = dev.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
                if let Ok(mix_ptr) = c3.GetMixFormat() {
                    if !mix_ptr.is_null() {
                        let wf = &*mix_ptr;
                        let dev_sr = (wf.nSamplesPerSec as i32).max(8000);
                        let usable_mix = wf.nChannels == 2
                            && wf.wBitsPerSample == 32
                            && dev_sr == target_sr
                            && is_float_format(mix_ptr);
                        if usable_mix {
                            let (mut def_p, mut fund_p, mut min_p, mut max_p) = (0u32, 0u32, 0u32, 0u32);
                            if c3
                                .GetSharedModeEnginePeriod(mix_ptr, &mut def_p, &mut fund_p, &mut min_p, &mut max_p)
                                .is_ok()
                                && min_p > 0
                                && def_p >= min_p
                            {
                                let req_p = match latency_mode {
                                    "ultra" | "low" => min_p,
                                    "smooth" | "safe" => def_p,
                                    _ => {
                                        let doubled = min_p.saturating_mul(2);
                                        if doubled <= def_p {
                                            if fund_p > 0 {
                                                let k = (doubled / fund_p).max(1);
                                                (k * fund_p).clamp(min_p, def_p)
                                            } else {
                                                doubled
                                            }
                                        } else {
                                            def_p
                                        }
                                    }
                                };
                                let ev_flags = if prefer_event_callback {
                                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                                } else {
                                    0
                                };
                                let hr = c3.InitializeSharedAudioStream(ev_flags, req_p, mix_ptr, None);
                                CoTaskMemFree(Some(mix_ptr as *const _));

                                if hr.is_ok() {
                                    if let Ok(client) = c3.cast::<IAudioClient>() {
                                        let mut ev_opt = None;
                                        let mut ev_ok = true;
                                        if prefer_event_callback {
                                            if let Some(ev) = AudioEvent::create() {
                                                if client.SetEventHandle(ev.raw()).is_ok() {
                                                    ev_opt = Some(ev);
                                                } else {
                                                    ev_ok = false;
                                                }
                                            } else {
                                                ev_ok = false;
                                            }
                                        }
                                        if ev_ok {
                                            if let (Ok(buf_frames), Some(render)) =
                                                (client.GetBufferSize(), render_service(&client))
                                            {
                                                ensure_client_session_unity(&client);
                                                let stream_lat_ms = client
                                                    .GetStreamLatency()
                                                    .map(|h| (h as f64) / 10_000.0)
                                                    .unwrap_or(0.0);
                                                let period_ms = (req_p as f64) * 1000.0 / (dev_sr as f64);
                                                return Ok(OpenedRenderClient {
                                                    _dev: dev,
                                                    client,
                                                    render,
                                                    event: ev_opt,
                                                    buf_frames,
                                                    period_frames: req_p,
                                                    dev_sr,
                                                    is_bluetooth: false,
                                                    reported_stream_latency_ms: stream_lat_ms,
                                                    period_ms,
                                                });
                                            }
                                        }
                                    }
                                }
                            } else {
                                CoTaskMemFree(Some(mix_ptr as *const _));
                            }
                        } else {
                            CoTaskMemFree(Some(mix_ptr as *const _));
                        }
                    }
                }
            }
        }

        // Path B: Standard shared-mode initialization (first try event-driven if non-BT, then polling)
        let buf_hns: i64 = if is_bt {
            match latency_mode {
                "ultra" | "low" => 750_000,
                "smooth" | "safe" => 1_400_000,
                _ => 1_000_000,
            }
        } else {
            match latency_mode {
                "ultra" | "low" => 100_000,
                "smooth" | "safe" => 240_000,
                _ => 150_000,
            }
        };

        let try_event_modes: &[bool] = if prefer_event_callback && !is_bt {
            &[true, false]
        } else {
            &[false]
        };

        let mut last_err = String::from("Could not initialize WASAPI output stream");
        for &use_ev in try_event_modes {
            let client = match dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => return Err(format!("Activate(IAudioClient) failed: {e}")),
            };
            let mut def_p_probe = 0i64;
            let mut min_p_probe = 0i64;
            let _ = client.GetDevicePeriod(Some(&mut def_p_probe), Some(&mut min_p_probe));
            let eff_buf_hns = if is_bt && def_p_probe > 0 {
                buf_hns.max(def_p_probe.saturating_mul(2))
            } else {
                buf_hns
            };
            let mut flags = if use_ev { AUDCLNT_STREAMFLAGS_EVENTCALLBACK } else { 0 };
            let mut dev_sr = target_sr.max(8000);
            let mut use_fallback = true;
            let mut mix_ptr: *mut WAVEFORMATEX = ptr::null_mut();

            if let Ok(p) = client.GetMixFormat() {
                if !p.is_null() {
                    let wf = &*p;
                    if wf.nChannels == 2 && wf.wBitsPerSample == 32 && is_float_format(p) && wf.nSamplesPerSec >= 8000 {
                        dev_sr = (wf.nSamplesPerSec as i32).max(8000);
                        mix_ptr = p;
                        use_fallback = false;
                    } else {
                        CoTaskMemFree(Some(p as *const _));
                    }
                }
            }

            let fallback_ext = make_float_stereo_format(target_sr as u32, 2);
            let fmt_to_init = if use_fallback {
                dev_sr = target_sr;
                flags |= stream_flags_autoconvert();
                &fallback_ext.Format as *const WAVEFORMATEX
            } else {
                mix_ptr as *const WAVEFORMATEX
            };

            let init_hr = client.Initialize(share_mode_shared(), flags, eff_buf_hns, 0, fmt_to_init, None);
            if !mix_ptr.is_null() {
                CoTaskMemFree(Some(mix_ptr as *const _));
            }
            if let Err(e) = init_hr {
                last_err = format!("IAudioClient::Initialize failed: {e}");
                continue;
            }

            let mut ev_opt = None;
            if use_ev {
                if let Some(ev) = AudioEvent::create() {
                    if client.SetEventHandle(ev.raw()).is_ok() {
                        ev_opt = Some(ev);
                    } else {
                        last_err = "SetEventHandle failed".to_string();
                        continue;
                    }
                } else {
                    last_err = "CreateEventW failed".to_string();
                    continue;
                }
            }

            let buf_frames = match client.GetBufferSize() {
                Ok(n) => n,
                Err(e) => {
                    last_err = format!("GetBufferSize failed: {e}");
                    continue;
                }
            };
            let Some(render) = render_service(&client) else {
                last_err = "GetService(IAudioRenderClient) failed".to_string();
                continue;
            };
            ensure_client_session_unity(&client);
            let mut def_p_hns = 100_000i64;
            let mut min_p_hns = 100_000i64;
            let _ = client.GetDevicePeriod(Some(&mut def_p_hns), Some(&mut min_p_hns));
            let eff_p_hns = if is_bt { def_p_hns } else { min_p_hns.max(30_000) };
            let period_frames = ((eff_p_hns as f64 * dev_sr as f64) / 10_000_000.0)
                .round()
                .clamp(64.0, (buf_frames.max(64)) as f64) as u32;
            let period_ms = (period_frames as f64) * 1000.0 / (dev_sr as f64);
            let stream_lat_ms = client
                .GetStreamLatency()
                .map(|h| (h as f64) / 10_000.0)
                .unwrap_or(period_ms);

            return Ok(OpenedRenderClient {
                _dev: dev,
                client,
                render,
                event: ev_opt,
                buf_frames,
                period_frames,
                dev_sr,
                is_bluetooth: is_bt,
                reported_stream_latency_ms: stream_lat_ms,
                period_ms,
            });
        }
        Err(last_err)
    }
}

pub struct OpenedCaptureClient {
    pub _dev: IMMDevice,
    pub client: IAudioClient,
    pub capture: IAudioCaptureClient,
    pub channels: usize,
    pub sample_rate: i32,
    pub is_float: bool,
    pub bits_per_sample: u16,
    pub device_name: String,
}

fn open_capture_from_dev(dev: IMMDevice, flags: u32) -> Option<OpenedCaptureClient> {
    unsafe {
        let device_name = get_friendly_name(&dev);
        let client = dev.Activate::<IAudioClient>(CLSCTX_ALL, None).ok()?;
        // Bypass Windows/OEM mic echo-cancellation (AEC) and noise suppression during acoustic speaker calibration
        // so laptop speaker tones and chirps are never attenuated -40 dB by the microphone APO.
        if flags == 0 {
            if let Ok(c2) = client.cast::<IAudioClient2>() {
                let props = AudioClientProperties {
                    cbSize: size_of::<AudioClientProperties>() as u32,
                    bIsOffload: false.into(),
                    eCategory: AudioCategory_Other,
                    Options: AUDCLNT_STREAMOPTIONS_RAW,
                };
                let _ = c2.SetClientProperties(&props);
            }
        }
        let fmt = client.GetMixFormat().ok()?;
        if fmt.is_null() {
            return None;
        }
        let wf = &*fmt;
        let channels = (wf.nChannels as usize).max(1);
        let sample_rate = (wf.nSamplesPerSec as i32).max(8000);
        let is_float = is_float_format(fmt);
        let bits_per_sample = wf.wBitsPerSample;
        let hr = client.Initialize(share_mode_shared(), flags, 250_000, 0, fmt, None);
        CoTaskMemFree(Some(fmt as *const _));
        if hr.is_err() {
            return None;
        }
        let capture = capture_service(&client)?;
        Some(OpenedCaptureClient {
            _dev: dev,
            client,
            capture,
            channels,
            sample_rate,
            is_float,
            bits_per_sample,
            device_name,
        })
    }
}

/// Opens the default Windows recording microphone for brief acoustic sync calibration.
pub fn open_default_mic_capture(en: &IMMDeviceEnumerator) -> Option<OpenedCaptureClient> {
    unsafe {
        let dev = en.GetDefaultAudioEndpoint(eCapture, eConsole).ok()?;
        open_capture_from_dev(dev, 0)
    }
}

#[cfg(test)]
pub fn open_loopback_capture(en: &IMMDeviceEnumerator, dev_id: &str) -> Option<OpenedCaptureClient> {
    let dev = get_device_by_id(en, dev_id)?;
    open_capture_from_dev(dev, stream_flag_loopback())
}

#[allow(dead_code)]
fn _ignore_rpc_mode(_hr: HRESULT) -> bool {
    _hr == RPC_E_CHANGED_MODE
}

#[implement(IMMNotificationClient)]
struct EndpointNotifyClient {
    router_dirty: Arc<AtomicBool>,
    ui_dirty: Arc<AtomicBool>,
}

impl EndpointNotifyClient {
    fn notify(&self) {
        self.router_dirty.store(true, Ordering::Relaxed);
        self.ui_dirty.store(true, Ordering::Relaxed);
    }
}

impl IMMNotificationClient_Impl for EndpointNotifyClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        self.notify();
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        self.notify();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        self.notify();
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        self.notify();
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

/// Watches Windows Core Audio endpoint add/remove/state changes in real time.
pub struct AudioDeviceWatcher {
    stop_tx: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl AudioDeviceWatcher {
    pub fn start(router_dirty: Arc<AtomicBool>, ui_dirty: Arc<AtomicBool>) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("CenterStageDeviceWatcher".to_string())
            .spawn(move || {
                let _com = ComGuard::enter();
                let Ok(en) = create_enumerator() else {
                    return;
                };
                let client: IMMNotificationClient = EndpointNotifyClient {
                    router_dirty,
                    ui_dirty,
                }
                .into();
                unsafe {
                    if en.RegisterEndpointNotificationCallback(&client).is_err() {
                        return;
                    }
                    while rx.recv_timeout(Duration::from_millis(400)).is_err() {}
                    let _ = en.UnregisterEndpointNotificationCallback(&client);
                }
            })
            .ok();
        Self {
            stop_tx: Some(tx),
            handle,
        }
    }
}

impl Drop for AudioDeviceWatcher {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Extracts the inner device model name from Windows wrappers like `"Headphones (X1)"`
/// so generic OS prefixes never trick stereo detection into calling mono BT cubes 2-ch.
fn extract_device_product_token(name: &str) -> String {
    let trimmed = name.trim();
    if let (Some(open), Some(close)) = (trimmed.find('('), trimmed.rfind(')')) {
        if close > open + 1 {
            let inner = trimmed[open + 1..close].trim();
            if !inner.is_empty() {
                return inner.to_lowercase();
            }
        }
    }
    trimmed.to_lowercase()
}

/// Scans physical speaker channel count accurately: Windows forces every Bluetooth A2DP sink to
/// report `nChannels = 2`, even for single-speaker mono BT cubes like `X1` / `BT SPEAKER`.
pub fn infer_physical_channel_count(
    is_bluetooth: bool,
    raw_channels: i32,
    name: &str,
    bt_profile: &str,
) -> i32 {
    let ch = raw_channels.max(1);
    if !is_bluetooth || ch <= 1 || ch >= 6 {
        return ch;
    }
    if bt_profile.to_ascii_uppercase().contains("HFP") {
        return 1;
    }
    let product = extract_device_product_token(name);
    let stereo_bt_signatures = [
        "earbud",
        "earphone",
        "airpod",
        "pods",
        "buds",
        "airdopes",
        "tws",
        "neckband",
        "headset",
        "headphone",
        "over-ear",
        "on-ear",
        "in-ear",
        "soundbar",
        "wh-1000",
        "wf-1000",
        "wh-ch",
        "qc35",
        "qc45",
        "quietcomfort",
        "beats",
        "studio3",
        "solo3",
        "solo4",
        "soundcore r",
        "soundcore p",
        "soundcore q",
        "r50i",
        "p20i",
        "space one",
        "liberty",
        "stereo",
        "2.0",
        "boombox",
        "xtreme",
        "motion boom",
        "motion+",
    ];
    if stereo_bt_signatures.iter().any(|kw| product.contains(kw)) {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_bt_mac_from_bthenum_instance_ids() {
        let a2dp_id = "{1}.BTHENUM\\{0000110B-0000-1000-8000-00805F9B34FB}_VID&000105D6_PID&000A\\8&1F4C6EF2&0&3BC88E486C5D_C00000000";
        assert_eq!(extract_bt_mac_from_str(a2dp_id).as_deref(), Some("3BC88E486C5D"));

        let dev_id = "BTHENUM\\DEV_F4B62D6B62D4\\8&1F4C6EF2&0&BLUETOOTHDEVICE_F4B62D6B62D4";
        assert_eq!(extract_bt_mac_from_str(dev_id).as_deref(), Some("F4B62D6B62D4"));

        let wired_id = "{1}.HDAUDIO\\FUNC_01&VEN_10EC&DEV_0269&SUBSYS_2782A258&REV_1002\\5&38F6AED7&0&0001";
        assert_eq!(extract_bt_mac_from_str(wired_id), None);
    }

    #[test]
    fn test_classify_bt_from_metadata_handles_generic_names_like_x1() {
        let x1_a2dp = "{1}.BTHENUM\\{0000110B-0000-1000-8000-00805F9B34FB}_VID&000105D6_PID&000A\\8&1F4C6EF2&0&3BC88E486C5D_C00000000";
        assert_eq!(
            classify_bt_from_metadata(x1_a2dp, "Headphones (X1)"),
            (true, "A2DP Stereo")
        );

        let x1_hfp = "{1}.BTHHFENUM\\BTHHFPAUDIO\\9&9064E8&0&97";
        assert_eq!(
            classify_bt_from_metadata(x1_hfp, "Headset (X1 Hands-Free)"),
            (true, "HFP Hands-Free")
        );

        let realtek_wired = "{1}.HDAUDIO\\FUNC_01&VEN_10EC&DEV_0269&SUBSYS_2782A258&REV_1002\\5&38F6AED7&0&0001";
        assert_eq!(
            classify_bt_from_metadata(realtek_wired, "Headphones (Realtek(R) Audio)"),
            (false, "")
        );
    }

    #[test]
    fn test_infer_physical_channel_count_detects_mono_bt_cubes_vs_stereo() {
        // Realtek built-in laptop speakers report 2 real channels
        assert_eq!(infer_physical_channel_count(false, 2, "Speakers (Realtek(R) Audio)", ""), 2);
        // Single-driver portable BT speakers (Windows wraps in "Headphones (...)") scan as 1-ch Mono
        assert_eq!(infer_physical_channel_count(true, 2, "Headphones (X1)", "A2DP Stereo"), 1);
        assert_eq!(infer_physical_channel_count(true, 2, "Headphones (BT SPEAKER)", "A2DP Stereo"), 1);
        assert_eq!(infer_physical_channel_count(true, 2, "Headphones (TR-SP912)", "A2DP Stereo"), 1);
        assert_eq!(infer_physical_channel_count(true, 2, "Headset (X1 Hands-Free)", "HFP Hands-Free"), 1);
        // True stereo BT earbuds / over-ear headphones stay 2-ch Stereo
        assert_eq!(infer_physical_channel_count(true, 2, "Headphones (boAt Airdopes 161)", "A2DP Stereo"), 2);
        assert_eq!(infer_physical_channel_count(true, 2, "Headphones (soundcore R50i NC)", "A2DP Stereo"), 2);
        assert_eq!(infer_physical_channel_count(true, 2, "Headphones (WH-1000XM5 Stereo)", "A2DP Stereo"), 2);

        // Session volume restore guard safely handles empty or missing IDs
        assert_eq!(restore_own_process_session_volumes(&[]), 0);
        assert_eq!(restore_own_process_session_volumes(&["nonexistent-id".to_string()]), 0);
        assert!(set_render_endpoint_volume_pct("", 50).is_err());
        assert!(set_render_endpoint_mute("", true).is_err());
    }
}
