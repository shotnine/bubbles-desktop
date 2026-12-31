//! System-tray (StatusNotifierItem) integration.
//!
//! Puts the app icon in the desktop's tray / top bar via the freedesktop
//! StatusNotifierItem spec — what GNOME's "AppIndicator / KStatusNotifierItem
//! Support" extension renders. Left-click (or the "Open" menu entry) raises the
//! window; a red dot is overlaid on the icon while any chat has an outstanding
//! notification. Closing the window hides it to the tray instead of quitting.
//!
//! Built on the pure-Rust `ksni` crate — no C `libappindicator`, no GTK3.
//!
//! Wiring (already done in `main.rs` / `ui/mod.rs`):
//!   * `tray::install(&app, &window)` once, right after the window is built.
//!   * `tray::set_unread(bool)` whenever the notification state changes.
//!
//! If the desktop has no StatusNotifier host, everything here no-ops cleanly.

use std::sync::OnceLock;

use adw::prelude::*;
use gtk::gdk_pixbuf::PixbufLoader;
use ksni::blocking::TrayMethods;

/// The tray icon, embedded at compile time so the tray renders identically in
/// dev, system installs, and Flatpak with no runtime icon-theme lookup (the
/// shell can't resolve a sandboxed theme path, so we hand it raw pixels).
///
/// This is a dedicated copy kept outside the hicolor theme: the dock/launcher
/// icon is intentionally smaller (see `assets/icons/.../io.github.shotnine.Bubbles.svg`
/// for the padded variant) so it doesn't visually dominate, but the tray needs
/// to stay at full visual weight — the system tray scales icons down to ~16-22px
/// and a padded 80% icon would render as a tiny dot of blue.
const ICON_PNG: &[u8] = include_bytes!("../assets/tray-icon.png");

/// Live handle to the running tray; `set_unread` pushes state through it.
static TRAY: OnceLock<ksni::blocking::Handle<ObTray>> = OnceLock::new();

enum TrayEvent {
    Activate,
    Restart,
    Quit,
}

struct ObTray {
    icon: Vec<ksni::Icon>,
    icon_badged: Vec<ksni::Icon>,
    unread: bool,
    /// The picture of the hop to show right now, if one is under way.
    frame: Option<usize>,
    hop: Vec<ksni::Icon>,
    tx: async_channel::Sender<TrayEvent>,
}

impl ksni::Tray for ObTray {
    fn id(&self) -> String {
        "io.github.shotnine.Bubbles".into()
    }

    fn title(&self) -> String {
        "Bubbles".into()
    }

