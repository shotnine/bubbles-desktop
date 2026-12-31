//! Generic / message widget builders extracted from [`super`](mod.rs).
//! Free functions that construct GTK widgets for the conversation timeline,
//! chat rows, text-scale label helpers, reaction chips, typing indicator,
//! and the CSS installer.

use super::*;
use super::media::{image_widget, video_widget};
use super::link_preview::link_preview_card;
use crate::store::{group_attachments, AttachmentGroup};

// ---------------------------------------------------------------
// ChipEntry — stored in the chip map
// ---------------------------------------------------------------

/// Maps target message guid → ChipEntry. Populated after every populate_messages
/// rebuild and after every append/prepend, used by `reload_messages` to apply
/// `UpdateChips` in place without rebuilding the view.
#[derive(Clone)]
pub(super) struct ChipEntry {
    /// The bubble widget, or — if the message currently has a chip — the
    /// `gtk::Overlay` wrapping the bubble. Used to find the bubble in the
    /// "add first chip" case (where the bubble is still a plain Box) and to
    /// find the overlay in the "update/remove chip" cases.
    pub(super) bubble: gtk::Widget,
    /// The timestamp label belonging to this message row.
    pub(super) timestamp: gtk::Label,
    /// Whether this message was sent by the local user.
    pub(super) is_from_me: bool,
    /// Who wrote it (see `group_key`).
    pub(super) who: String,
    /// Message timestamp in timeline order, used when a prepend changes the
    /// latest message for either sender direction.
    pub(super) date: i64,
    /// The chip widget, if the message currently has reactions. `None` means
    /// the message was rendered without a chip and we'd need to add one (the
    /// "add first chip" case).
    pub(super) chip: Option<gtk::Widget>,
}

// ---------------------------------------------------------------
// Reaction chips
// ---------------------------------------------------------------

/// A row of small reaction chips overlaid on a message bubble corner. Each chip
/// shows the emoji and, if count > 1, a count. Chips for reactions the current
/// user sent get a distinct visual class.
pub(super) fn reaction_chips_row(chips: &[LiveReactionSummary]) -> gtk::Widget {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .margin_top(0)
        .margin_bottom(0)
        .build();
    row.add_css_class("reaction-chips");
    populate_chips_row(&row, chips);
    row.upcast()
}

/// Clear `row` and re-populate it with one `gtk::Label` per chip.
/// Used for in-place updates when the chip widget already exists.
pub(super) fn populate_chips_row(row: &gtk::Box, chips: &[LiveReactionSummary]) {
    while let Some(child) = row.first_child() {
        row.remove(&child);
    }
    for chip in chips {
        if chip.reaction_index == crate::store::STICKER_REACTION {
            let file = chip.detail.as_ref().filter(|d| std::path::Path::new(d).is_file());
            if let Some(path) = file {
                row.append(&sticker_image(path));
                continue;
            }
        }
        let emoji = match chip.reaction_index {
            crate::store::EMOJI_REACTION => chip.detail.as_deref().unwrap_or("?"),
            crate::store::STICKER_REACTION => "Sticker",
            classic => chips::code_to_emoji(2000 + classic as i64).unwrap_or("?"),
        };
        let text = if chip.count > 1 {
            format!("{} {}", emoji, chip.count)
        } else {
            emoji.to_string()
        };
        // Not stretched to the height of a sticker beside it.
        let label = gtk::Label::builder().label(&text).valign(gtk::Align::End).build();
        if chip.my_reacted {
            label.add_css_class("reaction-chip-self");
        } else {
            label.add_css_class("reaction-chip");
        }
        row.append(&label);
    }
}

/// How big a sticker is shown on a message.
const STICKER_SIZE: i32 = 56;

/// A sticker's picture, decoded in the background (iPhone ones are HEIC).
fn sticker_image(path: &str) -> gtk::Widget {
    let image = gtk::Image::new();
    image.set_pixel_size(STICKER_SIZE);
    let weak = image.downgrade();
    crate::image::schedule_image_loads(vec![path.into()], Some(168), move |loaded| {
        match (loaded, weak.upgrade()) {
            (Ok(picture), Some(image)) => {
                image.set_paintable(Some(&super::media::texture_from_rgba(picture)))
            }
            (Err(e), Some(image)) => {
                log::warn!("sticker can't be shown: {e}");
                image.set_icon_name(Some("image-missing-symbolic"));
            }
            _ => {}
        }
    });
    image.upcast()
}

// ---------------------------------------------------------------
// Small timeline helpers
// ---------------------------------------------------------------

pub(super) fn receipt_label(text: &str) -> gtk::Widget {
    let l = gtk::Label::builder()
        .label(text)
        .halign(gtk::Align::End)
        .margin_end(16)
        .margin_top(1)
        .margin_bottom(4)
        .build();
    l.add_css_class("dim-label");
    l.add_css_class("caption");
    apply_text_scale(&l, 10.0);
    l.upcast()
}

/// A centered "New messages" divider with hairlines on each side.
pub(super) fn unread_marker() -> gtk::Widget {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(14)
        .margin_end(14)
        .margin_top(10)
        .margin_bottom(2)
        .build();
    let left = gtk::Separator::new(gtk::Orientation::Horizontal);
    left.set_hexpand(true);
    left.set_valign(gtk::Align::Center);
    let lbl = gtk::Label::builder().label("New messages").build();
    lbl.add_css_class("unread-marker");
    apply_text_scale(&lbl, 11.0);
    let right = gtk::Separator::new(gtk::Orientation::Horizontal);
    right.set_hexpand(true);
    right.set_valign(gtk::Align::Center);
    row.append(&left);
    row.append(&lbl);
    row.append(&right);
    row.upcast()
}

/// A centered date-separator divider with hairlines on each side.
/// Used to separate groups of messages from different calendar dates.
pub(super) fn date_divider(text: &str) -> gtk::Widget {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(14)
        .margin_end(14)
        .margin_top(10)
        .margin_bottom(2)
        .build();
    row.add_css_class("date-divider");
    let left = gtk::Separator::new(gtk::Orientation::Horizontal);
    left.set_hexpand(true);
    left.set_valign(gtk::Align::Center);
    let lbl = gtk::Label::builder().label(text).build();
    lbl.add_css_class("dim-label");
    lbl.add_css_class("caption");
    apply_text_scale(&lbl, 11.0);
    let right = gtk::Separator::new(gtk::Orientation::Horizontal);
    right.set_hexpand(true);
    right.set_valign(gtk::Align::Center);
    row.append(&left);
    row.append(&lbl);
    row.append(&right);
    row.upcast()
}

// ---------------------------------------------------------------
// Text-scale / CSS helpers
// ---------------------------------------------------------------

/// A shared per-base-size CSS provider entry. Each base size (e.g. 10pt, 13pt)
/// gets exactly one provider and one stable class name so that
/// `refresh_chat_text_css` can rewrite the rule in place for all widgets at
/// once.
struct ChatTextProviderEntry {
    base_pt: f64,
    provider: gtk::CssProvider,
}

// Map from base-size key (base_pt × 100 rounded) to the shared provider.
// Lives in a `thread_local!` because `gtk::CssProvider` isn't `Send + Sync`.
thread_local! {
    static CHAT_TEXT_PROVIDERS: RefCell<HashMap<u64, ChatTextProviderEntry>> =
        RefCell::new(HashMap::new());
}

/// Convert a base point size to a stable integer key for the provider map.
fn base_key(base_pt: f64) -> u64 {
    (base_pt * 100.0).round() as u64
}

