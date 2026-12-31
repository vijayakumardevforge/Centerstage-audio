use std::f64::consts::PI;

use crate::models::{ChannelMix, EqSettings};

/// Second-order IIR biquad filter (RBJ cookbook, Direct Form II Transposed)
#[derive(Clone, Debug)]
pub struct BiquadFilter {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Default for BiquadFilter {
    fn default() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }
}

impl BiquadFilter {
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    pub fn set_high_pass(&mut self, sample_rate: f64, freq_hz: f64, q: f64) {
        let f = freq_hz.clamp(20.0, sample_rate * 0.42);
        let w0 = 2.0 * PI * f / sample_rate;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.25));
        let a0 = 1.0 + alpha;
        self.b0 = ((1.0 + cos_w) * 0.5) / a0;
        self.b1 = (-(1.0 + cos_w)) / a0;
        self.b2 = ((1.0 + cos_w) * 0.5) / a0;
        self.a1 = (-2.0 * cos_w) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    pub fn set_low_pass(&mut self, sample_rate: f64, freq_hz: f64, q: f64) {
        let f = freq_hz.clamp(30.0, sample_rate * 0.46);
        let w0 = 2.0 * PI * f / sample_rate;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.25));
        let a0 = 1.0 + alpha;
        self.b0 = ((1.0 - cos_w) * 0.5) / a0;
        self.b1 = (1.0 - cos_w) / a0;
        self.b2 = ((1.0 - cos_w) * 0.5) / a0;
        self.a1 = (-2.0 * cos_w) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    pub fn set_peaking_eq(&mut self, sample_rate: f64, freq_hz: f64, q: f64, gain_db: f64) {
        let f = freq_hz.clamp(35.0, sample_rate * 0.42);
        let amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f / sample_rate;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.3));
        let a0 = 1.0 + alpha / amp;
        self.b0 = (1.0 + alpha * amp) / a0;
        self.b1 = (-2.0 * cos_w) / a0;
        self.b2 = (1.0 - alpha * amp) / a0;
        self.a1 = (-2.0 * cos_w) / a0;
        self.a2 = (1.0 - alpha / amp) / a0;
    }

    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        let x = input as f64;
        let mut y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if y.abs() < 1e-18 {
            y = 0.0;
        }
        y as f32
    }
}

pub struct SpeakerEqChain {
    hp_l: BiquadFilter,
    hp_r: BiquadFilter,
    lp_l: BiquadFilter,
    lp_r: BiquadFilter,
    pk_l: BiquadFilter,
    pk_r: BiquadFilter,
    last_sr: f64,
    last_hp: f64,
    last_lp: f64,
    last_pk_freq: f64,
    last_pk_gain: f64,
    last_pk_q: f64,
}

impl Default for SpeakerEqChain {
    fn default() -> Self {
        Self {
            hp_l: BiquadFilter::default(),
            hp_r: BiquadFilter::default(),
            lp_l: BiquadFilter::default(),
            lp_r: BiquadFilter::default(),
            pk_l: BiquadFilter::default(),
            pk_r: BiquadFilter::default(),
            last_sr: 0.0,
            last_hp: 0.0,
            last_lp: 0.0,
            last_pk_freq: 0.0,
            last_pk_gain: 0.0,
            last_pk_q: 0.0,
        }
    }
}

impl SpeakerEqChain {
    pub fn configure(&mut self, sample_rate: f64, eq: &EqSettings) {
        if sample_rate == self.last_sr
            && eq.high_pass_hz == self.last_hp
            && eq.low_pass_hz == self.last_lp
            && eq.presence_freq_hz == self.last_pk_freq
            && eq.presence_gain_db == self.last_pk_gain
            && eq.presence_q == self.last_pk_q
        {
            return;
        }
        self.last_sr = sample_rate;
        self.last_hp = eq.high_pass_hz;
        self.last_lp = eq.low_pass_hz;
        self.last_pk_freq = eq.presence_freq_hz;
        self.last_pk_gain = eq.presence_gain_db;
        self.last_pk_q = eq.presence_q;

        self.hp_l.set_high_pass(sample_rate, self.last_hp, 0.707);
        self.hp_r.set_high_pass(sample_rate, self.last_hp, 0.707);
        self.lp_l.set_low_pass(sample_rate, self.last_lp, 0.707);
        self.lp_r.set_low_pass(sample_rate, self.last_lp, 0.707);
        self.pk_l.set_peaking_eq(sample_rate, self.last_pk_freq, self.last_pk_q, self.last_pk_gain);
        self.pk_r.set_peaking_eq(sample_rate, self.last_pk_freq, self.last_pk_q, self.last_pk_gain);
    }

    #[inline]
    pub fn process_stereo(&mut self, l: &mut f32, r: &mut f32, enabled: bool) {
        if !enabled {
            return;
        }
        let hl = self.hp_l.process(*l);
        let hr = self.hp_r.process(*r);
        *l = self.lp_l.process(self.pk_l.process(hl));
        *r = self.lp_r.process(self.pk_r.process(hr));
    }

    pub fn reset(&mut self) {
        self.hp_l.reset();
        self.hp_r.reset();
        self.lp_l.reset();
        self.lp_r.reset();
        self.pk_l.reset();
        self.pk_r.reset();
    }
}

/// Mono sub-sample fractional delay line with pop-free delay crossfade for multi-speaker sync.
pub struct FractionalDelayLine {
    buf: Vec<f32>,
    mask: usize,
    write_pos: usize,
    cur_delay: f64,
    from_delay: f64,
    target_delay: f64,
    xfade_pos: usize,
    xfade_len: usize,
}

