//! FaceTime's windows: the call list, a ringing call, and a call itself.

use super::av_test::{self, Source};
use super::avatar::AvatarWidget;
use super::*;
use crate::facetime::call::{Call, StreamKey, CAMERA, SCREEN};
use crate::facetime::{self, portal, video, Event, FaceTime, Person, Recent, State};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::time::Instant;

/// Where the system keeps the sound of this name.
fn sound_file(name: &str) -> PathBuf {
    if cfg!(windows) {
        let windows = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
        let file = if name == "phone-incoming-call" { "Ring01.wav" } else { "Ring05.wav" };
        return windows.join("Media").join(file);
    }
    PathBuf::from("/usr/share/sounds/freedesktop/stereo").join(format!("{name}.oga"))
}

/// Everything about calls the main window keeps.
#[derive(Default)]
pub(super) struct Calls {
    window: RefCell<Option<Rc<CallWindow>>>,
    ringing: RefCell<HashMap<String, Ringing>>,
    list: RefCell<Option<CallList>>,
}

/// An incoming call's window and ring tone; both stop when dropped.
struct Ringing {
    window: adw::Window,
    guid: String,
    _tone: Option<Tone>,
}

impl Drop for Ringing {
    fn drop(&mut self) {
        self.window.destroy();
        if let Some(app) = gtk::gio::Application::default() {
            app.withdraw_notification(&format!("call-{}", self.guid));
        }
    }
}

struct CallList {
    window: adw::Window,
    rows: gtk::ListBox,
    codec: adw::Banner,
}

/// A sound repeated until dropped.
struct Tone {
    player: gst::Element,
    _watch: gst::bus::BusWatchGuard,
}

impl Tone {
    fn play(name: &str) -> Option<Self> {
        let player = gst::ElementFactory::make("playbin")
            .property("uri", glib::filename_to_uri(sound_file(name), None).ok()?.as_str())
            .build()
            .ok()?;
        let again = player.downgrade();
        let watch = player
            .bus()?
            .add_watch_local(move |_, msg| {
                if let (gst::MessageView::Eos(_), Some(p)) = (msg.view(), again.upgrade()) {
                    let _ = p.seek_simple(gst::SeekFlags::FLUSH, gst::ClockTime::ZERO);
                }
                glib::ControlFlow::Continue
            })
            .ok()?;
        player.set_state(gst::State::Playing).ok()?;
        Some(Self { player, _watch: watch })
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = self.player.set_state(gst::State::Null);
    }
}

/// Run a call operation so that a crash inside it comes back as an error.
async fn guarded<T: Send + 'static>(
    work: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    crate::runtime::runtime()
        .spawn(work)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Something went wrong inside the call engine")))
}

/// The devices a call uses, by name; empty means the desktop's default.
#[derive(Clone, Default, Debug, PartialEq)]
struct Chosen {
    camera: String,
    microphone: String,
    speaker: String,
}

impl Chosen {
    fn path() -> PathBuf {
        glib::user_data_dir().join("bubbles").join("calls.ini")
    }

    fn load() -> Self {
        let file = glib::KeyFile::new();
        let _ = file.load_from_file(Self::path(), glib::KeyFileFlags::NONE);
        let get = |key: &str| file.string("devices", key).map(|s| s.to_string()).unwrap_or_default();
        Self { camera: get("camera"), microphone: get("microphone"), speaker: get("speaker") }
    }

    fn save(self) {
        crate::runtime::runtime().spawn_blocking(move || {
            let file = glib::KeyFile::new();
            file.set_string("devices", "camera", &self.camera);
            file.set_string("devices", "microphone", &self.microphone);
            file.set_string("devices", "speaker", &self.speaker);
            if let Err(e) = file.save_to_file(Self::path()) {
                log::warn!("calls: could not remember the devices: {e}");
            }
        });
    }
}

#[derive(Clone, Default)]
struct Devices {
    cameras: Vec<Source>,
    microphones: Vec<Source>,
    speakers: Vec<Source>,
    chosen: Chosen,
}

impl Devices {
    /// Blocking.
    fn find() -> Self {
        let (cameras, microphones) = av_test::find_devices(false);
        Self { cameras, microphones, speakers: av_test::list_devices("Audio/Sink"), chosen: Chosen::load() }
    }
}

/// The element for a sound device, or the desktop's default one.
fn sound_element(devices: &[Source], name: &str, default: &str) -> anyhow::Result<gst::Element> {
    let element = match devices.iter().find(|d| d.name() == name) {
        Some(d) => d.element()?,
        None => gst::ElementFactory::make(default).build()?,
    };
    // Short buffers, in microseconds: a call needs quick sound.
    for (property, time) in [("buffer-time", 60_000i64), ("latency-time", 10_000)] {
        if element.find_property(property).is_some_and(|p| p.value_type() == i64::static_type()) {
            element.set_property(property, time);
        }
    }
    Ok(element)
}

/// Rows and columns for `count` pictures of equal size.
fn grid_shape(count: usize) -> (usize, usize) {
    let columns = (count as f64).sqrt().ceil().max(1.0) as usize;
    (count.div_ceil(columns), columns)
}

fn call_time(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// "Alice", "Alice and Bob", "Alice, Bob and 2 more".
fn list_names(names: &[String]) -> String {
    match names {
        [] => "FaceTime".into(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b} and {c}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
    }
}

fn describe_recent(r: &Recent) -> String {
    let kind = if r.video { "video" } else { "audio" };
    let what = match (r.ongoing, r.missed, r.outgoing) {
        (true, ..) => return format!("Happening now · {kind}"),
        (_, true, _) => "Missed",
        (_, _, true) => "Outgoing",
        _ => "Incoming",
    };
    format!("{what} {kind} · {}", fmt_time(r.time_ms as i64))
}

fn round_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tip));
    b.add_css_class("circular");
    b.set_size_request(48, 48);
    b
}

fn round_toggle(icon: &str, tip: &str) -> gtk::ToggleButton {
    let b = gtk::ToggleButton::builder().icon_name(icon).tooltip_text(tip).build();
    b.add_css_class("circular");
    b.set_size_request(48, 48);
    b
}


struct Tile {
    root: gtk::Overlay,
    name: gtk::Label,
}

/// Where pictures go, as (column, row, width, height): shared screens first,
/// large, with the cameras in a narrow column beside them.
fn tile_places(screens: usize, cameras: usize) -> Vec<(i32, i32, i32, i32)> {
    let grid = |n: usize| {
        let (_, columns) = grid_shape(n);
        (0..n).map(move |i| ((i % columns) as i32, (i / columns) as i32, 1, 1))
    };
    if screens != 1 || cameras == 0 {
        return grid(screens + cameras).collect();
    }
    std::iter::once((0, 0, 4, cameras as i32)).chain((0..cameras as i32).map(|i| (4, i, 1, 1))).collect()
}

/// The window of the call we are in.
struct CallWindow {
    window: adw::Window,
    title: adw::WindowTitle,
    pages: gtk::Stack,
    faces: gtk::Box,
    status: gtk::Label,
    grid: gtk::Grid,
    tiles: RefCell<std::collections::BTreeMap<StreamKey, Tile>>,
    self_view: gtk::Picture,
    level: gtk::LevelBar,
    mute: gtk::ToggleButton,
    camera: gtk::ToggleButton,
    screen: gtk::ToggleButton,
    ask: gtk::ToggleButton,
    add: gtk::Button,
    rows: [adw::ComboRow; 3],
    call: RefCell<Option<Arc<Call>>>,
    devices: RefCell<Devices>,
    people: RefCell<Vec<Person>>,
    /// Streams that arrived before the call was ready to show them.
    early: RefCell<Vec<(StreamKey, bool)>>,
    shared: RefCell<Option<portal::Shared>>,
    /// Whom we asked to share their screen, and the name of the question.
    asked: RefCell<Option<(String, String)>>,
    /// The dialog about somebody asking for ours, and its question's name.
    asking: RefCell<Option<(String, adw::AlertDialog)>>,
    tone: RefCell<Option<Tone>>,
    since: Cell<Option<Instant>>,
    /// Set while buttons and rows are changed by code, not by the user.
    quiet: Cell<bool>,
    closed: Cell<bool>,
}

