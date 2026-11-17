//! Debug: what the decoder reports vs what the frames carry.
//! `cargo run --example frame_debug -- <path>`

use ffmpeg_next::{codec, format, frame, media};

fn main() -> anyhow::Result<()> {
    ffmpeg_next::init().ok();
    let path = std::env::args().nth(1).expect("usage: frame_debug <path>");
    let mut ictx = format::input(&path)?;

    let (index, mut decoder) = {
        let stream = ictx.streams().best(media::Type::Audio).unwrap();
        let index = stream.index();
        let decoder = codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .audio()?;
        (index, decoder)
    };

    println!(
        "decoder: format={:?} layout={:?} (bits {}) rate={} channels={}",
        decoder.format(),
        decoder.channel_layout(),
        decoder.channel_layout().bits(),
        decoder.rate(),
        decoder.channels()
    );

    let mut decoded = frame::Audio::empty();
    let mut shown = 0;
    for (stream, packet) in ictx.packets() {
        if stream.index() != index {
            continue;
        }
        decoder.send_packet(&packet)?;
        while decoder.receive_frame(&mut decoded).is_ok() {
            println!(
                "frame:   format={:?} layout={:?} (bits {}) rate={} samples={}",
                decoded.format(),
                decoded.channel_layout(),
                decoded.channel_layout().bits(),
                decoded.rate(),
                decoded.samples()
            );
            shown += 1;
            if shown >= 2 {
                return Ok(());
            }
        }
    }
    Ok(())
}
