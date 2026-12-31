//! Muted conversations, and hidden ones: those are only in a list that asks
//! for a passcode, and nothing else in the app shows them until then.

use super::*;
use crate::filter::Folder;
use crate::passcode::{self, Answer};
use std::time::Duration;

/// Away from the window for this long, the hidden list closes again.
const AWAY: Duration = Duration::from_secs(5 * 60);

fn notify_marker() -> std::path::PathBuf {
    glib::user_data_dir().join("bubbles").join("hidden_notify")
}

/// Whether hidden conversations notify, without saying whose message it is.
pub(super) fn notifies() -> bool {
    notify_marker().exists()
}

fn set_notifies(on: bool) {
    let path = notify_marker();
    let done = if on { std::fs::write(&path, "") } else { std::fs::remove_file(&path) };
    match done {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => log::warn!("cannot save the notification choice: {e}"),
        _ => {}
    }
}

/// What is wrong with a new passcode, if anything.
fn problem(first: &str, second: &str) -> Option<String> {
    if first.chars().count() < passcode::SHORTEST {
        Some(format!("Use at least {} characters.", passcode::SHORTEST))
    } else if first != second {
        Some("The two aren't the same.".into())
    } else {
        None
    }
}

fn wait_text(seconds: i64) -> String {
    let (n, unit) = if seconds > 90 { ((seconds + 59) / 60, "minutes") } else { (seconds, "seconds") };
    format!("Too many wrong tries. Try again in {n} {unit}.")
}

fn password_row(title: &str) -> adw::PasswordEntryRow {
    adw::PasswordEntryRow::builder().title(title).build()
}

struct Form {
    dialog: adw::Dialog,
    rows: Vec<adw::PasswordEntryRow>,
    trouble: gtk::Label,
    go: gtk::Button,
}

impl Form {
    /// While the passcode is looked at, nothing more can be typed.
    fn busy(&self, busy: bool) {
        self.go.set_sensitive(!busy);
        self.rows.iter().for_each(|r| r.set_sensitive(!busy));
    }

    fn say(&self, trouble: &str) {
        self.busy(false);
        self.trouble.set_label(trouble);
        self.trouble.set_visible(true);
        self.rows.iter().for_each(|r| r.set_text(""));
        self.rows[0].grab_focus();
    }
}

impl Ui {
    pub(super) fn is_hidden(&self, chat_id: i64) -> bool {
        self.chats.borrow().iter().any(|c| c.id == chat_id && c.hidden)
    }

    /// Whether a chat may be shown now.
    pub(super) fn in_reach(&self, chat: &ChatSummary) -> bool {
        !chat.hidden || self.hidden_open.get()
    }

    pub(super) fn set_muted(&self, chat_id: i64, muted: bool) {
        let (store, ui) = (self.store.clone(), self.clone());
        gtk_bridge::spawn(async move { store.set_chat_muted(chat_id, muted).await }, move |res| {
            if let Err(e) = res {
                return ui.tell("Can't Change This Conversation", &format!("{e:#}"));
            }
            if muted {
                ui.withdraw_chat_notification(chat_id);
            }
            ui.reload_chats(|_| {});
        });
    }

    /// Hide a chat, after choosing a passcode if there is none, or put it back.
    pub(super) fn hide_chat(&self, chat_id: i64, hide: bool) {
        if hide && !passcode::is_set() {
            return self.new_passcode(move |ui| ui.hide_chat(chat_id, true));
        }
        let (store, ui) = (self.store.clone(), self.clone());
        gtk_bridge::spawn(async move { store.set_chat_hidden(chat_id, hide).await }, move |res| {
            if let Err(e) = res {
                return ui.tell("Can't Change This Conversation", &format!("{e:#}"));
            }
            if hide {
                ui.pending_notifications.borrow_mut().cancel(chat_id);
                ui.withdraw_chat_notification(chat_id);
                if !ui.hidden_open.get() && ui.open_summary.borrow().as_ref().is_some_and(|c| c.id == chat_id) {
                    ui.close_hidden_chat();
                }
            }
            ui.reload_chats(|_| {});
        });
    }

    /// Show another list. The hidden one asks for the passcode first, and is
    /// locked again on leaving it.
    pub(super) fn go_to_folder(&self, folder: Folder) {
        if folder == Folder::Hidden && !self.hidden_open.get() {
            return self.ask_passcode(|ui| {
                ui.hidden_open.set(true);
                ui.go_to_folder(Folder::Hidden);
            });
        }
        if folder != Folder::Hidden {
            self.lock_hidden();
        }
        self.folder.set(folder);
        self.folder_action.set_state(&folder.name().to_variant());
        self.reload_chats(|_| {});
    }