impl FractionalDelayLine {
    pub fn new(min_cap: usize) -> Self {
        let mut cap = 1usize;
        while cap < min_cap {
            cap <<= 1;
        }
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
            cur_delay: 0.0,
            from_delay: 0.0,
            target_delay: 0.0,
            xfade_pos: 0,
            xfade_len: 480,
        }
    }

    pub fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
        self.cur_delay = 0.0;
        self.from_delay = 0.0;
        self.target_delay = 0.0;
        self.xfade_pos = 0;
    }

    #[inline]
    fn read_tap(&self, delay_samples: f64) -> f32 {
        let max_d = (self.mask - 4) as f64;
        let d = delay_samples.clamp(0.0, max_d);
        if d < 1e-4 {
            return self.buf[self.write_pos];
        }
        let i1 = d.floor() as usize;
        let frac = (d - (i1 as f64)) as f32;
        if frac < 1e-4 {
            return self.buf[self.write_pos.wrapping_sub(i1) & self.mask];
        }
        let i0 = i1.saturating_sub(1);
        let y0 = self.buf[self.write_pos.wrapping_sub(i0) & self.mask];
        let y1 = self.buf[self.write_pos.wrapping_sub(i1) & self.mask];
        let y2 = self.buf[self.write_pos.wrapping_sub(i1 + 1) & self.mask];
        let y3 = self.buf[self.write_pos.wrapping_sub(i1 + 2) & self.mask];
        // 4-point Catmull-Rom / cubic Hermite fractional tap
        let c0 = y1;
        let c1 = 0.5 * (y2 - y0);
        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        ((c3 * frac + c2) * frac + c1) * frac + c0
    }

    #[inline]
    pub fn process(&mut self, input: f32, delay_samples: f64) -> f32 {
        let max_d = (self.mask - 4) as f64;
        let desired = if delay_samples.is_finite() {
            delay_samples.clamp(0.0, max_d)
        } else {
            0.0
        };
        let clean_in = if input.is_finite() { input } else { 0.0 };
        self.buf[self.write_pos] = clean_in;

        if (desired - self.target_delay).abs() > 0.05 {
            if (desired - self.cur_delay).abs() < 0.05 {
                self.cur_delay = desired;
                self.target_delay = desired;
                self.xfade_pos = 0;
            } else {
                self.from_delay = self.cur_delay;
                self.target_delay = desired;
                self.xfade_pos = self.xfade_len;
            }
        }

        let out = if self.xfade_pos > 0 {
            let t = 1.0 - (self.xfade_pos as f32) / (self.xfade_len as f32);
            let old_s = self.read_tap(self.from_delay);
            let new_s = self.read_tap(self.target_delay);
            self.xfade_pos -= 1;
            if self.xfade_pos == 0 {
                self.cur_delay = self.target_delay;
            } else {
                self.cur_delay = self.from_delay + (self.target_delay - self.from_delay) * (t as f64);
            }
            old_s + (new_s - old_s) * t
        } else {
            self.read_tap(self.cur_delay)
        };

        self.write_pos = (self.write_pos + 1) & self.mask;
        out
    }
}

pub struct StereoDelayLine {
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    mask: usize,
    write_pos: usize,
}

impl StereoDelayLine {
    pub fn new(min_cap: usize) -> Self {
        let mut cap = 1usize;
        while cap < min_cap {
            cap <<= 1;
        }
        Self {
            buf_l: vec![0.0; cap],
            buf_r: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
        }
    }

    pub fn clear(&mut self) {
        self.buf_l.fill(0.0);
        self.buf_r.fill(0.0);
        self.write_pos = 0;
    }

    #[inline]
    pub fn process(&mut self, l: &mut f32, r: &mut f32, mut delay_samples: usize) {
        self.buf_l[self.write_pos] = *l;
        self.buf_r[self.write_pos] = *r;
        if delay_samples > 0 {
            if delay_samples >= self.mask {
                delay_samples = self.mask - 1;
            }
            let read_pos = self.write_pos.wrapping_sub(delay_samples) & self.mask;
            *l = self.buf_l[read_pos];
            *r = self.buf_r[read_pos];
        }
        self.write_pos = (self.write_pos + 1) & self.mask;
    }
}

pub struct Radix2Fft {
    pub size: usize,
    bit_rev: Vec<usize>,
    cos_table: Vec<f32>,
    sin_table: Vec<f32>,
}

impl Radix2Fft {
    pub fn new(size: usize) -> Self {
        let mut log_n = 0usize;
        let mut tmp = size;
        while (tmp >> 1) != 0 {
            tmp >>= 1;
            log_n += 1;
        }
        let mut bit_rev = vec![0usize; size];
        for i in 0..size {
            let mut x = i;
            let mut r = 0usize;
            for _ in 0..log_n {
                r = (r << 1) | (x & 1);
                x >>= 1;
            }
            bit_rev[i] = r;
        }
        let half = size / 2;
        let mut cos_table = vec![0.0_f32; half];
        let mut sin_table = vec![0.0_f32; half];
        for i in 0..half {
            let ang = -2.0 * PI * (i as f64) / (size as f64);
            cos_table[i] = ang.cos() as f32;
            sin_table[i] = ang.sin() as f32;
        }
        Self {
            size,
            bit_rev,
            cos_table,
            sin_table,
        }
    }

    pub fn forward(&self, re: &mut [f32], im: &mut [f32]) {
        self.transform(re, im, false);
    }

    pub fn inverse(&self, re: &mut [f32], im: &mut [f32]) {
        self.transform(re, im, true);
    }

    fn transform(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        let n = self.size;
        for i in 0..n {
            let j = self.bit_rev[i];
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let sign = if inverse { -1.0_f32 } else { 1.0_f32 };
        let mut len = 2usize;
        while len <= n {
            let half = len >> 1;
            let step = n / len;
            let mut i = 0usize;
            while i < n {
                let mut k_idx = 0usize;
                for j in 0..half {
                    let wr = self.cos_table[k_idx];
                    let wi = sign * self.sin_table[k_idx];
                    let idx1 = i + j;
                    let idx2 = idx1 + half;
                    let tr = wr * re[idx2] - wi * im[idx2];
                    let ti = wr * im[idx2] + wi * re[idx2];
                    re[idx2] = re[idx1] - tr;
                    im[idx2] = im[idx1] - ti;
                    re[idx1] += tr;
                    im[idx1] += ti;
                    k_idx += step;
                }
                i += len;
            }
            len <<= 1;
        }
        if inverse {
            let inv_n = 1.0_f32 / (n as f32);
            for i in 0..n {
                re[i] *= inv_n;
                im[i] *= inv_n;
            }
        }
    }
}

const FFT_SIZE: usize = 512;
const HOP_SIZE: usize = 128;
const HALF_BINS: usize = FFT_SIZE / 2 + 1;

pub struct CenterExtractor {
    fft: Radix2Fft,
    window: [f32; FFT_SIZE],
    in_ring_l: [f32; FFT_SIZE],
    in_ring_r: [f32; FFT_SIZE],
    out_accum: [f32; FFT_SIZE],
    out_queue: [f32; FFT_SIZE * 4],
    in_write_pos: usize,
    hop_counter: usize,
    out_read_pos: usize,
    out_write_pos: usize,
    out_count: usize,

