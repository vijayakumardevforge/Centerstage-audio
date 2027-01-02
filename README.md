<p align="center">
  <img src="assets/centerstage.svg" alt="CenterStage Audio Logo" width="84" />
</p>

<h1 align="center">CenterStage Audio</h1>

<p align="center">
  A 100% native <strong>Rust</strong> desktop audio console for Windows that combines built-in laptop speakers, wired stereo speakers, subwoofers, Bluetooth speakers, wireless earbuds, and <em>(Testing Stage)</em> Wi-Fi/USB mobile device speakers into a synchronized multi-channel soundstage with zero custom audio driver installation required by default.
</p>

<p align="center">
  <a href="#user-interface">Screenshots</a> &bull;
  <a href="#key-features">Key Features</a> &bull;
  <a href="#mobile-device-speakers-testing-stage">Mobile Channel (Testing Stage)</a> &bull;
  <a href="#dolby-51-71-and-subwoofer-testing-stage">Surround &amp; Subwoofer Testing</a> &bull;
  <a href="#latency-and-sync-performance">Latency &amp; Sync</a> &bull;
  <a href="#market-comparison">Market Comparison</a> &bull;
  <a href="#navigation-overview">Navigation</a> &bull;
  <a href="#system-requirements-and-local-footprint">Footprint &amp; Status</a> &bull;
  <a href="#building-from-source">Build from Source</a> &bull;
  <a href="#project-structure">Project Structure</a> &bull;
  <a href="#license">License</a>
</p>

<p align="center">
  Developed by <a href="https://github.com/vijayakumardevforge"><strong>vijayakumardevforge</strong></a> and <a href="https://github.com/RajKumar-008"><strong>RajKumar-008</strong></a>
</p>

---

## Overview

**CenterStage Audio** turns everyday mixed speakers into a cohesive room soundstage: dedicate your laptop's built-in speakers to crisp **Center** dialogue while wide **Front L/R** effects play over external wired speakers, extend surround width with **Bluetooth Rear L/R** speakers or **wireless earbuds**, optionally pair phones via Wi-Fi or USB ***(Testing Stage)***, and isolate deep physical bass onto an acoustic-resonance **Subwoofer (LFE)** output — or lock every speaker together in synchronized **Combine All (Mono)** mode.

Built end-to-end in native **Rust** with GPU-accelerated `eframe`/`egui` (`glow`) and Win32 WASAPI/COM APIs, CenterStage Audio runs without Electron, Chromium, C#, or mandatory kernel virtual audio drivers.

---

## User Interface

### First-Launch Onboarding Instructions

![CenterStage Audio Instructions Screen](docs/screenshots/instructions.png)

### Speaker Setup Profile Picker

![CenterStage Audio Speaker Setup Profile Picker](docs/screenshots/profile-picker.png)

### Connect Mobile Speaker Modal (Wi-Fi / USB · Testing Stage)

![CenterStage Audio Connect Mobile Speaker Modal](docs/screenshots/mobile-connect.png)

### Studio Mixer Console

![CenterStage Audio Mixer Console](docs/screenshots/mixer.png)

### Channels Hardware and Surround Levels

![CenterStage Audio Channels Console](docs/screenshots/channels.png)

### Global Quick Volume Overlay HUD (`Ctrl+Shift+.`)

![CenterStage Audio Quick Volume Overlay](docs/screenshots/quick-overlay.png)

### Cinema 5.1 Player and Channel Routing

![CenterStage Audio Cinema 5.1 and Routing](docs/screenshots/cinema-51.png)

### Adaptive Calibration and Test Suite

![CenterStage Audio Adaptive Test and Sync](docs/screenshots/test-sync.png)

---

## Key Features

- **Guided Onboarding, Profile Picker (`src/profile_picker.rs`) & Hardware Wizard (`src/device_setup.rs`)**
  - First-launch guided stepper (`01 Choose Speakers` -> `02 Adaptive Test & Sync` -> `03 Open Mixer`) plus anytime quick **Instructions** access and **Skip to Dashboard**.
  - Visual room layout picker supporting **Auto Detect**, **Combine All (Mono)**, **Stereo (2.0)** (with optional dedicated **Center** channel), **5.1 Surround**, **7.1 Surround**, and **Custom Stage**.
  - Place multiple physical speakers onto the same role or split a 2-channel stereo endpoint onto **Both (L+R)**, **Left Only (L)**, or **Right Only (R)** (`OutputBus`), with live A2DP vs HFP probing and duplicate conflict checks.