    /// Put everything hidden out of sight again.
    pub(super) fn lock_hidden(&self) {
        if !self.hidden_open.replace(false) {
            return;
        }
        log::info!("hidden conversations: locked");
        if self.folder.get() == Folder::Hidden {
            self.folder.set(Folder::Messages);
            self.folder_action.set_state(&Folder::Messages.name().to_variant());
        }
        let open = self.open_summary.borrow().as_ref().map(|c| c.id);
        if open.is_some_and(|id| self.is_hidden(id)) {
            self.close_hidden_chat();
        }
        self.search_field.set_text("");
        self.reload_chats(|_| {});
    }

    /// The window lost or got back the user's attention.
    pub(super) fn hidden_away(&self, away: bool) {
        let turn = self.away.get() + 1;
        self.away.set(turn);
        if !away || !self.hidden_open.get() {
            return;
        }
        let ui = self.clone();
        glib::timeout_add_local_once(AWAY, move || {
            if ui.away.get() != turn {
                return;
            }
            if ui.recording.borrow().is_running() {
                // Still in use after all.
                return ui.hidden_away(true);
            }
            ui.lock_hidden();
        });
    }

    fn close_hidden_chat(&self) {
        let Some(id) = self.open_summary.borrow().as_ref().map(|c| c.id) else { return };
        let library = self.library.borrow_mut().take();
        if let Some(dialog) = library.filter(|d| d.parent().is_some()) {
            dialog.force_close();
        }
        media::close_viewer();
        floating::close();
        audio::stop_playing();
        self.drop_recording();
        self.clear_pending_attachment();
        self.clear_reply_target();
        let draft = self.entry.text().to_string();
        if !draft.is_empty() {
            *self.hidden_draft.borrow_mut() = Some((id, draft));
            self.entry.set_text("");
        }
        self.close_open_chat();
    }

    /// Text that was being written in a hidden chat when it closed.
    pub(super) fn restore_hidden_draft(&self, chat_id: i64) {
        let mut kept = self.hidden_draft.borrow_mut();
        if self.entry.text().is_empty() && kept.as_ref().is_some_and(|(id, _)| *id == chat_id) {
            if let Some((_, text)) = kept.take() {
                self.entry.set_text(&text);
            }
        }
    }

    // --- the passcode ---

    fn passcode_form(&self, title: &str, text: &str, rows: &[&str], go: &str) -> Rc<Form> {
        let icon = gtk::Image::builder().icon_name("ob-lock-symbolic").pixel_size(48).css_classes(["dim-label"]).build();
        let words = gtk::Label::builder().label(text).wrap(true).justify(gtk::Justification::Center).build();
        let group = adw::PreferencesGroup::new();
        let rows: Vec<_> = rows.iter().map(|title| password_row(title)).collect();
        rows.iter().for_each(|row| group.add(row));
        let trouble = gtk::Label::builder()
            .wrap(true)
            .visible(false)
            .justify(gtk::Justification::Center)
            .css_classes(["error"])
            .build();
        let go = gtk::Button::builder()
            .label(go)
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let parts: [&gtk::Widget; 5] =
            [icon.upcast_ref(), words.upcast_ref(), group.upcast_ref(), trouble.upcast_ref(), go.upcast_ref()];
        let dialog = export_dialog::small_dialog(title, &parts);
        dialog.set_content_width(380);
        dialog.set_focus(Some(&rows[0]));
        for (i, row) in rows.iter().enumerate() {
            let (go, next) = (go.clone(), rows.get(i + 1).cloned());
            row.connect_entry_activated(move |_| match &next {
                Some(next) => {
                    next.grab_focus();
                }
                None => go.emit_clicked(),
            });
        }
        // One question at a time.
        let old = self.passcode_dialog.borrow_mut().replace(dialog.clone());
        if let Some(old) = old.filter(|d| d.parent().is_some()) {
            old.force_close();
        }
        dialog.present(Some(&self.split));
        Rc::new(Form { dialog, rows, trouble, go })
    }

