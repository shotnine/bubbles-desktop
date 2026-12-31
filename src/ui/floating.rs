//! A video in a small window of its own that stays above the others, to watch
//! while doing something else.

use super::playback::{self, Controls, Playing};
use super::*;
use gst::prelude::ElementExt;
use gstreamer as gst;
use gtk::gdk;
use std::time::Duration;

const WIDTH: i32 = 400;
/// The shorter side is never less.
const SMALLEST: f64 = 64.0;
/// How close to the edge a drag resizes.
const EDGE: f64 = 14.0;
/// Never so faint that it can't be found again.
const FAINTEST: f64 = 0.15;

thread_local! {
    /// The one that is open.
    static OPEN: RefCell<Option<(gtk::Window, gst::Element)>> = const { RefCell::new(None) };
    /// As the last one was left.
    static OPACITY: Cell<f64> = const { Cell::new(1.0) };
    static NUMBER: Cell<u32> = const { Cell::new(0) };
}

pub(super) fn close() {
    if let Some((window, player)) = OPEN.with_borrow_mut(Option::take) {
        let _ = player.set_state(gst::State::Null);
        window.close();
    }
}

/// Something else is about to play.
pub(super) fn pause() {
    OPEN.with_borrow(|open| {
        if let Some((_, player)) = open {
            let _ = player.set_state(gst::State::Paused);
        }
    });
}

/// The edge or corner at a place in a window, if it is near one.
fn edge_at(x: f64, y: f64, w: f64, h: f64) -> Option<gdk::SurfaceEdge> {
    use gdk::SurfaceEdge as E;
    // A tiny window still has a middle to move it by.
    let (ew, eh) = (EDGE.min(w / 5.0), EDGE.min(h / 5.0));
    let (left, right, top, bottom) = (x < ew, x > w - ew, y < eh, y > h - eh);
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => E::NorthWest,
        (_, true, true, _) => E::NorthEast,
        (true, _, _, true) => E::SouthWest,
        (_, true, _, true) => E::SouthEast,
        (true, ..) => E::West,
        (_, true, ..) => E::East,
        (_, _, true, _) => E::North,
        (_, _, _, true) => E::South,
        _ => return None,
    })
}

fn cursor(edge: Option<gdk::SurfaceEdge>) -> &'static str {
    use gdk::SurfaceEdge as E;
    match edge {
        Some(E::NorthWest | E::SouthEast) => "nwse-resize",
        Some(E::NorthEast | E::SouthWest) => "nesw-resize",
        Some(E::West | E::East) => "ew-resize",
        Some(E::North | E::South) => "ns-resize",
        _ => "default",
    }
}

/// The size of a window `w` by `h` that gives the video its own shape, and
/// about the room it had.
fn fitted(w: i32, h: i32, shape: f64) -> (i32, i32) {
    let room = f64::from(w.max(1)) * f64::from(h.max(1));
    let width = (room * shape).sqrt().max(SMALLEST).max(SMALLEST * shape);
    (width.round() as i32, (width / shape).round() as i32)
}

/// Whether the controls don't fit in a window of this size.
fn cramped(w: i32, h: i32) -> bool {
    w < 240 || h < 120
}

/// What is over the video at the top and at the bottom while the pointer is
/// there. In a small window they are next to it instead.
struct Tools {
    window: glib::WeakRef<gtk::Window>,
    controls: Controls,
    top: gtk::Box,
    over: [gtk::Revealer; 2],
    beside: gtk::Popover,
    words: gtk::Label,
    small: Cell<bool>,
    inside: Cell<bool>,
    waiting: Cell<bool>,
}

impl Tools {
    fn fit(&self, w: i32, h: i32) {
        let small = cramped(w, h);
        self.controls.fit(if small { i32::MAX } else { w });
        if small == self.small.replace(small) {
            return;
        }
        // Too little room to read in.
        self.words.set_opacity(if small { 0.0 } else { 1.0 });
        let both = [&self.top, &self.controls.widget];
        if small {
            let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
            for (row, over) in both.into_iter().zip(&self.over) {
                over.set_child(gtk::Widget::NONE);
                list.append(row);
            }
            self.beside.set_child(Some(&list));
        } else {
            self.beside.popdown();
            if let Some(list) = self.beside.child().and_downcast::<gtk::Box>() {
                both.into_iter().for_each(|row| list.remove(row));
            }
            self.beside.set_child(gtk::Widget::NONE);
            both.into_iter().zip(&self.over).for_each(|(row, over)| over.set_child(Some(row)));
        }
        self.show(self.inside.get());
    }

    fn show(&self, on: bool) {
        let small = self.small.get();
        self.over.iter().for_each(|o| o.set_reveal_child(on && !small));
        if !(on && small) {
            self.beside.popdown();
        } else if !self.beside.is_visible() {
            self.beside.popup();
        }
    }

