//! The speech engine: one per Windows user, started by whichever app needs it first. See `lib.rs` for the protocol.
//!   speech --serve          wait for apps
//!   speech --stop           end the running engine
//!   speech --read A.WAV...  print what each says, and how long it took
#![windows_subsystem = "windows"]
mod model;
mod sound;
mod words;

use model::{Done, Model};
use serde_json::{Value, json};
use sound::{RATE, Sound};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::io::FromRawHandle,
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, channel},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
    System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT},
};

const ALONE: Duration = Duration::from_secs(30); // nobody is connected
const QUIET: Duration = Duration::from_secs(15 * 60); // somebody is, but says nothing: give the memory back
const BROKEN: &str = "Local speech could not start. Run its setup again to repair it.";
const FAILED: &str = "Speech did not work on that recording. Try again.";

struct Engine {
    home: PathBuf,
    settings: Value,
    /// What the graphics card said when it was not used.
    refused: Option<String>,
    model: Option<Model>,
    /// The card takes seconds to get ready. The processor listens until then.
    card: Option<Receiver<Result<Model, String>>>,
}

impl Engine {
    fn new(home: PathBuf) -> Self {
        let settings = fs::read(home.join("speech.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        Self { home, settings, refused: None, model: None, card: None }
    }

    fn name(&self) -> &str {
        self.settings["model"].as_str().filter(|n| !n.contains(['/', '\\', ':']) && *n != "..").unwrap_or("parakeet-tdt-0.6b-v2")
    }

    fn model(&mut self) -> Done<&mut Model> {
        let dir = self.home.join("models").join(self.name());
        if self.model.is_none() {
            self.model = Some(load(&self.home, &dir, false)?);
            if self.refused.is_none() && self.settings["device"] != "cpu" {
                let (ready, card) = channel();
                let (dir, home) = (dir.clone(), self.home.clone());
                self.card = Some(card);
                std::thread::spawn(move || {
                    let _ = ready.send(load(&home, &dir, true).map_err(|e| e.to_string()));
                });
            }
        }
        if let Some(made) = self.card.as_ref().and_then(|c| c.try_recv().ok()) {
            self.arrived(made);
        }
        Ok(self.model.as_mut().unwrap())
    }

    fn arrived(&mut self, made: Result<Model, String>) {
        self.card = None;
        match made {
            Ok(m) => self.model = Some(m),
            Err(e) => {
                note(&self.home, &format!("not on the gpu: {e}"));
                self.refused = Some(e);
            }
        }
    }

    /// A card that fails or crawls, because something else filled its memory, hands over to the processor.
    fn read(&mut self, piece: &[f32]) -> Done<String> {
        let began = Instant::now();
        let model = self.model()?;
        let gpu = model.device == "gpu";
        let read = model.read(piece);
        let limit = Duration::from_secs_f32(1.0 + piece.len() as f32 / RATE as f32 / 10.0);
        let trouble = match &read {
            Err(e) => e.to_string(),
            Ok(_) if began.elapsed() > limit => "it became slow".into(),
            Ok(_) => return read,
        };
        if !gpu {
            return read;
        }
        note(&self.home, &format!("off the gpu: {trouble}"));
        self.refused = Some(trouble);
        self.model = None;
        if read.is_ok() { read } else { self.model()?.read(piece) }
    }

    fn hear(&mut self, wav: &[u8], hints: &[String]) -> Value {
        let began = Instant::now();
        let samples = match sound::read(wav) {
            Ok(s) => s,
            Err(e) => return json!({"ok": false, "error": e}),
        };
        // Silence too: whoever sends it is about to speak.
        if let Err(e) = self.model() {
            note(&self.home, &e.to_string());
            return json!({"ok": false, "error": BROKEN});
        }
        let heard = (samples.len() > RATE * 3 / 20).then(|| Sound::new(samples)).flatten();
        let mut text = String::new();
        if let Some(sound) = heard {
            for piece in sound.pieces() {
                match self.read(&piece) {
                    Ok(t) => text = format!("{text} {t}"),
                    Err(e) => {
                        note(&self.home, &e.to_string());
                        return json!({"ok": false, "error": FAILED});
                    }
                }
            }
            text = if words::invented(&text, sound.loud, sound.contrast) { String::new() } else { words::tidy(&text, hints) };
        }
        json!({"ok": true, "text": text, "ms": began.elapsed().as_millis() as u64})
    }
}

fn load(home: &Path, dir: &Path, gpu: bool) -> Done<Model> {
    let began = Instant::now();
    let model = Model::load(dir, gpu)?;
    note(home, &format!("on the {} after {:.1} s", model.device, began.elapsed().as_secs_f32()));
    Ok(model)
}

/// What went on, never what was said.
fn note(home: &Path, line: &str) {
    if let Ok(mut f) = File::options().create(true).append(true).open(home.join("speech.log")) {
        let _ = writeln!(f, "{line}");
    }
}

fn answer(engine: &Mutex<Engine>, question: &Value, wav: &[u8]) -> Value {
    let mut engine = engine.lock().unwrap_or_else(PoisonError::into_inner);
    match question["op"].as_str() {
        Some("load") => match engine.model() {
            Ok(m) => {
                let device = m.device;
                json!({"ok": true, "device": device, "model": engine.name()})
            }
            Err(e) => {
                note(&engine.home, &e.to_string());
                json!({"ok": false, "error": BROKEN})
            }
        },
        Some("hear") => {
            let hints: Vec<String> =
                question["hints"].as_array().into_iter().flatten().take(30).filter_map(|h| h.as_str()).filter(|h| h.len() < 100).map(String::from).collect();
            engine.hear(wav, &hints)
        }
        Some("stop") => json!({"ok": true}),
        _ => json!({"ok": false, "error": "The speech engine is older than this app. Run its setup again."}),
    }
}

/// One side of a pipe that only this Windows user and the system can open, and only from this PC.
fn door(name: &[u16], first: bool) -> io::Result<File> {
    let rule: Vec<u16> = "D:P(A;;GA;;;OW)(A;;GA;;;SY)\0".encode_utf16().collect();
    unsafe {
        let mut descriptor = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(rule.as_ptr(), SDDL_REVISION_1, &mut descriptor, null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let security = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor, bInheritHandle: 0 };
        let pipe = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 },
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 16,
            1 << 16,
            0,
            &security,
        );
        let error = io::Error::last_os_error();
        LocalFree(descriptor.cast());
        if pipe == INVALID_HANDLE_VALUE { Err(error) } else { Ok(File::from_raw_handle(pipe.cast())) }
    }
}