    re_l: [f32; FFT_SIZE],
    im_l: [f32; FFT_SIZE],
    re_r: [f32; FFT_SIZE],
    im_r: [f32; FFT_SIZE],
    re_c: [f32; FFT_SIZE],
    im_c: [f32; FFT_SIZE],
    raw_mask: [f32; HALF_BINS],
    smooth_mask: [f32; HALF_BINS],
    spectrum16: [f32; 16],

    gate_env: f32,
    lp1_m_low: f32,
    lp1_s_low: f32,
    lp1_m_hi: f32,
    lp1_s_hi: f32,
    band_em: [f32; 3],
    band_es: [f32; 3],
    band_gate: [f32; 3],
    smooth_energy_l: f32,
    smooth_energy_r: f32,
    smooth_mid: f32,
    smooth_side: f32,
    last_center_activity: f32,
    last_pan: f32,
}

impl Default for CenterExtractor {
    fn default() -> Self {
        let mut window = [0.0_f32; FFT_SIZE];
        for i in 0..FFT_SIZE {
            let h = 0.5 * (1.0 - (2.0 * PI * (i as f64) / (FFT_SIZE as f64)).cos());
            window[i] = h.sqrt() as f32;
        }
        Self {
            fft: Radix2Fft::new(FFT_SIZE),
            window,
            in_ring_l: [0.0; FFT_SIZE],
            in_ring_r: [0.0; FFT_SIZE],
            out_accum: [0.0; FFT_SIZE],
            out_queue: [0.0; FFT_SIZE * 4],
            in_write_pos: 0,
            hop_counter: 0,
            out_read_pos: 0,
            out_write_pos: 0,
            out_count: 0,
            re_l: [0.0; FFT_SIZE],
            im_l: [0.0; FFT_SIZE],
            re_r: [0.0; FFT_SIZE],
            im_r: [0.0; FFT_SIZE],
            re_c: [0.0; FFT_SIZE],
            im_c: [0.0; FFT_SIZE],
            raw_mask: [0.0; HALF_BINS],
            smooth_mask: [0.0; HALF_BINS],
            spectrum16: [0.0; 16],
            gate_env: 0.0,
            lp1_m_low: 0.0,
            lp1_s_low: 0.0,
            lp1_m_hi: 0.0,
            lp1_s_hi: 0.0,
            band_em: [1e-6; 3],
            band_es: [1e-6; 3],
            band_gate: [0.0; 3],
            smooth_energy_l: 1e-6,
            smooth_energy_r: 1e-6,
            smooth_mid: 1e-6,
            smooth_side: 1e-6,
            last_center_activity: 0.0,
            last_pan: 0.0,
        }
    }
}

impl CenterExtractor {
    pub fn reset(&mut self) {
        self.in_ring_l.fill(0.0);
        self.in_ring_r.fill(0.0);
        self.out_accum.fill(0.0);
        self.out_queue.fill(0.0);
        self.raw_mask.fill(0.0);
        self.smooth_mask.fill(0.0);
        self.spectrum16.fill(0.0);
        self.in_write_pos = 0;
        self.hop_counter = 0;
        self.out_read_pos = 0;
        self.out_write_pos = 0;
        self.out_count = 0;
        self.gate_env = 0.0;
        self.lp1_m_low = 0.0;
        self.lp1_s_low = 0.0;
        self.lp1_m_hi = 0.0;
        self.lp1_s_hi = 0.0;
        self.band_em = [1e-6; 3];
        self.band_es = [1e-6; 3];
        self.band_gate = [0.0; 3];
        self.smooth_energy_l = 1e-6;
        self.smooth_energy_r = 1e-6;
        self.smooth_mid = 1e-6;
        self.smooth_side = 1e-6;
        self.last_center_activity = 0.0;
        self.last_pan = 0.0;
    }

    pub fn last_center_activity(&self) -> f32 {
        self.last_center_activity
    }

    pub fn last_pan(&self) -> f32 {
        self.last_pan
    }

    pub fn copy_spectrum16(&self, target: &mut [f64]) {
        let len = target.len().min(self.spectrum16.len());
        for i in 0..len {
            target[i] = self.spectrum16[i] as f64;
        }
    }

    pub fn process_sample(&mut self, l: f32, r: f32, algorithm: &str, focus: f32) -> f32 {
        self.smooth_energy_l = self.smooth_energy_l * 0.996 + (l * l) * 0.004;
        self.smooth_energy_r = self.smooth_energy_r * 0.996 + (r * r) * 0.004;
        let mid = 0.5 * (l + r);
        let side = 0.5 * (l - r);
        self.smooth_mid = self.smooth_mid * 0.995 + (mid * mid) * 0.005;
        self.smooth_side = self.smooth_side * 0.995 + (side * side) * 0.005;

        let e_sum = self.smooth_energy_l + self.smooth_energy_r + 1e-9;
        self.last_pan = (self.smooth_energy_r - self.smooth_energy_l) / e_sum;
        let ms_sum = self.smooth_mid + self.smooth_side + 1e-9;
        let raw_coh = ((self.smooth_mid - self.smooth_side) / ms_sum).clamp(0.0, 1.0);
        self.last_center_activity = self.last_center_activity * 0.985 + raw_coh * 0.015;

        match algorithm {
            "off" => {
                self.decay_spectrum();
                0.0
            }
            "classic_mid" | "mono" => {
                self.update_simple_spectrum(mid);
                mid
            }
            "side_only" => {
                self.update_simple_spectrum(side);
                side
            }
            "left_only" => {
                self.update_simple_spectrum(l);
                l
            }
            "right_only" => {
                self.update_simple_spectrum(r);
                r
            }
            "gate_center" => {
                let target_gate = Self::compute_coherence_gate(self.smooth_mid, self.smooth_side, focus);
                let coeff = if target_gate > self.gate_env { 0.045 } else { 0.004 };
                self.gate_env += (target_gate - self.gate_env) * coeff;
                let out_s = mid * self.gate_env;
                self.update_simple_spectrum(out_s);
                out_s
            }
            "fast_center" => {
                // Zero-lookahead (0.0 ms delay) 3-band complementary Mid/Side coherence separation
                const A_LOW: f32 = 0.0309; // ~240 Hz 1-pole at 48 kHz
                const A_HI: f32 = 0.424;   // ~4200 Hz 1-pole at 48 kHz
                self.lp1_m_low += (mid - self.lp1_m_low) * A_LOW;
                self.lp1_s_low += (side - self.lp1_s_low) * A_LOW;
                let m_rest = mid - self.lp1_m_low;
                let s_rest = side - self.lp1_s_low;
                self.lp1_m_hi += (m_rest - self.lp1_m_hi) * A_HI;
                self.lp1_s_hi += (s_rest - self.lp1_s_hi) * A_HI;

                let m_bands = [self.lp1_m_low, self.lp1_m_hi, m_rest - self.lp1_m_hi];
                let s_bands = [self.lp1_s_low, self.lp1_s_hi, s_rest - self.lp1_s_hi];
                let mut out_s = 0.0_f32;
                let mut band_out_env = [0.0_f32; 3];
                for b in 0..3 {
                    self.band_em[b] = self.band_em[b] * 0.994 + (m_bands[b] * m_bands[b]) * 0.006;
                    self.band_es[b] = self.band_es[b] * 0.994 + (s_bands[b] * s_bands[b]) * 0.006;
                    let tgt = Self::compute_coherence_gate(self.band_em[b], self.band_es[b], focus);
                    let coeff = if tgt > self.band_gate[b] { 0.045 } else { 0.005 };
                    self.band_gate[b] += (tgt - self.band_gate[b]) * coeff;
                    let y = m_bands[b] * self.band_gate[b];
                    band_out_env[b] = y.abs();
                    out_s += y;
                }
                self.update_band_spectrum(&band_out_env);
                out_s
            }
            _ => {
                self.in_ring_l[self.in_write_pos] = l;
                self.in_ring_r[self.in_write_pos] = r;
                self.in_write_pos = (self.in_write_pos + 1) & (FFT_SIZE - 1);
                self.hop_counter += 1;

                if self.hop_counter >= HOP_SIZE {
                    self.hop_counter = 0;
                    self.run_stft_frame(focus);
                }

                if self.out_count > 0 {
                    let s = self.out_queue[self.out_read_pos];
                    self.out_read_pos = (self.out_read_pos + 1) % self.out_queue.len();
                    self.out_count -= 1;
                    s
                } else {
                    0.0
                }
            }
        }
    }

