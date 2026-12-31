//! What the sound and video players share, and the video viewer's controls.

use super::*;
use gst::prelude::*;
use gstreamer as gst;
use std::time::Duration;

const SPEEDS: [f64; 9] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
/// How far the buttons and arrow keys jump, in seconds.
const JUMP: f64 = 5.0;

/// How things play, kept in `playback.ini`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Prefs {
    /// Whether a speed is kept for the next ones; otherwise each starts at 1×.
    pub(super) remember: bool,
    /// The speed of voice messages and other sounds, if kept.
    pub(super) sounds: f64,
    pub(super) videos: f64,
    /// Videos start over at the end.
    pub(super) repeat: bool,
    /// At the end, the next sound or video of the chat follows.
    pub(super) next: bool,
}

const GROUP: &str = "Playback";

impl Prefs {
    fn read(file: &glib::KeyFile) -> Self {
        let speed = |key| file.double(GROUP, key).ok().filter(|s| SPEEDS.contains(s)).unwrap_or(1.0);
        Self {
            remember: file.boolean(GROUP, "remember").unwrap_or(false),
            sounds: speed("sounds"),
            videos: speed("videos"),
            repeat: file.boolean(GROUP, "repeat").unwrap_or(true),
            next: file.boolean(GROUP, "next").unwrap_or(true),
        }
    }

    fn write(&self) -> glib::KeyFile {
        let file = glib::KeyFile::new();
        file.set_boolean(GROUP, "remember", self.remember);
        file.set_double(GROUP, "sounds", self.sounds);
        file.set_double(GROUP, "videos", self.videos);
        file.set_boolean(GROUP, "repeat", self.repeat);
        file.set_boolean(GROUP, "next", self.next);
        file
    }
}

thread_local! {
    static PREFS: Cell<Option<Prefs>> = const { Cell::new(None) };
}

fn prefs_file() -> std::path::PathBuf {
    glib::user_data_dir().join("bubbles").join("playback.ini")
}

pub(super) fn prefs() -> Prefs {
    PREFS.get().unwrap_or_else(|| {
        let file = glib::KeyFile::new();
        // There is none until something is changed.
        let _ = file.load_from_file(prefs_file(), glib::KeyFileFlags::NONE);
        let prefs = Prefs::read(&file);
        PREFS.set(Some(prefs));
        prefs
    })
}

pub(super) fn change_prefs(change: impl FnOnce(&mut Prefs)) {
    let mut new = prefs();
    change(&mut new);
    if new == prefs() {
        return;
    }
    PREFS.set(Some(new));
    if let Err(e) = new.write().save_to_file(prefs_file()) {
        log::warn!("the playback choices can't be saved: {e}");
    }
}

/// Everything stored as `key` on the widgets under `root` that are shown, from
/// top to bottom.
///
/// # Safety
/// All of it has to be of type `T`.
pub(super) unsafe fn stored_under<T: Clone + 'static>(root: &gtk::Widget, key: &str) -> Vec<T> {
    let (mut found, mut left) = (Vec::new(), vec![root.clone()]);
    while let Some(widget) = left.pop() {
        if !widget.is_mapped() {
            continue;
        }
        // SAFETY: promised by the caller.
        found.extend(unsafe { widget.data::<T>(key).map(|d| d.as_ref().clone()) });
        let mut child = widget.last_child();
        while let Some(c) = child {
            child = c.prev_sibling();
            left.push(c);
        }
    }
    found
}

/// The one after the one that `is` it.
pub(super) fn after<T>(all: Vec<T>, is: impl Fn(&T) -> bool) -> Option<T> {
    let mut all = all.into_iter();
    all.find(is)?;
    all.next()
}

pub(super) fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    if s >= 3600 {
        return format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
    }
    format!("{}:{:02}", s / 60, s % 60)
}

fn seconds(t: Option<gst::ClockTime>) -> Option<f64> {
    t.map(|t| t.nseconds() as f64 / 1e9)
}

pub(super) fn position(player: &gst::Element) -> Option<f64> {
    seconds(player.query_position())
}

pub(super) fn length(player: &gst::Element) -> Option<f64> {
    seconds(player.query_duration()).filter(|l| *l > 0.0)
}

