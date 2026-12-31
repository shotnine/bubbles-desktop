//! Choosing what to export, and watching it happen. The work itself is in
//! [`crate::export`].

use super::*;
use crate::export::{self, ChatToExport, Format, Stopped};
use crate::store::ExportSize;
use std::sync::atomic::AtomicBool;

const FORMATS: [(&str, Format); 3] = [("Web Page", Format::Web), ("Plain Text", Format::Text), ("JSON", Format::Json)];

impl Ui {
    /// Ask how to export these chats. While an export runs, show that instead.
    pub(super) fn show_export(&self, ids: Vec<i64>) {
        if let Some(running) = self.export_running.borrow().as_ref() {
            running.present(Some(&self.split));
            return;
        }
        let chats: Vec<ChatToExport> = {
            let (all, contacts) = (self.chats.borrow(), self.contacts.borrow());
            all.iter()
                .filter(|c| ids.contains(&c.id))
                .map(|c| ChatToExport {
                    id: c.id,
                    title: chat_title(c, &self.handles, &contacts),
                    is_group: c.is_group,
                    participants: c.participants.clone(),
                })
                .collect()
        };
        if chats.is_empty() {
            return;
        }
        let (ui, store) = (self.clone(), self.store.clone());
        gtk_bridge::spawn(async move { store.export_size(ids).await }, move |size| match size {
            Ok(size) => ui.ask_export(chats, size),
            Err(e) => ui.tell("Can't Export", &format!("{e:#}")),
        });
    }

    fn ask_export(&self, chats: Vec<ChatToExport>, size: ExportSize) {
        let what = match &chats[..] {
            [one] => one.title.clone(),
            many => format!("{} conversations", many.len()),
        };
        let format = adw::ComboRow::builder()
            .title("Format")
            .model(&gtk::StringList::new(&FORMATS.map(|f| f.0)))
            .build();
        let explain = |row: &adw::ComboRow| {
            row.set_subtitle(match FORMATS[row.selected().min(2) as usize].1 {
                Format::Web => "Looks like the conversation, in any browser",
                Format::Text => "Readable anywhere",
                Format::Json => "For other programs",
            });
        };
        explain(&format);
        format.connect_selected_notify(explain);
        let media = adw::SwitchRow::builder().title("Include Photos and Files").sensitive(size.files > 0).build();
        media.set_subtitle(&describe(&size));
        let group = adw::PreferencesGroup::builder()
            .title(glib::markup_escape_text(&what))
            .description(format!("{} messages, with the time of each one", size.messages))
            .build();
        group.add(&format);
        group.add(&media);
        let go = gtk::Button::builder()
            .label("Choose Folder…")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let dialog = small_dialog("Export", &[group.upcast_ref(), go.upcast_ref()]);
        let (ui, asking) = (self.clone(), dialog.clone());
        let chats = RefCell::new(Some(chats));
        go.connect_clicked(move |go| {
            let pick = gtk::FileDialog::builder().title("Export To").accept_label("Export Here").modal(true).build();
            if let Some(documents) = glib::user_special_dir(glib::UserDirectory::Documents) {
                pick.set_initial_folder(Some(&gtk::gio::File::for_path(documents)));
            }
            let window = go.root().and_downcast::<gtk::Window>();
            let (ui, asking) = (ui.clone(), asking.clone());
            let (format, media) = (FORMATS[format.selected().min(2) as usize].1, media.is_active());
            let chats = chats.borrow().clone();
            pick.select_folder(window.as_ref(), gtk::gio::Cancellable::NONE, move |folder| {
                let Some(into) = folder.ok().and_then(|f| f.path()) else { return };
                let Some(chats) = chats else { return };
                if media {
                    if let Some(problem) = no_room(&into, size.bytes) {
                        ui.tell("Not Enough Space", &problem);
                        return;
                    }
                }
                asking.force_close();
                ui.start_export(chats, format, media, into, size);
            });
        });
        dialog.present(Some(&self.split));
    }