    fn compute_coherence_gate(mid_e: f32, side_e: f32, focus: f32) -> f32 {
        let m = mid_e.sqrt();
        let s = side_e.sqrt();
        let denom = m + s + 1e-6;
        // Sharpness >= 1.04 keeps hard-panned Left (1,0) and Right (0,1) at 0.0 across all focus settings.
        let sharpness = 1.04 + focus * 0.46;
        let ratio = ((m - s * sharpness) / denom).clamp(0.0, 1.0);
        let exp = 0.7 + focus * 1.4;
        ratio.powf(exp)
    }

    fn run_stft_frame(&mut self, focus: f32) {
        let mut idx = self.in_write_pos;
        for i in 0..FFT_SIZE {
            let w = self.window[i];
            self.re_l[i] = self.in_ring_l[idx] * w;
            self.im_l[i] = 0.0;
            self.re_r[i] = self.in_ring_r[idx] * w;
            self.im_r[i] = 0.0;
            idx = (idx + 1) & (FFT_SIZE - 1);
        }

        self.fft.forward(&mut self.re_l, &mut self.im_l);
        self.fft.forward(&mut self.re_r, &mut self.im_r);

        // Sharpness >= 1.02 rejects pure hard L/R to 0.0000 across all focus values while keeping stereo speech clean
        let sharpness = 1.02 + focus * 0.30;
        let exponent = 0.45 + focus * 0.65;
        let energy_scale = 1.0 / (FFT_SIZE as f32 * 0.25);

        for b in 0..16 {
            self.spectrum16[b] *= 0.80;
        }

        for k in 0..HALF_BINS {
            let (lr, li) = (self.re_l[k], self.im_l[k]);
            let (rr, ri) = (self.re_r[k], self.im_r[k]);

            let sum_r = lr + rr;
            let sum_i = li + ri;
            let dif_r = lr - rr;
            let dif_i = li - ri;

            let mag_sum = (sum_r * sum_r + sum_i * sum_i).sqrt();
            let mag_dif = (dif_r * dif_r + dif_i * dif_i).sqrt();
            let mag_l = (lr * lr + li * li).sqrt();
            let mag_r = (rr * rr + ri * ri).sqrt();

            let denom = mag_l + mag_r + 1e-6;
            self.raw_mask[k] = ((mag_sum - mag_dif * sharpness) / denom)
                .clamp(0.0, 1.0)
                .powf(exponent);
        }

        for k in 0..HALF_BINS {
            // 5-bin spectral smoothing + calm temporal smoothing eliminate AM buzz / musical noise
            let w_m2 = self.raw_mask[k.saturating_sub(2)];
            let w_m1 = self.raw_mask[k.saturating_sub(1)];
            let w_0 = self.raw_mask[k];
            let w_p1 = self.raw_mask[(k + 1).min(HALF_BINS - 1)];
            let w_p2 = self.raw_mask[(k + 2).min(HALF_BINS - 1)];
            let w = 0.08 * w_m2 + 0.20 * w_m1 + 0.44 * w_0 + 0.20 * w_p1 + 0.08 * w_p2;

            let prev = self.smooth_mask[k];
            let smooth = prev + (w - prev) * if w > prev { 0.35 } else { 0.14 };
            self.smooth_mask[k] = smooth;

            let mid_r = 0.5 * (self.re_l[k] + self.re_r[k]);
            let mid_i = 0.5 * (self.im_l[k] + self.im_r[k]);
            let cr = mid_r * smooth;
            let ci = mid_i * smooth;
            self.re_c[k] = cr;
            self.im_c[k] = ci;

            if k > 0 && k < FFT_SIZE / 2 {
                let mirror = FFT_SIZE - k;
                self.re_c[mirror] = cr;
                self.im_c[mirror] = -ci;
            }

            if (1..=255).contains(&k) {
                let band = (((k as f64).ln() / 256.0_f64.ln()) * 16.0) as isize;
                let band = band.clamp(0, 15) as usize;
                let m = ((cr * cr + ci * ci).sqrt() * energy_scale).min(1.0);
                if m > self.spectrum16[band] {
                    self.spectrum16[band] = m;
                }
            }
        }

        self.fft.inverse(&mut self.re_c, &mut self.im_c);

        for i in 0..FFT_SIZE {
            self.out_accum[i] += self.re_c[i] * self.window[i] * 0.5;
        }

        for i in 0..HOP_SIZE {
            let s = self.out_accum[i];
            if self.out_count < self.out_queue.len() {
                self.out_queue[self.out_write_pos] = s;
                self.out_write_pos = (self.out_write_pos + 1) % self.out_queue.len();
                self.out_count += 1;
            }
        }

        self.out_accum.copy_within(HOP_SIZE..FFT_SIZE, 0);
        self.out_accum[(FFT_SIZE - HOP_SIZE)..].fill(0.0);
    }

