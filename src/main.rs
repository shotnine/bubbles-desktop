// No console window next to the app.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod gtk_bridge;
mod image;
mod persist;
mod power;
mod private_fs;
#[cfg(windows)]
mod windows;
mod protocol;
#[cfg(feature = "rustpush")]
mod link_fetch;
mod restart;
mod retry;
mod runtime;
mod setup;
mod spam;
mod filter;
mod passcode;
mod store;
mod text_scale;
mod time_format;
#[cfg(unix)]
mod tray;
#[cfg(windows)]
#[path = "windows/tray.rs"]
mod tray;
mod ui;
mod window_state;
mod attachment_cache;
mod contacts;
mod contacts_eds;
#[cfg(feature = "rustpush")]
mod contacts_icloud;
mod contacts_vdir;
mod vcard;
mod demo;
mod export;
mod video;
mod voice;
mod speech;

#[cfg(feature = "rustpush")]
mod api;

#[cfg(feature = "rustpush")]
mod sync;

#[cfg(feature = "rustpush")]
mod facetime;

// The Mac-hardware protobuf, compiled by build.rs into OUT_DIR. Referenced as
// `crate::bbhwinfo` by the vendored api subset.
#[cfg(feature = "rustpush")]
pub mod bbhwinfo {
    include!(concat!(env!("OUT_DIR"), "/bbhwinfo.rs"));
}

use std::sync::Arc;

use adw::prelude::*;

use power::PowerMonitor;
use protocol::Backend;

const APP_ID: &str = "io.github.shotnine.Bubbles";

/// When the process started, so startup phases can log how long they took to
/// reach (timings only, never content).
static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Milliseconds since the process started.
pub fn since_start_ms() -> u128 {
    STARTED.get().map(|t| t.elapsed().as_millis()).unwrap_or(0)
}

