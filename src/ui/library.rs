//! Search across all chats, the "Photos, Links & Files" page of one chat, and
//! fetching attachments that are still in iCloud.

use super::builder::{apply_text_scale, scrolled};
use super::link_preview::host_caption;
use super::media::{avatar_pixbuf_from_bytes, avatar_pixbuf_from_path, show_lightbox, suggested_save_name};
use super::*;
use crate::store::{LinkHit, MediaHit, MessageHit, SearchResults};

/// Photos up to this size are fetched as soon as they come into view; larger
/// ones, videos and files wait for a click.
const AUTO_FETCH_MAX_BYTES: i64 = 25 * 1024 * 1024;
const TILE: i32 = 104;
const LIGHTBOX_HOST: &str = "lightbox-host";

/// "14:05", "Yesterday", "Tuesday" or a date, whichever says when in the
/// fewest letters.
pub(super) fn short_when(ms: i64) -> String {
    let (Ok(then), Ok(now)) = (glib::DateTime::from_unix_local(ms / 1000), glib::DateTime::now_local()) else {
        return String::new();
    };
    let day = |d: &glib::DateTime| {
        glib::DateTime::from_local(d.year(), d.month(), d.day_of_month(), 12, 0, 0.0)
            .map_or(0, |noon| noon.to_unix().div_euclid(86_400))
    };
    match day(&now) - day(&then) {
        0 => fmt_time(ms),
        1 => "Yesterday".into(),
        2..=6 => then.format("%A").map(|s| s.to_string()).unwrap_or_default(),
        _ => then.format("%x").map(|s| s.to_string()).unwrap_or_default(),
    }
}

/// The line under a chat's title: its newest message.
pub(super) fn chat_snippet(chat: &ChatSummary, contacts: &[Contact]) -> String {
    let Some(last) = &chat.last_message else { return String::new() };
    let text = reply_snippet(last.text.as_deref(), last.has_attachments);
    match &last.sender {
        Some(sender) if chat.is_group && !last.is_from_me => {
            let name = crate::contacts::participant_display_name(sender, &[], contacts);
            format!("{}: {text}", name.split_whitespace().next().unwrap_or(&name))
        }
        _ => text,
    }
}

/// `text` as Pango markup, cut to start near the first match, with every
/// typed word in bold.
fn highlighted(text: &str, typed: &str) -> String {
    let text = strip_marker(text).split_whitespace().collect::<Vec<_>>().join(" ");
    let words: Vec<String> =
        typed.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(regex::escape).collect();
    let Ok(re) = regex::Regex::new(&format!("(?i){}", if words.is_empty() { "$^".into() } else { words.join("|") }))
    else {
        return glib::markup_escape_text(&text).to_string();
    };
    let first = re.find(&text).map_or(0, |m| m.start());
    let skip = text[..first].chars().count().saturating_sub(24);
    let from = text.char_indices().nth(skip).map_or(0, |(i, _)| i);
    // Not in the middle of a word.
    let from = if skip == 0 { 0 } else { text[from..].find(' ').map_or(from, |i| from + i + 1).min(first) };
    let shown = &text[from..];
    let mut out = String::from(if from > 0 { "…" } else { "" });
    let mut at = 0;
    for m in re.find_iter(shown) {
        out.push_str(&glib::markup_escape_text(&shown[at..m.start()]));
        out.push_str(&format!("<b>{}</b>", glib::markup_escape_text(m.as_str())));
        at = m.end();
    }
    out.push_str(&glib::markup_escape_text(&shown[at..]));
    out
}

fn label(text: &str, class: Option<&str>, size: f64) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    if let Some(class) = class {
        label.add_css_class(class);
    }
    apply_text_scale(&label, size);
    label
}

/// A flat full-width button holding `leading` and two lines of text.
fn result_row(leading: &gtk::Widget, title: &str, when: &str, detail: &gtk::Label) -> gtk::Button {
    let title = label(title, Some("heading"), 12.0);
    title.set_hexpand(true);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    top.append(&title);
    if !when.is_empty() {
        top.append(&label(when, Some("dim-label"), 10.0));
    }
    let lines = gtk::Box::new(gtk::Orientation::Vertical, 2);
    lines.set_valign(gtk::Align::Center);
    lines.set_hexpand(true);
    lines.append(&top);
    if !detail.label().is_empty() {
        lines.append(detail);
    }
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.append(leading);
    row.append(&lines);
    gtk::Button::builder().child(&row).css_classes(["flat", "search-row"]).build()
}

