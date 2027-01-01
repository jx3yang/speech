//! A shared WASAPI input stream. All COM objects stay on the capture thread.
//! The device's mix format is used unchanged until the packet is downmixed.

use super::{Input, MicResult};
use std::{mem::size_of, ptr::null_mut, slice};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, ERROR_NOT_FOUND},
        Media::{
            Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDIO_EFFECT_STATE_OFF,
                AUDIO_EFFECT_STATE_ON, AudioCategory_Communications, AudioClientProperties, IAudioCaptureClient, IAudioClient2, IAudioEffectsManager, IMMDevice,
                IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eCommunications,
            },
            KernelStreaming::{
                AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION, AUDIO_EFFECT_TYPE_AUTOMATIC_GAIN_CONTROL, AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION, KSDATAFORMAT_SUBTYPE_PCM,
                WAVE_FORMAT_EXTENSIBLE,
            },
            Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT},
        },
        System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    },
    core::{Error, HRESULT},
};

const BUSY: &str = "Windows could not open the microphone. Another app may be using it.";
const MISSING: &str = "No microphone found. Plug one in and try again.";
const DENIED: &str = "Microphone access is blocked. Allow microphone access for desktop apps in Windows Settings.";
const UNPLUGGED: &str = "The microphone was unplugged. Check your input device and try again.";
const UNSUPPORTED: &str = "This microphone's audio format is not supported.";

fn explain(err: Error) -> &'static str {
    match err.code() {
        E_ACCESSDENIED => DENIED,
        AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_RESOURCES_INVALIDATED => UNPLUGGED,
        code if code == HRESULT::from_win32(ERROR_NOT_FOUND.0) => MISSING,
        _ => BUSY,
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // Created only after successful initialization, on this thread.
        unsafe { CoUninitialize() }
    }
}

struct TaskMemory<T>(*mut T);
impl<T> Drop for TaskMemory<T> {
    fn drop(&mut self) {
        // GetId, GetMixFormat and GetAudioEffects return COM-allocated memory.
        unsafe { CoTaskMemFree(Some(self.0.cast())) }
    }
}

struct Format {
    rate: usize,
    channels: usize,
    bytes: usize,
    float: bool,
}

impl Format {
    /// The pointer must be the complete format returned by GetMixFormat.
    unsafe fn parse(ptr: *const WAVEFORMATEX) -> MicResult<Self> {
        let f = unsafe { *ptr };
        let tag = f.wFormatTag as u32;
        let float = match tag {
            WAVE_FORMAT_PCM => false,
            WAVE_FORMAT_IEEE_FLOAT => true,
            WAVE_FORMAT_EXTENSIBLE if f.cbSize as usize >= size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>() => {
                let kind = unsafe { (*ptr.cast::<WAVEFORMATEXTENSIBLE>()).SubFormat };
                if kind == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                    true
                } else if kind == KSDATAFORMAT_SUBTYPE_PCM {
                    false
                } else {
                    return Err(UNSUPPORTED);
                }
            }
            _ => return Err(UNSUPPORTED),
        };
        let (rate, channels, bytes) = (f.nSamplesPerSec as usize, f.nChannels as usize, f.wBitsPerSample as usize / 8);
        if !(8_000..=192_000).contains(&rate)
            || !(1..=32).contains(&channels)
            || channels * bytes != f.nBlockAlign as usize
            || !matches!(f.wBitsPerSample, 16 | 24 | 32)
            || float && bytes != 4
        {
            return Err(UNSUPPORTED);
        }
        Ok(Self { rate, channels, bytes, float })
    }

    fn downmix(&self, packet: &[u8], mono: &mut Vec<f32>) {
        for frame in packet.chunks_exact(self.channels * self.bytes) {
            let mut total = 0.0f64;
            for channel in frame.chunks_exact(self.bytes) {
                // Read little-endian bytes rather than assuming the packet is aligned.
                total += match *channel {
                    [a, b] => i16::from_le_bytes([a, b]) as f64 / 32768.0,
                    [a, b, c] => i32::from_le_bytes([0, a, b, c]) as f64 / 2147483648.0,
                    [a, b, c, d] if self.float => f32::from_le_bytes([a, b, c, d]) as f64,
                    [a, b, c, d] => i32::from_le_bytes([a, b, c, d]) as f64 / 2147483648.0,
                    _ => unreachable!(),
                };
            }
            mono.push(if total.is_finite() { (total / self.channels as f64) as f32 } else { 0.0 });
        }
    }
}