- **Dynamic Connected-Only Mixer, `Channels` Console & Global Quick Volume Overlay (`src/app_ui.rs`, `src/hotkey_overlay.rs`)**
  - Warm obsidian and brushed champagne-gold studio console with responsive sidebar navigation, circular master volume gauge, dynamic speaker cards, idle/live waveform strip, and live per-output dB meters showing only actively connected and selected speakers.
  - Dedicated **Channels** tab for controlling per-device Windows hardware volume (`0-100%`), per-device mute, one-click `Set All Windows 100%`, and independent CenterStage channel gain trims.
  - System-wide **Quick Volume Overlay HUD** (`Ctrl+Shift+.` default, customizable key recorder, typed shortcut box, and `Ctrl+Shift+.` / `Ctrl+Alt+V` / `Alt+Shift+.` / `F9` presets) that pops up over Chrome, YouTube, games, or desktop with Master Volume + Mute All, per-speaker sliders (`Windows %` or `Stage dB` toggle), mouse-wheel fine adjustment, tray launch, instant Sync status, and automatic hiding of unselected/inactive built-in outputs.
- **Non-Blocking COM-MTA & Live Center-Fill Engine (`src/audio_router.rs`, `src/core_audio.rs`)**
  - Dedicated background **COM-MTA worker thread** (`CenterStageComWorker`) handles device enumeration, endpoint mute/volume updates, default-device restoration, and engine lifecycle start/stop asynchronously off the Win32 `eframe` UI thread and system tray thread so **Test & Sync**, **Channels**, and **Pause/Resume** stay responsive with zero `Not Responding` freezes.
  - Captures system/browser playback over WASAPI loopback using zero kernel drivers in default mode: automatically picks the **slowest active full-range Bluetooth endpoint** (highest calibrated air offset, e.g. a room BT speaker ahead of faster earbuds) as temporary Windows Default via `IPolicyConfigWin7`, aligns faster wired/BT devices with `FractionalDelayLine`, and restores your original Windows playback device automatically on pause, stop, or exit.
  - Deferred multi-endpoint startup (`open_res_deferred` -> `ensure_started` -> `flush_to_equilibrium`) opens wired and multiple Bluetooth A2DP streams together before wiping post-`Start()` A2DP connect buffers to equilibrium (`Smooth` `140 ms`, `Balanced` `100 ms`, `Ultra-Low` `75 ms` BT WASAPI buffers), eliminating delayed `Back Left` / `Subwoofer` start lag.
  - Adaptive PI ASRC clock-drift tracking (`+/- 260 ppm` integrator / `+/- 350 ppm` total trim), instant bypass when Bluetooth disconnects, clean live surround extraction (`LiveRearExtractor::surround_front_cancel` keeping `Front L/R` out of `Rear L/R` with glitch-free ambient separation), and an optional **Virtual Master Output Bridge** mode (auto-detecting user-installed VB-Audio Virtual Cable `CABLE Input` over multi-channel variants for zero direct leak onto unassigned speakers and independent timing across 2-3 simultaneous Bluetooth receivers).
  - Contextual `Open Cinema 5.1` shortcut and `5.1 browser sync tip` / `BT-first sync tip` bar whenever browser playback hits a fast wired output ahead of Bluetooth surround/sub speakers.
- **Adaptive Early-Lock Test & Live BT Delay Fine-Tune (`Test & Sync`)**
  - Scales test duration automatically (`6.0-45.0 s`) based on active channels and Bluetooth devices instead of waiting on a rigid timer.
  - Evaluates microphone-captured chirp bursts incrementally and locks early per Bluetooth device as soon as `>= 3` verified rounds agree within `<= 4.0 ms` total spread (`+/- 2.0 ms`), while fast-bailing after 3 missed rounds on quiet in-ear earbuds with guided hints.
  - Includes isolated per-pad chimes (`FL`, `FC`, `FR`, `SL`, `SR`, `LFE`, `SYNC`), surround orbit sweep, **Sync Clap**, and a live **BT Delay Fine-Tune** (`0.0-420.0 ms` + `-5 / +5 ms`) bar right next to `Sync Clap` for effortless earbud tuning by ear.
- **Real-Time Studio DSP Pipeline (`src/dsp.rs`)**
  - Dual center extractors (**Fast Center** zero-lookahead and **512-pt Radix-2 STFT** spectral focus), **Dialogue Clarity EQ** (`High-Pass`, `Vocal Presence`, `Low-Pass` with interactive draggable curve), rear surround spatial filtering, soft limiting, and clean peak limiting (`CleanPeakLimiter`).
  - Dedicated **8th-order Butterworth (`-48 dB/oct`) acoustic-resonance Subwoofer LFE filter** (`strict_sub_only`) with tuned `66 Hz` post-crossover cabinet punch boost (`chest_pk`) and volume-invariant **`SubBassGate`** delivering tight sub-bass punch across all playback volumes while muting vocals and mids on woofer speakers.
- **Cinema 5.1 / 7.1 Media Player (`src/media_decoder.rs`, `src/video_player.rs`)**
  - Plays multichannel video and audio containers (`.mkv`, `.mp4`, `.mov`, `.avi`, `.ac3`, `.eac3`, `.dts`, `.flac`, `.wav`, `.mp3`, and related FFmpeg-supported formats; native Rust WAV reader for uncompressed PCM/EXTENSIBLE WAV) with `.srt`/`.vtt` subtitles and fullscreen playback.
  - Routing preset cards (**Strict 5.1 Split**, **Mirror All**, **Front L/R Only**, **Swap L <-> R**), expandable 7x8 percentage routing matrix editor, and automatic stem folding for fewer connected speakers.
