use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Mutex;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::models::MediaTrackInfo;

const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Clone, Debug, Default)]
pub struct MediaProbeResult {
    pub duration_sec: f64,
    pub has_video: bool,
    pub video_codec: String,
    pub width: i32,
    pub height: i32,
    pub needs_remux: bool,
    pub needs_transcode: bool,
    pub audio_tracks: Vec<MediaTrackInfo>,
    pub subtitle_tracks: Vec<MediaTrackInfo>,
}

static FFMPEG_PATHS: Mutex<Option<(String, String)>> = Mutex::new(None);

pub fn ffmpeg_path() -> String {
    get_ffmpeg_paths().0
}

pub fn ffprobe_path() -> String {
    get_ffmpeg_paths().1
}

pub fn refresh_ffmpeg_paths() -> bool {
    let paths = (find_exe("ffmpeg.exe"), find_exe("ffprobe.exe"));
    let ok = !paths.0.is_empty();
    *FFMPEG_PATHS.lock().unwrap() = Some(paths);
    ok
}

fn get_ffmpeg_paths() -> (String, String) {
    let mut guard = FFMPEG_PATHS.lock().unwrap();
    if let Some(ref cached) = *guard {
        return cached.clone();
    }
    let paths = (find_exe("ffmpeg.exe"), find_exe("ffprobe.exe"));
    *guard = Some(paths.clone());
    paths
}

fn find_exe(exe_name: &str) -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local_cand = dir.join(exe_name);
            if local_cand.is_file() {
                return local_cand.to_string_lossy().into_owned();
            }
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in path_env.split(';') {
            let trimmed = dir.trim();
            if trimmed.is_empty() {
                continue;
            }
            let cand = Path::new(trimmed).join(exe_name);
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let wg = Path::new(&local).join("Microsoft").join("WinGet").join("Packages");
        if wg.is_dir() {
            if let Some(hit) = find_recursive(&wg, exe_name, 5) {
                return hit.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

fn find_recursive(dir: &Path, target: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name.eq_ignore_ascii_case(target) {
                    return Some(p);
                }
            }
        } else if p.is_dir() {
            if let Some(hit) = find_recursive(&p, target, depth - 1) {
                return Some(hit);
            }
        }
    }
    None
}