fn icon_box(icon: &str) -> gtk::Widget {
    let image = gtk::Image::from_icon_name(icon);
    image.set_pixel_size(18);
    image.set_size_request(36, 36);
    image.add_css_class("search-icon");
    image.upcast()
}

fn size_text(bytes: Option<i64>) -> Option<String> {
    bytes.filter(|b| *b > 0).map(|b| glib::format_size(b as u64).to_string())
}

/// A menu on `widget`, for a right-click or a long touch.
fn right_click(widget: &impl IsA<gtk::Widget>, run: impl Fn() + 'static) {
    let click = gtk::GestureClick::builder().button(3).build();
    let hold = gtk::GestureLongPress::builder()
        .touch_only(true)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let on = widget.clone().upcast::<gtk::Widget>();
    let run = Rc::new(run);
    let open = Rc::new(move |x: f64, y: f64| {
        let popover = gtk::Popover::builder().autohide(true).has_arrow(false).build();
        let button = gtk::Button::builder().label("Show in Conversation").css_classes(["flat"]).build();
        let (run, closing) = (run.clone(), popover.clone());
        button.connect_clicked(move |_| {
            closing.popdown();
            run();
        });
        popover.set_child(Some(&button));
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.set_parent(&on);
        popover.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        popover.popup();
    });
    let on_click = open.clone();
    click.connect_released(move |_, _, x, y| on_click(x, y));
    hold.connect_pressed(move |gesture, x, y| {
        // Lifting the finger must not also open what's under it.
        gesture.set_state(gtk::EventSequenceState::Claimed);
        open(x, y);
    });
    widget.add_controller(click);
    widget.add_controller(hold);
}

impl Ui {
    // --- files in iCloud ---

    /// Hand `done` the attachment's file, downloading it first if needed.
    pub(super) fn with_file(&self, att: &StoredAttachment, done: impl FnOnce(Result<String, String>) + 'static) {
        if let Some(path) = att.local_path.as_ref().filter(|p| std::path::Path::new(p).is_file()) {
            return done(Ok(path.clone()));
        }
        let (backend, store, att) = (self.backend.clone(), self.store.clone(), att.clone());
        gtk_bridge::spawn(
            async move {
                let path = backend.download_cloud_attachment(&att).await?.to_string_lossy().into_owned();
                if let Some(guid) = att.guid {
                    store.set_attachment_path(guid, path.clone()).await.map_err(|e| e.to_string())?;
                }
                Ok(path)
            },
            move |result: Result<String, String>| {
                if let Err(e) = &result {
                    log::warn!("attachment download failed: {e}");
                }
                done(result)
            },
        );
    }

    /// Fetch the photos among `messages` that are still in iCloud, newest
    /// first, and show each as it arrives.
    pub(super) fn fetch_cloud_photos(&self, messages: &[StoredMessage]) {
        for att in messages.iter().rev().flat_map(|m| &m.attachments) {
            let (Some(guid), true) = (&att.guid, att.local_path.is_none() && att.cloud_record.is_some()) else {
                continue;
            };
            if att.kind() != AttachmentKind::Image || att.total_bytes.unwrap_or(0) > AUTO_FETCH_MAX_BYTES {
                continue;
            }
            // Asked for once per run; a click on the placeholder asks again.
            if self.cloud_asked.borrow_mut().insert(guid.clone()) {
                let ui = self.clone();
                self.with_file(att, move |file| {
                    if file.is_ok() {
                        ui.schedule_refresh();
                    }
                });
            }
        }
    }

    /// A click on an attachment's placeholder in the conversation.
    pub(super) fn fetch_clicked(&self, guid: &str) {
        let att = self
            .current_attachments
            .borrow()
            .values()
            .flatten()
            .find(|a| a.guid.as_deref() == Some(guid))
            .cloned();
        let Some(att) = att else { return };
        let ui = self.clone();
        self.with_file(&att.clone(), move |file| match file {
            Ok(path) => {
                if att.kind() == AttachmentKind::Other && !att.is_audio() {
                    open_path(&path);
                }
                ui.force_rebuild.set(true);
                ui.schedule_refresh();
            }
            Err(e) => ui.tell("Can't Download This", &e),
        });
    }

