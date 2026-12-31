//! The user's own bubble colours and chat backgrounds, kept in `looks.ini`.

use super::*;
use gtk::gdk;
use std::path::{Path, PathBuf};

/// Which bubbles a colour is for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Side {
    Mine,
    MineSms,
    Theirs,
}

impl Side {
    const ALL: [Side; 3] = [Side::Mine, Side::MineSms, Side::Theirs];

    fn key(self) -> &'static str {
        match self {
            Side::Mine => "mine",
            Side::MineSms => "mine-sms",
            Side::Theirs => "theirs",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Side::Mine => "Your Bubbles",
            Side::MineSms => "Your Text Message Bubbles",
            Side::Theirs => "Other People's Bubbles",
        }
    }

    /// Without a choice.
    fn usual(self, dark: bool) -> Rgb {
        match self {
            Side::Mine => (0x0a, 0x7c, 0xff),
            Side::MineSms => (0x2b, 0xb8, 0x4c),
            Side::Theirs if dark => (0x26, 0x26, 0x2a),
            Side::Theirs => (0xe9, 0xe9, 0xeb),
        }
    }
}

type Rgb = (u8, u8, u8);

fn hex((r, g, b): Rgb) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn from_hex(text: &str) -> Option<Rgb> {
    let digits = text.strip_prefix('#').filter(|d| d.len() == 6 && d.is_ascii())?;
    let part = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).ok();
    Some((part(0)?, part(2)?, part(4)?))
}

fn rgba((r, g, b): Rgb) -> gdk::RGBA {
    gdk::RGBA::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0)
}

fn rgb(c: &gdk::RGBA) -> Rgb {
    let part = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    (part(c.red()), part(c.green()), part(c.blue()))
}

/// Black or white, whichever is easier to read on `c`. White gets a head
/// start, as on the phone's blue and green.
fn text_on((r, g, b): Rgb) -> &'static str {
    let light = |v: u8| {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let bright = 0.2126 * light(r) + 0.7152 * light(g) + 0.0722 * light(b);
    if bright > 0.42 { "#000000" } else { "#ffffff" }
}

/// What is behind the messages.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Background {
    Plain,
    /// From top to bottom; twice the same is one colour.
    Colors(Rgb, Rgb),
    /// A file in [`photos`].
    Photo(String),
}

impl Background {
    fn to_text(&self) -> String {
        match self {
            Background::Plain => "plain".into(),
            Background::Colors(a, b) => format!("colors {} {}", hex(*a), hex(*b)),
            Background::Photo(name) => format!("photo {name}"),
        }
    }

    fn from_text(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.split(' ').collect();
        match parts.as_slice() {
            ["plain"] => Some(Background::Plain),
            ["colors", a, b] => Some(Background::Colors(from_hex(a)?, from_hex(b)?)),
            // Only a name of ours, never a way out of the folder.
            ["photo", name] if !name.contains('/') && name.ends_with(".png") => Some(Background::Photo((*name).into())),
            _ => None,
        }
    }
}

const GRADIENTS: [(&str, Rgb, Rgb); 8] = [
    ("Sky", (0x4f, 0xac, 0xfe), (0x1b, 0x4f, 0xa8)),
    ("Dusk", (0x6a, 0x3f, 0xb5), (0xf0, 0x7b, 0x6b)),
    ("Forest", (0x3c, 0x8d, 0x5a), (0x12, 0x3b, 0x33)),
    ("Ocean", (0x1f, 0xa2, 0xa6), (0x15, 0x3b, 0x6d)),
    ("Rose", (0xf5, 0x9f, 0xb9), (0xb0, 0x3f, 0x78)),
    ("Sand", (0xe8, 0xc9, 0x93), (0xb0, 0x76, 0x4a)),
    ("Night", (0x2a, 0x2d, 0x55), (0x0b, 0x0c, 0x1c)),
    ("Slate", (0x7a, 0x86, 0x94), (0x37, 0x3f, 0x4a)),
];

fn folder() -> PathBuf {
    glib::user_data_dir().join("bubbles")
}

fn photos() -> PathBuf {
    folder().join("backgrounds")
}

