//! Call pictures: the camera, the HEVC encoders, and other people's video.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use super::make;
use rustpush::avconference::{AnnexB, VideoRotation};

/// Picture height worth sending at a bitrate, keeping the camera's shape.
pub fn height_for(bitrate: usize) -> i32 {
    match bitrate {
        0..=90_000 => 180,
        90_001..=250_000 => 270,
        250_001..=650_000 => 360,
        650_001..=1_500_000 => 540,
        _ => 720,
    }
}

/// `height_for` applied to a camera size: even sides, never enlarged.
pub fn send_size(camera: (i32, i32), bitrate: usize) -> (i32, i32) {
    let short = camera.0.min(camera.1).max(2);
    let target = height_for(bitrate).min(short);
    let scale = |side: i32| (side * target + short / 2) / short / 2 * 2;
    (scale(camera.0), scale(camera.1))
}

/// Frames travel between pipelines through queues that drop old ones: in a
/// call a late picture is worse than a missing one.
fn live_input(caps: &gst::Caps) -> gst_app::AppSrc {
    let src = gst_app::AppSrc::builder()
        .caps(caps)
        .format(gst::Format::Time)
        .is_live(true)
        .do_timestamp(true)
        .max_bytes(0)
        .build();
    src.set_property("max-buffers", 3u64);
    src.set_property_from_str("leaky-type", "downstream");
    src
}

/// A camera or screen feed handed to every running encoder.
#[derive(Default)]
pub struct Feed {
    encoders: Mutex<Vec<Arc<Encoder>>>,
    size: Mutex<Option<(i32, i32)>>,
}

impl Feed {
    pub fn set_encoders(&self, encoders: Vec<Arc<Encoder>>) {
        *self.encoders.lock().unwrap() = encoders;
    }

    /// Size of the pictures arriving, once known.
    pub fn size(&self) -> Option<(i32, i32)> {
        *self.size.lock().unwrap()
    }

    /// Whether any encoder stopped working and needs replacing.
    pub fn failed(&self) -> bool {
        self.encoders.lock().unwrap().iter().any(|e| e.failed())
    }

    pub fn request_keyframe(&self) {
        for e in self.encoders.lock().unwrap().iter() {
            e.request_keyframe();
        }
    }

    pub fn set_bitrate(&self, bits: usize) {
        for e in self.encoders.lock().unwrap().iter() {
            e.set_bitrate(bits);
        }
    }

    /// An element that passes the pictures it receives on to the encoders.
    pub fn sink(self: &Arc<Self>) -> gst::Element {
        let feed = Arc::clone(self);
        gst_app::AppSink::builder()
            .sync(false)
            .drop(true)
            .max_buffers(2)
            .caps(&gst::Caps::builder("video/x-raw").field("format", "I420").build())
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(info) =
                            sample.caps().and_then(|c| gst_video::VideoInfo::from_caps(c).ok())
                        {
                            *feed.size.lock().unwrap() =
                                Some((info.width() as i32, info.height() as i32));
                        }
                        for e in feed.encoders.lock().unwrap().iter() {
                            let _ = e.input.push_sample(&sample);
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            )
            .build()
            .upcast()
    }
}

/// One encoded picture: parameter sets when it is a keyframe, then slices,
/// all without start codes except in `config`.
pub struct Picture {
    pub config: Option<Vec<u8>>,
    pub slices: Vec<Vec<u8>>,
}

/// Sort an encoder's Annex B output into what a call sends.
pub fn split_picture(data: &[u8]) -> Picture {
    let mut config = Vec::new();
    let mut slices = Vec::new();
    for nal in AnnexB::new(data) {
        let Some(first) = nal.first() else { continue };
        match (first >> 1) & 0x3f {
            32..=34 => {
                config.extend_from_slice(&[0, 0, 0, 1]);
                config.extend_from_slice(nal);
            }
            0..=31 => slices.push(nal.to_vec()),
            _ => {} // delimiters and extra info
        }
    }
    let sets = AnnexB::new(&config).count();
    Picture { config: (sets >= 3).then_some(config), slices }
}

