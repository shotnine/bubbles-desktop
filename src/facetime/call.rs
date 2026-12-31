//! One call in progress: what we send, what we receive, and when it ends.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gstreamer as gst;
use rustpush::avconference::{
    AVControlCommand, AVSession, AudioSender, ChannelFrame, ChannelMessage, ChannelType,
    DecoderConfiguration, FTVideoCameraStatus, VCControlData, VCGenerateKeyFrame, VideoRotation,
    VideoSender,
};
use tokio::sync::mpsc;

use super::audio::{self, Mixer, Sound};
use super::evs::{self, Evs};
use super::video::{self, Capture, Encoder, Feed, Picture, Screen};
use super::{Event, State};

/// Stream groups of a FaceTime call.
pub const CAMERA: u32 = 1;
const MICROPHONE: u32 = 2;
pub const SCREEN: u32 = 3;
/// The same, sent by people who joined from a web browser.
const WEB_CAMERA: u32 = 5;

/// Ticks per second of the call's media clock.
const CLOCK: u64 = 24_000;
const TICKS_PER_FRAME: u32 = (CLOCK / 50) as u32;

/// How long a call stays open after the last other person drops out, in case
/// they are only reconnecting.
const EMPTY_GRACE: Duration = Duration::from_secs(4);
/// How long to ring somebody.
const RING_TIME: Duration = Duration::from_secs(60);

/// A picture stream: who sends it, and which group it belongs to.
pub type StreamKey = (u64, u32);

/// Everything incoming packets touch. They arrive on the engine's own
/// threads.
struct Incoming {
    guid: String,
    evs: Option<Evs>,
    mixer: Arc<Mutex<Mixer>>,
    voices: Mutex<HashMap<StreamKey, audio::Decoder>>,
    /// `None` while the window has yet to make a place for the stream.
    screens: Mutex<HashMap<StreamKey, Option<Arc<Screen>>>>,
    /// Latest parameter sets, for a screen that is added after they came.
    configs: Mutex<HashMap<StreamKey, Vec<u8>>>,
    want_keyframe: mpsc::Sender<(StreamKey, u32)>,
    events: async_channel::Sender<Event>,
}

impl Incoming {
    fn handle(&self, msg: ChannelMessage) {
        let key = (msg.stream.participant, msg.stream.stream_index);
        let codec = match msg.r#type {
            ChannelType::Evs => audio::Codec::Evs,
            ChannelType::Aac => audio::Codec::AacEld,
            ChannelType::Aac48 => audio::Codec::AacEld48,
            ChannelType::H265 | ChannelType::H264 => return self.picture(key, msg),
        };
        let ChannelFrame::Sample(payload) = &msg.frame else { return };
        let mut voices = self.voices.lock().unwrap();
        if voices.get(&key).is_none_or(|v| v.codec() != codec) {
            log::info!(
                "calls: receiving {codec:?} sound, first packet {} bytes, length byte {}",
                payload.len(),
                payload.first().copied().unwrap_or_default()
            );
            match audio::Decoder::new(codec, key, &self.mixer, self.evs.as_ref()) {
                Ok(v) => {
                    voices.insert(key, v);
                }
                Err(e) => {
                    log::warn!("calls: can't play {codec:?} sound: {e:#}");
                    return;
                }
            }
        }
        if let Some(voice) = voices.get_mut(&key) {
            if let Err(e) = voice.packet(payload, usize::from(msg.prev_dropped)) {
                log::debug!("calls: sound packet skipped: {e:#}");
            }
        }
    }

    /// Ask for a new screen in place of any whose decoder gave up.
    fn replace_broken_screens(&self) {
        for (key, screen) in self.screens.lock().unwrap().iter_mut() {
            let Some(h264) = screen.as_ref().filter(|s| s.failed()).map(|s| s.is_h264()) else { continue };
            *screen = None;
            let _ = self.events.try_send(Event::NewVideo { guid: self.guid.clone(), stream: *key, h264 });
        }
    }

    fn picture(&self, key: StreamKey, msg: ChannelMessage) {
        let h264 = msg.r#type == ChannelType::H264;
        let screen = {
            let mut screens = self.screens.lock().unwrap();
            // A new stream, or one that changed format, needs a new screen.
            let stale = match screens.get(&key) {
                None => true,
                Some(Some(s)) => s.is_h264() != h264,
                Some(None) => false,
            };
            if stale {
                screens.insert(key, None);
                let _ = self.events.try_send(Event::NewVideo { guid: self.guid.clone(), stream: key, h264 });
            }
            screens.get(&key).cloned().flatten()
        };
        match msg.frame {
            ChannelFrame::Configuration(config) => {
                let sets = config.annex_b();
                if let Some(s) = &screen {
                    s.configure(sets.clone());
                }
                self.configs.lock().unwrap().insert(key, sets);
            }
            ChannelFrame::Sample(data) => {
                let Some(screen) = screen else { return };
                if let Some(camera) = msg.camera_meta {
                    screen.orient(camera.orientation, false);
                } else {
                    screen.orient(VideoRotation::NoRotation, false);
                }
                if !screen.picture(&data, msg.prev_dropped > 0) {
                    let _ = self.want_keyframe.try_send((key, msg.control_stream_id));
                }
            }
        }
    }
}

