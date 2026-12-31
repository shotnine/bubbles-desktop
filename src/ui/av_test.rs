//! Camera & Sound Test: a local check of the camera, microphone and speakers.
//!
//! Everything stays on this computer. The preview is never saved, and the test
//! recording lives in memory until the window closes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adw::prelude::*;
use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::{
    Cast, DeviceExt, DeviceMonitorExt, DeviceMonitorExtManual, ElementExt, ElementExtManual, GstBinExtManual,
    ObjectExt, PadExtManual,
};
use gstreamer_app as gst_app;

const RATE: usize = 48_000;
const RECORD_SECS: usize = 5;
/// The quietest level the meter shows, in dB.
const METER_FLOOR_DB: f64 = -60.0;

/// One picture size the camera offers, at its fastest frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mode {
    width: i32,
    height: i32,
    fps: i32,
    jpeg: bool,
}

impl Mode {
    fn label(&self) -> String {
        format!("{} × {}, {} fps", self.width, self.height, self.fps)
    }
}

/// Keep the fastest variant of each size (raw wins a tie), largest first.
fn best_modes(all: Vec<Mode>) -> Vec<Mode> {
    let mut best: Vec<Mode> = Vec::new();
    for m in all {
        match best.iter_mut().find(|b| (b.width, b.height) == (m.width, m.height)) {
            Some(b) if (m.fps, !m.jpeg) > (b.fps, !b.jpeg) => *b = m,
            Some(_) => {}
            None => best.push(m),
        }
    }
    best.sort_by_key(|m| std::cmp::Reverse((m.width * m.height, m.width)));
    best
}

/// 720p if the camera has it, else its largest size.
pub(super) fn default_mode(modes: &[Mode]) -> usize {
    modes.iter().position(|m| (m.width, m.height) == (1280, 720)).unwrap_or(0)
}

fn modes_from_caps(caps: &gst::Caps) -> Vec<Mode> {
    let modes = caps
        .iter()
        .filter_map(|s| {
            let jpeg = match s.name().as_str() {
                "image/jpeg" => true,
                "video/x-raw" => false,
                _ => return None,
            };
            // DMABuf entries repeat the plain ones with an opaque format.
            if s.get::<&str>("format").is_ok_and(|f| f == "DMA_DRM") {
                return None;
            }
            let rate = s
                .get::<gst::Fraction>("framerate")
                .or_else(|_| s.get::<gst::FractionRange>("framerate").map(|r| r.max()))
                .or_else(|_| {
                    s.get::<gst::List>("framerate").map(|l| {
                        l.iter()
                            .filter_map(|v| v.get::<gst::Fraction>().ok())
                            .max_by_key(|f| f.numer() / f.denom().max(1))
                            .unwrap_or(gst::Fraction::new(0, 1))
                    })
                })
                .ok()?;
            Some(Mode {
                width: s.get("width").ok()?,
                height: s.get("height").ok()?,
                fps: (f64::from(rate.numer()) / f64::from(rate.denom().max(1))).round() as i32,
                jpeg,
            })
        })
        .collect();
    best_modes(modes)
}

/// Where a picture or sound comes from: a real device, or a generated signal
/// for trying the window without turning any hardware on.
#[derive(Clone)]
pub(super) enum Source {
    Device(gst::Device),
    Fake(&'static str),
}

impl Source {
    pub(super) fn name(&self) -> String {
        match self {
            Source::Device(d) => d.display_name().to_string(),
            Source::Fake(_) => "Test signal".to_string(),
        }
    }

    pub(super) fn element(&self) -> Result<gst::Element> {
        Ok(match self {
            Source::Device(d) => d.create_element(None)?,
            Source::Fake(factory) => {
                let e = gst::ElementFactory::make(factory).build()?;
                e.set_property("is-live", true);
                e
            }
        })
    }

    pub(super) fn modes(&self) -> Vec<Mode> {
        match self {
            Source::Device(d) => d.caps().map(|c| modes_from_caps(&c)).unwrap_or_default(),
            Source::Fake(_) => vec![
                Mode { width: 1920, height: 1080, fps: 30, jpeg: false },
                Mode { width: 1280, height: 720, fps: 30, jpeg: false },
            ],
        }
    }
}

/// Devices of a GStreamer class such as "Audio/Sink". Blocking.
pub(super) fn list_devices(class: &str) -> Vec<Source> {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some(class), None);
    if let Err(e) = monitor.start() {
        log::warn!("av test: cannot list {class}: {e}");
        return Vec::new();
    }
    let found = monitor
        .devices()
        .into_iter()
        // A speaker's "monitor" is its own output, not a microphone.
        .filter(|d| !d.device_class().contains("Monitor"))
        .map(Source::Device)
        .collect();
    monitor.stop();
    found
}