    fn enter(&self) {
        self.inside.set(true);
        self.show(true);
    }

    /// They stay a moment, to get from the video to those next to it, and as
    /// long as a menu is open.
    fn leave(self: &Rc<Self>, after: Duration) {
        self.inside.set(false);
        if self.waiting.replace(true) {
            return;
        }
        let this = self.clone();
        glib::timeout_add_local(after, move || {
            let open = this.window.upgrade().is_some();
            if open && !this.inside.get() && this.controls.in_use() {
                return glib::ControlFlow::Continue;
            }
            this.waiting.set(false);
            if open && !this.inside.get() {
                this.show(false);
            }
            glib::ControlFlow::Break
        });
    }

    fn watch(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>) {
        let motion = gtk::EventControllerMotion::new();
        let t = self.clone();
        motion.connect_enter(move |_, _, _| t.enter());
        let t = self.clone();
        motion.connect_leave(move |_| t.leave(Duration::from_millis(400)));
        widget.add_controller(motion);
    }
}

/// Plasma's window manager keeps the window called `title` above others and
/// puts it in the corner, or under the pointer if it is `held`. Apps can't do
/// that themselves on Wayland.
async fn keep_above(title: &str, held: bool) -> Result<(), String> {
    let place = if held {
        "x: workspace.cursorPos.x - g.width / 2, y: workspace.cursorPos.y - g.height / 2"
    } else {
        "x: room.x + room.width - g.width - 24, y: room.y + room.height - g.height - 24"
    };
    let script = format!(
        "const mine = workspace.windowList().find(w => w.caption === {title:?});
         if (mine && !mine.keepAbove) {{
             mine.keepAbove = true;
             mine.skipTaskbar = true;
             mine.skipPager = true;
             const room = workspace.clientArea(KWin.PlacementArea, mine);
             const g = mine.frameGeometry;
             mine.frameGeometry = {{
                 {place},
                 width: g.width, height: g.height }};
         }}"
    );
    let path = glib::user_runtime_dir().join("bubbles-floating.js");
    std::fs::write(&path, script).map_err(|e| e.to_string())?;
    let bus = gtk::gio::bus_get_future(gtk::gio::BusType::Session).await.map_err(|e| e.to_string())?;
    let call = |at: &str, interface: &str, method: &str, with: Option<glib::Variant>| {
        bus.call_future(Some("org.kde.KWin"), at, interface, method, with.as_ref(), None, gtk::gio::DBusCallFlags::NONE, 3000)
    };
    const NAME: &str = "bubbles-floating";
    const SCRIPTING: &str = "org.kde.kwin.Scripting";
    let _ = call("/Scripting", SCRIPTING, "unloadScript", Some((NAME,).to_variant())).await;
    let file = path.to_string_lossy().into_owned();
    let loaded = call("/Scripting", SCRIPTING, "loadScript", Some((file, NAME).to_variant())).await;
    let number = loaded.map_err(|e| e.to_string())?.child_value(0).get::<i32>().filter(|n| *n >= 0).ok_or("not loaded")?;
    let ran = call(&format!("/Scripting/Script{number}"), "org.kde.kwin.Script", "run", None).await;
    let _ = call("/Scripting", SCRIPTING, "unloadScript", Some((NAME,).to_variant())).await;
    let _ = std::fs::remove_file(&path);
    ran.map(|_| ()).map_err(|e| e.to_string())
}