    /// Do `then` once the passcode was given, or chosen if there is none.
    pub(super) fn ask_passcode(&self, then: impl FnOnce(&Ui) + 'static) {
        if !passcode::is_set() {
            return self.new_passcode(then);
        }
        let form = self.passcode_form(
            "Hidden Conversations",
            "Enter your passcode to go on.",
            &["Passcode"],
            "Unlock",
        );
        let (ui, then) = (self.clone(), Rc::new(Cell::new(Some(then))));
        let shown = form.clone();
        form.go.connect_clicked(move |_| {
            shown.busy(true);
            let given = shown.rows[0].text().to_string();
            let (ui, then, form) = (ui.clone(), then.clone(), shown.clone());
            gtk_bridge::spawn(
                async move { tokio::task::spawn_blocking(move || passcode::check(&given)).await },
                move |answer| match answer {
                    // Closed in the meantime: no longer wanted.
                    _ if form.dialog.parent().is_none() => {}
                    Ok(Ok(Answer::Right)) => {
                        form.dialog.force_close();
                        if let Some(then) = then.take() {
                            then(&ui);
                        }
                    }
                    Ok(Ok(Answer::Wrong)) => form.say("That's not the passcode."),
                    Ok(Ok(Answer::Wait(seconds))) => form.say(&wait_text(seconds)),
                    Ok(Err(e)) => form.say(&format!("The passcode can't be checked: {e}")),
                    Err(e) => form.say(&format!("The passcode can't be checked: {e}")),
                },
            );
        });
    }

    /// Choose a passcode, then do `then`.
    fn new_passcode(&self, then: impl FnOnce(&Ui) + 'static) {
        let form = self.passcode_form(
            "Choose a Passcode",
            "Hidden conversations move to a list of their own that opens with this passcode. \
             They stay visible on your phone and other devices. There is no way to look the passcode up, so remember it.",
            &["New Passcode", "Again"],
            "Set Passcode",
        );
        let (ui, then) = (self.clone(), Rc::new(Cell::new(Some(then))));
        let shown = form.clone();
        form.go.connect_clicked(move |_| {
            let new = shown.rows[0].text().to_string();
            if let Some(problem) = problem(&new, &shown.rows[1].text()) {
                return shown.say(&problem);
            }
            shown.busy(true);
            let (ui, then, form) = (ui.clone(), then.clone(), shown.clone());
            gtk_bridge::spawn(
                async move { tokio::task::spawn_blocking(move || passcode::set(&new)).await },
                move |done| match done {
                    Ok(Ok(())) => {
                        form.dialog.force_close();
                        if let Some(then) = then.take() {
                            then(&ui);
                        }
                    }
                    Ok(Err(e)) => form.say(&format!("The passcode can't be saved: {e}")),
                    Err(e) => form.say(&format!("The passcode can't be saved: {e}")),
                },
            );
        });
    }

    /// Asks for the current passcode, if there is one, and then for a new one.
    pub(super) fn change_passcode(&self, changed: impl FnOnce() + 'static) {
        let done = move |ui: &Ui| {
            changed();
            ui.tell("Passcode Set", "Use it from now on to open your hidden conversations.");
        };
        if passcode::is_set() {
            self.ask_passcode(move |ui| ui.new_passcode(done));
        } else {
            self.new_passcode(done);
        }
    }

    /// Its part of the Preferences.
    pub(super) fn hidden_group(&self) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title("Hidden Conversations")
            .description("Right-click a conversation to hide it. Open the list from the filter button. It locks when you leave it, close the window, or are away for 5 minutes.")
            .build();
        let change = adw::ActionRow::builder()
            .title(if passcode::is_set() { "Change Passcode" } else { "Set Passcode" })
            .activatable(true)
            .build();
        change.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ui = self.clone();
        change.connect_activated(move |row| {
            let row = row.clone();
            ui.change_passcode(move || row.set_title("Change Passcode"));
        });
        group.add(&change);
        let notify = adw::SwitchRow::builder()
            .title("Notify About New Messages")
            .subtitle("Only says that there is one, not from whom or what")
            .active(notifies())
            .build();
        notify.connect_active_notify(|row| set_notifies(row.is_active()));
        group.add(&notify);
        group
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_passcode_is_long_enough_and_typed_twice() {
        assert!(problem("123", "123").is_some());
        assert!(problem("1234", "1235").is_some());
        assert_eq!(problem("åäö1", "åäö1"), None);
        assert_eq!(wait_text(30), "Too many wrong tries. Try again in 30 seconds.");
        assert_eq!(wait_text(3600), "Too many wrong tries. Try again in 60 minutes.");
    }
}
