//! Voice messages: recording them, and writing them the way an iPhone does,
//! as 24 kHz Opus in Apple's CAF container.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// The system's default devices.
pub const MICROPHONE: &str = if cfg!(windows) { "wasapi2src" } else { "pulsesrc" };
#[cfg_attr(not(feature = "rustpush"), allow(dead_code))]
pub const SPEAKER: &str = if cfg!(windows) { "wasapi2sink" } else { "pulsesink" };

pub const RATE: usize = 24_000;
/// Samples in one Opus packet: 20 ms.
const FRAME: usize = RATE / 50;

/// What a voice message is sent as. An ordinary attached sound file never gets
/// this type, so it also tells the two apart when sending.
pub const MIME: &str = "audio/x-caf";
pub const NAME: &str = "Audio Message.caf";

fn make(name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(name).build().with_context(|| format!("GStreamer's {name} is missing"))
}

fn caps() -> gst::Caps {
    gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("rate", RATE as i32)
        .field("channels", 1i32)
        .field("layout", "interleaved")
        .build()
}

/// The microphone, recording from the moment it's made until it's dropped.
pub struct Recorder {
    pipeline: gst::Pipeline,
    samples: Arc<Mutex<Vec<i16>>>,
}

impl Recorder {
    pub fn start(source: &str) -> Result<Self> {
        crate::video::ensure_gst_init();
        let samples: Arc<Mutex<Vec<i16>>> = Arc::default();
        let into = Arc::clone(&samples);
        let sink = gst_app::AppSink::builder()
            .caps(&caps())
            .sync(false)
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                            into.lock().unwrap().extend(map.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            )
            .build();
        let source = make(source)?;
        // The stand-in for a microphone in tests would run ahead of the clock.
        if source.find_property("is-live").is_some() {
            source.set_property("is-live", true);
        }
        let pipeline = gst::Pipeline::new();
        let chain = [source, make("queue")?, make("audioconvert")?, make("audioresample")?, sink.upcast()];
        pipeline.add_many(&chain)?;
        gst::Element::link_many(&chain)?;
        let recorder = Self { pipeline, samples };
        recorder.pipeline.set_state(gst::State::Playing).context("the microphone can't be opened")?;
        Ok(recorder)
    }

    pub fn seconds(&self) -> f64 {
        self.samples.lock().unwrap().len() as f64 / RATE as f64
    }

    /// How loud the last tenth of a second was, 0 to 1.
    pub fn level(&self) -> f64 {
        let samples = self.samples.lock().unwrap();
        let last = &samples[samples.len().saturating_sub(RATE / 10)..];
        let peak = last.iter().map(|s| i32::from(*s).abs()).max().unwrap_or(0);
        (f64::from(peak) / 32768.0).sqrt()
    }

    /// What went wrong with the microphone, if anything did.
    pub fn problem(&self) -> Option<String> {
        let message = self.pipeline.bus()?.pop_filtered(&[gst::MessageType::Error])?;
        match message.view() {
            gst::MessageView::Error(e) => Some(e.error().to_string()),
            _ => None,
        }
    }