/// Build the CSS rule string for a given base point size using the current
/// `text_scale::get()` offset. Pure: no GTK, no I/O, no side effects. Used by
/// `apply_text_scale` and `refresh_chat_text_css` to keep the format in one
/// place.
pub(crate) fn chat_text_css(base_pt: f64) -> String {
    let offset = crate::text_scale::get();
    let key = base_key(base_pt);
    let class = format!("text-scale-{}", key);
    format!(".{} {{ font-size: {:.2}pt; }}", class, base_pt + offset)
}

/// Apply the current text size offset to a widget's font via a **shared**
/// per-base-size CSS provider. The offset is in points and added to the base
/// size. All widgets with the same base size share one provider and one CSS
/// class, so a single `refresh_chat_text_css()` call updates every widget on
/// the next paint without a rebuild.
pub(super) fn apply_text_scale(w: &impl IsA<gtk::Widget>, base_pt: f64) {
    use gtk::prelude::*;
    let key = base_key(base_pt);
    let class = format!("text-scale-{}", key);

    CHAT_TEXT_PROVIDERS.with(|p| {
        let mut map = p.borrow_mut();
        map.entry(key).or_insert_with(|| {
            let provider = gtk::CssProvider::new();
            let css = chat_text_css(base_pt);
            provider.load_from_string(&css);
            gtk::style_context_add_provider_for_display(
                &w.display(),
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            ChatTextProviderEntry {
                base_pt,
                provider,
            }
        });
    });

    w.add_css_class(&class);
}

/// Rewrite the CSS rule on every registered per-base-size chat-text provider
/// using the current `text_scale::get()` offset.  All widgets sharing those
/// providers pick up the new size on the next paint — no rebuild needed.
pub(super) fn refresh_chat_text_css() {
    // Collect cloned entries so we don't hold the RefCell borrow across
    // `load_from_string` (which may acquire an internal lock on the provider).
    let entries: Vec<(f64, gtk::CssProvider)> = CHAT_TEXT_PROVIDERS.with(|p| {
        p.borrow()
            .values()
            .map(|e| (e.base_pt, e.provider.clone()))
            .collect()
    });
    for (base_pt, provider) in entries {
        let css = chat_text_css(base_pt);
        provider.load_from_string(&css);
    }
}

/// CSS class assigned to the live chat-text-size preview bubble in the
/// preferences dialog. Stable across value changes so we can rewrite the
/// rule in place instead of stacking providers.
const PREVIEW_CLASS: &str = "text-scale-preview";

/// The one and only CSS provider that drives the live preview. Registered
/// for the display exactly once (the first time the preferences dialog is
/// opened); `refresh_preview_css` just rewrites the rule on the same
/// provider across subsequent opens. `gtk::CssProvider` isn't `Send + Sync`
/// so we can't stash it in a global `OnceLock`; instead we keep it on the
/// main thread via `Rc<RefCell<Option<_>>>` and initialize it on first use.
/// This guarantees we only ever register one provider for the preview
/// class, no matter how many times the dialog is opened.
fn preview_provider_cell() -> Rc<RefCell<Option<gtk::CssProvider>>> {
    thread_local! {
        static CELL: std::cell::OnceCell<Rc<RefCell<Option<gtk::CssProvider>>>> = const { std::cell::OnceCell::new() };
    }
    CELL.with(|c| {
        c.get_or_init(|| {
            let cell: Rc<RefCell<Option<gtk::CssProvider>>> = Rc::new(RefCell::new(None));
            let provider = gtk::CssProvider::new();
            if let Some(display) = gtk::gdk::Display::default() {
                gtk::style_context_add_provider_for_display(
                    &display,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            }
            *cell.borrow_mut() = Some(provider);
            cell
        })
        .clone()
    })
}

/// Rewrite the rule on `PREVIEW_CLASS` to reflect the current offset, using
/// the same 13pt base a real incoming bubble's `body_text` uses. Cheap: it
/// just swaps the rule on the existing provider. The widget is never
/// rebuilt, so the change shows up on the very next paint.
pub(super) fn refresh_preview_css() {
    let offset = crate::text_scale::get();
    let css = format!(
        ".{} {{ font-size: {:.2}pt; }}",
        PREVIEW_CLASS,
        13.0 + offset
    );
    // Clone the Rc so the borrow on the RefCell ends before the load call:
    // we only need a short-lived reference to the provider.
    let provider = preview_provider_cell().borrow().clone();
    if let Some(p) = provider {
        p.load_from_string(&css);
    }
}

// ---------------------------------------------------------------
// Selectable label tracking (click-outside clear, cursor management)
// ---------------------------------------------------------------

// All selectable text labels currently in the message timeline. Held as
// weak refs so labels destroyed on a `populate_messages` rebuild are
// silently skipped. Drives the "click outside the textbox clears the
// highlight/cursor" behavior — the per-label `notify::cursor-position`
// hook clears the *others* when the user clicks into a new label, and the
// click handlers on the message container, chat list, and compose entry
// clear *all* of them when the user clicks anywhere else.
thread_local! {
    static SELECTABLE_LABELS: RefCell<Vec<glib::WeakRef<gtk::Label>>> =
        const { RefCell::new(Vec::new()) };
}

/// Deselect every registered label. Sets the selection bounds to a single
/// point at the current cursor (so any visible highlight disappears without
/// jumping the caret), and yanks focus off the label if it currently holds
/// it — that's what hides the blinking cursor. We only yank focus when the
/// label is the focused widget, so this never steals focus from the compose
/// entry the user is typing in.
pub(super) fn deselect_all_labels() {
    SELECTABLE_LABELS.with(|labels| {
        let mut labels = labels.borrow_mut();
        labels.retain(|weak| {
            if let Some(label) = weak.upgrade() {
                clear_label_selection_and_cursor(&label);
                true
            } else {
                false
            }
        });
    });
}

/// Deselect every registered label except `active`. Used when the user
/// clicks into a different label — the new one takes focus and the old one
/// must drop both its selection and its blinking cursor. Does not touch
/// focus, since the new active label needs it.
pub(super) fn deselect_all_labels_except(active: &gtk::Label) {
    SELECTABLE_LABELS.with(|labels| {
        let mut labels = labels.borrow_mut();
        labels.retain(|weak| {
            if let Some(label) = weak.upgrade() {
                if !std::ptr::eq(label.as_ptr(), active.as_ptr()) {
                    clear_label_selection_and_cursor(&label);
                }
                true
            } else {
                false
            }
        });
    });
}

/// Drop the highlight on `label` (if any) and hide its cursor. A label that
/// isn't focused has no visible cursor, so we skip the focus yank in that
/// case — yanking focus from an unfocused label would steal it from the
/// compose entry, which would be very rude while the user is typing.
fn clear_label_selection_and_cursor(label: &gtk::Label) {
    // Setting start == end at the current cursor position clears the
    // selection while leaving the caret where the user put it; we then
    // move focus off the label to hide the caret itself.
    if label.selection_bounds().is_some() {
        // Setting start == end collapses any highlight to a single point;
        // the caret is then hidden by the focus yank below. We don't bother
        // reading the current cursor position — the selection bounds (the
        // visible highlight) is the only thing the user actually sees, and
        // collapsing it to a point is enough to make it disappear.
        label.select_region(0, 0);
    }
    if label.has_focus() {
        if let Some(root) = label.root() {
            root.set_focus(None::<&gtk::Widget>);
        }
    }
}

/// Register `label` so the click-outside handlers can find and clear it.
/// Also wires up the per-label `notify::cursor-position` hook so that
/// clicking *into* this label (the cursor moves here) automatically clears
/// the previously-highlighted label.
pub(super) fn register_selectable_label(label: &gtk::Label) {
    let weak = label.downgrade();
    SELECTABLE_LABELS.with(|labels| {
        labels.borrow_mut().push(weak);
    });
    // When the cursor moves in this label — i.e. the user just clicked on
    // its text — the previously-focused label must give up its selection
    // and cursor. The "give up" call is in `clear_label_selection_and_cursor`,
    // which only yanks focus if the losing label was the one holding it.
    let label_weak = label.downgrade();
    label.connect_notify_local(Some("cursor-position"), move |_label, _pspec| {
        if let Some(active) = label_weak.upgrade() {
            deselect_all_labels_except(&active);
        }
    });
}

/// Drop focus from the compose `entry` and collapse any active text
/// selection inside it. Called when the user clicks somewhere that isn't
/// the entry — a message, the chat sidebar, the chat-view background — so
/// the blue focus outline disappears and they don't come back to a stale
/// highlight sitting in the draft they're about to overwrite. Yanking
/// focus to NULL is the only way to hide the focus outline; a click on a
/// non-focusable widget (like a Box or the scrolled viewport background)
/// wouldn't otherwise change focus, so the entry would keep its outline.
///
/// Note: `entry.has_focus()` is NOT a reliable gate here. GTK4's
/// `GtkEntry` delegates input focus to an internal `GtkText` child, so
/// `has_focus()` on the entry itself returns `false` even when the entry
/// is the visibly-focused widget. We always yank focus to NULL — it's
/// safe to do so (a no-op when nothing is focused) and avoids the
/// outline lingering after a background click.
pub(super) fn defocus_entry(entry: &gtk::Entry) {
    // Collapse any text selection to a single point at the current cursor.
    // The caret itself is hidden by the focus yank below.
    let pos: i32 = gtk::glib::object::ObjectExt::property(entry, "cursor-position");
    entry.select_region(pos, pos);
    if let Some(root) = entry.root() {
        root.set_focus(None::<&gtk::Widget>);
    }
}

// ---------------------------------------------------------------
// Preview bubble
// ---------------------------------------------------------------

/// Build a small incoming-style chat bubble holding a sample sentence. The
/// text uses [`PREVIEW_CLASS`] so its size is driven by the live CSS rule
/// that `refresh_preview_css` rewrites on every +/- click. Styled to match
/// the real `bubble-in` so the preview is a faithful "what my chats will
/// look like" sample rather than a generic text box.
pub(super) fn build_preview_bubble() -> gtk::Widget {
    let bubble = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .build();
    bubble.add_css_class("bubble");
    bubble.add_css_class("bubble-in");
    // Cap the bubble width so the preview stays compact even at large
    // text sizes — matches the cap on real bubbles so the comparison is
    // honest, not just a wide textarea.
    bubble.set_size_request(160, -1);
    let label = gtk::Label::builder()
        .label("The quick brown fox jumps over the lazy dog.")
        .wrap(true)
        .xalign(0.0)
        .max_width_chars(28)
        .build();
    label.add_css_class(PREVIEW_CLASS);
    bubble.append(&label);
    bubble.upcast()
}

// ---------------------------------------------------------------
// Widgets that depend on Ui (chat_row, message_widget, …)
// ---------------------------------------------------------------

/// A sidebar row: avatar + chat name + unread badge, with right-click context
/// menu and long-press selection gesture.
/// One sidebar row's content. The sidebar is a `gtk::ListView`, which builds
/// these only for the rows on screen (binding them as they scroll in), so a
/// long chat history costs nothing to show.
pub(super) fn chat_row(ui: &Ui, c: &ChatSummary) -> gtk::Box {
    let title = crate::contacts::chat_list_title(c, &ui.handles, &ui.contacts.borrow());
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.add_css_class("navigation-sidebar-row");
    if ui.chat_selection.borrow().is_selected(c.id) {
        row.add_css_class("chat-row-selected");
    }

    let box_ = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_end(8)
        .build();

    // The unread dot has a gutter of its own, so the faces line up.
    let gutter = gtk::CenterBox::builder().width_request(14).build();
    if c.unread > 0 {
        gutter.set_center_widget(Some(&super::pins::unread_dot()));
    }
    box_.append(&gutter);

    let avatar = avatar::AvatarWidget::new(46, &title);
    avatar.widget().set_valign(gtk::Align::Center);
    avatar.widget().set_hexpand(false);

    // Precedence: custom avatar photo (file on disk) → contact photo (EDS) → initials.
    if let Some(path) = chat_avatar_custom_path(c) {
        if let Some(pixbuf) = avatar_pixbuf_from_path(path, 46) {
            avatar.set_custom_pixbuf(Some(&pixbuf));
        }
    } else if let Some(bytes) = crate::contacts::chat_avatar_bytes(c, &ui.handles, &ui.contacts.borrow()) {
        if let Some(pixbuf) = avatar_pixbuf_from_bytes(bytes, 46) {
            avatar.set_custom_pixbuf(Some(&pixbuf));
        }
    }

    box_.append(avatar.widget());

    let title_label = gtk::Label::builder()
        .label(&title)
        .max_width_chars(24)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    title_label.set_hexpand(true);
    title_label.set_xalign(0.0);
    title_label.add_css_class("chat-row-name");
    apply_text_scale(&title_label, 13.0);
    // Like the phone: name and time, over the newest message.
    let small = |text: &str| {
        let label = gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .css_classes(["dim-label"])
            .build();
        apply_text_scale(&label, 11.0);
        label
    };
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    top.append(&title_label);
    if c.muted {
        top.append(&muted_mark());
    }
    if let Some(date) = c.last_message_date {
        let when = small(&super::library::short_when(date));
        when.set_ellipsize(gtk::pango::EllipsizeMode::None);
        top.append(&when);
    }
    let lines = gtk::Box::new(gtk::Orientation::Vertical, 2);
    lines.add_css_class("chat-row-lines");
    lines.append(&top);
    let snippet = super::library::chat_snippet(c, &ui.contacts.borrow());
    if !snippet.is_empty() {
        // Two lines, as on the phone, and always their height.
        let label = small(&snippet);
        label.set_single_line_mode(false);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        label.set_lines(2);
        label.set_height_request(34);
        label.set_yalign(0.0);
        label.set_hexpand(true);
        lines.append(&label);
    }
    box_.append(&lines);

    box_.set_hexpand(true);
    row.append(&box_);

    attach_chat_menu(ui, row.upcast_ref(), c, true);

    // --- Long-press → enter selection mode and select this chat ---
    let long_press = gtk::GestureLongPress::builder()
        .touch_only(false)
        .build();
    let ui_lp = ui.clone();
    let lp_chat_id = c.id;
    let row_lp = row.clone();
    long_press.connect_pressed(move |_gesture, _x, _y| {
        ui_lp
            .chat_selection
            .borrow_mut()
            .begin_select_from_long_press(lp_chat_id);
        row_lp.add_css_class("chat-row-selected");
    });
    row.add_controller(long_press);

    row
}

/// The crossed-out bell of a chat that doesn't notify.
pub(super) fn muted_mark() -> gtk::Image {
    gtk::Image::builder()
        .icon_name("ob-muted-symbolic")
        .pixel_size(12)
        .tooltip_text("Muted")
        .css_classes(["dim-label"])
        .build()
}

/// The right-click menu of a chat, in the list or pinned above it.
/// `selectable`: whether several can be picked, starting from this one.
pub(super) fn attach_chat_menu(ui: &Ui, row: &gtk::Widget, c: &ChatSummary, selectable: bool) {
    // --- Right-click context menu ---
    let gesture_right = gtk::GestureClick::new();
    gesture_right.set_button(3);
    let ui_rc = ui.clone();
    let chat_id = c.id;
    let pinned = c.pinned.is_some();
    let (muted, hidden) = (c.muted, c.hidden);
    let row_for_popover = row.clone();
    gesture_right.connect_released(move |_gesture, _n, _x, _y| {
        let popover = gtk::Popover::builder()
            .autohide(true)
            .css_classes(["chat-menu"])
            .build();

        let vbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .margin_start(4)
            .margin_end(4)
            .margin_top(4)
            .margin_bottom(4)
            .build();

        let selecting = ui_rc.chat_selection.borrow().is_selecting();

        if !selecting && !hidden {
            let pin_btn = gtk::Button::builder()
                .label(if pinned { "Unpin" } else { "Pin" })
                .css_classes(["flat"])
                .build();
            let (ui2, popover2) = (ui_rc.clone(), popover.clone());
            pin_btn.connect_clicked(move |_| {
                popover2.popdown();
                ui2.set_pinned(chat_id, !pinned);
            });
            vbox.append(&pin_btn);
        }

        if !selecting {
            let button = |label: &str, act: Box<dyn Fn(&Ui)>| {
                let button = gtk::Button::builder().label(label).css_classes(["flat"]).build();
                let (ui2, popover2) = (ui_rc.clone(), popover.clone());
                button.connect_clicked(move |_| {
                    popover2.popdown();
                    act(&ui2);
                });
                vbox.append(&button);
            };
            button(if muted { "Unmute" } else { "Mute" }, Box::new(move |ui| ui.set_muted(chat_id, !muted)));
            button(if hidden { "Unhide" } else { "Hide" }, Box::new(move |ui| ui.hide_chat(chat_id, !hidden)));
        }

        if !selecting && !pinned && !hidden {
            let spam = ui_rc.folder_of_chat(chat_id) == crate::filter::Folder::Spam;
            let filtered = ui_rc.folder_of_chat(chat_id) != crate::filter::Folder::Messages;
            let mut choices = Vec::new();
            if filtered {
                choices.push((if spam { "Not Spam" } else { "Keep in Messages" }, "inbox"));
            }
            if !spam {
                choices.push(("Move to Spam", "spam"));
            }
            for (label, folder) in choices {
                let button = gtk::Button::builder().label(label).css_classes(["flat"]).build();
                let (ui2, popover2) = (ui_rc.clone(), popover.clone());
                button.connect_clicked(move |_| {
                    popover2.popdown();
                    ui2.move_chat(chat_id, folder);
                });
                vbox.append(&button);
            }
        }

        if selectable && !selecting {
            // "Select" — enter selection mode and select this chat.
            let select_btn = gtk::Button::builder()
                .label("Select")
                .css_classes(["flat"])
                .build();
            let ui2 = ui_rc.clone();
            let popover2 = popover.clone();
            let row_for_sel = row_for_popover.clone();
            select_btn.connect_clicked(move |_| {
                ui2.chat_selection.borrow_mut().begin_select(chat_id);
                row_for_sel.add_css_class("chat-row-selected");
                popover2.popdown();
            });
            vbox.append(&select_btn);
        }

        // Export: this chat, or all the selected ones.
        let export_btn = gtk::Button::builder().css_classes(["flat"]).build();
        export_btn.set_label(&if selecting {
            format!("Export ({} selected)…", ui_rc.chat_selection.borrow().selected_chat_ids().len())
        } else {
            "Export…".to_string()
        });
        let (ui2, popover2) = (ui_rc.clone(), popover.clone());
        export_btn.connect_clicked(move |_| {
            popover2.popdown();
            let ids = if selecting { ui2.chat_selection.borrow().selected_chat_ids() } else { vec![chat_id] };
            ui2.show_export(ids);
        });
        vbox.append(&export_btn);

        // "Delete" (single when not selecting, all selected when selecting).
        let delete_label = if selecting {
            let count = ui_rc.chat_selection.borrow().selected_chat_ids().len();
            format!("Delete ({} selected)", count)
        } else {
            "Delete".to_string()
        };
        let delete_btn = gtk::Button::builder()
            .label(&delete_label)
            .css_classes(["flat"])
            .build();
        let ui2 = ui_rc.clone();
        let popover2 = popover.clone();
        delete_btn.connect_clicked(move |_| {
            if selecting {
                ui2.delete_selected_chats();
            } else {
                ui2.delete_single_chat(chat_id);
            }
            popover2.popdown();
        });
        vbox.append(&delete_btn);

        popover.set_child(Some(&vbox));
        popover.set_parent(&row_for_popover);

        // Unparent on close to avoid accumulating hidden children.
        popover.connect_closed(|p| p.unparent());

        popover.popup();
    });
    row.add_controller(gesture_right);
}

// ---------------------------------------------------------------
// Message widget helpers
// ---------------------------------------------------------------

/// Per-message rendering context shared by [`message_widget`], [`incoming_message`],
/// and [`own_message`]. Bundles the message itself with the timeline-level
/// state (header flag, sticky-to-bottom offset, link-preview maps) so the
/// per-widget extras (`is_group`, `on_reaction`, `chip`) can stay as direct
/// arguments.
pub(super) struct MessageContext<'a> {
    pub(super) m: &'a StoredMessage,
    pub(super) show_header: bool,
    pub(super) show_timestamp: bool,
    pub(super) top: i32,
    pub(super) previews: &'a std::collections::HashMap<(String, i64), MessageLinkPreview>,
    pub(super) preview_cards: &'a Rc<RefCell<std::collections::HashMap<(String, i64), gtk::Widget>>>,
    pub(super) handles: &'a [String],
    pub(super) contacts: &'a [Contact],
}

/// One message in the timeline. Incoming messages are grey bubbles on the left
/// (with an avatar, and a sender name in group chats); our own messages are blue
/// bubbles on the right. `previews` is the in-memory map loaded alongside the
/// messages; the renderer reads synchronously from it, so we never hit the
/// store on the GTK main thread. `preview_cards` is the live-widget registry
/// that `refresh_link_card` uses to swap a card in place without rebuilding.
/// Returns `(row_widget, bubble_or_overlay)`.
pub(super) fn message_widget(
    ctx: MessageContext<'_>,
    is_group: bool,
    on_reaction: Option<&Rc<ReactionHandler>>,
    on_edit: Option<&Rc<EditHandler>>,
    on_retry: Option<&Rc<RetryHandler>>,
    chip: Option<&gtk::Widget>,
) -> (gtk::Widget, Option<gtk::Widget>) {
    if ctx.m.is_from_me {
        let sms = crate::store::is_sms(ctx.m.service.as_deref());
        let (row, bubble) = own_message(ctx, on_reaction, on_edit, on_retry, chip);
        if sms {
            row.add_css_class("sms");
        }
        (row, bubble)
    } else {
        incoming_message(ctx, is_group, on_reaction, chip)
    }
}

/// The `msg.reply` target for a message's Reply item: (guid, who wrote it,
/// its text, whether it has attachments). Tapbacks can't be replied to.
fn reply_action_target(m: &StoredMessage, handles: &[String], contacts: &[Contact]) -> Option<glib::Variant> {
    if m.associated_guid.is_some() {
        return None;
    }
    let who = sender_display(m, handles, contacts);
    let text = m.text.clone().unwrap_or_default();
    Some((m.guid.clone(), who, text, !m.attachments.is_empty()).to_variant())
}

/// Give `m`'s row its menu. Returns whether the message can be reacted to.
fn message_menu(
    row: &gtk::Box,
    m: &StoredMessage,
    on_reaction: Option<&Rc<ReactionHandler>>,
    reply: Option<glib::Variant>,
    edit: Option<Rc<dyn Fn()>>,
    retry: Option<Rc<dyn Fn()>>,
) -> bool {
    let pick = on_reaction.cloned().map(|react| -> Rc<dyn Fn(reactions::Picked)> {
        let (guid, text) = (m.guid.clone(), extract_target_text(m));
        Rc::new(move |picked| react(guid.clone(), picked, text.clone()))
    });
    let can_react = pick.is_some();
    let text = Some(body_text(m)).filter(|t| !t.trim().is_empty() && m.text.is_some());
    reactions::attach_menu(row, reactions::MessageMenu { pick, reply, text, edit, retry });
    can_react
}

/// The quote of the original at the top of a reply's bubble: who wrote it,
/// over a two-line taste of it, on a tinted band. Clicking it jumps to the
/// original (`msg.jump`) when that's loaded.
fn reply_quote(m: &StoredMessage, handles: &[String], contacts: &[Contact]) -> Option<gtk::Widget> {
    let target = m.reply_to_guid.as_ref()?;
    let (who, snippet) = match &m.reply_preview {
        Some(p) => {
            let who = if p.is_from_me {
                "You".to_string()
            } else {
                p.sender
                    .as_deref()
                    .map(|a| crate::contacts::participant_display_name(a, handles, contacts))
                    .unwrap_or_else(|| "Unknown".to_string())
            };
            (who, reply_snippet(p.text.as_deref(), p.has_attachments))
        }
        None => ("Reply".to_string(), "Original message not synced here".to_string()),
    };
    let name = gtk::Label::builder()
        .label(&who)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    name.add_css_class("reply-quote-name");
    let text = gtk::Label::builder()
        .label(&snippet)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .lines(2)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(40)
        .build();
    text.add_css_class("reply-quote-text");
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.append(&name);
    column.append(&text);
    let button = gtk::Button::builder()
        .child(&column)
        .tooltip_text("Show the original message")
        .build();
    button.add_css_class("reply-quote");
    button.set_action_name(Some("msg.jump"));
    button.set_action_target_value(Some(&target.to_variant()));
    Some(button.upcast())
}

/// Left: grey bubble, with an avatar + sender name in group chats only.
/// On incoming messages, a right-click gesture opens a popover with the 6
/// standard tapback emoji buttons.
/// Returns `(row_widget, bubble_or_overlay)`.
fn incoming_message(
    ctx: MessageContext<'_>,
    is_group: bool,
    on_reaction: Option<&Rc<ReactionHandler>>,
    chip: Option<&gtk::Widget>,
) -> (gtk::Widget, Option<gtk::Widget>) {
    let MessageContext { m, show_header, show_timestamp, top, previews, preview_cards, handles, contacts } = ctx;
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(14)
        .margin_end(56)
        .margin_top(top)
        .halign(gtk::Align::Start)
        .build();

    // Avatars (and their continuation spacer) only in group chats.
    if is_group {
        if show_header {
            let avatar = avatar::AvatarWidget::new(28, &sender_display(m, handles, contacts));
            avatar.widget().set_valign(gtk::Align::Start);
            // Contact photo if the sender is in the address book.
            if let Some(sender) = m.sender.as_deref() {
                if let Some(contact) = crate::contacts::find_contact(contacts, sender) {
                    if let Some(bytes) = &contact.avatar {
                        if !bytes.is_empty() {
                            if let Some(pixbuf) = avatar_pixbuf_from_bytes(bytes, 28) {
                                avatar.set_custom_pixbuf(Some(&pixbuf));
                            }
                        }
                    }
                }
            }
            row.append(avatar.widget());
        } else {
            let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            spacer.set_size_request(28, -1);
            row.append(&spacer);
        }
    }

    let col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .halign(gtk::Align::Start)
        .build();

    if is_group && show_header {
        let name = gtk::Label::builder()
            .label(sender_display(m, handles, contacts))
            .xalign(0.0)
            .build();
        name.add_css_class("sender-name");
        apply_text_scale(&name, 12.0);
        col.append(&name);
    }

    let line = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();

    let reply = reply_action_target(m, handles, contacts);
    let can_react = message_menu(&row, m, on_reaction, reply.clone(), None, None);

    let (body_col, bubble_or_overlay) = message_body(
        m,
        false,
        previews,
        preview_cards,
        can_react,
        None,
        None,
        chip,
        reply_quote(m, handles, contacts),
        reply.as_ref(),
    );
    line.append(&body_col);
    let timestamp = time_label(m);
    timestamp.set_visible(show_timestamp);
    line.append(&timestamp);
    col.append(&line);

    row.append(&col);

    (row.upcast(), bubble_or_overlay)
}

/// Right: blue bubble, time to its left on the first bubble of a group.
/// Returns `(row_widget, bubble_or_overlay)`.
fn own_message(
    ctx: MessageContext<'_>,
    on_reaction: Option<&Rc<ReactionHandler>>,
    on_edit: Option<&Rc<EditHandler>>,
    on_retry: Option<&Rc<RetryHandler>>,
    chip: Option<&gtk::Widget>,
) -> (gtk::Widget, Option<gtk::Widget>) {
    let MessageContext { m, show_header: _, show_timestamp, top, previews, preview_cards, handles, contacts } = ctx;
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .margin_start(56)
        .margin_end(14)
        .margin_top(top)
        .halign(gtk::Align::End)
        .build();

    let line = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::End)
        .build();
    let timestamp = time_label(m);
    timestamp.set_visible(show_timestamp);
    line.append(&timestamp);

    // Error indicator for failed-send messages.
    if let Some(cat) = m.send_error {
        let icon = gtk::Image::from_icon_name("dialog-error-symbolic");
        icon.add_css_class("error");
        // gtk::Tooltip is the right widget for hover-revealed info: it shows
        // after a short delay, stays visible while the pointer is over the
        // icon, and dismisses when the pointer leaves. A custom popover on
        // an EventControllerMotion enter/leave flashes for a frame and
        // disappears (the popover appearing next to the icon moves the
        // pointer out of the icon's hit area, firing `leave` immediately).
        let tip = friendly_category_message(cat);
        icon.set_tooltip_text(Some(&tip));
        line.append(&icon);
    }

    // Build the optional Edit menu closure for text-only own messages.
    let is_text_only = m.attachments.is_empty()
        && m.text.as_deref().is_some_and(|t| !t.trim().is_empty());
    let show_edit: Option<Rc<dyn Fn()>> = if is_text_only {
        on_edit.map(|cb| -> Rc<dyn Fn()> {
            let cb = cb.clone();
            let target_guid = m.guid.clone();
            let current_text = extract_target_text(m);
            Rc::new(move || cb(target_guid.clone(), current_text.clone()))
        })
    } else {
        None
    };

    // Build the optional Retry menu closure for failed own text messages.
    // Attachment retry is omitted — wiring the stored attachment back
    // through send_attachment is deferred to a follow-up unit.
    let show_retry: Option<Rc<dyn Fn()>> = if m.send_error.is_some() && is_text_only {
        on_retry.map(|cb| -> Rc<dyn Fn()> {
            let cb = cb.clone();
            let target_guid = m.guid.clone();
            let target_text = m.text.clone().unwrap_or_default();
            Rc::new(move || cb(target_guid.clone(), target_text.clone()))
        })
    } else {
        None
    };

    // A message that never went out can't be reacted to.
    let on_reaction = on_reaction.filter(|_| m.send_error.is_none());
    let reply = reply_action_target(m, handles, contacts);
    let can_react = message_menu(&row, m, on_reaction, reply.clone(), show_edit.clone(), show_retry.clone());

    let (body_col, bubble_or_overlay) = message_body(
        m,
        true,
        previews,
        preview_cards,
        can_react,
        show_edit.as_ref(),
        show_retry.as_ref(),
        chip,
        reply_quote(m, handles, contacts),
        reply.as_ref(),
    );
    line.append(&body_col);

    row.append(&line);

    (row.upcast(), bubble_or_overlay)
}

