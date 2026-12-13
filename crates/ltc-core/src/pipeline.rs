//! The transcription pipeline before the CLI: 80 Hz high-pass, preprocessing
//! (lift quiet microphones, damp hiss), energy VAD and chunk planning.
//!
//! Ported line for line from the desktop app (local-transcript@af59ac3:
//! src/audio/decode.ts `highpassInPlace`, src/asr/preprocess.ts, vad.ts,
//! chunking.ts, native-engine.ts `planWindows`), including its constants: the
//! 24 s chunk budget and the 10-minute windows were measured with
//! `npm run bench:native`. Arithmetic is f64 over f32 samples, like the JS
//! (numbers are doubles, buffers Float32Array), so plans come out identical.

pub const SAMPLE_RATE: u32 = 16_000;
/// whisper-cli gets the recording in 10-minute windows.
pub const WINDOW_SECONDS: usize = 600;
/// See `ChunkPlan::max_chunk_ms`; measured with `npm run bench:native`.
pub const DEFAULT_MAX_CHUNK_MS: f64 = 24_000.0;

/// Half-open sample range `[start, end)` on the recording's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

/// A chunk: the range its segment covers, and the speech parts sent (silence
/// between parts is shortened to a bridge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub start: usize,
    pub end: usize,
    pub parts: Vec<Span>,
}

/// JS `Math.round` (halves toward +∞).
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

// ---------------------------------------------------------------------------
// decode.ts
// ---------------------------------------------------------------------------

/// Second-order high-pass, in place: Web Audio's BiquadFilterNode 'highpass'
/// (Q in dB). Rumble, HVAC and DC carry no speech but drive hallucination.
pub fn highpass_in_place(x: &mut [f32], sample_rate: f64, frequency: f64, q_db: f64) {
    let w0 = 2.0 * std::f64::consts::PI * frequency / sample_rate;
    let cos = w0.cos();
    let alpha = w0.sin() / (2.0 * 10f64.powf(q_db / 20.0));
    let a0 = 1.0 + alpha;
    let b0 = (1.0 + cos) / 2.0 / a0;
    let b1 = -(1.0 + cos) / a0;
    let b2 = b0;
    let a1 = -2.0 * cos / a0;
    let a2 = (1.0 - alpha) / a0;
    let (mut z1, mut z2) = (0f64, 0f64);
    for v in x.iter_mut() {
        let input = *v as f64;
        let y = b0 * input + z1;
        z1 = b1 * input - a1 * y + z2;
        z2 = b2 * input - a2 * y;
        *v = y as f32;
    }
}

/// 16-bit PCM → floats with the 80 Hz high-pass, as `decodeToMono16k` does
/// for native recordings.
pub fn pcm_to_asr_input(pcm: &[i16]) -> Vec<f32> {
    let mut mono: Vec<f32> = pcm.iter().map(|&s| (s as f64 / 32768.0) as f32).collect();
    highpass_in_place(&mut mono, SAMPLE_RATE as f64, 80.0, 0.7);
    mono
}

// ---------------------------------------------------------------------------
// preprocess.ts
// ---------------------------------------------------------------------------

pub struct Preprocessed {
    pub audio: Vec<f32>,
    pub empty: bool,
    pub speech_ratio: f64,
}

pub fn preprocess(input: &[f32]) -> Preprocessed {
    let threshold = 0.01;
    if input.is_empty() {
        return Preprocessed { audio: Vec::new(), empty: true, speech_ratio: 0.0 };
    }
    let peak = input.iter().fold(0f64, |m, &v| m.max((v as f64).abs()));
    if peak < 1e-4 {
        return Preprocessed { audio: input.to_vec(), empty: true, speech_ratio: 0.0 };
    }
    // Lift quiet recordings toward full scale; leave loud ones untouched.
    let gain = if peak < 0.95 { 0.95 / peak } else { 1.0 };
    let mut out = vec![0f32; input.len()];
    let frame = 1600; // 100 ms
    let (mut speech_frames, mut total_frames) = (0usize, 0usize);
    let mut start = 0;
    while start < input.len() {
        let end = input.len().min(start + frame);
        let sum: f64 = input[start..end].iter().map(|&v| (v as f64) * (v as f64)).sum();
        let rms = (sum / (end - start) as f64).sqrt();
        total_frames += 1;
        let silent = rms * gain < threshold;
        if !silent {
            speech_frames += 1;
        }
        for i in start..end {
            let v = input[i] as f64;
            out[i] = (if silent { v * gain * 0.05 } else { v * gain }) as f32;
        }
        start += frame;
    }
    let speech_ratio = if total_frames > 0 { speech_frames as f64 / total_frames as f64 } else { 0.0 };
    Preprocessed { audio: out, empty: speech_ratio < 0.01, speech_ratio }
}