/// HEVC encoders by preference: the graphics chip, then the processor.
const ENCODERS: [&str; 2] = ["vah265enc", "x265enc"];

fn encoder_element(factory: &str) -> Result<gst::Element> {
    let e = make(factory)?;
    match factory {
        "vah265enc" => {
            e.set_property("b-frames", 0u32);
            e.set_property("ref-frames", 1u32);
            e.set_property("key-int-max", 1024u32);
            e.set_property("num-slices", 1u32);
            // The faster "target-usage" presets make Intel's driver fail at
            // random after the first picture, so the default is kept.
            e.set_property_from_str("rate-control", "cbr");
        }
        _ => {
            e.set_property_from_str("speed-preset", "ultrafast");
            e.set_property_from_str("tune", "zerolatency");
            e.set_property("key-int-max", 1024i32);
            // Parameter sets come with every keyframe, as the peer needs them.
            e.set_property_from_str("option-string", "repeat-headers=1:bframes=0:slices=1");
        }
    }
    Ok(e)
}

/// The first error on a pipeline since the last look, if any.
fn failure(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus()?;
    let mut found = None;
    while let Some(message) = bus.pop() {
        if let gst::MessageView::Error(e) = message.view() {
            found.get_or_insert_with(|| e.error().to_string());
        }
    }
    found
}

/// Cleared when the graphics chip turns out not to work, so it isn't retried.
static CHIP_WORKS: AtomicBool = AtomicBool::new(true);

/// Encodes one size of the camera's picture.
pub struct Encoder {
    pipeline: gst::Pipeline,
    input: gst_app::AppSrc,
    encoder: gst::Element,
    last_keyframe: Mutex<Option<Instant>>,
}

impl Encoder {
    /// Try the graphics chip first and fall back to the processor.
    pub fn new(
        size: (i32, i32),
        bits: usize,
        on_picture: impl Fn(Picture) + Send + Sync + 'static,
    ) -> Result<Arc<Self>> {
        let on_picture = Arc::new(on_picture);
        let mut problem = None;
        for factory in ENCODERS {
            if factory == ENCODERS[0] && !CHIP_WORKS.load(Ordering::Relaxed) {
                continue;
            }
            let out = Arc::clone(&on_picture);
            match Self::with(factory, size, bits, move |p| out(p)) {
                Ok(e) => {
                    log::info!("calls: encoding {}x{} with {factory}", size.0, size.1);
                    return Ok(e);
                }
                Err(e) => {
                    log::warn!("calls: {factory} can't be used: {e:#}");
                    if factory == ENCODERS[0] {
                        CHIP_WORKS.store(false, Ordering::Relaxed);
                    }
                    problem = Some(e);
                }
            }
        }
        Err(problem.context("no HEVC encoder")?)
    }