/// The visual content of a message: image attachments stacked above an optional
/// text bubble, aligned to the sender's side. A sender-generated link preview
/// (iMessage rich link) is appended below the bubble when the renderer has one
/// in its in-memory map; the card is registered in `preview_cards` so
/// `refresh_link_card` can swap it in place on a placeholder→fillin.
///
/// Returns `(col_widget, bubble_or_overlay)` where the second element is `Some`
/// if a text bubble (with or without chip overlay) was created, `None` for
/// attachment-only messages with no text.
#[allow(clippy::too_many_arguments)]
fn message_body(
    m: &StoredMessage,
    own: bool,
    previews: &std::collections::HashMap<(String, i64), MessageLinkPreview>,
    preview_cards: &Rc<RefCell<std::collections::HashMap<(String, i64), gtk::Widget>>>,
    can_react: bool,
    show_edit: Option<&Rc<dyn Fn()>>,
    show_retry: Option<&Rc<dyn Fn()>>,
    chip: Option<&gtk::Widget>,
    quote: Option<gtk::Widget>,
    reply: Option<&glib::Variant>,
) -> (gtk::Widget, Option<gtk::Widget>) {
    let col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(3)
        .halign(if own {
            gtk::Align::End
        } else {
            gtk::Align::Start
        })
        .build();

    // Files still in iCloud: a click fetches them.
    for att in m.attachments.iter().filter(|a| a.local_path.is_none()) {
        col.append(&cloud_placeholder(att, own));
        if let Some(part) = super::audio::transcript_part(att, own) {
            col.append(&part);
        }
    }
    // The last photo, video or sound, without the transcript below it.
    let mut media: Option<gtk::Widget> = None;
    let side = if own { gtk::Align::End } else { gtk::Align::Start };
    for group in group_attachments(&m.attachments) {
        media = None;
        match group {
            AttachmentGroup::Single(att) => match att.kind() {
                AttachmentKind::Image => {
                    if let Some(path) = att.local_path.as_deref() {
                        col.append(&image_widget(
                            path,
                            att.name.as_deref(),
                            att.width.zip(att.height),
                        ));
                    }
                }
                AttachmentKind::Video => {
                    if let Some(path) = att.local_path.as_deref() {
                        let video = video_widget(path, att.width.zip(att.height), super::audio::Captions::of(&att));
                        video.set_halign(side);
                        col.append(&video);
                        media = Some(video);
                        if let Some(part) = super::audio::transcript_part(&att, own) {
                            col.append(&part);
                        }
                    }
                }
                AttachmentKind::Other => {
                    if att.local_path.is_some() && att.is_audio() {
                        let audio = super::audio::audio_widget(&att, own);
                        col.append(&audio);
                        media = Some(audio);
                        if let Some(part) = super::audio::transcript_part(&att, own) {
                            col.append(&part);
                        }
                    } else if att.local_path.is_some() {
                        col.append(&file_chip(&att, own));
                    }
                }
            },
            AttachmentGroup::LivePhoto { still, motion } => {
                if let Some(still_path) = still.local_path.as_deref() {
                    let dimensions = still.width.zip(still.height);
                    if let Some(motion_path) = motion.local_path.as_deref() {
                        col.append(&live_photo_widget(
                            still_path,
                            still.name.as_deref(),
                            motion_path,
                            dimensions,
                        ));
                    } else {
                        col.append(&image_widget(still_path, still.name.as_deref(), dimensions));
                    }
                } else if let Some(motion_path) = motion.local_path.as_deref() {
                    // Keep a partially cached pair visible if its still has not
                    // arrived yet; a complete pair takes the still-image path
                    // above and never renders two separate media items.
                    col.append(&video_widget(
                        motion_path,
                        motion.width.zip(motion.height),
                        Default::default(),
                    ));
                }
            }
        }
    }

    let preview = previews.get(&(m.guid.clone(), 0));
    let text = body_text(m);
    let text = preview
        .map(|preview| text_without_preview_url(&text, preview))
        .unwrap_or(text);
    let has_text = m.text.as_deref().is_some_and(|t| !strip_marker(t).is_empty())
        && !text.trim().is_empty();
    let is_tapback = m.associated_guid.is_some();
    // An inline reply's quote of the original: at the top of the text
    // bubble, or above the attachments when there's no text.
    let mut quote = quote;
    // Sender-generated link preview (iMessage rich link), in a box of its own
    // so a reaction can sit on it. `refresh_link_card` swaps the card in that
    // box, through `preview_cards`, without rebuilding the timeline.
    let card_holder = preview.map(|preview| {
        let card = link_preview_card(preview);
        card.set_halign(side);
        preview_cards.borrow_mut().insert((m.guid.clone(), 0), card.clone());
        let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        holder.append(&card);
        holder
    });
    let bubble_or_overlay: Option<gtk::Widget> = if has_text || is_tapback {
        let bubble = bubble_box(own);
        if let Some(q) = quote.take() {
            bubble.append(&q);
        }
        bubble.append(&bubble_label(&text, can_react, show_edit, show_retry, reply));
        let result = bubble_with_chip(&bubble, own, chip);
        col.append(&result);
        Some(result)
    } else if m.attachments.is_empty() && preview.is_none() {
        let bubble = bubble_box(own);
        if let Some(q) = quote.take() {
            bubble.append(&q);
        }
        bubble.append(&bubble_label("(no text)", can_react, show_edit, show_retry, reply));
        let result = bubble_with_chip(&bubble, own, chip);
        col.append(&result);
        Some(result)
    } else {
        // Only photos, files or a link: a reaction sits on the last one.
        if let Some(holder) = &card_holder {
            col.append(holder);
            media = None;
        }
        media.or_else(|| col.last_child()).map(|last| match chip {
            Some(chip) => {
                let before = last.prev_sibling();
                col.remove(&last);
                let result = wrap_bubble_in_overlay(&last, chip, own);
                col.insert_child_after(&result, before.as_ref());
                result
            }
            None => last,
        })
    };
    if let Some(q) = quote {
        q.set_halign(if own { gtk::Align::End } else { gtk::Align::Start });
        col.prepend(&q);
    }

    // Below the text; without any, it's already in place.
    if let Some(holder) = card_holder.filter(|_| has_text || is_tapback) {
        col.append(&holder);
    } else if preview.is_none() && has_text && !is_tapback {
        if let Some(load) = super::link_preview::load_button(&m.guid, &text, own) {
            col.append(&load);
        }
    }

    (col.upcast(), bubble_or_overlay)
}