pub(super) struct Device {
    capture: IAudioCaptureClient,
    client: IAudioClient2,
    enumerator: IMMDeviceEnumerator,
    endpoint: Vec<u16>,
    fixed: Option<IMMDevice>,
    format: Format,
    mono: Vec<f32>,
    // Last field so all COM interfaces are released before uninitializing.
    _apartment: Apartment,
}

/// Active capture endpoints as (persistent ID, display name). Run on a background thread.
pub fn inputs() -> Result<Vec<(String, String)>, &'static str> {
    use windows::Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::Audio::DEVICE_STATE_ACTIVE,
        System::Com::{
            STGM_READ,
            StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
        },
    };
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(explain)?;
        let _apartment = Apartment;
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(explain)?;
        let devices = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).map_err(explain)?;
        let mut result = Vec::new();
        for i in 0..devices.GetCount().map_err(explain)? {
            let Ok(device) = devices.Item(i) else { continue };
            let Ok(id) = device.GetId() else { continue };
            let _id = TaskMemory(id.0);
            let Ok(store) = device.OpenPropertyStore(STGM_READ) else { continue };
            let Ok(mut name) = store.GetValue(&PKEY_Device_FriendlyName) else { continue };
            let text = PropVariantToStringAlloc(&name);
            let _ = PropVariantClear(&mut name);
            if let Ok(text) = text {
                let _text = TaskMemory(text.0);
                if let (Ok(id), Ok(label)) = (id.to_string(), text.to_string()) {
                    result.push((id, label));
                }
            }
        }
        Ok(result)
    }
}

fn default_device(enumerator: &IMMDeviceEnumerator) -> MicResult<(IMMDevice, Vec<u16>)> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications).map_err(explain)?;
        let id = device.GetId().map_err(explain)?;
        let _memory = TaskMemory(id.0);
        Ok((device, id.as_wide().to_vec()))
    }
}

// This manager is optional. Request only effects offered for this particular stream.
fn configure_effects(client: &IAudioClient2) {
    unsafe {
        let Ok(manager) = client.GetService::<IAudioEffectsManager>() else { return };
        let (mut ptr, mut count) = (null_mut(), 0);
        if manager.GetAudioEffects(&mut ptr, &mut count).is_err() || ptr.is_null() {
            return;
        }
        let effects = TaskMemory(ptr);
        let wanted = [AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION, AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION, AUDIO_EFFECT_TYPE_AUTOMATIC_GAIN_CONTROL];
        for effect in slice::from_raw_parts(effects.0, count as usize) {
            if effect.canSetState.as_bool() && effect.state == AUDIO_EFFECT_STATE_OFF && wanted.contains(&effect.id) {
                let _ = manager.SetAudioEffectState(effect.id, AUDIO_EFFECT_STATE_ON);
            }
        }
    }
}

impl Device {
    fn drain(&mut self) -> MicResult<()> {
        self.mono.clear();
        unsafe {
            while self.capture.GetNextPacketSize().map_err(explain)? != 0 {
                let (mut data, mut frames, mut flags) = (null_mut(), 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).map_err(explain)?;
                if frames == 0 {
                    break;
                }
                // The packet is valid only until ReleaseBuffer. A silent packet may have no data.
                let n = frames as usize;
                let invalid = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    self.mono.resize(self.mono.len() + n, 0.0);
                    false
                } else if data.is_null() {
                    true
                } else {
                    let len = n * self.format.channels * self.format.bytes;
                    self.format.downmix(slice::from_raw_parts(data, len), &mut self.mono);
                    false
                };
                self.capture.ReleaseBuffer(frames).map_err(explain)?;
                if invalid {
                    return Err(UNPLUGGED);
                }
            }
        }
        Ok(())
    }
}