/// Everything our microphone and camera touch.
struct Outgoing {
    started: Instant,
    muted: AtomicBool,
    voices: Mutex<Vec<AudioSender>>,
    /// What the peers want: `None` until told, `Some(None)` for a direct
    /// one-to-one call, or stream numbers per group for a group call.
    #[allow(clippy::option_option)]
    wanted: Mutex<Option<Option<HashMap<u32, Vec<u32>>>>>,
    bitrate: AtomicUsize,
}

impl Outgoing {
    fn clock(&self) -> u32 {
        (self.started.elapsed().as_micros() as u64 * CLOCK / 1_000_000) as u32
    }
}

/// One kind of picture we send: the camera or the screen.
struct Source {
    group: u32,
    feed: Arc<Feed>,
    capture: Mutex<Option<Capture>>,
}

impl Source {
    fn new(group: u32) -> Self {
        Self { group, feed: Arc::default(), capture: Mutex::new(None) }
    }

    fn on(&self) -> bool {
        self.capture.lock().unwrap().is_some()
    }
}

enum Command {
    /// The camera or screen share changed.
    Refresh,
    End,
}

pub struct Call {
    pub guid: String,
    session: Arc<AVSession>,
    incoming: Arc<Incoming>,
    outgoing: Arc<Outgoing>,
    camera: Source,
    screen: Source,
    sound: Mutex<Option<Sound>>,
    commands: mpsc::Sender<Command>,
    connected: AtomicBool,
}

impl Call {
    /// Take over a joined session. `on_end` runs once, when the call is over
    /// for any reason other than hanging up here.
    pub async fn start(
        guid: String,
        session: Arc<AVSession>,
        evs: Option<Evs>,
        outgoing_ring: bool,
        events: async_channel::Sender<Event>,
        on_end: impl FnOnce(String) + Send + 'static,
    ) -> Result<Arc<Self>> {
        let control = session.control.lock().await.take().context("this call is already open")?;
        let (want_keyframe, keyframes) = mpsc::channel(32);
        let (commands, command_rx) = mpsc::channel(32);
        let incoming = Arc::new(Incoming {
            guid: guid.clone(),
            evs,
            mixer: Arc::default(),
            voices: Mutex::default(),
            screens: Mutex::default(),
            configs: Mutex::default(),
            want_keyframe,
            events: events.clone(),
        });
        let handler = Arc::clone(&incoming);
        session.frame_handler.configure_handler(Box::new(move |m| handler.handle(m)));
        let call = Arc::new(Self {
            guid,
            session,
            incoming,
            outgoing: Arc::new(Outgoing {
                started: Instant::now(),
                muted: AtomicBool::new(false),
                voices: Mutex::default(),
                wanted: Mutex::default(),
                bitrate: AtomicUsize::new(800_000),
            }),
            camera: Source::new(CAMERA),
            screen: Source::new(SCREEN),
            sound: Mutex::default(),
            commands,
            connected: AtomicBool::new(false),
        });
        let running = Arc::downgrade(&call);
        tokio::spawn(async move {
            let reason = run(running, control, command_rx, keyframes, events, outgoing_ring).await;
            if let Some(reason) = reason {
                on_end(reason);
            }
        });
        Ok(call)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Start (or switch) the microphone and speakers. Blocks while devices open.
    pub fn set_sound(&self, mic: gst::Element, speaker: gst::Element) -> Result<()> {
        let mut encoder = self
            .incoming
            .evs
            .as_ref()
            .context("FaceTime's voice codec hasn't been added yet")?
            .encoder()?;
        let out = Arc::clone(&self.outgoing);
        let mut next: Option<u32> = None;
        let silence = vec![0i16; evs::SEND_FRAME];
        let mut sound = self.sound.lock().unwrap();
        // The old devices must be free before the new ones are opened.
        *sound = None;
        let on_heard = |_: &[i16]| {};
        *sound = Some(Sound::start(mic, speaker, Arc::clone(&self.incoming.mixer), on_heard, move |frame| {
            // Muted still sends silence: peers take no sound at all for a
            // dropped connection.
            let muted = out.muted.load(Ordering::Relaxed);
            let frame = if muted { silence.clone() } else { frame.to_vec() };
            let coded = match encoder.encode(&frame) {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("calls: could not encode the microphone: {e:#}");
                    return;
                }
            };
            let now = out.clock();
            let time = match next {
                // Follow the clock again after a gap, such as a device change.
                Some(t) if now.wrapping_sub(t) < CLOCK as u32 / 4 || t.wrapping_sub(now) < CLOCK as u32 / 4 => t,
                _ => now,
            };
            next = Some(time.wrapping_add(TICKS_PER_FRAME));
            let packet = audio::wrap_frame(&coded);
            let _runtime = crate::runtime::runtime().enter();
            for sender in out.voices.lock().unwrap().iter_mut() {
                if let Err(e) = sender.send_audio_frame(&packet, time) {
                    log::debug!("calls: sound not sent: {e}");
                }
            }
        })?);
        Ok(())
    }