    pub(super) fn tell(&self, heading: &str, body: &str) {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_response("ok", "OK");
        dialog.present(Some(&self.split));
    }

    // --- contacts ---

    /// Read the contacts again from every source, off the main thread.
    pub(super) fn load_contacts(&self) {
        let store = self.store.clone();
        let ui = self.clone();
        gtk_bridge::spawn(
            async move {
                use crate::contacts_vdir::VdirContactSource;
                let sources: Vec<Box<dyn crate::contacts::ContactSource>> = vec![
                    // First, so that a person who is in several places looks
                    // the way they do on the phone.
                    #[cfg(feature = "rustpush")]
                    Box::new(crate::contacts_icloud::IcloudContactSource(glib::user_data_dir().join("bubbles"))),
                    #[cfg(target_os = "linux")]
                    Box::new(crate::contacts_eds::EdsContactSource),
                    Box::new(VdirContactSource::new(VdirContactSource::default_root())),
                ];
                let source = crate::contacts::CombinedContactSource(sources);
                let started = std::time::Instant::now();
                let contacts = crate::contacts::refresh_and_collect(&source, &store).await;
                (contacts, started.elapsed().as_millis())
            },
            move |(result, took)| match result {
                Ok(contacts) => {
                    log::info!(
                        "{} contacts read in {took} ms ({} with a picture)",
                        contacts.len(),
                        contacts.iter().filter(|c| c.avatar.is_some()).count()
                    );
                    ui.set_contacts(contacts);
                }
                Err(e) => log::warn!("contact refresh failed: {e:#}"),
            },
        );
    }

    /// Use these contacts from now on, everywhere they show.
    fn set_contacts(&self, contacts: Vec<Contact>) {
        *self.contacts.borrow_mut() = contacts;
        self.redraw_chat_rows(0, self.chat_model.n_items());
        if let Some(chat) = self.open_summary.borrow().as_ref() {
            self.content_page.set_title(&chat_title(chat, &self.handles, &self.contacts.borrow()));
            self.show_header_face(chat);
        }
        self.force_rebuild.set(true);
        self.schedule_refresh();
    }

    /// Draw `count` rows of the chat list again from `first` on, for a change
    /// that isn't in the chats themselves. The list keeps the row of an item
    /// it already has, so the items are swapped for new ones.
    pub(super) fn redraw_chat_rows(&self, first: u32, count: u32) {
        let selected = self.chat_selection_model.selected();
        let fresh: Vec<glib::BoxedAnyObject> = super::chat_list::sidebar_rows(&self.shown.borrow())
            .into_iter()
            .skip(first as usize)
            .take(count as usize)
            .map(glib::BoxedAnyObject::new)
            .collect();
        if fresh.len() != count as usize || first + count > self.chat_model.n_items() {
            return; // The list is being filled; it draws everything anyway.
        }
        if let Some(kept) = self.chat_objects.borrow_mut().get_mut(first as usize..(first + count) as usize) {
            kept.clone_from_slice(&fresh);
        }
        let scroll = self.chat_list.vadjustment().map(|a| (a.value(), a));
        self.chat_model.splice(first, count, &fresh);
        self.chat_selection_model.set_selected(selected);
        if let Some((value, adjustment)) = scroll {
            adjustment.set_value(value);
            glib::idle_add_local_once(move || adjustment.set_value(value));
        }
    }

    // --- which address to send from ---

    /// A row to pick one of my addresses, with `extra` as the first choice.
    pub(super) fn address_row(&self, title: &str, extra: Option<&str>, chosen: Option<&str>) -> adw::ComboRow {
        let mut names: Vec<String> = extra.map(String::from).into_iter().collect();
        names.extend(self.handles.iter().map(|h| pretty_addr(h)));
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let at = chosen.and_then(|c| self.handles.iter().position(|h| h.eq_ignore_ascii_case(c)));
        let shift = usize::from(extra.is_some());
        adw::ComboRow::builder()
            .title(title)
            .model(&gtk::StringList::new(&names))
            .selected(at.map_or(0, |i| i + shift) as u32)
            .build()
    }