    fn decay_spectrum(&mut self) {
        for i in 0..16 {
            self.spectrum16[i] *= 0.995;
        }
    }

    fn update_simple_spectrum(&mut self, sample: f32) {
        let abs = sample.abs();
        for i in 0..16 {
            let curve = 1.0 - (i as f32 - 6.5).abs() / 10.0;
            let val = (abs * 2.2 * curve).min(1.0);
            self.spectrum16[i] = self.spectrum16[i] * 0.992 + val * 0.008;
        }
    }

    fn update_band_spectrum(&mut self, band_abs: &[f32; 3]) {
        for i in 0..16 {
            let src = if i < 4 {
                band_abs[0] * (1.2 - (i as f32) * 0.1)
            } else if i < 12 {
                let dome = 1.0 - ((i as f32) - 7.5).abs() / 6.0;
                band_abs[1] * (1.6 + dome * 0.8)
            } else {
                band_abs[2] * 1.4
            };
            let val = (src * 1.8).clamp(0.0, 1.0);
            self.spectrum16[i] = self.spectrum16[i] * 0.990 + val * 0.010;
        }
    }
}

/// 4th-order low-pass crossover + proper 8th-order Butterworth acoustic-resonance LFE filter
pub struct SubwooferCrossover {
    lp1: BiquadFilter,
    lp2: BiquadFilter,
    slp1: BiquadFilter,
    slp2: BiquadFilter,
    slp3: BiquadFilter,
    slp4: BiquadFilter,
    chest_pk: BiquadFilter,
    sub_lp1: BiquadFilter,
    sub_lp2: BiquadFilter,
    harm_hp: BiquadFilter,
    harm_lp: BiquadFilter,
    harm_lp2: BiquadFilter,
    last_sr: f64,
    last_hz: f64,
    harm_env: f32,
}

impl Default for SubwooferCrossover {
    fn default() -> Self {
        Self {
            lp1: BiquadFilter::default(),
            lp2: BiquadFilter::default(),
            slp1: BiquadFilter::default(),
            slp2: BiquadFilter::default(),
            slp3: BiquadFilter::default(),
            slp4: BiquadFilter::default(),
            chest_pk: BiquadFilter::default(),
            sub_lp1: BiquadFilter::default(),
            sub_lp2: BiquadFilter::default(),
            harm_hp: BiquadFilter::default(),
            harm_lp: BiquadFilter::default(),
            harm_lp2: BiquadFilter::default(),
            last_sr: 0.0,
            last_hz: 0.0,
            harm_env: 0.0,
        }
    }
}

impl SubwooferCrossover {
    pub fn configure(&mut self, sample_rate: f64, cutoff_hz: f64) {
        let hz = cutoff_hz.clamp(40.0, 250.0);
        if sample_rate == self.last_sr && (hz - self.last_hz).abs() < 0.5 {
            return;
        }
        self.last_sr = sample_rate;
        self.last_hz = hz;
        self.lp1.set_low_pass(sample_rate, hz, 0.7071);
        self.lp2.set_low_pass(sample_rate, hz, 0.7071);
        // True 8th-order Butterworth cascade: maximally flat bass passband + steep -48 dB/oct cutoff
        self.slp1.set_low_pass(sample_rate, hz, 0.50979558);
        self.slp2.set_low_pass(sample_rate, hz, 0.60134489);
        self.slp3.set_low_pass(sample_rate, hz, 0.89997622);
        self.slp4.set_low_pass(sample_rate, hz, 2.56291545);
        // Tuned 66 Hz cabinet/chest resonance boost strictly post-crossover for crisp "bom bom" impact
        self.chest_pk.set_peaking_eq(sample_rate, 66.0, 1.35, 3.5);
        // Sub-bass detector strictly < 78 Hz so vocal/guitar/music energy NEVER triggers punch harmonics
        self.sub_lp1.set_low_pass(sample_rate, 78.0, 0.7071);
        self.sub_lp2.set_low_pass(sample_rate, 78.0, 0.7071);
        self.harm_hp.set_high_pass(sample_rate, 60.0, 0.7071);
        self.harm_lp.set_low_pass(sample_rate, hz.max(108.0).min(132.0), 0.7071);
        self.harm_lp2.set_low_pass(sample_rate, hz.max(108.0).min(132.0), 0.7071);
    }

    #[allow(dead_code)]
    #[inline]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        self.process_mono_mode(x, false)
    }

    /// Strict acoustic-resonance LFE mode (8th-order Butterworth -48 dB/oct + <78 Hz-only deep boom punch for small cubes).
    #[allow(dead_code)]
    #[inline]
    pub fn process_mono_strict(&mut self, x: f32) -> f32 {
        self.process_mono_mode(x, true)
    }

    #[inline]
    pub fn process_mono_mode(&mut self, x: f32, strict_sub_only: bool) -> f32 {
        let base_low = if strict_sub_only {
            let y1 = self.slp1.process(x);
            let y2 = self.slp2.process(y1);
            let y3 = self.slp3.process(y2);
            let y4 = self.slp4.process(y3);
            self.chest_pk.process(y4) * 2.55 // +8.1 dB clean resonant bass makeup into limiter
        } else {
            let l1 = self.lp1.process(x);
            self.lp2.process(l1) * 1.18
        };
        // Resonant 2nd-harmonic "bom bom" chest punch triggered STRICTLY by <78 Hz sub-bass energy
        // (physically 0.0000 during vocals, singing, dialogue, guitars, and hi-hats!)
        let s1 = self.sub_lp1.process(x);
        let sub = self.sub_lp2.process(s1);
        let abs_sub = sub.abs();
        if abs_sub > self.harm_env {
            self.harm_env += (abs_sub - self.harm_env) * 0.14;
        } else {
            self.harm_env *= 0.9992;
        }
        let punch_2f = if self.harm_env > 0.012 {
            let punch_gain = if strict_sub_only { 1.45 } else { 0.85 };
            let sq = (sub * sub) / (self.harm_env + 0.035);
            let hp = self.harm_hp.process(sq) * punch_gain;
            let lp = self.harm_lp.process(hp);
            if strict_sub_only {
                self.harm_lp2.process(lp)
            } else {
                lp
            }
        } else {
            self.harm_hp.process(0.0);
            self.harm_lp.process(0.0);
            self.harm_lp2.process(0.0);
            0.0
        };
        base_low + punch_2f
    }