// ---------------------------------------------------------------
// File chip
// ---------------------------------------------------------------

/// A bubble with a file icon + name, for non-image (or undecodable) attachments.
/// Stands in for an attachment that isn't on this computer.
fn cloud_placeholder(att: &StoredAttachment, own: bool) -> gtk::Widget {
    let photo = att.kind() == AttachmentKind::Image;
    let icon = match att.kind() {
        AttachmentKind::Image => "image-x-generic-symbolic",
        AttachmentKind::Video => "video-x-generic-symbolic",
        AttachmentKind::Other if att.is_audio() => "audio-x-generic-symbolic",
        AttachmentKind::Other => "text-x-generic-symbolic",
    };
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let image = gtk::Image::from_icon_name(icon);
    row.append(&image);
    if photo && att.cloud_record.is_some() {
        image.set_pixel_size(32);
        image.set_hexpand(true);
        row.set_size_request(200, 150);
    } else {
        let mut text = att.name.clone().unwrap_or_else(|| "Attachment".to_string());
        if let Some(size) = att.total_bytes.filter(|b| *b > 0) {
            text = format!("{text} · {}", glib::format_size(size as u64));
        }
        let label = gtk::Label::builder()
            .label(&text)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .max_width_chars(32)
            .build();
        row.append(&label);
    }
    let button = gtk::Button::builder().child(&row).css_classes(["cloud-file"]).build();
    button.set_halign(if own { gtk::Align::End } else { gtk::Align::Start });
    match (&att.cloud_record, &att.guid) {
        (Some(_), Some(guid)) => {
            button.set_tooltip_text(Some("Download from iCloud"));
            button.set_action_name(Some("msg.fetch"));
            button.set_action_target_value(Some(&guid.to_variant()));
        }
        _ => button.set_sensitive(false),
    }
    button.upcast()
}

