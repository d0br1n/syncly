//! Opens cpal streams as `f32`, whatever format the device prefers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{BufferSize, Device, ErrorKind, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig, SupportedStreamConfig};

use crate::clock::now;

const OPEN_TIMEOUT: Option<Duration> = Some(Duration::from_secs(10));

pub fn input_config(device: &Device) -> Result<SupportedStreamConfig> {
    device.default_input_config().context("The microphone's format could not be read")
}

/// The device's own rate and channel count, so nothing between here and the speaker converts it.
fn stream_config(supported: &SupportedStreamConfig) -> StreamConfig {
    let mut config = supported.config();
    if cfg!(target_os = "linux") {
        // The sound server's default buffer is about two seconds.
        config.buffer_size = BufferSize::Fixed(supported.sample_rate() / 50);
    }
    config
}

/// Sets `failed` when the stream is dead. Glitches and similar news only go to the log.
fn on_error(what: &'static str, failed: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |error| match error.kind() {
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => log::debug!("{what}: {error}"),
        _ => {
            log::warn!("{what} stopped: {error}");
            failed.store(true, Ordering::Relaxed);
        }
    }
}

macro_rules! with_format {
    ($format:expr, $open:ident($($arg:expr),*)) => {
        match $format {
            SampleFormat::F32 => $open::<f32>($($arg),*),
            SampleFormat::I16 => $open::<i16>($($arg),*),
            SampleFormat::I24 => $open::<cpal::I24>($($arg),*),
            SampleFormat::I32 => $open::<i32>($($arg),*),
            SampleFormat::U8 => $open::<u8>($($arg),*),
            other => bail!("The audio format {other} is not supported"),
        }
    };
}

/// `f` gets each block and its channel count.
pub fn open_input(
    device: &Device,
    f: impl FnMut(&[f32], usize) + Send + 'static,
    failed: Arc<AtomicBool>,
) -> Result<Stream> {
    fn open<T: SizedSample>(
        device: &Device,
        config: StreamConfig,
        mut f: impl FnMut(&[f32], usize) + Send + 'static,
        failed: Arc<AtomicBool>,
    ) -> Result<Stream>
    where
        f32: FromSample<T>,
    {
        let channels = config.channels as usize;
        let mut block = Vec::new();
        let on_data = move |data: &[T], _: &cpal::InputCallbackInfo| {
            block.clear();
            block.extend(data.iter().map(|s| f32::from_sample(*s)));
            f(&block, channels);
        };
        let stream = device.build_input_stream(config, on_data, on_error("recording", failed), OPEN_TIMEOUT)?;
        stream.play()?;
        Ok(stream)
    }
    let supported = input_config(device)?;
    with_format!(supported.sample_format(), open(device, stream_config(&supported), f, failed))
}

pub struct Output {
    pub config: SupportedStreamConfig,
}

impl Output {
    pub fn of(device: &Device) -> Result<Self> {
        let config = device.default_output_config().context("The speaker's format could not be read")?;
        Ok(Self { config })
    }

    pub fn rate(&self) -> f64 {
        self.config.sample_rate() as f64
    }

    pub fn channels(&self) -> usize {
        self.config.channels() as usize
    }

    /// `render` fills a block, given when its first frame leaves the device.
    pub fn open(
        &self,
        device: &Device,
        render: impl FnMut(&mut [f32], f64) + Send + 'static,
        failed: Arc<AtomicBool>,
    ) -> Result<Stream> {
        fn open<T: SizedSample + FromSample<f32>>(
            device: &Device,
            config: StreamConfig,
            mut render: impl FnMut(&mut [f32], f64) + Send + 'static,
            failed: Arc<AtomicBool>,
        ) -> Result<Stream> {
            let mut block = Vec::new();
            let on_data = move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let time = info.timestamp();
                let latency = time.playback.saturating_duration_since(time.callback).as_secs_f64();
                block.clear();
                block.resize(data.len(), 0.0f32);
                render(&mut block, now() + latency);
                for (out, sample) in data.iter_mut().zip(&block) {
                    *out = T::from_sample(*sample);
                }
            };
            let stream = device.build_output_stream(config, on_data, on_error("speaker", failed), OPEN_TIMEOUT)?;
            stream.play()?;
            Ok(stream)
        }
        with_format!(self.config.sample_format(), open(device, stream_config(&self.config), render, failed))
    }
}
