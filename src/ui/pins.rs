//! Pinned chats: the round faces above the chat list, as on the phone.
//!
//! They are the first row of the sidebar's list, so they scroll with it. Pins
//! are kept in this app's own database (`chat.pinned`, their order); they are
//! not exchanged with the phone.

use super::*;
use super::chat_list::SidebarRow;

/// As many as the phone allows.
pub(super) const MAX_PINS: usize = 9;
const PER_ROW: usize = 3;
const FACE: i32 = 66;

/// What the pinned faces remember between redraws.
#[derive(Default)]
pub(super) struct PinState {
    /// Tiles on screen, to mark the open chat.
    tiles: HashMap<i64, gtk::Widget>,
    /// A chat pinned just now, whose tile pops in once.
    fresh: Option<i64>,
    /// Message previews already shown, so only a new one pops in.
    shown: HashMap<i64, String>,
}

/// How many chats at the start of the list are pinned.
pub(super) fn pin_count(chats: &[ChatSummary]) -> usize {
    chats.iter().take_while(|c| c.pinned.is_some()).count()
}

/// The order after dragging `moved` onto `target`: it takes that place, and
/// the ones between shift over.
pub(super) fn reordered(ids: &[i64], moved: i64, target: i64) -> Vec<i64> {
    let (Some(from), Some(to)) = (ids.iter().position(|i| *i == moved), ids.iter().position(|i| *i == target)) else {
        return ids.to_vec();
    };
    let mut ids = ids.to_vec();
    ids.remove(from);
    ids.insert(to, moved);
    ids
}

impl Ui {
    /// Pin or unpin a chat, then draw the list again.
    pub(super) fn set_pinned(&self, chat_id: i64, pin: bool) {
        if pin && pin_count(&self.chats.borrow()) >= MAX_PINS {
            let dialog = adw::AlertDialog::new(
                Some("No Room for Another Pin"),
                Some(&format!("You can pin up to {MAX_PINS} conversations. Unpin one first.")),
            );
            dialog.add_response("ok", "OK");
            dialog.present(Some(&self.split));
            return;
        }
        self.pins.borrow_mut().fresh = pin.then_some(chat_id);
        let store = self.store.clone();
        self.after_pin_change(async move { store.set_chat_pinned(chat_id, pin).await });
    }

    fn after_pin_change(&self, work: impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static) {
        let ui = self.clone();
        gtk_bridge::spawn(work, move |res| {
            if let Err(e) = res {
                log::error!("could not change the pinned chats: {e:#}");
            }
            ui.reload_chats(|_| {});
        });
    }

    /// Outline the pinned face of the open chat.
    pub(super) fn mark_open_pin(&self) {
        let open = self.open_summary.borrow().as_ref().map(|c| c.id);
        for (id, tile) in &self.pins.borrow().tiles {
            if Some(*id) == open {
                tile.add_css_class("open");
            } else {
                tile.remove_css_class("open");
            }
        }
    }

    /// The list's first row: room for the header over it, then the pins.
    pub(super) fn pins_row(&self, pinned: &[ChatSummary]) -> gtk::Widget {
        let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
        self.sidebar_bars.bind_property("top-bar-height", &column, "margin-top").sync_create().build();
        self.pins.borrow_mut().tiles.clear();
        for line in pinned.chunks(PER_ROW) {
            let row = gtk::Box::builder().homogeneous(true).spacing(2).halign(gtk::Align::Center).build();
            for chat in line {
                row.append(&self.pin_tile(chat));
            }
            column.append(&row);
        }
        if !pinned.is_empty() {
            column.add_css_class("pins");
            self.pins.borrow_mut().fresh = None;
            self.mark_open_pin();
        }
        column.upcast()
    }

    fn pin_tile(&self, chat: &ChatSummary) -> gtk::Widget {
        let title = crate::contacts::chat_list_title(chat, &self.handles, &self.contacts.borrow());
        let face = gtk::Overlay::builder().width_request(88).build();
        let picture = self.chat_face(chat, FACE);
        picture.set_margin_top(14);
        picture.set_halign(gtk::Align::Center);
        face.set_child(Some(&picture));

        // An unread message shows as a little bubble over the face.
        let snippet = super::library::chat_snippet(chat, &self.contacts.borrow());
        if chat.unread > 0 && !snippet.is_empty() {
            let bubble = gtk::Label::builder()
                .label(snippet.lines().next().unwrap_or_default())
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .single_line_mode(true)
                .max_width_chars(11)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Start)
                .css_classes(["pin-preview"])
                .build();
            apply_text_scale(&bubble, 9.5);
            let before = self.pins.borrow_mut().shown.insert(chat.id, snippet.clone());
            if before.as_deref() != Some(snippet.as_str()) {
                bubble.add_css_class("pop-in");
            }
            face.add_overlay(&bubble);
            face.set_measure_overlay(&bubble, false);
            face.set_clip_overlay(&bubble, false);
        } else {
            self.pins.borrow_mut().shown.remove(&chat.id);
        }

