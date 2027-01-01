//! The connection to the speech engine of this PC. Whoever needs it first starts it, everyone else joins, so the
//! model is loaded once however many apps listen. It leaves by itself when nobody is connected.
//!
//! One question at a time, over a named pipe only this Windows user can open:
//!   ask:    u32 length of the JSON, u32 length of the sound, JSON, sound (16 kHz mono 16-bit WAV)
//!   answer: u32 length, JSON
//!   {"op":"load"}                   -> {"ok":true,"device":"gpu|cpu","model":"..."} once it can listen
//!   {"op":"hear","hints":["name"]}  -> {"ok":true,"text":"...","ms":42} or {"ok":false,"error":"for the user"}
//!   {"op":"stop"}                   -> {"ok":true}, then the engine leaves
//! Sound stays in memory on both sides: nothing is written or logged.

#[cfg(feature = "mic")]
pub mod mic;

use serde_json::Value;
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{RecvTimeoutError, channel},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_PIPE_BUSY},
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{CREATE_NO_WINDOW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess},
    },
};

const STARTS_WITHIN: Duration = Duration::from_secs(15);
const ANSWERS_WITHIN: Duration = Duration::from_secs(120); // loading the model, then two minutes of speech

/// Where the engine, its runtime and its models live, for every app of this Windows user.
pub fn home() -> PathBuf {
    env::var_os("SPEECH_HOME").map_or_else(|| PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Speech"), PathBuf::from)
}

/// Setup writes `complete` last.
pub fn installed(home: &Path) -> bool {
    home.join("speech.exe").is_file() && home.join("complete").is_file()
}

/// One pipe per installation, so a test copy never meets the real one.
pub fn pipe(home: &Path) -> String {
    let path = home.to_string_lossy().replace('/', "\\").to_lowercase();
    let hash = path.trim_end_matches('\\').bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    format!(r"\\.\pipe\speech-{hash:016x}")
}

pub struct Client {
    home: PathBuf,
    line: Option<(File, u32)>,
}

impl Client {
    pub fn new(home: PathBuf) -> Self {
        Self { home, line: None }
    }

    /// Whether an engine answered before. It may have left since.
    pub fn connected(&self) -> bool {
        self.line.is_some()
    }

    /// Starts the engine if it is not there. An engine that leaves just then is started again.
    pub fn ask(&mut self, question: &Value, sound: &[u8]) -> io::Result<Value> {
        match self.once(question, sound) {
            Err(e) if !matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::PermissionDenied) => self.once(question, sound),
            answer => answer,
        }
    }

    /// Asks the engine to leave, if it is there. It is not started for this.
    pub fn stop(&mut self) -> io::Result<()> {
        match self.open() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
            Ok(line) => {
                self.line = Some(line);
                self.once(&serde_json::json!({"op": "stop"}), &[])?;
                self.line = None;
                Ok(())
            }
        }
    }

    fn once(&mut self, question: &Value, sound: &[u8]) -> io::Result<Value> {
        let (mut pipe, pid) = match self.line.take() {
            Some(line) => line,
            None => self.connect()?,
        };
        // A pipe cannot time out by itself. An engine that hangs is ended, which ends the wait too.
        let (done, waiting) = channel::<()>();
        let watch = std::thread::spawn(move || {
            let late = waiting.recv_timeout(ANSWERS_WITHIN) == Err(RecvTimeoutError::Timeout);
            if late {
                end(pid);
            }
            late
        });
        let answer = exchange(&mut pipe, question, sound);
        drop(done);
        if watch.join().unwrap_or(false) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let answer = answer?;
        self.line = Some((pipe, pid));
        Ok(answer)
    }

    fn connect(&self) -> io::Result<(File, u32)> {
        let began = Instant::now();
        let mut started: Option<Child> = None;
        loop {
            match self.open() {
                // Ours may have met one that was just leaving, and left too.
                Err(e) if e.kind() == io::ErrorKind::NotFound && began.elapsed() < STARTS_WITHIN => {
                    if started.as_mut().is_none_or(|c| !matches!(c.try_wait(), Ok(None))) {
                        started = Some(self.start()?);
                    }
                }
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && began.elapsed() < STARTS_WITHIN => {}
                answer => return answer,
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn start(&self) -> io::Result<Child> {
        Command::new(self.home.join("speech.exe"))
            .arg("--serve")
            .env("SPEECH_HOME", &self.home)
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    }

    fn open(&self) -> io::Result<(File, u32)> {
        let pipe = File::options().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(pipe(&self.home))?;
        let mut pid = 0;
        // Somebody's voice goes in here: only the installed engine may be on the other end.
        let engine = if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 { None } else { image(pid) };
        match engine {
            None => return Err(io::ErrorKind::NotFound.into()), // it is just leaving
            Some(path) if !same(&path, &self.home.join("speech.exe")) => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} answers in place of the speech engine", path.display())));
            }
            Some(_) => {}
        }
        Ok((pipe, pid))
    }
}

fn exchange(pipe: &mut File, question: &Value, sound: &[u8]) -> io::Result<Value> {
    let head = question.to_string();
    let mut frame = [(head.len() as u32).to_le_bytes(), (sound.len() as u32).to_le_bytes()].concat();
    frame.extend_from_slice(head.as_bytes());
    frame.extend_from_slice(sound);
    pipe.write_all(&frame)?;
    let mut size = [0; 4];
    pipe.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > 1_000_000 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; size];
    pipe.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn image(pid: u32) -> Option<PathBuf> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let (mut name, mut size) = ([0u16; 1024], 1024);
        let ok = QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut size);
        CloseHandle(process);
        (ok != 0).then(|| String::from_utf16_lossy(&name[..size as usize]).into())
    }
}

fn same(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn end(pid: u32) {
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !process.is_null() {
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
    }
}