    /// Swap the whole icon to a pre-badged variant when unread — more reliable
    /// across tray hosts than `overlay_icon_pixmap`, which some ignore.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        if let Some(icon) = self.frame.and_then(|i| self.hop.get(i)) {
            vec![icon.clone()]
        } else if self.unread {
            self.icon_badged.clone()
        } else {
            self.icon.clone()
        }
    }

    /// Left-click. `MENU_ON_ACTIVATE` stays at its default `false`, so this
    /// fires instead of opening the menu.
    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send_blocking(TrayEvent::Activate);
    }

    /// Right-click menu — also covers hosts that route left-click to the menu.
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: "Open Bubbles".into(),
                activate: Box::new(|t: &mut ObTray| {
                    let _ = t.tx.send_blocking(TrayEvent::Activate);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Restart".into(),
                activate: Box::new(|t: &mut ObTray| {
                    let _ = t.tx.send_blocking(TrayEvent::Restart);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|t: &mut ObTray| {
                    let _ = t.tx.send_blocking(TrayEvent::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Toggle the unread/notification dot on the tray icon. No-op if the tray
/// failed to start or the desktop has no StatusNotifier host.
pub fn set_unread(on: bool) {
    if let Some(handle) = TRAY.get() {
        handle.update(move |t: &mut ObTray| t.unread = on);
    }
}

/// A new message: the icon hops and wiggles for a moment. Not when animations
/// are off in the system's settings.
pub fn hop() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LATEST: AtomicU64 = AtomicU64::new(0);
    let Some(handle) = TRAY.get() else { return };
    if !gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations()) {
        return;
    }
    let mine = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    let handle = handle.clone();
    std::thread::spawn(move || {
        for frame in (0..FRAMES).map(Some).chain([None]) {
            // Another message came: its own hop takes over.
            if LATEST.load(Ordering::Relaxed) != mine {
                return;
            }
            handle.update(move |t: &mut ObTray| t.frame = frame);
            std::thread::sleep(FRAME_TIME);
        }
    });
}

const FRAMES: usize = 36;
const FRAME_TIME: std::time::Duration = std::time::Duration::from_millis(60);

/// Three hops, each lower than the last, tilting left and right, with the
/// unread dot on.
fn hop_frames() -> Vec<ksni::Icon> {
    let Some((w, h, mut icon)) = load_rgba(ICON_PNG) else { return vec![] };
    stamp_dot(w, h, &mut icon);
    const SIZE: i32 = 64;
    (0..FRAMES)
        .map(|i| {
            let t = i as f32 / FRAMES as f32 * 3.0;
            let strength = 1.0 - t / 3.0;
            let up = (t.fract() * std::f32::consts::PI).sin() * strength;
            let tilt = (t * std::f32::consts::TAU).sin() * 0.32 * strength;
            // Smaller while moving, so that it stays inside its square.
            // How far the tilted rounded square reaches from its middle.
            let reach = 0.28 * (tilt.cos() + tilt.sin().abs()) + 0.22;
            let scale = (1.0 - 0.36 * up - 0.06 * strength).min((0.49 - up * 0.16) / reach);
            rgba_to_icon(SIZE, SIZE, &moved(w, h, &icon, SIZE, scale, tilt, up * 0.16))
        })
        .collect()
}

/// The picture scaled, turned (radians) and raised (as a share of its height),
/// on a transparent square of `size`.
fn moved(w: i32, h: i32, rgba: &[u8], size: i32, scale: f32, turn: f32, raise: f32) -> Vec<u8> {
    let (sin, cos) = turn.sin_cos();
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // Four looks per pixel keep the edges smooth.
            let mut sum = [0f32; 4];
            for (ox, oy) in [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)] {
                let px = (x as f32 + ox) / size as f32 - 0.5;
                let py = (y as f32 + oy) / size as f32 - 0.5 + raise;
                let sx = ((px * cos + py * sin) / scale + 0.5) * w as f32;
                let sy = ((py * cos - px * sin) / scale + 0.5) * h as f32;
                if sx >= 0.0 && sy >= 0.0 && (sx as i32) < w && (sy as i32) < h {
                    let at = ((sy as i32 * w + sx as i32) * 4) as usize;
                    let alpha = f32::from(rgba[at + 3]);
                    for c in 0..3 {
                        sum[c] += f32::from(rgba[at + c]) * alpha;
                    }
                    sum[3] += alpha;
                }
            }
            for c in 0..3 {
                out.push(if sum[3] > 0.0 { (sum[c] / sum[3]) as u8 } else { 0 });
            }
            out.push((sum[3] / 4.0) as u8);
        }
    }
    out
}

/// Start the tray and wire it to `window`: close-to-tray, left-click / "Open"
/// to raise + focus, "Quit" to exit. Call once after the main window is built.
///
/// `wait_for_host`: at login the panel may not be up yet; keep the tray item and
/// let it appear when the panel does, instead of giving up. Returns whether the
/// tray is running.
pub fn install(app: &adw::Application, window: &adw::ApplicationWindow, wait_for_host: bool) -> bool {
    let (base, badged) = match load_icons() {
        Some(icons) => icons,
        None => {
            log::warn!("tray: could not decode app icon; tray disabled");
            return false;
        }
    };

    let (tx, rx) = async_channel::unbounded::<TrayEvent>();
    let tray = ObTray {
        icon: base,
        icon_badged: badged,
        unread: false,
        frame: None,
        hop: hop_frames(),
        tx,
    };

    // Flatpak (and other sandboxes) can't own the spec's well-known bus name.
    let sandboxed = std::path::Path::new("/.flatpak-info").exists();
    let spawned = tray
        .disable_dbus_name(sandboxed)
        .assume_sni_available(wait_for_host)
        .spawn();
    let handle = match spawned {
        Ok(h) => h,
        Err(e) => {
            log::warn!("tray: StatusNotifier host unavailable: {e}");
            return false;
        }
    };
    let _ = TRAY.set(handle);

    // Closing the window hides it to the tray instead of quitting.
    window.connect_close_request(|w| {
        w.set_visible(false);
        glib::Propagation::Stop
    });

    // Keep the application alive while it lives only in the tray (otherwise GTK
    // quits after the last visible window closes).
    let hold = app.hold();
    let app = app.clone();
    let win: gtk::Window = window.clone().upcast();
    glib::spawn_future_local(async move {
        let _hold = hold; // released (letting the app exit) only when the loop ends
        while let Ok(event) = rx.recv().await {
            match event {
                TrayEvent::Activate => {
                    win.set_visible(true);
                    win.present();
                }
                TrayEvent::Restart => crate::restart::request(&app),
                TrayEvent::Quit => app.quit(),
            }
        }
    });
    true
}

/// Decode the embedded PNG into (base, badged) ARGB32 pixmaps.
fn load_icons() -> Option<(Vec<ksni::Icon>, Vec<ksni::Icon>)> {
    let (w, h, rgba) = load_rgba(ICON_PNG)?;
    let base = rgba_to_icon(w, h, &rgba);
    let mut badged = rgba.clone();
    stamp_dot(w, h, &mut badged);
    Some((vec![base], vec![rgba_to_icon(w, h, &badged)]))
}

/// Load a PNG into tightly-packed RGBA via gdk-pixbuf (no extra image dep).
fn load_rgba(png: &[u8]) -> Option<(i32, i32, Vec<u8>)> {
    let loader = PixbufLoader::new();
    loader.write(png).ok()?;
    loader.close().ok()?;
    let pb = loader.pixbuf()?;

    let (w, h) = (pb.width(), pb.height());
    let nch = pb.n_channels() as usize; // 3 (RGB) or 4 (RGBA)
    let stride = pb.rowstride() as usize;
    let bytes = pb.read_pixel_bytes();
    let src = bytes.as_ref();

    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        let row = &src[y * stride..y * stride + w as usize * nch];
        for px in row.chunks_exact(nch) {
            rgba.push(px[0]);
            rgba.push(px[1]);
            rgba.push(px[2]);
            rgba.push(if nch == 4 { px[3] } else { 0xff });
        }
    }
    Some((w, h, rgba))
}