impl CallWindow {
    fn new(ui: &Ui, names: &[String], video: bool) -> Rc<Self> {
        crate::video::ensure_gst_init();
        let title = adw::WindowTitle::new(&list_names(names), "");
        let status = gtk::Label::builder().wrap(true).justify(gtk::Justification::Center).build();
        status.add_css_class("title-4");
        let faces = gtk::Box::builder().spacing(18).halign(gtk::Align::Center).build();
        let waiting = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .valign(gtk::Align::Center)
            .margin_start(24)
            .margin_end(24)
            .margin_bottom(72)
            .build();
        waiting.append(&faces);
        waiting.append(&status);
        let grid = gtk::Grid::builder()
            .row_homogeneous(true)
            .column_homogeneous(true)
            .row_spacing(4)
            .column_spacing(4)
            .build();
        let pages = gtk::Stack::new();
        pages.add_named(&waiting, Some("people"));
        pages.add_named(&grid, Some("video"));

        let self_view = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Cover)
            .can_shrink(true)
            .overflow(gtk::Overflow::Hidden)
            .visible(false)
            .build();
        self_view.add_css_class("card");
        self_view.set_alternative_text(Some("Your camera"));

        let mute = round_toggle("audio-input-microphone-symbolic", "Mute");
        let camera = round_toggle("camera-video-symbolic", "Camera");
        let screen = round_toggle("view-dual-symbolic", "Share Screen");
        let ask = round_toggle("view-reveal-symbolic", "Ask to See Their Screen");
        ask.set_visible(false);
        let add = round_button("list-add-symbolic", "Add People");
        let rows = ["Camera", "Microphone", "Speaker"].map(|t| adw::ComboRow::builder().title(t).build());
        let choices = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).width_request(320).build();
        choices.add_css_class("boxed-list");
        for row in &rows {
            choices.append(row);
        }
        let settings = gtk::MenuButton::builder()
            .icon_name("emblem-system-symbolic")
            .tooltip_text("Devices")
            .direction(gtk::ArrowType::Up)
            .popover(&gtk::Popover::builder().child(&choices).build())
            .build();
        settings.add_css_class("circular");
        settings.set_size_request(48, 48);
        let end = round_button("call-stop-symbolic", "End Call");
        end.add_css_class("destructive-action");
        let level = gtk::LevelBar::builder()
            .min_value(0.0)
            .max_value(1.0)
            .width_request(60)
            .valign(gtk::Align::Center)
            .tooltip_text("Your microphone")
            .build();
        let bar = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_bottom(18)
            .build();
        bar.add_css_class("osd");
        bar.add_css_class("toolbar");
        for w in [
            level.upcast_ref::<gtk::Widget>(),
            mute.upcast_ref(),
            camera.upcast_ref(),
            screen.upcast_ref(),
            ask.upcast_ref(),
            add.upcast_ref(),
            settings.upcast_ref(),
            end.upcast_ref(),
        ] {
            bar.append(w);
        }

        let overlay = gtk::Overlay::builder().child(&pages).vexpand(true).build();
        // The clamp keeps the picture small whatever the camera's size.
        let corner = adw::Clamp::builder()
            .maximum_size(200)
            .tightening_threshold(200)
            .child(&self_view)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(12)
            .margin_end(12)
            .can_target(false)
            .build();
        overlay.add_overlay(&corner);
        overlay.add_overlay(&bar);
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let full = gtk::Button::from_icon_name("view-fullscreen-symbolic");
        full.set_tooltip_text(Some("Full Screen"));
        header.pack_end(&full);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&overlay));
        let window = adw::Window::builder()
            .title("FaceTime")
            .default_width(900)
            .default_height(640)
            .content(&toolbar)
            .build();
        if let Some(app) = ui.window.borrow().as_ref().and_then(|w| w.application()) {
            window.set_application(Some(&app));
        }
        full.connect_clicked({
            let window = window.downgrade();
            move |_| {
                if let Some(w) = window.upgrade() {
                    w.set_fullscreened(!w.is_fullscreen());
                }
            }
        });

        let this = Rc::new(Self {
            window,
            title,
            pages,
            faces,
            status,
            grid,
            tiles: RefCell::default(),
            self_view,
            level,
            mute,
            camera,
            screen,
            ask,
            add,
            rows,
            call: RefCell::default(),
            devices: RefCell::default(),
            people: RefCell::default(),
            early: RefCell::default(),
            shared: RefCell::default(),
            asked: RefCell::default(),
            asking: RefCell::default(),
            tone: RefCell::default(),
            since: Cell::new(None),
            quiet: Cell::new(false),
            closed: Cell::new(false),
        });
        this.show_faces(names);
        this.camera.set_active(video);
        this.set_ready(false);

        // Handlers hold the window weakly; `Calls::window` owns it.
        let weak = Rc::downgrade(&this);
        this.mute.connect_toggled({
            let weak = weak.clone();
            move |b| {
                let Some(w) = weak.upgrade() else { return };
                b.set_icon_name(if b.is_active() {
                    "microphone-sensitivity-muted-symbolic"
                } else {
                    "audio-input-microphone-symbolic"
                });
                b.set_tooltip_text(Some(if b.is_active() { "Unmute" } else { "Mute" }));
                let call = w.call.borrow().clone();
                if let Some(call) = call {
                    call.set_muted(b.is_active());
                }
            }
        });
        this.camera.connect_toggled({
            let (weak, ui) = (weak.clone(), ui.clone());
            move |b| {
                if let Some(w) = weak.upgrade().filter(|w| !w.quiet.get()) {
                    w.set_camera(&ui, b.is_active());
                }
            }
        });
        this.screen.connect_toggled({
            let weak = weak.clone();
            move |b| {
                if let Some(w) = weak.upgrade().filter(|w| !w.quiet.get()) {
                    w.set_screen(b.is_active());
                }
            }
        });
        this.ask.connect_toggled({
            let (weak, ui) = (weak.clone(), ui.clone());
            move |b| {
                if let Some(w) = weak.upgrade().filter(|w| !w.quiet.get()) {
                    if b.is_active() { w.ask_someone(&ui) } else { w.stop_asking(&ui) }
                }
            }
        });
        this.add.connect_clicked({
            let ui = ui.clone();
            move |b| {
                let ui2 = ui.clone();
                ui.pick_people(b.upcast_ref(), "Add to the Call", &[("add", "Add")], move |people, _| {
                    ui2.run_call_task(move |ft| async move { ft.invite(people).await });
                });
            }
        });
        for (i, row) in this.rows.iter().enumerate() {
            let (weak, ui) = (weak.clone(), ui.clone());
            row.connect_selected_notify(move |row| {
                if let Some(w) = weak.upgrade().filter(|w| !w.quiet.get()) {
                    w.device_picked(&ui, i, row.selected() as usize);
                }
            });
        }
        end.connect_clicked({
            let weak = weak.clone();
            move |_| {
                if let Some(w) = weak.upgrade() {
                    w.window.close();
                }
            }
        });
        this.window.connect_close_request({
            let (weak, ui) = (weak.clone(), ui.clone());
            move |_| {
                if let Some(w) = weak.upgrade() {
                    w.close(&ui);
                }
                glib::Propagation::Proceed
            }
        });
        glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
            let Some(w) = weak.upgrade().filter(|w| !w.closed.get()) else {
                return glib::ControlFlow::Break;
            };
            w.tick();
            glib::ControlFlow::Continue
        });
        this.window.present();
        this
    }

    fn tick(&self) {
        if let Some(call) = self.call.borrow().as_ref() {
            let (level, problem) = call.poll_devices();
            if let Some(l) = level {
                self.level.set_value(if self.mute.is_active() { 0.0 } else { l });
            }
            if let Some(text) = problem {
                self.say(&format!("Device problem: {text}"));
            }
        }
        if let Some(since) = self.since.get() {
            let text = call_time(since.elapsed().as_secs());
            self.title.set_subtitle(&text);
        }
    }

    /// Buttons only make sense once there is a call to act on.
    fn set_ready(&self, ready: bool) {
        for w in [self.mute.upcast_ref::<gtk::Widget>(), self.camera.upcast_ref(), self.screen.upcast_ref(), self.ask.upcast_ref(), self.add.upcast_ref()] {
            w.set_sensitive(ready);
        }
    }

    fn say(&self, text: &str) {
        self.status.set_text(text);
        // Over the pictures there is no room for the text but the title.
        if self.pages.visible_child_name().as_deref() == Some("video") {
            self.title.set_subtitle(text);
        }
    }

    fn show_faces(&self, names: &[String]) {
        clear_box(&self.faces);
        for name in names.iter().take(5) {
            let face = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
            face.append(AvatarWidget::new(96, name).widget());
            face.append(&gtk::Label::builder().label(name).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(16).build());
            self.faces.append(&face);
        }
    }

    /// The call exists now: open the devices and show what already arrived.
    fn opened(self: &Rc<Self>, ui: &Ui, call: Arc<Call>) {
        *self.call.borrow_mut() = Some(Arc::clone(&call));
        call.set_muted(self.mute.is_active());
        self.set_ready(true);
        for (stream, h264) in self.early.take() {
            self.add_video(stream, h264);
        }
        if call.is_connected() {
            self.connected();
        }
        let (weak, ui) = (Rc::downgrade(self), ui.clone());
        gtk_bridge::spawn(
            async move { tokio::task::spawn_blocking(Devices::find).await },
            move |found| {
                let Some(w) = weak.upgrade().filter(|w| !w.closed.get()) else { return };
                w.fill_devices(found.unwrap_or_default());
                w.start_sound();
                if w.camera.is_active() {
                    w.set_camera(&ui, true);
                }
            },
        );
    }

    fn connected(&self) {
        self.tone.replace(None);
        if self.since.get().is_none() {
            self.since.set(Some(Instant::now()));
            self.status.set_text("Connected");
        }
    }

    fn fill_devices(&self, devices: Devices) {
        self.quiet.set(true);
        let chosen = &devices.chosen;
        for (row, list, name, default) in [
            (&self.rows[0], &devices.cameras, &chosen.camera, None),
            (&self.rows[1], &devices.microphones, &chosen.microphone, Some("System Default")),
            (&self.rows[2], &devices.speakers, &chosen.speaker, Some("System Default")),
        ] {
            let names: Vec<String> =
                default.map(String::from).into_iter().chain(list.iter().map(Source::name)).collect();
            let labels: Vec<&str> = names.iter().map(String::as_str).collect();
            row.set_model(Some(&gtk::StringList::new(&labels)));
            row.set_selected(names.iter().position(|n| n == name).unwrap_or(0) as u32);
            row.set_sensitive(!names.is_empty());
        }
        self.quiet.set(false);
        self.devices.replace(devices);
    }

    fn device_picked(self: &Rc<Self>, ui: &Ui, row: usize, index: usize) {
        {
            let mut d = self.devices.borrow_mut();
            let at = |list: &[Source], i: Option<usize>| i.and_then(|i| list.get(i)).map(Source::name).unwrap_or_default();
            match row {
                0 => d.chosen.camera = at(&d.cameras, Some(index)),
                1 => d.chosen.microphone = at(&d.microphones, index.checked_sub(1)),
                _ => d.chosen.speaker = at(&d.speakers, index.checked_sub(1)),
            }
            d.chosen.clone().save();
        }
        if row > 0 {
            self.start_sound();
        } else if self.camera.is_active() {
            self.set_camera(ui, true);
        }
    }

    fn start_sound(self: &Rc<Self>) {
        let Some(call) = self.call.borrow().clone() else { return };
        let elements = {
            let d = self.devices.borrow();
            sound_element(&d.microphones, &d.chosen.microphone, crate::voice::MICROPHONE)
                .and_then(|mic| Ok((mic, sound_element(&d.speakers, &d.chosen.speaker, crate::voice::SPEAKER)?)))
        };
        let weak = Rc::downgrade(self);
        gtk_bridge::spawn(
            async move {
                let (mic, speaker) = elements?;
                tokio::task::spawn_blocking(move || call.set_sound(mic, speaker)).await?
            },
            move |result| {
                if let (Err(e), Some(w)) = (result, weak.upgrade()) {
                    log::warn!("calls: no sound: {e:#}");
                    w.say(&format!("No sound: {e:#}"));
                }
            },
        );
    }

    fn set_camera(self: &Rc<Self>, ui: &Ui, on: bool) {
        let Some(call) = self.call.borrow().clone() else { return };
        let prepared = if on {
            let picked = {
                let d = self.devices.borrow();
                let camera = d.cameras.iter().find(|c| c.name() == d.chosen.camera).or(d.cameras.first()).cloned();
                camera.ok_or_else(|| anyhow::anyhow!("No camera found"))
            };
            picked.and_then(|camera| {
                let modes = camera.modes();
                let mode = modes.get(av_test::default_mode(&modes)).copied();
                let sink = gst::ElementFactory::make("gtk4paintablesink").build()?;
                let elements = av_test::camera_elements(&camera, mode)?;
                Ok(Some((elements, sink)))
            })
        } else {
            Ok(None)
        };
        if let Ok(Some((_, sink))) = &prepared {
            self.self_view.set_paintable(Some(&sink.property::<gtk::gdk::Paintable>("paintable")));
        }
        self.self_view.set_visible(on && prepared.is_ok());
        let ft = ui.backend.facetime();
        let weak = Rc::downgrade(self);
        gtk_bridge::spawn(
            guarded(async move {
                let source = prepared?;
                if let (true, Some(ft)) = (on, ft) {
                    if !ft.is_video(&call.guid).await {
                        ft.upgrade_to_video().await?;
                    }
                }
                call.share(CAMERA, source.map(|(e, sink)| (e, Some(sink)))).await
            }),
            move |result| {
                let (Err(e), Some(w)) = (result, weak.upgrade()) else { return };
                log::warn!("calls: camera: {e:#}");
                w.say(&format!("Camera problem: {e:#}"));
                w.self_view.set_visible(false);
                w.flip(&w.camera, false);
            },
        );
    }

    /// Set a toggle without acting on it.
    fn flip(&self, button: &gtk::ToggleButton, on: bool) {
        self.quiet.set(true);
        button.set_active(on);
        self.quiet.set(false);
    }

    fn set_screen(self: &Rc<Self>, on: bool) {
        let Some(call) = self.call.borrow().clone() else { return };
        let weak = Rc::downgrade(self);
        gtk_bridge::spawn(
            guarded(async move {
                let shared = if on { portal::Shared::pick().await? } else { None };
                let elements = shared.as_ref().map(portal::Shared::elements).transpose()?;
                call.share(SCREEN, elements.map(|e| (e, None))).await?;
                Ok(shared)
            }),
            move |result| {
                let Some(w) = weak.upgrade() else { return };
                let shared = result.unwrap_or_else(|e| {
                    log::warn!("calls: screen sharing: {e:#}");
                    w.say(&format!("Can't share the screen: {e:#}"));
                    None
                });
                w.flip(&w.screen, shared.is_some());
                w.shared.replace(shared);
            },
        );
    }

    /// Ask to see a screen: whose, when several people could show one.
    fn ask_someone(self: &Rc<Self>, ui: &Ui) {
        let able: Vec<Person> = self.people.borrow().iter().filter(|p| p.can_share).cloned().collect();
        match able.as_slice() {
            [] => self.flip(&self.ask, false),
            [one] => self.ask_for_screen(ui, one.handle.clone()),
            several => {
                self.flip(&self.ask, false);
                let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
                let popover = gtk::Popover::builder().child(&list).position(gtk::PositionType::Top).build();
                for person in several {
                    let name = person.nickname.clone().unwrap_or_else(|| person.handle.clone());
                    let b = gtk::Button::builder().label(name).css_classes(["flat"]).build();
                    let (weak, ui, popover, handle) =
                        (Rc::downgrade(self), ui.clone(), popover.clone(), person.handle.clone());
                    b.connect_clicked(move |_| {
                        popover.popdown();
                        if let Some(w) = weak.upgrade() {
                            w.flip(&w.ask, true);
                            w.ask_for_screen(&ui, handle.clone());
                        }
                    });
                    list.append(&b);
                }
                popover.set_parent(&self.ask);
                popover.connect_closed(|p| {
                    let p = p.clone();
                    glib::idle_add_local_once(move || p.unparent());
                });
                popover.popup();
            }
        }
    }

    fn ask_for_screen(self: &Rc<Self>, ui: &Ui, handle: String) {
        let Some(ft) = ui.backend.facetime() else { return self.flip(&self.ask, false) };
        let request = facetime::new_guid();
        self.asked.replace(Some((handle.clone(), request.clone())));
        self.ask.set_tooltip_text(Some("Stop Asking"));
        let (weak, mine) = (Rc::downgrade(self), request.clone());
        gtk_bridge::spawn(guarded(async move { ft.ask_screen(&handle, &request).await }), move |sent| {
            let (Err(e), Some(w)) = (sent, weak.upgrade()) else { return };
            log::warn!("calls: asking for a screen: {e:#}");
            w.ask_settled(Some(&mine), Some("They couldn't be asked"));
        });
    }

    fn stop_asking(&self, ui: &Ui) {
        let asked = self.asked.borrow().clone();
        self.ask_settled(None, None);
        let (Some((handle, request)), Some(ft)) = (asked, ui.backend.facetime()) else { return };
        gtk_bridge::spawn(guarded(async move { ft.stop_asking(&handle, &request).await }), |sent| {
            if let Err(e) = sent {
                log::warn!("calls: taking a question back: {e:#}");
            }
        });
    }

    /// Our question got its answer: `request`, or whichever is open.
    fn ask_settled(&self, request: Option<&str>, say: Option<&str>) {
        let ours = self.asked.borrow().as_ref().is_some_and(|(_, r)| request.is_none_or(|q| q == r));
        if !ours {
            return;
        }
        self.asked.replace(None);
        self.flip(&self.ask, false);
        self.ask.set_tooltip_text(Some("Ask to See Their Screen"));
        if let Some(text) = say {
            let note = adw::AlertDialog::new(None, Some(text));
            note.add_response("ok", "OK");
            note.present(Some(&self.window));
        }
    }

    /// Somebody asks to see our screen. Yes only opens the desktop's own
    /// "what to share" dialog, so nothing is shown before that is answered.
    fn asked_for_screen(self: &Rc<Self>, ui: &Ui, handle: String, request: String) {
        if self.asking.borrow().is_some() || self.screen.is_active() {
            return;
        }
        let name = ui.call_name(&handle);
        let dialog = adw::AlertDialog::new(
            Some(&format!("Share Your Screen With {name}?")),
            Some("You choose which screen or window everybody in the call will see."),
        );
        dialog.add_response("no", "Not Now");
        dialog.add_response("share", "Choose What to Share…");
        dialog.set_response_appearance("share", adw::ResponseAppearance::Suggested);
        dialog.set_close_response("no");
        let (weak, ui, mine) = (Rc::downgrade(self), ui.clone(), request.clone());
        dialog.connect_response(None, move |_, answer| {
            let Some(w) = weak.upgrade() else { return };
            // Already gone when they took the question back.
            if w.asking.take().is_none_or(|(r, _)| r != mine) {
                return;
            }
            if answer == "share" {
                w.screen.set_active(true);
            } else if let Some(ft) = ui.backend.facetime() {
                let (handle, request) = (handle.clone(), mine.clone());
                gtk_bridge::spawn(guarded(async move { ft.refuse_screen(&handle, &request).await }), |sent| {
                    if let Err(e) = sent {
                        log::warn!("calls: turning a question down: {e:#}");
                    }
                });
            }
        });
        self.asking.replace(Some((request, dialog.clone())));
        dialog.present(Some(&self.window));
        self.window.present();
    }

    /// A question about a screen, theirs or ours, came to nothing.
    fn screen_ask_over(&self, request: &str, denied: bool) {
        let theirs = self.asking.borrow().as_ref().is_some_and(|(r, _)| r == request);
        if theirs {
            let open = self.asking.take();
            if let Some((_, dialog)) = open {
                dialog.force_close();
            }
        }
        self.ask_settled(Some(request), denied.then_some("They'd rather not share their screen now."));
    }

    fn add_video(&self, stream: StreamKey, h264: bool) {
        if stream.1 == SCREEN {
            self.ask_settled(None, None);
        }
        let Some(call) = self.call.borrow().clone() else {
            self.early.borrow_mut().push((stream, h264));
            return;
        };
        let made = gst::ElementFactory::make("gtk4paintablesink").build().map_err(anyhow::Error::from).and_then(|sink| {
            let paintable: gtk::gdk::Paintable = sink.property("paintable");
            Ok((video::Screen::new(sink, h264)?, paintable))
        });
        match made {
            Ok((screen, paintable)) => {
                self.place(stream, &paintable);
                call.show(stream, screen);
            }
            Err(e) => {
                log::warn!("calls: can't show video: {e:#}");
                self.say(&format!("Can't show their video: {e:#}"));
            }
        }
    }

    /// Give a picture a tile, replacing the stream's earlier one.
    fn place(&self, stream: StreamKey, paintable: &gtk::gdk::Paintable) {
        let picture = gtk::Picture::builder()
            .paintable(paintable)
            .content_fit(gtk::ContentFit::Contain)
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        let name = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .valign(gtk::Align::End)
            .margin_start(8)
            .margin_bottom(8)
            .build();
        name.add_css_class("osd");
        let root = gtk::Overlay::builder().child(&picture).build();
        root.add_overlay(&name);
        root.add_css_class("view");
        self.tiles.borrow_mut().insert(stream, Tile { root, name });
        self.arrange();
    }

    fn remove_video(&self, participant: u64, group: Option<u32>) {
        self.tiles.borrow_mut().retain(|k, _| k.0 != participant || group.is_some_and(|g| g != k.1));
        self.early.borrow_mut().retain(|(k, _)| k.0 != participant || group.is_some_and(|g| g != k.1));
        self.arrange();
    }

    fn arrange(&self) {
        while let Some(child) = self.grid.first_child() {
            self.grid.remove(&child);
        }
        let tiles = self.tiles.borrow();
        let screens = tiles.keys().filter(|k| k.1 == SCREEN).count();
        let places = tile_places(screens, tiles.len() - screens);
        // Screens come first in `places`.
        let mut order: Vec<_> = tiles.iter().collect();
        order.sort_by_key(|(k, _)| k.1 != SCREEN);
        for ((stream, tile), (x, y, w, h)) in order.into_iter().zip(places) {
            self.grid.attach(&tile.root, x, y, w, h);
            let who = self.name_of_participant(stream.0);
            tile.name.set_text(&if stream.1 == SCREEN { format!("{who}'s screen") } else { who });
        }
        self.pages.set_visible_child_name(if tiles.is_empty() { "people" } else { "video" });
    }

    fn name_of_participant(&self, id: u64) -> String {
        self.people
            .borrow()
            .iter()
            .find(|p| p.participants.contains(&id))
            .and_then(|p| p.nickname.clone())
            .unwrap_or_default()
    }

    /// `people` carry display names in `nickname`.
    fn set_people(&self, people: Vec<Person>) {
        let names: Vec<String> = people.iter().filter_map(|p| p.nickname.clone()).collect();
        if !names.is_empty() {
            self.title.set_title(&list_names(&names));
            self.show_faces(&names);
        }
        self.ask.set_visible(people.iter().any(|p| p.can_share));
        self.people.replace(people);
        self.arrange();
    }


    /// The call ended on its own: say why, then go away.
    fn ended(self: &Rc<Self>, ui: &Ui, reason: &str) {
        self.tone.replace(None);
        self.since.set(None);
        self.call.replace(None);
        self.shared.replace(None);
        self.ask_settled(None, None);
        let open = self.asking.take();
        if let Some((_, dialog)) = open {
            dialog.force_close();
        }
        self.set_ready(false);
        self.self_view.set_visible(false);
        self.tiles.borrow_mut().clear();
        self.arrange();
        self.title.set_subtitle("");
        self.say(reason);
        self.release(ui);
        let weak = Rc::downgrade(self);
        // Long enough to read; errors stay until dismissed.
        if reason.len() < 40 {
            let keep = Rc::clone(self);
            glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
                drop(keep);
                if let Some(w) = weak.upgrade() {
                    w.window.close();
                }
            });
        }
    }

    /// Let another call have the main window's slot.
    fn release(self: &Rc<Self>, ui: &Ui) {
        let mut slot = ui.calls.window.borrow_mut();
        if slot.as_ref().is_some_and(|w| Rc::ptr_eq(w, self)) {
            // Keep ourselves alive for as long as the window is on screen.
            let keep = Rc::clone(self);
            self.window.connect_destroy(move |_| {
                let _ = &keep;
            });
            *slot = None;
        }
    }

    fn close(self: &Rc<Self>, ui: &Ui) {
        if self.closed.replace(true) {
            return;
        }
        self.tone.replace(None);
        self.shared.replace(None);
        self.tiles.borrow_mut().clear();
        self.release(ui);
        if self.call.take().is_some() {
            ui.run_call_task(|ft| async move {
                ft.hang_up().await;
                Ok(())
            });
        }
    }
}

