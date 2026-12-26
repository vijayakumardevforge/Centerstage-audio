use std::fs;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

use crate::media_decoder::{ffmpeg_path, ffprobe_path};
use crate::models::MediaState;

const PREVIEW_FPS: f64 = 24.0;
const MAX_FRAME_WIDTH: u32 = 960;

#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleCue {
    pub start_sec: f64,
    pub end_sec: f64,
    pub text: String,
}

struct DecodedFrame {
    pts_sec: f64,
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

struct FrameStreamWorker {
    stop_flag: Arc<AtomicBool>,
    rx: Receiver<DecodedFrame>,
    join: Option<JoinHandle<()>>,
}

impl FrameStreamWorker {
    fn spawn(path: &str, start_sec: f64, width: usize, height: usize) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        // Bounded sync channel so FFmpeg backpressures cleanly instead of buffering gigabytes
        let (tx, rx) = mpsc::sync_channel::<DecodedFrame>(6);
        let path_own = path.to_string();

        let join = thread::spawn(move || {
            let ff = ffmpeg_path();
            let ss_str = format!("{:.3}", start_sec.max(0.0));
            let vf_str = format!("fps={PREVIEW_FPS},scale={width}:{height}");
            let mut cmd = Command::new(ff);
            cmd.args([
                "-v",
                "error",
                "-ss",
                &ss_str,
                "-i",
                &path_own,
                "-an",
                "-sn",
                "-vf",
                &vf_str,
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);

            let Ok(mut child) = cmd.spawn() else {
                return;
            };
            let Some(mut stdout) = child.stdout.take() else {
                kill_child(&mut child);
                return;
            };

            let frame_bytes = width.saturating_mul(height).saturating_mul(3);
            if frame_bytes == 0 {
                kill_child(&mut child);
                return;
            }

            let mut frame_idx = 0u64;
            let mut buf = vec![0u8; frame_bytes];
            while !stop_clone.load(Ordering::Relaxed) {
                let mut got = 0usize;
                while got < frame_bytes && !stop_clone.load(Ordering::Relaxed) {
                    match stdout.read(&mut buf[got..]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(_) => {
                            got = 0;
                            break;
                        }
                    }
                }
                if got < frame_bytes || stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                let pts_sec = start_sec + (frame_idx as f64) / PREVIEW_FPS;
                frame_idx += 1;
                let frame = DecodedFrame {
                    pts_sec,
                    width,
                    height,
                    rgb: buf.clone(),
                };
                if tx.send(frame).is_err() {
                    break;
                }
            }
            kill_child(&mut child);
        });

        Self {
            stop_flag,
            rx,
            join: Some(join),
        }
    }

    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        while self.rx.try_recv().is_ok() {}
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for FrameStreamWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Native Rust video preview decoder + SRT/VTT subtitle overlay synced to MediaState.
pub struct NativeVideoPlayer {
    loaded_version: i32,
    loaded_path: String,
    video_w: usize,
    video_h: usize,
    stream: Option<FrameStreamWorker>,
    pending_frame: Option<DecodedFrame>,
    last_frame_pts: f64,
    texture: Option<TextureHandle>,
    sub_key: String,
    cues: Vec<SubtitleCue>,
}

impl Default for NativeVideoPlayer {
    fn default() -> Self {
        Self {
            loaded_version: -1,
            loaded_path: String::new(),
            video_w: 0,
            video_h: 0,
            stream: None,
            pending_frame: None,
            last_frame_pts: -1.0,
            texture: None,
            sub_key: String::new(),
            cues: Vec::new(),
        }
    }
}

impl NativeVideoPlayer {
    /// Updates video frame texture & active subtitles to match audio clock (`position_sec + av_offset_ms`).
    pub fn sync(
        &mut self,
        ctx: &egui::Context,
        media: &MediaState,
        ext_sub_path: &str,
    ) -> Option<&TextureHandle> {
        if !media.loaded || !media.has_video || media.file_path.is_empty() {
            self.clear();
            return None;
        }

        if media.load_version != self.loaded_version || media.file_path != self.loaded_path {
            self.loaded_version = media.load_version;
            self.loaded_path = media.file_path.clone();
            let (vw, vh) = compute_preview_size(media.width, media.height, &media.file_path);
            self.video_w = vw;
            self.video_h = vh;
            self.restart_stream(0.0);
        }

        let new_sub_key = format!(
            "{}|{}|{}",
            media.load_version, media.selected_subtitle_index, ext_sub_path
        );
        if new_sub_key != self.sub_key {
            self.sub_key = new_sub_key;
            self.cues = load_subtitles(media, ext_sub_path);
        }

        let target_pts = (media.position_sec + media.av_offset_ms / 1000.0).max(0.0);
        if self.last_frame_pts >= 0.0
            && ((target_pts < self.last_frame_pts - 0.35)
                || (target_pts > self.last_frame_pts + 1.15))
        {
            self.restart_stream(target_pts);
        }

        // Advance buffered frames up to target audio clock
        let mut latest_ready: Option<DecodedFrame> = None;
        if let Some(pending) = self.pending_frame.take() {
            if pending.pts_sec <= target_pts + 0.025 || self.last_frame_pts < 0.0 {
                latest_ready = Some(pending);
            } else {
                self.pending_frame = Some(pending);
            }
        }

        if self.pending_frame.is_none() {
            if let Some(ref stream) = self.stream {
                while let Ok(frame) = stream.rx.try_recv() {
                    if frame.pts_sec <= target_pts + 0.025 || self.last_frame_pts < 0.0 {
                        latest_ready = Some(frame);
                        if !media.playing && self.last_frame_pts >= 0.0 {
                            break;
                        }
                    } else {
                        self.pending_frame = Some(frame);
                        break;
                    }
                }
            }
        }

        if let Some(f) = latest_ready {
            self.last_frame_pts = f.pts_sec;
            let img = ColorImage::from_rgb([f.width, f.height], &f.rgb);
            if let Some(ref mut tex) = self.texture {
                tex.set(img, TextureOptions::LINEAR);
            } else {
                self.texture = Some(ctx.load_texture("cinema_frame", img, TextureOptions::LINEAR));
            }
        }

        self.texture.as_ref()
    }

