//! Reacting to a message: the row of classic reactions, any emoji, and
//! stickers, plus the sticker collection those are picked from.

use super::*;
use std::cell::Cell;
use std::path::{Path, PathBuf};

/// Longest side of a sticker, in pixels; what the iPhone uses for its own.
const STICKER_EDGE: u32 = 408;

/// What was picked in the reaction menu.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Picked {
    /// One of the six classic reactions, by index.
    Classic(usize),
    Emoji(String),
    /// The picture to stick on the message.
    Sticker(PathBuf),
}

impl Picked {
    /// The reaction index and emoji, as stored; `None` for stickers.
    pub(super) fn stored(&self) -> Option<(u8, Option<String>)> {
        match self {
            Picked::Classic(i) => Some((*i as u8, None)),
            Picked::Emoji(e) => Some((crate::store::EMOJI_REACTION, Some(e.clone()))),
            Picked::Sticker(_) => None,
        }
    }
}

/// Where in the row a menu points.
type Spot = Option<gtk::gdk::Rectangle>;

/// Show `popover` on `anchor`, and let go of it once it's closed.
///
/// Pointing at a spot rather than all of a tall message leaves room above or
/// below for the whole popover.
fn show_once(popover: &gtk::Popover, anchor: &gtk::Widget, spot: Spot) {
    popover.set_parent(anchor);
    popover.set_pointing_to(spot.as_ref());
    // Later, not at once: a pick is reported just after the popover closes.
    popover.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    popover.popup();
}

/// What a message's menu offers; whatever is `None` is left out.
#[derive(Clone, Default)]
pub(super) struct MessageMenu {
    pub(super) pick: Option<Rc<dyn Fn(Picked)>>,
    /// The target of `msg.reply`.
    pub(super) reply: Option<glib::Variant>,
    /// The message's text, for Copy.
    pub(super) text: Option<String>,
    pub(super) edit: Option<Rc<dyn Fn()>>,
    pub(super) retry: Option<Rc<dyn Fn()>>,
}

/// The closest widget at or above `from`, and still inside `row`, that passes `test`.
fn above(from: Option<gtk::Widget>, row: &gtk::Widget, test: impl Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    std::iter::successors(from, |w| w.parent()).take_while(|w| w != row).find(|w| test(w))
}

thread_local! {
    /// The touch now down, or the last one, opened a message's menu.
    static HELD: Cell<bool> = const { Cell::new(false) };
}

/// Whether a link's activation is only the finger lifting off a long press.
pub(super) fn just_held() -> bool {
    HELD.take()
}

/// Where in `widget` a pointer or touch event happened.
fn place_in(event: &gtk::gdk::Event, widget: &gtk::Widget) -> Option<(f64, f64)> {
    let (x, y) = event.position()?;
    let native = widget.native()?;
    let (dx, dy) = native.surface_transform();
    let point = gtk::graphene::Point::new((x - dx) as f32, (y - dy) as f32);
    let at = native.compute_point(widget, &point)?;
    Some((at.x().into(), at.y().into()))
}

fn selectable_labels(from: &gtk::Widget, found: &mut Vec<gtk::Label>) {
    if let Some(label) = from.downcast_ref::<gtk::Label>().filter(|l| l.is_selectable()) {
        found.push(label.clone());
    }
    for child in std::iter::successors(from.first_child(), |c| c.next_sibling()) {
        selectable_labels(&child, found);
    }
}