    /// Read the chats again after the address to send from changed, so the
    /// open one uses it too.
    pub(super) fn sender_changed(&self) {
        let ui = self.clone();
        self.reload_chats(move |chats| {
            let open = ui.open_summary.borrow().as_ref().map(|c| c.id);
            if let Some(chat) = chats.iter().find(|c| Some(c.id) == open) {
                *ui.open_summary.borrow_mut() = Some(chat.clone());
            }
        });
    }

    // --- shared pieces ---

    fn chat_by_id(&self, id: i64) -> Option<ChatSummary> {
        self.chats.borrow().iter().find(|c| c.id == id).cloned()
    }

    fn title_of(&self, id: i64) -> String {
        self.chat_by_id(id)
            .map(|c| crate::contacts::chat_list_title(&c, &self.handles, &self.contacts.borrow()))
            .unwrap_or_default()
    }

    /// Open the conversation at a message.
    fn show_in_chat(&self, chat_id: i64, guid: &str) {
        if let Some(chat) = self.chat_by_id(chat_id) {
            self.open_chat_at(&chat, Some(guid.to_string()));
        }
    }

    pub(super) fn chat_face(&self, chat: &ChatSummary, size: i32) -> gtk::Widget {
        let contacts = self.contacts.borrow();
        let face = avatar::AvatarWidget::new(size, &crate::contacts::chat_list_title(chat, &self.handles, &contacts));
        let picture = match chat_avatar_custom_path(chat) {
            Some(path) => avatar_pixbuf_from_path(path, size),
            None => crate::contacts::chat_avatar_bytes(chat, &self.handles, &contacts)
                .and_then(|b| avatar_pixbuf_from_bytes(b, size)),
        };
        if let Some(picture) = picture {
            face.set_custom_pixbuf(Some(&picture));
        }
        face.widget().clone().upcast()
    }

    /// A square with the photo or video in it. Click shows it large.
    fn media_tile(&self, hit: &MediaHit) -> gtk::Widget {
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Cover)
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        let base = gtk::Box::new(gtk::Orientation::Vertical, 0);
        base.set_size_request(TILE, TILE);
        let overlay = gtk::Overlay::builder().child(&base).overflow(gtk::Overflow::Hidden).build();
        overlay.add_css_class("media-tile");
        let video = hit.attachment.kind() == AttachmentKind::Video;
        let icon = gtk::Image::from_icon_name(if video {
            "media-playback-start-symbolic"
        } else {
            "image-x-generic-symbolic"
        });
        icon.set_pixel_size(28);
        icon.set_halign(gtk::Align::Center);
        icon.set_valign(gtk::Align::Center);
        overlay.add_overlay(&picture);
        overlay.set_measure_overlay(&picture, false);
        overlay.add_overlay(&icon);
        overlay.set_tooltip_text(Some(&format!("{} · {}", self.title_of(hit.chat_id), short_when(hit.date))));
        overlay.set_cursor_from_name(Some("pointer"));

