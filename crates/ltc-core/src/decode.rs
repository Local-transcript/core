//! Any recording or audio file → mono 16-bit PCM at a chosen rate.
//!
//! - Ogg Opus (the native recorder): libopus via `recorder::decode`.
//! - WebM/Matroska and MP4 with Opus (the webview recorder's
//!   `audio/webm;codecs=opus`, `audio/mp4;codecs=opus`): symphonia demuxes,
//!   libopus decodes straight to the target rate.
//! - Anything else symphonia decodes (AAC, MP3, WAV, FLAC, Vorbis): decoded,
//!   downmixed, low-passed and resampled here.
use std::io::Cursor;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

pub const RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

pub fn decode_to_mono(data: &[u8], rate: u32) -> Result<Vec<i16>, String> {
    if !RATES.contains(&rate) {
        return Err(format!("Unsupported sample rate: {rate}"));
    }
    if data.starts_with(b"OggS") && is_ogg_opus(data) {
        return crate::recorder::decode(data, rate);
    }
    decode_container(data, rate)
}

fn is_ogg_opus(data: &[u8]) -> bool {
    data.windows(8).take(200).any(|w| w == b"OpusHead")
}

const EBML_ID: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

/// WebKitGTK's GStreamer muxer writes the EBML header twice; demuxers expect
/// the Segment right after the first. Skip leading duplicates.
fn skip_duplicate_ebml_headers(mut data: &[u8]) -> &[u8] {
    while data.starts_with(&EBML_ID) {
        let Some(&first) = data.get(4) else { break };
        let len = first.leading_zeros() as usize + 1;
        if len > 8 || data.len() < 4 + len {
            break;
        }
        let mut size = (first as u64) & (0xffu64 >> len);
        for &b in &data[5..4 + len] {
            size = (size << 8) | b as u64;
        }
        let end = 4 + len + size as usize;
        if end >= data.len() || !data[end..].starts_with(&EBML_ID) {
            break;
        }
        data = &data[end..];
    }
    data
}

fn decode_container(data: &[u8], rate: u32) -> Result<Vec<i16>, String> {
    let data = skip_duplicate_ebml_headers(data);
    let mss = MediaSourceStream::new(Box::new(Cursor::new(data.to_vec())), Default::default());
    let probed = symphonia::default::get_probe()
        .format(&Hint::new(), mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .map_err(|e| format!("Unrecognised audio format: {e}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("The file has no audio track.")?
        .clone();
    let params = &track.codec_params;

    if params.codec == CODEC_TYPE_OPUS {
        // OpusHead: channel count at 9, pre-skip (48 kHz samples) at 10..12.
        let head = params.extra_data.as_deref().unwrap_or(&[]);
        let channels = head.get(9).copied().unwrap_or(params.channels.map(|c| c.count() as u8).unwrap_or(1)).clamp(1, 2);
        // A real OpusHead (Ogg, WebM) is version 1, little-endian; the one
        // symphonia builds from MP4's `dOps` box keeps dOps' version 0 and
        // big-endian fields.
        let pre_skip = match (head.get(8), head.get(10..12)) {
            (Some(0), Some(b)) => u16::from_be_bytes([b[0], b[1]]) as usize,
            (Some(_), Some(b)) => u16::from_le_bytes([b[0], b[1]]) as usize,
            _ => 0,
        };
        let ch = if channels == 2 { opus::Channels::Stereo } else { opus::Channels::Mono };
        let mut decoder = opus::Decoder::new(rate, ch).map_err(|e| format!("Opus decoder: {e}"))?;
        let mut buf = vec![0i16; rate as usize / 10 * channels as usize * 2]; // 120 ms
        let mut out: Vec<i16> = Vec::new();
        loop {
            let packet = match format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(SymError::ResetRequired) => break,
                // A recording cut by a crash ends mid-cluster: keep what decoded.
                Err(_) => break,
            };
            if packet.track_id() != track.id {
                continue;
            }
            let n = match decoder.decode(&packet.data, &mut buf, false) {
                Ok(n) => n,
                Err(_) => continue,
            };
            if channels == 2 {
                out.extend(buf[..n * 2].chunks(2).map(|c| ((c[0] as i32 + c[1] as i32) / 2) as i16));
            } else {
                out.extend_from_slice(&buf[..n]);
            }
        }
        let skip = (pre_skip * rate as usize / 48_000).min(out.len());
        out.drain(..skip);
        return Ok(out);
    }

    let mut decoder = symphonia::default::get_codecs()
        .make(params, &DecoderOptions::default())
        .map_err(|e| format!("Unsupported audio codec: {e}"))?;
    let mut mono: Vec<f32> = Vec::new();
    let mut source_rate = params.sample_rate.unwrap_or(48_000);
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(_) => break,
        };
        if packet.track_id() != track.id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        source_rate = spec.rate;
        let channels = spec.channels.count().max(1);
        let sb = sample_buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if sb.capacity() < decoded.capacity() * channels {
            *sb = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        sb.copy_interleaved_ref(decoded);
        mono.extend(sb.samples().chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32));
    }
    if mono.is_empty() {
        return Err("No audio could be decoded.".into());
    }
    let resampled = resample(&mono, source_rate, rate);
    Ok(resampled.iter().map(|&v| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16).collect())
}

