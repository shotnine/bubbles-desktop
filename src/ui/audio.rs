//! Voice messages in the conversation: playing them, reading them, and
//! recording new ones in place of the composer.

use super::playback::{self, clock};
use super::*;
use crate::store::Segment;
use crate::{speech, voice};
use gstreamer as gst;
use gst::prelude::*;
use std::time::Duration;

struct Playing {
    path: String,
    /// Missing while the file is being made playable.
    player: Option<gst::Element>,
}

thread_local! {
    /// The one sound playing or paused. Kept here and not in its bubble, which
    /// is made anew whenever the conversation changes.
    static NOW: RefCell<Option<Playing>> = const { RefCell::new(None) };
    /// The speeds chosen for single sounds, until Bubbles is closed.
    static CHOSEN: RefCell<HashMap<String, f64>> = RefCell::default();
    /// Attachments being transcribed.
    static BUSY: RefCell<HashSet<String>> = RefCell::default();
    /// Transcripts on screen, which follow the sound at their path.
    static READERS: RefCell<Vec<(String, glib::WeakRef<gtk::Label>, Rc<Vec<Segment>>)>> = RefCell::default();
}

/// The speed the sound at `path` plays at: that of all sounds if it is to be
/// remembered, or else what was chosen for this one.
fn speed_of(path: &str) -> f64 {
    let prefs = playback::prefs();
    if prefs.remember {
        return prefs.sounds;
    }
    CHOSEN.with_borrow(|c| c.get(path).copied().unwrap_or(1.0))
}

/// A video is about to play.
pub(super) fn pause() {
    NOW.with_borrow(|n| {
        if let Some(player) = n.as_ref().and_then(|n| n.player.as_ref()) {
            let _ = player.set_state(gst::State::Paused);
        }
    });
}

pub(super) fn stop_playing() {
    if let Some(player) = NOW.take().and_then(|n| n.player) {
        let _ = player.set_state(gst::State::Null);
    }
}

/// Runs `with` on the player of `path`, if that is what's playing.
fn on_player<T>(path: &str, with: impl FnOnce(&gst::Element) -> T) -> Option<T> {
    NOW.with_borrow(|n| n.as_ref().filter(|n| n.path == path).and_then(|n| n.player.as_ref()).map(with))
}

/// The controls of one sound.
#[derive(Clone)]
struct Player {
    path: Rc<String>,
    play: gtk::Button,
    bar: gtk::Scale,
    time: gtk::Label,
    speed: gtk::MenuButton,
    seconds: Rc<Cell<f64>>,
}

impl Player {
    fn new(path: &str) -> Self {
        let seconds = voice::caf_seconds(std::path::Path::new(path)).unwrap_or(0.0);
        let play = gtk::Button::builder()
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Play")
            .valign(gtk::Align::Center)
            .css_classes(["circular", "flat"])
            .build();
        let bar = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        bar.set_size_request(130, -1);
        bar.set_hexpand(true);
        let time = gtk::Label::builder().css_classes(["numeric", "caption"]).build();
        time.set_label(&if seconds > 0.0 { clock(seconds) } else { "–:––".into() });
        let (now, mine) = (path.to_string(), path.to_string());
        let speed = playback::speed_button(false, move || speed_of(&now), move |speed| {
            CHOSEN.with_borrow_mut(|c| c.insert(mine.clone(), speed));
            let all = playback::prefs().remember;
            if all {
                playback::change_prefs(|p| p.sounds = speed);
            }
            NOW.with_borrow(|n| {
                let player = n.as_ref().filter(|n| all || n.path == mine).and_then(|n| n.player.as_ref());
                if let Some(player) = player {
                    playback::seek(player, playback::position(player).unwrap_or(0.0), speed);
                }
            });
        });
        let this = Self { path: Rc::new(path.to_string()), play, bar, time, speed, seconds: Rc::new(Cell::new(seconds)) };
        let p = this.clone();
        this.play.connect_clicked(move |_| p.toggle());
        let p = this.clone();
        this.bar.connect_change_value(move |_, _, to| {
            p.play_from(to.clamp(0.0, 1.0) * p.seconds.get());
            glib::Propagation::Proceed
        });
        let p = this.clone();
        this.play.connect_map(move |_| {
            p.speed.set_label(&playback::speed_name(speed_of(&p.path)));
            if on_player(&p.path, |_| ()).is_some() {
                p.follow();
            }
        });
        this
    }

