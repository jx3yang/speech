//! Generated signals, a synthetic capture device and a local in-memory recognizer.
//! No real recording, network connection or installed model is needed.

use super::*;
use signal::{Filter, RATE, wav};
use std::{
    f64::consts::TAU,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

#[test]
fn pcm_header_levels_and_rounding() {
    let encoded = wav(&[-1.1, -0.5, 0.0, 0.5, 1.1]);
    assert_eq!(&encoded[..4], b"RIFF");
    assert_eq!(&encoded[4..8], &46u32.to_le_bytes());
    assert_eq!(&encoded[8..16], b"WAVEfmt ");
    assert_eq!(&encoded[16..24], &[16, 0, 0, 0, 1, 0, 1, 0]);
    assert_eq!(&encoded[24..28], &16000u32.to_le_bytes());
    assert_eq!(&encoded[28..32], &32000u32.to_le_bytes());
    assert_eq!(&encoded[32..36], &[2, 0, 16, 0]);
    assert_eq!(&encoded[36..40], b"data");
    assert_eq!(&encoded[40..44], &10u32.to_le_bytes());
    let got: Vec<_> = encoded[44..].as_chunks::<2>().0.iter().copied().map(i16::from_le_bytes).collect();
    assert_eq!(got, [-32767, -16383, 0, 16384, 32767]);
}

#[test]
fn streamed_prefix_and_finished_audio_match_one_pass_across_packet_boundaries() {
    for source in [16_000, 44_100, 48_000] {
        let f = Filter::new(source);
        let input: Vec<f32> = (0..source + 191).map(|i| (i as f64 * (0.1 + i as f64 / 32000.0)).cos() as f32).collect();
        let expected = f.finish(&input, Vec::new());
        let mut stream = Vec::new();
        for end in (7..input.len()).step_by(887) {
            f.extend_preview(&input[..end], &mut stream);
        }
        f.extend_preview(&input, &mut stream);
        assert!(expected.len() - stream.len() <= 320);
        assert_eq!(stream, expected[..stream.len()]);
        assert_eq!(f.finish(&input, stream), expected);
    }
}

#[test]
fn voice_band_is_flat_and_high_frequencies_do_not_alias() {
    for source in [44_100, 48_000] {
        let filter = Filter::new(source);
        for hz in [100, 1000, 4000, 6000, 9000, 12000, 15000, 20000] {
            let samples: Vec<f32> = (0..source / 5).map(|i| (TAU * (i * hz) as f64 / source as f64).sin() as f32).collect();
            let out = filter.finish(&samples, Vec::new());
            assert_eq!(out.len(), RATE / 5);
            let center = &out[800..2400];
            let power = center.iter().map(|&x| 2.0 * (x as f64).powi(2)).sum::<f64>() / center.len() as f64;
            let db = 10.0 * power.log10();
            assert!(if hz <= 6000 { db.abs() < 0.5 } else { db < -60.0 }, "{source} Hz input at {hz} Hz measured {db} dB");
        }
    }
}

fn next(mic: &mut Mic) -> Event {
    let end = Instant::now() + Duration::from_secs(4);
    loop {
        match mic.poll() {
            None | Some(Event::Level(_)) => {
                assert!(Instant::now() < end, "timed out waiting for the input worker");
                thread::sleep(Duration::from_millis(2));
            }
            Some(event) => return event,
        }
    }
}

#[test]
fn the_worker_reports_denial_without_waiting_for_recognition() {
    struct Denied;
    impl Input for Denied {
        fn open(_: Option<&str>) -> MicResult<Self> {
            Err("Access denied")
        }
        fn is_current(&self) -> bool {
            unreachable!()
        }
        fn rate(&self) -> usize {
            unreachable!()
        }
        fn start(&mut self) -> MicResult<()> {
            unreachable!()
        }
        fn read(&mut self) -> MicResult<&[f32]> {
            unreachable!()
        }
        fn finish(&mut self) -> MicResult<&[f32]> {
            unreachable!()
        }
    }
    let mut mic = Mic::with_input::<Denied>(Box::new(|_| Ok(String::new())), None);
    mic.start();
    assert_eq!(next(&mut mic), Event::Error("Access denied".into()));
    assert_eq!(mic.poll(), None);
}

#[test]
fn synthetic_device_reuse_replacement_cancellation_and_cleanup() {
    static INPUT: AtomicUsize = AtomicUsize::new(0);
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    static CLOSED: AtomicUsize = AtomicUsize::new(0);
    static UNPLUGGED: AtomicBool = AtomicBool::new(false);
    struct Tone {
        index: usize,
        first: bool,
    }
    impl Input for Tone {
        fn open(_: Option<&str>) -> MicResult<Self> {
            OPENED.fetch_add(1, SeqCst);
            Ok(Self { index: INPUT.load(SeqCst), first: true })
        }
        fn is_current(&self) -> bool {
            self.index == INPUT.load(SeqCst)
        }
        fn rate(&self) -> usize {
            RATE
        }
        fn start(&mut self) -> MicResult<()> {
            self.first = true;
            Ok(())
        }
        fn read(&mut self) -> MicResult<&[f32]> {
            if UNPLUGGED.load(SeqCst) {
                return Err("unplugged");
            }
            Ok(if std::mem::take(&mut self.first) { &[0.1; 4096] } else { &[] })
        }
        fn finish(&mut self) -> MicResult<&[f32]> {
            Ok(&[0.2; 7])
        }
    }
    impl Drop for Tone {
        fn drop(&mut self) {
            CLOSED.fetch_add(1, SeqCst);
        }
    }

    let (send, calls) = channel();
    let (reply, listen) = channel();
    let mut mic = Mic::with_input::<Tone>(
        Box::new(move |wav| {
            send.send(wav.len()).unwrap();
            if wav.is_empty() {
                return Ok(String::new());
            }
            listen.recv_timeout(Duration::from_secs(4)).unwrap()
        }),
        None,
    );
    let call = || calls.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!(OPENED.load(SeqCst), 0);
    mic.start();
    mic.stop();
    assert_eq!(next(&mut mic), Event::Error(SHORT.into()));
    // An immediate release may precede the first warm-up. Drain it if it started.
    mic.start();
    assert_eq!(next(&mut mic), Event::Listening);
    assert_eq!(call(), 0);
    let opened = OPENED.load(SeqCst);
    mic.cancel();
    assert_eq!(next(&mut mic), Event::Cancelled);
    assert_eq!(mic.poll(), None);
    mic.start();
    assert_eq!(next(&mut mic), Event::Listening);
    assert_eq!(OPENED.load(SeqCst), opened);
    thread::sleep(Duration::from_millis(260));
    mic.stop();
    mic.stop();
    assert_eq!(next(&mut mic), Event::Thinking);
    let mut n = call();
    while n == 0 {
        n = call();
    }
    assert_eq!(n, 44 + 2 * (4096 + 7));
    // A slow final must neither stall a new press nor deliver to it.
    INPUT.fetch_add(1, SeqCst);
    mic.start();
    assert_eq!(next(&mut mic), Event::Listening);
    assert_eq!(OPENED.load(SeqCst), opened + 1);
    reply.send(Ok("discard this".to_owned())).unwrap();
    assert_eq!(call(), 0);
    thread::sleep(Duration::from_millis(260));
    mic.stop();
    assert_eq!(next(&mut mic), Event::Thinking);
    assert_eq!(call(), n);
    reply.send(Ok("  finished  ".to_owned())).unwrap();
    assert_eq!(next(&mut mic), Event::Final("finished".into()));
    assert_eq!(mic.poll(), None);
    let deadline = Instant::now() + LINGER + Duration::from_secs(1);
    while CLOSED.load(SeqCst) < OPENED.load(SeqCst) {
        assert!(Instant::now() < deadline, "device linger did not expire");
        thread::sleep(Duration::from_millis(20));
    }
    UNPLUGGED.store(true, SeqCst);
    mic.start();
    assert_eq!(next(&mut mic), Event::Error("unplugged".into()));
    UNPLUGGED.store(false, SeqCst);
    mic.start();
    assert_eq!(next(&mut mic), Event::Listening);
    drop(mic);
    assert_eq!(CLOSED.load(SeqCst), OPENED.load(SeqCst));
}