pub(super) fn is_playing(player: &gst::Element) -> bool {
    let (_, state, next) = player.state(gst::ClockTime::ZERO);
    state == gst::State::Playing || next == gst::State::Playing
}

/// Go to `at` seconds and carry on at `speed`.
pub(super) fn seek(player: &gst::Element, at: f64, speed: f64) {
    let at = gst::ClockTime::from_nseconds((at.max(0.0) * 1e9) as u64);
    let flags = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE;
    if let Err(e) = player.seek(speed, flags, gst::SeekType::Set, at, gst::SeekType::None, gst::ClockTime::NONE) {
        log::debug!("cannot seek: {e}");
    }
}

/// Voices keep their pitch when the speed changes.
pub(super) fn keep_pitch(player: &gst::Element) {
    if let Ok(filter) = gst::ElementFactory::make("scaletempo").build() {
        player.set_property("audio-filter", filter);
    }
}

/// A button that shows the speed and opens a menu to choose it, and what
/// happens at the end.
pub(super) fn speed_button(videos: bool, now: impl Fn() -> f64 + 'static, pick: impl Fn(f64) + 'static) -> gtk::MenuButton {
    let button = gtk::MenuButton::builder()
        .label(speed_name(now()))
        .always_show_arrow(false)
        .tooltip_text("Speed")
        .valign(gtk::Align::Center)
        .css_classes(["flat", "numeric", "speed"])
        .build();
    let pick = Rc::new(pick);
    button.set_create_popup_func(move |button| {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let popover = gtk::Popover::builder().child(&list).css_classes(["speed-menu"]).build();
        for speed in SPEEDS {
            let choice = gtk::Button::builder().label(speed_name(speed)).css_classes(["flat", "numeric"]).build();
            if speed == now() {
                choice.add_css_class("chosen");
            }
            let (pick, popover, button) = (pick.clone(), popover.downgrade(), button.downgrade());
            choice.connect_clicked(move |_| {
                pick(speed);
                if let Some(button) = button.upgrade() {
                    button.set_label(&speed_name(speed));
                }
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
            });
            list.append(&choice);
        }
        list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let check = |name: &str, on: bool, set: fn(&mut Prefs, bool)| {
            let button = gtk::CheckButton::builder().label(name).active(on).build();
            button.connect_toggled(move |c| change_prefs(|p| set(p, c.is_active())));
            list.append(&button);
        };
        check("Remember Speed", prefs().remember, |p, on| p.remember = on);
        if videos {
            check("Repeat", prefs().repeat, |p, on| p.repeat = on);
        }
        check("Play Next", prefs().next, |p, on| p.next = on);
        button.set_popover(Some(&popover));
    });
    button
}

/// "1×", "1.25×"
pub(super) fn speed_name(speed: f64) -> String {
    format!("{speed}×")
}

pub(super) fn button(icon: &str, tip: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tip).valign(gtk::Align::Center).css_classes(["circular", "flat"]).build()
}

/// A video in a chat, to play after the one before it.
#[derive(Clone)]
pub(super) struct InChat {
    pub(super) path: String,
    pub(super) captions: super::audio::Captions,
    /// Asks for captions, if there are none.
    pub(super) prepare: Rc<dyn Fn()>,
}

const IN_CHAT: &str = "bubbles-video";

impl InChat {
    pub(super) fn put_on(self, widget: &gtk::Widget) {
        // SAFETY: read back in `Playing::play_next` as the same type.
        unsafe { widget.set_data(IN_CHAT, self) };
    }
}

/// A video that plays, wherever it is shown.
#[derive(Clone)]
pub(super) struct Playing {
    pub(super) player: gst::Element,
    pub(super) picture: super::rotated::Rotated,
    pub(super) captions: Rc<RefCell<super::audio::Captions>>,
    path: Rc<RefCell<String>>,
    /// Around the chat it is from.
    host: glib::WeakRef<gtk::Overlay>,
    speed: Rc<Cell<f64>>,
    /// Played to the end: playing again starts over.
    ended: Rc<Cell<bool>>,
    /// Just started, at normal speed: it can't go faster before it is open.
    fresh: Rc<Cell<bool>>,
}