    pub fn reset(&mut self) {
        self.lp1.reset();
        self.lp2.reset();
        self.slp1.reset();
        self.slp2.reset();
        self.slp3.reset();
        self.slp4.reset();
        self.chest_pk.reset();
        self.sub_lp1.reset();
        self.sub_lp2.reset();
        self.harm_hp.reset();
        self.harm_lp.reset();
        self.harm_lp2.reset();
        self.harm_env = 0.0;
    }
}

/// Clean 2nd-order low-pass filter for blending LFE safely into Front speakers when no subwoofer is attached.
pub struct LfeFrontFoldFilter {
    lp: BiquadFilter,
    last_sr: f64,
}

/// Volume-invariant spectral sub-bass gate for strict "bom bom" subwoofer isolation.
/// Lets genuine low-frequency bass punch open cleanly across all playback volumes while
/// keeping midrange vocals and speech muted on dedicated subwoofer speakers.
#[derive(Clone, Copy, Debug, Default)]
pub struct SubBassGate {
    sub_env: f32,
    full_env: f32,
    gate: f32,
}

impl SubBassGate {
    pub fn reset(&mut self) {
        self.sub_env = 0.0;
        self.full_env = 0.0;
        self.gate = 0.0;
    }

    #[inline]
    pub fn step(&mut self, sub_sample: f32, full_mono: f32, strict_sub_only: bool) -> f32 {
        let s_abs = sub_sample.abs();
        let f_abs = full_mono.abs();
        let atk = if strict_sub_only { 0.045_f32 } else { 0.10_f32 };
        let rel = if strict_sub_only { 0.9985_f32 } else { 0.9992_f32 };

        self.sub_env = if s_abs > self.sub_env {
            self.sub_env + (s_abs - self.sub_env) * atk
        } else {
            self.sub_env * rel
        };
        self.full_env = if f_abs > self.full_env {
            self.full_env + (f_abs - self.full_env) * atk
        } else {
            self.full_env * rel
        };

        let (lo_amp, hi_amp, lo_rat, hi_rat) = if strict_sub_only {
            (0.032_f32, 0.072_f32, 0.36_f32, 0.60_f32)
        } else {
            (0.006_f32, 0.016_f32, 0.04_f32, 0.12_f32)
        };
        let amp_g = ((self.sub_env - lo_amp) / (hi_amp - lo_amp)).clamp(0.0, 1.0);
        let rat = self.sub_env / (self.full_env + 1e-4);
        let rat_g = ((rat - lo_rat) / (hi_rat - lo_rat)).clamp(0.0, 1.0);
        let tgt = if self.sub_env > 0.32 && rat >= 0.36 { 1.0 } else { amp_g * rat_g };
        let slew = if tgt > self.gate { 0.12_f32 } else { 0.022_f32 };
        self.gate += (tgt - self.gate) * slew;
        if tgt == 0.0 && self.gate < 1e-4 {
            self.gate = 0.0;
        }
        self.gate
    }
}

impl Default for LfeFrontFoldFilter {
    fn default() -> Self {
        Self {
            lp: BiquadFilter::default(),
            last_sr: 0.0,
        }
    }
}

impl LfeFrontFoldFilter {
    pub fn configure(&mut self, sample_rate: f64) {
        if (sample_rate - self.last_sr).abs() < 1.0 {
            return;
        }
        self.last_sr = sample_rate;
        self.lp.set_low_pass(sample_rate, 90.0, 0.7071);
    }

    #[inline]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        self.lp.process(x)
    }

    pub fn reset(&mut self) {
        self.lp.reset();
    }
}

/// Click-free boundary gain ramp (~5 ms attack/release) for test cues and stream transitions.
pub struct FadeRamp {
    level: f32,
    target: f32,
    step: f32,
}

impl Default for FadeRamp {
    fn default() -> Self {
        Self {
            level: 0.0,
            target: 0.0,
            step: 1.0 / 240.0,
        }
    }
}

impl FadeRamp {
    pub fn configure(&mut self, sample_rate: f64, ramp_ms: f64) {
        let samples = ((sample_rate * ramp_ms) / 1000.0).max(16.0);
        self.step = (1.0 / samples) as f32;
    }

    pub fn set_active(&mut self, active: bool) {
        self.target = if active { 1.0 } else { 0.0 };
    }

    pub fn snap(&mut self, v: f32) {
        let c = v.clamp(0.0, 1.0);
        self.level = c;
        self.target = c;
    }

    pub fn is_silent(&self) -> bool {
        self.level <= 1e-6 && self.target <= 1e-6
    }

    #[inline]
    pub fn next(&mut self) -> f32 {
        if self.level < self.target {
            self.level = (self.level + self.step).min(self.target);
        } else if self.level > self.target {
            self.level = (self.level - self.step).max(self.target);
        }
        self.level
    }
}

pub struct RearSurroundFilter {
    lp_l: BiquadFilter,
    lp_r: BiquadFilter,
    hp_l: BiquadFilter,
    hp_r: BiquadFilter,
    last_sr: f64,
    last_lp: f64,
}

impl Default for RearSurroundFilter {
    fn default() -> Self {
        Self {
            lp_l: BiquadFilter::default(),
            lp_r: BiquadFilter::default(),
            hp_l: BiquadFilter::default(),
            hp_r: BiquadFilter::default(),
            last_sr: 0.0,
            last_lp: 0.0,
        }
    }
}

impl RearSurroundFilter {
    pub fn configure(&mut self, sample_rate: f64, low_pass_hz: f64) {
        let hz = low_pass_hz.clamp(2000.0, 19000.0);
        if sample_rate == self.last_sr && (hz - self.last_lp).abs() < 5.0 {
            return;
        }
        self.last_sr = sample_rate;
        self.last_lp = hz;
        self.hp_l.set_high_pass(sample_rate, 90.0, 0.7071);
        self.hp_r.set_high_pass(sample_rate, 90.0, 0.7071);
        self.lp_l.set_low_pass(sample_rate, hz, 0.7071);
        self.lp_r.set_low_pass(sample_rate, hz, 0.7071);
    }

    #[inline]
    pub fn process_stereo(&mut self, l: &mut f32, r: &mut f32) {
        let hl = self.hp_l.process(*l);
        let hr = self.hp_r.process(*r);
        *l = self.lp_l.process(hl);
        *r = self.lp_r.process(hr);
    }

