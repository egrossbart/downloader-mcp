//! Video re-encode: decode, cut by time, encode H.264 / VP9. Audio is stream-copied
//! when the container takes it, otherwise re-encoded and muxed back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use ffmpeg_next::{
    Dictionary, Rational,
    codec::{self, encoder, packet},
    format, frame, media,
    software::scaling,
    util::format::Pixel,
};

use crate::domain::report::{MediaReport, Mode, ProbeReport};
use crate::domain::spec::{Format, Quality};
use crate::domain::time::TimeRange;
use crate::infra::paths::TempGuard;
use crate::infra::probe;
use crate::infra::transcode;
use crate::infra::transcode::current_cancel;

#[derive(Clone, Copy)]
enum AudioMode {
    Copy,
    None,
}

fn stream_fps(stream: &format::stream::Stream<'_>) -> Rational {
    let rate = stream.avg_frame_rate();
    if rate.numerator() > 0 && rate.denominator() > 0 {
        rate
    } else {
        Rational::new(25, 1)
    }
}

/// Open the video encoder for `format` and add its stream. Returns the encoder,
/// the output stream index and the encoder time base.
fn open_encoder(
    octx: &mut format::context::Output,
    format: Format,
    crf: Option<u32>,
    width: u32,
    height: u32,
    fps: Rational,
) -> Result<(encoder::video::Encoder, usize, Rational)> {
    let vcodec = encoder::find_by_name(format.video_codec()).with_context(|| {
        format!(
            "encoder `{}` is missing from this FFmpeg build",
            format.video_codec()
        )
    })?;
    let enc_tb = Rational::new(fps.denominator(), fps.numerator());
    let mut enc = codec::context::Context::new_with_codec(vcodec)
        .encoder()
        .video()
        .context("cannot open the video encoder")?;
    enc.set_width(width);
    enc.set_height(height);
    enc.set_format(Pixel::YUV420P);
    enc.set_frame_rate(Some(fps));
    enc.set_time_base(enc_tb);
    if octx.format().flags().contains(format::Flags::GLOBAL_HEADER) {
        enc.set_flags(codec::Flags::GLOBAL_HEADER);
    }
    let mut opts = Dictionary::new();
    if format == Format::Webm {
        opts.set("crf", &crf.unwrap_or(32).to_string());
        opts.set("b", "0");
        opts.set("deadline", "good");
        opts.set("cpu-used", "4");
    } else {
        opts.set("crf", &crf.unwrap_or(20).to_string());
        opts.set("preset", "medium");
    }
    let venc = enc
        .open_as_with(vcodec, opts)
        .context("cannot open the video encoder")?;
    let mut ost = octx
        .add_stream(vcodec)
        .context("cannot add the video stream")?;
    ost.set_parameters(&venc);
    Ok((venc, ost.index(), enc_tb))
}

fn audio_copy_allowed(format: Format, id: codec::Id) -> bool {
    use codec::Id::*;
    match format {
        Format::Webm => matches!(id, OPUS | VORBIS),
        Format::Mp4 => matches!(id, AAC | MP3 | AC3 | EAC3 | OPUS | FLAC),
        _ => true,
    }
}

fn seconds(ts: i64, tb: Rational) -> f64 {
    ts as f64 * f64::from(tb.numerator()) / f64::from(tb.denominator())
}

struct VideoOut {
    venc: encoder::video::Encoder,
    scaler: scaling::Context,
    octx: format::context::Output,
    vout: usize,
    vtb_out: Rational,
    enc_tb: Rational,
    fps: f64,
    start: f64,
    end: Option<f64>,
    base: i64,
    last_pts: i64,
    wrote: bool,
}

