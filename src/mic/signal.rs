//! Mono samples in memory. Each preview extends the same filtered prefix.
//! Only a final reading uses the right edge of the recording without lookahead.

use std::f64::consts::PI;

pub(super) const RATE: usize = 16_000;
const PHASES: usize = 128;

pub(super) struct Filter {
    source: usize,
    radius: usize,
    weights: Vec<f32>,
}

impl Filter {
    pub fn new(source: usize) -> Self {
        let cutoff = 0.94 * (RATE as f64 / source as f64).min(1.0);
        let radius = (20.0 / cutoff).ceil() as usize;
        let mut weights = Vec::new();
        if source != RATE {
            // Blackman-windowed sinc. Normalize each phase for unity DC gain.
            for phase in 0..=PHASES {
                let row = weights.len();
                let mut total = 0.0;
                for i in 0..2 * radius {
                    let d = (i + 1) as f64 - radius as f64 - phase as f64 / PHASES as f64;
                    let angle = PI * d / radius as f64;
                    let x = PI * d * cutoff;
                    let sinc = if x == 0.0 { 1.0 } else { x.sin() / x };
                    let value = if d.abs() >= radius as f64 { 0.0 } else { sinc * (0.42 + 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos()) };
                    total += value;
                    weights.push(value as f32);
                }
                for weight in &mut weights[row..] {
                    *weight = (*weight as f64 / total) as f32;
                }
            }
        }
        Self { source, radius, weights }
    }

    fn append(&self, input: &[f32], out: &mut Vec<f32>, end: usize) {
        if end <= out.len() {
            return;
        }
        if self.source == RATE {
            out.extend_from_slice(&input[out.len()..end]);
            return;
        }
        out.reserve(end - out.len());
        let stride = self.radius * 2;
        for i in out.len()..end {
            // Use integer phases to avoid drift over a long recording.
            let numer = i as u64 * self.source as u64;
            let center = (numer / RATE as u64) as usize;
            let phase = ((numer % RATE as u64) as usize * PHASES + RATE / 2) / RATE;
            let start = (center + 1).saturating_sub(self.radius);
            let skip = self.radius.saturating_sub(center + 1);
            let count = (stride - skip).min(input.len() - start);
            let row = phase * stride + skip;
            let source = &input[start..start + count];
            let kernel = &self.weights[row..row + count];
            let value: f64 = source.iter().zip(kernel).map(|(&x, &w)| x as f64 * w as f64).sum();
            out.push(value as f32);
        }
    }

    pub fn extend_preview(&self, input: &[f32], out: &mut Vec<f32>) {
        if self.source.is_multiple_of(100) {
            // Wait for a complete 10 ms block on the far side of the filter.
            let ready = (input.len() / (self.source / 100)).saturating_sub(1);
            self.append(input, out, ready * (RATE / 100));
        }
    }

    pub fn finish(&self, input: &[f32], mut out: Vec<f32>) -> Vec<f32> {
        self.append(input, &mut out, (input.len() as u64 * RATE as u64 / self.source as u64) as usize);
        out
    }
}

// The midpoint of the lowest-energy 200 ms window, looking every 100 ms.
pub(super) fn quiet_cut(samples: &[f32], start: usize, end: usize) -> usize {
    let half = RATE / 10;
    let mut best = start;
    let mut lowest = f64::INFINITY;
    for a in (start..=end - 2 * half).step_by(half) {
        let energy: f64 = samples[a..a + half * 2].iter().map(|&x| (x as f64).powi(2)).sum();
        if energy < lowest {
            lowest = energy;
            best = a + half;
        }
    }
    best
}

pub(super) fn wav(mono: &[f32]) -> Vec<u8> {
    let size = (mono.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + size as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(size + 36).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // integer PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&(RATE as u32).to_le_bytes());
    bytes.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&size.to_le_bytes());
    for &x in mono {
        let pcm = ((x.clamp(-1.0, 1.0) as f64 * 32767.0 + 0.5).floor()) as i16;
        bytes.extend_from_slice(&pcm.to_le_bytes());
    }
    bytes
}
