//! Integration tests: the runs that were previously done by hand.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use downloader_mcp::domain::spec::{Format, Quality};
use downloader_mcp::domain::time::TimeRange;
use downloader_mcp::infra::{probe, transcode};

const AUDIO: [Format; 5] = [
    Format::Mp3,
    Format::Wav,
    Format::Flac,
    Format::M4a,
    Format::Opus,
];

fn write_sine_wav(path: &Path, secs: u32, channels: u16) {
    let rate = 44_100u32;
    let mut data = Vec::new();
    for i in 0..rate * secs {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 12_000.0) as i16;
        for _ in 0..channels {
            data.extend_from_slice(&s.to_le_bytes());
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    std::fs::write(path, out).unwrap();
}

fn available(format: Format) -> bool {
    probe::init();
    ffmpeg_next::codec::encoder::find_by_name(format.audio_codec()).is_some()
}

#[test]
fn full_and_trimmed_durations_for_every_format() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.wav");
    write_sine_wav(&src, 3, 1);
    for format in AUDIO {
        if !available(format) {
            eprintln!("skip {format:?}: encoder missing");
            continue;
        }
        let ext = format.extension();
        let full = dir.path().join(format!("full.{ext}"));
        let r = transcode::transcode_audio(&src, &full, format, Quality::Best, None).unwrap();
        assert!(
            (r.duration_s - 3.0).abs() < 0.15,
            "{format:?} full: {}",
            r.duration_s
        );

        let cut = dir.path().join(format!("cut.{ext}"));
        let range = TimeRange {
            start: Duration::from_secs(1),
            end: Some(Duration::from_secs(2)),
        };
        let r = transcode::transcode_audio(&src, &cut, format, Quality::Best, Some(range)).unwrap();
        assert!(
            (r.duration_s - 1.0).abs() < 0.15,
            "{format:?} cut: {}",
            r.duration_s
        );
    }
}

#[test]
fn concat_keeps_stereo_and_sums_durations() {
    let dir = tempfile::tempdir().unwrap();
    let (mono, stereo) = (dir.path().join("m.wav"), dir.path().join("s.wav"));
    write_sine_wav(&mono, 2, 1);
    write_sine_wav(&stereo, 2, 2);
    let out = dir.path().join("joined.flac");
    let r = transcode::concat_audio(&[mono, stereo], &out, Format::Flac, Quality::Best, 0).unwrap();
    assert!((r.duration_s - 4.0).abs() < 0.15, "{}", r.duration_s);
    let probed = probe::probe_file(&out).unwrap();
    assert_eq!(probed.streams[0].channels, Some(2));
}

#[test]
fn cancelled_job_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.wav");
    write_sine_wav(&src, 2, 1);
    let out = dir.path().join("out.flac");
    let flag = Arc::new(AtomicBool::new(true));
    let result = transcode::with_cancel(flag, || {
        transcode::transcode_audio(&src, &out, Format::Flac, Quality::Best, None)
    });
    assert!(result.is_err());
    assert!(!out.exists());
}

#[test]
fn convert_to_22050_mono() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.wav");
    write_sine_wav(&src, 2, 2);
    let out = dir.path().join("o.wav");
    transcode::transcode_audio_with(
        &src,
        &out,
        Format::Wav,
        Quality::Best,
        None,
        Some(22_050),
        Some(1),
    )
    .unwrap();
    let s = probe::probe_file(&out).unwrap().streams.remove(0);
    assert_eq!((s.sample_rate, s.channels), (Some(22_050), Some(1)));
}

#[test]
fn crossfade_shortens_by_the_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    write_sine_wav(&a, 10, 1);
    write_sine_wav(&b, 10, 1);
    let out = dir.path().join("x.wav");
    let r = transcode::concat_audio(&[a, b], &out, Format::Wav, Quality::Best, 1000).unwrap();
    assert!((r.duration_s - 19.0).abs() < 0.05, "{}", r.duration_s);
}

#[test]
fn normalize_hits_target_and_respects_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in.wav");
    write_sine_wav(&src, 5, 1);

    let out = dir.path().join("n.wav");
    let r =
        transcode::normalize_audio(&src, &out, Format::Wav, Quality::Best, -23.0, -1.0).unwrap();
    assert!(!r.limited_by_peak);
    let after = transcode::measure_loudness(&out).unwrap();
    assert!(
        (after.integrated_lufs + 23.0).abs() < 0.3,
        "{}",
        after.integrated_lufs
    );

    // Loud target on a sine: gain must be capped by the peak ceiling.
    let out2 = dir.path().join("n2.wav");
    let r =
        transcode::normalize_audio(&src, &out2, Format::Wav, Quality::Best, -3.0, -1.0).unwrap();
    assert!(r.limited_by_peak);
    let after = transcode::measure_loudness(&out2).unwrap();
    assert!(after.true_peak_db <= -0.7, "{}", after.true_peak_db);
}
