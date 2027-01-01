//! A recording, checked and made ready for the model.
pub const RATE: usize = 16_000;
pub const LONGEST: usize = 120; // seconds
pub const LARGEST: usize = 4_000_000; // bytes
const CHUNK: usize = 28 * RATE; // longer recordings are split at a pause: the cost of a reading grows with its length
const SILENCE: f32 = -58.0; // the loudest 100 ms is below this: nobody spoke

pub struct Sound {
    samples: Vec<f32>,
    /// dBFS of the loudest 100 ms, and how far that rises above the quiet ones.
    pub loud: f32,
    pub contrast: f32,
}

/// The samples inside a 16 kHz mono 16-bit WAV. Refusals are written for the user.
pub fn read(wav: &[u8]) -> Result<Vec<f32>, &'static str> {
    const ODD: &str = "That is not a readable recording.";
    const LONG: &str = "That recording is too long. Keep it under two minutes.";
    if wav.len() > LARGEST {
        return Err(LONG);
    }
    if wav.len() < 12 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(ODD);
    }
    let (mut rest, mut shape) = (&wav[12..], None);
    while rest.len() >= 8 {
        let size = u32::from_le_bytes(rest[4..8].try_into().unwrap()) as usize;
        let body = &rest[8..];
        let part = &body[..size.min(body.len())];
        match &rest[..4] {
            b"fmt " if part.len() >= 16 => {
                let n = |i: usize| u16::from_le_bytes([part[i], part[i + 1]]);
                shape = Some((n(0), n(2), u32::from_le_bytes(part[4..8].try_into().unwrap()), n(14)));
            }
            b"data" => {
                return match shape {
                    None => Err(ODD),
                    Some((1, 1, 16_000, 16)) if part.len() > LONGEST * RATE * 2 => Err(LONG),
                    Some((1, 1, 16_000, 16)) => Ok(part.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect()),
                    Some(_) => Err("The recording must be 16 kHz mono 16-bit."),
                };
            }
            _ => {}
        }
        rest = body.get(size + size % 2..).unwrap_or(&[]);
    }
    Err(ODD)
}

fn levels(samples: &[f32], size: usize) -> Vec<f32> {
    samples.chunks_exact(size).map(|c| (c.iter().map(|v| v * v).sum::<f32>() / size as f32).sqrt()).collect()
}
fn db(level: f32) -> f32 {
    20.0 * (level + 1e-9).log10()
}

impl Sound {
    /// Nothing when nobody spoke.
    pub fn new(mut samples: Vec<f32>) -> Option<Self> {
        let mean = samples.iter().sum::<f32>() / samples.len().max(1) as f32;
        samples.iter_mut().for_each(|v| *v -= mean);
        let mut levels = levels(&samples, RATE / 10);
        levels.sort_by(f32::total_cmp);
        let peak = *levels.last()?;
        let loud = db(peak);
        if loud <= SILENCE {
            return None;
        }
        let tenth = (levels.len() - 1) as f32 / 10.0;
        let (i, part) = (tenth as usize, tenth.fract());
        let quiet = levels[i] + (levels[(i + 1).min(levels.len() - 1)] - levels[i]) * part;
        if peak < 0.05 {
            samples.iter_mut().for_each(|v| *v = (*v * 0.05 / peak).clamp(-1.0, 1.0)); // a quiet microphone
        }
        Some(Self { samples, loud, contrast: loud - db(quiet) })
    }

    /// Each with a little silence around it, which the model needs to catch the first and last word.
    pub fn pieces(&self) -> Vec<Vec<f32>> {
        let (mut rest, mut out) = (&self.samples[..], vec![]);
        while !rest.is_empty() {
            let mut cut = rest.len();
            if cut > CHUNK {
                let tail = levels(&rest[CHUNK / 2..CHUNK], RATE / 5);
                let pause = tail.iter().enumerate().min_by(|a, b| a.1.total_cmp(b.1)).map_or(0, |(i, _)| i);
                cut = CHUNK / 2 + (pause * 2 + 1) * RATE / 10;
            }
            let silence = [0.0; RATE / 5];
            out.push([&silence, &rest[..cut], &silence].concat());
            rest = &rest[cut..];
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(seconds: f32, rate: u32, channels: u16, bits: u16) -> Vec<u8> {
        let bytes = (seconds * rate as f32) as usize * channels as usize * bits as usize / 8;
        let mut out = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0".to_vec();
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * channels as u32 * bits as u32 / 8).to_le_bytes());
        out.extend((channels * bits / 8).to_le_bytes());
        out.extend(bits.to_le_bytes());
        out.extend(b"data");
        out.extend((bytes as u32).to_le_bytes());
        out.resize(out.len() + bytes, 0);
        out
    }

    #[test]
    fn recordings() {
        let good = wav(1.0, 16_000, 1, 16);
        assert_eq!(read(&good).unwrap().len(), RATE);
        assert!(read(&good[..good.len() - 4001]).unwrap().len() < RATE);
        for bad in [
            b"x".to_vec(),
            b"RIFF".to_vec(),
            good[..30].to_vec(),
            wav(1.0, 44_100, 1, 16),
            wav(1.0, 16_000, 2, 16),
            wav(1.0, 16_000, 1, 8),
            wav(121.0, 16_000, 1, 16),
            vec![0; 5_000_000],
        ] {
            assert!(read(&bad).is_err());
        }
        // Every length a damaged file can claim.
        for i in 0..good.len().min(60) {
            for v in [0, 1, 127, 255] {
                let mut odd = good.clone();
                odd[i] = v;
                let _ = read(&odd);
            }
        }
    }

    #[test]
    fn silence_and_splitting() {
        assert!(Sound::new(vec![]).is_none() && Sound::new(vec![0.3; RATE]).is_none());
        // 70 s of tone with a pause of half a second at 20 s.
        let tone: Vec<f32> = (0..70 * RATE).map(|i| if (20 * RATE..20 * RATE + RATE / 2).contains(&i) { 0.0 } else { (i as f32 * 0.2).sin() * 0.3 }).collect();
        let pieces = Sound::new(tone).unwrap().pieces();
        assert_eq!(pieces.iter().map(|p| p.len() - 2 * (RATE / 5)).sum::<usize>(), 70 * RATE);
        assert!((20 * RATE..=20 * RATE + RATE).contains(&pieces[0].len()));
        assert!(pieces.iter().all(|p| p.len() <= CHUNK + RATE));
    }
}