    pub fn finish(self) -> Vec<i16> {
        let _ = self.pipeline.set_state(gst::State::Null);
        std::mem::take(&mut *self.samples.lock().unwrap())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Write samples at [`RATE`] as a voice message only the user can read.
pub fn save(samples: &[i16], to: &Path) -> Result<()> {
    use std::io::Write;
    use crate::private_fs::Private;
    let file = caf(&encode(samples)?);
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).private().open(to)?.write_all(&file)?;
    Ok(())
}

/// One Opus packet per 20 ms.
fn encode(samples: &[i16]) -> Result<Vec<Vec<u8>>> {
    crate::video::ensure_gst_init();
    let src = gst_app::AppSrc::builder().caps(&caps()).format(gst::Format::Time).build();
    let opus = make("opusenc")?;
    opus.set_property("bitrate", 32_000i32);
    opus.set_property_from_str("audio-type", "voice");
    opus.set_property_from_str("frame-size", "20");
    let sink = gst_app::AppSink::builder().sync(false).build();
    let pipeline = gst::Pipeline::new();
    let chain = [src.clone().upcast(), opus, sink.clone().upcast()];
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;
    let whole = samples.len().next_multiple_of(FRAME);
    let bytes: Vec<u8> = samples.iter().copied().chain(std::iter::repeat(0)).take(whole).flat_map(i16::to_le_bytes).collect();
    let mut buffer = gst::Buffer::from_slice(bytes);
    if let Some(b) = buffer.get_mut() {
        b.set_pts(gst::ClockTime::ZERO);
    }
    pipeline.set_state(gst::State::Playing)?;
    let result = (|| {
        src.push_buffer(buffer).ok().context("could not queue the sound")?;
        src.end_of_stream().ok().context("could not finish the sound")?;
        let mut packets = Vec::new();
        while let Ok(sample) = sink.pull_sample() {
            let map = sample.buffer().and_then(|b| b.map_readable().ok()).context("no sound came out")?;
            packets.push(map.to_vec());
        }
        anyhow::ensure!(!packets.is_empty(), "nothing was recorded");
        Ok(packets)
    })();
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// Byte for byte the layout of the iPhone's own voice messages.
fn caf(packets: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"caff\0\x01\0\0".to_vec();
    let mut chunk = |kind: &[u8; 4], body: &[u8]| {
        out.extend(kind);
        out.extend((body.len() as i64).to_be_bytes());
        out.extend(body);
    };
    let mut desc = (RATE as f64).to_be_bytes().to_vec();
    desc.extend(b"opus");
    // Flags, bytes per packet (it varies), samples per packet, channels, bits.
    for n in [0u32, 0, FRAME as u32, 1, 0] {
        desc.extend(n.to_be_bytes());
    }
    chunk(b"desc", &desc);
    let mut data = vec![0u8; 4]; // edit count
    data.extend(packets.iter().flatten());
    chunk(b"data", &data);
    let mut table = (packets.len() as i64).to_be_bytes().to_vec();
    table.extend(((packets.len() * FRAME) as i64).to_be_bytes());
    table.extend([0u8; 8]); // samples to skip at the start and the end
    for p in packets {
        // Seven bits at a time, highest first; all but the last are marked.
        let n = p.len();
        for shift in [14, 7] {
            if n >> shift > 0 {
                table.push((n >> shift & 0x7f) as u8 | 0x80);
            }
        }
        table.push((n & 0x7f) as u8);
    }
    chunk(b"pakt", &table);
    out
}

/// How long a CAF file plays, read from its header.
pub fn caf_seconds(path: &Path) -> Option<f64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head).ok()?;
    if &head[..4] != b"caff" {
        return None;
    }
    let mut rate = 0f64;
    loop {
        let mut h = [0u8; 12];
        file.read_exact(&mut h).ok()?;
        let size = i64::from_be_bytes(h[4..].try_into().ok()?);
        let mut start = [0u8; 16];
        match &h[..4] {
            b"desc" => {
                file.read_exact(&mut start).ok()?;
                rate = f64::from_be_bytes(start[..8].try_into().ok()?);
                file.seek(SeekFrom::Current(size - 16)).ok()?;
            }
            b"pakt" => {
                file.read_exact(&mut start).ok()?;
                let samples = i64::from_be_bytes(start[8..].try_into().ok()?);
                return (rate > 0.0 && samples > 0).then(|| samples as f64 / rate);
            }
            // A size of -1 means up to the end of the file.
            _ if size < 0 => return None,
            _ => {
                file.seek(SeekFrom::Current(size)).ok()?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_voice_message_reads_back() {
        let tone: Vec<i16> =
            (0..RATE * 2 + 7).map(|i| ((i as f64 * 440.0 * std::f64::consts::TAU / RATE as f64).sin() * 9000.0) as i16).collect();
        let dir = std::env::temp_dir().join(format!("bubbles-voice-{}", glib::uuid_string_random()));
        let path = dir.join("a.caf");
        save(&tone, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // The first bytes of a real one, up to the length of the sound.
        assert_eq!(&bytes[..12], b"caff\0\x01\0\0desc");
        assert_eq!(&bytes[20..52], b"\x40\xd7\x70\0\0\0\0\0opus\0\0\0\0\0\0\0\0\0\0\x01\xe0\0\0\0\x01\0\0\0\0");
        let seconds = caf_seconds(&path).unwrap();
        assert!((2.0..2.1).contains(&seconds), "{seconds}");
        // Somebody else's reader agrees.
        let raw = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "s16le", "-ar", "24000", "-"])
            .output()
            .unwrap();
        assert!(raw.status.success() && raw.stderr.is_empty(), "{}", String::from_utf8_lossy(&raw.stderr));
        let heard: Vec<i16> = raw.stdout.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        assert!((heard.len() as i64 - tone.len() as i64).abs() < 1500, "{}", heard.len());
        let crossings = heard[RATE / 2..RATE * 3 / 2].windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        assert!((435..445).contains(&crossings), "440 Hz came back as {crossings}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recording_takes_in_sound() {
        let r = Recorder::start("audiotestsrc").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(r.level() > 0.3 && r.problem().is_none());
        assert!(r.finish().len() > RATE / 10);
    }
}