/// Cameras and microphones, in that order. Blocking: call off the main thread.
pub(super) fn find_devices(fake: bool) -> (Vec<Source>, Vec<Source>) {
    if fake {
        return (
            vec![Source::Fake("videotestsrc")],
            vec![Source::Fake("audiotestsrc")],
        );
    }
    (list_devices("Video/Source"), list_devices("Audio/Source"))
}

/// Counters the video pipeline fills from its own threads.
#[derive(Default)]
struct VideoStats {
    frames: AtomicU64,
    /// Average brightness of the latest sampled frame, 0 to 255.
    brightness: AtomicU32,
}

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory)
        .build()
        .with_context(|| format!("GStreamer's {factory} is missing"))
}

/// A camera and what turns its output into plain pictures.
pub(super) fn camera_elements(source: &Source, mode: Option<Mode>) -> Result<Vec<gst::Element>> {
    let mut chain = vec![source.element()?];
    if let Some(m) = mode {
        let kind = if m.jpeg { "image/jpeg" } else { "video/x-raw" };
        let caps = gst::Caps::builder(kind)
            .field("width", m.width)
            .field("height", m.height)
            .field("framerate", gst::Fraction::new(m.fps, 1))
            .build();
        let filter = make("capsfilter")?;
        filter.set_property("caps", &caps);
        chain.push(filter);
        if m.jpeg {
            chain.push(make("jpegdec")?);
        }
    }
    Ok(chain)
}

fn video_pipeline(
    source: &Source,
    mode: Option<Mode>,
    sink: &gst::Element,
    stats: &Arc<VideoStats>,
) -> Result<gst::Pipeline> {
    let pipeline = gst::Pipeline::new();
    let mut chain = camera_elements(source, mode)?;
    let tee = make("tee")?;
    chain.push(make("videoconvert")?);
    // Pin a colour format here, or the grey branch below turns the preview grey.
    let colour = make("capsfilter")?;
    colour.set_property(
        "caps",
        gst::Caps::builder("video/x-raw").field("format", "I420").build(),
    );
    chain.push(colour);
    chain.push(tee.clone());
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;

    let show = [make("queue")?, make("videoconvert")?, sink.clone()];
    pipeline.add_many(&show)?;
    gst::Element::link_many(&show)?;
    tee.link(&show[0])?;

    // A small grey copy, only to judge the light.
    let small = make("capsfilter")?;
    small.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("format", "GRAY8")
            .field("width", 160i32)
            .field("height", 90i32)
            .build(),
    );
    let light = {
        let stats = Arc::clone(stats);
        gst_app::AppSink::builder()
            .drop(true)
            .max_buffers(1)
            .sync(false)
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                            let sum: u64 = map.iter().map(|&p| u64::from(p)).sum();
                            let mean = sum / (map.len().max(1) as u64);
                            stats.brightness.store(mean as u32, Ordering::Relaxed);
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            )
            .build()
    };
    let judge = [
        make("queue")?,
        make("videoscale")?,
        make("videoconvert")?,
        small,
        light.upcast(),
    ];
    pipeline.add_many(&judge)?;
    gst::Element::link_many(&judge)?;
    tee.link(&judge[0])?;

    let pad = tee.static_pad("sink").context("tee has no sink pad")?;
    let stats = Arc::clone(stats);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        stats.frames.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    Ok(pipeline)
}

/// The test recording: 48 kHz mono samples, filled only while `left` > 0.
#[derive(Default)]
struct Recording {
    samples: Vec<i16>,
    left: usize,
}