        // Fetch only what is still in view a moment later, so flicking
        // through years of photos doesn't download all of them.
        let ui = self.clone();
        let att = hit.attachment.clone();
        let small = att.total_bytes.unwrap_or(0) <= AUTO_FETCH_MAX_BYTES;
        let ready = att.local_path.is_some();
        let (tile, pic, badge) = (overlay.downgrade(), picture.clone(), icon.clone());
        glib::timeout_add_local_once(std::time::Duration::from_millis(if ready { 1 } else { 250 }), move || {
            if !tile.upgrade().is_some_and(|t| t.is_mapped()) || !(ready || (small && !video)) {
                return;
            }
            ui.with_file(&att, move |file| {
                let Ok(path) = file else { return };
                gtk_bridge::spawn(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let path = std::path::Path::new(&path);
                            if video {
                                crate::video::decode_video_thumbnail_rgba(path, 320).ok()
                            } else {
                                crate::image::decode_image_rgba(path, Some(320)).ok()
                            }
                        })
                        .await
                        .ok()
                        .flatten()
                    },
                    move |decoded| {
                        if let Some(texture) = decoded.map(super::media::texture_from_rgba) {
                            pic.set_paintable(Some(&texture));
                            badge.set_visible(video);
                        }
                    },
                );
            });
        });

        let click = gtk::GestureClick::new();
        let (ui, att, tile) = (self.clone(), hit.attachment.clone(), overlay.clone());
        click.connect_released(move |_, _, _, _| {
            let (ui2, tile, name) = (ui.clone(), tile.clone(), att.name.clone());
            let captions = super::audio::Captions::of(&att);
            if video && captions.missing().is_some() {
                ui.transcribe(&att, true);
            }
            ui.with_file(&att, move |file| match file {
                Ok(path) => {
                    let host = super::media::find_lightbox_host(tile.upcast_ref());
                    match host {
                        Some(host) if video => super::media::show_video_lightbox(&host, &path, captions.clone()),
                        Some(host) => {
                            show_lightbox(&host, &path, &suggested_save_name(name.as_deref(), &path), None)
                        }
                        None => open_path(&path),
                    }
                }
                Err(e) => ui2.tell("Can't Download This", &e),
            });
        });
        overlay.add_controller(click);
        let (ui, chat_id, guid) = (self.clone(), hit.chat_id, hit.message_guid.clone());
        right_click(&overlay, move || ui.show_in_chat(chat_id, &guid));
        overlay.upcast()
    }

    fn link_row(&self, hit: &LinkHit, with_chat: bool) -> gtk::Widget {
        let leading = hit
            .image_path
            .as_deref()
            .and_then(|p| avatar_pixbuf_from_path(p, 72))
            .map(|pixbuf| {
                let image = gtk::Image::from_paintable(Some(&gtk::gdk::Texture::for_pixbuf(&pixbuf)));
                image.set_pixel_size(36);
                image.set_size_request(36, 36);
                image.set_overflow(gtk::Overflow::Hidden);
                image.add_css_class("search-icon");
                image.upcast()
            })
            .unwrap_or_else(|| icon_box("insert-link-symbolic"));
        let title = hit.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| {
            let bare = hit.url.split("://").nth(1).unwrap_or(&hit.url);
            bare.trim_start_matches("www.").trim_end_matches('/').to_string()
        });
        let detail = if with_chat {
            format!("{} · {}", host_caption(&hit.url), self.title_of(hit.chat_id))
        } else {
            host_caption(&hit.url)
        };
        let row = result_row(&leading, &title, &short_when(hit.date), &label(&detail, Some("dim-label"), 11.0));
        row.set_tooltip_text(Some(&hit.url));
        let url = hit.url.clone();
        row.connect_clicked(move |_| open_uri(&url));
        let (ui, chat_id, guid) = (self.clone(), hit.chat_id, hit.message_guid.clone());
        right_click(&row, move || ui.show_in_chat(chat_id, &guid));
        row.upcast()
    }

    fn file_row(&self, hit: &MediaHit, with_chat: bool) -> gtk::Widget {
        let name = hit.attachment.name.clone().unwrap_or_else(|| "Attachment".into());
        let mut detail: Vec<String> = size_text(hit.attachment.total_bytes).into_iter().collect();
        if with_chat {
            detail.push(self.title_of(hit.chat_id));
        }
        let detail = label(&detail.join(" · "), Some("dim-label"), 11.0);
        let row = result_row(&icon_box("text-x-generic-symbolic"), &name, &short_when(hit.date), &detail);
        let (ui, att) = (self.clone(), hit.attachment.clone());
        row.connect_clicked(move |_| {
            let ui2 = ui.clone();
            ui.with_file(&att, move |file| match file {
                Ok(path) => open_path(&path),
                Err(e) => ui2.tell("Can't Download This", &e),
            });
        });
        let (ui, chat_id, guid) = (self.clone(), hit.chat_id, hit.message_guid.clone());
        right_click(&row, move || ui.show_in_chat(chat_id, &guid));
        row.upcast()
    }

    // --- search ---

    /// Connect the search field: `stack` shows "chats" or "results".
    pub(super) fn install_search(&self, field: &gtk::SearchEntry, stack: &gtk::Stack, results: &gtk::Box) {
        let generation = Rc::new(Cell::new(0u64));
        let (ui, stack2, results2) = (self.clone(), stack.clone(), results.clone());
        field.connect_search_changed(move |field| {
            let gen = generation.get() + 1;
            generation.set(gen);
            let typed = field.text().trim().to_string();
            if typed.is_empty() {
                stack2.set_visible_child_name("chats");
                clear_box(&results2);
                return;
            }
            let needle = typed.to_lowercase();
            let chats: Vec<ChatSummary> = ui
                .chats
                .borrow()
                .iter()
                .filter(|c| ui.in_reach(c))
                .filter(|c| {
                    let contacts = ui.contacts.borrow();
                    let title = crate::contacts::chat_list_title(c, &ui.handles, &contacts).to_lowercase();
                    let mut names = c.participants.iter().filter(|p| !ui.handles.contains(p));
                    title.contains(&needle)
                        || names.any(|p| {
                            p.to_lowercase().contains(&needle)
                                || crate::contacts::participant_display_name(p, &ui.handles, &contacts)
                                    .to_lowercase()
                                    .contains(&needle)
                        })
                })
                .cloned()
                .collect();
            // What one person sent: their own chat, not every group they are in.
            let people: Vec<i64> = chats.iter().filter(|c| !c.is_group).map(|c| c.id).take(20).collect();
            let (store, with_hidden) = (ui.store.clone(), ui.hidden_open.get());
            let (ui, stack, results, generation) = (ui.clone(), stack2.clone(), results2.clone(), generation.clone());
            let query = typed.clone();
            gtk_bridge::spawn(async move { store.search(query, people, with_hidden).await }, move |found| {
                // Only the newest search may show.
                if generation.get() != gen || (with_hidden && !ui.hidden_open.get()) {
                    return;
                }
                let found = found.unwrap_or_else(|e| {
                    log::warn!("search failed: {e:#}");
                    SearchResults::default()
                });
                ui.show_results(&results, &typed, &chats, &found);
                stack.set_visible_child_name("results");
            });
        });
        field.connect_stop_search(|field| {
            field.set_text("");
        });
    }

    fn show_results(&self, into: &gtk::Box, typed: &str, chats: &[ChatSummary], found: &SearchResults) {
        clear_box(into);
        let section = |title: &str| into.append(&label_section(title));
        if !chats.is_empty() {
            section("Conversations");
            let rows = chats.iter().map(|chat| {
                let title = crate::contacts::chat_list_title(chat, &self.handles, &self.contacts.borrow());
                let snippet = chat_snippet(chat, &self.contacts.borrow());
                let when = chat.last_message_date.map(short_when).unwrap_or_default();
                let row =
                    result_row(&self.chat_face(chat, 36), &title, &when, &label(&snippet, Some("dim-label"), 11.0));
                let (ui, chat) = (self.clone(), chat.clone());
                row.connect_clicked(move |_| ui.open_chat(&chat));
                row.upcast()
            });
            append_with_more(into, rows.collect(), 4);
        }
        if !found.messages.is_empty() {
            section("Messages");
            append_with_more(into, found.messages.iter().map(|m| self.message_row(m, typed)).collect(), 6);
        }
        if !found.media.is_empty() {
            section("Photos");
            let grid = gtk::Grid::builder()
                .column_spacing(4)
                .row_spacing(4)
                .column_homogeneous(true)
                .margin_start(8)
                .margin_end(8)
                .build();
            for (i, hit) in found.media.iter().take(9).enumerate() {
                grid.attach(&self.media_tile(hit), i as i32 % 3, i as i32 / 3, 1, 1);
            }
            into.append(&grid);
        }
        if !found.links.is_empty() {
            section("Links");
            append_with_more(into, found.links.iter().map(|l| self.link_row(l, true)).collect(), 4);
        }
        if !found.files.is_empty() {
            section("Files");
            append_with_more(into, found.files.iter().map(|f| self.file_row(f, true)).collect(), 4);
        }
        if into.first_child().is_none() {
            let none = adw::StatusPage::builder()
                .icon_name("system-search-symbolic")
                .title("No Results")
                .css_classes(["compact"])
                .vexpand(true)
                .build();
            into.append(&none);
        }
    }

    fn message_row(&self, hit: &MessageHit, typed: &str) -> gtk::Widget {
        let (face, title, is_group) = match self.chat_by_id(hit.chat_id) {
            Some(chat) => (self.chat_face(&chat, 36), self.title_of(chat.id), chat.is_group),
            None => (icon_box("user-available-symbolic"), String::new(), false),
        };
        let who = match &hit.sender {
            _ if hit.is_from_me => "You: ".to_string(),
            Some(sender) if is_group => {
                format!("{}: ", crate::contacts::participant_display_name(sender, &self.handles, &self.contacts.borrow()))
            }
            _ => String::new(),
        };
        let detail = label("", Some("dim-label"), 11.0);
        detail.set_markup(&format!("{}{}", glib::markup_escape_text(&who), highlighted(&hit.text, typed)));
        let row = result_row(&face, &title, &short_when(hit.date), &detail);
        let (ui, chat_id, guid) = (self.clone(), hit.chat_id, hit.guid.clone());
        row.connect_clicked(move |_| ui.show_in_chat(chat_id, &guid));
        row.upcast()
    }

    // --- one chat's photos, links and files ---

    pub(super) fn show_chat_library(&self) {
        let Some(chat) = self.open_summary.borrow().clone() else { return };
        let title = chat_title(&chat, &self.handles, &self.contacts.borrow());
        let stack = adw::ViewStack::new();
        let header = adw::HeaderBar::new();
        let export = gtk::Button::builder().label("Export…").css_classes(["flat"]).build();
        {
            let (ui, id) = (self.clone(), chat.id);
            export.connect_clicked(move |_| ui.show_export(vec![id]));
        }
        header.pack_start(&export);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        let face = self.chat_face(&chat, 72);
        face.set_halign(gtk::Align::Center);
        let name = gtk::Label::builder().label(&title).wrap(true).justify(gtk::Justification::Center).build();
        name.add_css_class("title-2");
        let switcher = adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build();
        let top = gtk::Box::new(gtk::Orientation::Vertical, 10);
        top.set_margin_bottom(10);
        top.append(&face);
        top.append(&name);
        top.append(&switcher);
        let group = adw::PreferencesGroup::new();
        group.set_margin_start(12);
        group.set_margin_end(12);
        group.set_margin_bottom(6);
        group.add(&self.background_row(Some(chat.key.clone()), "Only for this chat"));
        if !chat.is_group && self.handles.len() > 1 {
            let row = self.address_row("Send From", Some("Same as Preferences"), chat.send_from.as_deref());
            let (ui, key) = (self.clone(), chat.key.clone());
            row.connect_selected_notify(move |row| {
                let address = (row.selected() as usize).checked_sub(1).and_then(|i| ui.handles.get(i)).cloned();
                let (store, key, ui) = (ui.store.clone(), key.clone(), ui.clone());
                gtk_bridge::spawn(async move { store.set_chat_sender(key, address).await }, move |saved| {
                    if let Err(e) = saved {
                        log::warn!("cannot save the chat's address: {e:#}");
                    }
                    ui.sender_changed();
                });
            });
            group.add(&row);
        }
        top.append(&group);
        toolbar.add_top_bar(&top);
        toolbar.set_content(Some(&stack));
        // Photos open large over the dialog itself.
        let host = gtk::Overlay::builder().child(&toolbar).build();
        host.set_widget_name(LIGHTBOX_HOST);
        let dialog = adw::Dialog::builder()
            .title("Details")
            .content_width(480)
            .content_height(640)
            .child(&host)
            .build();
        dialog.present(Some(&self.split));

        let (ui, store) = (self.clone(), self.store.clone());
        gtk_bridge::spawn(async move { store.chat_library(chat.id).await }, move |found| {
            let (media, links, files) = found.unwrap_or_else(|e| {
                log::warn!("cannot list the chat's media: {e:#}");
                Default::default()
            });
            let empty = |title: &str, icon: &str| -> gtk::Widget {
                adw::StatusPage::builder().title(title).icon_name(icon).css_classes(["compact"]).build().upcast()
            };
            let list = |rows: Vec<gtk::Widget>| -> gtk::Widget {
                let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
                list.set_margin_start(8);
                list.set_margin_end(8);
                list.set_margin_bottom(8);
                rows.iter().for_each(|row| list.append(row));
                scrolled(&list).upcast()
            };
            let photos = if media.is_empty() {
                empty("No Photos", "image-x-generic-symbolic")
            } else {
                ui.media_grid(media)
            };
            let link_list = if links.is_empty() {
                empty("No Links", "insert-link-symbolic")
            } else {
                list(links.iter().map(|l| ui.link_row(l, false)).collect())
            };
            let file_list = if files.is_empty() {
                empty("No Files", "text-x-generic-symbolic")
            } else {
                list(files.iter().map(|f| ui.file_row(f, false)).collect())
            };
            stack.add_titled_with_icon(&photos, Some("photos"), "Photos", "image-x-generic-symbolic");
            stack.add_titled_with_icon(&link_list, Some("links"), "Links", "insert-link-symbolic");
            stack.add_titled_with_icon(&file_list, Some("files"), "Files", "text-x-generic-symbolic");
        });
        // "Show in Conversation" leads out of the dialog.
        *self.library.borrow_mut() = Some(dialog);
    }

    /// Photos as a grid that only builds the tiles in view.
    fn media_grid(&self, media: Vec<MediaHit>) -> gtk::Widget {
        let model = gtk::gio::ListStore::new::<glib::BoxedAnyObject>();
        let items: Vec<glib::BoxedAnyObject> = media.into_iter().map(glib::BoxedAnyObject::new).collect();
        model.extend_from_slice(&items);
        let factory = gtk::SignalListItemFactory::new();
        let ui = self.clone();
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
            if let Some(hit) = item.item().and_downcast::<glib::BoxedAnyObject>() {
                item.set_child(Some(&ui.media_tile(&hit.borrow::<MediaHit>())));
            }
        });
        factory.connect_unbind(|_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                item.set_child(gtk::Widget::NONE);
            }
        });
        let grid = gtk::GridView::builder()
            .model(&gtk::NoSelection::new(Some(model)))
            .factory(&factory)
            .min_columns(3)
            .max_columns(6)
            .build();
        grid.add_css_class("media-grid");
        scrolled(&grid).upcast()
    }
}

