//! Timing and sample processing for a single press. Time is supplied by the caller.

use super::{
    Event, MicResult, Press, SHORT,
    signal::{Filter, RATE, quiet_cut, wav},
};
use std::time::{Duration, Instant};

const BLOCK: usize = 1024;
const MAX_SECONDS: usize = 115;
const MIN_PRESS: Duration = Duration::from_millis(250);
const TAIL: Duration = Duration::from_millis(140);
const WAKE: Duration = Duration::from_millis(400);
const NO_DATA: Duration = Duration::from_secs(3);
const METER_TIMEOUT: Duration = Duration::from_millis(250);
const REST: Duration = Duration::from_millis(150);
const FIRST: usize = RATE * 600 / 1000;
const NEXT: usize = RATE * 150 / 1000;
const SPAN: usize = RATE * 15;

pub(super) enum Step {
    Continue,
    Preview(Vec<Vec<f32>>),
    Finish,
}

pub(super) struct Audio {
    raw: Vec<f32>,
    stream: Vec<f32>,
    filter: Filter,
}

impl Audio {
    pub fn encode(self) -> Vec<u8> {
        // The streaming prefix is identical to a whole-record resample.
        // Include the last partial block and send the entire recording once.
        wav(&self.filter.finish(&self.raw, self.stream))
    }
}

pub(super) struct Recording {
    rate: usize,
    opened: Instant,
    last_data: Instant,
    last_level: Instant,
    ready: Option<Instant>,
    ending: bool,
    measured: usize,
    level: f32,
    audible: bool,
    audio: Audio,
    preview: Preview,
}

impl Recording {
    pub fn new(rate: usize, now: Instant) -> Self {
        Self {
            rate,
            opened: now,
            last_data: now,
            last_level: now,
            ready: None,
            ending: false,
            measured: 0,
            level: 0.0,
            audible: false,
            audio: Audio { raw: Vec::with_capacity(rate * 2), stream: Vec::new(), filter: Filter::new(rate) },
            preview: Preview::default(),
        }
    }

    fn append(&mut self, input: &[f32]) {
        let room = self.rate * MAX_SECONDS - self.audio.raw.len();
        self.audio.raw.extend_from_slice(&input[..input.len().min(room)]);
    }

    fn monitor(&mut self, now: Instant, press: &Press) {
        for block in self.audio.raw[self.measured..].as_chunks::<BLOCK>().0 {
            self.measured += BLOCK;
            let power = block.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / BLOCK as f64;
            self.audible |= power > 0.0;
            let db = 10.0 * (power + 1e-10).log10();
            let target = ((db + 55.0) / 45.0).clamp(0.0, 1.0) as f32;
            self.level = target.max(self.level * 0.85 + target * 0.15);
            self.last_level = now;
            if self.ready.is_none() && (self.audible || now.duration_since(self.opened) > WAKE) {
                self.ready = Some(now);
                press.emit(Event::Listening);
            }
            if self.ready.is_some() {
                press.emit(Event::Level(self.level));
            }
        }
        if self.level != 0.0 && now.duration_since(self.last_level) > METER_TIMEOUT {
            self.level = 0.0;
            press.emit(Event::Level(0.0));
        }
    }

    pub fn update(&mut self, now: Instant, input: &[f32], press: &Press) -> MicResult<Step> {
        let stop = press.state.lock().unwrap().stop;
        if let Some(released) = stop {
            if self.ready.is_none_or(|at| released.saturating_duration_since(at) < MIN_PRESS) {
                return Err(SHORT);
            }
            if !self.ending {
                self.ending = true;
                press.emit(Event::Thinking);
            }
        }
        if !input.is_empty() {
            self.last_data = now;
            self.append(input);
            if self.audio.raw.len() == self.rate * MAX_SECONDS {
                press.state.lock().unwrap().full = true;
            }
        } else if now.duration_since(self.last_data) >= NO_DATA {
            return Err("No sound is arriving from the microphone.");
        }
        if let Some(when) = stop {
            return Ok(if now >= when + TAIL { Step::Finish } else { Step::Continue });
        }
        self.monitor(now, press);
        if self.ready.is_some() && press.listening() && self.rate.is_multiple_of(100) {
            return Ok(self.preview.poll(now, &mut self.audio, self.measured, press));
        }
        Ok(Step::Continue)
    }

    pub fn finish(mut self, trailing: &[f32]) -> MicResult<Audio> {
        self.append(trailing);
        if !self.audible && !self.audio.raw[self.measured..].iter().any(|&v| v != 0.0) {
            return Err("The microphone is silent. Check that it is not muted.");
        }
        Ok(self.audio)
    }
}

#[derive(Default)]
struct Preview {
    began: Option<Instant>,
    next: Option<Instant>,
    read: usize,
    from: usize,
    settled: String,
    failed: bool,
}