fn mic_pipeline(source: &Source, recording: &Arc<Mutex<Recording>>) -> Result<gst::Pipeline> {
    let pipeline = gst::Pipeline::new();
    let filter = make("capsfilter")?;
    filter.set_property(
        "caps",
        gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("rate", RATE as i32)
            .field("channels", 1i32)
            .field("layout", "interleaved")
            .build(),
    );
    let level = make("level")?;
    level.set_property("interval", 50_000_000u64);
    let recording = Arc::clone(recording);
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let mut rec = recording.lock().unwrap();
                    if rec.left > 0 {
                        if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                            let left = rec.left;
                            let new = map
                                .chunks_exact(2)
                                .take(left)
                                .map(|b| i16::from_le_bytes([b[0], b[1]]));
                            rec.samples.extend(new);
                            rec.left -= (map.len() / 2).min(left);
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        )
        .build();
    let chain = [
        source.element()?,
        make("queue")?,
        make("audioconvert")?,
        make("audioresample")?,
        filter,
        level,
        sink.upcast(),
    ];
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;
    Ok(pipeline)
}

/// Play 16-bit samples through the default speakers.
fn play_pipeline(samples: &[i16], channels: i32) -> Result<gst::Pipeline> {
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("rate", RATE as i32)
        .field("channels", channels)
        .field("layout", "interleaved")
        .build();
    let src = gst_app::AppSrc::builder()
        .caps(&caps)
        .format(gst::Format::Time)
        .build();
    let chain = [
        src.clone().upcast(),
        make("audioconvert")?,
        make("audioresample")?,
        make("autoaudiosink")?,
    ];
    let pipeline = gst::Pipeline::new();
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let frames = (samples.len() / channels as usize) as u64;
    let mut buffer = gst::Buffer::from_slice(bytes);
    if let Some(b) = buffer.get_mut() {
        b.set_pts(gst::ClockTime::ZERO);
        b.set_duration(gst::ClockTime::from_nseconds(frames * 1_000_000_000 / RATE as u64));
    }
    src.push_buffer(buffer).ok().context("could not queue the sound")?;
    src.end_of_stream().ok().context("could not finish the sound")?;
    Ok(pipeline)
}

/// Stereo test: a tone on the left, a short gap, then a higher one on the right.
fn left_right_tones() -> Vec<i16> {
    let tone = RATE * 7 / 10;
    let gap = RATE / 5;
    let fade = RATE / 100;
    let mut out = Vec::with_capacity((tone + gap) * 4);
    for (hz, left) in [(440.0, true), (660.0, false)] {
        for i in 0..tone + gap {
            let v = if i < tone {
                let edge = i.min(tone - i).min(fade) as f64 / fade as f64;
                let phase = std::f64::consts::TAU * hz * i as f64 / RATE as f64;
                (phase.sin() * edge * 8000.0) as i16
            } else {
                0
            };
            out.extend(if left { [v, 0] } else { [0, v] });
        }
    }
    out
}

fn describe_video(size: Option<(i32, i32)>, fps: f64, wanted: i32, brightness: u32) -> String {
    let Some((w, h)) = size else {
        return "Waiting for a picture…".to_string();
    };
    let light = match brightness {
        0..=15 => "Nearly black: check the camera cover or privacy switch.",
        16..=59 => "Dark: more light on your face would help.",
        60..=200 => "Light looks fine.",
        _ => "Very bright: avoid a window or lamp behind you.",
    };
    let slow = if wanted > 0 && fps < f64::from(wanted) * 0.8 {
        format!(" Slower than the {wanted} fps asked for; low light often causes this.")
    } else {
        String::new()
    };
    format!("{w} × {h} at {fps:.0} fps. {light}{slow}")
}

fn describe_recording(samples: &[i16]) -> String {
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let db = 20.0 * (f64::from(peak.max(1)) / 32768.0).log10();
    let verdict = match db {
        d if d < -50.0 => "No sound was picked up. Check that the microphone isn't muted.",
        d if d < -30.0 => "Quiet. Move closer or raise the input volume.",
        d if d > -0.5 => "Too loud, so it distorts. Lower the input volume.",
        _ => "Good level.",
    };
    format!("{verdict} Loudest point: {db:.0} dB.")
}

fn meter_fraction(peak_db: f64) -> f64 {
    ((peak_db - METER_FLOOR_DB) / -METER_FLOOR_DB).clamp(0.0, 1.0)
}

/// A running pipeline that stops, and lets go of its device, when dropped.
struct Running {
    pipeline: gst::Pipeline,
    _watch: gst::bus::BusWatchGuard,
}

