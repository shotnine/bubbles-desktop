//! Starting the app again, such as after an update.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use adw::prelude::*;

static WANTED: AtomicBool = AtomicBool::new(false);
static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

/// Note where the program is. Called first thing: once an update has replaced
/// the file, the system no longer gives its plain path.
pub fn remember_program() {
    if let Ok(path) = std::env::current_exe() {
        let _ = PROGRAM.set(path);
    }
}

/// Quit as usual, then start again.
pub fn request(app: &impl IsA<gtk::gio::Application>) {
    WANTED.store(true, Ordering::Relaxed);
    app.quit();
}

/// Called when the app has shut down and let go of its name, without which the
/// new one would take itself for a second copy. Returns only if there is
/// nothing to do or it can't be done.
pub fn if_requested() {
    let Some(program) = PROGRAM.get().filter(|_| WANTED.load(Ordering::Relaxed)) else { return };
    log::logger().flush();
    let mut again = std::process::Command::new(program);
    // Started at login it hides in the tray; now somebody is waiting for it.
    again.args(std::env::args_os().skip(1)).env_remove("BUBBLES_HIDDEN");
    #[cfg(unix)]
    let problem = std::os::unix::process::CommandExt::exec(&mut again);
    #[cfg(not(unix))]
    let Err(problem) = again.spawn() else { return };
    eprintln!("Bubbles could not start again: {problem}");
}