    pub fn current_subtitle(&self, pos_sec: f64) -> Option<&str> {
        self.cues
            .iter()
            .find(|c| pos_sec >= c.start_sec && pos_sec <= c.end_sec)
            .map(|c| c.text.as_str())
    }

    pub fn clear(&mut self) {
        if let Some(mut s) = self.stream.take() {
            s.stop();
        }
        self.pending_frame = None;
        self.texture = None;
        self.last_frame_pts = -1.0;
        self.loaded_version = -1;
        self.loaded_path.clear();
        self.cues.clear();
        self.sub_key.clear();
    }

    fn restart_stream(&mut self, start_sec: f64) {
        if let Some(mut old) = self.stream.take() {
            old.stop();
        }
        self.pending_frame = None;
        self.last_frame_pts = -1.0;
        if self.video_w > 0 && self.video_h > 0 && !self.loaded_path.is_empty() {
            self.stream = Some(FrameStreamWorker::spawn(
                &self.loaded_path,
                start_sec,
                self.video_w,
                self.video_h,
            ));
        }
    }
}

fn compute_preview_size(width: i32, height: i32, file_path: &str) -> (usize, usize) {
    let (mut w, mut h) = if width > 0 && height > 0 {
        (width as u32, height as u32)
    } else {
        probe_dimensions(file_path).unwrap_or((960, 540))
    };
    if w > MAX_FRAME_WIDTH {
        h = (h * MAX_FRAME_WIDTH) / w.max(1);
        w = MAX_FRAME_WIDTH;
    }
    // Enforce even dimensions for FFmpeg scaler
    let ew = ((w.max(64)) / 2) * 2;
    let eh = ((h.max(64)) / 2) * 2;
    (ew as usize, eh as usize)
}

fn probe_dimensions(file_path: &str) -> Option<(u32, u32)> {
    let mut cmd = Command::new(ffprobe_path());
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-of",
        "csv=p=0:s=x",
        file_path,
    ]);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = cmd.output().ok()?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut parts = txt.trim().split('x');
    let w = parts.next()?.parse::<u32>().ok()?;
    let h = parts.next()?.parse::<u32>().ok()?;
    Some((w, h))
}