    fn with(
        factory: &str,
        size: (i32, i32),
        bits: usize,
        on_picture: impl Fn(Picture) + Send + 'static,
    ) -> Result<Arc<Self>> {
        let pipeline = gst::Pipeline::new();
        let input = live_input(&gst::Caps::builder("video/x-raw").field("format", "I420").build());
        let encoder = encoder_element(factory)?;
        let filter = make("capsfilter")?;
        filter.set_property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", if factory == "x265enc" { "I420" } else { "NV12" })
                .field("width", size.0)
                .field("height", size.1)
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                .build(),
        );
        let profile = make("capsfilter")?;
        profile.set_property("caps", gst::Caps::builder("video/x-h265").field("profile", "main").build());
        let parse = make("h265parse")?;
        parse.set_property("config-interval", -1i32);
        let out = gst_app::AppSink::builder()
            .sync(false)
            .caps(
                &gst::Caps::builder("video/x-h265")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            )
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                            let picture = split_picture(&map);
                            if !picture.slices.is_empty() {
                                on_picture(picture);
                            }
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            )
            .build();
        let chain = [
            input.clone().upcast(),
            make("videoconvert")?,
            make("videoscale")?,
            filter,
            encoder.clone(),
            profile,
            parse,
            out.upcast(),
        ];
        pipeline.add_many(&chain)?;
        gst::Element::link_many(&chain)?;
        let encoder = Arc::new(Self { pipeline, input, encoder, last_keyframe: Mutex::new(None) });
        encoder.set_bitrate(bits);
        // Opening the device happens here, so a broken one is found now.
        encoder
            .pipeline
            .set_state(gst::State::Ready)
            .and_then(|_| encoder.pipeline.set_state(gst::State::Playing))
            .context("cannot start")?;
        Ok(encoder)
    }

    /// Whether this encoder has given up. The next one made then avoids the
    /// graphics chip.
    pub fn failed(&self) -> bool {
        let Some(error) = failure(&self.pipeline) else { return false };
        log::warn!("calls: the video encoder stopped: {error}");
        CHIP_WORKS.store(false, Ordering::Relaxed);
        true
    }

    pub fn set_bitrate(&self, bits: usize) {
        self.encoder.set_property("bitrate", (bits / 1000).max(10) as u32);
    }

    /// Ask for a picture that can be decoded on its own. Requests in quick
    /// succession get one answer.
    pub fn request_keyframe(&self) {
        let mut last = self.last_keyframe.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        *last = Some(Instant::now());
        if let Some(pad) = self.encoder.static_pad("src") {
            pad.send_event(gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build());
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Which way to turn a received picture so it is upright.
fn flip(rotation: VideoRotation, mirrored: bool) -> &'static str {
    match (rotation, mirrored) {
        (VideoRotation::NoRotation, false) => "identity",
        (VideoRotation::Rotate90Deg, false) => "90r",
        (VideoRotation::Rotate180Deg, false) => "180",
        (VideoRotation::RotateMinus90Deg, false) => "90l",
        (VideoRotation::NoRotation, true) => "horiz",
        (VideoRotation::Rotate90Deg, true) => "ul-lr",
        (VideoRotation::Rotate180Deg, true) => "vert",
        (VideoRotation::RotateMinus90Deg, true) => "ur-ll",
    }
}

fn is_keyframe(annex_b: &[u8], h264: bool) -> bool {
    AnnexB::new(annex_b).any(|nal| match nal.first() {
        Some(b) if h264 => b & 0x1f == 5,
        Some(b) => (16..=23).contains(&((b >> 1) & 0x3f)),
        None => false,
    })
}

/// Shows one incoming video stream.
pub struct Screen {
    pipeline: gst::Pipeline,
    input: gst_app::AppSrc,
    turn: gst::Element,
    h264: bool,
    state: Mutex<ScreenState>,
    /// Pictures put on screen so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub shown: Arc<AtomicU64>,
}

#[derive(Default)]
struct ScreenState {
    config: Vec<u8>,
    synced: bool,
    turn: Option<&'static str>,
}

impl Screen {
    pub fn new(sink: gst::Element, h264: bool) -> Result<Self> {
        let codec = if h264 { "h264" } else { "h265" };
        let decoders: [&str; 2] =
            if h264 { ["avdec_h264", "openh264dec"] } else { ["avdec_h265", "vah265dec"] };
        let decoder = decoders
            .iter()
            .find_map(|d| make(d).ok())
            .with_context(|| format!("no {codec} decoder; install gst-libav"))?;
        let pipeline = gst::Pipeline::new();
        let input = live_input(
            &gst::Caps::builder(format!("video/x-{codec}"))
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .build(),
        );
        // Dropping coded pictures breaks the ones after them, so allow more
        // to wait here than for raw ones.
        input.set_property("max-buffers", 60u64);
        let turn = make("videoflip")?;
        // Show pictures as they come; there is no clock to line up with.
        sink.set_property("sync", false);
        let chain = [
            input.clone().upcast(),
            make(&format!("{codec}parse"))?,
            decoder,
            make("videoconvert")?,
            turn.clone(),
            make("videoconvert")?,
            sink,
        ];
        pipeline.add_many(&chain)?;
        gst::Element::link_many(&chain)?;
        let shown = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&shown);
        if let Some(pad) = turn.static_pad("src") {
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self { pipeline, input, turn, h264, state: Mutex::default(), shown })
    }

    /// Whether the decoder gave up, so this screen needs replacing.
    pub fn failed(&self) -> bool {
        let error = failure(&self.pipeline);
        if let Some(e) = &error {
            log::warn!("calls: incoming video stopped: {e}");
        }
        error.is_some()
    }

    pub fn is_h264(&self) -> bool {
        self.h264
    }

    pub fn configure(&self, annex_b: Vec<u8>) {
        self.state.lock().unwrap().config = annex_b;
    }

    /// Hand over one coded picture. Returns false when a keyframe is needed
    /// before anything can be shown again.
    pub fn picture(&self, annex_b: &[u8], lost: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        let key = is_keyframe(annex_b, self.h264);
        if key {
            state.synced = true;
        } else if !state.synced {
            return false;
        }
        let mut data = if key { state.config.clone() } else { Vec::new() };
        data.extend_from_slice(annex_b);
        let _ = self.input.push_buffer(gst::Buffer::from_slice(data));
        // After a loss the picture is shown damaged until the next keyframe.
        key || !lost
    }

    pub fn orient(&self, rotation: VideoRotation, mirrored: bool) {
        let turn = flip(rotation, mirrored);
        let mut state = self.state.lock().unwrap();
        if state.turn != Some(turn) {
            state.turn = Some(turn);
            self.turn.set_property_from_str("video-direction", turn);
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// A running camera (or screen capture) with its self-view.
pub struct Capture {
    pipeline: gst::Pipeline,
}

impl Capture {
    /// `source` is the elements up to raw or JPEG pictures, already in order.
    pub fn start(source: Vec<gst::Element>, view: Option<gst::Element>, feed: &Arc<Feed>) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let queue = || -> Result<gst::Element> {
            let q = make("queue")?;
            q.set_property_from_str("leaky", "downstream");
            q.set_property("max-size-buffers", 2u32);
            Ok(q)
        };
        let colour = make("capsfilter")?;
        colour.set_property("caps", gst::Caps::builder("video/x-raw").field("format", "I420").build());
        let tee = make("tee")?;
        let mut chain = source;
        chain.extend([make("videoconvert")?, colour, tee.clone()]);
        pipeline.add_many(&chain)?;
        gst::Element::link_many(&chain)?;
        let mut branches = vec![vec![queue()?, feed.sink()]];
        if let Some(view) = view {
            // People expect to see themselves as in a mirror.
            let mirror = make("videoflip")?;
            mirror.set_property_from_str("video-direction", "horiz");
            branches.push(vec![queue()?, mirror, make("videoconvert")?, view]);
        }
        for branch in branches {
            pipeline.add_many(&branch)?;
            gst::Element::link_many(&branch)?;
            tee.link(&branch[0])?;
        }
        let capture = Self { pipeline };
        capture.pipeline.set_state(gst::State::Playing)?;
        Ok(capture)
    }

    pub fn bus(&self) -> Option<gst::Bus> {
        self.pipeline.bus()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// A camera seen as the other side of a call would: coded, then decoded.
pub struct Loopback {
    feed: Arc<Feed>,
    encoder: Arc<Encoder>,
    screen: Arc<Screen>,
}

impl Loopback {
    /// Enough for a sharp picture on an ordinary connection.
    const BITRATE: usize = 1_000_000;

    pub fn new(sink: gst::Element, camera: (i32, i32)) -> Result<Self> {
        let screen = Arc::new(Screen::new(sink, false)?);
        let show = Arc::clone(&screen);
        let encoder = Encoder::new(send_size(camera, Self::BITRATE), Self::BITRATE, move |p| {
            if let Some(config) = p.config {
                show.configure(config);
            }
            let data: Vec<u8> = p.slices.iter().flat_map(|s| [&[0, 0, 0, 1][..], s].concat()).collect();
            show.picture(&data, false);
        })?;
        let feed = Arc::new(Feed::default());
        feed.set_encoders(vec![Arc::clone(&encoder)]);
        Ok(Self { feed, encoder, screen })
    }

    /// Where the camera's pictures go in.
    pub fn sink(&self) -> gst::Element {
        self.feed.sink()
    }

    pub fn failed(&self) -> bool {
        self.encoder.failed() || self.screen.failed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_follow_the_bitrate_and_the_camera() {
        assert_eq!(send_size((1920, 1080), 3_000_000), (1280, 720));
        assert_eq!(send_size((1920, 1080), 1_000_000), (960, 540));
        assert_eq!(send_size((640, 480), 3_000_000), (640, 480));
        assert_eq!(send_size((1920, 1080), 20_000), (320, 180));
        let (w, h) = send_size((1366, 768), 300_000);
        assert!(w % 2 == 0 && h == 360);
    }

    #[test]
    fn coded_pictures_are_sorted() {
        let nal = |kind: u8, body: u8| [&[0, 0, 0, 1, kind << 1, 1][..], &[body; 4]].concat();
        let key = [nal(35, 9), nal(32, 1), nal(33, 2), nal(34, 3), nal(39, 8), nal(19, 4)].concat();
        let picture = split_picture(&key);
        assert_eq!(picture.config.unwrap(), [nal(32, 1), nal(33, 2), nal(34, 3)].concat());
        assert_eq!(picture.slices, vec![[&[38, 1][..], &[4; 4]].concat()]);
        assert!(is_keyframe(&key, false));
        let delta = split_picture(&nal(1, 5));
        assert!(delta.config.is_none() && delta.slices.len() == 1);
        assert!(!is_keyframe(&nal(1, 5), false));
    }

    /// A test picture through capture, encoder and decoder, as in a call.
    fn round_trip(factory: &str) -> Option<()> {
        gst::init().unwrap();
        make(factory).ok()?;
        let source = make("videotestsrc").unwrap();
        source.set_property("is-live", true);
        let size = make("capsfilter").unwrap();
        size.set_property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", 1280i32)
                .field("height", 720i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        );
        let screen = Arc::new(Screen::new(make("fakesink").unwrap(), false).unwrap());
        screen.orient(VideoRotation::Rotate90Deg, false);
        let keys = Arc::new(AtomicU64::new(0));
        let (show, count) = (Arc::clone(&screen), Arc::clone(&keys));
        let encoder = Encoder::with(factory, (640, 360), 400_000, move |p| {
            if let Some(config) = p.config {
                count.fetch_add(1, Ordering::Relaxed);
                show.configure(config);
            }
            let data: Vec<u8> = p.slices.iter().flat_map(|s| [&[0, 0, 0, 1][..], s].concat()).collect();
            show.picture(&data, false);
        })
        .ok()?;
        let feed = Arc::new(Feed::default());
        feed.set_encoders(vec![Arc::clone(&encoder)]);
        let capture = Capture::start(vec![source, size], None, &feed).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let before = keys.load(Ordering::Relaxed);
        feed.set_bitrate(200_000);
        feed.request_keyframe();
        std::thread::sleep(Duration::from_millis(1000));
        drop(capture);
        assert_eq!(feed.size(), Some((1280, 720)));
        assert!(before >= 1, "{factory}: starts with a keyframe");
        assert!(keys.load(Ordering::Relaxed) > before, "{factory}: answers a keyframe request");
        let shown = screen.shown.load(Ordering::Relaxed);
        assert!(!encoder.failed(), "{factory}: kept working");
        assert!(shown > 30, "{factory}: only {shown} pictures shown in 2.5 s");
        Some(())
    }

    #[test]
    fn video_survives_the_processor_encoder() {
        round_trip("x265enc").expect("x265enc works");
    }

    #[test]
    fn video_survives_the_graphics_chip_encoder() {
        if round_trip("vah265enc").is_none() {
            eprintln!("no working vah265enc here; skipped");
        }
    }

    #[test]
    fn a_screen_waits_for_a_keyframe() {
        gst::init().unwrap();
        let screen = Screen::new(make("fakesink").unwrap(), false).unwrap();
        assert!(!screen.picture(&[0, 0, 0, 1, 2, 1, 5, 5], false));
        assert!(!screen.is_h264());
    }
}