pub fn probe_media(file_path: &str) -> MediaProbeResult {
    let mut res = MediaProbeResult::default();
    let p = Path::new(file_path);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();

    let browser_native = matches!(ext.as_str(), ".mp4" | ".m4v" | ".webm" | ".mov");
    let is_video_ext = browser_native
        || matches!(ext.as_str(), ".mkv" | ".avi" | ".ts" | ".m2ts" | ".wmv" | ".flv");

    let ffprobe = ffprobe_path();
    if ffprobe.is_empty() || !p.is_file() {
        res.has_video = is_video_ext;
        res.needs_remux = is_video_ext && !browser_native;
        return res;
    }

    let output = Command::new(ffprobe)
        .args(["-v", "quiet", "-print_format", "json", "-show_format", "-show_streams", file_path])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(out) = output else { return res; };
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return res;
    };

    if let Some(dur_str) = root.get("format").and_then(|f| f.get("duration")).and_then(|v| v.as_str()) {
        if let Ok(d) = dur_str.parse::<f64>() {
            res.duration_sec = d;
        }
    }

    if let Some(streams) = root.get("streams").and_then(|s| s.as_array()) {
        let mut aud_idx = 0i32;
        let mut sub_idx = 0i32;
        for s in streams {
            let ctype = s.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
            let cname = s
                .get("codec_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let s_index = s.get("index").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let tags = s.get("tags");
            let lang = tags
                .and_then(|t| t.get("language"))
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
                .unwrap_or("und")
                .to_string();
            let title = tags
                .and_then(|t| t.get("title"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if ctype == "video" && !res.has_video {
                let attached = s
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    == 1;
                if !attached {
                    res.has_video = true;
                    res.video_codec = cname.clone();
                    res.width = s.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    res.height = s.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    let browser_codec = matches!(cname.as_str(), "h264" | "hevc" | "vp9" | "vp8" | "av1");
                    res.needs_transcode = !browser_codec;
                    res.needs_remux = !browser_native || res.needs_transcode;
                }
            } else if ctype == "audio" {
                let ch = s.get("channels").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
                let lay = s
                    .get("channel_layout")
                    .and_then(|v| v.as_str())
                    .filter(|x| !x.is_empty())
                    .map(|x| x.to_string())
                    .unwrap_or_else(|| describe_layout_short(ch));
                res.audio_tracks.push(MediaTrackInfo {
                    index: aud_idx,
                    stream_index: s_index,
                    language: lang,
                    title,
                    codec: cname.to_uppercase(),
                    channels: ch,
                    channel_layout: lay,
                    is_text_subtitle: false,
                });
                aud_idx += 1;
            } else if ctype == "subtitle" {
                let is_text = matches!(
                    cname.as_str(),
                    "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text"
                );
                res.subtitle_tracks.push(MediaTrackInfo {
                    index: sub_idx,
                    stream_index: s_index,
                    language: lang,
                    title,
                    codec: cname.to_uppercase(),
                    channels: 0,
                    channel_layout: String::new(),
                    is_text_subtitle: is_text,
                });
                sub_idx += 1;
            }
        }
    }

    res
}

fn describe_layout_short(ch: i32) -> String {
    match ch {
        1 => "1.0 Mono".to_string(),
        2 => "2.0 Stereo".to_string(),
        6 => "5.1 Surround".to_string(),
        8 => "7.1 Surround".to_string(),
        _ => format!("{ch}ch"),
    }
}

fn describe_layout(ch: i32, codec: &str) -> String {
    let suffix = if codec.is_empty() {
        String::new()
    } else {
        format!(" {codec}")
    };
    match ch {
        1 => format!("1.0 Mono{suffix}"),
        2 => format!("2.0 Stereo{suffix}"),
        3 => format!("2.1 / 3.0{suffix}"),
        4 => format!("4.0 Quad{suffix}"),
        5 => format!("5.0 Surround{suffix}"),
        6 => format!("5.1 Surround (FL/FR/FC/LFE/SL/SR){suffix}"),
        8 => format!("7.1 Surround{suffix}"),
        _ => format!("{ch} Channels{suffix}"),
    }
}

enum DecoderBackend {
    Ffmpeg {
        child: Option<Child>,
        stdout: Option<ChildStdout>,
        byte_buf: Vec<u8>,
    },
    Wav(WavReader),
}

struct WavReader {
    file: File,
    data_offset: u64,
    _data_bytes: u64,
    src_channels: usize,
    out_channels: usize,
    /// Maps canonical `[FL, FR, FC, LFE, SL, SR, BL, BR]` output index -> WAV source channel index (or -1 = silence).
    ch_map: [i8; 8],
    src_sr: u32,
    target_sr: u32,
    bits_per_sample: u16,
    is_float: bool,
    src_frames_total: u64,
    src_cursor: f64,
    raw_buf: Vec<u8>,
    frame_buf: Vec<f32>,
    eof: bool,
}

fn canonical_ffmpeg_layout(src_ch: i32) -> (i32, &'static str) {
    if src_ch >= 8 {
        (8, "7.1")
    } else if src_ch >= 3 {
        // Canonical 5.1(side) order [FL, FR, FC, LFE, SL, SR] preserves 3.0/4.0/4.1/5.0/5.1 discretely.
        (6, "5.1(side)")
    } else if src_ch == 1 {
        (1, "mono")
    } else {
        (2, "stereo")
    }
}

fn build_wav_channel_map(src_ch: usize, mask: u32) -> (usize, [i8; 8]) {
    let mut map = [-1i8; 8];
    if src_ch == 1 {
        map[0] = 0;
        return (1, map);
    }
    if src_ch == 2 {
        map[0] = 0;
        map[1] = 1;
        return (2, map);
    }

    let eff_mask = if mask != 0 && (mask.count_ones() as usize) >= src_ch.min(8) {
        mask
    } else {
        match src_ch {
            3 => 0x0007, // FL|FR|FC
            4 => 0x0033, // FL|FR|BL|BR (Quad)
            5 => 0x0607, // FL|FR|FC|SL|SR (5.0 side)
            6 => 0x060F, // FL|FR|FC|LFE|SL|SR (5.1 side)
            _ => 0x063F, // FL|FR|FC|LFE|BL|BR|SL|SR (7.1)
        }
    };

    // Bit positions in WAVEFORMATEXTENSIBLE dwChannelMask (LSB -> MSB) give source channel order.
    let mut bit_order = [0u32; 32];
    let mut pos = 0i8;
    for bit in 0..18u32 {
        if (eff_mask & (1u32 << bit)) != 0 {
            if (pos as usize) < src_ch {
                bit_order[bit as usize] = (pos as u32) + 1;
            }
            pos += 1;
        }
    }
    let idx_of = |spk_bit: usize| -> i8 {
        let v = bit_order[spk_bit];
        if v > 0 { (v - 1) as i8 } else { -1 }
    };

    let fl = idx_of(0); // SPEAKER_FRONT_LEFT (0x1)
    let fr = idx_of(1); // SPEAKER_FRONT_RIGHT (0x2)
    let fc = idx_of(2); // SPEAKER_FRONT_CENTER (0x4)
    let lfe = idx_of(3); // SPEAKER_LOW_FREQUENCY (0x8)
    let bl = idx_of(4); // SPEAKER_BACK_LEFT (0x10)
    let br = idx_of(5); // SPEAKER_BACK_RIGHT (0x20)
    let sl = idx_of(9); // SPEAKER_SIDE_LEFT (0x200)
    let sr = idx_of(10); // SPEAKER_SIDE_RIGHT (0x400)

    if src_ch >= 8 {
        map[0] = fl;
        map[1] = fr;
        map[2] = fc;
        map[3] = lfe;
        map[4] = bl;
        map[5] = br;
        map[6] = sl;
        map[7] = sr;
        (8, map)
    } else {
        map[0] = fl;
        map[1] = fr;
        map[2] = fc;
        map[3] = lfe;
        map[4] = if sl >= 0 { sl } else { bl };
        map[5] = if sr >= 0 { sr } else { br };
        (6, map)
    }
}

impl WavReader {
    fn open(path: &str, target_sr: u32) -> Result<Self, String> {
        let mut f = File::open(path).map_err(|e| format!("Could not open WAV: {e}"))?;
        let mut hdr = [0u8; 12];
        f.read_exact(&mut hdr).map_err(|e| format!("Invalid WAV header: {e}"))?;
        if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
            return Err("Not a RIFF/WAVE file.".to_string());
        }

        let mut fmt_tag = 1u16;
        let mut ch = 2u16;
        let mut sr = 48000u32;
        let mut bps = 16u16;
        let mut channel_mask = 0u32;
        let mut data_off = 0u64;
        let mut data_len = 0u64;

        loop {
            let mut chdr = [0u8; 8];
            if f.read_exact(&mut chdr).is_err() {
                break;
            }
            let csize = u32::from_le_bytes([chdr[4], chdr[5], chdr[6], chdr[7]]) as u64;
            if &chdr[0..4] == b"fmt " {
                let mut fbuf = vec![0u8; csize.min(64) as usize];
                f.read_exact(&mut fbuf).map_err(|e| format!("WAV fmt read error: {e}"))?;
                if fbuf.len() >= 16 {
                    fmt_tag = u16::from_le_bytes([fbuf[0], fbuf[1]]);
                    ch = u16::from_le_bytes([fbuf[2], fbuf[3]]);
                    sr = u32::from_le_bytes([fbuf[4], fbuf[5], fbuf[6], fbuf[7]]);
                    bps = u16::from_le_bytes([fbuf[14], fbuf[15]]);
                    if fmt_tag == 0xFFFE && fbuf.len() >= 40 {
                        channel_mask = u32::from_le_bytes([fbuf[20], fbuf[21], fbuf[22], fbuf[23]]);
                        fmt_tag = u16::from_le_bytes([fbuf[24], fbuf[25]]);
                    }
                }
                if csize > fbuf.len() as u64 {
                    let _ = f.seek(SeekFrom::Current((csize - fbuf.len() as u64) as i64));
                }
            } else if &chdr[0..4] == b"data" {
                data_off = f.stream_position().unwrap_or(0);
                data_len = csize;
                break;
            } else {
                let _ = f.seek(SeekFrom::Current(csize as i64));
            }
            if csize % 2 == 1 {
                let _ = f.seek(SeekFrom::Current(1));
            }
        }

        if data_len == 0 || ch == 0 || sr == 0 {
            return Err("No valid PCM data found in WAV.".to_string());
        }
        let bytes_per_frame = (ch as u64) * ((bps as u64) / 8);
        if bytes_per_frame == 0 {
            return Err("Unsupported WAV bit depth.".to_string());
        }
        let src_frames_total = data_len / bytes_per_frame;
        let _ = f.seek(SeekFrom::Start(data_off));
        let (out_channels, ch_map) = build_wav_channel_map(ch as usize, channel_mask);

        Ok(Self {
            file: f,
            data_offset: data_off,
            _data_bytes: data_len,
            src_channels: ch as usize,
            out_channels,
            ch_map,
            src_sr: sr,
            target_sr,
            bits_per_sample: bps,
            is_float: fmt_tag == 3,
            src_frames_total,
            src_cursor: 0.0,
            raw_buf: Vec::new(),
            frame_buf: Vec::new(),
            eof: false,
        })
    }

    fn seek(&mut self, seconds: f64) {
        let s = seconds.max(0.0);
        let idx = (s * self.src_sr as f64) as u64;
        self.src_cursor = (idx.min(self.src_frames_total)) as f64;
        self.eof = idx >= self.src_frames_total;
    }

    fn read_frames(&mut self, dest: &mut [f32], frames_requested: usize) -> usize {
        if self.eof {
            dest[..frames_requested * self.out_channels].fill(0.0);
            return 0;
        }
        let ratio = (self.src_sr as f64) / (self.target_sr as f64);
        let start_frame = self.src_cursor.floor() as u64;
        if start_frame >= self.src_frames_total {
            self.eof = true;
            dest[..frames_requested * self.out_channels].fill(0.0);
            return 0;
        }
        let needed_src = (((frames_requested as f64) * ratio).ceil() as u64 + 2)
            .min(self.src_frames_total - start_frame) as usize;
        let bpf = self.src_channels * (self.bits_per_sample as usize / 8);
        let byte_need = needed_src * bpf;
        if self.raw_buf.len() < byte_need {
            self.raw_buf.resize(byte_need, 0);
        }
        let _ = self.file.seek(SeekFrom::Start(self.data_offset + start_frame * (bpf as u64)));
        let mut got_bytes = 0usize;
        while got_bytes < byte_need {
            match self.file.read(&mut self.raw_buf[got_bytes..byte_need]) {
                Ok(0) => break,
                Ok(n) => got_bytes += n,
                Err(_) => break,
            }
        }
        let got_src = got_bytes / bpf;
        if got_src == 0 {
            self.eof = true;
            dest[..frames_requested * self.out_channels].fill(0.0);
            return 0;
        }
        let flt_need = got_src * self.src_channels;
        if self.frame_buf.len() < flt_need {
            self.frame_buf.resize(flt_need, 0.0);
        }
        for i in 0..flt_need {
            self.frame_buf[i] = match (self.is_float, self.bits_per_sample) {
                (true, 32) => {
                    let b = &self.raw_buf[i * 4..i * 4 + 4];
                    f32::from_le_bytes([b[0], b[1], b[2], b[3]])
                }
                (false, 16) => {
                    let b = &self.raw_buf[i * 2..i * 2 + 2];
                    i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0
                }
                (false, 24) => {
                    let b = &self.raw_buf[i * 3..i * 3 + 3];
                    let v = ((b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16)) << 8 >> 8;
                    v as f32 / 8388608.0
                }
                (false, 32) => {
                    let b = &self.raw_buf[i * 4..i * 4 + 4];
                    i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2147483648.0
                }
                _ => 0.0,
            };
        }

        let mut produced = 0usize;
        for out_i in 0..frames_requested {
            let rel = self.src_cursor - start_frame as f64;
            let idx0 = rel.floor() as isize;
            if idx0 < 0 || (idx0 as usize) >= got_src {
                self.eof = true;
                break;
            }
            let i0 = idx0 as usize;
            let i1 = (i0 + 1).min(got_src - 1);
            let frac = (rel - (idx0 as f64)) as f32;
            for oc in 0..self.out_channels {
                let sc = self.ch_map[oc];
                dest[out_i * self.out_channels + oc] = if sc >= 0 {
                    let su = sc as usize;
                    let s0 = self.frame_buf[i0 * self.src_channels + su];
                    let s1 = self.frame_buf[i1 * self.src_channels + su];
                    s0 + (s1 - s0) * frac
                } else {
                    0.0
                };
            }
            self.src_cursor += ratio;
            produced += 1;
            if self.src_cursor >= self.src_frames_total as f64 {
                self.eof = true;
                break;
            }
        }
        if produced < frames_requested {
            dest[produced * self.out_channels..frames_requested * self.out_channels].fill(0.0);
        }
        produced
    }
}

pub struct MediaDecoder {
    backend: DecoderBackend,
    pub file_path: String,
    pub channels: i32,
    pub sample_rate: i32,
    pub duration_sec: f64,
    pub channel_layout: String,
    pub decoder_name: String,
    pub end_of_stream: bool,
    pub audio_track_index: i32,
    pub probe: MediaProbeResult,
    target_sr: i32,
    base_pos_sec: f64,
    frames_emitted: u64,
}

impl MediaDecoder {
    pub fn position_sec(&self) -> f64 {
        let rate = self.sample_rate.max(1) as f64;
        self.base_pos_sec + (self.frames_emitted as f64) / rate
    }

    pub fn open(path: &str, target_sr: i32, preferred_track: i32) -> Result<Self, String> {
        if path.is_empty() || !Path::new(path).is_file() {
            return Err(format!("Audio/video file not found: {path}"));
        }
        let probe = probe_media(path);
        let has_ffmpeg = !ffmpeg_path().is_empty();

        let mut chosen_track = preferred_track;
        if !probe.audio_tracks.is_empty() {
            if chosen_track < 0 || (chosen_track as usize) >= probe.audio_tracks.len() {
                chosen_track = 0;
                let mut best_ch = probe.audio_tracks[0].channels;
                for i in 1..probe.audio_tracks.len() {
                    if probe.audio_tracks[i].channels > best_ch {
                        best_ch = probe.audio_tracks[i].channels;
                        chosen_track = i as i32;
                    }
                }
            }
        } else {
            chosen_track = 0;
        }

        let is_wav = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("wav"))
            .unwrap_or(false);

        if is_wav && (!has_ffmpeg || (!probe.has_video && probe.audio_tracks.len() <= 1)) {
            if let Ok(wav) = WavReader::open(path, target_sr as u32) {
                let ch = wav.out_channels as i32;
                let dur = (wav.src_frames_total as f64) / (wav.src_sr.max(1) as f64);
                return Ok(Self {
                    backend: DecoderBackend::Wav(wav),
                    file_path: path.to_string(),
                    channels: ch,
                    sample_rate: target_sr,
                    duration_sec: if probe.duration_sec > 0.0 { probe.duration_sec } else { dur },
                    channel_layout: describe_layout(ch, "PCM"),
                    decoder_name: "Native Rust WAV PCM".to_string(),
                    end_of_stream: false,
                    audio_track_index: chosen_track,
                    probe,
                    target_sr,
                    base_pos_sec: 0.0,
                    frames_emitted: 0,
                });
            }
        }

        if !has_ffmpeg {
            return Err("ffmpeg.exe not found on PATH or WinGet Packages.".to_string());
        }

        Self::open_ffmpeg(path, target_sr, probe, chosen_track, 0.0)
    }

    fn open_ffmpeg(
        path: &str,
        target_sr: i32,
        probe: MediaProbeResult,
        track_idx: i32,
        start_sec: f64,
    ) -> Result<Self, String> {
        let mut src_ch = 2i32;
        let mut src_codec = String::new();
        if let Some(tr) = probe.audio_tracks.get(track_idx as usize) {
            src_ch = tr.channels;
            src_codec = tr.codec.clone();
        }
        let (out_ch, layout_arg) = canonical_ffmpeg_layout(src_ch);

        let af = format!("aresample={target_sr},aformat=sample_fmts=flt:channel_layouts={layout_arg}");
        let (child, stdout) = spawn_ffmpeg_pcm(path, track_idx, start_sec, &af)?;

        let dec_name = if out_ch >= 6 {
            if src_codec.is_empty() {
                "FFmpeg Discrete 5.1/7.1".to_string()
            } else {
                format!("FFmpeg Discrete {src_codec} 5.1/7.1")
            }
        } else {
            format!("FFmpeg {src_codec}")
        };

        Ok(Self {
            backend: DecoderBackend::Ffmpeg {
                child: Some(child),
                stdout: Some(stdout),
                byte_buf: Vec::new(),
            },
            file_path: path.to_string(),
            channels: out_ch,
            sample_rate: target_sr,
            duration_sec: probe.duration_sec,
            channel_layout: describe_layout(out_ch, &src_codec),
            decoder_name: dec_name,
            end_of_stream: false,
            audio_track_index: track_idx,
            probe,
            target_sr,
            base_pos_sec: start_sec.max(0.0),
            frames_emitted: 0,
        })
    }

    pub fn seek(&mut self, seconds: f64) {
        let mut s = seconds.max(0.0);
        if self.duration_sec > 0.0 && s > self.duration_sec {
            s = self.duration_sec;
        }
        self.base_pos_sec = s;
        self.frames_emitted = 0;
        self.end_of_stream = false;

        match &mut self.backend {
            DecoderBackend::Wav(wav) => wav.seek(s),
            DecoderBackend::Ffmpeg { child, stdout, .. } => {
                *stdout = None;
                if let Some(mut c) = child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                let (_c, layout_arg) = canonical_ffmpeg_layout(self.channels);
                let af = format!(
                    "aresample={},aformat=sample_fmts=flt:channel_layouts={layout_arg}",
                    self.target_sr
                );
                if let Ok((new_c, new_out)) =
                    spawn_ffmpeg_pcm(&self.file_path, self.audio_track_index, s, &af)
                {
                    *child = Some(new_c);
                    *stdout = Some(new_out);
                } else {
                    self.end_of_stream = true;
                }
            }
        }
    }

    pub fn read_frames(&mut self, dest: &mut [f32], frames_requested: usize) -> usize {
        let ch = self.channels.max(1) as usize;
        if self.end_of_stream {
            dest[..frames_requested * ch].fill(0.0);
            return 0;
        }
        match &mut self.backend {
            DecoderBackend::Wav(wav) => {
                let got = wav.read_frames(dest, frames_requested);
                self.frames_emitted += got as u64;
                if wav.eof && got < frames_requested {
                    self.end_of_stream = true;
                }
                got
            }
            DecoderBackend::Ffmpeg { stdout, byte_buf, .. } => {
                let Some(out) = stdout.as_mut() else {
                    self.end_of_stream = true;
                    dest[..frames_requested * ch].fill(0.0);
                    return 0;
                };
                let bpf = ch * 4;
                let wanted = frames_requested * bpf;
                if byte_buf.len() < wanted {
                    byte_buf.resize(wanted, 0);
                }
                let mut total = 0usize;
                while total < wanted {
                    match out.read(&mut byte_buf[total..wanted]) {
                        Ok(0) | Err(_) => {
                            self.end_of_stream = true;
                            break;
                        }
                        Ok(n) => total += n,
                    }
                }
                let got = total / bpf;
                for i in 0..(got * ch) {
                    let b = &byte_buf[i * 4..i * 4 + 4];
                    dest[i] = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
                self.frames_emitted += got as u64;
                if got < frames_requested {
                    dest[(got * ch)..(frames_requested * ch)].fill(0.0);
                }
                got
            }
        }
    }
}

impl Drop for MediaDecoder {
    fn drop(&mut self) {
        if let DecoderBackend::Ffmpeg { child, stdout, .. } = &mut self.backend {
            *stdout = None;
            if let Some(mut c) = child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

fn spawn_ffmpeg_pcm(
    path: &str,
    track_idx: i32,
    start_sec: f64,
    af: &str,
) -> Result<(Child, ChildStdout), String> {
    let ff = ffmpeg_path();
    if ff.is_empty() {
        return Err("ffmpeg.exe unavailable".to_string());
    }
    let mut cmd = Command::new(ff);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if start_sec > 0.01 {
        cmd.args(["-ss", &format!("{start_sec:.3}")]);
    }
    let map_arg = format!("0:a:{track_idx}");
    cmd.args([
        "-i",
        path,
        "-vn",
        "-sn",
        "-dn",
        "-map",
        &map_arg,
        "-af",
        af,
        "-acodec",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn FFmpeg: {e}"))?;
    let stdout = child.stdout.take().ok_or_else(|| "FFmpeg stdout missing".to_string())?;
    Ok((child, stdout))
}

#[allow(dead_code)]
fn _unused(_m: HashMap<String, String>) {}