        let name = gtk::Label::builder()
            .label(&title)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .max_width_chars(9)
            .build();
        apply_text_scale(&name, 10.0);
        let caption = gtk::Box::builder().spacing(4).halign(gtk::Align::Center).build();
        if chat.unread > 0 {
            caption.append(&unread_dot());
        }
        caption.append(&name);
        if chat.muted {
            caption.append(&super::builder::muted_mark());
        }
        let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(5).build();
        column.append(&face);
        column.append(&caption);

        let tile = gtk::Button::builder().child(&column).css_classes(["flat", "pin-tile"]).tooltip_text(&title).build();
        tile.set_size_request(88, -1);
        if self.pins.borrow().fresh == Some(chat.id) {
            tile.add_css_class("pop-in");
        }
        {
            let ui = self.clone();
            let id = chat.id;
            tile.connect_clicked(move |_| {
                deselect_all_labels();
                defocus_entry(&ui.entry);
                let chat = ui.chats.borrow().iter().find(|c| c.id == id).cloned();
                if let Some(chat) = chat {
                    ui.open_chat(&chat);
                }
            });
        }
        attach_chat_menu(self, tile.upcast_ref(), chat, false);
        self.make_draggable(&tile, chat.id);
        self.pins.borrow_mut().tiles.insert(chat.id, tile.clone().upcast());
        tile.upcast()
    }

    /// Drag a pinned face onto another to take its place.
    fn make_draggable(&self, tile: &gtk::Button, id: i64) {
        let drag = gtk::DragSource::builder()
            .actions(gtk::gdk::DragAction::MOVE)
            .content(&gtk::gdk::ContentProvider::for_value(&id.to_value()))
            // Before the button, which would take the press for itself.
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        drag.connect_drag_begin(|source, _| {
            if let Some(tile) = source.widget() {
                source.set_icon(Some(&gtk::WidgetPaintable::new(Some(&tile))), 44, 44);
                tile.add_css_class("dragging");
            }
        });
        drag.connect_drag_end(|source, _, _| {
            if let Some(tile) = source.widget() {
                tile.remove_css_class("dragging");
            }
        });
        tile.add_controller(drag);
        let drop = gtk::DropTarget::new(i64::static_type(), gtk::gdk::DragAction::MOVE);
        let ui = self.clone();
        drop.connect_drop(move |_, value, _, _| {
            let Ok(moved) = value.get::<i64>() else { return false };
            let ids: Vec<i64> = {
                let chats = ui.chats.borrow();
                chats[..pin_count(&chats)].iter().map(|c| c.id).collect()
            };
            if moved == id || !ids.contains(&moved) {
                return false;
            }
            let store = ui.store.clone();
            let order = reordered(&ids, moved, id);
            ui.after_pin_change(async move { store.set_pin_order(order).await });
            true
        });
        tile.add_controller(drop);
    }

    /// The widget for one row of the sidebar's list.
    pub(super) fn sidebar_row(&self, row: &SidebarRow) -> gtk::Widget {
        match row {
            SidebarRow::Pins(pinned) => self.pins_row(pinned),
            SidebarRow::Chat(chat) => chat_row(self, chat).upcast(),
            SidebarRow::End => {
                // Room for the search bar floating over the list.
                let room = gtk::Box::new(gtk::Orientation::Vertical, 0);
                self.sidebar_bars
                    .bind_property("bottom-bar-height", &room, "height-request")
                    .sync_create()
                    .build();
                room.upcast()
            }
        }
    }
}

/// The blue dot of a chat with something unread.
pub(super) fn unread_dot() -> gtk::Widget {
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("unread-dot");
    dot.set_valign(gtk::Align::Center);
    dot.set_halign(gtk::Align::Center);
    dot.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: i64, pinned: Option<i64>) -> ChatSummary {
        ChatSummary { id, pinned, ..Default::default() }
    }

    /// The list starts with the pins' row, so rows and chats don't line up.
    #[test]
    fn rows_lead_to_the_right_chats() {
        use super::chat_list::{chat_at_row, row_of_chat, sidebar_rows};
        for pins in 0..=2 {
            let chats: Vec<ChatSummary> = (0..4).map(|i| chat(10 + i, (i < pins).then_some(i))).collect();
            let rows = sidebar_rows(&chats);
            assert_eq!(rows.len(), 4 - pins as usize + 2);
            for (at, row) in rows.iter().enumerate() {
                let shown = chat_at_row(&chats, at).map(|c| c.id);
                match row {
                    SidebarRow::Chat(c) => {
                        assert_eq!(shown, Some(c.id));
                        assert_eq!(row_of_chat(&chats, c.id), Some(at as u32));
                    }
                    _ => assert_eq!(shown, None),
                }
            }
            assert!((0..pins).all(|i| row_of_chat(&chats, 10 + i).is_none()));
        }
    }

    #[test]
    fn a_dragged_pin_takes_the_place_it_is_dropped_on() {
        assert_eq!(reordered(&[1, 2, 3, 4], 1, 3), [2, 3, 1, 4]);
        assert_eq!(reordered(&[1, 2, 3, 4], 4, 1), [4, 1, 2, 3]);
        assert_eq!(reordered(&[1, 2], 9, 1), [1, 2]);
    }
}
