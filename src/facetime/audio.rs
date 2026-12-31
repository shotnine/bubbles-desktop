//! Call sound: the microphone, everybody else's voices, and the speakers.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::evs;
use super::make;

/// Everything is mixed at this rate, one channel.
pub const MIX_RATE: usize = 48_000;
const MS: usize = MIX_RATE / 1000;
/// Sound handed to the speakers at a time.
const CHUNK: usize = 10 * MS;

/// How much sound is held back to ride out uneven delivery.
const MIN_CUSHION: usize = 60 * MS;
const MAX_CUSHION: usize = 200 * MS;
const CUSHION_STEP: usize = 20 * MS;
/// Sound beyond the cushion by this much is dropped, so delay can't build up.
const SLACK: usize = 120 * MS;
/// Steady playback this long lets the cushion shrink again.
const CALM: usize = 10 * MIX_RATE;

/// One incoming stream waiting to be heard.
struct Voice {
    waiting: VecDeque<i16>,
    playing: bool,
    cushion: usize,
    calm: usize,
}

/// Mixes every incoming stream, smoothing out network jitter.
#[derive(Default)]
pub struct Mixer {
    voices: HashMap<(u64, u32), Voice>,
}

impl Mixer {
    pub fn push(&mut self, stream: (u64, u32), samples: &[i16]) {
        let voice = self.voices.entry(stream).or_insert_with(|| Voice {
            waiting: VecDeque::new(),
            playing: false,
            cushion: MIN_CUSHION,
            calm: 0,
        });
        voice.waiting.extend(samples);
        if voice.waiting.len() > voice.cushion + SLACK {
            let extra = voice.waiting.len() - voice.cushion;
            voice.waiting.drain(..extra);
        }
        if voice.waiting.len() >= voice.cushion {
            voice.playing = true;
        }
    }

    pub fn remove(&mut self, participant: u64) {
        self.voices.retain(|(p, _), _| *p != participant);
    }

    /// The next `count` samples for the speakers; silence when nobody talks.
    pub fn pull(&mut self, count: usize) -> Vec<i16> {
        let mut sum = vec![0i32; count];
        for voice in self.voices.values_mut().filter(|v| v.playing) {
            for out in sum.iter_mut() {
                match voice.waiting.pop_front() {
                    Some(s) => *out += i32::from(s),
                    None => {
                        // Ran dry: collect a larger cushion before resuming.
                        voice.playing = false;
                        voice.calm = 0;
                        voice.cushion = (voice.cushion + CUSHION_STEP).min(MAX_CUSHION);
                        break;
                    }
                }
            }
            voice.calm += count;
            if voice.calm >= CALM {
                voice.calm = 0;
                voice.cushion = (voice.cushion - CUSHION_STEP / 2).max(MIN_CUSHION);
            }
        }
        sum.into_iter()
            .map(|s| s.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
            .collect()
    }
}

/// The kinds of sound a call can carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Voices from Apple devices.
    Evs,
    /// AAC-ELD: voices from older devices and web guests.
    AacEld,
    /// Sound shared along with a screen.
    AacEld48,
}

/// Turns one stream's packets into sound for the mixer.
pub struct Decoder {
    stream: (u64, u32),
    mixer: Arc<Mutex<Mixer>>,
    codec: Codec,
    kind: DecoderKind,
}

enum DecoderKind {
    Evs(evs::Evs, evs::Decoder),
    Aac { pipeline: gst::Pipeline, input: gst_app::AppSrc },
}