impl super::Ui {
    /// Hook up the call buttons and notification actions.
    pub(super) fn install_calls(&self) {
        for (icon, tip, video) in
            [("call-start-symbolic", "Audio Call", false), ("camera-video-symbolic", "Video Call", true)]
        {
            let button = gtk::Button::from_icon_name(icon);
            button.add_css_class("flat");
            button.set_tooltip_text(Some(tip));
            let ui = self.clone();
            button.connect_clicked(move |_| {
                let Some(chat) = ui.open_summary.borrow().clone() else { return };
                let from = self_handle(&chat.participants, &ui.handles);
                ui.place_call(chat.participants, from, video);
            });
            self.call_buttons.append(&button);
        }
        let Some(app) = gtk::gio::Application::default() else { return };
        for (name, answer) in [("answer-call", true), ("decline-call", false)] {
            let action = gtk::gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
            let ui = self.clone();
            action.connect_activate(move |_, guid| {
                let Some(guid) = guid.and_then(|g| g.get::<String>()) else { return };
                if answer { ui.answer_call(&guid, true) } else { ui.decline_call(&guid) }
            });
            app.add_action(&action);
        }
        if std::env::var_os("BUBBLES_CALLDEMO").is_some() {
            self.demo_calls();
        }
    }

    fn call_name(&self, handle: &str) -> String {
        crate::contacts::participant_display_name(handle, &self.handles, &self.contacts.borrow())
    }