impl Playing {
    pub(super) fn new(
        player: gst::Element,
        picture: super::rotated::Rotated,
        host: &gtk::Overlay,
        path: &str,
        captions: super::audio::Captions,
    ) -> Self {
        Self {
            player,
            picture,
            captions: Rc::new(RefCell::new(captions)),
            path: Rc::new(RefCell::new(path.into())),
            host: host.downgrade(),
            speed: Rc::new(Cell::new(if prefs().remember { prefs().videos } else { 1.0 })),
            ended: Rc::default(),
            fresh: Rc::new(Cell::new(true)),
        }
    }

    fn go(&self, at: f64) {
        self.ended.set(false);
        seek(&self.player, at, self.speed.get());
    }

    /// Go on with the next video of the chat, in the same place.
    fn play_next(&self) -> bool {
        let Some(host) = self.host.upgrade() else { return false };
        // SAFETY: only `put_on` stores something under this name.
        let all = unsafe { stored_under::<InChat>(host.upcast_ref(), IN_CHAT) };
        let Some(next) = after(all, |v| v.path == *self.path.borrow()) else { return false };
        let Ok(uri) = glib::filename_to_uri(&next.path, None) else { return false };
        (next.prepare)();
        let _ = self.player.set_state(gst::State::Ready);
        self.player.set_property("uri", uri.as_str());
        self.picture.reset();
        self.captions.replace(next.captions);
        self.path.replace(next.path);
        self.ended.set(false);
        self.fresh.set(true);
        self.player.set_state(gst::State::Playing).is_ok()
    }

    /// Look whether it is over, and do what is wanted then.
    fn check(&self) {
        if self.fresh.get() && position(&self.player).is_some() && length(&self.player).is_some() {
            self.fresh.set(false);
            if self.speed.get() != 1.0 {
                self.go(position(&self.player).unwrap_or(0.0));
            }
        }
        let over = self.player.bus().and_then(|b| b.pop_filtered(&[gst::MessageType::Eos, gst::MessageType::Error]));
        let Some(over) = over else { return };
        if let gst::MessageView::Error(e) = over.view() {
            log::warn!("a video can't be played: {}", e.error());
        } else if prefs().repeat {
            return self.go(0.0);
        } else if prefs().next && self.play_next() {
            return;
        }
        self.ended.set(true);
        let _ = self.player.set_state(gst::State::Paused);
    }
}

/// The controls under a video.
#[derive(Clone)]
pub(super) struct Controls {
    video: Playing,
    speed: gtk::MenuButton,
    play: gtk::Button,
    bar: gtk::Scale,
    time: gtk::Label,
    mute: gtk::ToggleButton,
    /// Only shown where there is room.
    roomy: Rc<RefCell<Vec<gtk::Widget>>>,
    pub(super) widget: gtk::Box,
}