    fn append_to(&self, row: &gtk::Box) {
        row.append(&self.play);
        row.append(&self.bar);
        row.append(&self.time);
        row.append(&self.speed);
        // SAFETY: read back in `find_player` as the same type.
        unsafe { self.speed.set_data(PLAYER, self.clone()) };
    }

    /// Jump to a moment. A sound that isn't playing starts there.
    fn play_from(&self, at: f64) {
        if on_player(&self.path, |player| playback::seek(player, at, speed_of(&self.path))).is_none() {
            self.start(at);
        }
    }

    fn toggle(&self) {
        let known = on_player(&self.path, |player| {
            let to = if playback::is_playing(player) { gst::State::Paused } else { gst::State::Playing };
            let _ = player.set_state(to);
        });
        if known.is_some() {
            return self.follow();
        }
        self.start(0.0);
    }

    fn start(&self, from: f64) {
        stop_playing();
        super::floating::pause();
        self.speed.set_label(&playback::speed_name(speed_of(&self.path)));
        let path = self.path.to_string();
        NOW.set(Some(Playing { path: path.clone(), player: None }));
        let this = self.clone();
        gtk_bridge::spawn(speech::playable(PathBuf::from(&path)), move |file| {
            // Something else was started in the meantime.
            if !NOW.with_borrow(|n| n.as_ref().is_some_and(|n| n.path == path && n.player.is_none())) {
                return;
            }
            let started = file.and_then(|file| {
                crate::video::ensure_gst_init();
                let player = gst::ElementFactory::make("playbin").build()?;
                player.set_property("uri", glib::filename_to_uri(file, None)?.as_str());
                player.set_property("video-sink", gst::ElementFactory::make("fakesink").build()?);
                playback::keep_pitch(&player);
                if from > 0.0 || speed_of(&path) != 1.0 {
                    // It can only jump once it knows the file.
                    player.set_state(gst::State::Paused)?;
                    let _ = player.state(gst::ClockTime::from_mseconds(500));
                    playback::seek(&player, from, speed_of(&path));
                }
                player.set_state(gst::State::Playing)?;
                Ok(player)
            });
            match started {
                Ok(player) => {
                    NOW.set(Some(Playing { path, player: Some(player) }));
                    this.follow();
                }
                Err(e) => {
                    stop_playing();
                    this.time.set_label("Can't play this");
                    log::warn!("a sound can't be played: {e:#}");
                }
            }
        });
    }

