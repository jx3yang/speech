//! NVIDIA Parakeet TDT on ONNX Runtime: sound -> features -> encoder (the heavy part, on the graphics card when there
//! is one) -> words, one small step at a time on the processor.
use crate::sound::RATE;
use ort::{
    environment::Environment,
    ep::{self, ArbitrarilyConfigurableExecutionProvider as _},
    inputs,
    session::{Session, builder::GraphOptimizationLevel},
    value::TensorRef,
};
use std::{
    fs,
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};

pub type Done<T> = Result<T, Box<dyn std::error::Error>>;
const WIDTH: usize = 1024; // numbers per moment of speech out of the encoder
const STATE: [usize; 3] = [2, 1, 640];
const MOST: usize = 10; // words parts in one moment; more means it is stuck

static RUNTIME: OnceLock<Environment> = OnceLock::new();

pub struct Model {
    features: Session,
    encoder: Session,
    decoder: Session,
    vocab: Vec<String>,
    pub device: &'static str,
}

/// Loads the runtime for every model after it. Microsoft's builds report usage unless told not to.
pub fn runtime(dir: &Path) -> Done<()> {
    let made = ort::init_from(dir.join("onnxruntime.dll"))?.with_telemetry(false).build()?;
    let _ = RUNTIME.set(made);
    Ok(())
}

fn session(path: &Path, threads: usize) -> Done<ort::session::builder::SessionBuilder> {
    if !path.is_file() {
        return Err(format!("{} is missing", path.display()).into());
    }
    Ok(Session::builder(RUNTIME.get().ok_or("the runtime is not loaded")?)?
        .with_optimization_level(GraphOptimizationLevel::All)?
        .with_intra_threads(threads)?
        .with_intra_op_spinning(false)?) // waiting threads must not burn the processor
}

impl Model {
    /// The graphics card reads the half-precision encoder, the processor the 8-bit one.
    pub fn load(model: &Path, gpu: bool) -> Done<Self> {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        let encoder = if gpu {
            let builder = session(&model.join("encoder-model.fp16.onnx"), 2)?;
            // WebGPU runs on any maker's card, and nearly as fast as CUDA with 1.4 GB less to install.
            let card = ep::WebGPU::default().with_arbitrary_config("powerPreference", "high-performance").build();
            builder.with_execution_providers([card.error_on_failure()])?.commit_from_file(model.join("encoder-model.fp16.onnx"))?
        } else {
            let path = model.join("encoder-model.int8.onnx");
            session(&path, (cores / 2).clamp(2, 6))?.commit_from_file(path)?
        };
        let small = |name: &str| -> Done<Session> { Ok(session(&model.join(name), 2)?.commit_from_file(model.join(name))?) };
        let vocab: Vec<String> =
            fs::read_to_string(model.join("vocab.txt"))?.lines().filter_map(|l| l.rsplit_once(' ')).map(|(word, _)| word.replace('\u{2581}', " ")).collect();
        if vocab.last().is_none_or(|w| w != "<blk>") {
            return Err("vocab.txt does not fit the model".into());
        }
        let mut model =
            Self { features: small("nemo128.onnx")?, encoder, decoder: small("decoder_joint-model.int8.onnx")?, vocab, device: if gpu { "gpu" } else { "cpu" } };
        // The first reading is slow. Have it now, and find out whether this card is of any use.
        model.read(&vec![0.0; 5 * RATE])?;
        let began = Instant::now();
        model.read(&vec![0.0; 5 * RATE])?;
        if gpu && began.elapsed() > Duration::from_millis(1500) {
            return Err("the graphics card is slower than the processor".into());
        }
        Ok(model)
    }

    pub fn read(&mut self, samples: &[f32]) -> Done<String> {
        let made = self.features.run(inputs![
            "waveforms" => TensorRef::from_array_view(([1, samples.len()], samples))?,
            "waveforms_lens" => TensorRef::from_array_view(([1usize], &[samples.len() as i64][..]))?,
        ])?;
        let heard = self.encoder.run(inputs!["audio_signal" => made["features"].view(), "length" => made["features_lens"].view()])?;
        let (shape, moments) = heard["outputs"].try_extract_tensor::<f32>()?;
        let steps = shape[2] as usize;
        let length = (heard["encoded_lengths"].try_extract_tensor::<i64>()?.1[0].max(0) as usize).min(steps);
        if shape[1] as usize != WIDTH {
            return Err("unexpected encoder".into());
        }

        let blank = self.vocab.len() - 1;
        let (mut h, mut c) = (vec![0f32; STATE.iter().product()], vec![0f32; STATE.iter().product()]);
        let (mut text, mut last, mut at, mut here) = (String::new(), blank, 0, 0);
        let mut moment = vec![0f32; WIDTH];
        while at < length {
            for (i, v) in moment.iter_mut().enumerate() {
                *v = moments[i * steps + at];
            }
            let out = self.decoder.run(inputs![
                "encoder_outputs" => TensorRef::from_array_view(([1, WIDTH, 1], &moment[..]))?,
                "targets" => TensorRef::from_array_view(([1usize, 1], &[last as i32][..]))?,
                "target_length" => TensorRef::from_array_view(([1usize], &[1i32][..]))?,
                "input_states_1" => TensorRef::from_array_view((STATE, &h[..]))?,
                "input_states_2" => TensorRef::from_array_view((STATE, &c[..]))?,
            ])?;
            let scores = out["outputs"].try_extract_tensor::<f32>()?.1;
            let best = |s: &[f32]| s.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map_or(0, |(i, _)| i);
            if scores.len() <= self.vocab.len() {
                return Err("unexpected decoder".into());
            }
            let (word, skip) = (best(&scores[..self.vocab.len()]), best(&scores[self.vocab.len()..]));
            if word != blank {
                h.copy_from_slice(out["output_states_1"].try_extract_tensor::<f32>()?.1);
                c.copy_from_slice(out["output_states_2"].try_extract_tensor::<f32>()?.1);
                if !self.vocab[word].starts_with("<|") {
                    text += &self.vocab[word];
                }
                (last, here) = (word, here + 1);
            }
            if skip > 0 || word == blank || here == MOST {
                at += skip.max(1);
                here = 0;
            }
        }
        Ok(text.trim().to_owned())
    }
}