/// Windowed-sinc low-pass (below the target Nyquist) then linear
/// interpolation: no audible aliasing when going 44.1/48 kHz → 16 kHz.
fn resample(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || x.is_empty() {
        return x.to_vec();
    }
    let filtered: Vec<f32> = if to < from {
        let cutoff = 0.45 * to as f64 / from as f64; // cycles per input sample
        let half = 32i64;
        let taps: Vec<f64> = (-half..=half)
            .map(|n| {
                let n = n as f64;
                let sinc = if n == 0.0 { 2.0 * cutoff } else { (2.0 * std::f64::consts::PI * cutoff * n).sin() / (std::f64::consts::PI * n) };
                let w = 0.42 + 0.5 * (std::f64::consts::PI * n / half as f64).cos() + 0.08 * (2.0 * std::f64::consts::PI * n / half as f64).cos();
                sinc * w
            })
            .collect();
        let sum: f64 = taps.iter().sum();
        (0..x.len() as i64)
            .map(|i| {
                let mut acc = 0f64;
                for (k, t) in taps.iter().enumerate() {
                    let j = i + k as i64 - half;
                    if j >= 0 && (j as usize) < x.len() {
                        acc += t * x[j as usize] as f64;
                    }
                }
                (acc / sum) as f32
            })
            .collect()
    } else {
        x.to_vec()
    };
    let ratio = from as f64 / to as f64;
    let n = ((x.len() as f64) / ratio).floor() as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * ratio;
            let j = pos.floor() as usize;
            let frac = (pos - j as f64) as f32;
            let a = filtered[j];
            let b = filtered.get(j + 1).copied().unwrap_or(a);
            a + (b - a) * frac
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_doubled_ebml_header_is_skipped() {
        let header = [0x1a, 0x45, 0xdf, 0xa3, 0x84, 1, 2, 3, 4];
        let mut doubled = header.to_vec();
        doubled.extend_from_slice(&header);
        doubled.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        assert_eq!(skip_duplicate_ebml_headers(&doubled), &doubled[9..]);
        assert_eq!(skip_duplicate_ebml_headers(&doubled[9..]), &doubled[9..], "a single header stays");
    }

    #[test]
    fn resampling_keeps_duration_and_a_speech_band_tone() {
        let tone: Vec<f32> = (0..48_000).map(|i| 0.5 * (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin()).collect();
        let out = resample(&tone, 48_000, 16_000);
        assert_eq!(out.len(), 16_000);
        let rms = (out[2000..14000].iter().map(|v| v * v).sum::<f32>() / 12000.0).sqrt();
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.02, "{rms}");
        // A tone above the new Nyquist is filtered out, not folded down.
        let high: Vec<f32> = (0..48_000).map(|i| 0.5 * (i as f32 * 12_000.0 * std::f32::consts::TAU / 48_000.0).sin()).collect();
        let out = resample(&high, 48_000, 16_000);
        let rms = (out[2000..14000].iter().map(|v| v * v).sum::<f32>() / 12000.0).sqrt();
        assert!(rms < 0.01, "{rms}");
    }

    #[test]
    fn native_recordings_decode_through_libopus() {
        let dir = tempfile::tempdir().unwrap();
        let pcm: Vec<f32> = (0..48_000 * 2).map(|i| 0.3 * (i as f32 * 300.0 * std::f32::consts::TAU / 48_000.0).sin()).collect();
        crate::recorder::write_chunks(dir.path(), &pcm).unwrap();
        let data = std::fs::read(dir.path().join("000000.ogg")).unwrap();
        let out = decode_to_mono(&data, 16_000).unwrap();
        assert!((out.len() as i64 - 32_000).abs() < 400, "{}", out.len());
        assert!(decode_to_mono(b"not audio at all", 16_000).is_err());
        assert!(decode_to_mono(&data, 44_100).is_err());
    }

    /// Files made by ffmpeg (`LT_DECODE_SAMPLES` = a folder of .webm/.mp4/.m4a/.mp3),
    /// checked for a plausible duration: `cargo test -p ltc-core -- --ignored decodes_sample_files`.
    #[test]
    #[ignore]
    fn decodes_sample_files() {
        let dir = std::env::var("LT_DECODE_SAMPLES").unwrap();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let data = std::fs::read(e.path()).unwrap();
            let out = decode_to_mono(&data, 16_000);
            eprintln!("{}: {:?}", e.path().display(), out.as_ref().map(|p| p.len() as f64 / 16_000.0));
            assert!(out.is_ok());
        }
    }
}
