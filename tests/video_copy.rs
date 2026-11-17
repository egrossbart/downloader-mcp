//! Video path: stream copy with keyframe rollback, and container remux.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use downloader_mcp::domain::spec::Format;
use downloader_mcp::domain::time::TimeRange;
use downloader_mcp::infra::{probe, transcode};

/// 10 s, 25 fps, keyframe every 2 s, AAC audio. None when ffmpeg/libx264 is unavailable.
fn fixture(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("fx.mp4");
    let ok = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "10",
            "-c:v",
            "libx264",
            "-g",
            "50",
            "-keyint_min",
            "50",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&out)
        .status()
        .ok()?
        .success();
    ok.then_some(out)
}

fn first_video_packet(path: &Path) -> (bool, f64) {
    probe::init();
    let mut ictx = ffmpeg_next::format::input(path).unwrap();
    let idx = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .unwrap()
        .index();
    for (stream, packet) in ictx.packets() {
        if stream.index() == idx {
            let tb = stream.time_base();
            let ts = packet.pts().or(packet.dts()).unwrap();
            let t = ts as f64 * f64::from(tb.numerator()) / f64::from(tb.denominator());
            return (packet.is_key(), t);
        }
    }
    panic!("no video packet");
}

fn range(start: u64, end: Option<u64>) -> Option<TimeRange> {
    Some(TimeRange {
        start: Duration::from_secs(start),
        end: end.map(Duration::from_secs),
    })
}

#[test]
fn copy_rolls_back_to_previous_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = fixture(dir.path()) else {
        eprintln!("skip: no ffmpeg/libx264");
        return;
    };
    let out = dir.path().join("cut.mp4");
    // keyframes at 0,2,4,6,8: start=5 -> origin 4.0, end 8 -> ~4 s
    let r = transcode::copy_segment(&src, &out, Format::Mp4, range(5, Some(8))).unwrap();
    assert!((r.duration_s - 4.0).abs() < 0.35, "{}", r.duration_s);
    let (key, t) = first_video_packet(&out);
    assert!(key, "output must start on a keyframe");
    assert!(t.abs() < 0.1, "timestamps must be shifted to zero, got {t}");
}

#[test]
fn copy_tail_segment() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = fixture(dir.path()) else {
        return;
    };
    let out = dir.path().join("tail.mp4");
    let r = transcode::copy_segment(&src, &out, Format::Mp4, range(9, None)).unwrap(); // origin 8.0
    assert!((r.duration_s - 2.0).abs() < 0.35, "{}", r.duration_s);
}

#[test]
fn remux_mp4_mkv_mp4() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = fixture(dir.path()) else {
        return;
    };
    let mkv = dir.path().join("a.mkv");
    let back = dir.path().join("b.mp4");
    transcode::copy_segment(&src, &mkv, Format::Mkv, None).unwrap();
    let r = transcode::copy_segment(&mkv, &back, Format::Mp4, None).unwrap();
    assert!((r.duration_s - 10.0).abs() < 0.3, "{}", r.duration_s);
}

fn webm_fixture(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("src.webm");
    let ok = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "4",
            "-c:v",
            "libvpx-vp9",
            "-c:a",
            "libopus",
            "-shortest",
        ])
        .arg(&out)
        .status()
        .ok()?
        .success();
    ok.then_some(out)
}

#[test]
fn deliver_converts_vp9_opus_to_playable_mp4() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = webm_fixture(dir.path()) else {
        return;
    };
    probe::init();
    if ffmpeg_next::codec::encoder::find_by_name("libx264").is_none() {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let out = dir.path().join("o.mp4");
    let r =
        downloader_mcp::infra::video::deliver_video(&src, &out, Format::Mp4, None, scratch.path())
            .unwrap();
    assert_eq!(r.codec, "h264+aac");
    assert!((r.duration_s - 4.0).abs() < 0.2, "{}", r.duration_s);
    assert_eq!(
        std::fs::read_dir(scratch.path()).unwrap().count(),
        0,
        "scratch must be empty"
    );
}

#[test]
fn deliver_with_range_is_frame_accurate() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = fixture(dir.path()) else {
        return;
    };
    probe::init();
    if ffmpeg_next::codec::encoder::find_by_name("libx264").is_none() {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let out = dir.path().join("o.mp4");
    let r = downloader_mcp::infra::video::deliver_video(
        &src,
        &out,
        Format::Mp4,
        range(2, Some(5)),
        scratch.path(),
    )
    .unwrap();
    assert!((r.duration_s - 3.0).abs() < 0.06, "{}", r.duration_s);
}

fn clip(dir: &Path, name: &str, size: &str, secs: u32) -> Option<PathBuf> {
    let out = dir.join(name);
    let ok = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size={size}:rate=25"),
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            &secs.to_string(),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&out)
        .status()
        .ok()?
        .success();
    ok.then_some(out)
}

#[test]
fn video_join_follows_the_first_input() {
    let dir = tempfile::tempdir().unwrap();
    let (Some(a), Some(b)) = (
        clip(dir.path(), "a.mp4", "320x240", 3),
        clip(dir.path(), "b.mp4", "160x120", 2),
    ) else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let out = dir.path().join("j.mp4");
    let r = downloader_mcp::infra::video::concat_video(
        &[a, b],
        &out,
        Format::Mp4,
        None,
        scratch.path(),
    )
    .unwrap();
    assert!((r.duration_s - 5.0).abs() < 0.1, "{}", r.duration_s);
    let video = probe::probe_file(&out)
        .unwrap()
        .streams
        .into_iter()
        .find(|s| s.kind == "video")
        .unwrap();
    assert_eq!((video.width, video.height), (Some(320), Some(240)));
}

#[test]
fn reencode_is_frame_accurate() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = fixture(dir.path()) else {
        return;
    };
    probe::init();
    if ffmpeg_next::codec::encoder::find_by_name("libx264").is_none() {
        return;
    }
    let out = dir.path().join("re.mp4");
    let r = downloader_mcp::infra::video::reencode_video(
        &src,
        &out,
        Format::Mp4,
        None,
        range(5, Some(8)),
    )
    .unwrap();
    assert!((r.duration_s - 3.0).abs() < 0.2, "{}", r.duration_s);
    let (key, t) = first_video_packet(&out);
    assert!(key && t.abs() < 0.1, "key={key} t={t}");
}