- **Mobile Device Speakers via Wi-Fi QR / USB ADB *(Testing Stage)* (`src/mobile_bridge.rs`)**
  - Built-in local HTTP + RFC-6455 WebSocket `CSM1` binary PCM server (`10 ms` stereo 48 kHz frames) with QR pairing, LAN endpoint discovery, optional `adb reverse` / `Open on USB Phone`, and one-click Windows Firewall rule helper — no companion mobile app install needed.
  - Dual mobile playback engine: `AudioWorklet` circular ring buffer (`CSRing`) on secure USB `127.0.0.1`/HTTPS links and adaptive `AudioBufferSourceNode` scheduling with `smoothNow()` clock-quantum tracking (`obsQuantum`) + `20 ms` node coalescing on HTTP Wi-Fi.
- **Native Windows Integration (`src/main.rs`, `src/hotkey_overlay.rs`, `src/brand_icon.rs`)**
  - Single-instance named mutex, Win32 system tray menu (**Open CenterStage Window**, **Quick Volume Overlay**, **Mute Output**, **Pause / Resume Engine**, **Exit CenterStage Audio**), embedded multi-size application icon (`assets/centerstage.ico`), `--smoke-test` CLI diagnostic mode, and atomic JSON persistence in `data/settings.json`.

---

## Mobile Device Speakers (Testing Stage)

> [!NOTE]
> **Status: Testing Stage (Beta):** Multi-device mobile channel streaming (combining Android/iPhone speakers over Wi-Fi or USB ADB alongside wired and Bluetooth speakers) is functional and actively verified in unit tests, while cross-device Android Chrome / OEM audio HAL behavior across diverse phone models remains in active testing.

- **Zero-App QR Pairing & Multi-Phone Roles:** Open the **Mobile** modal from the top bar, scan the QR code in Chrome (Android) or Safari (iOS), enter the 4-digit PIN, and assign any phone to **Front**, **Side**, **Rear**, **Center**, or **Mono All** right alongside Windows wired and Bluetooth endpoints.
- **Live Volume & Universal Screen-Off Lockscreen Anchor:** Control each phone's volume cleanly from `Channels`, the `Quick Volume Overlay` (`Ctrl+Shift+.`), or the phone slider itself without interrupting or restarting the audio router. Starts an OS MediaPlayback / Lockscreen `MediaSession` keepalive synchronously on button press with a sub-audible `-42 dBFS` 23 Hz anchor, `timeupdate` timer-freeze recovery, `6s` server write timeout, and `1.5s` idle WebSocket keepalive pings so Chrome/Safari stays connected when the screen turns off across Android OEMs and iOS.
- **USB Debugging (`adb reverse`) & Wi-Fi Resilience:** Supports one-click `USB ADB Reverse` + `Open on USB Phone` for low-latency USB `AudioWorklet` playback (`45 ms` buffer preset), or LAN Wi-Fi (`75 ms` Balanced / `105 ms` High-Jitter presets) with priority `MobileTxQueue` packet capping (`<= 40 ms` backlog), outlier-filtered buffer/RTT smoothing (`250 ms` pings), unclamped Android `outputLatency` tracking (`5-450 ms`), per-round Phase 2 calibration (`mobile_hw::`), and zero-restart live **Ear Sync Trim** (`-250..+250 ms`, `Later` / `Earlier`).
- **Tips During Testing:** Keep paired phone volumes at `>= 30-40%` during **Adaptive Test & Sync** calibration, refresh open mobile browser tabs after updating `CenterStageAudio.exe`, and use **Ear Sync Trim** if a phone sits slightly ahead or behind in your room.

---

## Dolby 5.1, 7.1, and Subwoofer Testing Stage

CenterStage Audio includes an end-to-end surround verification stage spanning **Room Speaker Map** interactive pads, **Adaptive Channel & Auto-Sync** sweeps, and automated Rust DSP isolation tests so discrete Dolby 5.1, 7.1, and Subwoofer (LFE) setups can be verified on real hardware before movie or music playback.

### 1. Interactive 5.1 & 7.1 Channel Verification (`Test & Sync`)