    /// Do something with FaceTime in the background and show it if it fails.
    fn run_call_task<F>(&self, work: impl FnOnce(Arc<FaceTime>) -> F + Send + 'static)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let Some(ft) = self.backend.facetime() else { return self.call_error("FaceTime isn't ready yet.") };
        let ui = self.clone();
        gtk_bridge::spawn(guarded(async move { work(ft).await }), move |result| {
            if let Err(e) = result {
                log::warn!("calls: {e:#}");
                ui.call_error(&format!("{e:#}"));
            }
        });
    }

    /// Where call dialogs belong: the call, else the list, else the main window.
    fn call_parent(&self) -> Option<gtk::Widget> {
        let call = self.calls.window.borrow().as_ref().map(|w| w.window.clone().upcast::<gtk::Widget>());
        let list = || self.calls.list.borrow().as_ref().map(|l| l.window.clone().upcast::<gtk::Widget>());
        let main = || self.window.borrow().as_ref().map(|w| w.clone().upcast::<gtk::Widget>());
        call.or_else(list).or_else(main)
    }

    fn call_error(&self, text: &str) {
        let dialog = adw::AlertDialog::new(Some("FaceTime"), Some(text));
        dialog.add_response("ok", "OK");
        dialog.present(self.call_parent().as_ref());
    }