fn load_subtitles(media: &MediaState, ext_sub_path: &str) -> Vec<SubtitleCue> {
    if media.selected_subtitle_index == -2 {
        return Vec::new();
    }
    if media.selected_subtitle_index == -1 && !ext_sub_path.is_empty() {
        if let Ok(text) = fs::read_to_string(ext_sub_path) {
            return parse_subtitle_text(&text);
        }
        return Vec::new();
    }
    if media.selected_subtitle_index >= 0 && !media.file_path.is_empty() {
        let map = format!("0:s:{}", media.selected_subtitle_index);
        let mut cmd = Command::new(ffmpeg_path());
        cmd.args([
            "-v",
            "error",
            "-i",
            &media.file_path,
            "-map",
            &map,
            "-f",
            "srt",
            "-",
        ]);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                return parse_subtitle_text(&txt);
            }
        }
    }
    Vec::new()
}

/// Parses SRT and WebVTT cue blocks into timed plain-text subtitles.
pub fn parse_subtitle_text(raw: &str) -> Vec<SubtitleCue> {
    let clean = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    let mut lines = clean.lines().peekable();

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if !trimmed.contains("-->") {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once("-->") else {
            continue;
        };
        let Some(start_sec) = parse_timestamp(lhs.trim()) else {
            continue;
        };
        let end_token = rhs.split_whitespace().next().unwrap_or("");
        let Some(end_sec) = parse_timestamp(end_token) else {
            continue;
        };

        let mut text_lines = Vec::new();
        while let Some(next_l) = lines.peek() {
            let nl = next_l.trim();
            if nl.is_empty() {
                lines.next();
                break;
            }
            if nl.contains("-->") {
                break;
            }
            text_lines.push(strip_sub_tags(nl));
            lines.next();
        }
        let joined = text_lines.join("\n").trim().to_string();
        if !joined.is_empty() {
            cues.push(SubtitleCue {
                start_sec,
                end_sec,
                text: joined,
            });
        }
    }
    cues
}

fn parse_timestamp(tok: &str) -> Option<f64> {
    let norm = tok.trim().replace(',', ".");
    let parts: Vec<&str> = norm.split(':').collect();
    match parts.len() {
        3 => {
            let h: f64 = parts[0].parse().ok()?;
            let m: f64 = parts[1].parse().ok()?;
            let s: f64 = parts[2].parse().ok()?;
            Some(h * 3600.0 + m * 60.0 + s)
        }
        2 => {
            let m: f64 = parts[0].parse().ok()?;
            let s: f64 = parts[1].parse().ok()?;
            Some(m * 60.0 + s)
        }
        _ => None,
    }
}

fn strip_sub_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_angle = false;
    let mut in_brace = false;
    for ch in s.chars() {
        match ch {
            '<' => in_angle = true,
            '>' if in_angle => in_angle = false,
            '{' => in_brace = true,
            '}' if in_brace => in_brace = false,
            _ if !in_angle && !in_brace => out.push(ch),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_srt_cues() {
        let srt = "1\n00:00:01,500 --> 00:00:04,250\n<i>Front Center</i> Voice\n\n2\n00:00:05.000 --> 00:00:08.500\nSubwoofer Boom\n";
        let cues = parse_subtitle_text(srt);
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_sec - 1.5).abs() < 1e-6);
        assert!((cues[0].end_sec - 4.25).abs() < 1e-6);
        assert_eq!(cues[0].text, "Front Center Voice");
        assert_eq!(cues[1].text, "Subwoofer Boom");
    }
}