const COLORS: &str = "Bubbles";
const BACKGROUNDS: &str = "Backgrounds";
/// The background of chats without one of their own.
const EVERYWHERE: &str = "all";

/// The choices, as they are in the file.
struct Looks {
    file: glib::KeyFile,
    path: PathBuf,
}

impl Looks {
    fn load() -> Self {
        Self::at(folder().join("looks.ini"))
    }

    fn at(path: PathBuf) -> Self {
        let file = glib::KeyFile::new();
        if let Err(e) = file.load_from_file(&path, glib::KeyFileFlags::NONE) {
            if path.exists() {
                log::warn!("looks.ini can't be read: {e}");
            }
        }
        Self { file, path }
    }

    fn get(&self, group: &str, key: &str) -> Option<String> {
        self.file.string(group, key).ok().map(Into::into)
    }

    fn set(&self, group: &str, key: &str, value: Option<&str>) {
        match value {
            Some(value) => self.file.set_string(group, key, value),
            None => {
                let _ = self.file.remove_key(group, key);
            }
        }
        if let Err(e) = self.file.save_to_file(&self.path) {
            log::warn!("looks.ini can't be saved: {e}");
        }
    }

    fn color(&self, side: Side) -> Option<Rgb> {
        self.get(COLORS, side.key()).and_then(|c| from_hex(&c))
    }

    /// A chat goes by a digest of its key, which has phone numbers in it.
    fn place(chat: Option<&str>) -> String {
        let digest = |key: &str| glib::compute_checksum_for_string(glib::ChecksumType::Sha256, key);
        chat.map_or(EVERYWHERE.into(), |key| digest(key).map(String::from).unwrap_or_default())
    }

    /// The choice for just this chat, or for all.
    fn chosen(&self, chat: Option<&str>) -> Option<Background> {
        self.get(BACKGROUNDS, &Self::place(chat)).and_then(|b| Background::from_text(&b))
    }

    /// What a chat shows.
    fn background(&self, chat: &str) -> Background {
        self.chosen(Some(chat)).or_else(|| self.chosen(None)).unwrap_or(Background::Plain)
    }

    fn choose(&self, chat: Option<&str>, background: Option<&Background>) {
        self.set(BACKGROUNDS, &Self::place(chat), background.map(Background::to_text).as_deref());
        self.tidy(&photos());
    }