    fn start_export(&self, chats: Vec<ChatToExport>, format: Format, media: bool, into: PathBuf, size: ExportSize) {
        let total = chats.len();
        let status = gtk::Label::builder().label("Reading messages…").wrap(true).justify(gtk::Justification::Center).build();
        let bar = gtk::ProgressBar::builder().hexpand(true).build();
        let hint = gtk::Label::builder()
            .label("You can close this and keep using Bubbles. Choose Export again to see it.")
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label", "caption"])
            .build();
        let stop = gtk::Button::builder().label("Cancel Export").halign(gtk::Align::Center).css_classes(["pill"]).build();
        let dialog =
            small_dialog("Exporting", &[status.upcast_ref(), bar.upcast_ref(), hint.upcast_ref(), stop.upcast_ref()]);
        dialog.present(Some(&self.split));
        *self.export_running.borrow_mut() = Some(dialog.clone());

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let (cancel, status) = (cancel.clone(), status.clone());
            stop.connect_clicked(move |stop| {
                cancel.store(true, Ordering::Relaxed);
                stop.set_sensitive(false);
                status.set_label("Cancelling…");
            });
        }
        let (tell, progress) = async_channel::unbounded::<export::Progress>();
        {
            let cancel = cancel.clone();
            gtk_bridge::forward(progress, move |p| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let mut text = if total > 1 {
                    format!("{} ({} of {total})", p.chat, p.chats_done + 1)
                } else {
                    p.chat.clone()
                };
                if media && size.files > 0 {
                    text += &format!("\n{} of {} photos & files", p.files_done, size.files);
                    bar.set_fraction((p.files_done as f64 / size.files as f64).min(1.0));
                } else {
                    bar.set_fraction(p.chats_done as f64 / total as f64);
                }
                status.set_label(&text);
            });
        }
        let job = export::Job {
            chats,
            format,
            media,
            into,
            handles: self.handles.clone(),
            contacts: self.contacts.borrow().clone(),
        };
        let (ui, store, backend) = (self.clone(), self.store.clone(), self.backend.clone());
        gtk_bridge::spawn(export::run(job, store, backend, tell, cancel), move |result| {
            ui.export_running.borrow_mut().take();
            dialog.force_close();
            match result {
                Ok(done) => ui.export_done(done),
                Err(Stopped::Cancelled) => {}
                Err(Stopped::Failed(why)) => ui.tell("Can't Export", &why),
            }
            // Photos fetched on the way can now show in the conversation.
            ui.force_rebuild.set(true);
            ui.schedule_refresh();
        });
    }

    fn export_done(&self, done: export::Done) {
        let mut text = format!("{} messages", done.messages);
        if done.files > 0 {
            text += &format!(" and {} photos & files", done.files);
        }
        text += &format!(" are in\n{}", done.folder.display());
        if done.missing > 0 {
            text += &format!("\n\n{} files could not be downloaded. They are marked in the export.", done.missing);
        }
        let dialog = adw::AlertDialog::new(Some("Export Finished"), Some(&text));
        dialog.add_responses(&[("close", "Close"), ("open", "Open Folder")]);
        dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("open"));
        dialog.connect_response(Some("open"), move |_, _| super::library::open_path(&done.folder.to_string_lossy()));
        dialog.present(Some(&self.split));
    }
}

pub(super) fn small_dialog(title: &str, parts: &[&gtk::Widget]) -> adw::Dialog {
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_start(18)
        .margin_end(18)
        .margin_top(6)
        .margin_bottom(24)
        .build();
    parts.iter().for_each(|part| column.append(*part));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&column));
    adw::Dialog::builder().title(title).content_width(420).child(&toolbar).build()
}

fn bytes(n: i64) -> String {
    glib::format_size(n.max(0) as u64).to_string()
}

fn describe(size: &ExportSize) -> String {
    if size.files == 0 {
        return "There are none".into();
    }
    let mut text = format!("{} files, about {}", size.files, bytes(size.bytes));
    if size.in_cloud > 0 {
        text += &format!(". {} of them ({}) are downloaded from iCloud first", size.in_cloud, bytes(size.cloud_bytes));
    }
    text
}

/// What to say when `need` bytes don't fit where the export goes.
fn no_room(into: &std::path::Path, need: i64) -> Option<String> {
    let info = gtk::gio::File::for_path(into)
        .query_filesystem_info("filesystem::free", gtk::gio::Cancellable::NONE)
        .ok()?;
    let free = info.attribute_uint64("filesystem::free");
    // Zero is what some network folders say when they don't know.
    (free > 0 && free < need.max(0) as u64)
        .then(|| format!("The photos and files need about {}, and {} is free there.", bytes(need), glib::format_size(free)))
}