impl Controls {
    /// `words`: the captions, which can be switched off here. `extra` goes
    /// before the last button. A `small` one has only the most needed, and
    /// leaves closing to its window; see [`Controls::fit`].
    pub(super) fn new(video: &Playing, words: &gtk::Label, small: bool, extra: &[gtk::Widget], close: Rc<dyn Fn()>) -> Self {
        let player = &video.player;
        thread_local! {
            /// As it was in the last video.
            static VOLUME: Cell<f64> = const { Cell::new(1.0) };
        }
        let row = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(20)
            .css_classes(["video-controls"])
            .build();
        let bar = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
        bar.set_hexpand(true);
        bar.set_size_request(if small { 60 } else { 180 }, -1);
        let time = gtk::Label::builder().label("0:00 / –:––").css_classes(["numeric", "caption"]).build();
        let mute = gtk::ToggleButton::builder()
            .icon_name("audio-volume-high-symbolic")
            .tooltip_text("Mute (M)")
            .valign(gtk::Align::Center)
            .css_classes(["circular", "flat"])
            .build();
        let (now, v) = (video.speed.clone(), video.clone());
        let speed = speed_button(true, move || now.get(), move |speed| {
            v.speed.set(speed);
            if prefs().remember {
                change_prefs(|p| p.videos = speed);
            }
            if let Some(at) = position(&v.player) {
                v.go(at);
            }
        });
        let this = Self {
            video: video.clone(),
            speed: speed.clone(),
            play: button("media-playback-pause-symbolic", "Pause (Space)"),
            bar,
            time,
            mute,
            roomy: Rc::default(),
            widget: row.clone(),
        };

        let back = button("media-seek-backward-symbolic", "Back 5 Seconds (Left)");
        let ahead = button("media-seek-forward-symbolic", "Ahead 5 Seconds (Right)");
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.05);
        volume.set_size_request(80, -1);
        volume.set_tooltip_text(Some("Volume"));
        let captions = gtk::ToggleButton::builder()
            .icon_name("media-view-subtitles-symbolic")
            .tooltip_text("Captions")
            .active(true)
            .visible(words.get_visible())
            .valign(gtk::Align::Center)
            .css_classes(["circular", "flat"])
            .build();
        let turn = button("object-rotate-right-symbolic", "Rotate (R)");
        let full = button("view-fullscreen-symbolic", "Full Screen (F)");
        let done = button("window-close-symbolic", "Close (Esc)");
        for w in [this.play.upcast_ref::<gtk::Widget>(), back.upcast_ref(), ahead.upcast_ref(), this.bar.upcast_ref(),
            this.time.upcast_ref(), this.mute.upcast_ref(), volume.upcast_ref(), speed.upcast_ref(), captions.upcast_ref(),
            turn.upcast_ref(), full.upcast_ref(), done.upcast_ref()]
        {
            // The keys work on the video, whatever was clicked last.
            w.set_focusable(false);
            row.append(w);
        }
        for w in extra {
            w.set_focusable(false);
            row.insert_child_after(w, done.prev_sibling().as_ref());
        }
        if small {
            for w in [volume.upcast_ref::<gtk::Widget>(), captions.upcast_ref(), full.upcast_ref(), done.upcast_ref()] {
                w.set_visible(false);
            }
            row.set_spacing(0);
            row.set_halign(gtk::Align::Fill);
            row.set_margin_bottom(0);
            row.set_margin_start(0);
            row.set_margin_end(0);
            *this.roomy.borrow_mut() = vec![this.time.clone().upcast(), speed.clone().upcast(), turn.clone().upcast()];
        }

