use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;

use windows::core::{GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};

use crate::models::AudioDeviceInfo;

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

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

pub fn get_friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store): windows::core::Result<IPropertyStore> = dev.OpenPropertyStore(STGM_READ) else {
            return "Audio Device".to_string();
        };
        let Ok(pv) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) else {
            return "Audio Device".to_string();
        };
        let out = match PropVariantToStringAlloc(&pv) {
            Ok(pwstr) => pwstr_to_string_and_free(pwstr),
            Err(_) => String::new(),
        };
        if out.is_empty() {
            "Audio Device".to_string()
        } else {
            out
        }
    }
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

    enum_flow(&en, eRender, "render", &default_id, &mut results);
    enum_flow(&en, eCapture, "capture", "", &mut results);
    (results, default_id)
}

fn enum_flow(
    en: &IMMDeviceEnumerator,
    flow: windows::Win32::Media::Audio::EDataFlow,
    flow_name: &str,
    default_id: &str,
    list: &mut Vec<AudioDeviceInfo>,
) {
    unsafe {
        let Ok(col): windows::core::Result<IMMDeviceCollection> =
            en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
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
        let name = get_friendly_name(dev);
        let lower = name.to_lowercase();

        let is_bt = flow_name == "render"
            && (lower.contains("bt ")
                || lower.contains("tr-sp")
                || lower.contains("x1")
                || lower.contains("bluetooth")
                || lower.contains("hands-free"));
        let is_ext = flow_name == "render"
            && (lower.contains("headphone")
                || lower.contains("usb")
                || lower.contains("hdmi")
                || lower.contains("earpod")
                || lower.contains("line out"));
        let is_lap = flow_name == "render" && lower.contains("speaker") && !is_ext;

        let mut info = AudioDeviceInfo {
            id: id.clone(),
            name,
            flow: flow_name.to_string(),
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            is_default: !default_id.is_empty() && id.eq_ignore_ascii_case(default_id),
            min_period_ms: 0.0,
            default_period_ms: 0.0,
            is_external_hint: is_ext,
            is_laptop_hint: is_lap,
            is_bluetooth: is_bt,
            win_volume_pct: 100,
            win_muted: false,
        };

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
                    info.channels = wf.nChannels as i32;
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

        Some(info)
    }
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
    changed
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

#[allow(dead_code)]
fn _ignore_rpc_mode(_hr: HRESULT) -> bool {
    _hr == RPC_E_CHANGED_MODE
}