fn file_chip(att: &StoredAttachment, own: bool) -> gtk::Widget {
    let bubble = bubble_box(own);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.append(&gtk::Image::from_icon_name("text-x-generic-symbolic"));
    let name = att.name.clone().unwrap_or_else(|| "Attachment".to_string());
    row.append(&gtk::Label::new(Some(&name)));
    bubble.append(&row);
    bubble.upcast()
}

// ---------------------------------------------------------------
// Bubble + chip overlay
// ---------------------------------------------------------------

/// How far reactions reach past the bubble's side, and down into it: not so
/// far that they hide its text.
const CHIP_OVER: i32 = 12;
const CHIP_DIP: i32 = 10;

/// The room to leave above a bubble for its reactions.
fn chip_room(chip: &gtk::Widget) -> i32 {
    let stickers = std::iter::successors(chip.first_child(), |c| c.next_sibling()).any(|c| c.is::<gtk::Image>());
    if stickers { STICKER_SIZE - CHIP_DIP } else { 15 }
}

/// Where the reactions' left edge goes, relative to the bubble's. Like on the
/// phone they hang over the corner away from the sender's side, always by the
/// same amount, and more of them reach inwards. Ones wider than the bubble
/// grow outwards instead, towards the middle of the window.
fn chip_x(bubble_w: i32, chip_w: i32, own: bool) -> i32 {
    if own {
        (bubble_w - chip_w).min(-CHIP_OVER)
    } else {
        (bubble_w + CHIP_OVER - chip_w).max(0)
    }
}

