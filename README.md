# CenterStage Audio (100% Native Rust)

**Turn your Lenovo IdeaPad Slim 3 front speakers into a dedicated Center (dialogue) channel alongside your HP DHS-2111 external Left/Right stereo speakers, Bluetooth rear surround speakers (BT / TR), and X1 woofer** — built 100% in native **Rust** with **zero browser dependencies**, **zero JavaScript/HTML/C#/PowerShell**, and **zero Windows driver or registry changes**.

---

## Quick Start

Double-click **`CenterStageAudio.exe`** (or run `cargo run --release`).

- Opens a native GPU-accelerated Rust desktop console (`eframe` / `egui`) with a Windows system tray icon (`Focus / Mute / Pause-Resume / Exit`).
- Settings auto-save cleanly in **`data\settings.json`** — no separate presets/profile strip.

---

## Modes

1. **Live Center-Fill *(Default)*** — Captures Windows audio via read-only WASAPI loopback on `Headphones`, extracts Center speech via real-time **512-pt Radix-2 STFT FFT**, shapes tonal clarity with **Dialogue Clarity EQ**, and routes clean speech to your Lenovo IdeaPad front speakers (plus adaptive rear/woofer feeds if connected).
2. **5.1 / Media Split** — Decodes discrete `.mkv`, `.mp4`, `.mov`, `.avi`, `.ac3`, `.eac3`, `.dts`, `.flac`, `.wav`, `.mp3` streams via FFmpeg / pure-Rust WAV decoder alongside a sample-locked native video viewport, `.srt`/`.vtt` subtitles, fullscreen (`F`), audio track switcher, and A/V lip-sync offset (`-300..+300 ms`). Adaptive routing automatically folds missing channels cleanly when optional Bluetooth speakers are turned off or charging.
3. **Tester & Sync** — Isolated test tones (`FL`, `FC`, `FR`, `SL`, `SR`, `LFE`, `SYNC CLAP`), smooth `L ↔ Center ↔ R` pan slider, and per-speaker delay alignment controls.

---

## Building from Source (Pure Cargo / Rust)

```sh
cargo test
cargo build --release --target x86_64-pc-windows-gnu
```

Copy `target\x86_64-pc-windows-gnu\release\CenterStageAudio.exe` to `CenterStageAudio.exe` (or run directly via `cargo run --release`).

## Folder Structure

- `CenterStageAudio.exe` — Standalone 64-bit native Rust binary (engine + native GUI + tray)
- `Cargo.toml` / `Cargo.lock` / `rust-toolchain.toml` — Rust package & toolchain manifest
- `src/` — 100% pure Rust modules (`main.rs`, `app_ui.rs`, `video_player.rs`, `audio_router.rs`, `core_audio.rs`, `dsp.rs`, `media_decoder.rs`, `models.rs`, `settings_store.rs`)
- `data/settings.json` — Unified auto-saved audio settings
- `test-media/` — Built-in 4.1 voice & subwoofer test sample
