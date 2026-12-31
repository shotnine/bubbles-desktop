//! Message notifications sent straight to the desktop's notification service.
//!
//! GTK's own way of sending them can't name a sound, and Plasma plays one only
//! when asked to. The sound itself, whether it plays at all and "do not
//! disturb" stay up to the desktop's settings.

// Windows has its own way; see `windows::notify`.
#![cfg_attr(windows, allow(dead_code))]

use super::*;
use gtk::gio;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// The usual name in sound themes for a new chat message.
const SOUND: &str = "message-new-instant";
/// The button that copies a verification code.
const COPY: &str = "copy-code";

/// Copy without opening the window. An app in the background may not set the
/// clipboard itself, so Plasma's clipboard service is asked first.
fn copy(text: &str) {
    let itself = |text: &str| {
        if let Some(display) = gtk::gdk::Display::default() {
            display.clipboard().set_text(text);
        }
    };
    let Some(bus) = bus() else { return itself(text) };
    let text = text.to_string();
    let args = (text.clone(),).to_variant();
    let flags = gio::DBusCallFlags::NO_AUTO_START;
    bus.call(
        Some("org.kde.klipper"), "/klipper", "org.kde.klipper.klipper", "setClipboardContents",
        Some(&args), None, flags, 2000, gio::Cancellable::NONE,
        move |done| {
            if let Err(e) = done {
                log::info!("notify: copying the code without Plasma's clipboard: {e}");
                itself(&text);
            }
        },
    );
}

/// Whether message notifications make a sound. Kept as a file of its own, like
/// the other small choices.
fn silent_marker() -> PathBuf {
    glib::user_data_dir().join("bubbles").join("notifications_silent")
}

pub(super) fn has_sound() -> bool {
    !silent_marker().exists()
}

pub(super) fn set_sound(on: bool) {
    let path = silent_marker();
    let done = if on { std::fs::remove_file(&path) } else { std::fs::write(&path, "") };
    match done {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => log::warn!("cannot save the sound choice: {e}"),
        _ => {}
    }
}

