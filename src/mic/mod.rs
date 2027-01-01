//! Push-to-talk input for Windows applications.
//!
//! Create one [Mic] with a recognizer, [start](Mic::start) on press, then
//! [stop](Mic::stop) on release or [cancel](Mic::cancel) to discard the turn.
//! Drain [Mic::poll] regularly. Replace the displayed draft on every preview.
//! Only [Event::Final] is the transcript of the whole recording.
//!
//! No input device is opened until a press. Capture and recognition each have
//! their own thread. The recognizer is called serially, with an empty vector to
//! warm up and otherwise a complete 16 kHz mono signed 16-bit PCM WAV.
//! The application supplies the recognizer and controls where the text goes.

mod device;
pub use device::inputs;
mod record;
mod signal;
#[cfg(test)]
mod tests;

use record::{Recording, Step};
use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type MicResult<T> = Result<T, &'static str>;
type Recognizer = dyn Fn(Vec<u8>) -> Result<String, String> + Send;

const SHORT: &str = "Hold the key while you talk.";
const FAILED: &str = "Speech recognition failed. Try again.";
const LINGER: Duration = Duration::from_millis(1500);
const POLL: Duration = Duration::from_millis(5);

/// Changes for the current press. A cancelled or superseded press never delivers late text.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Audio is flowing. Time the minimum press from this point.
    Listening,
    /// Smoothed microphone level from 0.0 to 1.0.
    Level(f32),
    /// Replace the previous preview. This text can still change.
    Preview(String),
    /// Recording is ending and a final reading is pending.
    Thinking,
    /// The complete transcript, possibly empty if no words were recognized.
    Final(String),
    /// Recording or recognition ended without a transcript.
    Error(String),
    /// The application discarded this press.
    Cancelled,
}

/// A nonblocking input controller. Dropping it ends capture and discards pending work.
pub struct Mic {
    start: Option<Sender<Arc<Press>>>,
    capture: Option<JoinHandle<()>>,
    current: Option<Arc<Press>>,
}

impl Mic {
    /// Prepare two workers without opening a device. The callback runs on the
    /// recognition worker and should set its own timeout for blocking operations.
    pub fn new(recognize: impl Fn(Vec<u8>) -> Result<String, String> + Send + 'static) -> Self {
        Self::new_on(None, recognize)
    }

    /// Use a specific capture endpoint from inputs(), or follow the communications default.
    pub fn new_on(endpoint: Option<String>, recognize: impl Fn(Vec<u8>) -> Result<String, String> + Send + 'static) -> Self {
        Self::with_input::<device::Device>(Box::new(recognize), endpoint)
    }

    fn with_input<D: Input>(recognize: Box<Recognizer>, endpoint: Option<String>) -> Self {
        let (start, requests) = channel();
        let capture = thread::Builder::new()
            .name("mic-input".into())
            .spawn(move || {
                let Ok(worker) = RecognizerQueue::new(recognize) else { return };
                capture_loop::<D>(requests, worker, endpoint);
            })
            .ok();
        Self { start: Some(start), capture, current: None }
    }

    /// Begin a new press. Any outstanding transcript from the previous one is discarded.
    pub fn start(&mut self) {
        self.cancel();
        let press = Arc::new(Press::default());
        if self.start.as_ref().unwrap().send(press.clone()).is_err() {
            press.emit(Event::Error("Could not start the microphone worker.".into()));
        }
        self.current = Some(press);
    }

    /// Keep the last syllable and request one final reading. Repeated stops are harmless.
    pub fn stop(&mut self) {
        if let Some(press) = &self.current {
            press.state.lock().unwrap().stop.get_or_insert_with(Instant::now);
        }
    }

    /// Discard audio and pending text, including responses already waiting to be polled.
    pub fn cancel(&mut self) {
        if let Some(press) = &self.current {
            let mut state = press.state.lock().unwrap();
            state.cancelled = true;
            state.events.clear();
            state.events.push_back(Event::Cancelled);
        }
    }

    /// True after the 115-second limit. Further audio will be ignored until release.
    pub fn at_limit(&self) -> bool {
        self.current.as_ref().is_some_and(|p| {
            let state = p.state.lock().unwrap();
            state.full && !state.cancelled
        })
    }

    /// Take the next event, if any. Consecutive levels and previews are coalesced.
    pub fn poll(&mut self) -> Option<Event> {
        if self.capture.as_ref().is_none_or(|handle| handle.is_finished()) {
            let press = self.current.take()?;
            return Some(if press.cancelled() { Event::Cancelled } else { Event::Error("The microphone worker stopped.".into()) });
        }
        let event = self.current.as_ref()?.state.lock().unwrap().events.pop_front()?;
        if matches!(event, Event::Final(_) | Event::Error(_) | Event::Cancelled) {
            self.current = None;
        }
        Some(event)
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.cancel();
        self.start.take();
        // Wait for the device, never for an application callback that may be blocked.
        if let Some(capture) = self.capture.take() {
            let _ = capture.join();
        }
    }
}

#[derive(Default)]
struct Press {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    cancelled: bool,
    done: bool,
    stop: Option<Instant>,
    full: bool,
    events: VecDeque<Event>,
    preview: Option<Result<Vec<String>, ()>>,
}

impl Press {
    fn cancelled(&self) -> bool {
        self.state.lock().unwrap().cancelled
    }

    fn listening(&self) -> bool {
        let s = self.state.lock().unwrap();
        !s.cancelled && !s.done && s.stop.is_none() && !s.full
    }