fn join(head: &mut String, part: &str) {
    if !part.is_empty() {
        if !head.is_empty() {
            head.push(' ');
        }
        head.push_str(part);
    }
}

impl Preview {
    fn poll(&mut self, now: Instant, audio: &mut Audio, measured: usize, press: &Press) -> Step {
        // Keep filtering incrementally even while waiting for a slow reader.
        // A late result should never make capture resample many seconds at once.
        if !self.failed {
            audio.filter.extend_preview(&audio.raw[..measured], &mut audio.stream);
        }
        if let Some(began) = self.began {
            let reply = press.state.lock().unwrap().preview.take();
            let Some(reply) = reply else { return Step::Continue };
            self.began = None;
            self.next = Some(now + REST.max(now.duration_since(began)));
            if let Ok(mut words) = reply {
                let last = words.pop().unwrap_or_default();
                for part in words {
                    join(&mut self.settled, &part);
                }
                let mut text = self.settled.clone();
                join(&mut text, &last);
                if !text.is_empty() {
                    press.emit(Event::Preview(text));
                }
            } else {
                // The final attempt still runs and reports any error.
                self.failed = true;
            }
        }
        if self.failed || self.next.is_some_and(|due| now < due) {
            return Step::Continue;
        }
        self.next = Some(now + REST);
        self.prepare(now, &audio.stream)
    }