    pub fn set_muted(&self, muted: bool) {
        self.outgoing.muted.store(muted, Ordering::Relaxed);
    }

    fn source(&self, group: u32) -> &Source {
        if group == SCREEN { &self.screen } else { &self.camera }
    }

    /// Start or stop sending the camera ([`CAMERA`]) or the screen
    /// ([`SCREEN`]). `from` is the capture elements and our own view of it.
    pub async fn share(&self, group: u32, from: Option<(Vec<gst::Element>, Option<gst::Element>)>) -> Result<()> {
        let source = self.source(group);
        let on = from.is_some();
        // The old camera must be free before a new one is opened.
        let old = source.capture.lock().unwrap().take();
        drop(old);
        let started = from.map(|(elements, view)| Capture::start(elements, view, &source.feed)).transpose();
        let failed = started.as_ref().err().map(|e| format!("{e:#}"));
        *source.capture.lock().unwrap() = started.unwrap_or_default();
        let on = on && failed.is_none();
        let told = if group == SCREEN {
            self.session.set_screen_enabled(on).await
        } else {
            self.session.set_video_enabled(on).await
        };
        if let Err(e) = told {
            log::warn!("calls: could not announce the picture change: {e}");
        }
        let _ = self.commands.send(Command::Refresh).await;
        match failed {
            Some(e) => anyhow::bail!(e),
            None => Ok(()),
        }
    }

    /// Empty the devices' message queues. Gives the microphone level (0 to 1)
    /// and any device failure since the last call.
    pub fn poll_devices(&self) -> (Option<f64>, Option<String>) {
        let sound = self.sound.lock().unwrap().as_ref().and_then(Sound::bus);
        let cameras = [&self.camera, &self.screen]
            .map(|s| s.capture.lock().unwrap().as_ref().and_then(Capture::bus));
        let (mut level, mut problem) = (None, None);
        for bus in sound.into_iter().chain(cameras.into_iter().flatten()) {
            while let Some(message) = bus.pop() {
                match message.view() {
                    gst::MessageView::Error(e) => {
                        log::warn!("calls: device problem: {} ({:?})", e.error(), e.debug());
                        problem = Some(e.error().to_string());
                    }
                    gst::MessageView::Element(e) => {
                        let peak = e
                            .structure()
                            .filter(|s| s.name() == "level")
                            .and_then(|s| s.get::<glib::ValueArray>("peak").ok())
                            .and_then(|a| a.first().and_then(|v| v.get::<f64>().ok()));
                        if let Some(db) = peak {
                            level = Some(((db + 60.0) / 60.0).clamp(0.0, 1.0));
                        }
                    }
                    _ => {}
                }
            }
        }
        (level, problem)
    }