/// Give `row` its menu: on a right-click or a long touch anywhere in it, and
/// as the `reaction.open` action.
pub(super) fn attach_menu(row: &gtk::Box, menu: MessageMenu) {
    let menu = Rc::new(menu);
    let weak = row.downgrade();
    let open: Rc<dyn Fn(Option<(f64, f64)>)> = Rc::new(move |at| {
        let Some(row) = weak.upgrade() else { return };
        let popover = gtk::Popover::builder().autohide(true).has_arrow(false).build();
        popover.add_css_class("message-menu");
        popover.connect_closed(|_| HELD.set(false));
        let spot = at.map(|(x, y)| gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        let picked = at.and_then(|(x, y)| row.pick(x, y, gtk::PickFlags::DEFAULT));
        popover.set_child(Some(&menu_page(row.upcast_ref(), &popover, &menu, picked, spot)));
        show_once(&popover, row.upcast_ref(), spot);
    });

    // An open menu is a child of the row, so presses in it come by here too.
    let weak = row.downgrade();
    let on_row = move |event: Option<gtk::gdk::Event>| {
        let row = weak.upgrade().and_then(|r| r.native()).and_then(|n| n.surface());
        event.and_then(|e| e.surface()) == row
    };

    // Both before the bubble's own handlers: its text and pictures would
    // otherwise show a menu of their own, or none for a touch.
    let click = gtk::GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (on_click, here, weak) = (open.clone(), on_row.clone(), row.downgrade());
    click.connect_pressed(move |gesture, _, x, y| {
        let Some(row) = weak.upgrade() else { return };
        let picked = row.pick(x, y, gtk::PickFlags::DEFAULT);
        let on_link = picked
            .and_then(|w| w.downcast::<gtk::Label>().ok())
            .is_some_and(|l| l.current_uri().is_some());
        // A link keeps the text's menu, which can open and copy it.
        if on_link || !here(gesture.current_event()) {
            gesture.set_state(gtk::EventSequenceState::Denied);
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        on_click(Some((x, y)));
    });
    row.add_controller(click);

    // Selectable text claims a touch the moment it lands, which would call off
    // the long press. It misses this one, and is back before the next. Links
    // claim it all the same, so a touch on text with any is timed here.
    let touch = gtk::EventControllerLegacy::new();
    touch.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (here, weak, on_hold) = (on_row.clone(), row.downgrade(), open.clone());
    let waiting: Rc<Cell<Option<(f64, f64)>>> = Rc::default();
    let turn = Rc::new(Cell::new(0u32));
    touch.connect_event(move |_, event| {
        let Some(row) = weak.upgrade().filter(|_| here(Some(event.clone()))) else {
            return glib::Propagation::Proceed;
        };
        match event.event_type() {
            gtk::gdk::EventType::TouchBegin => {
                HELD.set(false);
                turn.set(turn.get().wrapping_add(1));
                waiting.set(None);
                let mut texts = Vec::new();
                selectable_labels(row.upcast_ref(), &mut texts);
                texts.iter().for_each(|l| l.set_selectable(false));
                glib::idle_add_local_once(move || texts.iter().for_each(|l| l.set_selectable(true)));

                let Some((x, y)) = place_in(event, row.upcast_ref()) else {
                    return glib::Propagation::Proceed;
                };
                let on_links = row
                    .pick(x, y, gtk::PickFlags::DEFAULT)
                    .and_then(|w| w.downcast::<gtk::Label>().ok())
                    .is_some_and(|l| l.label().contains("<a "));
                if on_links {
                    waiting.set(Some((x, y)));
                    let (waiting, turn, on_hold, mine) = (waiting.clone(), turn.clone(), on_hold.clone(), turn.get());
                    let delay = row.settings().gtk_long_press_time().into();
                    glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
                        if turn.get() == mine && waiting.take().is_some() && !HELD.replace(true) {
                            on_hold(Some((x, y)));
                        }
                    });
                }
            }
            gtk::gdk::EventType::TouchUpdate => {
                // Moved: a scroll, not a hold.
                let still = waiting.get().zip(place_in(event, row.upcast_ref())).is_some_and(|(from, to)| {
                    (from.0 - to.0).abs().max((from.1 - to.1).abs()) < 12.0
                });
                if !still {
                    waiting.set(None);
                }
            }
            gtk::gdk::EventType::TouchEnd | gtk::gdk::EventType::TouchCancel => waiting.set(None),
            _ => {}
        }
        glib::Propagation::Proceed
    });
    row.add_controller(touch);

    let hold = gtk::GestureLongPress::builder()
        .touch_only(true)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let on_hold = open.clone();
    hold.connect_pressed(move |gesture, x, y| {
        if !on_row(gesture.last_event(gesture.current_sequence().as_ref())) {
            return;
        }
        // Lifting the finger must not also open the photo or link under it.
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if !HELD.replace(true) {
            on_hold(Some((x, y)));
        }
    });
    row.add_controller(hold);

    let actions = gtk::gio::SimpleActionGroup::new();
    let action = gtk::gio::SimpleAction::new("open", None);
    action.connect_activate(move |_, _| open(None));
    actions.add_action(&action);
    row.insert_action_group("reaction", Some(&actions));
    row.add_css_class("can-react");
}