    /// Run `then` once the voice codec is there, asking for it if it isn't.
    fn with_codec(&self, then: impl Fn(&Ui) + 'static) {
        if facetime::has_codec() {
            return then(self);
        }
        let dialog = adw::AlertDialog::new(
            Some("Add the Voice Codec"),
            Some(
                "FaceTime voices use a codec called EVS, which can't be included with this app. \
                 Choose your evs.wasm file. You only need to do this once.",
            ),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("choose", "Choose File…");
        dialog.set_response_appearance("choose", adw::ResponseAppearance::Suggested);
        let ui = self.clone();
        let then = Rc::new(then);
        dialog.connect_response(Some("choose"), move |_, _| {
            let parent = ui.call_parent().and_then(|w| w.downcast::<gtk::Window>().ok());
            let (ui, then) = (ui.clone(), Rc::clone(&then));
            gtk::FileDialog::builder().title("Choose evs.wasm").build().open(
                parent.as_ref(),
                gtk::gio::Cancellable::NONE,
                move |file| {
                    let Some(path) = file.ok().and_then(|f| f.path()) else { return };
                    gtk_bridge::spawn(
                        async move { tokio::task::spawn_blocking(move || facetime::add_codec(&path)).await },
                        move |added| match added {
                            Ok(Ok(())) => {
                                if let Some(l) = ui.calls.list.borrow().as_ref() {
                                    l.codec.set_revealed(false);
                                }
                                then(&ui);
                            }
                            Ok(Err(e)) => ui.call_error(&format!("That file can't be used: {e:#}")),
                            Err(_) => ui.call_error("That file can't be used."),
                        },
                    );
                },
            );
        });
        dialog.present(self.call_parent().as_ref());
    }

    /// Open the window for a call that `connect` is about to set up.
    fn open_call<F>(&self, names: &[String], video: bool, status: &str, tone: Option<&str>, connect: impl FnOnce(Arc<FaceTime>) -> F + Send + 'static)
    where
        F: std::future::Future<Output = anyhow::Result<Arc<Call>>> + Send + 'static,
    {
        if let Some(w) = self.calls.window.borrow().as_ref() {
            w.window.present();
            return;
        }
        let Some(ft) = self.backend.facetime() else { return self.call_error("FaceTime isn't ready yet.") };
        let window = CallWindow::new(self, names, video);
        window.say(status);
        window.tone.replace(tone.and_then(Tone::play));
        *self.calls.window.borrow_mut() = Some(Rc::clone(&window));
        let (ui, engine) = (self.clone(), Arc::clone(&ft));
        gtk_bridge::spawn(guarded(async move { connect(engine).await }), move |result| match result {
            Ok(call) if window.closed.get() => {
                // Hung up while it was still connecting.
                drop(call);
                ui.run_call_task(|ft| async move {
                    ft.hang_up().await;
                    Ok(())
                });
            }
            // Declined or lost before this window knew about the call.
            Ok(call) if ft.current().is_none_or(|c| c.guid != call.guid) => window.ended(&ui, "Call ended"),
            Ok(call) => {
                let guid = call.guid.clone();
                window.opened(&ui, call);
                ui.refresh_people(&guid);
            }
            Err(e) => {
                log::warn!("calls: {e:#}");
                window.ended(&ui, &format!("{e:#}"));
            }
        });
    }

    fn place_call(&self, people: Vec<String>, from: Option<String>, video: bool) {
        self.with_codec(move |ui| {
            let people: Vec<String> =
                people.iter().filter(|p| !ui.handles.iter().any(|h| h.eq_ignore_ascii_case(p))).cloned().collect();
            let Some(from) = from.clone().or_else(|| ui.new_chat_sender()) else { return };
            let names: Vec<String> = people.iter().map(|p| ui.call_name(p)).collect();
            ui.open_call(&names, video, "Calling…", Some("phone-outgoing-calling"), move |ft| async move {
                ft.call(from, people, video).await
            });
        });
    }

    fn answer_call(&self, guid: &str, video: bool) {
        let ringing = self.calls.ringing.borrow_mut().remove(guid);
        drop(ringing);
        let guid = guid.to_string();
        self.with_codec(move |ui| {
            let guid = guid.clone();
            ui.open_call(&[], video, "Connecting…", None, move |ft| async move { ft.answer(&guid).await });
        });
    }

    fn decline_call(&self, guid: &str) {
        let ringing = self.calls.ringing.borrow_mut().remove(guid);
        drop(ringing);
        let guid = guid.to_string();
        self.run_call_task(move |ft| async move { ft.decline(&guid).await });
    }

    pub(super) fn on_call_event(&self, event: Event) {
        let window = |guid: &str| {
            self.calls
                .window
                .borrow()
                .clone()
                .filter(|w| w.call.borrow().as_ref().is_none_or(|c| c.guid == guid))
        };
        match event {
            Event::Incoming { guid, caller, members, video } => self.ring_here(&guid, &caller, &members, video),
            Event::StoppedRinging { guid, missed } => {
                let ringing = self.calls.ringing.borrow_mut().remove(&guid);
                if ringing.is_some() && missed {
                    self.refresh_call_list();
                }
            }
            Event::State { guid, state: State::Connected } => {
                if let Some(w) = window(&guid) {
                    w.connected();
                }
            }
            Event::State { guid, state: State::Ended(reason) } => {
                // Before the call is known here, `open_call` notices it.
                if let Some(w) = window(&guid).filter(|w| w.call.borrow().is_some()) {
                    w.ended(self, &reason);
                }
            }
            Event::People { guid } => self.refresh_people(&guid),
            Event::NewVideo { guid, stream, h264 } => {
                if let Some(w) = window(&guid) {
                    w.add_video(stream, h264);
                }
            }
            Event::VideoGone { guid, participant, group } => {
                if let Some(w) = window(&guid) {
                    w.remove_video(participant, group);
                }
            }
            Event::ScreenAsked { guid, handle, request } => {
                if let Some(w) = window(&guid) {
                    w.asked_for_screen(self, handle, request);
                }
            }
            Event::ScreenAskOver { guid, request, denied } => {
                if let Some(w) = window(&guid) {
                    w.screen_ask_over(&request, denied);
                }
            }
            Event::Knock { id, name } => self.ask_admit(id, &name),
            Event::History => self.refresh_call_list(),
        }
    }

    fn refresh_people(&self, guid: &str) {
        let Some(ft) = self.backend.facetime() else { return };
        let Some(w) = self.calls.window.borrow().clone() else { return };
        if w.call.borrow().as_ref().is_none_or(|c| c.guid != guid) {
            return;
        }
        let (ui, guid) = (self.clone(), guid.to_string());
        gtk_bridge::spawn(async move { ft.people(&guid).await }, move |mut people| {
            for p in &mut people {
                p.nickname = p.nickname.take().or_else(|| Some(ui.call_name(&p.handle)));
            }
            w.set_people(people);
        });
    }

    fn ring_here(&self, guid: &str, caller: &str, members: &[String], video: bool) {
        crate::video::ensure_gst_init();
        let name = self.call_name(caller);
        let others = members.iter().filter(|m| *m != caller).count();
        let kind = if video { "FaceTime video" } else { "FaceTime audio" };
        let detail = match others {
            0 => kind.to_string(),
            1 => format!("{kind}, with 1 other person"),
            n => format!("{kind}, with {n} other people"),
        };
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        let face = AvatarWidget::new(96, &name);
        face.widget().set_halign(gtk::Align::Center);
        content.append(face.widget());
        let title = gtk::Label::builder().label(&name).wrap(true).justify(gtk::Justification::Center).build();
        title.add_css_class("title-2");
        content.append(&title);
        content.append(&gtk::Label::new(Some(&detail)));
        let buttons = gtk::Box::builder().spacing(12).halign(gtk::Align::Center).margin_top(12).build();
        let mut choices = vec![("Decline", "destructive-action", None), ("Audio", "", Some(false))];
        if video {
            choices.push(("Video", "suggested-action", Some(true)));
        } else {
            choices[1] = ("Accept", "suggested-action", Some(false));
        }
        for (label, class, answer) in choices {
            let b = gtk::Button::with_label(label);
            b.add_css_class("pill");
            if !class.is_empty() {
                b.add_css_class(class);
            }
            let (ui, guid) = (self.clone(), guid.to_string());
            b.connect_clicked(move |_| match answer {
                Some(video) => ui.answer_call(&guid, video),
                None => ui.decline_call(&guid),
            });
            buttons.append(&b);
        }
        content.append(&buttons);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
        toolbar.set_content(Some(&content));
        let window = adw::Window::builder()
            .title(format!("{name} is calling"))
            .default_width(360)
            .resizable(false)
            .content(&toolbar)
            .build();
        let app = self.window.borrow().as_ref().and_then(|w| w.application());
        window.set_application(app.as_ref());
        // Closing the window silences the call without declining it.
        window.connect_close_request({
            let (ui, guid) = (self.clone(), guid.to_string());
            move |_| {
                let (ui, guid) = (ui.clone(), guid.clone());
                glib::idle_add_local_once(move || {
                    let ringing = ui.calls.ringing.borrow_mut().remove(&guid);
                    drop(ringing);
                });
                glib::Propagation::Stop
            }
        });
        if let Some(app) = gtk::gio::Application::default() {
            let n = gtk::gio::Notification::new(&name);
            n.set_body(Some(&detail));
            n.set_priority(gtk::gio::NotificationPriority::Urgent);
            n.add_button_with_target_value("Answer", "app.answer-call", Some(&guid.to_variant()));
            n.add_button_with_target_value("Decline", "app.decline-call", Some(&guid.to_variant()));
            app.send_notification(Some(&format!("call-{guid}")), &n);
        }
        window.present();
        // During a call the ring tone would drown it out.
        let tone = self.calls.window.borrow().is_none().then(|| Tone::play("phone-incoming-call")).flatten();
        let ringing = Ringing { window, guid: guid.to_string(), _tone: tone };
        self.calls.ringing.borrow_mut().insert(guid.to_string(), ringing);
    }

    fn ask_admit(&self, id: u64, name: &str) {
        let dialog = adw::AlertDialog::new(
            Some(&format!("Let {name} In?")),
            Some("They opened your FaceTime link. Anybody can type in any name."),
        );
        dialog.add_response("no", "Decline");
        dialog.add_response("yes", "Let In");
        dialog.set_response_appearance("yes", adw::ResponseAppearance::Suggested);
        dialog.set_response_appearance("no", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("no");
        let ui = self.clone();
        dialog.connect_response(None, move |_, response| {
            let allow = response == "yes";
            if !allow || ui.calls.window.borrow().is_some() {
                ui.run_call_task(move |ft| async move { ft.admit(id, allow).await.map(drop) });
                return;
            }
            ui.with_codec(move |ui| {
                ui.open_call(&[], true, "Letting them in…", None, move |ft| async move {
                    ft.admit(id, true).await?.ok_or_else(|| anyhow::anyhow!("The call is already open"))
                });
            });
        });
        if let Some(w) = self.window.borrow().as_ref() {
            w.present();
        }
        dialog.present(self.call_parent().as_ref());
    }

    /// The FaceTime window: start calls, links, the test, and past calls.
    pub(super) fn show_calls(&self) {
        if let Some(l) = self.calls.list.borrow().as_ref() {
            l.window.present();
            return;
        }
        let codec = adw::Banner::new("Calls need a voice codec file.");
        codec.set_button_label(Some("Add…"));
        codec.set_revealed(!facetime::has_codec());
        codec.connect_button_clicked({
            let ui = self.clone();
            move |_| ui.with_codec(|_| {})
        });
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(12)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .build();
        let actions = adw::PreferencesGroup::new();
        for (icon, title, subtitle, act) in [
            ("camera-video-symbolic", "New FaceTime", "Call somebody by name, number or email", 0),
            ("insert-link-symbolic", "Invitation Link", "For people without an Apple device", 1),
            ("camera-web-symbolic", "Camera & Sound Test", "See and hear yourself as others would", 2),
        ] {
            let row = adw::ActionRow::builder().title(glib::markup_escape_text(title)).subtitle(subtitle).activatable(true).build();
            row.add_prefix(&gtk::Image::from_icon_name(icon));
            let ui = self.clone();
            row.connect_activated(move |row| match act {
                0 => {
                    let ui2 = ui.clone();
                    ui.pick_people(row.upcast_ref(), "New FaceTime", &[("audio", "Audio"), ("video", "Video")], move |people, how| {
                        ui2.place_call(people, None, how == "video");
                    });
                }
                1 => ui.show_link(),
                _ => {
                    let parent = ui.calls.list.borrow().as_ref().map(|l| l.window.clone());
                    av_test::open(None, parent.as_ref().map(|w| w.upcast_ref()), false);
                }
            });
            actions.add(&row);
        }
        content.append(&actions);
        let heading = gtk::Label::builder().label("Recent").xalign(0.0).build();
        heading.add_css_class("heading");
        content.append(&heading);
        let rows = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        rows.add_css_class("boxed-list");
        let none = gtk::Label::builder().label("No calls yet").margin_top(18).margin_bottom(18).build();
        none.add_css_class("dim-label");
        rows.set_placeholder(Some(&none));
        content.append(&rows);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        toolbar.add_top_bar(&codec);
        toolbar.set_content(Some(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&adw::Clamp::builder().maximum_size(600).child(&content).build())
                .build(),
        ));
        let window =
            adw::Window::builder().title("FaceTime").default_width(480).default_height(620).content(&toolbar).build();
        window.set_transient_for(self.window.borrow().as_ref());
        window.connect_close_request({
            let ui = self.clone();
            move |_| {
                *ui.calls.list.borrow_mut() = None;
                glib::Propagation::Proceed
            }
        });
        window.present();
        *self.calls.list.borrow_mut() = Some(CallList { window, rows, codec });
        self.refresh_call_list();
    }

    fn refresh_call_list(&self) {
        if self.calls.list.borrow().is_none() {
            return;
        }
        let Some(ft) = self.backend.facetime() else { return };
        let ui = self.clone();
        gtk_bridge::spawn(async move { ft.recents().await }, move |recents| ui.fill_call_list(&recents));
    }

    fn fill_call_list(&self, recents: &[Recent]) {
        let list = self.calls.list.borrow();
        let Some(list) = list.as_ref() else { return };
        list.rows.remove_all();
        for r in recents.iter().take(100) {
            let names: Vec<String> = r.others.iter().map(|h| self.call_name(h)).collect();
            let title = list_names(&names);
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&title))
                .subtitle(glib::markup_escape_text(&describe_recent(r)))
                .build();
            if r.missed {
                row.add_css_class("error");
            }
            let face = AvatarWidget::new(36, &title);
            face.widget().set_valign(gtk::Align::Center);
            row.add_prefix(face.widget());
            let button = |icon: &str, tip: &str| {
                let b = gtk::Button::from_icon_name(icon);
                b.set_tooltip_text(Some(tip));
                b.set_valign(gtk::Align::Center);
                b.add_css_class("flat");
                row.add_suffix(&b);
                b
            };
            if r.ongoing {
                let join = gtk::Button::builder().label("Join").valign(gtk::Align::Center).build();
                join.add_css_class("suggested-action");
                let (ui, guid, video) = (self.clone(), r.guid.clone(), r.video);
                join.connect_clicked(move |_| ui.answer_call(&guid, video));
                row.add_suffix(&join);
            } else {
                for (icon, tip, video) in
                    [("call-start-symbolic", "Audio Call", false), ("camera-video-symbolic", "Video Call", true)]
                {
                    let (ui, others) = (self.clone(), r.others.clone());
                    button(icon, tip).connect_clicked(move |_| ui.place_call(others.clone(), None, video));
                }
                let (ui, guid) = (self.clone(), r.guid.clone());
                button("user-trash-symbolic", "Remove From List").connect_clicked(move |_| {
                    let (ui, guid, after) = (ui.clone(), guid.clone(), ui.clone());
                    if let Some(ft) = ui.backend.facetime() {
                        gtk_bridge::spawn(async move { ft.forget(&guid).await }, move |()| after.refresh_call_list());
                    }
                });
            }
            list.rows.append(&row);
        }
    }