    /// Give an incoming stream its place in the window.
    pub fn show(&self, stream: StreamKey, screen: Screen) {
        if let Some(config) = self.incoming.configs.lock().unwrap().get(&stream) {
            screen.configure(config.clone());
        }
        let screen = Arc::new(screen);
        if let Some(place) = self.incoming.screens.lock().unwrap().get_mut(&stream) {
            *place = Some(screen);
        }
        let _ = self.incoming.want_keyframe.try_send((stream, 0));
    }

    /// Stop everything. The caller still has to leave the session.
    pub async fn stop(&self) {
        let _ = self.commands.send(Command::End).await;
        self.quiet();
    }

    /// Release the devices and drop what is queued.
    fn quiet(&self) {
        *self.sound.lock().unwrap() = None;
        for source in [&self.camera, &self.screen] {
            *source.capture.lock().unwrap() = None;
            source.feed.set_encoders(Vec::new());
        }
        self.outgoing.voices.lock().unwrap().clear();
        self.incoming.voices.lock().unwrap().clear();
        self.incoming.screens.lock().unwrap().clear();
    }

    /// Point the microphone at whoever listens now.
    async fn rebuild_voices(&self) {
        let wanted = self.outgoing.wanted.lock().unwrap().clone();
        let senders = match wanted {
            None => Vec::new(),
            Some(None) => vec![self.session.create_audio_sender(MICROPHONE, None, &[]).await],
            Some(Some(groups)) => match groups.get(&MICROPHONE).and_then(|s| s.split_first()) {
                Some((first, rest)) => {
                    vec![self.session.create_audio_sender(MICROPHONE, Some(*first), rest).await]
                }
                None => Vec::new(),
            },
        };
        *self.outgoing.voices.lock().unwrap() = senders;
    }

    /// Make the encoders the current listeners and camera call for.
    async fn rebuild_pictures(&self, source: &Source, listening: bool) {
        let size = source.feed.size();
        let wanted = self.outgoing.wanted.lock().unwrap().clone();
        let (Some(size), true, Some(wanted), true) = (size, listening, wanted, source.on()) else {
            source.feed.set_encoders(Vec::new());
            return;
        };
        let plans: Vec<(Option<u32>, Vec<u32>, usize)> = match wanted {
            None => vec![(None, Vec::new(), self.outgoing.bitrate.load(Ordering::Relaxed))],
            Some(groups) => {
                let config = self.session.av_config.stream_groups.get(&source.group);
                let rate = |stream: u32| {
                    config
                        .and_then(|c| c.streams.get(&stream))
                        .and_then(|s| s.max_network_bitrate_v2)
                        .unwrap_or(200_000) as usize
                };
                let streams = groups.get(&source.group).cloned().unwrap_or_default();
                plan_streams(&streams, rate)
                    .into_iter()
                    .map(|(s, extra)| (Some(s), extra, rate(s) * 85 / 100))
                    .collect()
            }
        };
        // The old encoders go first, so two never use the chip at once.
        source.feed.set_encoders(Vec::new());
        let mut encoders = Vec::new();
        for (stream, extra, bits) in plans {
            let (w, h) = if source.group == SCREEN {
                video::send_size(size, bits.max(2_000_000))
            } else {
                video::send_size(size, bits)
            };
            let mut sender = self
                .session
                .create_video_sender(source.group, stream, &extra, w as u16, h as u16)
                .await;
            sender.camera_source = FTVideoCameraStatus {
                orientation: VideoRotation::NoRotation,
                source: u8::from(source.group == SCREEN),
                ..Default::default()
            };
            let sender = Mutex::new(sender);
            let out = Arc::clone(&self.outgoing);
            match Encoder::new((w, h), bits, move |p| send_picture(&sender, p, out.clock(), (w, h))) {
                Ok(e) => encoders.push(e),
                Err(e) => log::warn!("calls: can't send video: {e:#}"),
            }
        }
        source.feed.set_encoders(encoders);
    }