fn bubble_with_chip(bubble: &gtk::Box, own: bool, chip: Option<&gtk::Widget>) -> gtk::Widget {
    match chip {
        Some(chip) => wrap_bubble_in_overlay(bubble.upcast_ref(), chip, own),
        None => bubble.clone().upcast(),
    }
}

/// Wrap `bubble` in an overlay with its reactions, `chip`, on the top corner.
/// The overlay takes the bubble's size, plus room above for what sticks out.
pub(super) fn wrap_bubble_in_overlay(bubble: &gtk::Widget, chip: &gtk::Widget, own: bool) -> gtk::Widget {
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(bubble));
    overlay.set_hexpand(false);
    overlay.set_halign(if own { gtk::Align::End } else { gtk::Align::Start });
    overlay.set_margin_top(chip_room(chip));
    overlay.add_overlay(chip);
    overlay.set_measure_overlay(chip, false);
    overlay.set_clip_overlay(chip, false);
    // Asked again on every layout. The overlay's own width is the bubble's
    // full one; the bubble's `width()` would leave out its padding.
    overlay.connect_get_child_position(move |overlay, child| {
        let (_, w, _, _) = child.measure(gtk::Orientation::Horizontal, -1);
        let (_, h, _, _) = child.measure(gtk::Orientation::Vertical, -1);
        Some(gtk::gdk::Rectangle::new(chip_x(overlay.width(), w, own), CHIP_DIP - h, w, h))
    });
    overlay.upcast()
}

