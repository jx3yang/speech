//! The real engine with the installed model, in a folder of its own. Passes without doing anything when speech is not installed.
use serde_json::{Value, json};
use speech::{Client, home, installed, pipe};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};

const SENTENCE: &str = "Run pytest again and ask Codex to refactor the reader.";

fn link(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() { link(&entry.path(), &target) } else { fs::hard_link(entry.path(), target).unwrap() }
    }
}

struct Home(PathBuf);
impl Home {
    fn new(settings: Value) -> Option<Self> {
        let real = home();
        if !installed(&real) {
            return None;
        }
        // Next to the real one: files can only be shared within a drive.
        let dir = real.with_file_name(format!("Speech-test-{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""));
        for part in ["runtime", "models"] {
            link(&real.join(part), &dir.join(part));
        }
        fs::copy(env!("CARGO_BIN_EXE_speech"), dir.join("speech.exe")).unwrap();
        let mut all: Value = serde_json::from_slice(&fs::read(real.join("speech.json")).unwrap()).unwrap();
        all.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
        fs::write(dir.join("speech.json"), all.to_string()).unwrap();
        fs::write(dir.join("complete"), "ok").unwrap();
        Some(Self(dir))
    }
    fn client(&self) -> Client {
        Client::new(self.0.clone())
    }
    fn running(&self) -> bool {
        File::options().read(true).write(true).open(pipe(&self.0)).is_ok()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.client().stop();
        for _ in 0..50 {
            if fs::remove_dir_all(&self.0).is_ok() {
                break;
            }
            sleep(Duration::from_millis(100));
        }
    }
}

fn speak(home: &Home) -> Vec<u8> {
    let path = home.0.join("said.wav");
    let script = "Add-Type -AssemblyName System.Speech
        $f = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, 'Sixteen', 'Mono')
        $s = New-Object System.Speech.Synthesis.SpeechSynthesizer
        $s.SetOutputToWaveFile($env:OUT, $f); $s.Speak($env:SAY); $s.Dispose()";
    assert!(
        Command::new("powershell")
            .args(["-NoProfile", "-Command", script])
            .env("OUT", &path)
            .env("SAY", SENTENCE)
            .creation_flags(0x0800_0000)
            .status()
            .unwrap()
            .success()
    );
    fs::read(path).unwrap()
}

fn silent(seconds: usize, noise: bool) -> Vec<u8> {
    let bytes = seconds * 32_000;
    let mut out = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data".to_vec();
    out.extend((bytes as u32).to_le_bytes());
    let mut x = 1u32;
    out.extend((0..bytes).map(|_| {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        if noise { (x >> 24) as u8 } else { 0 }
    }));
    out
}

fn hear(c: &mut Client, wav: &[u8]) -> Value {
    c.ask(&json!({"op": "hear", "hints": []}), wav).unwrap()
}

#[test]
fn apps_share_one_engine() {
    let Some(home) = Home::new(json!({})) else { return };
    let wav = speak(&home);
    assert!(!home.running());
    // Everybody starts at once. One engine wins, and all of them are heard.
    let said: Vec<Value> =
        std::thread::scope(|s| (0..4).map(|_| s.spawn(|| hear(&mut home.client(), &wav))).collect::<Vec<_>>().into_iter().map(|t| t.join().unwrap()).collect());
    assert!(said.iter().all(|a| a["text"] == SENTENCE), "{said:?}");
    let notes = fs::read_to_string(home.0.join("speech.log")).unwrap();
    println!("{notes}{}", said[0]);
    assert_eq!(notes.matches("on the cpu").count(), 1, "{notes}"); // loaded once, and it did not wait for the card
    assert!(!notes.contains("pytest"));

    let mut a = home.client();
    assert_eq!(a.ask(&json!({"op": "load"}), &[]).unwrap()["ok"], true);
    assert!(hear(&mut a, &wav)["ms"].as_u64().unwrap() < 1000);
    // The card takes over while everybody keeps being heard.
    let began = Instant::now();
    let device = loop {
        assert_eq!(hear(&mut a, &wav)["text"], SENTENCE);
        let device = a.ask(&json!({"op": "load"}), &[]).unwrap()["device"].clone();
        if device == "gpu" || began.elapsed() > Duration::from_secs(20) {
            break device;
        }
    };
    println!("{device} after {:?}, then {}", began.elapsed(), hear(&mut a, &wav));
    for odd in [silent(3, false), silent(3, true)] {
        assert_eq!(hear(&mut a, &odd)["text"], "");
    }
    assert!(hear(&mut a, b"nonsense")["error"].as_str().unwrap().contains("readable"));
    assert!(hear(&mut a, &silent(121, false))["error"].as_str().unwrap().contains("two minutes"));
    assert_eq!(a.ask(&json!({"op": "dance"}), &[]).unwrap()["ok"], false);

    // A program that talks nonsense loses only its own line.
    for junk in [&b"\xff\xff\xff\xff\xff\xff\xff\xff"[..], b"\x02\0\0\0\0\0\0\0{{"] {
        let mut raw = File::options().read(true).write(true).open(pipe(&home.0)).unwrap();
        raw.write_all(junk).unwrap();
        assert!(raw.read(&mut [0; 4]).map_or(true, |n| n == 0));
    }
    assert_eq!(hear(&mut a, &wav)["text"], SENTENCE);

    // It was ended behind our back: the next question starts it again.
    home.client().stop().unwrap();
    assert_eq!(hear(&mut a, &wav)["text"], SENTENCE);

    // The last app leaves, so the engine does too.
    drop(a);
    let began = Instant::now();
    sleep(Duration::from_secs(25));
    while home.running() && began.elapsed() < Duration::from_secs(100) {
        sleep(Duration::from_secs(35)); // looking counts as a visit
    }
    assert!(!home.running());
}

#[test]
fn the_processor_steps_in() {
    let Some(home) = Home::new(json!({"device": "auto"})) else { return };
    let wav = speak(&home);
    // A card that cannot be used: its half of the model is gone.
    let name = serde_json::from_slice::<Value>(&fs::read(home.0.join("speech.json")).unwrap()).unwrap()["model"].as_str().unwrap().to_owned();
    let _ = fs::remove_file(home.0.join("models").join(name).join("encoder-model.fp16.onnx"));
    let mut c = home.client();
    let loaded = c.ask(&json!({"op": "load"}), &[]).unwrap();
    assert_eq!((&loaded["ok"], &loaded["device"]), (&json!(true), &json!("cpu")));
    assert_eq!(hear(&mut c, &wav)["text"], SENTENCE);
}

#[test]
fn an_impostor_hears_nothing() {
    let Some(home) = Home::new(json!({})) else { return };
    // Another program sits on the pipe: here a copy of the engine from a different place.
    let other = home.0.join("elsewhere.exe");
    fs::copy(home.0.join("speech.exe"), &other).unwrap();
    let mut thief = Command::new(&other).arg("--serve").env("SPEECH_HOME", &home.0).spawn().unwrap();
    while !home.running() {
        sleep(Duration::from_millis(50));
    }
    let refused = home.client().ask(&json!({"op": "load"}), &[]).unwrap_err();
    thief.kill().unwrap();
    thief.wait().unwrap();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied, "{refused}");
}