    /// Whether the running encoders still fit the bitrate and camera.
    fn pictures_outdated(&self, source: &Source, made_for: Option<(i32, i32)>, direct: bool) -> bool {
        if !source.on() {
            return false;
        }
        let Some(size) = source.feed.size() else { return false };
        let wanted = if direct {
            let bits = self.outgoing.bitrate.load(Ordering::Relaxed);
            video::send_size(size, if source.group == SCREEN { bits.max(2_000_000) } else { bits })
        } else {
            size
        };
        made_for != Some(wanted) || source.feed.failed()
    }
}

/// The sizes encoders were last made for; see [`Call::pictures_outdated`].
fn fitted(call: &Call, source: &Source, direct: bool) -> Option<(i32, i32)> {
    let size = source.feed.size()?;
    if !direct {
        return Some(size);
    }
    let bits = call.outgoing.bitrate.load(Ordering::Relaxed);
    Some(video::send_size(size, if source.group == SCREEN { bits.max(2_000_000) } else { bits }))
}

fn send_picture(sender: &Mutex<VideoSender>, picture: Picture, time: u32, size: (i32, i32)) {
    let mut frames = Vec::with_capacity(picture.slices.len() + 1);
    if let Some(config) = picture.config {
        frames.push(ChannelFrame::Configuration(DecoderConfiguration::from_annex_b_hevc(
            &config,
            false,
            size.0 as u16,
            size.1 as u16,
        )));
    }
    frames.extend(picture.slices.into_iter().map(ChannelFrame::Sample));
    let _runtime = crate::runtime::runtime().enter();
    if let Err(e) = sender.lock().unwrap().send_video_frame(frames, time) {
        log::debug!("calls: picture not sent: {e}");
    }
}

/// Group calls ask for several qualities at once. This computer encodes at
/// most two: the best one and the smallest, which stands in for the rest.
fn plan_streams(streams: &[u32], rate: impl Fn(u32) -> usize) -> Vec<(u32, Vec<u32>)> {
    let mut sorted = streams.to_vec();
    sorted.sort_by_key(|s| rate(*s));
    sorted.dedup();
    match sorted.as_slice() {
        [] => Vec::new(),
        [one] => vec![(*one, Vec::new())],
        [small, middle @ .., best] => vec![(*small, middle.to_vec()), (*best, Vec::new())],
    }
}

