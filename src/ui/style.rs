//! Loads the stylesheet and keeps its colours in step with light and dark.

const LIGHT: &str = "
@define-color accent_bg_color #007aff;
@define-color accent_color #007aff;
@define-color window_bg_color #ffffff;
@define-color view_bg_color #ffffff;
@define-color headerbar_bg_color #ffffff;
@define-color sidebar_bg_color #ffffff;
:root {
  --im-page: #ffffff; --im-text: #000000; --im-dim: #8a8a8e; --im-blue: #007aff;
  --im-in: #e9e9eb; --im-hairline: rgba(60,60,67,0.18); --im-selected: rgba(0,0,0,0.07);
  --im-glass: rgba(255,255,255,0.62); --im-glass-hover: rgba(240,240,244,0.8);
  --im-shine: rgba(255,255,255,0.7); --im-edge: rgba(0,0,0,0.08); --im-shadow: rgba(0,0,0,0.12);
}";

const DARK: &str = "
@define-color accent_bg_color #0a84ff;
@define-color accent_color #409cff;
@define-color window_bg_color #000000;
@define-color view_bg_color #000000;
@define-color headerbar_bg_color #000000;
@define-color sidebar_bg_color #000000;
:root {
  --im-page: #000000; --im-text: #ffffff; --im-dim: #8d8d93; --im-blue: #0a84ff;
  --im-in: #26262a; --im-hairline: rgba(120,120,128,0.32); --im-selected: rgba(120,120,128,0.3);
  --im-glass: rgba(44,44,48,0.58); --im-glass-hover: rgba(72,72,78,0.7);
  --im-shine: rgba(255,255,255,0.10); --im-edge: rgba(255,255,255,0.13); --im-shadow: rgba(0,0,0,0.45);
}";

pub(super) fn install(display: &gtk::gdk::Display) {
    let colors = gtk::CssProvider::new();
    let style = adw::StyleManager::for_display(display);
    let load = {
        let colors = colors.clone();
        move |style: &adw::StyleManager| colors.load_from_string(if style.is_dark() { DARK } else { LIGHT })
    };
    load(&style);
    style.connect_dark_notify(load);
    let look = gtk::CssProvider::new();
    look.load_from_string(include_str!("style.css"));
    // While working on the looks: ./tweak shows a changed style.css at once.
    if let Some(path) = std::env::var_os("BUBBLES_CSS") {
        use gtk::prelude::{FileExt, FileMonitorExt};
        let file = gtk::gio::File::for_path(path);
        if let Ok(watch) = file.monitor_file(gtk::gio::FileMonitorFlags::WATCH_MOVES, gtk::gio::Cancellable::NONE) {
            let look = look.clone();
            watch.connect_changed(move |_, _, _, _| look.load_from_file(&file));
            // For as long as the app runs.
            std::mem::forget(watch);
        }
    }
    // Over the basic rules, which are at APPLICATION.
    let priority = gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1;
    gtk::style_context_add_provider_for_display(display, &colors, priority);
    gtk::style_context_add_provider_for_display(display, &look, priority);
    super::looks::install(display);
}