        let c = this.clone();
        this.play.connect_clicked(move |_| c.toggle());
        let c = this.clone();
        back.connect_clicked(move |_| c.jump(-JUMP));
        let c = this.clone();
        ahead.connect_clicked(move |_| c.jump(JUMP));
        let c = this.clone();
        this.bar.connect_change_value(move |_, _, to| {
            if let Some(long) = length(&c.video.player) {
                c.video.go(to.clamp(0.0, 1.0) * long);
            }
            glib::Propagation::Proceed
        });
        // Loudness is heard as roughly the cube root of the signal.
        volume.set_value(VOLUME.get());
        player.set_property("volume", VOLUME.get().powi(3));
        let (p, mute) = (player.clone(), this.mute.clone());
        volume.connect_value_changed(move |v| {
            VOLUME.set(v.value());
            p.set_property("volume", v.value().powi(3));
            mute.set_active(v.value() == 0.0);
        });
        let p = player.clone();
        this.mute.connect_toggled(move |m| {
            p.set_property("mute", m.is_active());
            m.set_icon_name(if m.is_active() { "audio-volume-muted-symbolic" } else { "audio-volume-high-symbolic" });
        });
        let w = words.clone();
        captions.connect_toggled(move |b| w.set_visible(b.is_active()));
        let c = this.clone();
        // As it was, for a video that comes from elsewhere.
        this.mute.set_active(player.property("mute"));
        turn.connect_clicked(move |_| c.video.picture.turn());
        let c = this.clone();
        full.connect_clicked(move |_| c.toggle_fullscreen());
        done.connect_clicked(move |_| close());
        // A click between the buttons isn't one beside the video, which closes it.
        let keep = gtk::GestureClick::new();
        // Only at the end: claiming the press would take it from the buttons.
        keep.connect_released(|g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
        });
        row.add_controller(keep);

        // Ends, and lets go of the video, once the controls are gone.
        let (c, words, shown) = (this.clone(), words.clone(), RefCell::new(video.path.borrow().clone()));
        glib::timeout_add_local(Duration::from_millis(100), move || {
            if c.play.root().is_none() {
                return glib::ControlFlow::Break;
            }
            c.video.check();
            // Another one since.
            if *shown.borrow() != *c.video.path.borrow() {
                shown.replace(c.video.path.borrow().clone());
                let any = c.video.captions.borrow().any();
                captions.set_visible(any && !small);
                words.set_visible(any && captions.is_active());
            }
            let player = &c.video.player;
            let playing = is_playing(player) && !c.video.ended.get();
            c.play.set_icon_name(if playing { "media-playback-pause-symbolic" } else { "media-playback-start-symbolic" });
            c.play.set_tooltip_text(Some(if playing { "Pause (Space)" } else { "Play (Space)" }));
            if let (Some(at), Some(long)) = (position(player), length(player)) {
                c.bar.set_value(at / long);
                c.time.set_label(&format!("{} / {}", clock(at), clock(long)));
            }
            glib::ControlFlow::Continue
        });
        this
    }

    /// Whether its menu is open.
    pub(super) fn in_use(&self) -> bool {
        self.speed.is_active()
    }

    /// Leave out what isn't needed most when there are only `width` pixels.
    pub(super) fn fit(&self, width: i32) {
        for w in self.roomy.borrow().iter() {
            w.set_visible(width >= 380);
        }
    }

    fn jump(&self, by: f64) {
        let player = &self.video.player;
        if let (Some(at), Some(long)) = (position(player), length(player)) {
            self.video.go((at + by).clamp(0.0, long));
        }
    }

    pub(super) fn toggle(&self) {
        let player = &self.video.player;
        if self.video.ended.get() {
            self.video.go(0.0);
            let _ = player.set_state(gst::State::Playing);
        } else {
            let to = if is_playing(player) { gst::State::Paused } else { gst::State::Playing };
            let _ = player.set_state(to);
        }
    }

    fn toggle_fullscreen(&self) {
        if let Some(window) = self.widget.root().and_downcast::<gtk::Window>() {
            window.set_fullscreened(!window.is_fullscreen());
        }
    }

    /// Whether the key was one of ours.
    pub(super) fn key(&self, key: gtk::gdk::Key) -> bool {
        use gtk::gdk::Key;
        match key {
            Key::space | Key::k => self.toggle(),
            Key::Left => self.jump(-JUMP),
            Key::Right => self.jump(JUMP),
            Key::m => self.mute.set_active(!self.mute.is_active()),
            Key::f => self.toggle_fullscreen(),
            Key::r => self.video.picture.turn(),
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_speeds_read_well() {
        assert_eq!((clock(0.0), clock(65.4), clock(3725.0)), ("0:00".into(), "1:05".into(), "1:02:05".into()));
        let seen: Vec<String> = SPEEDS.into_iter().map(speed_name).collect();
        assert_eq!(seen, ["0.5×", "0.75×", "1×", "1.25×", "1.5×", "1.75×", "2×", "2.5×", "3×"]);
    }

    #[test]
    fn choices_are_remembered() {
        let file = glib::KeyFile::new();
        let usual = Prefs { remember: false, sounds: 1.0, videos: 1.0, repeat: true, next: true };
        assert_eq!(Prefs::read(&file), usual, "none made yet");
        let mine = Prefs { remember: true, sounds: 1.5, videos: 0.75, repeat: false, next: false };
        assert_eq!(Prefs::read(&mine.write()), mine);
        file.set_double(GROUP, "videos", 900.0);
        assert_eq!(Prefs::read(&file), usual, "no such speed");
    }

    #[test]
    fn the_next_one_follows() {
        let all = || vec!["a", "b", "c"];
        assert_eq!(after(all(), |v| *v == "a"), Some("b"));
        assert_eq!((after(all(), |v| *v == "c"), after(all(), |v| *v == "x")), (None, None));
    }
}