fn talk(mut pipe: File, engine: &Mutex<Engine>, used: &Mutex<Instant>) -> io::Result<()> {
    loop {
        let mut sizes = [0; 8];
        pipe.read_exact(&mut sizes)?;
        let [a, b] = [0, 4].map(|i| u32::from_le_bytes(sizes[i..i + 4].try_into().unwrap()) as usize);
        if a > 64_000 || b > sound::LARGEST + 1000 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (mut head, mut wav) = (vec![0; a], vec![0; b]);
        pipe.read_exact(&mut head)?;
        pipe.read_exact(&mut wav)?;
        let question: Value = serde_json::from_slice(&head)?;
        let body = answer(engine, &question, &wav).to_string();
        *used.lock().unwrap() = Instant::now();
        pipe.write_all(&[&(body.len() as u32).to_le_bytes()[..], body.as_bytes()].concat())?;
        pipe.flush()?;
        if question["op"] == "stop" {
            std::process::exit(0);
        }
    }
}

fn serve(home: PathBuf) -> Done<()> {
    let name: Vec<u16> = speech::pipe(&home).encode_utf16().chain([0]).collect();
    let Ok(mut pipe) = door(&name, true) else { return Ok(()) }; // another engine was quicker
    let _ = fs::remove_file(home.join("speech.log"));
    model::runtime(&home.join("runtime")).inspect_err(|e| note(&home, &e.to_string()))?;
    let engine = Arc::new(Mutex::new(Engine::new(home)));
    let (used, guests) = (Arc::new(Mutex::new(Instant::now())), Arc::new(AtomicUsize::new(0)));
    {
        let (engine, used, guests) = (engine.clone(), used.clone(), guests.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let quiet = used.lock().unwrap().elapsed();
                // Holding the engine means nothing is being read while it leaves.
                if quiet > if guests.load(Ordering::SeqCst) == 0 { ALONE } else { QUIET }
                    && let Ok(_idle) = engine.try_lock()
                {
                    std::process::exit(0);
                }
            }
        });
    }
    loop {
        use std::os::windows::io::AsRawHandle;
        let met = unsafe { ConnectNamedPipe(pipe.as_raw_handle().cast(), null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED };
        let guest = std::mem::replace(&mut pipe, door(&name, false)?);
        if met {
            guests.fetch_add(1, Ordering::SeqCst);
            let (engine, used, guests) = (engine.clone(), used.clone(), guests.clone());
            std::thread::spawn(move || {
                let _ = talk(guest, &engine, &used);
                *used.lock().unwrap() = Instant::now();
                guests.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }
}

fn read(home: PathBuf, files: &[String]) -> Done<()> {
    model::runtime(&home.join("runtime"))?;
    let mut engine = Engine::new(home);
    let began = Instant::now();
    engine.model()?;
    if let Some(made) = engine.card.take().and_then(|c| c.recv().ok()) {
        engine.arrived(made);
    }
    let device = engine.model()?.device;
    println!("{}", json!({"device": device, "model": engine.name(), "load_ms": began.elapsed().as_millis() as u64, "refused": engine.refused}));
    for file in files {
        println!("{}", engine.hear(&fs::read(file)?, &[]));
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = speech::home();
    let done = match args.first().map(String::as_str) {
        Some("--serve") => serve(home),
        Some("--stop") => speech::Client::new(home).stop().map_err(Into::into),
        Some("--read") => read(home, &args[1..]),
        _ => Err("speech --serve | --stop | --read FILE.WAV...".into()),
    };
    if let Err(e) = done {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