/// `host`: the viewer it came from and can go back to. `held`: it is being
/// dragged with the mouse, and stays under it.
pub(super) fn show(host: &gtk::Overlay, video: Playing, held: bool) {
    if let Some((old, _)) = OPEN.with_borrow_mut(Option::take) {
        old.close();
    }
    let shape = {
        let picture = video.picture.clone();
        move || Some(picture.intrinsic_aspect_ratio()).filter(|r| *r > 0.0).unwrap_or(16.0 / 9.0)
    };
    NUMBER.set(NUMBER.get() + 1);
    let title = format!("Bubbles Video {}", NUMBER.get());
    let (w, h) = fitted(WIDTH, WIDTH * 9 / 16, shape());
    // Not one of the application's windows: those are for messages.
    let window = gtk::Window::builder()
        .title(&title)
        .decorated(false)
        .default_width(w)
        .default_height(h)
        .css_classes(["floating-video"])
        .build();

    let picture = gtk::Picture::builder()
        .paintable(&video.picture)
        .content_fit(gtk::ContentFit::Contain)
        .can_shrink(true)
        .overflow(gtk::Overflow::Hidden)
        .opacity(OPACITY.get())
        .build();
    let base = gtk::Box::new(gtk::Orientation::Vertical, 0);
    base.set_size_request(SMALLEST as i32, SMALLEST as i32);
    base.set_vexpand(true);
    let all = gtk::Overlay::builder().child(&base).build();
    all.add_overlay(&picture);

    let words = gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .margin_bottom(52)
        .margin_start(8)
        .margin_end(8)
        .can_target(false)
        .css_classes(["captions"])
        .build();
    all.add_overlay(&words);
    super::rotated::twist(&picture, &video.picture);
    super::audio::follow_captions(&words, &video.player, video.captions.clone());

    // Whether the video goes back to the viewer, so closing doesn't end it.
    let returns = Rc::new(Cell::new(false));
    let back = playback::button("go-home-symbolic", "Back to Bubbles (P)");
    {
        let (host, video, window, returns) = (host.clone(), video.clone(), window.downgrade(), returns.clone());
        back.connect_clicked(move |_| {
            // Gone if the viewer was in a dialog that is closed by now.
            let (Some(window), Some(main)) = (window.upgrade(), host.root().and_downcast::<gtk::Window>()) else { return };
            returns.set(true);
            window.close();
            super::media::view_video(&host, video.clone());
            main.present();
        });
    }
    let see = gtk::Scale::with_range(gtk::Orientation::Horizontal, FAINTEST, 1.0, 0.05);
    see.set_size_request(80, -1);
    see.set_hexpand(true);
    see.set_value(OPACITY.get());
    see.set_tooltip_text(Some("Transparency (or scroll over the video)"));
    let pic = picture.clone();
    see.connect_value_changed(move |s| {
        OPACITY.set(s.value());
        pic.set_opacity(s.value());
    });
    let close: Rc<dyn Fn()> = {
        let window = window.downgrade();
        Rc::new(move || {
            if let Some(window) = window.upgrade() {
                window.close();
            }
        })
    };
    let controls = Controls::new(&video, &words, true, &[], close.clone());
    // Over the top of the video: how clear it is, and the ways out.
    let top = gtk::Box::builder().spacing(4).css_classes(["video-controls"]).build();
    let end = playback::button("window-close-symbolic", "Close (Esc)");
    let c = close.clone();
    end.connect_clicked(move |_| c());
    top.append(&gtk::Image::builder().icon_name("display-brightness-symbolic").margin_start(6).tooltip_text("Transparency").build());
    for w in [see.upcast_ref::<gtk::Widget>(), back.upcast_ref(), end.upcast_ref()] {
        w.set_focusable(false);
        top.append(w);
    }
    let over = [(gtk::Align::Start, top.upcast_ref::<gtk::Widget>()), (gtk::Align::End, controls.widget.upcast_ref())].map(|(side, row)| {
        let over = gtk::Revealer::builder()
            .child(row)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .valign(side)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .reveal_child(true)
            .build();
        all.add_overlay(&over);
        over
    });
    // The popover isn't in the video itself: drags in it are its own.
    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.append(&all);
    window.set_child(Some(&frame));
    let beside = gtk::Popover::builder().autohide(false).has_arrow(false).css_classes(["beside-video"]).build();
    beside.set_position(gtk::PositionType::Bottom);
    beside.set_parent(&frame);
    let tools = Rc::new(Tools {
        window: window.downgrade(),
        controls: controls.clone(),
        top,
        over,
        beside: beside.clone(),
        words: words.clone(),
        small: Cell::new(false),
        inside: Cell::new(false),
        waiting: Cell::new(false),
    });
    tools.watch(&all);
    tools.watch(&beside);
    tools.fit(w, h);
    // There at first, to be seen.
    tools.leave(Duration::from_secs(3));

    let motion = gtk::EventControllerMotion::new();
    motion.connect_motion(|m, x, y| {
        if let Some(w) = m.widget() {
            w.set_cursor_from_name(Some(cursor(edge_at(x, y, w.width().into(), w.height().into()))));
        }
    });
    all.add_controller(motion);

    // Dragging moves it, or resizes it from an edge; a click plays or pauses.
    let drag = gtk::GestureDrag::new();
    let win = window.downgrade();
    drag.connect_drag_update(move |g, dx, dy| {
        let (Some(window), Some((x, y))) = (win.upgrade(), g.start_point()) else { return };
        if dx.hypot(dy) < 5.0 {
            return;
        }
        let (Some(device), Some(top)) = (g.device(), window.surface().and_downcast::<gdk::Toplevel>()) else { return };
        let (button, time) = (g.current_button() as i32, g.current_event_time());
        match edge_at(x, y, window.width().into(), window.height().into()) {
            Some(edge) => top.begin_resize(edge, Some(&device), button, x, y, time),
            None => top.begin_move(&device, button, x, y, time),
        }
        // From here on it's the window manager's.
        g.set_state(gtk::EventSequenceState::Claimed);
        g.reset();
    });
    all.add_controller(drag);
    let click = gtk::GestureClick::new();
    let c = controls.clone();
    click.connect_released(move |_, _, _, _| c.toggle());
    picture.add_controller(click);
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    scroll.connect_scroll(move |_, _, dy| {
        see.set_value(see.value() - dy * 0.05);
        glib::Propagation::Stop
    });
    all.add_controller(scroll);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let end = close.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        match key {
            gdk::Key::Escape => end(),
            gdk::Key::p => back.emit_clicked(),
            key if controls.key(key) => {}
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);

    // After resizing or turning it, the window takes the video's shape again.
    let due = Rc::new(Cell::new(0u32));
    let fit = {
        let win = window.downgrade();
        Rc::new(move || {
            due.set(due.get() + 1);
            let (win, due, mine, shape) = (win.clone(), due.clone(), due.get(), shape.clone());
            glib::timeout_add_local_once(Duration::from_millis(350), move || {
                let Some(window) = win.upgrade().filter(|w| due.get() == mine && !w.is_fullscreen()) else { return };
                let (w, h) = (window.width(), window.height());
                let (to_w, to_h) = fitted(w, h, shape());
                if (w - to_w).abs() > 2 || (h - to_h).abs() > 2 {
                    window.set_default_size(to_w, to_h);
                }
            });
        })
    };
    let sized = {
        let fit = fit.clone();
        move |w: &gtk::Window| {
            tools.fit(w.default_width(), w.default_height());
            fit();
        }
    };
    window.connect_default_width_notify(sized.clone());
    window.connect_default_height_notify(sized);
    let changed = RefCell::new(Some(video.picture.connect_invalidate_size(move |_| fit())));

    let (player, turned) = (video.player.clone(), video.picture.clone());
    window.connect_close_request(move |window| {
        if let Some(id) = changed.take() {
            turned.disconnect(id);
            beside.unparent();
        }
        if !returns.get() {
            let _ = player.set_state(gst::State::Null);
        }
        OPEN.with_borrow_mut(|open| {
            if open.as_ref().is_some_and(|(w, _)| w == window) {
                *open = None;
            }
        });
        glib::Propagation::Proceed
    });
    OPEN.with_borrow_mut(|open| *open = Some((window.clone(), video.player.clone())));
    window.present();
    glib::spawn_future_local(async move {
        // Once the window manager knows it; again in case it was slower. Held
        // by the mouse, there is less time.
        for wait in if held { [90, 350] } else { [250, 600] } {
            glib::timeout_future(Duration::from_millis(wait)).await;
            if let Err(e) = keep_above(&title, held).await {
                log::info!("the video window can't be kept above others here: {e}");
            }
            if held && wait == 90 {
                go_on_dragging(&window);
            }
        }
    });
}