    pub fn reset(&mut self) {
        self.lp_l.reset();
        self.lp_r.reset();
        self.hp_l.reset();
        self.hp_r.reset();
    }
}

/// Transparent fast-attack / peak-hold / smooth-release headroom limiter
pub struct CleanPeakLimiter {
    peak_env: f32,
    gain: f32,
    hold_samples: u32,
}

impl Default for CleanPeakLimiter {
    fn default() -> Self {
        Self {
            peak_env: 0.0,
            gain: 1.0,
            hold_samples: 0,
        }
    }
}

impl CleanPeakLimiter {
    pub fn reset(&mut self) {
        self.peak_env = 0.0;
        self.gain = 1.0;
        self.hold_samples = 0;
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.process_with_ceil(x, 0.86)
    }

    #[inline]
    pub fn process_with_ceil(&mut self, x: f32, ceil: f32) -> f32 {
        let clean = if x.is_finite() { x } else { 0.0 };
        let ax = clean.abs();
        let overshoot = ax * self.gain > (ceil + 0.06);
        if ax > self.peak_env {
            let env_atk = if overshoot { 0.50 } else { 0.12 };
            self.peak_env += (ax - self.peak_env) * env_atk;
            self.hold_samples = 2400; // 50ms hold prevents cycle-to-cycle IMD ripple
        } else if self.hold_samples > 0 {
            self.hold_samples -= 1;
        } else {
            self.peak_env *= 0.9996;
        }
        let target = if self.peak_env > ceil { ceil / self.peak_env } else { 1.0 };
        let g_atk = if overshoot { 0.50 } else { 0.12 };
        let coeff = if target < self.gain { g_atk } else { 0.0005 };
        self.gain += (target - self.gain) * coeff;
        clean * self.gain
    }
}

#[inline]
pub fn db_to_linear(db: f64) -> f32 {
    if db <= -60.0 {
        0.0
    } else {
        10.0_f64.powf(db / 20.0) as f32
    }
}

/// C1-smooth transparent safety knee (0% harmonic distortion below 0.84, asymptotes to 0.98)
#[inline]
pub fn soft_limit(x: f32, enabled: bool) -> f32 {
    let clean = if x.is_finite() { x } else { 0.0 };
    if !enabled {
        return clean.clamp(-1.0, 1.0);
    }
    let ax = clean.abs();
    const KNEE: f32 = 0.84;
    const HEADROOM: f32 = 0.14;
    if ax <= KNEE {
        return clean;
    }
    let y = KNEE + HEADROOM * ((ax - KNEE) as f64 / HEADROOM as f64).tanh() as f32;
    if clean >= 0.0 { y } else { -y }
}