/// RGBA (straight alpha) -> ksni `Icon` ARGB32 (network byte order: A,R,G,B).
fn rgba_to_icon(w: i32, h: i32, rgba: &[u8]) -> ksni::Icon {
    let mut data = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        data.push(px[3]);
        data.push(px[0]);
        data.push(px[1]);
        data.push(px[2]);
    }
    ksni::Icon {
        width: w,
        height: h,
        data,
    }
}

/// Stamp a white-ringed red dot into the bottom-right corner (in place, RGBA).
fn stamp_dot(w: i32, h: i32, rgba: &mut [u8]) {
    let radius = (w.min(h) as f32 * 0.18) as i32;
    let margin = w.min(h) / 32;
    let cx = w - radius - margin;
    let cy = h - radius - margin;
    let ring = radius as f32 + 1.5;
    for y in (cy - radius - 2).max(0)..(cy + radius + 2).min(h) {
        for x in (cx - radius - 2).max(0)..(cx + radius + 2).min(w) {
            let dx = (x - cx) as f32;
            let dy = (y - cy) as f32;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * w + x) * 4) as usize;
            if dist <= radius as f32 {
                rgba[idx] = 0xff; // R
                rgba[idx + 1] = 0x3b; // G
                rgba[idx + 2] = 0x30; // B
                rgba[idx + 3] = 0xff; // A
            } else if dist <= ring {
                rgba[idx] = 0xff;
                rgba[idx + 1] = 0xff;
                rgba[idx + 2] = 0xff;
                rgba[idx + 3] = 0xff;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hop_moves_stays_inside_and_ends_at_rest() {
        let frames = hop_frames();
        assert_eq!(frames.len(), FRAMES);
        // BUBBLES_HOP=file.rgba: the frames in a row, to look at.
        if let Ok(path) = std::env::var("BUBBLES_HOP") {
            let argb: Vec<u8> = frames.iter().flat_map(|f| f.data.clone()).collect();
            std::fs::write(path, argb).unwrap();
        }
        for f in &frames {
            // Nothing solid at the border: the icon isn't cut off.
            let solid = |x: i32, y: i32| f.data[((y * f.width + x) * 4) as usize] > 200;
            let top_or_sides = (0..f.width).filter(|i| solid(*i, 0) || solid(0, *i) || solid(f.width - 1, *i)).count();
            assert_eq!(top_or_sides, 0);
        }
        assert!(frames.windows(2).all(|w| w[0].data != w[1].data));
    }
}