/// The drag that made the window goes on as one that moves it.
fn go_on_dragging(window: &gtk::Window) {
    let pointer = WidgetExt::display(window).default_seat().and_then(|s| s.pointer());
    let (Some(pointer), Some(top)) = (pointer, window.surface().and_downcast::<gdk::Toplevel>()) else { return };
    // Let go already? Wayland knows by itself, and doesn't tell here.
    let wayland = WidgetExt::display(window).backend().is_wayland();
    if wayland || pointer.modifier_state().contains(gdk::ModifierType::BUTTON1_MASK) {
        top.begin_move(&pointer, 1, f64::from(window.width()) / 2.0, f64::from(window.height()) / 2.0, gdk::CURRENT_TIME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_resize_and_the_middle_moves() {
        let at = |x, y| edge_at(x, y, 400.0, 225.0);
        assert_eq!(at(200.0, 100.0), None);
        assert_eq!(at(2.0, 3.0), Some(gdk::SurfaceEdge::NorthWest));
        assert_eq!(at(399.0, 224.0), Some(gdk::SurfaceEdge::SouthEast));
        assert_eq!(at(200.0, 224.0), Some(gdk::SurfaceEdge::South));
    }

    #[test]
    fn the_window_takes_the_videos_shape() {
        assert_eq!(fitted(400, 225, 16.0 / 9.0), (400, 225));
        assert_eq!(fitted(480, 270, 9.0 / 16.0), (270, 480), "turned");
        assert_eq!((fitted(10, 10, 2.0), fitted(10, 10, 0.5)), ((128, 64), (64, 128)), "still to be seen");
    }

    #[test]
    fn a_tiny_window_can_be_moved_and_has_its_controls_outside() {
        assert_eq!(edge_at(32.0, 32.0, 64.0, 64.0), None);
        assert!(cramped(128, 72) && cramped(400, 100) && !cramped(400, 225));
    }
}
