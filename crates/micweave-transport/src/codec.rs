//! Opus 20 ms frame codec wrapper (voip mode, in-band FEC and PLC support).

use audiopus::coder::{Decoder, Encoder};
use audiopus::{Application, Bitrate, Channels, SampleRate};
use micweave_core::{AudioFormat, Error, Result};

fn channels_enum(channels: u16) -> Result<Channels> {
    match channels {
        1 => Ok(Channels::Mono),
        2 => Ok(Channels::Stereo),
        other => Err(Error::Codec(format!(
            "unsupported opus channel count {other}"
        ))),
    }
}

fn sample_rate_enum(rate: u32) -> Result<SampleRate> {
    match rate {
        8_000 => Ok(SampleRate::Hz8000),
        12_000 => Ok(SampleRate::Hz12000),
        16_000 => Ok(SampleRate::Hz16000),
        24_000 => Ok(SampleRate::Hz24000),
        48_000 => Ok(SampleRate::Hz48000),
        other => Err(Error::Codec(format!(
            "unsupported opus sample rate {other}"
        ))),
    }
}

fn map_err(e: audiopus::Error) -> Error {
    Error::Codec(e.to_string())
}

fn f32_to_i16(input: &[f32], out: &mut [i16]) -> usize {
    let n = input.len().min(out.len());
    for i in 0..n {
        let s = input[i].clamp(-1.0, 1.0);
        out[i] = (s * 32767.0).round() as i16;
    }
    n
}

fn i16_to_f32(input: &[i16], out: &mut [f32]) -> usize {
    let n = input.len().min(out.len());
    for i in 0..n {
        out[i] = input[i] as f32 / 32768.0;
    }
    n
}

pub struct OpusEncoder {
    inner: Encoder,
    format: AudioFormat,
    frame_ms: usize,
    scratch: Vec<i16>,
}

impl OpusEncoder {
    pub fn new(format: AudioFormat, frame_ms: usize, bitrate_bps: u32, fec: bool) -> Result<Self> {
        format.validate()?;
        let inner = Encoder::new(
            sample_rate_enum(format.sample_rate)?,
            channels_enum(format.channels)?,
            Application::Voip,
        )
        .map_err(map_err)?;
        let mut enc = Self {
            inner,
            format,
            frame_ms,
            scratch: vec![0i16; format.frame_samples()],
        };
        enc.set_bitrate(bitrate_bps)?;
        enc.set_fec(fec)?;
        Ok(enc)
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn frame_ms(&self) -> usize {
        self.frame_ms
    }

    pub fn frame_samples(&self) -> usize {
        self.format.frame_samples()
    }

    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        self.inner
            .set_bitrate(Bitrate::BitsPerSecond(bitrate_bps.max(6_000) as i32))
            .map_err(map_err)
    }

    pub fn set_fec(&mut self, enabled: bool) -> Result<()> {
        self.inner.set_inband_fec(enabled).map_err(map_err)
    }

    /// Hint the encoder about expected packet loss (0–100 %) so FEC can be tuned.
    pub fn set_packet_loss_percent(&mut self, percent: u8) -> Result<()> {
        self.inner
            .set_packet_loss_perc(percent.min(100))
            .map_err(map_err)
    }

    /// Encode one frame of interleaved f32 samples.
    /// Returns the number of bytes written to `out`. Input must contain exactly one frame.
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize> {
        let expected = self.format.frame_samples();
        if pcm.len() != expected {
            return Err(Error::Codec(format!(
                "encoder expects {expected} samples per frame, got {}",
                pcm.len()
            )));
        }
        if self.scratch.len() != expected {
            self.scratch.resize(expected, 0);
        }
        f32_to_i16(pcm, &mut self.scratch);
        let n = self.inner.encode(&self.scratch[..], out).map_err(map_err)?;
        Ok(n)
    }
}

pub struct OpusDecoder {
    inner: Decoder,
    format: AudioFormat,
    scratch: Vec<i16>,
}