fn main() -> glib::ExitCode {
    restart::remember_program();
    STARTED.get_or_init(std::time::Instant::now);
    // rustls 0.23 won't auto-pick a crypto provider when more than one is linked.
    // reqwest's rustls-tls pulls aws-lc-rs; our IMD fetch (ureq) pulls ring. Select
    // one explicitly before any TLS happens (session restore, Apple calls, IMD fetch).
    
    let _ = rustls::crypto::ring::default_provider().install_default();
    // NAC self-test: set NAC_SELFTEST=<path-to-base64-blob> (plus OPEN_ABSINTHE_IMD)
    // to generate validation data once from the command line and exit, skipping the
    // GUI and any Apple ID login. Lets you verify the emulator / a hardware identity.
    #[cfg(feature = "rustpush")]
    if let Ok(path) = std::env::var("NAC_SELFTEST") {
        nac_selftest(&path);
        return glib::ExitCode::SUCCESS;
    }

    // PUSH_IMPORT=<OpenBubbles data folder> copies its push activation here
    // and exits. OpenBubbles' own files are only read.
    #[cfg(feature = "rustpush")]
    if let Ok(from) = std::env::var("PUSH_IMPORT") {
        let to = glib::user_data_dir().join("bubbles");
        std::fs::create_dir_all(&to).expect("create data dir");
        match api::import_push(std::path::Path::new(&from), &to) {
            Ok(()) => println!("Push activation imported; its key matches its certificate."),
            Err(e) => {
                eprintln!("Import failed, nothing was changed: {e:#}");
                std::process::exit(1);
            }
        }
        return glib::ExitCode::SUCCESS;
    }

    // Push-activation self-test: ALBERT_SELFTEST=<path-to-base64-blob> makes one
    // activation request with a throwaway keystore and exits.
    #[cfg(feature = "rustpush")]
    if let Ok(path) = std::env::var("ALBERT_SELFTEST") {
        let decoded = glib::base64_decode(std::fs::read_to_string(&path).expect("read blob").trim());
        let inner = decoded.strip_prefix(b"OABS").map_or(&decoded[..], |d| &d[1..]).to_vec();
        let dir = std::env::temp_dir().join(format!("albert-selftest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        api::do_first_time_init(dir.to_string_lossy().into_owned());
        let result = api::config_from_encoded(inner)
            .map_err(|e| e.to_string())
            .and_then(|c| runtime::runtime().block_on(api::test_activation(&c)).map_err(|e| e.to_string()));
        log::logger().flush();
        std::thread::sleep(std::time::Duration::from_secs(2));
        println!("ALBERT {result:?} (log in {})", dir.display());
        return glib::ExitCode::SUCCESS;
    }

    // BUBBLES_PARTS=file writes down what the package lacks, and exits.
    #[cfg(windows)]
    if let Some(to) = std::env::var_os("BUBBLES_PARTS") {
        let missing = video::missing_parts();
        let _ = std::fs::write(to, missing.join(" "));
        return if missing.is_empty() { glib::ExitCode::SUCCESS } else { glib::ExitCode::FAILURE };
    }
    #[cfg(windows)]
    windows::prepare(APP_ID);

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .build();
    // ./tweak runs beside the real one, and quits with its window.
    let tweaking = std::env::var_os("BUBBLES_CSS").is_some();
    if tweaking {
        app.set_flags(gtk::gio::ApplicationFlags::NON_UNIQUE);
    }

    app.connect_activate(move |app| {
        if let Some(existing) = app.windows().into_iter().next() {
            existing.present();
            return;
        }
        // BUBBLES_AVTEST=1 opens only the camera and sound test; "fake" uses
        // generated picture and sound instead of the real devices.
        if let Ok(kind) = std::env::var("BUBBLES_AVTEST") {
            ui::av_test::open(Some(app.upcast_ref()), None, kind.starts_with("fake"));
            return;
        }
        // App-scoped PowerMonitor: created once so D-Bus logind subscription
        // lives for the process lifetime, not per-view. Threaded through to
        // enter_messaging for wake callbacks (sync, APS refresh, re-subscribe).
        let monitor = Arc::new(PowerMonitor::new());
        #[cfg(target_os = "linux")]
        crate::power::spawn_dbus_power_monitor(Arc::clone(&monitor));
        #[cfg(windows)]
        crate::windows::notice_resume(Arc::clone(&monitor));

        let window = if std::env::var_os("BUBBLES_DEMO").is_some() {
            demo::build_demo_window(app, monitor)
        } else {
            setup::view::build_window(app, make_backend(), make_store(), monitor)
        };
        // BUBBLES_HIDDEN=1 (used by the login autostart entry) starts in the tray
        // with no window. Without a tray the window is shown as usual.
        let hidden = std::env::var_os("BUBBLES_HIDDEN").is_some();
        if !hidden {
            window.present();
        }
        if !tweaking && !tray::install(app, &window, hidden) && hidden {
            window.present();
        }
    });

    let code = app.run();
    restart::if_requested();
    code
}

/// Generate validation data once from a hardware blob and print it, then exit.
/// Exercises the full native NAC path — cert fetch, `nacInit`, Apple's
/// `initializeValidation` round-trip, key establishment, and `nacSign` — with no
/// GUI and no Apple ID login. Set `OPEN_ABSINTHE_IMD` so the emulator can find
/// `IMDAppleServices`. `NAC_SELFTEST` is a path to a file containing the base64
/// hardware blob (the same string you'd paste into "Local Mac Hardware").
#[cfg(feature = "rustpush")]
fn nac_selftest(blob_path: &str) {
    let raw = match std::fs::read_to_string(blob_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("NAC selftest: cannot read {blob_path}: {e}");
            std::process::exit(2);
        }
    };
    let decoded = glib::base64_decode(raw.trim());
    // Strip the OABS magic (4) + flag (1) if present, same as the sign-in path.
    let inner = if decoded.len() > 5 && decoded.starts_with(b"OABS") {
        decoded[5..].to_vec()
    } else {
        decoded.to_vec()
    };
    let config = match api::config_from_encoded(inner) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("NAC selftest: failed to decode hardware blob: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("NAC selftest: decoded identity; requesting validation data from Apple...");
    match runtime::runtime().block_on(config.generate_validation_data()) {
        Ok(data) => {
            println!("NAC OK: {} bytes of validation data", data.len());
            println!("{}", glib::base64_encode(&data));
        }
        Err(e) => {
            eprintln!("NAC FAILED: {e}");
            std::process::exit(1);
        }
    }
}

/// Open (creating if needed) the message store under the app data dir.
fn make_store() -> store::Store {
    let dir = glib::user_data_dir().join("bubbles");
    std::fs::create_dir_all(&dir).ok();
    let path = dir.join("messages.db");
    runtime::runtime()
        .block_on(store::Store::open(path))
        .expect("failed to open message store")
}

/// Real backend: initialises the rustpush state dir + logger, then hands the
/// onboarding flow a live `RustpushBackend`.
#[cfg(feature = "rustpush")]
fn make_backend() -> Arc<dyn Backend> {
    let dir = glib::user_data_dir().join("bubbles");
    std::fs::create_dir_all(&dir).ok();
    let path = dir.to_string_lossy().into_owned();
    api::do_first_time_init(path.clone());
    Arc::new(protocol::rustpush_backend::RustpushBackend::new(path))
}

/// Default backend: canned values so the flow is click-through-able without
/// rustpush linked.
#[cfg(not(feature = "rustpush"))]
fn make_backend() -> Arc<dyn Backend> {
    Arc::new(protocol::stub::StubBackend::default())
}