    /// Remove our copies of photos that no chat shows any more.
    fn tidy(&self, dir: &Path) {
        let keys = self.file.keys(BACKGROUNDS).map(|k| k.iter().map(|k| k.to_string()).collect::<Vec<_>>()).unwrap_or_default();
        let used: HashSet<String> = keys
            .iter()
            .filter_map(|k| match Background::from_text(&self.get(BACKGROUNDS, k)?)? {
                Background::Photo(name) => Some(name),
                _ => None,
            })
            .collect();
        for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if file.file_name().to_str().is_some_and(|n| n.ends_with(".png") && !used.contains(n)) {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
}

/// Copy a photo into `dir`, no larger than a screen needs.
fn import(from: &Path, dir: &Path) -> anyhow::Result<String> {
    let photo = crate::image::decode_image_rgba(from, Some(2560)).map_err(|e| anyhow::anyhow!("{e}"))?;
    std::fs::create_dir_all(dir)?;
    let name = format!("{}.png", glib::uuid_string_random());
    crate::image::save_png(&photo, &dir.join(&name)).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(name)
}

/// The rules for the colours that were chosen.
fn rules(color: impl Fn(Side) -> Option<Rgb>) -> String {
    let mut css = String::new();
    for side in Side::ALL {
        let Some(c) = color(side) else { continue };
        let (base, text) = (hex(c), text_on(c));
        // A little lighter at the top, like the usual ones.
        let up = |v: u8| v + ((255 - u16::from(v)) / 8) as u8;
        let top = hex((up(c.0), up(c.1), up(c.2)));
        let bubble = |at: &str| {
            format!("{at} {{ background-image: linear-gradient(to bottom, {top}, {base}); background-color: {base}; color: {text}; }}\n")
        };
        match side {
            Side::Mine => {
                css += &bubble(".bubble-out");
                css += &format!(".reaction-chip-self {{ background-color: {base}; }}\n");
                css += &format!("button.send, box.glass > button.send {{ background-color: {base}; color: {text}; }}\n");
            }
            Side::MineSms => {
                css += &bubble(".sms .bubble-out");
                css += &format!(".sms button.send, .sms box.glass > button.send {{ background-color: {base}; color: {text}; }}\n");
            }
            Side::Theirs => {
                css += &format!(".bubble-in {{ background-color: {base}; color: {text}; }}\n.bubble-in link {{ color: inherit; }}\n");
            }
        }
    }
    // Text messages stay green unless told otherwise.
    if color(Side::Mine).is_some() && color(Side::MineSms).is_none() {
        css += ".sms .bubble-out { background-image: linear-gradient(to bottom, #4cd964, #2bb84c); background-color: #2bb84c; color: #ffffff; }\n";
        css += ".sms button.send, .sms box.glass > button.send { background-color: #2bb84c; color: #ffffff; }\n";
    }
    css
}

thread_local! {
    static SHEET: gtk::CssProvider = gtk::CssProvider::new();
    /// Photos shown lately.
    static TEXTURES: RefCell<Vec<(String, gdk::Texture)>> = RefCell::default();
}

/// Put the chosen colours to use. Called at the start and after a change.
pub(super) fn apply_colors() {
    let looks = Looks::load();
    SHEET.with(|sheet| sheet.load_from_string(&rules(|side| looks.color(side))));
}

pub(super) fn install(display: &gdk::Display) {
    apply_colors();
    SHEET.with(|sheet| {
        // Over the usual look; see `style::install`.
        gtk::style_context_add_provider_for_display(display, sheet, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2);
    });
}

/// A gradient as a picture, one pixel wide.
fn gradient(a: Rgb, b: Rgb) -> gdk::Texture {
    const STEPS: usize = 256;
    let mix = |a: u8, b: u8, i: usize| ((usize::from(a) * (STEPS - 1 - i) + usize::from(b) * i) / (STEPS - 1)) as u8;
    let pixels: Vec<u8> = (0..STEPS).flat_map(|i| [mix(a.0, b.0, i), mix(a.1, b.1, i), mix(a.2, b.2, i), 255]).collect();
    gdk::MemoryTexture::new(1, STEPS as i32, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(pixels), 4).upcast()
}

/// Show `background` in `picture`; a photo as soon as it is read.
fn paint(picture: &gtk::Picture, background: &Background) {
    // What it is to show, in case that changes while a photo is read.
    picture.set_widget_name(&background.to_text());
    match background {
        Background::Plain => picture.set_paintable(gdk::Paintable::NONE),
        Background::Colors(a, b) => {
            picture.set_content_fit(gtk::ContentFit::Fill);
            picture.set_paintable(Some(&gradient(*a, *b)));
        }
        Background::Photo(name) => {
            picture.set_content_fit(gtk::ContentFit::Cover);
            if let Some(texture) = TEXTURES.with_borrow(|t| t.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone())) {
                return picture.set_paintable(Some(&texture));
            }
            picture.set_paintable(gdk::Paintable::NONE);
            let (path, name, want) = (photos().join(name), name.clone(), background.to_text());
            let picture = picture.downgrade();
            gtk_bridge::spawn(
                async move { tokio::task::spawn_blocking(move || gdk::Texture::from_filename(path)).await },
                move |read| match read {
                    Ok(Ok(texture)) => {
                        TEXTURES.with_borrow_mut(|t| {
                            t.retain(|(n, _)| *n != name);
                            t.insert(0, (name, texture.clone()));
                            t.truncate(4);
                        });
                        if let Some(picture) = picture.upgrade().filter(|p| p.widget_name() == want) {
                            picture.set_paintable(Some(&texture));
                        }
                    }
                    _ => log::warn!("a background photo can't be read"),
                },
            );
        }
    }
}

/// What the messages scroll over: `wall`, with `front` before it. Neither the
/// photo's size nor its shape has a say in the layout.
pub(super) fn behind(front: &impl IsA<gtk::Widget>) -> (gtk::Overlay, gtk::Picture) {
    let wall = gtk::Picture::builder().can_shrink(true).can_target(false).css_classes(["wall"]).build();
    let base = gtk::Overlay::builder().child(&gtk::Box::new(gtk::Orientation::Vertical, 0)).build();
    base.add_overlay(&wall);
    base.add_overlay(front);
    base.set_measure_overlay(front, true);
    (base, wall)
}

impl Ui {
    /// Show the open chat's background.
    pub(super) fn refresh_wall(&self) {
        let key = self.open_summary.borrow().as_ref().map(|c| c.key.clone());
        let background = key.map_or(Background::Plain, |key| Looks::load().background(&key));
        paint(&self.wall, &background);
        // Text that isn't in a bubble needs help to be read.
        let page = self.wall.ancestor(adw::ToolbarView::static_type());
        if let Some(page) = page {
            if background == Background::Plain {
                page.remove_css_class("on-wall");
            } else {
                page.add_css_class("on-wall");
            }
        }
    }