/// The menu: the reactions in a row, over everything else the message offers.
fn menu_page(
    anchor: &gtk::Widget,
    popover: &gtk::Popover,
    menu: &MessageMenu,
    picked: Option<gtk::Widget>,
    spot: Spot,
) -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 2);
    if let Some(pick) = &menu.pick {
        page.append(&reaction_row(anchor, popover, pick, spot));
        page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    }
    let item = |icon: &str, label: &str| {
        let content = adw::ButtonContent::builder().icon_name(icon).label(label).halign(gtk::Align::Start).build();
        let button = gtk::Button::builder().child(&content).css_classes(["flat"]).build();
        let popover = popover.clone();
        button.connect_clicked(move |_| popover.popdown());
        page.append(&button);
        button
    };

    if let Some(target) = &menu.reply {
        let reply = item("mail-reply-sender-symbolic", "Reply");
        reply.set_action_name(Some("msg.reply"));
        reply.set_action_target_value(Some(target));
    }
    // What's selected in the text, or else all of it.
    let selected = above(picked.clone(), anchor, |w| w.is::<gtk::Label>())
        .and_then(|w| w.downcast::<gtk::Label>().ok())
        .and_then(|l| {
            let (from, to) = l.selection_bounds()?;
            Some(l.text().chars().skip(from as usize).take((to - from) as usize).collect::<String>())
        });
    let copies_part = selected.is_some();
    if let Some(text) = selected.or_else(|| menu.text.clone()) {
        let copy = item("edit-copy-symbolic", if copies_part { "Copy Selection" } else { "Copy" });
        let anchor = anchor.clone();
        copy.connect_clicked(move |_| anchor.clipboard().set_text(&text));
    }
    if let Some(edit) = menu.edit.clone() {
        item("document-edit-symbolic", "Edit").connect_clicked(move |_| edit());
    }
    if let Some(retry) = menu.retry.clone() {
        item("view-refresh-symbolic", "Try Again").connect_clicked(move |_| retry());
    }
    if let Some(picture) = above(picked, anchor, |w| w.has_css_class("can-save")) {
        item("document-save-symbolic", "Save Image…").connect_clicked(move |_| {
            let _ = picture.activate_action("image.save", None);
        });
    }
    page
}

fn reaction_row(
    anchor: &gtk::Widget,
    popover: &gtk::Popover,
    pick: &Rc<dyn Fn(Picked)>,
    spot: Spot,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let round = |label: &str, tip: &str| {
        gtk::Button::builder().label(label).tooltip_text(tip).css_classes(["flat", "circular"]).build()
    };

    for (i, entry) in chips::REACTIONS.iter().enumerate() {
        let button = round(entry.emoji, entry.label);
        let (pick, popover) = (pick.clone(), popover.clone());
        button.connect_clicked(move |_| {
            popover.popdown();
            pick(Picked::Classic(i));
        });
        row.append(&button);
    }

    let more = round("+", "Any Emoji");
    more.connect_clicked({
        let (pick, popover, anchor) = (pick.clone(), popover.clone(), anchor.clone());
        move |_| {
            popover.popdown();
            let chooser = gtk::EmojiChooser::new();
            let pick = pick.clone();
            chooser.connect_emoji_picked(move |_, emoji| pick(Picked::Emoji(emoji.to_string())));
            // Beside the spot it can slide up or down to fit the screen; above
            // or below, a small screen would cut it off.
            chooser.set_position(gtk::PositionType::Right);
            show_once(chooser.upcast_ref(), &anchor, spot);
        }
    });
    row.append(&more);

    let sticker = gtk::Button::builder().label("Sticker").css_classes(["flat"]).build();
    sticker.connect_clicked({
        let (pick, popover, anchor) = (pick.clone(), popover.clone(), anchor.clone());
        move |_| {
            popover.popdown();
            show_stickers(&anchor, &pick, spot);
        }
    });
    row.append(&sticker);
    row
}

// --- stickers ---

fn sticker_dir() -> PathBuf {
    glib::user_data_dir().join("bubbles").join("stickers")
}

/// Saved stickers, the last used first.
fn saved_stickers(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "png"))
        .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path())))
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, path)| path).collect()
}

/// Shrink the picture at `from` and keep it in `dir` as a sticker.
fn save_sticker(from: &Path, dir: &Path) -> Result<PathBuf, String> {
    let picture = crate::image::decode_image_rgba(from, Some(STICKER_EDGE)).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.png", glib::uuid_string_random()));
    crate::image::save_png(&picture, &path).map_err(|e| e.to_string())?;
    Ok(path)
}