fn label_section(title: &str) -> gtk::Label {
    let l = label(title, Some("heading"), 13.0);
    l.set_margin_top(12);
    l.set_margin_bottom(4);
    l.set_margin_start(12);
    l
}

/// The first few rows, with a button for the rest.
fn append_with_more(into: &gtk::Box, rows: Vec<gtk::Widget>, first: usize) {
    let hidden: Vec<gtk::Widget> = rows.iter().skip(first).cloned().collect();
    for row in &rows {
        into.append(row);
    }
    if hidden.is_empty() {
        return;
    }
    hidden.iter().for_each(|row| row.set_visible(false));
    let more = gtk::Button::builder()
        .label(format!("Show {} More", hidden.len()))
        .css_classes(["flat", "search-more"])
        .halign(gtk::Align::Start)
        .build();
    more.connect_clicked(move |more| {
        hidden.iter().for_each(|row| row.set_visible(true));
        more.set_visible(false);
    });
    into.append(&more);
}

/// Open a downloaded file with the app the desktop uses for it.
pub(super) fn open_path(path: &str) {
    let launcher = gtk::FileLauncher::new(Some(&gtk::gio::File::for_path(path)));
    launcher.launch(gtk::Window::NONE, gtk::gio::Cancellable::NONE, |result| {
        if let Err(e) = result {
            log::warn!("cannot open the file: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::highlighted;

    #[test]
    fn a_match_is_bold_and_in_view() {
        assert_eq!(highlighted("See you at Lunch & more", "lunch"), "See you at <b>Lunch</b> &amp; more");
        let long = format!("{} the keys are here", "word ".repeat(30));
        let shown = highlighted(&long, "keys");
        assert!(shown.starts_with('…') && shown.contains("<b>keys</b>") && shown.len() < 80, "{shown}");
        assert_eq!(highlighted("a <b> c", ""), "a &lt;b&gt; c");
        assert!(highlighted("ééééééééééééééééééééééééééééééééé clé", "clé").contains("<b>clé</b>"));
    }
}
