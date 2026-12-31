//! The icon in the taskbar's corner.

use std::cell::RefCell;

use adw::prelude::*;
use gtk::gdk_pixbuf::PixbufLoader;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const ICON_PNG: &[u8] = include_bytes!("../../assets/tray-icon.png");

struct Tray {
    icon: TrayIcon,
    plain: Icon,
    badged: Icon,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

enum Event {
    Open,
    Restart,
    Quit,
}

/// Closing the window leaves Bubbles running here. `false` if there is no icon.
pub fn install(app: &adw::Application, window: &adw::ApplicationWindow, _wait_for_host: bool) -> bool {
    let (tx, rx) = async_channel::unbounded();
    let tray = match build(tx) {
        Ok(tray) => tray,
        Err(e) => {
            log::warn!("tray: there is none: {e}");
            return false;
        }
    };
    TRAY.set(Some(tray));
    window.connect_close_request(|w| {
        w.set_visible(false);
        glib::Propagation::Stop
    });
    // It goes on without a window.
    let hold = app.hold();
    // An icon that isn't taken away stays there until the mouse is over it.
    app.connect_shutdown(|_| drop(TRAY.take()));
    let (app, window) = (app.clone(), window.clone());
    glib::spawn_future_local(async move {
        let _hold = hold;
        while let Ok(event) = rx.recv().await {
            match event {
                Event::Open => {
                    window.set_visible(true);
                    window.present();
                }
                Event::Restart => crate::restart::request(&app),
                Event::Quit => app.quit(),
            }
        }
    });
    true
}

fn build(tx: async_channel::Sender<Event>) -> anyhow::Result<Tray> {
    let (plain, badged) = icons()?;
    let menu = Menu::new();
    let items = ["Open Bubbles", "Restart", "Quit"].map(|name| MenuItem::with_id(name, name, true, None));
    for item in &items {
        menu.append(item)?;
    }
    let clicks = tx.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let _ = clicks.send_blocking(match event.id().as_ref() {
            "Quit" => Event::Quit,
            "Restart" => Event::Restart,
            _ => Event::Open,
        });
    }));
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
            let _ = tx.send_blocking(Event::Open);
        }
    }));
    let icon = TrayIconBuilder::new()
        .with_tooltip("Bubbles")
        .with_icon(plain.clone())
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;
    Ok(Tray { icon, plain, badged })
}

fn icons() -> anyhow::Result<(Icon, Icon)> {
    let loader = PixbufLoader::new();
    loader.write(ICON_PNG)?;
    loader.close()?;
    let picture = loader.pixbuf().ok_or_else(|| anyhow::anyhow!("no picture"))?;
    let small = picture.scale_simple(32, 32, gtk::gdk_pixbuf::InterpType::Bilinear).unwrap_or(picture);
    let small = if small.has_alpha() { small } else { small.add_alpha(false, 0, 0, 0)? };
    let (w, h, stride) = (small.width() as usize, small.height() as usize, small.rowstride() as usize);
    let bytes = small.read_pixel_bytes();
    let mut rgba: Vec<u8> = (0..h).flat_map(|y| bytes[y * stride..y * stride + w * 4].to_vec()).collect();
    let plain = Icon::from_rgba(rgba.clone(), w as u32, h as u32)?;
    // A red dot in the corner.
    for (i, pixel) in rgba.chunks_exact_mut(4).enumerate() {
        let (x, y) = ((i % w) as f32 - (w as f32 - 7.0), (i / w) as f32 - (h as f32 - 7.0));
        if x.hypot(y) <= 6.0 {
            pixel.copy_from_slice(&[0xff, 0x3b, 0x30, 0xff]);
        }
    }
    Ok((plain, Icon::from_rgba(rgba, w as u32, h as u32)?))
}

pub fn set_unread(on: bool) {
    TRAY.with_borrow(|tray| {
        if let Some(tray) = tray {
            let _ = tray.icon.set_icon(Some(if on { &tray.badged } else { &tray.plain }.clone()));
        }
    });
}

/// Only the Linux icon hops.
pub fn hop() {}
