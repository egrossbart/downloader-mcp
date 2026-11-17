//! The media engine. FFmpeg is linked, so every operation here is a function
//! call: no subprocess, no stderr parsing.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};
use ffmpeg_next::{
    ChannelLayout, Rational,
    codec::{self, encoder, packet},
    format, frame, media,
    software::resampling,
    util::format::Sample,
};

use crate::domain::report::{MediaReport, Mode};
use crate::domain::spec::{Format, Quality};
use crate::domain::time::TimeRange;
use crate::infra::paths::TempGuard;
use crate::infra::probe;

/// Sample format the target encoder wants.
fn sample_format(format: Format) -> Sample {
    match format {
        // libopus accepts s16 and flt only; s16 is the safe common ground.
        Format::Wav | Format::Flac | Format::Opus => {
            Sample::I16(ffmpeg_next::format::sample::Type::Packed)
        }
        _ => Sample::F32(ffmpeg_next::format::sample::Type::Planar),
    }
}

/// Sample rate the target encoder accepts. Opus takes 48 kHz only.
fn target_rate(format: Format, source: u32) -> u32 {
    match format {
        Format::Opus => 48_000,
        _ => source,
    }
}

/// Raw PCM decoders often report an empty channel layout. Derive one from the
/// channel count so the resampler and the frame agree on the same thing.
fn resolved_layout(layout: ChannelLayout, channels: u16) -> ChannelLayout {
    if layout.is_empty() && channels > 0 {
        ChannelLayout::default(i32::from(channels))
    } else {
        layout
    }
}

/// Give a decoded frame the layout the resampler was configured with.
fn normalize_frame(frame: &mut frame::Audio, fallback: ChannelLayout) {
    if frame.channel_layout().is_empty() {
        frame.set_channel_layout(fallback);
    }
}