    fn emit(&self, event: Event) {
        let mut s = self.state.lock().unwrap();
        if s.cancelled || s.done || (s.stop.is_some() && matches!(event, Event::Preview(_) | Event::Level(_))) {
            return;
        }
        match event {
            Event::Level(_) => s.events.retain(|e| !matches!(e, Event::Level(_))),
            Event::Preview(_) => s.events.retain(|e| !matches!(e, Event::Preview(_))),
            Event::Error(_) | Event::Final(_) => s.done = true,
            _ => {}
        }
        s.events.push_back(event);
    }
}

// The capture thread exclusively owns this object, including creation and release.
trait Input: Sized {
    fn open(endpoint: Option<&str>) -> MicResult<Self>;
    fn is_current(&self) -> bool;
    fn rate(&self) -> usize;
    fn start(&mut self) -> MicResult<()>;
    fn read(&mut self) -> MicResult<&[f32]>;
    fn finish(&mut self) -> MicResult<&[f32]>;
}

fn capture_loop<D: Input>(requests: Receiver<Arc<Press>>, worker: RecognizerQueue, endpoint: Option<String>) {
    let mut device: Option<D> = None;
    loop {
        let press = if device.is_some() {
            match requests.recv_timeout(LINGER) {
                Ok(press) => press,
                Err(RecvTimeoutError::Timeout) => {
                    device = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            let Ok(press) = requests.recv() else { return };
            press
        };
        if !press.listening() {
            press.emit(Event::Error(SHORT.into()));
            continue;
        }
        worker.queue(&press, Read::Warm);
        if device.as_ref().is_some_and(|d| !d.is_current()) {
            device = None;
        }
        if device.is_none() {
            match D::open(endpoint.as_deref()) {
                Ok(input) => device = Some(input),
                Err(message) => {
                    press.emit(Event::Error(message.into()));
                    continue;
                }
            }
        }
        if let Err(message) = capture(device.as_mut().unwrap(), &press, &worker) {
            device = None;
            press.emit(Event::Error(message.into()));
        }
    }
}

fn capture(input: &mut impl Input, press: &Arc<Press>, worker: &RecognizerQueue) -> MicResult<()> {
    if !press.listening() {
        return Err(SHORT);
    }
    input.start()?;
    let mut rec = Recording::new(input.rate(), Instant::now());
    let mut check_device = Instant::now() + Duration::from_millis(500);
    loop {
        if press.cancelled() {
            input.finish()?;
            return Ok(());
        }
        if Instant::now() >= check_device {
            if !input.is_current() {
                return Err("The microphone changed or was unplugged. Start again to use the current device.");
            }
            check_device = Instant::now() + Duration::from_millis(500);
        }
        let block = input.read()?;
        match rec.update(Instant::now(), block, press) {
            Err(SHORT) => {
                input.finish()?;
                press.emit(Event::Error(SHORT.into()));
                return Ok(());
            }
            Err(message) => return Err(message),
            Ok(Step::Continue) => {}
            Ok(Step::Preview(parts)) => worker.queue(press, Read::Preview(parts)),
            Ok(Step::Finish) => {
                let audio = rec.finish(input.finish()?)?;
                worker.queue(press, Read::Final(audio));
                return Ok(());
            }
        }
        thread::sleep(POLL);
    }
}

enum Read {
    Warm,
    Preview(Vec<Vec<f32>>),
    Final(record::Audio),
}

type Pending = Option<(Arc<Press>, Read)>;

// A single waiting slot bounds the audio retained while a recognizer is slow.
// A final replaces an unstarted preview. A new press cancels the previous one.
struct RecognizerQueue {
    slot: Arc<Mutex<Pending>>,
    wake: SyncSender<()>,
}

impl RecognizerQueue {
    fn new(recognize: Box<Recognizer>) -> std::io::Result<Self> {
        let (wake, receive) = sync_channel(1);
        let queue = Self { slot: Arc::default(), wake };
        let slot = queue.slot.clone();
        thread::Builder::new().name("mic-recognition".into()).spawn(move || {
            while receive.recv().is_ok() {
                let pending = slot.lock().unwrap().take();
                if let Some((press, read)) = pending {
                    read.perform(&press, &recognize);
                }
            }
        })?;
        Ok(queue)
    }

    fn queue(&self, press: &Arc<Press>, read: Read) {
        *self.slot.lock().unwrap() = Some((press.clone(), read));
        let _ = self.wake.try_send(());
    }
}

impl Read {
    fn perform(self, press: &Press, recognize: &Recognizer) {
        let hear = |data| catch_unwind(AssertUnwindSafe(|| recognize(data))).unwrap_or_else(|_| Err(FAILED.to_owned())).map(|s| s.trim().to_owned());
        if press.cancelled() {
            return;
        }
        match self {
            Self::Warm => {
                let _ = hear(Vec::new());
            }
            Self::Preview(parts) => {
                let mut words = Vec::new();
                for samples in parts {
                    if !press.listening() {
                        return;
                    }
                    match hear(signal::wav(&samples)) {
                        Ok(part) => words.push(part),
                        Err(_) => {
                            press.state.lock().unwrap().preview = Some(Err(()));
                            return;
                        }
                    }
                }
                press.state.lock().unwrap().preview = Some(Ok(words));
            }
            Self::Final(audio) => {
                let wav = audio.encode();
                if !press.cancelled() {
                    press.emit(match hear(wav) {
                        Ok(text) => Event::Final(text),
                        Err(e) if e.trim().is_empty() => Event::Error(FAILED.to_owned()),
                        Err(e) => Event::Error(e),
                    });
                }
            }
        }
    }
}