impl Input for Device {
    fn open(selected: Option<&str>) -> MicResult<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(explain)?;
            let apartment = Apartment;
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(explain)?;
            let (device, endpoint) = match selected {
                Some(id) => (enumerator.GetDevice(&windows::core::HSTRING::from(id)).map_err(|_| UNPLUGGED)?, Vec::new()),
                None => default_device(&enumerator)?,
            };
            let fixed = selected.map(|_| device.clone());
            let client: IAudioClient2 = device.Activate(CLSCTX_ALL, None).map_err(explain)?;
            let props = AudioClientProperties { cbSize: size_of::<AudioClientProperties>() as u32, eCategory: AudioCategory_Communications, ..Default::default() };
            client.SetClientProperties(&props).map_err(explain)?;
            let mix = TaskMemory(client.GetMixFormat().map_err(explain)?);
            let format = Format::parse(mix.0)?;
            // 100 ms of endpoint headroom. Poll at a fraction of a packet interval.
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix.0, None).map_err(explain)?;
            configure_effects(&client);
            let capture = client.GetService().map_err(explain)?;
            let mono = Vec::with_capacity(client.GetBufferSize().map_err(explain)? as usize);
            Ok(Self { capture, client, enumerator, endpoint, fixed, format, mono, _apartment: apartment })
        }
    }

    fn rate(&self) -> usize {
        self.format.rate
    }

    fn is_current(&self) -> bool {
        if let Some(device) = &self.fixed {
            return unsafe { device.GetState() }.is_ok_and(|state| state == windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE);
        }
        default_device(&self.enumerator).is_ok_and(|(_, id)| id == self.endpoint)
    }

    fn start(&mut self) -> MicResult<()> {
        unsafe { self.client.Start().map_err(explain) }
    }

    fn read(&mut self) -> MicResult<&[f32]> {
        self.drain()?;
        Ok(&self.mono)
    }

    fn finish(&mut self) -> MicResult<&[f32]> {
        unsafe { self.client.Stop().map_err(explain)? };
        self.drain()?;
        unsafe { self.client.Reset().map_err(explain)? };
        Ok(&self.mono)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Includes early exits such as unplugging, cancellation or loss of permission.
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_to_mono_at_native_precision() {
        let mut format =
            WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 2, nSamplesPerSec: 44100, nBlockAlign: 4, wBitsPerSample: 16, ..Default::default() };
        let mut mono = Vec::new();
        let pcm = unsafe { Format::parse(&format) }.unwrap();
        assert_eq!(pcm.rate, 44100);
        pcm.downmix(&[0, 128, 0, 64, 0, 32, 0, 32], &mut mono);
        assert_eq!(mono, [-0.25, 0.25]);
        format.wBitsPerSample = 24;
        format.nBlockAlign = 6;
        unsafe { Format::parse(&format) }.unwrap().downmix(&[0, 0, 128, 0, 0, 64], &mut mono);
        assert_eq!(mono.last(), Some(&-0.25));
        format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
        format.cbSize = (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16;
        format.wBitsPerSample = 32;
        format.nBlockAlign = 8;
        let mix = WAVEFORMATEXTENSIBLE { Format: format, SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, ..Default::default() };
        let floats = unsafe { Format::parse(&mix.Format) }.unwrap();
        floats.downmix(&[1.0f32, -0.5, f32::NAN, 0.0].into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>(), &mut mono);
        assert_eq!(mono, [-0.25, 0.25, -0.25, 0.25, 0.0]);
    }

    #[test]
    fn malformed_or_unsupported_formats_are_rejected() {
        let mut format =
            WAVEFORMATEX { wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16, nChannels: 2, nSamplesPerSec: 48000, nBlockAlign: 4, wBitsPerSample: 16, ..Default::default() };
        assert!(unsafe { Format::parse(&format) }.is_err());
        format.wFormatTag = WAVE_FORMAT_IEEE_FLOAT as u16;
        assert!(unsafe { Format::parse(&format) }.is_err());
        format.wFormatTag = WAVE_FORMAT_PCM as u16;
        format.nBlockAlign = 2;
        assert!(unsafe { Format::parse(&format) }.is_err());
    }

    #[test]
    fn device_errors_are_distinct() {
        for (code, message) in [
            (E_ACCESSDENIED, DENIED),
            (HRESULT::from_win32(ERROR_NOT_FOUND.0), MISSING),
            (AUDCLNT_E_DEVICE_INVALIDATED, UNPLUGGED),
            (windows::Win32::Media::Audio::AUDCLNT_E_DEVICE_IN_USE, BUSY),
        ] {
            assert_eq!(explain(Error::from_hresult(code)), message);
        }
    }
}