// ---------------------------------------------------------------------------
// vad.ts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Vad {
    pub frame_ms: f64,
    pub hop_ms: f64,
    pub min_speech_ms: f64,
    pub min_silence_ms: f64,
    pub pad_ms: f64,
    pub noise_multiplier: f64,
    pub absolute_threshold: f64,
}

impl Default for Vad {
    fn default() -> Self {
        Self { frame_ms: 20.0, hop_ms: 10.0, min_speech_ms: 200.0, min_silence_ms: 300.0, pad_ms: 120.0, noise_multiplier: 3.0, absolute_threshold: 0.005 }
    }
}

fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = ((p * (sorted.len() - 1) as f64).floor().max(0.0) as usize).min(sorted.len() - 1);
    sorted[idx]
}

/// Speech spans on the original timeline. Empty = no speech.
pub fn detect_speech_spans(input: &[f32], sample_rate: u32, opts: &Vad) -> Vec<Span> {
    if input.is_empty() {
        return Vec::new();
    }
    let sr = sample_rate as f64;
    let frame_len = (js_round(sr * opts.frame_ms / 1000.0) as usize).max(1);
    let hop = (js_round(sr * opts.hop_ms / 1000.0) as usize).max(1);
    let mut rms = Vec::with_capacity(input.len() / hop + 1);
    let mut start = 0;
    while start < input.len() {
        let end = input.len().min(start + frame_len);
        let sum: f64 = input[start..end].iter().map(|&v| (v as f64) * (v as f64)).sum();
        rms.push((sum / (end - start).max(1) as f64).sqrt());
        start += hop;
    }

    // Noise floor: the lower of two low percentiles, so scarce silence does not
    // lift it to speech level.
    let noise_floor = percentile(&rms, 0.1).min(percentile(&rms, 0.02));
    let threshold = (noise_floor * opts.noise_multiplier).max(opts.absolute_threshold);

    let mut raw: Vec<Span> = Vec::new();
    let mut current: Option<Span> = None;
    for (i, &r) in rms.iter().enumerate() {
        let start = i * hop;
        let end = input.len().min(start + frame_len);
        if r >= threshold {
            match current.as_mut() {
                Some(c) => c.end = end,
                None => current = Some(Span { start, end }),
            }
        } else if let Some(c) = current.take() {
            raw.push(c);
        }
    }
    if let Some(c) = current {
        raw.push(c);
    }

    // Bridge short gaps (breaths, pauses inside a sentence).
    let min_silence = sr * opts.min_silence_ms / 1000.0;
    let mut merged: Vec<Span> = Vec::new();
    for s in raw {
        match merged.last_mut() {
            Some(last) if ((s.start as f64) - (last.end as f64)) < min_silence => last.end = s.end,
            _ => merged.push(s),
        }
    }

    // Drop blips, then pad and coalesce overlaps.
    let min_speech = sr * opts.min_speech_ms / 1000.0;
    let pad = js_round(sr * opts.pad_ms / 1000.0) as usize;
    let mut out: Vec<Span> = Vec::new();
    for s in merged {
        if ((s.end - s.start) as f64) < min_speech {
            continue;
        }
        let start = s.start.saturating_sub(pad);
        let end = input.len().min(s.end + pad);
        match out.last_mut() {
            Some(last) if start <= last.end => last.end = last.end.max(end),
            _ => out.push(Span { start, end }),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// chunking.ts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct ChunkPlan {
    /// Max audio sent per chunk, bridges included. Kept under Whisper's 30 s
    /// window: audio up to its edge loses trailing words (28 s → +6.7 pp WER).
    pub max_chunk_ms: f64,
    /// Max wall-clock span of one chunk.
    pub max_span_ms: f64,
    /// Silence kept between joined parts.
    pub bridge_ms: f64,
    /// Top a chunk up with the next utterance's head when this much room is left.
    pub min_top_up_ms: f64,
    pub cut_search_fraction: f64,
    pub vad: Vad,
}

impl Default for ChunkPlan {
    fn default() -> Self {
        Self {
            max_chunk_ms: DEFAULT_MAX_CHUNK_MS,
            max_span_ms: 60_000.0,
            bridge_ms: 300.0,
            min_top_up_ms: 6_000.0,
            cut_search_fraction: 0.4,
            vad: Vad { min_silence_ms: 400.0, pad_ms: 200.0, ..Vad::default() },
        }
    }
}

/// Speech-aligned chunks on the original timeline. Empty when there is no speech.
pub fn plan_speech_chunks(audio: &[f32], sample_rate: u32, opts: &ChunkPlan) -> Vec<Chunk> {
    let sr = sample_rate as f64;
    let max_samples = js_round(opts.max_chunk_ms * sr / 1000.0) as usize;
    let max_span = js_round(opts.max_span_ms * sr / 1000.0) as usize;
    let bridge = js_round(opts.bridge_ms * sr / 1000.0) as usize;
    let search = opts.cut_search_fraction;
    let mut spans = detect_speech_spans(audio, sample_rate, &opts.vad);
    // Wall-to-wall speech can leave the relative VAD without spans: keep it
    // all, but only when it is modulated like speech (not hum or hiss).
    if spans.is_empty() && looks_like_speech(audio, sample_rate, opts.vad.absolute_threshold) {
        spans = vec![Span { start: 0, end: audio.len() }];
    }

    let min_top_up = js_round(opts.min_top_up_ms * sr / 1000.0) as usize;
    let frame = js_round(sr * 0.05) as usize;
    let mut chunks = Vec::new();
    let mut current: Option<Chunk> = None;
    let mut sent = 0usize;

    for span in spans {
        for mut piece in split_long_span(audio, span, max_samples, search, sample_rate) {
            if let Some(mut cur) = current.take() {
                let gap = (piece.start - cur.end).min(bridge);
                let joined = sent + gap + (piece.end - piece.start);
                let span_ok = piece.end - cur.start <= max_span;
                if joined <= max_samples && span_ok {
                    cur.parts.push(piece);
                    cur.end = piece.end;
                    sent = joined;
                    current = Some(cur);
                    continue;
                }
                // Top up instead of leaving much of the paid-for window empty.
                let room = max_samples as i64 - sent as i64 - gap as i64;
                if span_ok && room >= min_top_up as i64 {
                    let room = room as usize;
                    let lo = piece.start + (room as f64 * (1.0 - search)).floor() as usize;
                    let cut = quietest_point(audio, lo, piece.start + room, frame);
                    cur.parts.push(Span { start: piece.start, end: cut });
                    cur.end = cut;
                    piece = Span { start: cut, end: piece.end };
                }
                chunks.push(cur);
            }
            current = Some(Chunk { start: piece.start, end: piece.end, parts: vec![piece] });
            sent = piece.end - piece.start;
        }
    }
    if let Some(cur) = current {
        chunks.push(cur);
    }
    chunks
}

/// The audio sent for a chunk: its parts, gaps shortened to `bridge_ms`
/// (keeping the real room tone).
pub fn assemble_chunk(audio: &[f32], chunk: &Chunk, sample_rate: u32, bridge_ms: f64) -> Vec<f32> {
    let bridge = js_round(bridge_ms * sample_rate as f64 / 1000.0) as usize;
    let mut out = Vec::new();
    for (i, p) in chunk.parts.iter().enumerate() {
        if i > 0 {
            let prev = chunk.parts[i - 1].end;
            let gap = (p.start - prev).min(bridge);
            out.extend_from_slice(&audio[prev..prev + gap]);
        }
        out.extend_from_slice(&audio[p.start..p.end]);
    }
    out
}

fn split_long_span(audio: &[f32], span: Span, max_samples: usize, search: f64, sample_rate: u32) -> Vec<Span> {
    let mut out = Vec::new();
    let mut start = span.start;
    let frame = js_round(sample_rate as f64 * 0.05) as usize;
    while span.end - start > max_samples {
        let hi = start + max_samples;
        let lo = start + (max_samples as f64 * (1.0 - search)).floor() as usize;
        let cut = quietest_point(audio, lo, hi, frame);
        out.push(Span { start, end: cut });
        start = cut;
    }
    out.push(Span { start, end: span.end });
    out
}

/// Centre of the lowest-energy frame in `[lo, hi)`; ties favour the latest.
fn quietest_point(audio: &[f32], lo: usize, hi: usize, frame: usize) -> usize {
    let mut best = hi;
    let mut best_energy = f64::INFINITY;
    let mut s = lo;
    while s + frame <= hi {
        let e: f64 = (s..s + frame).map(|i| audio.get(i).map_or(0.0, |&v| (v as f64) * (v as f64))).sum();
        if e <= best_energy {
            best_energy = e;
            best = s + frame / 2;
        }
        s += frame;
    }
    best
}

/// Audible and energy-modulated like syllables, not stationary noise.
fn looks_like_speech(audio: &[f32], sample_rate: u32, min_rms: f64) -> bool {
    let frame = (js_round(sample_rate as f64 * 0.05) as usize).max(1);
    let mut levels = Vec::new();
    let mut s = 0;
    while s + frame <= audio.len() {
        let e: f64 = audio[s..s + frame].iter().map(|&v| (v as f64) * (v as f64)).sum();
        levels.push((e / frame as f64).sqrt());
        s += frame;
    }
    if levels.len() < 4 {
        return false;
    }
    let mean = levels.iter().sum::<f64>() / levels.len() as f64;
    if mean < min_rms {
        return false;
    }
    let sd = (levels.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / levels.len() as f64).sqrt();
    sd / mean > 0.35
}

// ---------------------------------------------------------------------------
// native-engine.ts
// ---------------------------------------------------------------------------

/// Fixed windows covering the whole recording (whisper-cli returns its own
/// timestamps inside each).
pub fn plan_windows(length: usize, window: usize) -> Vec<Chunk> {
    (0..length)
        .step_by(window.max(1))
        .map(|from| {
            let end = length.min(from + window);
            Chunk { start: from, end, parts: vec![Span { start: from, end }] }
        })
        .collect()
}

/// How the recording is cut for a backend: text-only CLIs (voxtype) get
/// speech chunks, whisper-cli gets windows.
pub fn speech_mode(backend: &str) -> bool {
    backend == "voxtype"
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 16_000;

    /// A tone burst of `ms` at `amp`, else silence.
    fn tone(ms: usize, amp: f32) -> Vec<f32> {
        let n = ms * SR as usize / 1000;
        (0..n).map(|i| amp * ((i as f32) * 2.0 * std::f32::consts::PI * 220.0 / SR as f32).sin() * (1.0 + 0.8 * ((i as f32) * 2.0 * std::f32::consts::PI * 4.0 / SR as f32).sin())).collect()
    }
    fn silence(ms: usize) -> Vec<f32> {
        vec![0.0; ms * SR as usize / 1000]
    }
    fn concat(parts: &[Vec<f32>]) -> Vec<f32> {
        parts.concat()
    }

    #[test]
    fn preprocess_lifts_quiet_audio_and_damps_silence() {
        let audio = concat(&[tone(500, 0.1), silence(500)]);
        let pre = preprocess(&audio);
        assert!(!pre.empty);
        let peak = pre.audio[..8000].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.95).abs() < 0.01, "{peak}");
        assert!((pre.speech_ratio - 0.5).abs() < 0.01);
        assert!(preprocess(&silence(1000)).empty);
        assert!(preprocess(&[]).empty);
    }

    #[test]
    fn vad_finds_the_bursts_with_padding() {
        let audio = concat(&[silence(1000), tone(1000, 0.3), silence(2000), tone(1000, 0.3), silence(1000)]);
        let spans = detect_speech_spans(&audio, SR, &Vad::default());
        assert_eq!(spans.len(), 2, "{spans:?}");
        // 120 ms of padding around each.
        assert!((spans[0].start as i64 - 16_000 + 1920).abs() < 400, "{spans:?}");
        assert!(detect_speech_spans(&silence(3000), SR, &Vad::default()).is_empty());
    }

    #[test]
    fn chunks_stay_within_the_budget_and_skip_long_silence() {
        // 10 utterances of 5 s with 3 s pauses: 80 s, 50 s of speech.
        let mut parts = Vec::new();
        for _ in 0..10 {
            parts.push(tone(5000, 0.3));
            parts.push(silence(3000));
        }
        let audio = concat(&parts);
        let chunks = plan_speech_chunks(&audio, SR, &ChunkPlan::default());
        assert!(chunks.len() >= 3, "{}", chunks.len());
        for c in &chunks {
            let sent = assemble_chunk(&audio, c, SR, 300.0);
            assert!(sent.len() <= 24 * SR as usize, "{}", sent.len());
            assert!(c.end - c.start <= 60 * SR as usize);
            assert!(sent.len() < c.end - c.start || c.parts.len() == 1, "pauses are shortened");
        }
        // Covered in order, no overlaps.
        for w in chunks.windows(2) {
            assert!(w[0].end <= w[1].start);
        }
    }

    #[test]
    fn a_long_utterance_is_cut_at_a_quiet_point() {
        let audio = tone(70_000, 0.3);
        let chunks = plan_speech_chunks(&audio, SR, &ChunkPlan::default());
        assert!(chunks.len() >= 3);
        for c in &chunks {
            assert!(assemble_chunk(&audio, c, SR, 300.0).len() <= 24 * SR as usize);
        }
        assert_eq!(chunks.last().unwrap().end, audio.len());
    }

    #[test]
    fn stationary_noise_sends_nothing() {
        // Constant-level noise: no quiet frames, not modulated.
        let mut x = 12345u32;
        let noise: Vec<f32> = (0..SR * 10)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                ((x >> 16) as f32 / 32768.0 - 1.0) * 0.05
            })
            .collect();
        assert!(plan_speech_chunks(&noise, SR, &ChunkPlan::default()).is_empty());
    }

    #[test]
    fn windows_cover_everything() {
        let w = plan_windows(25, 10);
        assert_eq!(w.iter().map(|c| (c.start, c.end)).collect::<Vec<_>>(), vec![(0, 10), (10, 20), (20, 25)]);
        assert!(plan_windows(0, 10).is_empty());
    }

    #[test]
    fn highpass_removes_dc() {
        let mut x = vec![0.5f32; 16_000];
        highpass_in_place(&mut x, 16_000.0, 80.0, 0.7);
        assert!(x[15_999].abs() < 1e-3, "{}", x[15_999]);
    }
}

