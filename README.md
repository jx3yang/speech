# Speech

Speech to text on your own Windows PC, in one engine that every app shares. English, and offline once installed.

```
one app ────────────┐
another app ────────┼── named pipe ──► speech.exe ── one model, on the graphics card
any other app ──────┘                  %LOCALAPPDATA%\Speech
```

The first app that needs it starts it, the others join. So there is one model in memory and one installation, no matter how many apps listen.
It belongs to no app: each works without the others.

## How it works

- **Model**: NVIDIA Parakeet TDT 0.6B v2, English, on ONNX Runtime with WebGPU. That runs on any maker's graphics card.
- **First use**: the processor listens after about 3 s, and the card takes over when it is ready, about 5 s later.
- **No usable card**: the processor does everything. This also happens when the card fails or becomes slow because something else filled its memory.
- **Leaving**: after 15 minutes without speech, or 30 s after the last app has gone. That frees all memory, about 2 GB on the card.
- **Privacy**: sound is never written or logged, and Microsoft's usage reports are switched off. Only programs of this Windows user can open the pipe, never
  from another computer, and an app checks that the installed engine is on the other end before it sends anything.
- **Settings**: `speech.json` holds `device` (`auto` or `cpu`) and the `model` folder. `speech.log` says what it runs on and why, never what was said.

## Measured

RTX 5060 Laptop, Ryzen 7 8745HX. 150 recordings by 11 people from LibriSpeech, 2,793 words. Middle one of five readings.

| Speech | Processor | **Graphics card (WebGPU)** | Graphics card (CUDA) |
|---|---|---|---|
| 5 s | 230 ms | **60 ms** | 43 ms |
| 15 s | 592 ms | **105 ms** | 86 ms |
| 28 s | 1135 ms | **174 ms** | 140 ms |
| 60 s | 2235 ms | **373 ms** | 316 ms |
| Word errors | 1.86 % | **1.86 %** | 1.86 % |
| Runtime on disk | 44 MB | **44 MB** | 1.4 GB |

CUDA is a little faster, but not enough to notice and not worth 1.4 GB. DirectML cannot run this model. The larger model for the card is not more accurate
on these recordings, only faster. These are people reading books aloud, so they say little about developer words or your own microphone.

## Install and update

```powershell
powershell -ExecutionPolicy Bypass -File setup.ps1          # 2 GB, or 0.7 GB with -NoGpu. Needs Rust
```

## Use it in an app

The library is only the connection: a few hundred lines on `serde_json` and `windows-sys`, without the engine.

```toml
speech = { git = "https://github.com/jx3yang/speech", rev = "..." }   # pin it, and move every app together
```

```rust
let home = speech::home();
if !speech::installed(&home) { /* say so, and point to setup */ }
let mut client = speech::Client::new(home);      // keep it while the app runs: the engine leaves 30 s after the last one
client.ask(&json!({"op": "load"}), &[])?;        // when the talk key goes down. Returns once it can listen
let a = client.ask(&json!({"op": "hear", "hints": ["silver-lantern"]}), &wav)?;
// {"ok": true, "text": "...", "ms": 60}, or {"ok": false, "error": "written for the user"}
```

- **Call it from a worker thread.** `ask` waits for the answer, and the first one starts the engine.
- **Sound** is a WAV file in memory: 16 kHz, mono, 16-bit, at most two minutes. Resample with a proper low-pass filter.
- **Hints** are up to 30 names, such as projects, folders and sessions. "silver lantern" then comes back as `silver-lantern`.
- **Live words**: send the recording so far again and again while it grows, at most every 150 ms, and rest at least as long as each answer took.
  Past 15 s, settle what came before the quietest moment and send only the rest. This is only for show: send the whole recording once at the end and use that.
- **Talk key**: ignore presses under 0.25 s, keep recording 0.14 s after release for the last syllable, and wait up to 0.4 s for a headset that starts
  silent. Drop any answer that arrives after the user cancelled or spoke again.
- **Empty text** means nobody spoke. That is not an error.
- **Protocol**: at the top of `src/lib.rs`. Only add to it. An engine that does not know a request says so.

## Develop

```powershell
tools\cargo.cmd test --release --features engine     # needs an installed engine and model for the engine tests, takes 80 s
```