| Test Control | Channels / Frequencies Verified | Purpose |
| --- | --- | --- |
| **Front Left (`FL`) & Front Right (`FR`)** | `FL` (`523.25 Hz`) / `FR` (`659.25 Hz`) isolated chimes | Confirms discrete wired/BT Left and Right separation (`OutputBus::Left` / `Right` / `Both`) with zero opposite-side bleed |
| **Center (`FC`) Dialogue Stage** | Phase 1 multi-band check (`440 Hz` Low, `1000 Hz` Mid, `2500 Hz` Air) | Validates vocal clarity and isolated Center routing on laptop or dedicated center speakers |
| **Surround Side / Rear (`SL`, `SR`, `BL`, `BR`)** | `SL`/`RL` (`392.0 Hz`), `SR`/`RR` (`493.88 Hz`), plus canonical 7.1 `[FL, FR, FC, LFE, SL, SR, BL, BR]` bus mapping | Verifies discrete Side and Back surround placement (including stacked multi-device outputs per role) |
| **Subwoofer (`LFE`) Test Pad & Boom Check** | Interactive `LFE` pad (`168 -> 120 Hz` punch envelope) + Phase 1 `Subwoofer · Boom` (`70 Hz`) | Tests pure low-frequency acoustic resonance strictly on the physical woofer while confirming vocals/mids are blocked |
| **Play Surround Sweep & Front Pan Sweep** | Clockwise 6-step room orbit (`FL -> FC -> FR -> SR -> SL -> LFE`, finishing with a `138 Hz` sub pulse) + continuous L-to-R front pan | Verifies smooth spatial imaging across the whole room and confirms no channel swaps or dropouts |
| **Sync Clap & BT Delay Fine-Tune** | Simultaneous multi-speaker pulse (`980 Hz` + `145 Hz`) + live `0-420 ms` / `-5 +5 ms` BT offset controls | Lets you lock built-in speakers, wireless earbuds, and room Bluetooth speakers together by ear in real time |

### 2. Subwoofer (LFE) Acoustic-Resonance Stage

- **Strict LFE Role Guard:** With `strict_sub_only` enabled, CenterStage strips conflicting full-range music/dialogue roles from any `(device, bus)` dedicated to **Subwoofer** (and auto-heals stale built-in laptop assignments in `src/settings_store.rs` when `Center` is mapped elsewhere) so a bass speaker or mini subwoofer never replays singing or background guitars.
- **8th-Order Butterworth (`-48 dB/oct`) LFE Crossover & `SubBassGate`:** Clamps effective crossover cutoff at `<= 105 Hz` in strict mode (`effective_woofer_cutoff_hz`), adds tuned `66 Hz` post-crossover resonance + sub-harmonic punch, and applies volume-invariant `SubBassGate` gating so moderate-volume `45-70 Hz` physical punch hits strongly while `145 Hz+` male chest vocals, `400 Hz` speech, and `1-3 kHz` instruments remain muted.

### 3. Automated 5.1, Dolby & Subwoofer Regression Suite

| Verification Test | What It Verifies | Source |
| --- | --- | --- |
| `test_strict_51_channel_isolation_and_lfe_front_only_fold` | Discrete 5.1 stem separation, zero bleed across L/C/R/SL/SR, and safe LFE folding when no physical subwoofer is connected | `src/audio_router.rs` |
| `test_surround_71_and_stacked_multi_device_per_channel_resolution_and_sync` | Canonical 7.1 `FrontLeft` + `SideLeft` + `RearLeft` + `Subwoofer` mapping, stacked multiple hardware speakers on one channel, and strict `105 Hz` LFE clamping | `src/audio_router.rs` |
| `test_end_to_end_discrete_40_51_wav_decoding_zero_bleed_and_click_free_fade` | End-to-end 4.0 and 5.1 multichannel WAV decoding through the router matrix with zero cross-channel bleed and click-free fades | `src/audio_router.rs` |
| `test_strict_subwoofer_pure_bass_resonance_blocks_vocals_and_mids` | Confirms `45 Hz` / `65 Hz` deep boom passes (`> 0.65` RMS) while `200 Hz` (`< 0.015`), `350 Hz` (`< 0.002`), `1 kHz` (`< 0.0005`), and `3 kHz` (`< 0.0002`) stay silent | `src/dsp.rs` |
| `test_sub_bass_gate_opens_on_moderate_boom_and_blocks_vocals` | Verifies moderate `58 Hz` boom opens `SubBassGate` cleanly (`> 0.85`) while `145 Hz` and `400 Hz` vocals stay `0.0` | `src/dsp.rs` |
| `test_live_uploaded_media_cues_zero_front_to_rear_bleed` | Ensures `0.0` front-to-rear bleed during live stereo/music `Front L/R` and `Center` cues plus clean discrete `Rear L/R` activation | `src/audio_router.rs` |
| `test_flush_to_equilibrium_caps_total_queue_on_bt_cushion_excess` | Verifies post-`Start()` A2DP buffer drain keeps multi-Bluetooth hardware queues capped at equilibrium | `src/audio_router.rs` |
| `test_60min_dolby_51_full_channel_soak_and_sub_punch` | Full 60-minute (360,000-tick) 3-BT ASRC clock-drift + periodic radio-stall soak (`0` underruns) plus `-120 dB` discrete isolation across `FL/FR/FC/SUB/RL/RR` and sub-bass punch validation | `src/audio_router.rs` |
| `test_real_dolby_mp4_channel_isolation_and_sub_punch` | Optional Dolby 5.1 reference fixture verification (`CENTERSTAGE_DOLBY_TEST_WAV`) validating `Vocal`, `SubSweep`, `FrontL`, `FrontR`, `PureCenter`, `RearL`, and `RearR` cues across both `fast_center` and `stft_center` extractors | `src/audio_router.rs` |