thread_local! {
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

struct CancelScope;
impl Drop for CancelScope {
    fn drop(&mut self) {
        let _ = CANCEL.try_with(|c| *c.borrow_mut() = None);
    }
}

/// Run `f` on this thread with a cancel flag the writer polls between frames.
pub fn with_cancel<T>(flag: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    CANCEL.with(|c| *c.borrow_mut() = Some(flag));
    let _scope = CancelScope; // cleared on return and on panic
    f()
}

pub(crate) fn current_cancel() -> Option<Arc<AtomicBool>> {
    CANCEL.with(|c| c.borrow().clone())
}

fn source_params(path: &Path) -> Result<(u32, ChannelLayout)> {
    let ictx = format::input(path).with_context(|| format!("cannot open {}", path.display()))?;
    let stream = ictx
        .streams()
        .best(media::Type::Audio)
        .with_context(|| format!("{} carries no audio stream", path.display()))?;
    let decoder = codec::context::Context::from_parameters(stream.parameters())
        .context("audio stream has bad parameters")?
        .decoder()
        .audio()
        .context("cannot open the audio decoder")?;
    Ok((
        decoder.rate(),
        resolved_layout(decoder.channel_layout(), decoder.channels()),
    ))
}

fn target_layout(src: ChannelLayout) -> ChannelLayout {
    if src.channels() > 2 {
        ChannelLayout::STEREO
    } else {
        src
    }
}

#[allow(clippy::too_many_arguments)]
fn open_writer(
    output: &Path,
    format: Format,
    quality: Quality,
    rate: u32,
    layout: ChannelLayout,
    sample: Sample,
    start_sample: i64,
    end_sample: Option<i64>,
) -> Result<AudioWriter> {
    let codec = encoder::find_by_name(format.audio_codec()).with_context(|| {
        format!(
            "encoder `{}` is missing from this FFmpeg build",
            format.audio_codec()
        )
    })?;
    let mut octx = format::output_as(output, format.muxer())
        .with_context(|| format!("cannot create {}", output.display()))?;

    let mut enc_ctx = codec::context::Context::new_with_codec(codec)
        .encoder()
        .audio()
        .context("cannot open the audio encoder")?;
    enc_ctx.set_rate(rate as i32);
    enc_ctx.set_channel_layout(layout);
    enc_ctx.set_format(sample);
    enc_ctx.set_time_base(Rational::new(1, rate as i32));
    if let Some(kbps) = quality.audio_kbps(format) {
        enc_ctx.set_bit_rate((kbps as usize) * 1000);
    }
    // mp4/ipod/matroska want codec extradata in the header; without this flag
    // `aac` emits ADTS and the muxer rejects it.
    if octx.format().flags().contains(format::Flags::GLOBAL_HEADER) {
        enc_ctx.set_flags(codec::Flags::GLOBAL_HEADER);
    }
    let encoder = enc_ctx.open_as(codec).context("cannot open the encoder")?;

    {
        let mut ost = octx
            .add_stream(codec)
            .context("cannot add an output stream")?;
        ost.set_parameters(&encoder);
    }
    octx.write_header()
        .context("cannot write the container header")?;
    // The muxer may rewrite the stream time base inside write_header.
    let out_tb = octx
        .stream(0)
        .context("output stream is missing")?
        .time_base();

    let frame_size = encoder.frame_size() as usize;
    Ok(AudioWriter {
        encoder,
        output: octx,
        buffer: SampleBuffer::new(sample, layout, rate, layout.channels() as usize),
        frame_size,
        enc_tb: Rational::new(1, rate as i32),
        out_tb,
        next_pts: 0,
        cursor: 0,
        start_sample,
        end_sample,
        wrote_any: false,
        cancel: current_cancel(),
        holdback: 0,
        fade: None,
    })
}

/// Returns true when the sink wants no more data.
fn convert_and_push(
    resampler: &mut resampling::Context,
    decoded: &mut frame::Audio,
    layout: ChannelLayout,
    sink: &mut dyn FnMut(&frame::Audio) -> Result<bool>,
) -> Result<bool> {
    normalize_frame(decoded, layout);
    let mut out = frame::Audio::empty();
    resampler
        .run(decoded, &mut out)
        .context("resampling failed")?;
    sink(&out)
}

/// Decode one file into the sink. Stops early once the sink is satisfied.
fn pump(
    path: &Path,
    sink: &mut dyn FnMut(&frame::Audio) -> Result<bool>,
    dst_format: Sample,
    dst_layout: ChannelLayout,
    dst_rate: u32,
) -> Result<()> {
    let mut ictx =
        format::input(path).with_context(|| format!("cannot open {}", path.display()))?;
    let (stream_index, mut decoder, src_rate, src_layout, src_format) = {
        let stream = ictx
            .streams()
            .best(media::Type::Audio)
            .with_context(|| format!("{} carries no audio stream", path.display()))?;
        let index = stream.index();
        let decoder = codec::context::Context::from_parameters(stream.parameters())
            .context("audio stream has bad parameters")?
            .decoder()
            .audio()
            .context("cannot open the audio decoder")?;
        let rate = decoder.rate();
        let layout = resolved_layout(decoder.channel_layout(), decoder.channels());
        let sample = decoder.format();
        (index, decoder, rate, layout, sample)
    };
    let mut resampler = resampling::Context::get(
        src_format, src_layout, src_rate, dst_format, dst_layout, dst_rate,
    )
    .context("cannot build the resampler")?;
    let mut decoded = frame::Audio::empty();

    for (stream, packet) in ictx.packets() {
        if stream.index() != stream_index {
            continue;
        }
        decoder.send_packet(&packet).context("decode send failed")?;
        while decoder.receive_frame(&mut decoded).is_ok() {
            if convert_and_push(&mut resampler, &mut decoded, src_layout, sink)? {
                return Ok(());
            }
        }
    }
    decoder.send_packet(&packet::Packet::empty()).ok();
    while decoder.receive_frame(&mut decoded).is_ok() {
        if convert_and_push(&mut resampler, &mut decoded, src_layout, sink)? {
            return Ok(());
        }
    }
    // swr keeps a filter tail when the rate changes; drain it.
    while let Some(delay) = resampler.delay() {
        let mut out = frame::Audio::empty();
        // `flush` does not allocate its output frame, and swr rejects a frame
        // whose format and layout are unset.
        unsafe {
            out.alloc(dst_format, delay.output.max(1) as usize, dst_layout);
        }
        out.set_rate(dst_rate);
        resampler
            .flush(&mut out)
            .context("resampler flush failed")?;
        if out.samples() == 0 || sink(&out)? {
            break;
        }
    }
    Ok(())
}

/// Report an audio result by probing the file, so `codec` is the real codec
/// name and not the encoder that produced it.
fn audio_report(
    output: &Path,
    format: Format,
    quality: Quality,
    started: std::time::Instant,
) -> Result<MediaReport> {
    let probed = probe::probe_file(output)?;
    let codec = probed
        .streams
        .iter()
        .filter(|stream| stream.kind == "audio")
        .map(|stream| stream.codec.clone())
        .collect::<Vec<_>>()
        .join("+");
    Ok(MediaReport {
        ok: true,
        path: output.display().to_string(),
        duration_s: probed.duration_s,
        size_bytes: std::fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        format: format.extension().to_string(),
        codec,
        bitrate: quality.audio_kbps(format).map(|kbps| format!("{kbps}k")),
        mode_used: Mode::Reencode,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Re-encode the audio of `input` into `output`. A failed run leaves no file.
pub fn transcode_audio(
    input: &Path,
    output: &Path,
    format: Format,
    quality: Quality,
    range: Option<TimeRange>,
) -> Result<MediaReport> {
    let guard = TempGuard::new(output.to_path_buf());
    let report = transcode_audio_inner(input, output, format, quality, range, 1.0, None, None)?;
    guard.disarm();
    Ok(report)
}

fn check_rate(format: Format, rate: u32) -> Result<()> {
    if !(8_000..=192_000).contains(&rate) {
        bail!("samplerate must be between 8000 and 192000 Hz");
    }
    if format == Format::Opus && ![8000, 12000, 16000, 24000, 48000].contains(&rate) {
        bail!("opus supports 8000, 12000, 16000, 24000 or 48000 Hz");
    }
    if format == Format::Mp3
        && ![8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000].contains(&rate)
    {
        bail!("mp3 supports 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100 or 48000 Hz");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn transcode_audio_with(
    input: &Path,
    output: &Path,
    format: Format,
    quality: Quality,
    range: Option<TimeRange>,
    rate: Option<u32>,
    channels: Option<u32>,
) -> Result<MediaReport> {
    let guard = TempGuard::new(output.to_path_buf());
    let report = transcode_audio_inner(input, output, format, quality, range, 1.0, rate, channels)?;
    guard.disarm();
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn transcode_audio_inner(
    input: &Path,
    output: &Path,
    format: Format,
    quality: Quality,
    range: Option<TimeRange>,
    gain: f32,
    rate: Option<u32>,
    channels: Option<u32>,
) -> Result<MediaReport> {
    probe::init();
    let started = std::time::Instant::now();

    let (src_rate, src_layout) = source_params(input)?;
    let dst_rate = match rate {
        Some(r) => {
            check_rate(format, r)?;
            r
        }
        None => target_rate(format, src_rate),
    };
    let dst_layout = match channels {
        None => target_layout(src_layout),
        Some(1) => ChannelLayout::MONO,
        Some(2) => ChannelLayout::STEREO,
        Some(n) => bail!("channels must be 1 or 2, got {n}"),
    };
    let dst_format = sample_format(format);

    let start_sample = range
        .map(|r| (r.start.as_secs_f64() * f64::from(dst_rate)).round() as i64)
        .unwrap_or(0);
    let end_sample = range
        .and_then(|r| r.end)
        .map(|end| (end.as_secs_f64() * f64::from(dst_rate)).round() as i64);

    let mut writer = open_writer(
        output,
        format,
        quality,
        dst_rate,
        dst_layout,
        dst_format,
        start_sample,
        end_sample,
    )?;
    writer.buffer.gain = gain;
    pump(
        input,
        &mut |f| {
            writer.push_resampled(f)?;
            Ok(writer.done())
        },
        dst_format,
        dst_layout,
        dst_rate,
    )?;

    if !writer.finish()? {
        bail!("the requested range produced no audio");
    }
    audio_report(output, format, quality, started)
}

struct AudioWriter {
    encoder: encoder::audio::Encoder,
    output: format::context::Output,
    buffer: SampleBuffer,
    /// Samples per encoder frame. Zero means the encoder takes any size.
    frame_size: usize,
    enc_tb: Rational,
    out_tb: Rational,
    next_pts: i64,
    cursor: i64,
    start_sample: i64,
    end_sample: Option<i64>,
    wrote_any: bool,
    cancel: Option<Arc<AtomicBool>>,
    holdback: usize,
    fade: Option<(usize, usize)>, // (total, done)
}

impl AudioWriter {
    fn done(&self) -> bool {
        self.end_sample.is_some_and(|end| self.cursor >= end)
    }

    /// Start a crossfade: the next samples overlap the held-back tail.
    fn begin_fade(&mut self) {
        let total = self.holdback.min(self.buffer.samples);
        if total > 0 {
            self.fade = Some((total, 0));
        }
    }

    fn push_resampled(&mut self, resampled: &frame::Audio) -> Result<()> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            bail!("operation cancelled");
        }
        let available = resampled.samples() as i64;
        if available == 0 {
            return Ok(());
        }

        let frame_start = self.cursor;
        let frame_end = self.cursor + available;
        self.cursor = frame_end;

        let from = self.start_sample.max(frame_start);
        let to = match self.end_sample {
            Some(end) => frame_end.min(end),
            None => frame_end,
        };
        if to <= from {
            return Ok(());
        }

        let mut offset = (from - frame_start) as usize;
        let mut count = (to - from) as usize;

        if let Some((total, done)) = self.fade {
            let n = count.min(total - done);
            let tail_start = self.buffer.samples - total;
            self.buffer
                .mix_tail(resampled, offset, n, tail_start, done, total);
            offset += n;
            count -= n;
            self.fade = if done + n >= total {
                None
            } else {
                Some((total, done + n))
            };
        }
        self.buffer.push(resampled, offset, count);

        if self.fade.is_some() {
            return Ok(());
        }
        let reserve = self.holdback;
        if self.frame_size == 0 {
            if self.buffer.samples > reserve {
                let c = self.buffer.samples - reserve;
                self.emit(c)?;
            }
        } else {
            while self.buffer.samples >= self.frame_size + reserve {
                self.emit(self.frame_size)?;
            }
        }
        Ok(())
    }

    /// Hand exactly `count` buffered samples to the encoder.
    fn emit(&mut self, count: usize) -> Result<()> {
        let mut frame = self.buffer.take(count);
        frame.set_pts(Some(self.next_pts));
        self.next_pts += count as i64;
        self.wrote_any = true;
        self.encoder
            .send_frame(&frame)
            .context("encode send failed")?;
        self.drain()
    }

    fn drain(&mut self) -> Result<()> {
        let mut packet = packet::Packet::empty();
        while self.encoder.receive_packet(&mut packet).is_ok() {
            packet.set_stream(0);
            packet.rescale_ts(self.enc_tb, self.out_tb);
            packet
                .write_interleaved(&mut self.output)
                .context("container write failed")?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<bool> {
        while self.frame_size > 0 && self.buffer.samples > self.frame_size {
            self.emit(self.frame_size)?;
        }
        if self.buffer.samples > 0 {
            let count = self.buffer.samples;
            self.emit(count)?;
        }
        self.encoder.send_eof().ok();
        self.drain()?;
        self.output
            .write_trailer()
            .context("cannot finalize the container")?;
        Ok(self.wrote_any)
    }
}

/// Byte-level sample accumulator. Encoders such as libmp3lame demand an exact
/// frame size, so sliced audio is buffered and handed over in fixed chunks.
struct SampleBuffer {
    format: Sample,
    layout: ChannelLayout,
    rate: u32,
    bytes: usize,
    channels: usize,
    planar: bool,
    planes: Vec<Vec<u8>>,
    samples: usize,
    /// Linear gain applied on append. 1.0 is a passthrough.
    gain: f32,
}

impl SampleBuffer {
    fn new(format: Sample, layout: ChannelLayout, rate: u32, channels: usize) -> Self {
        let planar = format.is_planar();
        let planes = if planar { channels } else { 1 };
        Self {
            format,
            layout,
            rate,
            bytes: format.bytes(),
            channels,
            planar,
            planes: vec![Vec::new(); planes],
            samples: 0,
            gain: 1.0,
        }
    }

    fn append(&mut self, plane: usize, src: &[u8]) {
        let gain = self.gain;
        let dst = &mut self.planes[plane];
        if (gain - 1.0).abs() < f32::EPSILON {
            dst.extend_from_slice(src);
            return;
        }
        match self.format {
            Sample::F32(_) => {
                for c in src.chunks_exact(4) {
                    let v = f32::from_ne_bytes([c[0], c[1], c[2], c[3]]) * gain;
                    dst.extend_from_slice(&v.to_ne_bytes());
                }
            }
            Sample::I16(_) => {
                for c in src.chunks_exact(2) {
                    let v = (f32::from(i16::from_ne_bytes([c[0], c[1]])) * gain)
                        .round()
                        .clamp(-32768.0, 32767.0) as i16;
                    dst.extend_from_slice(&v.to_ne_bytes());
                }
            }
            _ => dst.extend_from_slice(src),
        }
    }

    fn push(&mut self, frame: &frame::Audio, offset: usize, count: usize) {
        if count == 0 {
            return;
        }
        if self.planar {
            for plane in 0..self.planes.len() {
                let src = frame.data(plane);
                let start = offset * self.bytes;
                let len = count * self.bytes;
                self.append(plane, &src[start..start + len]);
            }
        } else {
            let src = frame.data(0);
            let start = offset * self.channels * self.bytes;
            let len = count * self.channels * self.bytes;
            self.append(0, &src[start..start + len]);
        }
        self.samples += count;
    }

    fn take(&mut self, count: usize) -> frame::Audio {
        let mut out = frame::Audio::new(self.format, count, self.layout);
        out.set_rate(self.rate);
        if self.planar {
            for plane in 0..self.planes.len() {
                let dst = out.data_mut(plane);
                let len = count * self.bytes;
                dst[..len].copy_from_slice(&self.planes[plane][..len]);
                self.planes[plane].drain(..len);
            }
        } else {
            let dst = out.data_mut(0);
            let len = count * self.channels * self.bytes;
            dst[..len].copy_from_slice(&self.planes[0][..len]);
            self.planes[0].drain(..len);
        }
        self.samples -= count;
        out
    }

    /// Blend `count` samples of `frame` (from `offset`) into the buffered tail:
    /// tail[k] fades out while the new audio fades in, linearly.
    fn mix_tail(
        &mut self,
        frame: &frame::Audio,
        offset: usize,
        count: usize,
        tail_start: usize,
        done: usize,
        total: usize,
    ) {
        let (fmt, bytes) = (self.format, self.bytes);
        let lanes = if self.planar { 1 } else { self.channels };
        for plane in 0..self.planes.len() {
            let src = frame.data(plane);
            for i in 0..count {
                let w = (done + i + 1) as f32 / (total + 1) as f32;
                for c in 0..lanes {
                    let s_pos = ((offset + i) * lanes + c) * bytes;
                    let d_pos = ((tail_start + done + i) * lanes + c) * bytes;
                    let new = sample_at(&src[s_pos..s_pos + bytes], fmt);
                    let old = sample_at(&self.planes[plane][d_pos..d_pos + bytes], fmt);
                    put_sample(
                        &mut self.planes[plane][d_pos..d_pos + bytes],
                        fmt,
                        old * (1.0 - w) + new * w,
                    );
                }
            }
        }
    }
}

fn sample_at(b: &[u8], f: Sample) -> f32 {
    match f {
        Sample::F32(_) => f32::from_ne_bytes([b[0], b[1], b[2], b[3]]),
        Sample::I16(_) => f32::from(i16::from_ne_bytes([b[0], b[1]])),
        _ => 0.0,
    }
}

fn put_sample(b: &mut [u8], f: Sample, v: f32) {
    match f {
        Sample::F32(_) => b.copy_from_slice(&v.to_ne_bytes()),
        Sample::I16(_) => {
            let s = v.round().clamp(-32768.0, 32767.0) as i16;
            b.copy_from_slice(&s.to_ne_bytes());
        }
        _ => {}
    }
}

/// Repack a segment without decoding. Fast, cuts on keyframes.
pub fn copy_segment(
    input: &Path,
    output: &Path,
    format: Format,
    range: Option<TimeRange>,
) -> Result<MediaReport> {
    let guard = TempGuard::new(output.to_path_buf());
    let report = copy_segment_inner(input, output, format, range)?;
    guard.disarm();
    Ok(report)
}

/// Time of the last video keyframe at or before `start` (cover-art streams
/// ignored). Audio-only input cuts exactly at `start`.
fn find_origin(input: &Path, start: f64) -> Result<f64> {
    let mut ictx =
        format::input(input).with_context(|| format!("cannot open {}", input.display()))?;
    let video: Vec<usize> = ictx
        .streams()
        .filter(|s| {
            s.parameters().medium() == media::Type::Video
                && !s
                    .disposition()
                    .contains(format::stream::Disposition::ATTACHED_PIC)
        })
        .map(|s| s.index())
        .collect();
    if video.is_empty() {
        return Ok(start);
    }
    let mut previous: Option<f64> = None;
    for (stream, packet) in ictx.packets() {
        if !video.contains(&stream.index()) || !packet.is_key() {
            continue;
        }
        let Some(ts) = packet.pts().or(packet.dts()) else {
            continue;
        };
        let tb = stream.time_base();
        let seconds = ts as f64 * f64::from(tb.numerator()) / f64::from(tb.denominator());
        if seconds <= start + 0.001 {
            previous = Some(seconds);
            continue;
        }
        // First keyframe after `start`: roll back to the one before it if any.
        return Ok(previous.unwrap_or(seconds));
    }
    previous.ok_or_else(|| anyhow::anyhow!("no video keyframe found in the input"))
}

fn copy_segment_inner(
    input: &Path,
    output: &Path,
    format: Format,
    range: Option<TimeRange>,
) -> Result<MediaReport> {
    probe::init();
    let started = std::time::Instant::now();

    let end = range.and_then(|r| r.end).map(|e| e.as_secs_f64());
    // None = whole file: no filtering, no timestamp shift.
    let origin = match range {
        Some(r) => Some(find_origin(input, r.start.as_secs_f64())?),
        None => None,
    };

    let mut ictx =
        format::input(input).with_context(|| format!("cannot open {}", input.display()))?;
    let mut octx = format::output_as(output, format.muxer())
        .with_context(|| format!("cannot create {}", output.display()))?;

    let mut mapping: Vec<Option<usize>> = vec![None; ictx.nb_streams() as usize];
    let mut source_tb: Vec<Rational> = vec![Rational::new(1, 1000); ictx.nb_streams() as usize];

    for stream in ictx.streams() {
        if !matches!(
            stream.parameters().medium(),
            media::Type::Audio | media::Type::Video
        ) {
            continue;
        }
        let index = stream.index();
        let context = codec::context::Context::from_parameters(stream.parameters())
            .with_context(|| format!("stream {index} has bad parameters"))?;
        let out_index = {
            let mut ost = octx
                .add_stream_with(&context)
                .with_context(|| format!("cannot add stream {index}"))?;
            ost.set_parameters(stream.parameters());
            // Source tags may be illegal in the target container.
            unsafe {
                (*ost.parameters().as_mut_ptr()).codec_tag = 0;
            }
            ost.index()
        };
        mapping[index] = Some(out_index);
        source_tb[index] = stream.time_base();
    }
    if mapping.iter().all(Option::is_none) {
        bail!("input carries no audio or video stream");
    }

    octx.write_header()
        .context("cannot write the container header")?;
    // Read after write_header: muxers may change the stream time base there.
    let out_tb: Vec<Rational> = (0..octx.nb_streams() as usize)
        .map(|i| {
            octx.stream(i)
                .map(|s| s.time_base())
                .unwrap_or(Rational::new(1, 1000))
        })
        .collect();

    let cancel = current_cancel();
    let mut wrote_any = false;
    for (stream, mut packet) in ictx.packets() {
        if cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
            bail!("operation cancelled");
        }
        let index = stream.index();
        let Some(out_index) = mapping[index] else {
            continue;
        };
        let tb = source_tb[index];
        let (num, den) = (f64::from(tb.numerator()), f64::from(tb.denominator()));

        if let Some(origin) = origin {
            if let Some(ts) = packet.pts().or(packet.dts()) {
                let seconds = ts as f64 * num / den;
                if seconds < origin - 1e-6 || end.is_some_and(|e| seconds >= e) {
                    continue;
                }
            }
            let shift = (origin * den / num).round() as i64;
            if let Some(p) = packet.pts() {
                packet.set_pts(Some(p - shift));
            }
            if let Some(d) = packet.dts() {
                packet.set_dts(Some(d - shift));
            }
        }

        packet.set_stream(out_index);
        packet.rescale_ts(tb, out_tb[out_index]);
        packet
            .write_interleaved(&mut octx)
            .context("container write failed")?;
        wrote_any = true;
    }

    octx.write_trailer()
        .context("cannot finalize the container")?;
    if !wrote_any {
        bail!("the requested range produced no packets");
    }

    let report = probe::probe_file(output)?;
    let codec = report
        .streams
        .iter()
        .map(|s| s.codec.clone())
        .collect::<Vec<_>>()
        .join("+");
    Ok(MediaReport {
        ok: true,
        path: output.display().to_string(),
        duration_s: report.duration_s,
        size_bytes: std::fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        format: format.extension().to_string(),
        codec,
        bitrate: None,
        mode_used: Mode::Copy,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Join several audio files into one, sample-accurate at the seams.
pub fn concat_audio(
    inputs: &[std::path::PathBuf],
    output: &Path,
    format: Format,
    quality: Quality,
    crossfade_ms: u32,
) -> Result<MediaReport> {
    let guard = TempGuard::new(output.to_path_buf());
    let report = concat_audio_inner(inputs, output, format, quality, crossfade_ms)?;
    guard.disarm();
    Ok(report)
}

fn concat_audio_inner(
    inputs: &[std::path::PathBuf],
    output: &Path,
    format: Format,
    quality: Quality,
    crossfade_ms: u32,
) -> Result<MediaReport> {
    probe::init();
    let started = std::time::Instant::now();
    if inputs.is_empty() {
        bail!("no inputs to join");
    }

    let (first_rate, first_layout) = source_params(&inputs[0])?;
    let mut max_channels = first_layout.channels();
    for path in &inputs[1..] {
        max_channels = max_channels.max(source_params(path)?.1.channels());
    }
    let dst_rate = target_rate(format, first_rate);
    let dst_layout = if max_channels >= 2 {
        ChannelLayout::STEREO
    } else {
        target_layout(first_layout)
    };
    let dst_format = sample_format(format);

    let mut writer = open_writer(
        output, format, quality, dst_rate, dst_layout, dst_format, 0, None,
    )?;
    writer.holdback = (u64::from(crossfade_ms) * u64::from(dst_rate) / 1000) as usize;
    for (n, input) in inputs.iter().enumerate() {
        if n > 0 && writer.holdback > 0 {
            writer.begin_fade();
        }
        pump(
            input,
            &mut |f| {
                writer.push_resampled(f)?;
                Ok(writer.done())
            },
            dst_format,
            dst_layout,
            dst_rate,
        )?;
    }
    if !writer.finish()? {
        bail!("the inputs produced no audio");
    }

    audio_report(output, format, quality, started)
}

pub struct Loudness {
    pub integrated_lufs: f64,
    pub true_peak_db: f64,
}

fn cancelled() -> bool {
    current_cancel().is_some_and(|f| f.load(Ordering::Relaxed))
}

/// EBU R128 integrated loudness and true peak of the first audio stream.
pub fn measure_loudness(input: &Path) -> Result<Loudness> {
    probe::init();
    let (rate, src_layout) = source_params(input)?;
    let layout = target_layout(src_layout);
    let channels = layout.channels() as usize;
    let fmt = Sample::F32(ffmpeg_next::format::sample::Type::Packed);
    let mut meter = ebur128::EbuR128::new(
        channels as u32,
        rate,
        ebur128::Mode::I | ebur128::Mode::TRUE_PEAK,
    )
    .map_err(|e| anyhow::anyhow!("loudness meter: {e}"))?;

    pump(
        input,
        &mut |f| {
            if cancelled() {
                bail!("operation cancelled");
            }
            let n = f.samples() * channels * 4;
            let floats: Vec<f32> = f.data(0)[..n]
                .chunks_exact(4)
                .map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            meter
                .add_frames_f32(&floats)
                .map_err(|e| anyhow::anyhow!("loudness meter: {e}"))?;
            Ok(false)
        },
        fmt,
        layout,
        rate,
    )?;

    let integrated = meter
        .loudness_global()
        .map_err(|e| anyhow::anyhow!("loudness meter: {e}"))?;
    if !integrated.is_finite() {
        bail!("the input is silent; nothing to normalize");
    }
    let peak = (0..channels as u32)
        .map(|c| meter.true_peak(c).unwrap_or(0.0))
        .fold(0.0_f64, f64::max);
    let true_peak_db = if peak > 0.0 {
        20.0 * peak.log10()
    } else {
        -150.0
    };
    Ok(Loudness {
        integrated_lufs: integrated,
        true_peak_db,
    })
}

#[derive(serde::Serialize)]
pub struct NormalizeResult {
    #[serde(flatten)]
    pub media: MediaReport,
    pub input_lufs: f64,
    pub target_lufs: f64,
    pub gain_db: f64,
    /// Predicted true peak after the gain, dBTP.
    pub true_peak_db: f64,
    /// The gain was reduced so the peak stays under the ceiling.
    pub limited_by_peak: bool,
}

pub fn normalize_audio(
    input: &Path,
    output: &Path,
    format: Format,
    quality: Quality,
    target_lufs: f64,
    ceiling_db: f64,
) -> Result<NormalizeResult> {
    let guard = TempGuard::new(output.to_path_buf());
    let m = measure_loudness(input)?;
    let mut gain_db = target_lufs - m.integrated_lufs;
    let mut limited = false;
    if m.true_peak_db + gain_db > ceiling_db {
        gain_db = ceiling_db - m.true_peak_db;
        limited = true;
    }
    let gain = 10f64.powf(gain_db / 20.0) as f32;
    let media = transcode_audio_inner(input, output, format, quality, None, gain, None, None)?;
    guard.disarm();
    Ok(NormalizeResult {
        media,
        input_lufs: m.integrated_lufs,
        target_lufs,
        gain_db,
        true_peak_db: m.true_peak_db + gain_db,
        limited_by_peak: limited,
    })
}