    /// The colours and the background, for Preferences.
    pub(super) fn looks_group(&self) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder().title("Colors and Background").build();
        let looks = Looks::load();
        for side in Side::ALL {
            let dark = adw::StyleManager::default().is_dark();
            let chosen = looks.color(side);
            let row = adw::ActionRow::builder().title(side.title()).build();
            let reset = gtk::Button::builder()
                .icon_name("edit-undo-symbolic")
                .tooltip_text("Back to the Usual Color")
                .valign(gtk::Align::Center)
                .visible(chosen.is_some())
                .css_classes(["flat", "circular"])
                .build();
            let dialog = gtk::ColorDialog::builder().title(side.title()).with_alpha(false).modal(true).build();
            let button = gtk::ColorDialogButton::builder()
                .dialog(&dialog)
                .rgba(&rgba(chosen.unwrap_or(side.usual(dark))))
                .valign(gtk::Align::Center)
                .build();
            // Set while the button only follows a reset.
            let quiet = Rc::new(Cell::new(false));
            let (r, q) = (reset.clone(), quiet.clone());
            button.connect_rgba_notify(move |b| {
                if !q.get() {
                    Looks::load().set(COLORS, side.key(), Some(&hex(rgb(&b.rgba()))));
                    r.set_visible(true);
                    apply_colors();
                }
            });
            let b = button.clone();
            reset.connect_clicked(move |reset| {
                Looks::load().set(COLORS, side.key(), None);
                quiet.set(true);
                b.set_rgba(&rgba(side.usual(dark)));
                quiet.set(false);
                reset.set_visible(false);
                apply_colors();
            });
            row.add_suffix(&reset);
            row.add_suffix(&button);
            group.add(&row);
        }
        group.add(&self.background_row(None, "Behind every chat that doesn't have its own"));
        group
    }

    /// Opens the backgrounds to choose from, for one chat (its key) or all.
    pub(super) fn background_row(&self, chat: Option<String>, about: &str) -> adw::ActionRow {
        let row = adw::ActionRow::builder().title("Chat Background").subtitle(about).activatable(true).build();
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ui = self.clone();
        row.connect_activated(move |row| ui.show_backgrounds(row, chat.clone()));
        row
    }

    fn show_backgrounds(&self, over: &impl IsA<gtk::Widget>, chat: Option<String>) {
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(true)
            .min_children_per_line(3)
            .max_children_per_line(4)
            .row_spacing(6)
            .column_spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .hexpand(true)
            .valign(gtk::Align::Start)
            .build();
        self.fill_backgrounds(&grid, chat.as_deref());
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        // Holds the keyboard while the tiles are replaced.
        let holder = gtk::Box::builder().orientation(gtk::Orientation::Vertical).focusable(true).build();
        holder.append(&grid);
        toolbar.set_content(Some(&scrolled(&holder)));
        adw::Dialog::builder()
            .title("Chat Background")
            .content_width(440)
            .content_height(560)
            .child(&toolbar)
            .build()
            .present(Some(over));
    }