impl Decoder {
    pub fn new(
        codec: Codec,
        stream: (u64, u32),
        mixer: &Arc<Mutex<Mixer>>,
        evs: Option<&evs::Evs>,
    ) -> Result<Self> {
        let kind = match codec {
            Codec::Evs => {
                let evs = evs.context("no voice codec added")?;
                DecoderKind::Evs(evs.clone(), evs.decoder(MIX_RATE)?)
            }
            Codec::AacEld => aac(24_000, 1, &[0xf8, 0xec, 0x31, 0x2a, 0xa0, 0x8c, 0x00], stream, mixer)?,
            Codec::AacEld48 => aac(48_000, 2, &[0xf8, 0xe6, 0x51, 0x32, 0xe0, 0x00], stream, mixer)?,
        };
        Ok(Self { stream, mixer: Arc::clone(mixer), codec, kind })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// `lost` counts frames missing just before this packet.
    pub fn packet(&mut self, payload: &[u8], lost: usize) -> Result<()> {
        for _ in 0..lost.min(5) {
            self.frame(None)?;
        }
        for frame in split_frames(payload) {
            self.frame(Some(frame))?;
        }
        Ok(())
    }

    fn frame(&mut self, frame: Option<&[u8]>) -> Result<()> {
        match &mut self.kind {
            DecoderKind::Evs(evs, dec) => {
                let sound = match dec.decode(frame) {
                    Ok(s) => s,
                    Err(e) => {
                        // A frame it can't stomach may leave it unusable.
                        *dec = evs.decoder(MIX_RATE)?;
                        return Err(e);
                    }
                };
                self.mixer.lock().unwrap().push(self.stream, &sound);
            }
            DecoderKind::Aac { input, .. } => {
                if let Some(frame) = frame {
                    let _ = input.push_buffer(gst::Buffer::from_slice(frame.to_vec()));
                }
            }
        }
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let DecoderKind::Aac { pipeline, .. } = &self.kind {
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}

/// A packet holds frames, each after a byte giving its length. A packet that
/// doesn't add up that way is taken as a single bare frame.
pub fn split_frames(payload: &[u8]) -> Vec<&[u8]> {
    let mut frames = Vec::new();
    let mut rest = payload;
    while let Some((&len, tail)) = rest.split_first() {
        let Some((frame, next)) = tail.split_at_checked(usize::from(len)) else {
            return vec![payload];
        };
        if !frame.is_empty() {
            frames.push(frame);
        }
        rest = next;
    }
    frames
}

/// The reverse of [`split_frames`] for one frame.
pub fn wrap_frame(frame: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(frame.len() + 1);
    packet.push(frame.len() as u8);
    packet.extend_from_slice(frame);
    packet
}

fn sound_caps(rate: usize, channels: i32) -> gst::Caps {
    gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("rate", rate as i32)
        .field("channels", channels)
        .field("layout", "interleaved")
        .build()
}

fn samples_of(sample: &gst::Sample) -> Vec<i16> {
    let map = sample.buffer().and_then(|b| b.map_readable().ok());
    map.map(|m| m.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
        .unwrap_or_default()
}

fn to_buffer(samples: &[i16]) -> gst::Buffer {
    gst::Buffer::from_slice(samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>())
}

fn sink(mut on_samples: impl FnMut(Vec<i16>) + Send + 'static) -> gst_app::AppSink {
    gst_app::AppSink::builder()
        .sync(false)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    on_samples(samples_of(&sample));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        )
        .build()
}

fn aac(
    rate: i32,
    channels: i32,
    config: &[u8],
    stream: (u64, u32),
    mixer: &Arc<Mutex<Mixer>>,
) -> Result<DecoderKind> {
    let pipeline = gst::Pipeline::new();
    let input = gst_app::AppSrc::builder()
        .caps(
            &gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("stream-format", "raw")
                .field("framed", true)
                .field("rate", rate)
                .field("channels", channels)
                .field("codec_data", gst::Buffer::from_slice(config.to_vec()))
                .build(),
        )
        .format(gst::Format::Time)
        .is_live(true)
        .do_timestamp(true)
        .build();
    let filter = make("capsfilter")?;
    filter.set_property("caps", sound_caps(MIX_RATE, 1));
    let mixer = Arc::clone(mixer);
    let out = sink(move |s| mixer.lock().unwrap().push(stream, &s));
    let chain = [
        input.clone().upcast(),
        make("fdkaacdec")?,
        make("audioconvert")?,
        make("audioresample")?,
        filter,
        out.upcast(),
    ];
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;
    pipeline.set_state(gst::State::Playing)?;
    Ok(DecoderKind::Aac { pipeline, input })
}

/// A 48 kHz recording as the other side of a call would hear it.
pub fn as_heard(recording: &[i16], evs: &evs::Evs) -> Result<Vec<i16>> {
    // 3 samples in become 2 out.
    let narrow: Vec<i16> = recording
        .chunks_exact(3)
        .flat_map(|c| [c[0], ((i32::from(c[1]) + i32::from(c[2])) / 2) as i16])
        .collect();
    let (mut enc, mut dec) = (evs.encoder()?, evs.decoder(MIX_RATE)?);
    let mut heard = Vec::with_capacity(recording.len());
    for frame in narrow.chunks_exact(evs::SEND_FRAME) {
        heard.extend(dec.decode(Some(&enc.encode(frame)?))?);
    }
    Ok(heard)
}

/// The sound half of a call: records, removes echo, and plays the mix.
pub struct Sound {
    pipeline: gst::Pipeline,
}

impl Sound {
    /// Start recording from `mic` and playing `mixer` to `speaker`.
    /// `on_frame` gets every 20 ms of microphone sound at [`evs::SEND_RATE`].
    pub fn start(
        mic: gst::Element,
        speaker: gst::Element,
        mixer: Arc<Mutex<Mixer>>,
        mut on_heard: impl FnMut(&[i16]) + Send + 'static,
        mut on_frame: impl FnMut(&[i16]) + Send + 'static,
    ) -> Result<Self> {
        let pipeline = gst::Pipeline::new();

        // What the speakers play. The echo remover listens in on it.
        let output = gst_app::AppSrc::builder()
            .caps(&sound_caps(MIX_RATE, 1))
            .format(gst::Format::Time)
            .max_bytes((CHUNK * 2) as u64)
            .block(false)
            .build();
        let mut played = 0u64;
        output.set_callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data(move |src, _| {
                    let sound = mixer.lock().unwrap().pull(CHUNK);
                    on_heard(&sound);
                    let mut buffer = to_buffer(&sound);
                    let time = |samples: u64| {
                        gst::ClockTime::from_nseconds(samples * 1_000_000_000 / MIX_RATE as u64)
                    };
                    if let Some(b) = buffer.get_mut() {
                        b.set_pts(time(played));
                        b.set_duration(time(CHUNK as u64));
                    }
                    played += CHUNK as u64;
                    let _ = src.push_buffer(buffer);
                })
                .build(),
        );
        let echo = match (make("webrtcechoprobe"), make("webrtcdsp")) {
            (Ok(probe), Ok(dsp)) => {
                dsp.set_property("probe", probe.name().as_str());
                Some((probe, dsp))
            }
            _ => {
                log::warn!("calls: no echo removal; GStreamer's webrtcdsp is missing");
                None
            }
        };
        let mut play: Vec<gst::Element> = vec![output.upcast()];
        play.extend(echo.as_ref().map(|(probe, _)| probe.clone()));
        play.extend([make("audioconvert")?, make("audioresample")?, speaker]);
        pipeline.add_many(&play)?;
        gst::Element::link_many(&play)?;

        // The microphone.
        let full = make("capsfilter")?;
        full.set_property("caps", sound_caps(MIX_RATE, 1));
        let small = make("capsfilter")?;
        small.set_property("caps", sound_caps(evs::SEND_RATE, 1));
        let level = make("level")?;
        level.set_property("interval", 100_000_000u64);
        let queue = make("queue")?;
        // Late sound is worthless in a call.
        queue.set_property_from_str("leaky", "downstream");
        queue.set_property("max-size-time", 200_000_000u64);
        let mut pending: Vec<i16> = Vec::new();
        let out = sink(move |samples| {
            pending.extend(samples);
            let mut done = 0;
            for frame in pending.chunks_exact(evs::SEND_FRAME) {
                on_frame(frame);
                done += frame.len();
            }
            pending.drain(..done);
        });
        let mut record = vec![mic, queue, make("audioconvert")?, make("audioresample")?, full];
        record.extend(echo.map(|(_, dsp)| dsp));
        record.extend([level, make("audioconvert")?, make("audioresample")?, small, out.upcast()]);
        pipeline.add_many(&record)?;
        gst::Element::link_many(&record)?;

        let sound = Self { pipeline };
        sound.pipeline.set_state(gst::State::Playing)?;
        Ok(sound)
    }

    pub fn bus(&self) -> Option<gst::Bus> {
        self.pipeline.bus()
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facetime::evs::tests::{installed, rms, tone};

    #[test]
    fn frames_are_split_by_their_length_byte() {
        assert_eq!(split_frames(&[2, 1, 2, 1, 9]), vec![&[1u8, 2][..], &[9]]);
        assert_eq!(split_frames(&wrap_frame(&[7; 61])), vec![&[7u8; 61][..]]);
        // Not length-prefixed: one bare frame.
        assert_eq!(split_frames(&[200, 1, 2]), vec![&[200u8, 1, 2][..]]);
        assert!(split_frames(&[]).is_empty());
    }

    #[test]
    fn mixer_waits_adds_voices_and_never_wraps() {
        let mut mix = Mixer::default();
        mix.push((1, 2), &vec![20_000; MIN_CUSHION / 2]);
        assert_eq!(mix.pull(4), [0; 4], "waits for its cushion");
        mix.push((1, 2), &vec![20_000; MIN_CUSHION / 2]);
        assert_eq!(mix.pull(2), [20_000; 2]);
        mix.push((2, 2), &vec![20_000; MIN_CUSHION]);
        assert_eq!(mix.pull(2), [i16::MAX; 2], "loud voices clip instead of wrapping");
        mix.remove(2);
        assert_eq!(mix.pull(2), [20_000; 2]);
    }

    #[test]
    fn mixer_recovers_from_gaps_and_keeps_delay_short() {
        let mut mix = Mixer::default();
        mix.push((1, 2), &vec![5; MIN_CUSHION]);
        let out = mix.pull(MIN_CUSHION + 10);
        assert_eq!(out[MIN_CUSHION..], [0; 10], "silence when it runs dry");
        mix.push((1, 2), &vec![5; MIN_CUSHION]);
        assert_eq!(mix.pull(1), [0], "then a larger cushion is collected");
        mix.push((1, 2), &vec![5; MIX_RATE * 3]);
        let voice = &mix.voices[&(1, 2)];
        assert_eq!(voice.waiting.len(), voice.cushion, "a backlog is dropped, not played late");
    }

    #[test]
    fn voice_goes_from_microphone_to_speaker() {
        let Some(evs) = installed() else { return };
        gst::init().unwrap();
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        let mut dec = Decoder::new(Codec::Evs, (1, 2), &mixer, Some(&evs)).unwrap();
        let mut enc = evs.encoder().unwrap();
        for frame in tone(evs::SEND_FRAME * 9, evs::SEND_RATE, 440.0).chunks(evs::SEND_FRAME) {
            dec.packet(&wrap_frame(&enc.encode(frame).unwrap()), 0).unwrap();
        }
        let heard = mixer.lock().unwrap().pull(170 * MS);
        assert!(rms(&heard[60 * MS..]) > 4000.0, "level {}", rms(&heard[60 * MS..]));
    }

    #[test]
    fn a_recording_can_be_heard_as_in_a_call() {
        let Some(evs) = installed() else { return };
        let heard = as_heard(&tone(MIX_RATE, MIX_RATE, 440.0), &evs).unwrap();
        assert_eq!(heard.len(), MIX_RATE);
        assert!(rms(&heard[MIX_RATE / 2..]) > 4000.0);
    }

    /// The real pipeline on generated sound: it must keep time, not free-run.
    #[test]
    fn sound_pipeline_keeps_time() {
        gst::init().unwrap();
        let mic = make("audiotestsrc").unwrap();
        mic.set_property("is-live", true);
        let speaker = make("fakesink").unwrap();
        speaker.set_property("sync", true);
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        mixer.lock().unwrap().push((1, 2), &vec![9; MIN_CUSHION]);
        let frames = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&frames);
        let sound = Sound::start(mic, speaker, Arc::clone(&mixer), |_| {}, move |f| {
            seen.lock().unwrap().push(rms(f));
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        drop(sound);
        let frames = frames.lock().unwrap();
        assert!((40..90).contains(&frames.len()), "{} frames in 1.5 s", frames.len());
        assert!(frames.iter().any(|l| *l > 100.0), "the microphone is heard");
        assert!(mixer.lock().unwrap().voices[&(1, 2)].waiting.is_empty(), "the mix was played");
    }

    #[test]
    fn aac_eld_decoders_start() {
        gst::init().unwrap();
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        for codec in [Codec::AacEld, Codec::AacEld48] {
            let mut dec = Decoder::new(codec, (1, 4), &mixer, None).unwrap();
            assert_eq!(dec.codec(), codec);
            dec.packet(&wrap_frame(&[0; 20]), 1).unwrap();
        }
        assert!(Decoder::new(Codec::Evs, (1, 2), &mixer, None).is_err());
    }
}