/// Apply a single `ChipChange` in place. The `bubble_or_overlay` is the
/// widget currently in the container for `target_guid` (either the bare
/// bubble Box, or the overlay wrapping the bubble if a chip already exists).
/// `current_chips` is updated to reflect the new state.
pub(super) fn apply_chip_change(
    target_guid: &str,
    new_chips: &[LiveReactionSummary],
    bubble_or_overlay: &gtk::Widget,
    is_from_me: bool,
    current_chips: &Rc<RefCell<std::collections::HashMap<String, ChipEntry>>>,
) {
    let mut chips = current_chips.borrow_mut();

    use std::collections::hash_map::Entry;
    match chips.entry(target_guid.to_string()) {
        Entry::Occupied(mut o) => {
            let has_chip = o.get().chip.is_some();
            let chips_empty = new_chips.is_empty();

            match (has_chip, chips_empty) {
                // "Add first chip" — no chip yet, now has reactions.
                (false, false) => {
                    // The bubble still has its old parent (the message's `col` Box).
                    // GTK4's `gtk_overlay_set_child` asserts when the new child
                    // has a parent that isn't the overlay itself, so we have to
                    // unparent the bubble BEFORE wrapping it. Capture the position
                    // first so the overlay lands in the same spot.
                    let parent_box = bubble_or_overlay
                        .parent()
                        .and_then(|p| p.downcast_ref::<gtk::Box>().cloned())
                        .expect("bubble must have a Box parent for in-place chip add");
                    let prev_sibling = bubble_or_overlay.prev_sibling();
                    parent_box.remove(bubble_or_overlay);
                    let chip = reaction_chips_row(new_chips);
                    chip.add_css_class("pop-in");
                    let overlay = wrap_bubble_in_overlay(bubble_or_overlay, &chip, is_from_me);
                    match prev_sibling {
                        Some(ref sibling) => {
                            parent_box.insert_child_after(&overlay, Some(sibling))
                        }
                        None => parent_box.prepend(&overlay),
                    }
                    o.insert(ChipEntry {
                        bubble: overlay,
                        timestamp: o.get().timestamp.clone(),
                        is_from_me: o.get().is_from_me,
                        who: o.get().who.clone(),
                        date: o.get().date,
                        chip: Some(chip),
                    });
                }
                // "Update existing chip" — had chip, reactions changed.
                (true, false) => {
                    if let Some(chip_widget) = &o.get().chip {
                        if let Some(box_) = chip_widget.downcast_ref::<gtk::Box>() {
                            populate_chips_row(box_, new_chips);
                        }
                        bubble_or_overlay.set_margin_top(chip_room(chip_widget));
                    }
                }
                // "Remove last chip" — had chip, no more reactions.
                (true, true) => {
                    if let Some(chip_widget) = &o.get().chip {
                        if let Some(box_) = chip_widget.downcast_ref::<gtk::Box>() {
                            populate_chips_row(box_, &[]); // clear
                        }
                        bubble_or_overlay.set_margin_top(0);
                    }
                }
                // "Noop / state mismatch" — no chip, no chips to show (shouldn't occur)
                (false, true) => {
                    // Nothing to do.
                }
            }
        }
        Entry::Vacant(_) => {
            // Message not found in chip map. This shouldn't happen if the chip map
            // is kept in sync. Log and skip.
            eprintln!("apply_chip_change: no chip entry for {target_guid}, skipping");
        }
    }
}

// ---------------------------------------------------------------
// Bubble + label
// ---------------------------------------------------------------