    fn fill_backgrounds(&self, grid: &gtk::FlowBox, chat: Option<&str>) {
        while let Some(old) = grid.first_child() {
            grid.remove(&old);
        }
        let now = Looks::load().chosen(chat);
        let tile = |name: &str, shows: Option<&Background>, icon: Option<&str>, chosen: bool| {
            let picture = gtk::Picture::builder().can_shrink(true).build();
            if let Some(shows) = shows {
                paint(&picture, shows);
            }
            let size = gtk::Box::new(gtk::Orientation::Vertical, 0);
            size.set_size_request(84, 112);
            let face = gtk::Overlay::builder().child(&size).overflow(gtk::Overflow::Hidden).css_classes(["wall-tile"]).build();
            face.add_overlay(&picture);
            if let Some(icon) = if chosen { Some("object-select-symbolic") } else { icon } {
                face.add_overlay(
                    &gtk::Image::builder().icon_name(icon).pixel_size(24).halign(gtk::Align::Center).valign(gtk::Align::Center).build(),
                );
            }
            let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
            column.append(&face);
            column.append(&gtk::Label::builder().label(name).css_classes(["caption"]).build());
            let button = gtk::Button::builder().child(&column).css_classes(["flat"]).build();
            if chosen {
                button.add_css_class("chosen");
            }
            grid.append(&button);
            button
        };
        let choose = {
            let (ui, grid, chat) = (self.clone(), grid.downgrade(), chat.map(String::from));
            Rc::new(move |background: Option<Background>| {
                Looks::load().choose(chat.as_deref(), background.as_ref());
                ui.refresh_wall();
                // Not while the button that was clicked is still at work.
                let (ui, grid, chat) = (ui.clone(), grid.clone(), chat.clone());
                glib::idle_add_local_once(move || {
                    if let Some(grid) = grid.upgrade() {
                        if let Some(holder) = grid.parent() {
                            holder.grab_focus();
                        }
                        ui.fill_backgrounds(&grid, chat.as_deref());
                    }
                });
            })
        };

        if chat.is_some() {
            let same = tile("Same as Others", Looks::load().chosen(None).as_ref(), Some("edit-undo-symbolic"), now.is_none());
            let choose = choose.clone();
            same.connect_clicked(move |_| choose(None));
        }
        let plain = tile("None", None, None, now == Some(Background::Plain) || (chat.is_none() && now.is_none()));
        let (c, everywhere) = (choose.clone(), chat.is_none());
        plain.connect_clicked(move |_| c((!everywhere).then_some(Background::Plain)));

        let photo_now = now.as_ref().filter(|b| matches!(b, Background::Photo(_)));
        let photo = tile("Photo…", photo_now, Some("image-x-generic-symbolic"), photo_now.is_some());
        let (ui, c) = (self.clone(), choose.clone());
        photo.connect_clicked(move |button| {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("Photos"));
            for kind in ["image/jpeg", "image/png", "image/webp", "image/heic", "image/heif"] {
                filter.add_mime_type(kind);
            }
            let dialog = gtk::FileDialog::builder().title("Choose a Background").default_filter(&filter).modal(true).build();
            let window = button.root().and_downcast::<gtk::Window>();
            let (ui, c) = (ui.clone(), c.clone());
            dialog.open(window.as_ref(), gtk::gio::Cancellable::NONE, move |file| {
                let Some(path) = file.ok().and_then(|f| f.path()) else { return };
                gtk_bridge::spawn(
                    async move { tokio::task::spawn_blocking(move || import(&path, &photos())).await },
                    move |copied| match copied {
                        Ok(Ok(name)) => c(Some(Background::Photo(name))),
                        Ok(Err(e)) => ui.tell("Can't Use This Photo", &format!("{e:#}")),
                        Err(e) => log::warn!("cannot copy a background: {e}"),
                    },
                );
            });
        });