#[inline]
pub fn mix_channel(
    mix: &ChannelMix,
    fl: f32,
    fr: f32,
    fc: f32,
    lfe: f32,
    sl: f32,
    sr: f32,
    bl: f32,
    br: f32,
    side: f32,
) -> f32 {
    (mix.fl * fl as f64
        + mix.fr * fr as f64
        + mix.fc * fc as f64
        + mix.lfe * lfe as f64
        + mix.sl * sl as f64
        + mix.sr * sr as f64
        + mix.bl * bl as f64
        + mix.br * br as f64
        + mix.side * side as f64) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_soft_limit_c1_continuous_and_bounded() {
        let below = soft_limit(0.8399, true);
        let at_knee = soft_limit(0.8400, true);
        let above = soft_limit(0.8401, true);
        assert!((at_knee - below).abs() < 0.001);
        assert!((above - at_knee).abs() < 0.001);
        assert!(soft_limit(10.0, true) < 0.99);
        assert!(soft_limit(-10.0, true) > -0.99);
    }

    #[test]
    fn test_clean_peak_limiter_tames_overload() {
        let mut lim = CleanPeakLimiter::default();
        let mut max_out = 0.0_f32;
        for i in 0..2000 {
            let x = 2.5 * ((2.0 * PI * 440.0 * (i as f64) / 48000.0).sin() as f32);
            let y = lim.process(x);
            if i > 100 {
                max_out = max_out.max(y.abs());
            }
        }
        assert!(max_out <= 0.92, "Expected limited amplitude <= 0.92, got {max_out}");
    }

    #[test]
    fn test_center_extractor_stft_separation() {
        let mut ce = CenterExtractor::default();
        // Pure Center (440 Hz)
        let mut center_sq = 0.0_f64;
        for i in 0..8000 {
            let s = (0.5 * (2.0 * PI * 440.0 * (i as f64) / 48000.0).sin()) as f32;
            let o = ce.process_sample(s, s, "stft_center", 0.72);
            if i > 2000 {
                center_sq += (o * o) as f64;
            }
        }
        let rms_c = (center_sq / 6000.0).sqrt();
        assert!(rms_c > 0.28, "Center RMS too weak: {rms_c}");

        ce.reset();
        // Hard Left (440 Hz)
        let mut left_sq = 0.0_f64;
        for i in 0..8000 {
            let s = (0.5 * (2.0 * PI * 440.0 * (i as f64) / 48000.0).sin()) as f32;
            let o = ce.process_sample(s, 0.0, "stft_center", 0.72);
            if i > 2000 {
                left_sq += (o * o) as f64;
            }
        }
        let rms_l = (left_sq / 6000.0).sqrt();
        assert!(rms_l < 0.015, "Hard left bled too much into Center: {rms_l}");

        // Verify phase-aligned subtraction (511-sample STFT group delay) cancels pure Center cleanly
        ce.reset();
        let mut align = StereoDelayLine::new(1024);
        let mut residual_sq = 0.0_f64;
        for i in 0..8000 {
            let s = (0.45 * (2.0 * PI * 1200.0 * (i as f64) / 48000.0).sin()) as f32;
            let c = ce.process_sample(s, s, "stft_center", 0.65);
            let (mut dl, mut dr) = (s, s);
            align.process(&mut dl, &mut dr, 511);
            if i > 2500 {
                let err = dl - c;
                residual_sq += (err * err) as f64;
            }
        }
        let residual_rms = (residual_sq / 5500.0).sqrt();
        assert!(residual_rms < 0.01, "STFT group delay mismatch residual too high: {residual_rms}");
    }

    #[test]
    fn test_center_extractor_zero_hard_lr_bleed_across_focus() {
        for algo in ["fast_center", "gate_center", "stft_center"] {
            for focus in [0.25_f32, 0.65, 1.0] {
                let mut ce = CenterExtractor::default();
                let mut sq = 0.0_f64;
                for i in 0..8000 {
                    let s = (0.5 * (2.0 * PI * 440.0 * (i as f64) / 48000.0).sin()) as f32;
                    let o = ce.process_sample(s, 0.0, algo, focus);
                    if i > 2500 {
                        sq += (o * o) as f64;
                    }
                }
                let rms = (sq / 5500.0).sqrt();
                assert!(
                    rms < 0.01,
                    "Hard left bled into Center ({algo}, focus={focus}): rms={rms}"
                );
            }
        }
    }

    #[test]
    fn test_subwoofer_crossover_70hz_vs_440hz() {
        let mut sub = SubwooferCrossover::default();
        sub.configure(48000.0, 175.0);
        let mut sq_70 = 0.0_f64;
        for i in 0..12000 {
            let s = (0.5 * (2.0 * PI * 70.0 * (i as f64) / 48000.0).sin()) as f32;
            let y = sub.process_mono(s);
            if i > 4000 {
                sq_70 += (y * y) as f64;
            }
        }
        let rms_70 = (sq_70 / 8000.0).sqrt();

        sub.reset();
        let mut sq_440 = 0.0_f64;
        for i in 0..12000 {
            let s = (0.5 * (2.0 * PI * 440.0 * (i as f64) / 48000.0).sin()) as f32;
            let y = sub.process_mono(s);
            if i > 4000 {
                sq_440 += (y * y) as f64;
            }
        }
        let rms_440 = (sq_440 / 8000.0).sqrt();
        assert!(rms_70 > 0.30, "70 Hz bass too quiet: {rms_70}");
        assert!(rms_440 < 0.02, "440 Hz voice leaked to X1: {rms_440}");
    }

    #[test]
    fn test_strict_subwoofer_pure_bass_resonance_blocks_vocals_and_mids() {
        let measure_rms = |freq_hz: f64| -> f64 {
            let mut sub = SubwooferCrossover::default();
            sub.configure(48000.0, 88.0);
            let mut sq = 0.0_f64;
            let n = 14400;
            let skip = 4800;
            for i in 0..n {
                let s = (0.5 * (2.0 * PI * freq_hz * (i as f64) / 48000.0).sin()) as f32;
                let y = sub.process_mono_strict(s);
                if i >= skip {
                    sq += (y * y) as f64;
                }
            }
            (sq / (n - skip) as f64).sqrt()
        };

        let r_45 = measure_rms(45.0);
        let r_65 = measure_rms(65.0);
        let r_200 = measure_rms(200.0);
        let r_350 = measure_rms(350.0);
        let r_1000 = measure_rms(1000.0);
        let r_3000 = measure_rms(3000.0);

        assert!(r_45 > 0.65, "45 Hz deep boom must hit loud & punchy: {r_45}");
        assert!(r_65 > 0.65, "65 Hz punch boom must hit loud & punchy: {r_65}");
        assert!(r_200 < 0.015, "200 Hz low-mid must be >34 dB down: {r_200}");
        assert!(r_350 < 0.002, "350 Hz male voice must be blocked: {r_350}");
        assert!(r_1000 < 0.0005, "1 kHz singing must be physically silent: {r_1000}");
        assert!(r_3000 < 0.0002, "3 kHz treble must be physically silent: {r_3000}");
    }

    #[test]
    fn test_fast_center_zero_lookahead_and_fractional_delay() {
        let mut ce = CenterExtractor::default();
        // Pure centered sine arrives immediately without 511-sample lookahead zero tail
        let mut first_50_peak = 0.0_f32;
        for i in 0..4800 {
            let s = (0.5 * (2.0 * PI * 800.0 * (i as f64) / 48000.0).sin()) as f32;
            let o = ce.process_sample(s, s, "fast_center", 0.65);
            if i < 50 {
                first_50_peak = first_50_peak.max(o.abs());
            }
        }
        assert!(
            first_50_peak > 0.05,
            "fast_center should emit audio immediately with zero lookahead, peak={first_50_peak}"
        );

        let mut dline = FractionalDelayLine::new(2048);
        // Zero delay is bit-exact pass-through
        for i in 0..20 {
            let x = (i as f32) * 0.02;
            assert!((dline.process(x, 0.0) - x).abs() < 1e-6);
        }
        // Delay change crossfades smoothly without spikes or NaNs
        dline.clear();
        let mut max_step = 0.0_f32;
        let mut prev = 0.0_f32;
        for i in 0..1000 {
            let s = (0.4 * (2.0 * PI * 300.0 * (i as f64) / 48000.0).sin()) as f32;
            let d = if i < 200 { 0.0 } else { 192.5 };
            let y = dline.process(s, d);
            assert!(y.is_finite());
            if i > 200 {
                max_step = max_step.max((y - prev).abs());
            }
            prev = y;
        }
        assert!(max_step < 0.15, "Fractional delay transition jump too large: {max_step}");
    }

    #[test]
    fn test_sub_bass_gate_opens_on_moderate_boom_and_blocks_vocals() {
        let mut xo = SubwooferCrossover::default();
        xo.configure(48000.0, 88.0);
        let mut gate = SubBassGate::default();

        // 1. Moderate-volume 58 Hz boom (-24 dBFS, 0.04 amp) must open cleanly (>0.85)
        for i in 0..9600 {
            let s = 0.04 * ((2.0 * PI * 58.0 * (i as f64) / 48000.0).sin() as f32);
            let sub = xo.process_mono_mode(s, true);
            let g = gate.step(sub, s, true);
            if i > 7000 {
                assert!(g > 0.85, "Moderate 58 Hz sub boom gated out at i={i}: g={g}");
            }
        }

        // 2. Loud 145 Hz male voice chest hum or 400 Hz speech must stay closed (== 0.0)
        for &vf in &[145.0_f64, 400.0_f64] {
            xo.reset();
            gate.reset();
            let mut max_g = 0.0_f32;
            for i in 0..9600 {
                let s = 0.35 * ((2.0 * PI * vf * (i as f64) / 48000.0).sin() as f32);
                let sub = xo.process_mono_mode(s, true);
                let g = gate.step(sub, s, true);
                if i > 2400 {
                    max_g = max_g.max(g);
                }
            }
            assert_eq!(max_g, 0.0, "{vf} Hz voice leaked past SubBassGate: max_g={max_g}");
        }
    }
}