    /// Show where the sound is, for as long as it plays.
    fn follow(&self) {
        let (play, bar, time) = (self.play.downgrade(), self.bar.downgrade(), self.time.downgrade());
        let (path, seconds) = (self.path.clone(), self.seconds.clone());
        let step = move || {
            let (Some(play), Some(bar), Some(time)) = (play.upgrade(), bar.upgrade(), time.upgrade()) else {
                return false;
            };
            let state = on_player(&path, |player| {
                let over = player
                    .bus()
                    .and_then(|b| b.pop_filtered(&[gst::MessageType::Eos, gst::MessageType::Error]))
                    .map(|m| m.type_() == gst::MessageType::Eos);
                (over, playback::is_playing(player), playback::position(player), playback::length(player))
            });
            let playing = match state {
                Some((None, playing, at, long)) => {
                    if let Some(long) = long.filter(|l| *l > 0.0) {
                        seconds.set(long);
                    }
                    if let Some(at) = at.filter(|_| seconds.get() > 0.0) {
                        bar.set_value(at / seconds.get());
                        time.set_label(&clock(at));
                        tell_readers(&path, Some((at * 1000.0) as i64));
                    }
                    playing
                }
                over => {
                    if over.is_some() {
                        stop_playing();
                    }
                    if let Some((Some(true), ..)) = over {
                        play_after(&play, &path);
                    }
                    bar.set_value(0.0);
                    time.set_label(&clock(seconds.get()));
                    tell_readers(&path, None);
                    false
                }
            };
            play.set_icon_name(if playing { "media-playback-pause-symbolic" } else { "media-playback-start-symbolic" });
            play.set_tooltip_text(Some(if playing { "Pause" } else { "Play" }));
            playing && play.is_mapped()
        };
        if step() {
            glib::timeout_add_local(Duration::from_millis(100), move || {
                if step() { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
            });
        }
    }
}

/// At the end of the sound at `path`: go on with the next one of the chat.
fn play_after(near: &gtk::Button, path: &str) {
    if !playback::prefs().next {
        return;
    }
    let Some(chat) = super::media::find_lightbox_host(near.upcast_ref()) else { return };
    // SAFETY: only `audio_widget` stores something under this name, a `Player`.
    let all = unsafe { playback::stored_under::<Player>(chat.upcast_ref(), IN_CHAT) };
    if let Some(next) = playback::after(all, |p| *p.path == path) {
        // At the same speed, like one long message.
        let speed = speed_of(path);
        CHOSEN.with_borrow_mut(|c| c.insert(next.path.to_string(), speed));
        next.start(0.0);
    }
}

/// Mark what is being said at `at` (milliseconds) in the transcripts of the
/// sound at `path`.
fn tell_readers(path: &str, at: Option<i64>) {
    let readers: Vec<_> = READERS.with_borrow_mut(|all| {
        all.retain(|(_, label, _)| label.upgrade().is_some());
        all.iter().filter(|(p, _, _)| p == path).filter_map(|(_, l, said)| Some((l.upgrade()?, said.clone()))).collect()
    });
    for (label, said) in readers {
        let text = marked(&said, at.and_then(|at| said.iter().rposition(|s| s.from_ms <= at)));
        if label.label() != text {
            // All of it, once it is read along.
            if at.is_some() && label.lines() > 0 {
                label.set_lines(-1);
                label.set_ellipsize(gtk::pango::EllipsizeMode::None);
            }
            label.set_markup(&text);
        }
    }
}

/// A transcript with each piece a link to its moment, and the one being said
/// in bold.
fn marked(said: &[Segment], now: Option<usize>) -> String {
    let pieces = said.iter().enumerate().map(|(i, s)| {
        let text = glib::markup_escape_text(&s.text);
        let text = if now == Some(i) { format!("<b>{text}</b>") } else { text.to_string() };
        format!("<a href=\"{}\" title=\"Play from {}\">{text}</a>", s.from_ms, clock(s.from_ms as f64 / 1000.0))
    });
    pieces.collect::<Vec<_>>().join(" ")
}

/// Make a transcript follow its sound, and start it where it is clicked.
fn read_along(label: &gtk::Label, path: &str, said: &[Segment]) {
    label.set_markup(&marked(said, None));
    READERS.with_borrow_mut(|r| r.push((path.to_string(), label.downgrade(), Rc::new(said.to_vec()))));
    let path = path.to_string();
    label.connect_activate_link(move |label, moment| {
        // The player of this sound, in the same message.
        let mut near = label.parent();
        let player = std::iter::from_fn(|| {
            let here = near.take()?;
            near = here.parent();
            Some(here)
        })
        .take(4)
        .find_map(|w| find_player(&w, &path));
        if let (Some(player), Ok(ms)) = (player, moment.parse::<f64>()) {
            player.play_from(ms / 1000.0);
        }
        glib::Propagation::Stop
    });
}

const PLAYER: &str = "bubbles-player";
/// A sound of the chat, not one about to be sent.
const IN_CHAT: &str = "bubbles-sound";

fn find_player(root: &gtk::Widget, path: &str) -> Option<Player> {
    // SAFETY: only `append_to` stores something under this name, a `Player`.
    let here = unsafe { root.data::<Player>(PLAYER).map(|p| p.as_ref().clone()) };
    if let Some(player) = here.filter(|p| *p.path == path) {
        return Some(player);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_player(&c, path) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

/// A sound file in the conversation.
pub(super) fn audio_widget(att: &StoredAttachment, own: bool) -> gtk::Widget {
    let bubble = bubble_box(own);
    bubble.add_css_class("audio");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let player = Player::new(att.local_path.as_deref().unwrap_or_default());
    player.append_to(&row);
    // SAFETY: read back in `play_after` as the same type.
    unsafe { row.set_data(IN_CHAT, player) };
    // Music and the like keep their name.
    if let Some(name) = att.name.as_deref().filter(|n| *n != voice::NAME) {
        let name = gtk::Label::builder()
            .label(name)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .max_width_chars(28)
            .css_classes(["caption"])
            .build();
        bubble.append(&name);
    }
    bubble.append(&row);
    bubble.upcast()
}

/// What is said in a recording, or the button that finds out.
pub(super) fn transcript_part(att: &StoredAttachment, own: bool) -> Option<gtk::Widget> {
    if !(att.is_audio() || att.is_video()) || (att.local_path.is_none() && att.cloud_record.is_none()) {
        return None;
    }
    let guid = att.guid.as_ref()?;
    let side = if own { gtk::Align::End } else { gtk::Align::Start };
    if BUSY.with_borrow(|b| b.contains(guid)) {
        let part = gtk::Box::builder().spacing(6).halign(side).css_classes(["transcript"]).build();
        part.append(&gtk::Spinner::builder().spinning(true).build());
        part.append(&gtk::Label::new(Some("Transcribing…")));
        return Some(part.upcast());
    }
    if let Some(said) = att.transcript.as_ref().filter(|s| !s.is_empty()) {
        let text = Segment::whole(said);
        let label = gtk::Label::builder()
            .label(&text)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .max_width_chars(42)
            .selectable(true)
            .css_classes(["transcript"])
            .halign(side)
            .build();
        if let Some(path) = att.local_path.as_deref().filter(|_| att.is_audio()) {
            read_along(&label, path, said);
        }
        if text.chars().count() < 400 {
            return Some(label.upcast());
        }
        label.set_lines(6);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let more = gtk::Button::builder().label("Show All").halign(side).css_classes(["flat", "caption"]).build();
        let all = label.clone();
        more.connect_clicked(move |more| {
            all.set_lines(-1);
            all.set_ellipsize(gtk::pango::EllipsizeMode::None);
            more.set_visible(false);
        });
        let part = gtk::Box::new(gtk::Orientation::Vertical, 0);
        part.append(&label);
        part.append(&more);
        return Some(part.upcast());
    }
    let again = att.transcript.is_some();
    let ask = gtk::Button::builder()
        .label(if again { "Listen Closer" } else { "Transcribe" })
        .halign(side)
        .css_classes(["flat", "caption", "transcribe"])
        .build();
    ask.set_action_name(Some("msg.transcribe"));
    ask.set_action_target_value(Some(&guid.to_variant()));
    if !again {
        return Some(ask.upcast());
    }
    ask.set_tooltip_text(Some("Try to make out faint voices. Some words may be guesses."));
    let part = gtk::Box::builder().spacing(4).halign(side).build();
    part.append(&gtk::Label::builder().label("No clear speech").css_classes(["transcript"]).build());
    part.append(&ask);
    Some(part.upcast())
}

/// The words of a video, and the attachment they are of. Those still being
/// worked out are in [`speech::live`].
#[derive(Clone, Default)]
pub(super) struct Captions {
    said: Option<Vec<Segment>>,
    guid: Option<String>,
}

impl Captions {
    pub(super) fn of(att: &StoredAttachment) -> Self {
        Self { said: att.transcript.clone(), guid: att.guid.clone() }
    }

    /// The attachment to transcribe now that it plays, if that's wanted.
    pub(super) fn missing(&self) -> Option<&str> {
        let known = |g: &&str| speech::live(g).is_some_and(|l| l.over && !l.said.is_empty());
        self.guid.as_deref().filter(|g| self.said.is_none() && speech::captions_on() && !known(g))
    }

    /// Whether there are some, or will be.
    pub(super) fn any(&self) -> bool {
        self.said.as_ref().is_some_and(|s| !s.is_empty())
            || self.missing().is_some()
            || self.guid.as_deref().is_some_and(|g| speech::live(g).is_some())
    }

    /// What to show at `at` (milliseconds).
    fn at(&self, at: i64) -> String {
        let live = self.guid.as_deref().filter(|_| self.said.is_none()).and_then(speech::live);
        let (said, over) = match (&self.said, &live) {
            (Some(said), _) => (said.as_slice(), true),
            (None, Some(live)) => (live.said.as_slice(), live.over),
            (None, None) => return String::new(),
        };
        match said.iter().find(|s| (s.from_ms..s.to_ms).contains(&at)) {
            Some(now) => now.text.clone(),
            // Not that far yet.
            None if !over && said.last().is_none_or(|s| s.to_ms <= at) => "Listening…".into(),
            None => String::new(),
        }
    }
}

/// Shows the words of a video as they are said, under the picture.
pub(super) fn follow_captions(label: &gtk::Label, player: &gst::Element, captions: Rc<RefCell<Captions>>) {
    label.set_visible(captions.borrow().any());
    let (label, player) = (label.downgrade(), player.downgrade());
    glib::timeout_add_local(Duration::from_millis(150), move || {
        let (Some(label), Some(player)) = (label.upgrade(), player.upgrade()) else { return glib::ControlFlow::Break };
        // Taken off the window: the viewer was closed.
        if label.root().is_none() {
            return glib::ControlFlow::Break;
        }
        if let Some(at) = player.query_position::<gst::ClockTime>() {
            label.set_text(&captions.borrow().at(at.mseconds() as i64));
        }
        glib::ControlFlow::Continue
    });
}

/// The voice message being made, and the bar that shows it.
#[derive(Default)]
pub(super) struct Recording {
    recorder: Option<voice::Recorder>,
    /// Recorded and ready to be sent.
    file: Option<PathBuf>,
    /// Told apart from later ones by the clock.
    number: u64,
}

impl Recording {
    pub(super) fn is_running(&self) -> bool {
        self.recorder.is_some()
    }
}

impl Ui {
    pub(super) fn transcribe_clicked(&self, guid: &str) {
        let att = self.current_attachments.borrow().values().flatten().find(|a| a.guid.as_deref() == Some(guid)).cloned();
        if let Some(att) = att {
            self.transcribe(&att, false);
        }
    }

    /// `playing`: for captions of a video that was just started. Nobody asked
    /// for those, so a problem only goes to the log.
    pub(super) fn transcribe(&self, att: &StoredAttachment, playing: bool) {
        let Some(guid) = att.guid.as_deref() else { return };
        if !BUSY.with_borrow_mut(|b| b.insert(guid.to_string())) {
            return;
        }
        self.redraw();
        let closely = att.transcript.is_some();
        let (ui, guid) = (self.clone(), guid.to_string());
        let over = move |ui: &Ui, problem: Option<(&str, String)>, guid: &str| {
            BUSY.with_borrow_mut(|b| b.remove(guid));
            ui.redraw();
            match problem {
                Some((what, why)) if playing => log::warn!("captions: {what}: {why}"),
                Some((what, why)) => ui.tell(what, &why),
                None => {}
            }
        };
        self.with_file(att, move |file| {
            let path = match file {
                Ok(path) => PathBuf::from(path),
                Err(e) => return over(&ui, Some(("Can't Download This", e)), &guid),
            };
            let (store, key) = (ui.store.clone(), guid.clone());
            gtk_bridge::spawn(
                async move {
                    let said = if playing {
                        speech::transcribe_playing(&path, &key).await?
                    } else if closely {
                        speech::transcribe_closely(&path).await?
                    } else {
                        speech::transcribe(&path).await?
                    };
                    store.set_transcript(key, said).await
                },
                move |done| over(&ui, done.err().map(|e| ("Can't Transcribe This", format!("{e:#}"))), &guid),
            );
        });
    }

    pub(super) fn redraw(&self) {
        self.force_rebuild.set(true);
        self.schedule_refresh();
    }

    /// Record a voice message for the open chat, in place of the composer.
    pub(super) fn start_recording(&self) {
        let Some(chat) = self.open_summary.borrow().clone() else { return };
        if self.recording.borrow().recorder.is_some() || self.recording.borrow().file.is_some() {
            return;
        }
        stop_playing();
        let source = if std::env::var_os("BUBBLES_DEMO").is_some() { "audiotestsrc" } else { voice::MICROPHONE };
        let recorder = match voice::Recorder::start(source) {
            Ok(r) => r,
            Err(e) => return self.tell("Can't Record", &format!("{e:#}")),
        };
        let number = {
            let mut now = self.recording.borrow_mut();
            now.recorder = Some(recorder);
            now.number += 1;
            now.number
        };
        let button = |icon: &str, tip: &str, classes: &[&str]| {
            let b = gtk::Button::builder().icon_name(icon).tooltip_text(tip).valign(gtk::Align::Center).build();
            b.set_css_classes(classes);
            b
        };
        let cancel = button("user-trash-symbolic", "Delete", &["circular", "flat"]);
        let whom = gtk::Label::builder()
            .label(format!("To {}", chat_title(&chat, &self.handles, &self.contacts.borrow())))
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(16)
            .css_classes(["caption", "dim-label"])
            .build();
        let middle = gtk::Box::builder().spacing(8).hexpand(true).build();
        let level = gtk::LevelBar::builder().hexpand(true).valign(gtk::Align::Center).build();
        let time = gtk::Label::builder().label("0:00").css_classes(["numeric", "recording"]).build();
        middle.append(&time);
        middle.append(&level);
        let stop = button("media-playback-stop-symbolic", "Stop and Listen", &["circular", "stop"]);
        let send = button("ob-send-symbolic", "Send", &["circular", "send", "armed"]);
        clear_box(&self.recording_bar);
        for w in [cancel.upcast_ref::<gtk::Widget>(), middle.upcast_ref(), whom.upcast_ref(), stop.upcast_ref(), send.upcast_ref()] {
            self.recording_bar.append(w);
        }
        self.show_recording_bar(true);

        let ui = self.clone();
        cancel.connect_clicked(move |_| ui.drop_recording());
        let (ui, send2) = (self.clone(), send.clone());
        stop.connect_clicked(move |stop| {
            stop.set_visible(false);
            // There is nothing to send until the file is written.
            send2.set_sensitive(false);
            let (middle, send) = (middle.clone(), send2.clone());
            ui.finish_recording(move |_, file| {
                send.set_sensitive(true);
                clear_box(&middle);
                Player::new(&file.to_string_lossy()).append_to(&middle);
            });
        });
        let ui = self.clone();
        send.connect_clicked(move |send| {
            send.set_sensitive(false);
            let chat = chat.clone();
            ui.finish_recording(move |ui, file| {
                stop_playing();
                ui.recording.borrow_mut().file = None;
                ui.show_recording_bar(false);
                let att = PendingAttachment { path: file, name: voice::NAME.into(), mime: voice::MIME.into() };
                ui.send_file(&chat, att, String::new());
            });
        });

        let ui = self.clone();
        glib::timeout_add_local(Duration::from_millis(80), move || {
            let problem = {
                let now = ui.recording.borrow();
                let Some(r) = now.recorder.as_ref().filter(|_| now.number == number) else {
                    return glib::ControlFlow::Break;
                };
                time.set_label(&clock(r.seconds().floor()));
                level.set_value(r.level());
                r.problem()
            };
            if let Some(problem) = problem {
                ui.drop_recording();
                ui.tell("Can't Record", &problem);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn show_recording_bar(&self, on: bool) {
        self.compose.set_visible(!on);
        self.recording_bar.set_visible(on);
    }

    /// Throw the recording away.
    pub(super) fn drop_recording(&self) {
        stop_playing();
        let (recorder, file) = {
            let mut now = self.recording.borrow_mut();
            now.number += 1;
            (now.recorder.take(), now.file.take())
        };
        drop(recorder);
        if let Some(file) = file {
            let _ = std::fs::remove_file(file);
        }
        self.show_recording_bar(false);
    }

    /// Stop the microphone and hand over the file, which stays in `recording`
    /// until it's sent or thrown away.
    fn finish_recording(&self, then: impl FnOnce(&Ui, PathBuf) + 'static) {
        let (recorder, file, number) = {
            let mut now = self.recording.borrow_mut();
            (now.recorder.take(), now.file.clone(), now.number)
        };
        if let Some(file) = file {
            return then(self, file);
        }
        let Some(recorder) = recorder else { return };
        let to = glib::user_data_dir().join("bubbles/attachments").join(format!("voice-{}.caf", glib::uuid_string_random()));
        let ui = self.clone();
        gtk_bridge::spawn(
            async move {
                tokio::task::spawn_blocking(move || voice::save(&recorder.finish(), &to).map(|()| to)).await?
            },
            move |saved: anyhow::Result<PathBuf>| match saved {
                // Thrown away while it was being written.
                Ok(file) if ui.recording.borrow().number != number => {
                    let _ = std::fs::remove_file(file);
                }
                Ok(file) => {
                    ui.recording.borrow_mut().file = Some(file.clone());
                    then(&ui, file);
                }
                Err(e) => {
                    ui.drop_recording();
                    ui.tell("Can't Record", &format!("{e:#}"));
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said() -> Vec<Segment> {
        let piece = |from_ms, to_ms, text: &str| Segment { from_ms, to_ms, text: text.into() };
        vec![piece(500, 2000, "Tom & I"), piece(2000, 4000, "are here")]
    }

    #[test]
    fn captions_follow_the_player() {
        let captions = Captions { said: Some(said()), guid: Some("nobody".into()) };
        assert_eq!((captions.at(0), captions.at(2600), captions.at(4500)), (String::new(), "are here".into(), String::new()));
        assert!(captions.missing().is_none(), "already there");
        assert_eq!(Captions::default().at(600), "");
    }

    #[test]
    fn a_transcript_marks_what_is_said() {
        let text = marked(&said(), Some(1));
        assert!(text.contains(">Tom &amp; I</a> <a href=\"2000\" title=\"Play from 0:02\"><b>are here</b></a>"), "{text}");
        assert!(!marked(&said(), None).contains("<b>"));
    }
}