fn show_stickers(anchor: &gtk::Widget, pick: &Rc<dyn Fn(Picked)>, spot: Spot) {
    let popover = gtk::Popover::builder().autohide(true).build();
    let grid = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(4)
        .max_children_per_line(4)
        .homogeneous(true)
        .build();
    let stickers = saved_stickers(&sticker_dir());
    for path in stickers.iter().take(60) {
        let picture = gtk::Picture::for_filename(path);
        picture.set_size_request(64, 64);
        let button = gtk::Button::builder().child(&picture).css_classes(["flat"]).build();
        let (pick, popover, path) = (pick.clone(), popover.clone(), path.clone());
        button.connect_clicked(move |_| {
            popover.popdown();
            // Used last, so shown first next time.
            if let Ok(file) = std::fs::File::open(&path) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
            pick(Picked::Sticker(path.clone()));
        });
        grid.insert(&button, -1);
    }

    let add = gtk::Button::builder().label("Add Sticker from Picture…").css_classes(["flat"]).build();
    add.connect_clicked({
        let (pick, popover, anchor) = (pick.clone(), popover.clone(), anchor.clone());
        move |_| {
            popover.popdown();
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("Pictures"));
            filter.add_mime_type("image/*");
            let dialog = gtk::FileDialog::builder().title("Add Sticker").default_filter(&filter).build();
            let window = anchor.root().and_then(|r| r.downcast::<gtk::Window>().ok());
            let (pick, anchor) = (pick.clone(), anchor.clone());
            dialog.open(window.as_ref(), gtk::gio::Cancellable::NONE, move |file| {
                let Some(from) = file.ok().and_then(|f| f.path()) else { return };
                gtk_bridge::spawn(
                    async move {
                        tokio::task::spawn_blocking(move || save_sticker(&from, &sticker_dir()))
                            .await
                            .unwrap_or_else(|_| Err("the picture can't be read".into()))
                    },
                    move |saved| match saved {
                        Ok(path) => pick(Picked::Sticker(path)),
                        Err(e) => {
                            let dialog = adw::AlertDialog::new(Some("Can't Use This Picture"), Some(&e));
                            dialog.add_response("ok", "OK");
                            dialog.present(Some(&anchor));
                        }
                    },
                );
            });
        }
    });

    let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
    if !stickers.is_empty() {
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(320)
            .child(&grid)
            .build();
        scroller.set_size_request(340, -1);
        column.append(&scroller);
    }
    column.append(&add);
    popover.set_child(Some(&column));
    popover.set_position(gtk::PositionType::Right);
    show_once(&popover, anchor, spot);
}

impl Ui {
    /// Download the stickers among `reactions` that are still in iCloud.
    pub(super) fn fetch_cloud_stickers(
        &self,
        reactions: &std::collections::BTreeMap<String, Vec<LiveReactionSummary>>,
        shown: &[StoredMessage],
    ) {
        for chip in shown.iter().filter_map(|m| reactions.get(&m.guid)).flatten() {
            let Some(name) = chip.detail.as_deref().filter(|d| d.starts_with(crate::store::CLOUD_STICKER)) else {
                continue;
            };
            let guid = name[crate::store::CLOUD_STICKER.len()..].to_string();
            if self.cloud_asked.borrow().contains(&guid) {
                continue;
            }
            let (store, backend, name, ui) =
                (self.store.clone(), self.backend.clone(), name.to_string(), self.clone());
            self.cloud_asked.borrow_mut().insert(guid.clone());
            let asked = guid.clone();
            gtk_bridge::spawn(
                async move {
                    // Not known until the sync has read the attachment list.
                    let Some(att) = store.cloud_sticker(guid).await.map_err(|e| e.to_string())? else {
                        return Ok(None);
                    };
                    let path = backend.download_cloud_attachment(&att).await?.to_string_lossy().into_owned();
                    store.set_sticker_path(name, path).await.map_err(|e| e.to_string())?;
                    Ok(Some(()))
                },
                move |done: Result<Option<()>, String>| match done {
                    Ok(Some(())) => ui.schedule_refresh(),
                    Ok(None) => {
                        ui.cloud_asked.borrow_mut().remove(&asked);
                    }
                    Err(e) => log::warn!("sticker download failed: {e}"),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stickers_are_shrunk_and_listed() {
        let dir = std::env::temp_dir().join(format!("bubbles-stickers-{}", glib::uuid_string_random()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = crate::image::DecodedRgba { width: 1000, height: 500, pixels: vec![9; 1000 * 500 * 4] };
        let from = dir.join("photo.source");
        crate::image::save_png(&big, &from).unwrap();
        let saved = save_sticker(&from, &dir).unwrap();
        assert_eq!(crate::image::image_dimensions_from_path(&saved), Some((408, 204)));
        assert_eq!(saved_stickers(&dir), vec![saved]);
        assert!(save_sticker(&dir.join("missing"), &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn picks_are_stored_by_index() {
        assert_eq!(Picked::Classic(3).stored(), Some((3, None)));
        assert_eq!(Picked::Emoji("🎉".into()).stored(), Some((6, Some("🎉".into()))));
        assert_eq!(Picked::Sticker("x.png".into()).stored(), None);
    }
}