    fn prepare(&mut self, now: Instant, samples: &[f32]) -> Step {
        if samples.len() - self.read < if self.read == 0 { FIRST } else { NEXT } {
            return Step::Continue;
        }
        self.began = Some(now);
        self.read = samples.len();
        let mut parts = Vec::new();
        // A slow recognition can span several windows. Keep each new reading bounded.
        while samples.len() - self.from > SPAN {
            let end = (samples.len() - 2 * RATE).min(self.from + SPAN);
            let cut = quiet_cut(samples, self.from + SPAN / 2, end);
            parts.push(samples[self.from..cut].to_vec());
            self.from = cut;
        }
        parts.push(samples[self.from..].to_vec());
        Step::Preview(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mic::Read;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn events(p: &Press) -> Vec<Event> {
        p.state.lock().unwrap().events.drain(..).collect()
    }

    #[test]
    fn starts_on_a_complete_block_and_decays_the_meter() {
        let t = Instant::now();
        let mut r = Recording::new(48000, t);
        let p = Press::default();
        r.update(t, &[0.5; BLOCK - 1], &p).unwrap();
        assert!(events(&p).is_empty());
        r.update(t + ms(1), &[0.5], &p).unwrap();
        assert_eq!(events(&p), [Event::Listening, Event::Level(1.0)]);
        r.update(t + ms(22), &[0.0; BLOCK], &p).unwrap();
        assert_eq!(events(&p), [Event::Level(0.85)]);
        r.update(t + ms(272), &[], &p).unwrap();
        assert!(events(&p).is_empty());
        r.update(t + ms(273), &[], &p).unwrap();
        assert_eq!(events(&p), [Event::Level(0.0)]);
    }

    #[test]
    fn silent_input_wakes_but_never_produces_text() {
        let t = Instant::now();
        let mut r = Recording::new(RATE, t);
        let p = Press::default();
        r.update(t + ms(400), &[0.0; BLOCK], &p).unwrap();
        assert!(events(&p).is_empty());
        r.update(t + ms(401), &[0.0; BLOCK], &p).unwrap();
        assert_eq!(events(&p), [Event::Listening, Event::Level(0.0)]);
        assert!(r.finish(&[0.0; 31]).err().unwrap().contains("silent"));
        let mut missing = Recording::new(RATE, t);
        missing.update(t + ms(2999), &[], &p).unwrap();
        assert!(missing.update(t + ms(3000), &[], &p).err().unwrap().contains("No sound"));
    }

    #[test]
    fn cancel_when_not_ready_or_held_less_than_a_quarter_second() {
        let t = Instant::now();
        for ready in [true, false] {
            let p = Press::default();
            let mut rec = Recording::new(RATE, t);
            if ready {
                rec.update(t, &[0.25; BLOCK], &p).unwrap();
            }
            p.state.lock().unwrap().stop = Some(t + ms(249));
            assert_eq!(rec.update(t + ms(251), &[0.25; BLOCK], &p).err(), Some(SHORT));
        }
    }

    #[test]
    fn release_flushes_tail_and_partial_packet_once() {
        let t = Instant::now();
        let mut r = Recording::new(RATE, t);
        let p = Press::default();
        r.update(t, &[0.25; 4000], &p).unwrap();
        events(&p);
        p.state.lock().unwrap().stop = Some(t + ms(250));
        assert!(matches!(r.update(t + ms(389), &[0.5; 2224], &p), Ok(Step::Continue)));
        assert!(matches!(r.update(t + ms(390), &[], &p), Ok(Step::Finish)));
        assert_eq!(events(&p), [Event::Thinking]);
        let audio = r.finish(&[1.0; 16]).unwrap().encode();
        assert_eq!(audio.len(), 44 + 2 * 6240);
        assert_eq!(&audio[audio.len() - 2..], &32767i16.to_le_bytes());
    }

    #[test]
    fn recording_length_is_bounded_even_during_the_tail() {
        let t = Instant::now();
        let mut r = Recording::new(RATE, t);
        let p = Press::default();
        r.update(t, &vec![0.01; 115 * RATE + 17], &p).unwrap();
        assert!(p.state.lock().unwrap().full);
        let audio = r.finish(&[0.02; 31]).unwrap();
        assert_eq!(audio.raw.len(), 115 * RATE);
        assert_eq!(audio.raw.last(), Some(&0.01));
    }

    #[test]
    fn preview_requires_enough_new_samples_and_adapts_to_cost() {
        for (cost, rest) in [(20, 150), (310, 310)] {
            let t = Instant::now();
            let samples = vec![0.02; FIRST + NEXT];
            let mut rec = Recording::new(RATE, t);
            let preview = &mut rec.preview;
            let p = Press::default();
            assert!(matches!(preview.prepare(t, &samples[..FIRST - 1]), Step::Continue));
            let Step::Preview(parts) = preview.prepare(t, &samples[..FIRST]) else { panic!() };
            Read::Preview(parts).perform(&p, &|wav| {
                assert_eq!(wav.len(), 44 + 2 * 9600);
                Ok("  opening ".into())
            });
            rec.audio.stream = samples.clone();
            let finished = t + ms(cost);
            assert!(matches!(preview.poll(finished, &mut rec.audio, 0, &p), Step::Continue));
            assert_eq!(events(&p), [Event::Preview("opening".into())]);
            assert!(matches!(preview.poll(finished + ms(rest - 1), &mut rec.audio, 0, &p), Step::Continue));
            assert!(matches!(preview.prepare(finished + ms(rest), &samples[..FIRST + NEXT - 1]), Step::Continue));
            let Step::Preview(parts) = preview.poll(finished + ms(rest), &mut rec.audio, 0, &p) else { panic!() };
            assert_eq!(parts[0].len(), 12000);
        }
    }

    #[test]
    fn long_previews_cut_near_silence_and_do_not_repeat_the_prefix() {
        let t = Instant::now();
        let p = Press::default();
        let mut rec = Recording::new(RATE, t);
        let pause = 11 * RATE;
        rec.audio.stream = vec![0.25; SPAN + RATE];
        rec.audio.stream[pause - RATE / 10..pause + RATE / 10].fill(0.0);
        let preview = &mut rec.preview;
        let Step::Preview(parts) = preview.poll(t, &mut rec.audio, 0, &p) else { panic!() };
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), [pause, 5 * RATE]);
        Read::Preview(parts).perform(&p, &move |data| Ok(if data.len() == 44 + 2 * pause { "first" } else { "draft" }.into()));
        preview.poll(t + ms(20), &mut rec.audio, 0, &p);
        assert_eq!(events(&p), [Event::Preview("first draft".into())]);
        rec.audio.stream.extend(vec![0.125; RATE]);
        let Step::Preview(parts) = preview.poll(t + ms(170), &mut rec.audio, 0, &p) else { panic!() };
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].len(), 6 * RATE);
        Read::Preview(parts).perform(&p, &|_| Ok("revised".into()));
        preview.poll(t + ms(180), &mut rec.audio, 0, &p);
        assert_eq!(events(&p), [Event::Preview("first revised".into())]);
    }

    #[test]
    fn failed_preview_cannot_cancel_or_replace_a_final_reading() {
        let t = Instant::now();
        let p = Press::default();
        let mut r = Recording::new(RATE, t);
        let Step::Preview(parts) = r.update(t, &[0.1; RATE], &p).unwrap() else { panic!() };
        Read::Preview(parts).perform(&p, &|_| Err("not ready".into()));
        r.update(t + ms(10), &[], &p).unwrap();
        assert!(matches!(r.update(t + ms(1000), &[0.1; RATE], &p), Ok(Step::Continue)));
        assert!(events(&p).iter().all(|e| !matches!(e, Event::Preview(_) | Event::Error(_))));
        Read::Final(r.finish(&[]).unwrap()).perform(&p, &|data| {
            assert_eq!(data.len(), 44 + 4 * RATE);
            Ok("complete".into())
        });
        assert_eq!(events(&p), [Event::Final("complete".into())]);
    }
}