        let preset = |a: &Rgb, b: &Rgb| GRADIENTS.iter().any(|(_, x, y)| (x, y) == (a, b));
        let own = now.as_ref().filter(|n| matches!(n, Background::Colors(a, b) if !preset(a, b)));
        let color = tile("Color…", own, Some("color-select-symbolic"), own.is_some());
        let start = match own {
            Some(Background::Colors(a, _)) => *a,
            _ => (0x33, 0x55, 0x88),
        };
        let c = choose.clone();
        color.connect_clicked(move |button| {
            let window = button.root().and_downcast::<gtk::Window>();
            let c = c.clone();
            gtk::ColorDialog::builder().title("Chat Background").with_alpha(false).modal(true).build().choose_rgba(
                window.as_ref(),
                Some(&rgba(start)),
                gtk::gio::Cancellable::NONE,
                move |picked| {
                    if let Ok(picked) = picked {
                        c(Some(Background::Colors(rgb(&picked), rgb(&picked))));
                    }
                },
            );
        });

        for (name, a, b) in GRADIENTS {
            let background = Background::Colors(a, b);
            let button = tile(name, Some(&background), None, now.as_ref() == Some(&background));
            let c = choose.clone();
            button.connect_clicked(move |_| c(Some(background.clone())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_can_differ_from_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("looks.ini");
        let looks = Looks::at(path.clone());
        let (blue, photo) = (Background::Colors((0, 0, 9), (1, 2, 3)), Background::Photo("a.png".into()));
        let set = |chat: Option<&str>, b: Option<&Background>| looks.set(BACKGROUNDS, &Looks::place(chat), b.map(Background::to_text).as_deref());
        assert_eq!(looks.background("+15550001"), Background::Plain);
        set(None, Some(&blue));
        set(Some("+15550001"), Some(&photo));
        set(Some("+15550002"), Some(&Background::Plain));
        looks.set(COLORS, Side::Mine.key(), Some("#ff8800"));
        // As the next start finds it.
        let again = Looks::at(path.clone());
        assert_eq!(again.background("+15550001"), photo);
        assert_eq!(again.background("+15550002"), Background::Plain, "none, though the others have one");
        assert_eq!(again.background("+15550003"), blue);
        assert_eq!(again.color(Side::Mine), Some((255, 136, 0)));
        assert_eq!(again.color(Side::Theirs), None);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("1555"), "no phone numbers");
        set(Some("+15550001"), None);
        assert_eq!(looks.background("+15550001"), blue);
    }

    #[test]
    fn only_photos_in_use_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("photo.jpg");
        let small = crate::image::DecodedRgba { width: 2, height: 1, pixels: vec![200; 8] };
        crate::image::save_png(&small, &from).unwrap();
        let photos = dir.path().join("backgrounds");
        let (kept, old) = (import(&from, &photos).unwrap(), import(&from, &photos).unwrap());
        let looks = Looks::at(dir.path().join("looks.ini"));
        looks.set(BACKGROUNDS, EVERYWHERE, Some(&Background::Photo(kept.clone()).to_text()));
        looks.tidy(&photos);
        assert!(photos.join(&kept).exists() && !photos.join(&old).exists() && from.exists());
    }

    #[test]
    fn bad_values_are_ignored() {
        for bad in ["", "photo ../../x.png", "photo a.txt", "colors #123 #456", "colors #zzzzzz #000000", "color"] {
            assert_eq!(Background::from_text(bad), None, "{bad}");
        }
        assert_eq!(from_hex("#ééé"), None);
    }

    #[test]
    fn text_stays_readable() {
        for dark in [(0x0a, 0x7c, 0xff), (0x2b, 0xb8, 0x4c), (0x80, 0, 0x80), (0, 0, 0)] {
            assert_eq!(text_on(dark), "#ffffff", "{dark:?}");
        }
        for light in [(255, 255, 0), (255, 255, 255), (0xff, 0xc0, 0xcb), (0xe9, 0xe9, 0xeb)] {
            assert_eq!(text_on(light), "#000000", "{light:?}");
        }
        assert_eq!(rules(|_| None), "");
        let css = rules(|s| (s == Side::Mine).then_some((255, 255, 0)));
        assert!(css.contains(".bubble-out") && css.contains("color: #000000") && css.contains(".sms .bubble-out"));
    }
}