/// Runs a call until it ends. Returns why, or `None` when it was hung up here.
async fn run(
    call: std::sync::Weak<Call>,
    mut control: mpsc::Receiver<AVControlCommand>,
    mut commands: mpsc::Receiver<Command>,
    mut keyframes: mpsc::Receiver<(StreamKey, u32)>,
    events: async_channel::Sender<Event>,
    outgoing_ring: bool,
) -> Option<String> {
    let started = Instant::now();
    let mut others: HashSet<u64> = HashSet::new();
    let mut empty_since: Option<Instant> = None;
    let mut asked: HashMap<StreamKey, Instant> = HashMap::new();
    let mut stream_ids: HashMap<StreamKey, u32> = HashMap::new();
    let mut made: [Option<(i32, i32)>; 2] = [None, None];
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        // What has to be redone after this round.
        let mut voices = false;
        let mut pictures = false;
        tokio::select! {
            command = control.recv() => {
                let call = call.upgrade()?;
                match command {
                    None => return Some("The call ended".into()),
                    Some(AVControlCommand::CallFailed) => {
                        call.quiet();
                        return Some("The connection was lost".into());
                    }
                    Some(AVControlCommand::SelectStreams(wanted)) => {
                        log::info!("calls: listeners want {}", if wanted.is_some() { "group streams" } else { "a direct stream" });
                        *call.outgoing.wanted.lock().unwrap() = Some(wanted);
                        voices = true;
                        pictures = true;
                    }
                    Some(AVControlCommand::SelectVideoBitrate(bits)) => {
                        call.outgoing.bitrate.store(bits, Ordering::Relaxed);
                        let direct = matches!(*call.outgoing.wanted.lock().unwrap(), Some(None));
                        if direct && !call.pictures_outdated(&call.camera, made[0], true) {
                            call.camera.feed.set_bitrate(bits);
                        }
                    }
                    Some(AVControlCommand::ActiveParticipants(now)) => {
                        for gone in others.difference(&now) {
                            call.incoming.mixer.lock().unwrap().remove(*gone);
                            call.incoming.voices.lock().unwrap().retain(|k, _| k.0 != *gone);
                            call.incoming.configs.lock().unwrap().retain(|k, _| k.0 != *gone);
                            call.incoming.screens.lock().unwrap().retain(|k, _| k.0 != *gone);
                            let _ = events.send(Event::VideoGone { guid: call.guid.clone(), participant: *gone, group: None }).await;
                        }
                        if !now.is_empty() && !call.connected.swap(true, Ordering::Relaxed) {
                            let _ = events.send(Event::State { guid: call.guid.clone(), state: State::Connected }).await;
                        }
                        empty_since = (now.is_empty() && call.is_connected()).then(Instant::now);
                        others = now;
                        let _ = events.send(Event::People { guid: call.guid.clone() }).await;
                        voices = true;
                        pictures = true;
                    }
                    Some(AVControlCommand::AVControl { participant, data }) => match data {
                        VCControlData::GenerateKeyFrame(want) => {
                            call.source(want.stream_group_id).feed.request_keyframe();
                        }
                        VCControlData::StreamGroupState(groups) => {
                            for group in [CAMERA, SCREEN, WEB_CAMERA] {
                                if groups.get(&group).is_some_and(|s| *s != 1) {
                                    let participant = participant as u64;
                                    call.incoming.screens.lock().unwrap().remove(&(participant, group));
                                    let _ = events.send(Event::VideoGone { guid: call.guid.clone(), participant, group: Some(group) }).await;
                                }
                            }
                        }
                        _ => {}
                    },
                }
            }
            command = commands.recv() => match command {
                Some(Command::Refresh) => pictures = true,
                Some(Command::End) | None => return None,
            },
            Some((stream, id)) = keyframes.recv() => {
                if id != 0 {
                    stream_ids.insert(stream, id);
                }
                // One request a second: an answer is large and takes a moment.
                if asked.get(&stream).is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                    asked.insert(stream, Instant::now());
                    let call = call.upgrade()?;
                    let want = VCControlData::GenerateKeyFrame(VCGenerateKeyFrame {
                        stream_id: stream_ids.get(&stream).copied().unwrap_or_default(),
                        stream_group_id: stream.1,
                        fir_type: 1,
                    });
                    if let Err(e) = call.session.send_control_message(stream.0, want).await {
                        log::warn!("calls: keyframe request failed: {e}");
                    }
                }
            }
            _ = tick.tick() => {
                let call = call.upgrade()?;
                if empty_since.is_some_and(|t| t.elapsed() > EMPTY_GRACE) {
                    call.quiet();
                    return Some("The call ended".into());
                }
                if outgoing_ring && !call.is_connected() && started.elapsed() > RING_TIME {
                    call.quiet();
                    return Some("No answer".into());
                }
                call.incoming.replace_broken_screens();
                let direct = matches!(*call.outgoing.wanted.lock().unwrap(), Some(None));
                pictures = [&call.camera, &call.screen]
                    .iter()
                    .zip(made)
                    .any(|(s, m)| !others.is_empty() && call.pictures_outdated(s, m, direct));
            }
        }
        if !(voices || pictures) {
            continue;
        }
        let call = call.upgrade()?;
        let listening = !others.is_empty();
        if voices {
            if listening {
                call.rebuild_voices().await;
            } else {
                call.outgoing.voices.lock().unwrap().clear();
            }
        }
        if pictures {
            let direct = matches!(*call.outgoing.wanted.lock().unwrap(), Some(None));
            for (source, made) in [&call.camera, &call.screen].into_iter().zip(&mut made) {
                *made = if source.on() && listening { fitted(&call, source, direct) } else { None };
                call.rebuild_pictures(source, listening).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_streams_share_two_encoders() {
        let rate = |s: u32| [32, 60, 110, 220, 440, 876][s as usize] * 1000;
        assert!(plan_streams(&[], rate).is_empty());
        assert_eq!(plan_streams(&[3], rate), vec![(3, vec![])]);
        assert_eq!(plan_streams(&[5, 0], rate), vec![(0, vec![]), (5, vec![])]);
        assert_eq!(plan_streams(&[4, 1, 5, 2, 1], rate), vec![(1, vec![2, 4]), (5, vec![])]);
    }
}