impl OpusDecoder {
    pub fn new(format: AudioFormat) -> Result<Self> {
        format.validate()?;
        let inner = Decoder::new(
            sample_rate_enum(format.sample_rate)?,
            channels_enum(format.channels)?,
        )
        .map_err(map_err)?;
        Ok(Self {
            inner,
            format,
            // Opus allows up to 120 ms per packet.
            scratch: vec![
                0i16;
                format.sample_rate as usize * 120 / 1000 * format.channels as usize
            ],
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Decode a packet into `out` (interleaved f32). Returns samples written.
    /// With `fec = true` the packet is treated as the redundant copy of the *previous* frame
    /// (in-band FEC recovery).
    pub fn decode_into(&mut self, packet: &[u8], out: &mut [f32], fec: bool) -> Result<usize> {
        if self.scratch.is_empty() {
            return Err(Error::Codec("decoder scratch buffer empty".into()));
        }
        let n = self
            .inner
            .decode(Some(packet), &mut self.scratch, fec)
            .map_err(map_err)?;
        // libopus reports samples per channel; our scratch is interleaved.
        let total = (n * self.format.channels as usize).min(self.scratch.len());
        Ok(i16_to_f32(&self.scratch[..total], out))
    }

    /// Packet-loss concealment: synthesize a frame without input.
    pub fn decode_plc(&mut self, out: &mut [f32]) -> Result<usize> {
        let n = self
            .inner
            .decode(None::<&[u8]>, &mut self.scratch, false)
            .map_err(map_err)?;
        let total = (n * self.format.channels as usize).min(self.scratch.len());
        Ok(i16_to_f32(&self.scratch[..total], out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::signal::{power_db, sine_blocks};

    #[test]
    fn encode_decode_sine_roundtrip() {
        let format = AudioFormat::mono(48_000);
        let mut enc = OpusEncoder::new(format, 20, 48_000, true).unwrap();
        let mut dec = OpusDecoder::new(format).unwrap();
        let input = sine_blocks(440.0, 48_000, 0.2);
        let mut pcm_out = Vec::new();
        let mut packet = vec![0u8; 512];
        for frame in input.chunks_exact(960) {
            let n = enc.encode(frame, &mut packet).unwrap();
            assert!(n > 0 && n < 512);
            let mut decoded = [0.0f32; 960];
            let got = dec.decode_into(&packet[..n], &mut decoded, false).unwrap();
            assert_eq!(got, 960);
            pcm_out.extend_from_slice(&decoded);
        }
        // Skip codec warm-up. Opus has an algorithmic delay of ~6.5 ms at 48 kHz, so search a
        // small lag window for the best waveform alignment before correlating.
        let start = 960 * 3;
        let ref_slice = &input[start..];
        let mut best = 0.0f64;
        for lag in 0..600usize {
            let out_slice = &pcm_out[start + lag..];
            let n = ref_slice.len().min(out_slice.len());
            let a: f64 = ref_slice[..n]
                .iter()
                .zip(out_slice[..n].iter())
                .map(|(x, y)| *x as f64 * *y as f64)
                .sum();
            let ea: f64 = ref_slice[..n].iter().map(|x| (*x as f64).powi(2)).sum();
            let eb: f64 = out_slice[..n].iter().map(|y| (*y as f64).powi(2)).sum();
            let corr = a / (ea.sqrt() * eb.sqrt());
            if corr > best {
                best = corr;
            }
        }
        assert!(best > 0.95, "correlation {best}");
        assert!(
            power_db(&pcm_out[start..]) > -20.0,
            "{}",
            power_db(&pcm_out[start..])
        );
    }

    #[test]
    fn stereo_roundtrip() {
        let format = AudioFormat::new(48_000, 2);
        let mut enc = OpusEncoder::new(format, 20, 64_000, true).unwrap();
        let mut dec = OpusDecoder::new(format).unwrap();
        let mut frame = vec![0.0f32; 960 * 2];
        for i in 0..960 {
            frame[2 * i] = ((i as f32) * 0.05).sin() * 0.4;
            frame[2 * i + 1] = ((i as f32) * 0.05).cos() * 0.4;
        }
        let mut packet = vec![0u8; 1024];
        let n = enc.encode(&frame, &mut packet).unwrap();
        let mut out = vec![0.0f32; 960 * 2];
        let got = dec.decode_into(&packet[..n], &mut out, false).unwrap();
        assert_eq!(got, 1920);
    }

    #[test]
    fn plc_produces_full_frame() {
        let format = AudioFormat::mono(48_000);
        let mut enc = OpusEncoder::new(format, 20, 32_000, true).unwrap();
        let mut dec = OpusDecoder::new(format).unwrap();
        let frame = sine_blocks(300.0, 48_000, 0.02);
        let mut packet = vec![0u8; 512];
        let n = enc.encode(&frame[..960], &mut packet).unwrap();
        let mut out = [0.0f32; 960];
        dec.decode_into(&packet[..n], &mut out, false).unwrap();
        let got = dec.decode_plc(&mut out).unwrap();
        assert_eq!(got, 960);
        assert!(out.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn rejects_wrong_frame_size() {
        let format = AudioFormat::mono(48_000);
        let mut enc = OpusEncoder::new(format, 20, 32_000, true).unwrap();
        let mut packet = vec![0u8; 512];
        assert!(enc.encode(&[0.0; 480], &mut packet).is_err());
    }

    #[test]
    fn rejects_unsupported_rate() {
        let format = AudioFormat::mono(44_100);
        assert!(OpusEncoder::new(format, 20, 32_000, true).is_err());
        assert!(OpusDecoder::new(format).is_err());
    }
}