#[derive(Default)]
struct State {
    /// The service's number for each chat's notification.
    shown: HashMap<i64, u32>,
    /// The verification codes in them, for the button that copies one.
    codes: HashMap<i64, String>,
    /// Chats whose notification was asked for and is still wanted.
    wanted: HashSet<i64>,
    /// Whether the service reads the text as markup.
    markup: Option<bool>,
    /// Handed over with a click: lets the window come to the front.
    token: Option<String>,
    signals: Vec<gio::SignalSubscription>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn bus() -> Option<gio::DBusConnection> {
    if cfg!(windows) {
        return None;
    }
    // In a sandbox the service can only be reached the standard way.
    if std::path::Path::new("/.flatpak-info").exists() {
        return None;
    }
    gio::Application::default()?.dbus_connection()
}

fn call(
    bus: &gio::DBusConnection,
    method: &str,
    args: Option<glib::Variant>,
    done: impl FnOnce(Result<glib::Variant, glib::Error>) + 'static,
) {
    let flags = gio::DBusCallFlags::NONE;
    bus.call(Some(NAME), PATH, NAME, method, args.as_ref(), None, flags, 5000, gio::Cancellable::NONE, done);
}

fn listen(bus: &gio::DBusConnection) {
    if !STATE.with_borrow(|s| s.signals.is_empty()) {
        return;
    }
    let on = |signal: &str, run: fn(&glib::Variant)| {
        bus.subscribe_to_signal(Some(NAME), Some(NAME), Some(signal), Some(PATH), None, gio::DBusSignalFlags::NONE, move |s| {
            run(s.parameters)
        })
    };
    let signals = vec![
        on("ActivationToken", |p| {
            if let Some((id, token)) = p.get::<(u32, String)>() {
                STATE.with_borrow_mut(|s| {
                    if s.shown.values().any(|n| *n == id) {
                        s.token = Some(token);
                    }
                });
            }
        }),
        on("ActionInvoked", |p| {
            let Some((id, action)) = p.get::<(u32, String)>() else { return };
            let chat = STATE.with_borrow(|s| s.shown.iter().find(|(_, n)| **n == id).map(|(c, _)| *c));
            if action == COPY {
                if let Some(code) = chat.and_then(|c| STATE.with_borrow(|s| s.codes.get(&c).cloned())) {
                    copy(&code);
                }
                return;
            }
            if let (Some(chat), Some(app)) = (chat, gio::Application::default()) {
                app.activate_action("open-chat", Some(&chat.to_variant()));
            }
        }),
        on("NotificationClosed", |p| {
            if let Some((id, _)) = p.get::<(u32, u32)>() {
                STATE.with_borrow_mut(|s| s.shown.retain(|_, n| *n != id));
            }
        }),
    ];
    STATE.with_borrow_mut(|s| s.signals = signals);
}

/// What came with the click that is being handled, once.
pub(super) fn take_token() -> Option<String> {
    STATE.with_borrow_mut(|s| s.token.take())
}

/// Show a chat's notification, in place of its last one. `instead` runs if
/// that can't be done this way.
pub(super) fn show(chat: i64, title: &str, body: &str, code: Option<String>, instead: impl FnOnce() + 'static) {
    #[cfg(windows)]
    return {
        let _ = (code, instead);
        crate::windows::notify(chat, title, body, has_sound());
    };
    #[cfg(not(windows))]
    show_here(chat, title, body, code, instead)
}

#[cfg(not(windows))]
fn show_here(chat: i64, title: &str, body: &str, code: Option<String>, instead: impl FnOnce() + 'static) {
    let Some(bus) = bus() else { return instead() };
    listen(&bus);
    STATE.with_borrow_mut(|s| {
        s.wanted.insert(chat);
        match code {
            Some(code) => s.codes.insert(chat, code),
            None => s.codes.remove(&chat),
        };
    });
    let (title, body) = (title.to_string(), body.to_string());
    if let Some(markup) = STATE.with_borrow(|s| s.markup) {
        return send(&bus, chat, &title, &body, markup, instead);
    }
    let bus2 = bus.clone();
    call(&bus, "GetCapabilities", None, move |answer| {
        let able = answer.ok().and_then(|a| a.get::<(Vec<String>,)>());
        let markup = able.as_ref().is_some_and(|(c,)| c.iter().any(|c| c == "body-markup"));
        if able.is_some() {
            STATE.with_borrow_mut(|s| s.markup = Some(markup));
        }
        send(&bus2, chat, &title, &body, markup, instead);
    });
}

/// The arguments of the service's `Notify`.
fn arguments(replaces: u32, title: &str, body: &str, markup: bool, sound: bool, code: bool) -> glib::Variant {
    // A message must not be able to style the notification or put links in it.
    let body = if markup { glib::markup_escape_text(body).to_string() } else { body.to_string() };
    let hints = glib::VariantDict::new(None);
    hints.insert("desktop-entry", "io.github.shotnine.Bubbles");
    hints.insert("category", "im.received");
    if sound {
        hints.insert("sound-name", SOUND);
    } else {
        hints.insert("suppress-sound", true);
    }
    let mut actions = vec!["default".to_string(), "Open".to_string()];
    if code {
        actions.extend([COPY.to_string(), "Copy Code".to_string()]);
    }
    glib::Variant::tuple_from_iter([
        "Bubbles".to_variant(),
        replaces.to_variant(),
        "io.github.shotnine.Bubbles".to_variant(),
        title.to_variant(),
        body.to_variant(),
        actions.to_variant(),
        hints.end(),
        (-1i32).to_variant(),
    ])
}

fn send(bus: &gio::DBusConnection, chat: i64, title: &str, body: &str, markup: bool, instead: impl FnOnce() + 'static) {
    let replaces = STATE.with_borrow(|s| s.shown.get(&chat).copied().unwrap_or(0));
    let code = STATE.with_borrow(|s| s.codes.contains_key(&chat));
    let args = arguments(replaces, title, body, markup, has_sound(), code);
    let bus2 = bus.clone();
    call(bus, "Notify", Some(args), move |answer| match answer.map(|a| a.get::<(u32,)>()) {
        Ok(Some((id,))) => {
            let wanted = STATE.with_borrow_mut(|s| {
                let wanted = s.wanted.contains(&chat);
                if wanted {
                    s.shown.insert(chat, id);
                }
                wanted
            });
            // Read while it was on its way.
            if !wanted {
                close(&bus2, id);
            }
        }
        Ok(None) => log::warn!("notify: the desktop gave a strange answer"),
        Err(e) => {
            log::warn!("notify: sending the standard way instead: {e}");
            instead();
        }
    });
}

fn close(bus: &gio::DBusConnection, id: u32) {
    call(bus, "CloseNotification", Some((id,).to_variant()), |_| {});
}

/// Take a chat's notification away, if it has one.
pub(super) fn withdraw(chat: i64) {
    let id = STATE.with_borrow_mut(|s| {
        s.wanted.remove(&chat);
        s.codes.remove(&chat);
        s.shown.remove(&chat)
    });
    if let (Some(id), Some(bus)) = (id, bus()) {
        close(&bus, id);
    }
}

/// The app is quitting: a click on what is left would lead nowhere.
pub(super) fn withdraw_all() {
    let ids: Vec<u32> = STATE.with_borrow_mut(|s| s.shown.drain().map(|(_, id)| id).collect());
    let Some(bus) = bus().filter(|_| !ids.is_empty()) else { return };
    for id in ids {
        close(&bus, id);
    }
    let _ = bus.flush_sync(gio::Cancellable::NONE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_sound_and_keeps_text_as_text() {
        let args = arguments(7, "Bob", "<b>hi</b> & <a href='x'>y</a>", true, true, true);
        assert_eq!(args.child_value(5).get::<Vec<String>>().unwrap(), ["default", "Open", COPY, "Copy Code"]);
        assert_eq!(args.type_().as_str(), "(susssasa{sv}i)");
        assert_eq!(args.child_value(4).str(), Some("&lt;b&gt;hi&lt;/b&gt; &amp; &lt;a href=&apos;x&apos;&gt;y&lt;/a&gt;"));
        let hints = glib::VariantDict::new(Some(&args.child_value(6)));
        assert_eq!(hints.lookup::<String>("sound-name").unwrap().as_deref(), Some(SOUND));
        let silent = arguments(0, "Bob", "a & b", false, false, false);
        assert_eq!(silent.child_value(4).str(), Some("a & b"));
        let hints = glib::VariantDict::new(Some(&silent.child_value(6)));
        assert!(!hints.contains("sound-name"));
        assert_eq!(hints.lookup::<bool>("suppress-sound").unwrap(), Some(true));
    }
}