    fn show_link(&self) {
        let Some(ft) = self.backend.facetime() else { return self.call_error("FaceTime isn't ready yet.") };
        let ui = self.clone();
        gtk_bridge::spawn(guarded(async move { ft.link().await }), move |link| {
            let link = match link {
                Ok(l) => l,
                Err(e) => return ui.call_error(&format!("The link couldn't be made: {e:#}")),
            };
            let dialog = adw::AlertDialog::new(
                Some("Your FaceTime Link"),
                Some("It opens in any modern browser. You're asked before anybody gets in, and Bubbles has to be running."),
            );
            let text = gtk::Label::builder().label(&link).selectable(true).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).build();
            dialog.set_extra_child(Some(&text));
            dialog.add_response("reset", "Turn Off All Links");
            dialog.add_response("close", "Close");
            dialog.add_response("copy", "Copy");
            dialog.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
            dialog.set_response_appearance("copy", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("copy"));
            dialog.set_close_response("close");
            let ui2 = ui.clone();
            dialog.connect_response(None, move |d, response| match response {
                "copy" => d.clipboard().set_text(&link),
                "reset" => ui2.run_call_task(|ft| async move { ft.reset_links().await }),
                _ => {}
            });
            dialog.present(ui.call_parent().as_ref());
        });
    }

    /// Ask who to call. `then` gets their addresses and the pressed button.
    fn pick_people(
        &self,
        parent: &gtk::Widget,
        title: &str,
        buttons: &[(&str, &str)],
        then: impl Fn(Vec<String>, &str) + 'static,
    ) {
        let dialog = adw::AlertDialog::new(Some(title), None);
        dialog.add_response("cancel", "Cancel");
        for (id, label) in buttons {
            dialog.add_response(id, label);
            dialog.set_response_enabled(id, false);
        }
        if let Some((id, _)) = buttons.last() {
            dialog.set_response_appearance(id, adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some(id));
        }
        dialog.set_close_response("cancel");
        let search = gtk::SearchEntry::builder().placeholder_text("Name, number or email").build();
        let picked = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).max_children_per_line(3).build();
        let results = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        results.add_css_class("boxed-list");
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).build();
        content.append(&search);
        content.append(&picked);
        content.append(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .min_content_height(260)
                .child(&results)
                .build(),
        );
        dialog.set_extra_child(Some(&content));

        let chosen: Rc<RefCell<Vec<String>>> = Rc::default();
        let ids: Vec<String> = buttons.iter().map(|(id, _)| (*id).to_string()).collect();
        // What is typed counts too, if it is a whole number or address.
        let everyone = {
            let (chosen, search) = (Rc::clone(&chosen), search.downgrade());
            move || {
                let mut all = chosen.borrow().clone();
                let typed = search.upgrade().and_then(|s| normalize_recipient(&s.text()));
                if let Some(t) = typed.filter(|t| !all.contains(t)) {
                    all.push(t);
                }
                all
            }
        };
        let update = {
            let (dialog, everyone) = (dialog.downgrade(), everyone.clone());
            Rc::new(move || {
                let Some(d) = dialog.upgrade() else { return };
                let any = !everyone().is_empty();
                for id in &ids {
                    d.set_response_enabled(id, any);
                }
            })
        };
        let choose = {
            let (chosen, picked, search, update, ui) =
                (Rc::clone(&chosen), picked.downgrade(), search.downgrade(), Rc::clone(&update), self.clone());
            Rc::new(move |address: String| {
                if chosen.borrow().contains(&address) {
                    return;
                }
                let chip = gtk::Button::with_label(&format!("{}  ×", ui.call_name(&address)));
                chip.set_tooltip_text(Some("Remove"));
                let (chosen2, update2) = (Rc::clone(&chosen), Rc::clone(&update));
                let (address2, picked2) = (address.clone(), picked.clone());
                chip.connect_clicked(move |chip| {
                    chosen2.borrow_mut().retain(|a| *a != address2);
                    if let Some(p) = picked2.upgrade() {
                        p.remove(chip);
                    }
                    update2();
                });
                chosen.borrow_mut().push(address);
                if let Some(p) = picked.upgrade() {
                    p.append(&chip);
                }
                if let Some(s) = search.upgrade() {
                    s.set_text("");
                }
                update();
            })
        };
        let fill = {
            let (ui, results, choose) = (self.clone(), results.downgrade(), Rc::clone(&choose));
            move |query: &str| {
                let Some(results) = results.upgrade() else { return };
                results.remove_all();
                let contacts = ui.contacts.borrow();
                let found = crate::contacts::search_contacts(&contacts, query);
                let addresses = found.into_iter().flat_map(|c| c.addresses.iter().map(move |a| (c, a)));
                for (contact, address) in addresses.take(30) {
                    let Some(uri) = normalize_recipient(&address.value) else { continue };
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&contact.display_name))
                        .subtitle(glib::markup_escape_text(&address.value))
                        .activatable(true)
                        .build();
                    let choose = Rc::clone(&choose);
                    row.connect_activated(move |_| choose(uri.clone()));
                    results.append(&row);
                }
            }
        };
        fill("");
        search.connect_search_changed(move |s| {
            fill(&s.text());
            update();
        });
        search.connect_activate(move |s| {
            if let Some(address) = normalize_recipient(&s.text()) {
                choose(address);
            }
        });
        dialog.connect_response(None, move |_, response| {
            let people = everyone();
            if response != "cancel" && !people.is_empty() {
                then(people, response);
            }
        });
        dialog.set_focus(Some(&search));
        dialog.present(Some(parent));
    }

    /// `BUBBLES_DEMO=1 BUBBLES_CALLDEMO=list|ring|call|people`: show a window
    /// with made-up people and a generated picture, for checking the layout.
    fn demo_calls(&self) {
        let ui = self.clone();
        let what = std::env::var("BUBBLES_CALLDEMO").unwrap_or_default();
        glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || {
            let person = |n: &str, id: u64| Person {
                handle: format!("mailto:{n}"),
                nickname: Some(n.to_string()),
                participants: vec![id],
                can_share: true,
            };
            match what.as_str() {
                "ring" => ui.ring_here("demo", "mailto:Alice", &["mailto:Alice".into(), "mailto:Bob".into()], true),
                "call" | "people" | "screen" | "asked" => {
                    let w = CallWindow::new(&ui, &["Alice".into()], true);
                    w.set_ready(true);
                    w.connected();
                    w.level.set_value(0.6);
                    if what == "asked" {
                        w.set_people(vec![person("Alice", 1)]);
                        w.asked_for_screen(&ui, "mailto:Alice".into(), "demo".into());
                    }
                    if what == "call" || what == "screen" {
                        w.set_people(vec![person("Alice", 1), person("Bob", 2), person("Carol", 3)]);
                        for (i, pattern) in ["smpte", "ball", "pinwheel"].into_iter().enumerate() {
                            let Ok(p) = gst::parse::launch(&format!(
                                "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width=640,height=360 ! videoconvert ! gtk4paintablesink name=s"
                            )) else { return };
                            let sink = p.downcast_ref::<gst::Bin>().and_then(|b| b.by_name("s"));
                            let Some(sink) = sink else { return };
                            let paintable: gtk::gdk::Paintable = sink.property("paintable");
                            let group = if what == "screen" && i == 0 { SCREEN } else { CAMERA };
                            w.place((i as u64 + 1, group), &paintable);
                            if i == 1 {
                                w.self_view.set_paintable(Some(&paintable));
                                w.self_view.set_visible(true);
                            }
                            let _ = p.set_state(gst::State::Playing);
                            // Runs until the demo quits.
                            std::mem::forget(p);
                        }
                    }
                    // BUBBLES_CALLSHOT=out.png
                    if let Ok(path) = std::env::var("BUBBLES_CALLSHOT") {
                        let w = Rc::clone(&w);
                        w.window.present();
                        glib::timeout_add_local_once(std::time::Duration::from_millis(1700), move || {
                            w.tick();
                            glib::timeout_add_local_once(std::time::Duration::from_millis(1700), move || {
                                eprintln!("screenshot: call window {}x{} mapped {}", w.window.width(), w.window.height(), w.window.is_mapped());
                                crate::demo::save_widget(w.window.upcast_ref(), &path);
                            });
                        });
                    }
                    *ui.calls.window.borrow_mut() = Some(w);
                }
                _ => {
                    ui.show_calls();
                    let recent = |n: &str, video, outgoing, missed, ongoing| Recent {
                        guid: n.into(),
                        others: vec![format!("mailto:{n}")],
                        video,
                        outgoing,
                        missed,
                        ongoing,
                        time_ms: now_ms() as u64,
                    };
                    ui.fill_call_list(&[
                        recent("Alice", true, false, false, true),
                        recent("Bob", false, false, true, false),
                        recent("Carol", true, true, false, false),
                    ]);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_screen_gets_most_of_the_window() {
        assert_eq!(tile_places(0, 3), vec![(0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1)]);
        assert_eq!(tile_places(1, 0), vec![(0, 0, 1, 1)]);
        // The screen takes four fifths; the two cameras share the last one.
        assert_eq!(tile_places(1, 2), vec![(0, 0, 4, 2), (4, 0, 1, 1), (4, 1, 1, 1)]);
    }

    #[test]
    fn pictures_fill_a_grid() {
        assert_eq!(grid_shape(1), (1, 1));
        assert_eq!(grid_shape(2), (1, 2));
        assert_eq!(grid_shape(4), (2, 2));
        assert_eq!(grid_shape(5), (2, 3));
    }


    #[test]
    fn names_and_times_read_well() {
        let names = |n: &[&str]| list_names(&n.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(names(&["A"]), "A");
        assert_eq!(names(&["A", "B"]), "A and B");
        assert_eq!(names(&["A", "B", "C", "D"]), "A, B and 2 more");
        assert_eq!(call_time(65), "1:05");
        assert_eq!(call_time(3_700), "1:01:40");
    }

    #[test]
    fn recents_say_what_happened() {
        let mut r = Recent {
            guid: String::new(),
            others: vec![],
            video: true,
            outgoing: false,
            missed: true,
            ongoing: false,
            time_ms: 0,
        };
        assert!(describe_recent(&r).starts_with("Missed video"));
        r.ongoing = true;
        assert_eq!(describe_recent(&r), "Happening now · video");
    }
}