impl VideoOut {
    /// Returns true once the frame lies past the range end.
    fn push(&mut self, decoded: &frame::Video, tb: Rational) -> Result<bool> {
        let Some(ts) = decoded.timestamp().or(decoded.pts()) else {
            return Ok(false);
        };
        let sec = seconds(ts, tb);
        if sec < self.start - 1e-6 {
            return Ok(false);
        }
        if self.end.is_some_and(|e| sec >= e) {
            return Ok(true);
        }
        let pts = self.base + ((sec - self.start) * self.fps).round() as i64;
        if pts <= self.last_pts {
            return Ok(false); // retiming to a lower rate: drop the surplus frame
        }
        self.last_pts = pts;
        let mut out = frame::Video::empty();
        self.scaler
            .run(decoded, &mut out)
            .context("scaling failed")?;
        out.set_pts(Some(pts));
        self.venc.send_frame(&out).context("video encode failed")?;
        self.wrote = true;
        self.drain()?;
        Ok(false)
    }

    fn drain(&mut self) -> Result<()> {
        let mut pkt = packet::Packet::empty();
        while self.venc.receive_packet(&mut pkt).is_ok() {
            pkt.set_stream(self.vout);
            pkt.rescale_ts(self.enc_tb, self.vtb_out);
            pkt.write_interleaved(&mut self.octx)
                .context("container write failed")?;
        }
        Ok(())
    }
}

/// Re-encode the video of `input` into `output`. A failed run leaves no file.
pub fn reencode_video(
    input: &Path,
    output: &Path,
    format: Format,
    crf: Option<u32>,
    range: Option<TimeRange>,
) -> Result<MediaReport> {
    let guard = TempGuard::new(output.to_path_buf());
    let report = reencode_inner(input, output, format, crf, range, AudioMode::Copy)?;
    guard.disarm();
    Ok(report)
}

