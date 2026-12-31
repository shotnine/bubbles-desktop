//! What Windows does in its own way.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gtk::prelude::*;
use tauri_winrt_notification::{Sound, Toast};

/// Flags for starting other programs.
pub const NO_WINDOW: u32 = 0x0800_0000;
pub const LOW_PRIORITY: u32 = 0x0000_4000;

static APP: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Called before anything is shown.
pub fn prepare(app_id: &'static str) {
    let _ = APP.set(app_id);
    // Notifications go by a registered name.
    let key = windows_registry::CURRENT_USER.create(format!("Software\\Classes\\AppUserModelId\\{app_id}"));
    if let Err(e) = key.and_then(|k| k.set_string("DisplayName", "Bubbles")) {
        eprintln!("notifications can't be set up: {e}");
    }
}

/// Show a message, in the way of the system. A click opens its chat.
pub fn notify(chat: i64, title: &str, body: &str, sound: bool) {
    let Some(app) = APP.get() else { return };
    let toast = Toast::new(app).title(title).text1(body).sound(sound.then_some(Sound::IM)).on_activated(move |_| {
        // From a thread of the system's.
        glib::MainContext::default().invoke(move || {
            if let Some(app) = gtk::gio::Application::default() {
                app.activate_action("open-chat", Some(&chat.to_variant()));
            }
        });
        Ok(())
    });
    if let Err(e) = toast.show() {
        log::warn!("notify: chat {chat}: Windows didn't show it: {e}");
    }
}

/// The clock jumps ahead when the computer wakes up.
pub fn notice_resume(monitor: Arc<crate::power::PowerMonitor>) {
    const TICK: Duration = Duration::from_secs(5);
    std::thread::spawn(move || loop {
        let before = SystemTime::now();
        std::thread::sleep(TICK);
        if before.elapsed().is_ok_and(|gone| gone > TICK + Duration::from_secs(20)) {
            log::info!("power: the computer was asleep");
            crate::power::handle_prepare_for_sleep(&monitor, false);
        }
    });
}