/// A vertical bubble container for the text label. The reaction chip (if any)
/// is layered on top via a `GtkOverlay` in `message_body` — the overlay wraps
/// only the bubble, so the chip is positioned relative to the bubble's bounds
/// (not the whole message row).
pub(super) fn bubble_box(own: bool) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
    b.add_css_class("bubble");
    b.add_css_class(if own { "bubble-out" } else { "bubble-in" });
    b
}

/// The wrapped, width-capped, left-justified text inside a bubble.
/// URLs in the text are rendered as clickable links that open in the system browser.
fn bubble_label(
    text: &str,
    can_react: bool,
    show_edit: Option<&Rc<dyn Fn()>>,
    show_retry: Option<&Rc<dyn Fn()>>,
    reply: Option<&glib::Variant>,
) -> gtk::Label {
    let markup = text_to_markup(text);
    let label = gtk::Label::builder()
        .label(&markup)
        .use_markup(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(true)
        .max_width_chars(40)
        .build();
    apply_text_scale(&label, 13.0);
    label.connect_activate_link(|_, uri| {
        if !reactions::just_held() {
            open_uri(uri);
        }
        glib::Propagation::Stop // prevent default handler
    });
    // Register for click-outside clearing and wire up the cursor-moved hook
    // so clicking into this label drops the previous one's highlight + cursor.
    register_selectable_label(&label);

    // Append "Reaction", "Edit", and/or "Retry" items to the label's built-in
    // context menu (Copy / Select All / …) when the corresponding callbacks
    // are wired.
    let menu = gtk::gio::Menu::new();
    let mut has_any = false;

    // "Reply" resolves to the window's `msg.reply` action, which opens the
    // "Replying to …" bar above the entry.
    if let Some(target) = reply {
        let item = gtk::gio::MenuItem::new(Some("Reply"), None);
        item.set_action_and_target_value(Some("msg.reply"), Some(target));
        menu.append_item(&item);
        has_any = true;
    }

    if can_react {
        // The row's own action; see `reactions::attach_menu`.
        menu.append(Some("React…"), Some("reaction.open"));
        has_any = true;
    }

    if let Some(edit) = show_edit {
        let action_group = gtk::gio::SimpleActionGroup::new();
        let trigger_action = gtk::gio::SimpleAction::new("trigger", None);
        let edit = Rc::clone(edit);
        trigger_action.connect_activate(move |_, _| edit());
        action_group.add_action(&trigger_action);
        label.insert_action_group("edit", Some(&action_group));
        menu.append(Some("Edit"), Some("edit.trigger"));
        has_any = true;
    }

    if let Some(retry) = show_retry {
        let action_group = gtk::gio::SimpleActionGroup::new();
        let trigger_action = gtk::gio::SimpleAction::new("trigger", None);
        let retry = Rc::clone(retry);
        trigger_action.connect_activate(move |_, _| retry());
        action_group.add_action(&trigger_action);
        label.insert_action_group("retry", Some(&action_group));
        menu.append(Some("Retry"), Some("retry.trigger"));
        has_any = true;
    }

    if has_any {
        label.set_extra_menu(Some(&menu));
    }

    label
}

/// A small dim timestamp aligned to the bottom of a bubble.
/// Hover reveals the full local date + time (respecting 12h/24h setting).
pub(super) fn time_label(m: &StoredMessage) -> gtk::Label {
    let l = gtk::Label::builder().label(fmt_time(m.date)).build();
    l.add_css_class("dim-label");
    l.add_css_class("caption");
    l.add_css_class("message-timestamp");
    l.set_valign(gtk::Align::End);
    l.set_tooltip_text(Some(&crate::time_format::format_full_timestamp(
        m.date,
        crate::time_format::get(),
    )));
    apply_text_scale(&l, 10.0);
    l
}

// ---------------------------------------------------------------
// Scaffolding helpers
// ---------------------------------------------------------------

/// A page whose `body` runs under its header and optional bottom bar, which
/// float over it. `heading` stands in for the title. The body has to leave room
/// for the bars: see the toolbar view's `top-bar-height` and `bottom-bar-height`.
pub(super) fn page(
    title: &str,
    body: &impl IsA<gtk::Widget>,
    bottom: Option<&gtk::Widget>,
    header_start: Option<&gtk::Widget>,
    header_end: Option<&gtk::Widget>,
    heading: Option<&gtk::Widget>,
) -> (adw::NavigationPage, adw::ToolbarView) {
    let toolbar = adw::ToolbarView::builder()
        .extend_content_to_top_edge(true)
        .extend_content_to_bottom_edge(true)
        .css_classes(["glass-page"])
        .build();
    let header = adw::HeaderBar::new();
    if heading.is_some() {
        header.set_title_widget(heading);
    }
    if let Some(w) = header_start {
        header.pack_start(w);
    }
    if let Some(w) = header_end {
        header.pack_end(w);
    }
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(body));
    if let Some(b) = bottom {
        toolbar.add_bottom_bar(b);
    }
    let page = adw::NavigationPage::builder().title(title).child(&toolbar).build();
    (page, toolbar)
}

pub(super) fn scrolled(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(child)
        .build()
}

// ---------------------------------------------------------------
// CSS / typing indicator
// ---------------------------------------------------------------

pub(super) fn install_css() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(CSS);
        // Focus lands on a message's text when its menu closes; that shouldn't
        // highlight all of it.
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_label_select_on_focus(false);
        }
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            super::style::install(&display);
            // Bundled symbolic icons (e.g. the send arrow). Baked-in absolute
            // path so it resolves regardless of the working directory in dev.
            let theme = gtk::IconTheme::for_display(&display);
            theme.add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons"));
        }
    });
}

/// A timeline row holding the typing bubble, inset to match an incoming message
/// (same left margin, and the 28px avatar-column spacer in group chats).
pub(super) fn typing_row(is_group: bool) -> gtk::Widget {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(14)
        .margin_end(56)
        .margin_top(8)
        .margin_bottom(2)
        .halign(gtk::Align::Start)
        .build();
    if is_group {
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_size_request(28, -1);
        row.append(&spacer);
    }
    row.append(&typing_bubble());
    row.upcast()
}

/// The grey "three animated dots" bubble shown while the other party types. The
/// pulse is driven by CSS keyframes on the `.typing-dot` class.
fn typing_bubble() -> gtk::Widget {
    let bubble = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .build();
    bubble.add_css_class("bubble");
    bubble.add_css_class("bubble-in");
    bubble.add_css_class("typing-bubble");
    bubble.add_css_class("tail");
    bubble.add_css_class("msg-in");
    for i in 0..3 {
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.set_size_request(8, 8);
        dot.add_css_class("typing-dot");
        match i {
            1 => dot.add_css_class("typing-dot-2"),
            2 => dot.add_css_class("typing-dot-3"),
            _ => {}
        }
        dot.set_valign(gtk::Align::Center);
        bubble.append(&dot);
    }
    bubble.upcast()
}

#[cfg(test)]
mod chip_tests {
    use super::*;

    #[test]
    fn reactions_hang_over_the_corner_by_the_same_amount() {
        for (bubble, chips) in [(60, 30), (300, 30), (300, 120)] {
            assert_eq!(chip_x(bubble, chips, false) + chips, bubble + CHIP_OVER);
            assert_eq!(chip_x(bubble, chips, true), -CHIP_OVER);
        }
    }

    #[test]
    fn reactions_wider_than_the_bubble_grow_outwards() {
        assert_eq!(chip_x(40, 120, false), 0);
        assert_eq!(chip_x(40, 120, true) + 120, 40);
    }
}