/// Parity with the TypeScript pipeline: `LT_PARITY_IN` = raw f32le 16 kHz
/// audio, `LT_PARITY_OUT` = where to write this plan as JSON (compare with
/// the TS output of the same file).
#[cfg(test)]
#[test]
#[ignore]
fn parity_dump() {
    let input = std::fs::read(std::env::var("LT_PARITY_IN").unwrap()).unwrap();
    let audio: Vec<f32> = input.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let mut hp = audio.clone();
    highpass_in_place(&mut hp, 16_000.0, 80.0, 0.7);
    let pre = preprocess(&hp);
    let chunks = plan_speech_chunks(&pre.audio, SAMPLE_RATE, &ChunkPlan::default());
    let sent: Vec<usize> = chunks.iter().map(|c| assemble_chunk(&pre.audio, c, SAMPLE_RATE, 300.0).len()).collect();
    let checksum: f64 = pre.audio.iter().map(|&v| v as f64).sum();
    let out = serde_json::json!({
        "speechRatio": pre.speech_ratio, "empty": pre.empty, "checksum": checksum,
        "chunks": chunks.iter().map(|c| serde_json::json!({"start": c.start, "end": c.end, "parts": c.parts.iter().map(|p| [p.start, p.end]).collect::<Vec<_>>()})).collect::<Vec<_>>(),
        "sent": sent,
    });
    std::fs::write(std::env::var("LT_PARITY_OUT").unwrap(), out.to_string()).unwrap();
}