Additional optional live-hardware diagnostics (`#[ignore]`, e.g. `test_live_user_51_dolby_all_5_speakers_and_subwoofer`, `test_live_vbcable_5speaker_bridge`, and `test_live_3bt_silent_sync_and_glitches`) are included for testing connected Bluetooth and wired endpoints directly on physical hardware.

---

## Latency and Sync Performance

Audio latency in mixed speaker setups has two separate parts: **software routing delay** (controlled by CenterStage) and **Bluetooth wireless air delay** (fixed inside each speaker's Bluetooth radio/DSP firmware). CenterStage synchronizes faster speakers cleanly to slower ones so every speaker hits your ears at the same instant instead of echoing.

| Playback Scenario | Typical End-to-End Delay | Speaker-to-Speaker Sync Spread | How CenterStage Handles It |
| --- | --- | --- | --- |
| **Cinema 5.1 Player (`.mkv` / `.mp4` / `.wav`)** | Matched to hardware (`position_sec + av_offset_ms` video clock sync) | **`~2.6-4.7 ms`** mean error (`<= 4.0 ms` Early-Lock) | Syncs video frames & subtitles directly to the audio clock (`av_offset_ms`) while delaying fast wired speakers to match calibrated Bluetooth; discrete `-120 dB` isolation |
| **Live Mode — Wired / Laptop Speakers Only** | **`~10-20 ms`** (`11.3-15.4 ms` smoke-test queue) | **Sample-clock locked** (`0 ms` wireless air skew) | Low-latency WASAPI loopback + wired outputs (`Smooth` / `Balanced` / `Ultra-Low` buffer presets) with zero Bluetooth air lag |
| **Live Mode — Wired + 1 Bluetooth Speaker *(No VB-Cable)*** | **`~180-350 ms`** *(set by BT speaker hardware)* | **`<= 4.0 ms`** (`+/- 2.0 ms` once calibrated) | Promotes the slowest full-range Bluetooth speaker to Windows Default temporarily and delays wired/laptop speakers via `FractionalDelayLine`; restores original speaker on Pause/Exit |
| **Live Mode — 2-3 BT + Wired *(`Virtual Master Bridge` / VB-Cable ON)*** | **`~180-350 ms`** *(matched to slowest BT speaker)* | **`~2.6-4.7 ms`** steady (`0` underruns in 60-min soak) | Captures all Windows audio through `CABLE Input`, buffers BT via `75 ms` / `100 ms` / `140 ms` presets + `+/- 260 ppm` PI ASRC drift lock, and keeps unassigned speakers silent (**0% bleed**) |
| **Live Mode — Mobile Wi-Fi / USB Speakers *(Testing Stage)*** | **`~180-350 ms`** *(with BT)* / **`~140-290 ms`** *(Android HAL + `45/75/105 ms` buffer)* | **`<= 5 ms`** nominal; **live `-250..+250 ms` Ear Trim** | Measures phone `outputLatency` + smoothed Wi-Fi queue (`250 ms` pings, outlier rejection, per-round calibration) and adjusts PC delay or live **Ear Sync Trim** without audio restarts |

### Practical Latency Notes
- **Why Bluetooth stays around `180-350 ms`:** Standard Windows Bluetooth A2DP speakers and earbuds introduce ~`180-350 ms` of wireless buffer delay inside hardware (for example `294.6-311.9 ms` measured on everyday BT speakers/earbuds). No software can erase physical Bluetooth radio airtime, so **Cinema 5.1** aligns video frames & subtitles (`av_offset_ms`) cleanly while **Live Mode** aligns all physical speakers to the slowest active Bluetooth speaker so there is zero room echo.
- **One-Time Calibration per Bluetooth Model:** New uncalibrated Bluetooth headphones/speakers differ by model and codec. Running **`Test & Sync`** once (or holding quiet earbuds near the mic / adjusting **`Sync Clap` + `BT Delay Fine-Tune`**) stores the exact per-device offset locally in `data/settings.json`.
- **Browser 5.1 Without VB-Cable:** If Windows Default is locked onto a fast wired headphone/laptop speaker while Bluetooth Rear/Subwoofer speakers are connected in Live browser playback without VB-Cable, Windows feeds that default wired speaker `~300 ms` ahead of Bluetooth; CenterStage surfaces a contextual **`5.1 browser sync tip`** and **`Open Cinema 5.1`** shortcut so you can switch to synced media playback or enable **Virtual Master Output Bridge** with one click.

---

## Market Comparison

Most existing Windows audio tools solve **one narrow piece** of the problem (virtual mixing, EQ on one speaker, gaming stream routing, or manual stereo cloning) while leaving consumers to troubleshoot Bluetooth latency echoes, speaker placement, bass isolation, and channel separation by hand.

### Side-by-Side Feature Matrix

| Capability | CenterStage Audio | VoiceMeeter (Banana / Potato) | VB-Cable / VAC + Audio Repeater | Windows Stereo Mix / Win11 Shared Audio | Equalizer APO | Dolby Access / SteelSeries Sonar | PairPlay / WaveSync / SynchCast | AudioRelay / SoundSeeder |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Mandatory kernel driver install** | No (zero-driver default; optional bridge) | Yes (virtual audio drivers) | Yes (virtual audio cable driver) | No | APO hook per endpoint | Spatial / virtual endpoints | No (WASAPI loopback) | Optional virtual driver / client app |
| **Automated mic latency calibration** | **Yes (Adaptive Early-Lock `<= 4.0 ms`)** | No (manual ms typing) | No (manual ms config) | No (0 sync on Stereo Mix) | No | No | No (manual sliders) | Partial (network buffer heuristics) |
| **Live BT-vs-Wired & Multi-BT align** | **Yes (Slowest-BT auto default + BT Fine-Tune)** | Manual Out A1-A5 delay ms | Manual per-repeater buffer | Mixed BT+wired unsupported | Single endpoint focus | Single physical output focus | Manual stereo delay (`0-500 ms`) | Wi-Fi/phone focus, not BT cinema |
| **Continuous clock-drift ASRC** | **Yes (live ppm compensation)** | Partial hardware clock lock | No | No | No | No | Varies / static buffer | Network resync |
| **Dedicated Center voice extraction** | **Yes (STFT spectral + Dialogue EQ)** | Basic pan/mono fold | No | No | Manual scripts only | Virtual surround downmix | No (stereo mirror only) | No |
| **8th-order strict Subwoofer LFE DSP** | **Yes (`-48 dB/oct` Butterworth LFE)** | Basic EQ / crossover filters | No | No | Manual biquad scripting | Headphone/AVR profile only | No | No |
| **5.1 / 7.1 room layout & L/R split** | **Yes (2.0 / 5.1 / 7.1 / Custom + Matrix)** | Bus matrix (A1-A5, manual) | No | No | Channel copy scripting | Virtual 7.1 to single device | Stereo clone only | Stereo network sync only |
| **Built-in 5.1 Video & Subtitle Player** | **Yes (discrete multichannel + `.srt`/`.vtt`)** | No | No | No | No | No | No | Audio player / mirror only |
| **Phone Speakers over Wi-Fi / USB** | **Yes *(Browser QR + ADB · Testing Stage)*** | Separate VBAN app | No | No | No | No | No | **Yes** *(dedicated mobile app)* |
| **Tech stack & resource footprint** | **100% Native Rust (`eframe`/`glow`)** | Native C/C++ + kernel driver | Native C/C++ driver + scripts | Windows OS built-in | Native C++ APO | Electron / WebView / OEM suites | Desktop / UWP wrappers | Java / Mobile-PC runtime |

### Why CenterStage Audio Stands Out

1. **Solves Mixed Bluetooth + Laptop + Wired Timing Automatically (`VoiceMeeter`, `PairPlay`, `WaveSync`, `SynchCast`, `Stereo Mix`)**
   - Manual utilities like **PairPlay**, **WaveSync**, **SynchCast**, and **VoiceMeeter** leave you playing a metronome by ear and guessing millisecond offsets whenever Bluetooth hardware reconnects or buffers change.
   - **Windows Stereo Mix** introduces severe echo between laptop speakers (`~5-20 ms`) and Bluetooth A2DP (`~180-320 ms`), while **Windows 11 Shared Audio** restricts broadcasting to compatible Bluetooth LE Audio accessories.
   - **CenterStage Audio** automatically measures hardware chirps via your microphone with **Adaptive Early-Lock calibration**, promotes the slowest full-range Bluetooth speaker to Windows Default cleanly, keeps faster speakers and earbuds aligned via `FractionalDelayLine`, and continuously compensates for Bluetooth oscillator drift (`ppm`).
2. **True Multi-Speaker Room Stage vs. Single-Device Suites (`Dolby Access`, `SteelSeries Sonar`, `Equalizer APO`)**
   - **Dolby Access** optimizes spatial virtualization for a single pair of headphones or one HDMI AVR, **SteelSeries Sonar** routes app stems into one primary Windows playback endpoint, and **Equalizer APO** is an expert-level scriptable filter tool that lacks multi-device loopback clock sync or live BT timing alignment.
   - **CenterStage Audio** treats separate everyday hardware (laptop speakers + 3.5 mm desktop speakers + Bluetooth cubes/earbuds + mini subwoofer) as one synchronized surround stage with dedicated Center speech clarity and pure-bass LFE filtering.
3. **Zero Mandatory Drivers, Yet Optional Bridge Power (`VB-Cable`, `VAC`)**
   - Standalone **VB-Cable** / **Virtual Audio Cable** users must install kernel drivers and wire **Audio Repeater** windows manually. CenterStage Audio works cleanly right out of the box with zero driver installation, and if a power user installs VB-Audio Virtual Cable for multi-BT virtual master routing, CenterStage detects it automatically and restores the original Windows speaker on Pause or Exit.
4. **Where Competitors Still Fit Best**
   - **VoiceMeeter Potato** remains ideal for broadcasters needing multi-PC VBAN/ASIO DAW patching and OBS virtual microphone buses; **Dolby Access** remains unmatched when feeding an official Dolby Atmos bitstream to a single certified AVR or Atmos headset. For **everyday multi-speaker combining, synced Bluetooth + wired playback, clear dialogue on laptop speakers, and home-theater split on Windows**, **CenterStage Audio** delivers an all-in-one native workflow no single-purpose utility matches.

---

## Navigation Overview

| View Mode | Available Screens | Purpose |
| --- | --- | --- |
| **Simple View** *(default)* | `Mixer`, `Channels`, `Cinema 5.1`, `Test & Sync` | Daily live mixing on connected speakers, hardware/channel volume management, multichannel video playback, and adaptive sync calibration |
| **Advanced** | `Overrides`, `Speakers & Sync`, `Tuning & EQ` *(plus all Simple tabs)* | Role lock overrides, multi-Bluetooth settings, optional Virtual Master Bridge, delay trims, STFT Center Extractor & draggable EQ curve, and 7x8 routing matrix |
| **Utilities** *(bottom rail)* | `Settings`, `Instructions`, `About` | Toggle Advanced view, reopen the 3-step onboarding walkthrough, and inspect system/audio diagnostics |

---

## Keyboard Shortcuts

| Shortcut | Context | Action |
| --- | --- | --- |
| `Ctrl+Shift+.` *(customizable)* | Global (any app / desktop) | Toggle always-on-top **Quick Volume Overlay** HUD |
| `Space` | `Cinema 5.1` (media loaded) | Play / Pause loaded video or audio |
| `Space` | Other screens (no input focused) | Pause / Resume audio engine |
| `M` | Any screen (no input focused) | Toggle Master Mute |
| `Left` / `Right` | Media loaded | Seek `-10s` / `+10s` |
| `F` | Media loaded | Toggle fullscreen video viewport |
| `Esc` | Quick Volume Overlay or Fullscreen video | Dismiss overlay HUD or exit fullscreen |

---

## System Requirements and Local Footprint

CenterStage Audio compiles into a single self-contained native Windows executable with low runtime overhead and verified build/test health:

### End-User Runtime (Running `CenterStageAudio.exe` Only)

| Component | Measured Footprint | Notes |
| --- | --- | --- |
| **Executable (`CenterStageAudio.exe`)** | **6.79 MB** (`7,120,384 bytes`) | Includes studio UI, Win32 Quick Volume HUD, brand icons, async WASAPI engine, HTTP/WS mobile bridge *(Testing Stage)*, DSP pipeline, and native WAV decoder |
| **Settings File (`data/settings.json`)** | **~6 KB** (`6,023 bytes` typical) | Auto-created locally on first run |
| **Total Runtime Storage (Live + WAV)** | **~6.79 MB** | Zero mandatory kernel audio driver install |
| **Live Memory (RAM) on Launch** | **~63-110 MB** (`63.4 MiB` idle working set) | `eframe`/`glow` GPU window + audio router |
| **Optional FFmpeg (`ffmpeg.exe` + `ffprobe.exe`)** | **423.7 MiB** (`~424 MB` static full build) | Required only for compressed video/surround formats in **Cinema 5.1**; not needed for Live mode or `.wav` |

### Developer Workspace & Build Status

- **Codebase Size:** `46,743` lines across `14` Rust source files (`1.94 MB` in `src/`), plus `713.1 KB` assets (`assets/`) and `1.85 MB` documentation screenshots (`docs/`).
- **Cargo Build Cache (`target/`):** **~3.39 GiB** across debug, unit-test, and optimized release artifacts (reclaimable anytime with `cargo clean` after copying `CenterStageAudio.exe`).
- **Verification Status:** `cargo check --all-targets --target x86_64-pc-windows-gnu` (`0` warnings), `cargo test --target x86_64-pc-windows-gnu` (`108` tests passed including the 60-minute 3-BT ASRC soak and mobile sync/outlier suite, `0` failed; `14` live hardware fixture tests marked `#[ignore]`), `--smoke-test` (`SMOKE_EXIT=0`), `MOBILE_PLAYER_HTML` Node DSP soak (`CSRing` + `smoothNow()`), and live Win32 responsiveness / `/api/clients` WS verification.

---

## Building from Source

### Prerequisites

- **OS:** Windows 10 or Windows 11 (`x86_64`) using Win32 WASAPI, Bluetooth, COM, Dialogs, Registry, and Tray APIs.
- **Rust Toolchain:** `stable-x86_64-pc-windows-gnu` (configured via `rust-toolchain.toml` and `.cargo/config.toml`).
- **MinGW-w64 (`dlltool.exe`, `windres.exe`):** Required on `PATH` (for example via WinGet `WinLibs`) for linking GNU targets and embedding `assets/centerstage.ico` via `build.rs`.
- **Optional — FFmpeg (`ffmpeg.exe` and `ffprobe.exe`):** Required on `PATH` (or alongside the executable) for compressed movie/surround formats in **Cinema 5.1**. Uncompressed `.wav` files decode natively in Rust.

### Commands

```powershell
# Run compile checks across all targets
cargo check --all-targets

# Run unit tests
cargo test

# Build optimized release executable
cargo build --release --target x86_64-pc-windows-gnu

# Copy release binary to project root (ensure running instance is closed first)
Stop-Process -Name CenterStageAudio -Force -ErrorAction SilentlyContinue
Copy-Item .\target\x86_64-pc-windows-gnu\release\CenterStageAudio.exe .\CenterStageAudio.exe -Force

# Optional headless engine verification
.\CenterStageAudio.exe --smoke-test
```

---

## Project Structure

```text
.
├── Cargo.toml                  # Package metadata and dependencies
├── Cargo.lock                  # Locked dependency versions
├── LICENSE                     # MIT License
├── README.md                   # Documentation, features, and market comparison
├── build.rs                    # Windows resource & icon embedding via windres.exe
├── rust-toolchain.toml         # Pinned stable-x86_64-pc-windows-gnu toolchain
├── .cargo/config.toml          # Default Windows GNU target configuration
├── assets/
│   ├── app.rc                  # Win32 resource manifest referencing centerstage.ico
│   ├── centerstage.ico         # Multi-size 16-256px application icon
│   ├── centerstage.svg         # Vector SVG brand emblem
│   └── favicon.ico             # Companion multi-size icon
├── docs/
│   └── screenshots/            # UI screenshots displayed in README
│       ├── instructions.png
│       ├── profile-picker.png
│       ├── mobile-connect.png
│       ├── mixer.png
│       ├── channels.png
│       ├── quick-overlay.png
│       ├── cinema-51.png
│       └── test-sync.png
├── src/
│   ├── main.rs                 # Entry point, single-instance mutex, --smoke-test, Win32 tray
│   ├── app_ui.rs                 # Studio UI, Channels tab, onboarding, Live meters, EQ & sync trim
│   ├── mobile_bridge.rs          # HTTP/WebSocket PCM bridge, QR generator, USB ADB & browser player (Testing Stage)
│   ├── hotkey_overlay.rs       # Global Win32 Quick Volume Overlay HUD and custom shortcut manager
│   ├── profile_picker.rs       # Launch speaker layout picker and per-channel bus placement
│   ├── device_setup.rs         # Hardware/A2DP discovery wizard and conflict resolution
│   ├── audio_router.rs         # Real-time WASAPI audio routing, ASRC drift sync & async COM worker
│   ├── core_audio.rs           # WASAPI enumeration, channel-count inference, BT A2DP/COM helpers
│   ├── dsp.rs                  # STFT/fast center extraction, Clarity EQ, 8th-order LFE & limiters
│   ├── media_decoder.rs        # FFmpeg/FFprobe and native WAV multichannel decoder
│   ├── video_player.rs         # Native video texture sync and SRT/VTT subtitle parser
│   ├── models.rs               # AppSettings, speaker roles, routing matrix & telemetry schemas
│   ├── settings_store.rs       # Thread-safe atomic persistence to data/settings.json
│   └── brand_icon.rs           # Programmatic 4x MSAA icon/SVG generator & asset verifier
└── data/settings.json          # Machine-local runtime settings (gitignored)
```

---

## Technical Notes

- **User-Mode Operation by Default:** CenterStage Audio installs zero kernel drivers and modifies no Windows driver binaries. During BT-first Live loopback sync, it switches the default Windows playback device using Windows' standard user-mode `IPolicyConfigWin7` COM interface and restores your original speaker automatically when playback pauses, stops, or exits.
- **Bluetooth Multi-Stream Behavior:** Many laptop Bluetooth adapters limit simultaneous active classic A2DP connections (typically 1 to 2 concurrent speakers). Live loopback automatically promotes your slowest full-range Bluetooth speaker to Windows Default while delaying faster speakers/earbuds inside CenterStage, or you can enable the optional **Virtual Master Output Bridge** with a signed virtual cable (e.g. VB-Audio Virtual Cable) when routing multiple independent Bluetooth receivers together.

---

## License

Licensed under the **MIT License**. See [LICENSE](LICENSE) for full terms.