fn reencode_inner(
    input: &Path,
    output: &Path,
    format: Format,
    crf: Option<u32>,
    range: Option<TimeRange>,
    audio: AudioMode,
) -> Result<MediaReport> {
    probe::init();
    let started = std::time::Instant::now();
    if format.is_audio() {
        bail!("`{}` is an audio format", format.extension());
    }

    let mut ictx =
        format::input(input).with_context(|| format!("cannot open {}", input.display()))?;
    let (vidx, vtb, mut decoder, fps) = {
        let vs = ictx
            .streams()
            .best(media::Type::Video)
            .context("input carries no video stream")?;
        let fps = stream_fps(&vs);
        let decoder = codec::context::Context::from_parameters(vs.parameters())
            .context("video stream has bad parameters")?
            .decoder()
            .video()
            .context("cannot open the video decoder")?;
        (vs.index(), vs.time_base(), decoder, fps)
    };
    let aidx = match audio {
        AudioMode::Copy => ictx.streams().best(media::Type::Audio).map(|s| s.index()),
        AudioMode::None => None,
    };

    let mut octx = format::output_as(output, format.muxer())
        .with_context(|| format!("cannot create {}", output.display()))?;

    // yuv420p needs even dimensions.
    let (ew, eh) = (decoder.width() & !1, decoder.height() & !1);
    if ew == 0 || eh == 0 {
        bail!("video frame is too small to encode");
    }
    let (venc, vout, enc_tb) = open_encoder(&mut octx, format, crf, ew, eh, fps)?;

    // Audio is copied, so its codec must be legal in the target container.
    let mut audio_map: Option<(usize, Rational)> = None; // (output index, source tb)
    if let Some(ai) = aidx {
        let (params, atb) = {
            let s = ictx.stream(ai).context("audio stream vanished")?;
            (s.parameters(), s.time_base())
        };
        if !audio_copy_allowed(format, params.id()) {
            bail!(
                "audio codec {:?} cannot be copied into .{}; use mkv, or extract the audio with media_extract_audio",
                params.id(),
                format.extension()
            );
        }
        let context = codec::context::Context::from_parameters(params.clone())
            .context("audio stream has bad parameters")?;
        let mut ost = octx
            .add_stream_with(&context)
            .context("cannot add the audio stream")?;
        ost.set_parameters(params);
        unsafe {
            (*ost.parameters().as_mut_ptr()).codec_tag = 0;
        }
        audio_map = Some((ost.index(), atb));
    }

    octx.write_header()
        .context("cannot write the container header")?;
    let vtb_out = octx
        .stream(vout)
        .context("video stream missing")?
        .time_base();
    let atb_out = audio_map
        .and_then(|(i, _)| octx.stream(i))
        .map(|s| s.time_base())
        .unwrap_or(Rational::new(1, 1000));

    let scaler = scaling::Context::get(
        decoder.format(),
        decoder.width(),
        decoder.height(),
        Pixel::YUV420P,
        ew,
        eh,
        scaling::Flags::BILINEAR,
    )
    .context("cannot build the scaler")?;

    let start = range.map(|r| r.start.as_secs_f64()).unwrap_or(0.0);
    let end = range.and_then(|r| r.end).map(|e| e.as_secs_f64());
    let mut vo = VideoOut {
        venc,
        scaler,
        octx,
        vout,
        vtb_out,
        enc_tb,
        fps: f64::from(fps.numerator()) / f64::from(fps.denominator()),
        start,
        end,
        base: 0,
        last_pts: -1,
        wrote: false,
    };

    let cancel = current_cancel();
    let mut decoded = frame::Video::empty();
    let (mut video_done, mut audio_done) = (false, audio_map.is_none());

    for (stream, mut pkt) in ictx.packets() {
        if cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
            bail!("operation cancelled");
        }
        let i = stream.index();
        if i == vidx && !video_done {
            decoder.send_packet(&pkt).context("decode send failed")?;
            while decoder.receive_frame(&mut decoded).is_ok() {
                if vo.push(&decoded, vtb)? {
                    video_done = true;
                    break;
                }
            }
        } else if let Some((aout, atb)) = audio_map.filter(|_| Some(i) == aidx) {
            let Some(ts) = pkt.pts().or(pkt.dts()) else {
                continue;
            };
            let sec = seconds(ts, atb);
            if sec < start {
                continue;
            }
            if end.is_some_and(|e| sec >= e) {
                audio_done = true;
                continue;
            }
            let shift =
                (start * f64::from(atb.denominator()) / f64::from(atb.numerator())).round() as i64;
            if let Some(p) = pkt.pts() {
                pkt.set_pts(Some(p - shift));
            }
            if let Some(d) = pkt.dts() {
                pkt.set_dts(Some(d - shift));
            }
            pkt.set_stream(aout);
            pkt.rescale_ts(atb, atb_out);
            pkt.write_interleaved(&mut vo.octx)
                .context("container write failed")?;
        }
        if video_done && audio_done {
            break;
        }
    }

    if !video_done {
        decoder.send_packet(&packet::Packet::empty()).ok();
        while decoder.receive_frame(&mut decoded).is_ok() {
            if vo.push(&decoded, vtb)? {
                break;
            }
        }
    }
    vo.venc.send_eof().ok();
    vo.drain()?;
    vo.octx
        .write_trailer()
        .context("cannot finalize the container")?;
    if !vo.wrote {
        bail!("the requested range produced no video");
    }

    let report = probe::probe_file(output)?;
    Ok(MediaReport {
        ok: true,
        path: output.display().to_string(),
        duration_s: report.duration_s,
        size_bytes: std::fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        format: format.extension().to_string(),
        codec: format.video_codec().to_string(),
        bitrate: None,
        mode_used: Mode::Reencode,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

static SCRATCH_ID: AtomicU64 = AtomicU64::new(0);

fn scratch_path(scratch: &Path, tag: &str, ext: &str) -> PathBuf {
    let n = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
    scratch.join(format!("av-{}-{n}-{tag}.{ext}", std::process::id()))
}

const COVER_ART: [&str; 3] = ["mjpeg", "png", "bmp"];

fn video_ok(format: Format, codec: &str) -> bool {
    match format {
        Format::Mp4 => codec == "h264",
        Format::Mkv => matches!(codec, "h264" | "hevc" | "vp9" | "av1"),
        Format::Webm => matches!(codec, "vp9" | "vp8" | "av1"),
        _ => false,
    }
}

fn audio_ok(format: Format, codec: &str) -> bool {
    match format {
        Format::Mp4 => matches!(codec, "aac" | "mp3"),
        Format::Mkv => matches!(codec, "aac" | "mp3" | "opus" | "flac" | "vorbis"),
        Format::Webm => matches!(codec, "opus" | "vorbis"),
        _ => false,
    }
}

/// Do all streams play natively in `format`? (mp4: h264 + aac/mp3.)
pub fn codecs_fit(format: Format, report: &ProbeReport) -> bool {
    report.streams.iter().all(|s| match s.kind.as_str() {
        "video" => COVER_ART.contains(&s.codec.as_str()) || video_ok(format, &s.codec),
        "audio" => audio_ok(format, &s.codec),
        _ => true,
    })
}

fn audio_target(format: Format) -> (Format, &'static str) {
    if format == Format::Webm {
        (Format::Opus, "opus")
    } else {
        (Format::M4a, "m4a")
    }
}

fn final_report(output: &Path, format: Format, started: Instant) -> Result<MediaReport> {
    let probed = probe::probe_file(output)?;
    let codec = probed
        .streams
        .iter()
        .filter(|s| matches!(s.kind.as_str(), "video" | "audio"))
        .map(|s| s.codec.clone())
        .collect::<Vec<_>>()
        .join("+");
    Ok(MediaReport {
        ok: true,
        path: output.display().to_string(),
        duration_s: probed.duration_s,
        size_bytes: std::fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        format: format.extension().to_string(),
        codec,
        bitrate: None,
        mode_used: Mode::Reencode,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn read_next(ictx: &mut format::context::Input, index: usize) -> Option<packet::Packet> {
    loop {
        let mut pkt = packet::Packet::empty();
        pkt.read(ictx).ok()?;
        if pkt.stream() == index {
            return Some(pkt);
        }
    }
}

fn packet_seconds(pkt: &packet::Packet, tb: Rational) -> f64 {
    seconds(pkt.dts().or(pkt.pts()).unwrap_or(0), tb)
}

fn add_copy_stream(
    octx: &mut format::context::Output,
    ictx: &format::context::Input,
    medium: media::Type,
) -> Result<(usize, usize, Rational)> {
    let (index, tb, params) = {
        let s = ictx
            .streams()
            .best(medium)
            .with_context(|| format!("no {medium:?} stream to mux"))?;
        (s.index(), s.time_base(), s.parameters())
    };
    let context = codec::context::Context::from_parameters(params.clone())
        .context("stream has bad parameters")?;
    let mut ost = octx
        .add_stream_with(&context)
        .context("cannot add a stream")?;
    ost.set_parameters(params);
    unsafe {
        (*ost.parameters().as_mut_ptr()).codec_tag = 0;
    }
    Ok((index, ost.index(), tb))
}

/// Mux the video of one file and the audio of another without re-encoding,
/// interleaving by timestamp so memory stays flat.
fn mux_copy(video: &Path, audio: &Path, output: &Path, format: Format) -> Result<()> {
    let mut vin =
        format::input(video).with_context(|| format!("cannot open {}", video.display()))?;
    let mut ain =
        format::input(audio).with_context(|| format!("cannot open {}", audio.display()))?;
    let mut octx = format::output_as(output, format.muxer())
        .with_context(|| format!("cannot create {}", output.display()))?;
    let (vi, vo, vtb) = add_copy_stream(&mut octx, &vin, media::Type::Video)?;
    let (ai, ao, atb) = add_copy_stream(&mut octx, &ain, media::Type::Audio)?;
    octx.write_header()
        .context("cannot write the container header")?;
    let vtb_out = octx.stream(vo).context("video stream missing")?.time_base();
    let atb_out = octx.stream(ao).context("audio stream missing")?.time_base();

    let mut v = read_next(&mut vin, vi);
    let mut a = read_next(&mut ain, ai);
    loop {
        let take_video = match (&v, &a) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(pv), Some(pa)) => packet_seconds(pv, vtb) <= packet_seconds(pa, atb),
        };
        if take_video {
            let mut p = v.take().expect("checked above");
            p.set_stream(vo);
            p.rescale_ts(vtb, vtb_out);
            p.write_interleaved(&mut octx)
                .context("container write failed")?;
            v = read_next(&mut vin, vi);
        } else {
            let mut p = a.take().expect("checked above");
            p.set_stream(ao);
            p.rescale_ts(atb, atb_out);
            p.write_interleaved(&mut octx)
                .context("container write failed")?;
            a = read_next(&mut ain, ai);
        }
    }
    octx.write_trailer()
        .context("cannot finalize the container")
}

/// Re-encode video; audio is copied when the container takes it, otherwise
/// re-encoded to AAC (mp4/mkv) or Opus (webm) and muxed back. Leaves no file on failure.
pub fn reencode_av(
    input: &Path,
    output: &Path,
    format: Format,
    crf: Option<u32>,
    range: Option<TimeRange>,
    scratch: &Path,
) -> Result<MediaReport> {
    let started = Instant::now();
    let guard = TempGuard::new(output.to_path_buf());
    let src = probe::probe_file(input)?;
    let audio_codec = src
        .streams
        .iter()
        .find(|s| s.kind == "audio")
        .map(|s| s.codec.clone());
    match audio_codec.as_deref() {
        None => {
            reencode_inner(input, output, format, crf, range, AudioMode::None)?;
        }
        Some(c) if audio_ok(format, c) => {
            reencode_inner(input, output, format, crf, range, AudioMode::Copy)?;
        }
        Some(_) => {
            let (afmt, aext) = audio_target(format);
            let vtmp = TempGuard::new(scratch_path(scratch, "v", format.extension()));
            let atmp = TempGuard::new(scratch_path(scratch, "a", aext));
            reencode_inner(input, vtmp.path(), format, crf, range, AudioMode::None)?;
            transcode::transcode_audio(input, atmp.path(), afmt, Quality::Best, range)?;
            mux_copy(vtmp.path(), atmp.path(), output, format)?;
        }
    }
    let report = final_report(output, format, started)?;
    guard.disarm();
    Ok(report)
}

/// Deliver a downloaded video as `format`: remux only when nothing was cut and
/// every codec already plays natively; otherwise re-encode (frame-accurate).
pub fn deliver_video(
    input: &Path,
    output: &Path,
    format: Format,
    range: Option<TimeRange>,
    scratch: &Path,
) -> Result<MediaReport> {
    let src = probe::probe_file(input)?;
    if range.is_none() && codecs_fit(format, &src) {
        return transcode::copy_segment(input, output, format, None);
    }
    reencode_av(input, output, format, None, range, scratch)
}

fn concat_video_only(
    inputs: &[PathBuf],
    output: &Path,
    format: Format,
    crf: Option<u32>,
) -> Result<()> {
    probe::init();
    // The first input sets frame size and rate; the rest are scaled and retimed to it.
    let (ew, eh, fps, first_scaler) = {
        let ictx = format::input(&inputs[0])
            .with_context(|| format!("cannot open {}", inputs[0].display()))?;
        let vs = ictx
            .streams()
            .best(media::Type::Video)
            .context("the first input carries no video stream")?;
        let dec = codec::context::Context::from_parameters(vs.parameters())
            .context("video stream has bad parameters")?
            .decoder()
            .video()
            .context("cannot open the video decoder")?;
        let (ew, eh) = (dec.width() & !1, dec.height() & !1);
        let scaler = scaling::Context::get(
            dec.format(),
            dec.width(),
            dec.height(),
            Pixel::YUV420P,
            ew,
            eh,
            scaling::Flags::BILINEAR,
        )
        .context("cannot build the scaler")?;
        (ew, eh, stream_fps(&vs), scaler)
    };

    let mut octx = format::output_as(output, format.muxer())
        .with_context(|| format!("cannot create {}", output.display()))?;
    let (venc, vout, enc_tb) = open_encoder(&mut octx, format, crf, ew, eh, fps)?;
    octx.write_header()
        .context("cannot write the container header")?;
    let vtb_out = octx
        .stream(vout)
        .context("video stream missing")?
        .time_base();

    let mut vo = VideoOut {
        venc,
        scaler: first_scaler,
        octx,
        vout,
        vtb_out,
        enc_tb,
        fps: f64::from(fps.numerator()) / f64::from(fps.denominator()),
        start: 0.0,
        end: None,
        base: 0,
        last_pts: -1,
        wrote: false,
    };

    let cancel = current_cancel();
    for (n, input) in inputs.iter().enumerate() {
        let mut ictx =
            format::input(input).with_context(|| format!("cannot open {}", input.display()))?;
        let (vidx, vtb, mut decoder, first) = {
            let vs = ictx
                .streams()
                .best(media::Type::Video)
                .with_context(|| format!("{} carries no video stream", input.display()))?;
            let dec = codec::context::Context::from_parameters(vs.parameters())
                .context("video stream has bad parameters")?
                .decoder()
                .video()
                .context("cannot open the video decoder")?;
            let st = vs.start_time();
            let first = if st == i64::MIN {
                0.0
            } else {
                seconds(st, vs.time_base()).max(0.0)
            };
            (vs.index(), vs.time_base(), dec, first)
        };
        vo.scaler = scaling::Context::get(
            decoder.format(),
            decoder.width(),
            decoder.height(),
            Pixel::YUV420P,
            ew,
            eh,
            scaling::Flags::BILINEAR,
        )
        .context("cannot build the scaler")?;
        vo.start = first;
        vo.base = if n == 0 { 0 } else { vo.last_pts + 1 };

        let mut decoded = frame::Video::empty();
        for (stream, pkt) in ictx.packets() {
            if cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
                bail!("operation cancelled");
            }
            if stream.index() != vidx {
                continue;
            }
            decoder.send_packet(&pkt).context("decode send failed")?;
            while decoder.receive_frame(&mut decoded).is_ok() {
                vo.push(&decoded, vtb)?;
            }
        }
        decoder.send_packet(&packet::Packet::empty()).ok();
        while decoder.receive_frame(&mut decoded).is_ok() {
            vo.push(&decoded, vtb)?;
        }
    }

    vo.venc.send_eof().ok();
    vo.drain()?;
    vo.octx
        .write_trailer()
        .context("cannot finalize the container")?;
    if !vo.wrote {
        bail!("the inputs produced no video");
    }
    Ok(())
}

/// Join video files: frame size and rate follow the first input; audio is joined
/// with the audio engine (common rate, stereo if any input is stereo).
pub fn concat_video(
    inputs: &[PathBuf],
    output: &Path,
    format: Format,
    crf: Option<u32>,
    scratch: &Path,
) -> Result<MediaReport> {
    let started = Instant::now();
    let guard = TempGuard::new(output.to_path_buf());

    let mut audio = Vec::with_capacity(inputs.len());
    for path in inputs {
        let r = probe::probe_file(path)?;
        if !r.streams.iter().any(|s| s.kind == "video") {
            bail!("{} has no video stream", path.display());
        }
        audio.push(r.streams.iter().any(|s| s.kind == "audio"));
    }
    let all = audio.iter().all(|&a| a);
    if !all && audio.iter().any(|&a| a) {
        bail!("some inputs carry audio and some do not; a join needs all or none");
    }

    if all {
        let (afmt, aext) = audio_target(format);
        let vtmp = TempGuard::new(scratch_path(scratch, "v", format.extension()));
        let atmp = TempGuard::new(scratch_path(scratch, "a", aext));
        concat_video_only(inputs, vtmp.path(), format, crf)?;
        transcode::concat_audio(inputs, atmp.path(), afmt, Quality::Best, 0)?;
        mux_copy(vtmp.path(), atmp.path(), output, format)?;
    } else {
        concat_video_only(inputs, output, format, crf)?;
    }
    let report = final_report(output, format, started)?;
    guard.disarm();
    Ok(report)
}