impl Running {
    /// `on_message` runs on the GTK thread.
    fn start(
        pipeline: gst::Pipeline,
        mut on_message: impl FnMut(&gst::Message) + 'static,
    ) -> Result<Self> {
        let bus = pipeline.bus().context("pipeline has no bus")?;
        let watch = bus.add_watch_local(move |_, msg| {
            on_message(msg);
            glib::ControlFlow::Continue
        })?;
        let running = Self { pipeline, _watch: watch };
        running
            .pipeline
            .set_state(gst::State::Playing)
            .context("the device could not be started; another app may be using it")?;
        Ok(running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

struct Page {
    picture: gtk::Picture,
    video_status: gtk::Label,
    camera_row: adw::ComboRow,
    size_row: adw::ComboRow,
    mic_row: adw::ComboRow,
    meter: gtk::LevelBar,
    audio_status: gtk::Label,
    record: gtk::Button,
    play: gtk::Button,
    speakers: gtk::Button,
    cameras: RefCell<Vec<Source>>,
    mics: RefCell<Vec<Source>>,
    modes: RefCell<Vec<Mode>>,
    stats: RefCell<Arc<VideoStats>>,
    wanted_fps: Cell<i32>,
    recording: Arc<Mutex<Recording>>,
    video: RefCell<Option<Running>>,
    mic: RefCell<Option<Running>>,
    playback: RefCell<Option<Running>>,
    #[cfg(feature = "rustpush")]
    as_call: adw::SwitchRow,
    #[cfg(feature = "rustpush")]
    hear_as_call: gtk::Button,
    #[cfg(feature = "rustpush")]
    loopback: RefCell<Option<crate::facetime::video::Loopback>>,
    /// Set while the rows are being filled, so that doesn't restart anything.
    filling: Cell<bool>,
    closed: Cell<bool>,
}

fn error_text(msg: &gst::Message) -> Option<String> {
    match msg.view() {
        gst::MessageView::Error(e) => {
            log::warn!("av test: {} ({:?})", e.error(), e.debug());
            Some(e.error().to_string())
        }
        _ => None,
    }
}

impl Page {
    fn start_camera(self: &Rc<Self>) {
        // Let go of the camera first: most allow only one user at a time.
        self.video.replace(None);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        let Some(source) = self.cameras.borrow().get(self.camera_row.selected() as usize).cloned()
        else {
            self.video_status.set_text("No camera found.");
            return;
        };
        let mode = self.modes.borrow().get(self.size_row.selected() as usize).copied();
        self.wanted_fps.set(mode.map_or(0, |m| m.fps));
        self.video_status.set_text("Starting the camera…");
        let stats = Arc::new(VideoStats::default());
        self.stats.replace(Arc::clone(&stats));
        let started = make("gtk4paintablesink").and_then(|sink| {
            let paintable: gtk::gdk::Paintable = sink.property("paintable");
            #[cfg(feature = "rustpush")]
            let sink = self.through_a_call(sink, mode)?;
            let pipeline = video_pipeline(&source, mode, &sink, &stats)?;
            let page = Rc::downgrade(self);
            let running = Running::start(pipeline, move |msg| {
                if let (Some(text), Some(page)) = (error_text(msg), page.upgrade()) {
                    page.wanted_fps.set(-1);
                    page.video_status.set_text(&format!("Camera problem: {text}"));
                }
            })?;
            self.picture.set_paintable(Some(&paintable));
            Ok(running)
        });
        match started {
            Ok(r) => {
                self.video.replace(Some(r));
            }
            Err(e) => {
                self.wanted_fps.set(-1);
                self.video_status.set_text(&format!("Camera problem: {e:#}"));
            }
        }
    }

    /// Where the camera should send its picture: straight to the preview, or
    /// through a call's encoder and decoder first.
    #[cfg(feature = "rustpush")]
    fn through_a_call(&self, preview: gst::Element, mode: Option<Mode>) -> Result<gst::Element> {
        self.loopback.replace(None);
        if !self.as_call.is_active() {
            return Ok(preview);
        }
        let camera = mode.map_or((1280, 720), |m| (m.width, m.height));
        let loopback = crate::facetime::video::Loopback::new(preview, camera)?;
        let sink = loopback.sink();
        self.loopback.replace(Some(loopback));
        Ok(sink)
    }

    #[cfg(feature = "rustpush")]
    fn play_as_call(self: &Rc<Self>) {
        use crate::facetime::{audio, evs};
        let samples = self.recording.lock().unwrap().samples.clone();
        self.audio_status.set_text("Preparing…");
        self.hear_as_call.set_sensitive(false);
        let page = Rc::downgrade(self);
        let work = async move {
            tokio::task::spawn_blocking(move || {
                audio::as_heard(&samples, &evs::Evs::cached(&evs::codec_path())?)
            })
            .await?
        };
        crate::gtk_bridge::spawn(work, move |heard| {
            let Some(p) = page.upgrade().filter(|p| !p.closed.get()) else { return };
            p.hear_as_call.set_sensitive(true);
            match heard {
                Ok(h) => p.play_samples(
                    &h,
                    1,
                    "Playing what the other person would hear…",
                    "Done. That is how you sound in a FaceTime call.",
                ),
                Err(e) => p.audio_status.set_text(&format!("Voice codec problem: {e:#}")),
            }
        });
    }

    fn fill_sizes(&self) {
        let modes = self
            .cameras
            .borrow()
            .get(self.camera_row.selected() as usize)
            .map(Source::modes)
            .unwrap_or_default();
        let labels: Vec<String> = modes.iter().map(Mode::label).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        self.filling.set(true);
        self.size_row.set_model(Some(&gtk::StringList::new(&labels)));
        self.size_row.set_selected(default_mode(&modes) as u32);
        self.size_row.set_sensitive(!modes.is_empty());
        self.filling.set(false);
        self.modes.replace(modes);
    }

    fn start_mic(self: &Rc<Self>) {
        self.mic.replace(None);
        self.meter.set_value(0.0);
        self.recording.lock().unwrap().left = 0;
        let Some(source) = self.mics.borrow().get(self.mic_row.selected() as usize).cloned() else {
            self.audio_status.set_text("No microphone found.");
            self.record.set_sensitive(false);
            return;
        };
        let page = Rc::downgrade(self);
        let started = mic_pipeline(&source, &self.recording).and_then(|p| {
            Running::start(p, move |msg| {
                let Some(page) = page.upgrade() else { return };
                if let Some(text) = error_text(msg) {
                    page.audio_status.set_text(&format!("Microphone problem: {text}"));
                    page.record.set_sensitive(false);
                } else if let gst::MessageView::Element(e) = msg.view() {
                    let peak = e
                        .structure()
                        .filter(|s| s.name() == "level")
                        .and_then(|s| s.get::<glib::ValueArray>("peak").ok())
                        .and_then(|a| a.first().and_then(|v| v.get::<f64>().ok()));
                    if let Some(db) = peak {
                        page.meter.set_value(meter_fraction(db));
                    }
                }
            })
        });
        match started {
            Ok(r) => {
                self.mic.replace(Some(r));
                self.record.set_sensitive(true);
                self.audio_status.set_text("Speak: the bar should move.");
            }
            Err(e) => {
                self.record.set_sensitive(false);
                self.audio_status.set_text(&format!("Microphone problem: {e:#}"));
            }
        }
    }

    fn start_recording(self: &Rc<Self>) {
        self.playback.replace(None);
        {
            let mut rec = self.recording.lock().unwrap();
            rec.samples.clear();
            rec.left = RATE * RECORD_SECS;
        }
        for b in [&self.record, &self.play, &self.speakers] {
            b.set_sensitive(false);
        }
        #[cfg(feature = "rustpush")]
        self.hear_as_call.set_sensitive(false);
        self.mic_row.set_sensitive(false);
        let deadline = Instant::now() + Duration::from_secs(RECORD_SECS as u64 + 3);
        let page = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(page) = page.upgrade().filter(|p| !p.closed.get()) else {
                return glib::ControlFlow::Break;
            };
            let left = page.recording.lock().unwrap().left;
            if left > 0 && Instant::now() < deadline {
                page.audio_status
                    .set_text(&format!("Recording: {} s left. Say something.", left.div_ceil(RATE)));
                return glib::ControlFlow::Continue;
            }
            let (text, any) = {
                let mut rec = page.recording.lock().unwrap();
                rec.left = 0;
                (describe_recording(&rec.samples), !rec.samples.is_empty())
            };
            page.audio_status.set_text(&text);
            page.record.set_sensitive(true);
            page.speakers.set_sensitive(true);
            page.mic_row.set_sensitive(true);
            page.play.set_sensitive(any);
            #[cfg(feature = "rustpush")]
            page.hear_as_call.set_sensitive(any);
            glib::ControlFlow::Break
        });
    }

    fn play_samples(self: &Rc<Self>, samples: &[i16], channels: i32, doing: &str, done: &str) {
        self.playback.replace(None);
        let page = Rc::downgrade(self);
        let done = done.to_string();
        let started = play_pipeline(samples, channels).and_then(|p| {
            Running::start(p, move |msg| {
                let Some(page) = page.upgrade() else { return };
                if let Some(text) = error_text(msg) {
                    page.audio_status.set_text(&format!("Speaker problem: {text}"));
                } else if let gst::MessageView::Eos(_) = msg.view() {
                    page.audio_status.set_text(&done);
                }
            })
        });
        match started {
            Ok(r) => {
                self.audio_status.set_text(doing);
                self.playback.replace(Some(r));
            }
            Err(e) => self.audio_status.set_text(&format!("Speaker problem: {e:#}")),
        }
    }

    fn stop(&self) {
        self.closed.set(true);
        self.video.replace(None);
        #[cfg(feature = "rustpush")]
        self.loopback.replace(None);
        self.mic.replace(None);
        self.playback.replace(None);
        self.recording.lock().unwrap().samples.clear();
    }
}

fn status_label(text: &str) -> gtk::Label {
    let l = gtk::Label::builder().label(text).wrap(true).xalign(0.0).build();
    l.add_css_class("dim-label");
    l
}

/// Open the test window. `fake` uses generated picture and sound instead of
/// the camera and microphone.
pub fn open(app: Option<&gtk::Application>, parent: Option<&gtk::Window>, fake: bool) -> adw::Window {
    crate::video::ensure_gst_init();

    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Contain)
        .can_shrink(true)
        .height_request(300)
        .vexpand(true)
        .build();
    picture.add_css_class("card");
    picture.set_alternative_text(Some("Camera preview"));
    let page = Rc::new(Page {
        picture,
        video_status: status_label("Looking for cameras…"),
        camera_row: adw::ComboRow::builder().title("Camera").build(),
        size_row: adw::ComboRow::builder().title("Picture size").build(),
        mic_row: adw::ComboRow::builder().title("Microphone").build(),
        meter: gtk::LevelBar::builder().min_value(0.0).max_value(1.0).hexpand(true).build(),
        audio_status: status_label("Looking for microphones…"),
        record: gtk::Button::with_label("Record 5 Seconds"),
        play: gtk::Button::with_label("Play It Back"),
        speakers: gtk::Button::with_label("Test Speakers"),
        cameras: RefCell::default(),
        mics: RefCell::default(),
        modes: RefCell::default(),
        stats: RefCell::default(),
        wanted_fps: Cell::new(-1),
        recording: Arc::default(),
        video: RefCell::default(),
        mic: RefCell::default(),
        playback: RefCell::default(),
        #[cfg(feature = "rustpush")]
        as_call: adw::SwitchRow::builder()
            .title("Show as in a Call")
            .subtitle("What the other person sees, after FaceTime's compression")
            .build(),
        #[cfg(feature = "rustpush")]
        hear_as_call: gtk::Button::with_label("Hear It as in a Call"),
        #[cfg(feature = "rustpush")]
        loopback: RefCell::default(),
        filling: Cell::new(false),
        closed: Cell::new(false),
    });
    page.record.set_sensitive(false);
    page.play.set_sensitive(false);

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(18)
        .margin_start(12)
        .margin_end(12)
        .build();
    content.append(&page.picture);
    content.append(&page.video_status);
    let video_group = adw::PreferencesGroup::new();
    video_group.add(&page.camera_row);
    video_group.add(&page.size_row);
    #[cfg(feature = "rustpush")]
    video_group.add(&page.as_call);
    content.append(&video_group);
    let audio_group = adw::PreferencesGroup::new();
    audio_group.add(&page.mic_row);
    content.append(&audio_group);
    content.append(&page.meter);
    content.append(&page.audio_status);
    let buttons = gtk::Box::builder().spacing(8).homogeneous(true).build();
    for b in [&page.record, &page.play, &page.speakers] {
        buttons.append(b);
    }
    content.append(&buttons);
    #[cfg(feature = "rustpush")]
    {
        page.hear_as_call.set_sensitive(false);
        page.hear_as_call.set_visible(crate::facetime::has_codec());
        content.append(&page.hear_as_call);
    }
    content.append(&status_label(
        "Nothing leaves this computer, and the recording is deleted when you close this window.",
    ));

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&adw::Clamp::builder().maximum_size(720).child(&content).build())
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scroll));
    let window = adw::Window::builder()
        .title("Camera & Sound Test")
        .default_width(620)
        .default_height(800)
        .content(&toolbar)
        .build();
    window.set_application(app);
    window.set_transient_for(parent);

    // The handlers hold the page weakly; the window's close handler owns it.
    let weak = Rc::downgrade(&page);
    page.camera_row.connect_selected_notify({
        let weak = weak.clone();
        move |_| {
            if let Some(p) = weak.upgrade().filter(|p| !p.filling.get()) {
                p.fill_sizes();
                p.start_camera();
            }
        }
    });
    page.size_row.connect_selected_notify({
        let weak = weak.clone();
        move |_| {
            if let Some(p) = weak.upgrade().filter(|p| !p.filling.get()) {
                p.start_camera();
            }
        }
    });
    #[cfg(feature = "rustpush")]
    {
        let on_switch = weak.clone();
        page.as_call.connect_active_notify(move |_| {
            if let Some(p) = on_switch.upgrade() {
                p.start_camera();
            }
        });
        let on_hear = weak.clone();
        page.hear_as_call.connect_clicked(move |_| {
            if let Some(p) = on_hear.upgrade() {
                p.play_as_call();
            }
        });
    }
    page.mic_row.connect_selected_notify({
        let weak = weak.clone();
        move |_| {
            if let Some(p) = weak.upgrade().filter(|p| !p.filling.get()) {
                p.start_mic();
            }
        }
    });
    page.record.connect_clicked({
        let weak = weak.clone();
        move |_| {
            if let Some(p) = weak.upgrade() {
                p.start_recording();
            }
        }
    });
    page.play.connect_clicked({
        let weak = weak.clone();
        move |_| {
            if let Some(p) = weak.upgrade() {
                let samples = p.recording.lock().unwrap().samples.clone();
                p.play_samples(
                    &samples,
                    1,
                    "Playing your recording…",
                    "Done. If it was clear, your microphone and speakers both work.",
                );
            }
        }
    });
    page.speakers.connect_clicked({
        let weak = weak.clone();
        move |_| {
            if let Some(p) = weak.upgrade() {
                p.play_samples(
                    &left_right_tones(),
                    2,
                    "Playing left, then right…",
                    "Done. You should have heard a low tone on the left, then a higher one on the right.",
                );
            }
        }
    });

    // Measured frame rate, once a second.
    let last = Cell::new((Instant::now(), 0u64));
    glib::timeout_add_local(Duration::from_secs(1), {
        let weak = weak.clone();
        move || {
            let Some(p) = weak.upgrade().filter(|p| !p.closed.get()) else {
                return glib::ControlFlow::Break;
            };
            #[cfg(feature = "rustpush")]
            if p.loopback.borrow().as_ref().is_some_and(|l| l.failed()) {
                p.wanted_fps.set(-1);
                p.video_status.set_text("The call's video encoder stopped. Turn the switch off and on.");
            }
            let stats = p.stats.borrow().clone();
            let frames = stats.frames.load(Ordering::Relaxed);
            let (then, before) = last.replace((Instant::now(), frames));
            if p.wanted_fps.get() >= 0 && p.video.borrow().is_some() && frames > before {
                let fps = (frames - before) as f64 / then.elapsed().as_secs_f64();
                let size = p
                    .picture
                    .paintable()
                    .map(|i| (i.intrinsic_width(), i.intrinsic_height()))
                    .filter(|s| s.0 > 0);
                p.video_status.set_text(&describe_video(
                    size,
                    fps,
                    p.wanted_fps.get(),
                    stats.brightness.load(Ordering::Relaxed),
                ));
            }
            glib::ControlFlow::Continue
        }
    });

    window.connect_close_request({
        let page = Rc::clone(&page);
        move |_| {
            page.stop();
            glib::Propagation::Proceed
        }
    });

    crate::gtk_bridge::spawn(
        async move { tokio::task::spawn_blocking(move || find_devices(fake)).await },
        move |found| {
            let Some(p) = weak.upgrade().filter(|p| !p.closed.get()) else { return };
            let (cameras, mics) = found.unwrap_or_default();
            p.filling.set(true);
            for (row, list) in [(&p.camera_row, &cameras), (&p.mic_row, &mics)] {
                let names: Vec<String> = list.iter().map(Source::name).collect();
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                row.set_model(Some(&gtk::StringList::new(&names)));
                row.set_sensitive(!list.is_empty());
            }
            p.filling.set(false);
            p.cameras.replace(cameras);
            p.mics.replace(mics);
            p.fill_sizes();
            p.start_camera();
            p.start_mic();
        },
    );

    #[cfg(feature = "rustpush")]
    if fake && std::env::var_os("BUBBLES_AVTEST").is_some_and(|v| v == "fake-call") {
        page.as_call.set_active(true);
    }
    window.present();
    window
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer::prelude::PadExt;

    fn mode(width: i32, height: i32, fps: i32, jpeg: bool) -> Mode {
        Mode { width, height, fps, jpeg }
    }

    #[test]
    fn keeps_fastest_variant_and_defaults_to_720p() {
        let modes = best_modes(vec![
            mode(640, 480, 30, true),
            mode(1920, 1080, 5, false),
            mode(1920, 1080, 30, true),
            mode(1280, 720, 30, true),
            mode(640, 480, 30, false),
        ]);
        assert_eq!(
            modes,
            [mode(1920, 1080, 30, true), mode(1280, 720, 30, true), mode(640, 480, 30, false)]
        );
        assert_eq!(default_mode(&modes), 1);
        assert_eq!(default_mode(&modes[2..]), 0);
    }

    #[test]
    fn reads_modes_from_device_caps() {
        crate::video::ensure_gst_init();
        let caps: gst::Caps = "image/jpeg,width=1280,height=720,framerate=30/1;\
             video/x-raw,format=YUY2,width=1280,height=720,framerate=10/1"
            .parse()
            .unwrap();
        assert_eq!(modes_from_caps(&caps), [mode(1280, 720, 30, true)]);
    }

    #[test]
    fn judges_recordings() {
        assert!(describe_recording(&[]).starts_with("No sound"));
        assert!(describe_recording(&[300, -300]).starts_with("Quiet"));
        assert!(describe_recording(&[9000, -9000]).starts_with("Good"));
        assert!(describe_recording(&[i16::MIN]).starts_with("Too loud"));
    }

    #[test]
    fn judges_video() {
        assert!(describe_video(None, 0.0, 30, 0).starts_with("Waiting"));
        let slow = describe_video(Some((1280, 720)), 12.0, 30, 30);
        assert!(slow.contains("Dark") && slow.contains("Slower"));
        assert!(!describe_video(Some((1280, 720)), 29.6, 30, 120).contains("Slower"));
    }

    #[test]
    fn tones_are_left_then_right() {
        let t = left_right_tones();
        let (first, second) = t.split_at(t.len() / 2);
        let loud = |s: &[i16], ch: usize| s.iter().skip(ch).step_by(2).any(|v| v.abs() > 7000);
        assert!(loud(first, 0) && !loud(first, 1));
        assert!(loud(second, 1) && !loud(second, 0));
    }

    #[test]
    fn pipelines_run_on_test_signals() {
        crate::video::ensure_gst_init();
        let stats = Arc::new(VideoStats::default());
        let sink = make("fakesink").unwrap();
        let video = video_pipeline(
            &Source::Fake("videotestsrc"),
            Some(mode(1280, 720, 30, false)),
            &sink,
            &stats,
        )
        .unwrap();
        let rec = Arc::new(Mutex::new(Recording { samples: Vec::new(), left: RATE / 2 }));
        let mic = mic_pipeline(&Source::Fake("audiotestsrc"), &rec).unwrap();
        video.set_state(gst::State::Playing).unwrap();
        mic.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let shown = sink.static_pad("sink").unwrap().current_caps().unwrap();
        assert_ne!(shown.structure(0).unwrap().get::<&str>("format").unwrap(), "GRAY8");
        video.set_state(gst::State::Null).unwrap();
        mic.set_state(gst::State::Null).unwrap();
        assert!(stats.frames.load(Ordering::Relaxed) > 20);
        assert!(stats.brightness.load(Ordering::Relaxed) > 0);
        let rec = rec.lock().unwrap();
        assert_eq!((rec.samples.len(), rec.left), (RATE / 2, 0));
        assert!(describe_recording(&rec.samples).starts_with("Good"));
    }
}
