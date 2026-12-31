//! Image/video/thumbnail/lightbox helpers extracted from [`super`](mod.rs).
//! Decodes textures, manages thumbnail caches, builds image/video widgets,
//! and controls the lightbox overlay.

use super::*;

/// Load a texture from `path`. HEIC/HEIF files are decoded via libheif-rs;
/// all other formats are decoded via gdk-pixbuf, with EXIF orientation applied
/// to the decoded RGBA pixels before wrapping in a `MemoryTexture`.
pub(super) fn load_texture(path: &str) -> Option<gtk::gdk::Texture> {
    if is_heic_path(path) {
        let decoded = crate::image::decode_heic_to_rgba(std::path::Path::new(path))
            .inspect_err(|e| log::warn!("load_texture: HEIC decode failed for {path}: {e}"))
            .ok()?;
        let w = decoded.width;
        let h = decoded.height;
        let bytes = gtk::glib::Bytes::from_owned(decoded.pixels);
        return Some(gtk::gdk::MemoryTexture::new(
            w as i32,
            h as i32,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            w as usize * 4,
        )
        .upcast());
    }

    // JPEG (and other non-HEIC) path: decode to RGBA, read EXIF orientation,
    // apply the transform, and wrap in a MemoryTexture.
    let file_bytes = std::fs::read(path)
        .inspect_err(|e| log::warn!("load_texture: read failed for {path}: {e}"))
        .ok()?;
    let orientation = crate::image::read_exif_orientation(&file_bytes).unwrap_or(1);

    // Decode from memory via gdk-pixbuf (handles JPEG, PNG, etc.)
    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader
        .write(&file_bytes)
        .inspect_err(|e| log::warn!("load_texture: pixbuf loader write failed for {path}: {e}"))
        .ok()?;
    loader
        .close()
        .inspect_err(|e| log::warn!("load_texture: pixbuf loader close failed for {path}: {e}"))
        .ok()?;
    let pb = match loader.pixbuf() {
        Some(p) => p,
        None => {
            log::warn!("load_texture: pixbuf loader returned no pixbuf for {path}");
            return None;
        }
    };

    let w = pb.width() as u32;
    let h = pb.height() as u32;
    let nch = pb.n_channels() as usize;
    let stride = pb.rowstride() as usize;
    let src = pb.read_pixel_bytes();
    let src = src.as_ref();

    // Copy to tightly-packed RGBA (strip stride padding)
    let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        let row = &src[y * stride..y * stride + w as usize * nch];
        for px in row.chunks_exact(nch) {
            pixels.push(px[0]);
            pixels.push(px[1]);
            pixels.push(px[2]);
            pixels.push(if nch == 4 { px[3] } else { 0xff });
        }
    }

    let decoded = crate::image::DecodedRgba {
        width: w,
        height: h,
        pixels,
    };
    let oriented = crate::image::apply_orientation(decoded, orientation);

    let w = oriented.width;
    let h = oriented.height;
    let bytes = gtk::glib::Bytes::from_owned(oriented.pixels);
    Some(gtk::gdk::MemoryTexture::new(
        w as i32,
        h as i32,
        gtk::gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        w as usize * 4,
    )
    .upcast())
}

/// Returns `true` when the path has a `.heic` or `.heif` extension
/// (case-insensitive).
fn is_heic_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".heic") || lower.ends_with(".heif")
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum AvatarCacheKey {
    Bytes(u64, usize, i32),
    Path(String, u64, u32, u64, i32),
}

thread_local! {
    static AVATAR_CACHE: RefCell<HashMap<AvatarCacheKey, Option<gtk::gdk_pixbuf::Pixbuf>>> =
        RefCell::new(HashMap::new());
}

fn avatar_cache_get(key: &AvatarCacheKey) -> Option<Option<gtk::gdk_pixbuf::Pixbuf>> {
    AVATAR_CACHE.with(|cache| cache.borrow().get(key).cloned())
}

fn avatar_cache_put(
    key: AvatarCacheKey,
    value: Option<gtk::gdk_pixbuf::Pixbuf>,
) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    const MAX_CACHED_AVATARS: usize = 96;
    AVATAR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_CACHED_AVATARS && !cache.contains_key(&key) {
            if let Some(oldest) = cache.keys().next().cloned() {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, value.clone());
        value
    })
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(bytes, &mut hasher);
    std::hash::Hasher::finish(&hasher)
}

fn pixbuf_from_rgba(rgba: crate::image::DecodedRgba) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let bytes = gtk::glib::Bytes::from_owned(rgba.pixels);
    Some(gtk::gdk_pixbuf::Pixbuf::from_bytes(
        &bytes,
        gtk::gdk_pixbuf::Colorspace::Rgb,
        true,
        8,
        rgba.width as i32,
        rgba.height as i32,
        rgba.width as i32 * 4,
    ))
}

pub(super) fn texture_from_rgba(rgba: crate::image::DecodedRgba) -> gtk::gdk::Texture {
    let bytes = gtk::glib::Bytes::from_owned(rgba.pixels);
    let (w, h) = (rgba.width as i32, rgba.height as i32);
    gtk::gdk::MemoryTexture::new(w, h, gtk::gdk::MemoryFormat::R8g8b8a8, &bytes, w as usize * 4).upcast()
}

fn decode_avatar_pixbuf(bytes: &[u8], max_edge: u32) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    if let Some((w, h)) = crate::image::image_dimensions_from_bytes(bytes) {
        let long_edge = w.max(h);
        if long_edge > max_edge && long_edge > 0 {
            let scale = max_edge as f64 / long_edge as f64;
            let tw = ((w as f64 * scale).round() as i32).max(1);
            let th = ((h as f64 * scale).round() as i32).max(1);
            loader.set_size(tw, th);
        }
    }
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(match pixbuf.apply_embedded_orientation() {
        Some(oriented) => oriented,
        None => pixbuf,
    })
}

/// Cached, downscaled pixbuf for a contact avatar's image bytes.
pub(super) fn avatar_pixbuf_from_bytes(
    bytes: &[u8],
    size: i32,
) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let key = AvatarCacheKey::Bytes(hash_bytes(bytes), bytes.len(), size);
    if let Some(cached) = avatar_cache_get(&key) {
        return cached;
    }
    let decoded = decode_avatar_pixbuf(bytes, size.max(1) as u32);
    avatar_cache_put(key, decoded)
}

/// Cached, downscaled pixbuf for a custom avatar image file.
pub(super) fn avatar_pixbuf_from_path(
    path: &str,
    size: i32,
) -> Option<gtk::gdk_pixbuf::Pixbuf> {
    let meta = std::fs::metadata(path).ok()?;
    let len = meta.len();
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let key = AvatarCacheKey::Path(
        path.to_string(),
        mtime_secs,
        mtime_nanos,
        len,
        size,
    );
    if let Some(cached) = avatar_cache_get(&key) {
        return cached;
    }
    let decoded = if is_heic_path(path) {
        crate::image::decode_image_rgba(
            std::path::Path::new(path),
            Some(size.max(1) as u32),
        )
        .ok()
        .and_then(pixbuf_from_rgba)
    } else {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| decode_avatar_pixbuf(&bytes, size.max(1) as u32))
    };
    avatar_cache_put(key, decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_pixbuf_downscales_from_bytes_and_path() {
        let rgba = crate::image::DecodedRgba {
            width: 100,
            height: 50,
            pixels: vec![255u8; 100 * 50 * 4],
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("avatar.png");
        crate::image::save_png(&rgba, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();

        let from_bytes = avatar_pixbuf_from_bytes(&bytes, 36).unwrap();
        assert_eq!((from_bytes.width(), from_bytes.height()), (36, 18));
        let again = avatar_pixbuf_from_bytes(&bytes, 36).unwrap();
        assert_eq!((again.width(), again.height()), (36, 18));

        let from_path = avatar_pixbuf_from_path(path.to_str().unwrap(), 36).unwrap();
        assert_eq!((from_path.width(), from_path.height()), (36, 18));
    }
}

#[derive(Clone)]
struct CachedThumbnail {
    texture: gtk::gdk::Texture,
    width: i32,
    height: i32,
}

thread_local! {
    static THUMBNAIL_CACHE: RefCell<HashMap<String, CachedThumbnail>> = RefCell::new(HashMap::new());
}

pub(super) fn thumbnail_size(width: i32, height: i32, max_w: f64, max_h: f64) -> (i32, i32) {
    let scale = (max_w / width.max(1) as f64)
        .min(max_h / height.max(1) as f64)
        .min(1.0);
    (
        (width as f64 * scale).round() as i32,
        (height as f64 * scale).round() as i32,
    )
}

/// The size of a video's preview: its own shape, but a very wide or tall one
/// is cropped so that it doesn't end up as a strip.
fn preview_size(width: i32, height: i32, max_w: f64, max_h: f64) -> (i32, i32) {
    const LEAST: i32 = 130;
    let (w, h) = thumbnail_size(width, height, max_w, max_h);
    (w.max(LEAST), h.max(LEAST))
}

fn cached_thumbnail(path: &str) -> Option<CachedThumbnail> {
    THUMBNAIL_CACHE.with(|cache| cache.borrow().get(path).cloned())
}

fn store_thumbnail(path: &str, texture: &gtk::gdk::Texture, width: i32, height: i32) {
    const MAX_CACHED_THUMBNAILS: usize = 128;

    THUMBNAIL_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_CACHED_THUMBNAILS && !cache.contains_key(path) {
            if let Some(key) = cache.keys().next().cloned() {
                cache.remove(&key);
            }
        }
        cache.insert(
            path.to_string(),
            CachedThumbnail {
                texture: texture.clone(),
                width,
                height,
            },
        );
    });
}

/// After a thumbnail decode changes the widget's size request, shift the
/// scroll position only if the widget is entirely above the visible viewport.
fn maybe_adjust_scroll_for_thumbnail(pic: &gtk::Widget, old_h: i32, new_h: i32) {
    let delta = new_h - old_h;
    if delta == 0 {
        return;
    }
    let mut cur = pic.parent();
    while let Some(p) = cur {
        if let Some(sw) = p.downcast_ref::<gtk::ScrolledWindow>() {
            let should_anchor = pic
                .compute_bounds(sw)
                .map(|r| (r.y() as f64 + r.height() as f64) <= 0.0)
                .unwrap_or(false);
            if should_anchor {
                let adj = sw.vadjustment();
                adj.set_value((adj.value() + delta as f64).max(0.0));
            }
            break;
        }
        cur = p.parent();
    }
}

/// An image widget that decodes on a background thread and swaps in the
/// finished texture when ready.  Returns a placeholder immediately so the
/// chat opens without blocking.
/// `name` is the sender's file name for it, offered when saving.
pub(super) fn image_widget(
    path: &str,
    name: Option<&str>,
    dimensions: Option<(i32, i32)>,
) -> gtk::Widget {
    image_widget_with_motion(path, name, dimensions, None)
}

/// An image widget with an optional paired motion file.  The still remains the
/// primary click target; when a motion file is present, a separate corner
/// button opens the video lightbox without changing the still's click behavior.
pub(super) fn live_photo_widget(
    still_path: &str,
    still_name: Option<&str>,
    motion_path: &str,
    dimensions: Option<(i32, i32)>,
) -> gtk::Widget {
    image_widget_with_motion(still_path, still_name, dimensions, Some(motion_path))
}

fn image_widget_with_motion(
    path: &str,
    name: Option<&str>,
    dimensions: Option<(i32, i32)>,
    motion_path: Option<&str>,
) -> gtk::Widget {
    const CHAT_THUMBNAIL_MAX_EDGE: u32 = 1024;
    const MAX_W: f64 = 260.0;
    const MAX_H: f64 = 340.0;

    let pic = gtk::Picture::new();
    pic.set_hexpand(true);
    pic.set_vexpand(true);
    pic.set_halign(gtk::Align::Fill);
    pic.set_valign(gtk::Align::Fill);
    pic.set_content_fit(gtk::ContentFit::Contain);
    pic.set_overflow(gtk::Overflow::Hidden);
    pic.add_css_class("attachment-image");
    pic.set_cursor_from_name(Some("pointer"));

    // The dedicated sizing child, rather than the decoded texture's natural
    // size, determines the viewport's allocation. The picture is a non-measuring
    // overlay and fills that aspect-fitted viewport without cropping.
    let (initial_w, initial_h) = dimensions
        .map(|(w, h)| thumbnail_size(w, h, MAX_W, MAX_H))
        .unwrap_or((MAX_W as i32, MAX_H as i32));
    let size = gtk::Box::new(gtk::Orientation::Vertical, 0);
    size.set_size_request(initial_w, initial_h);
    let viewport = gtk::Overlay::new();
    viewport.set_halign(gtk::Align::Start);
    viewport.set_overflow(gtk::Overflow::Hidden);
    viewport.add_css_class("attachment-image");
    viewport.set_child(Some(&size));
    viewport.add_overlay(&pic);
    viewport.set_measure_overlay(&pic, false);

    // Owned for the 'static decode callback below.
    let path_string = path.to_string();

    if let Some((width, height)) = dimensions {
        let (thumb_w, thumb_h) = thumbnail_size(width, height, MAX_W, MAX_H);
        size.set_size_request(thumb_w, thumb_h);
    }

    let has_cached_thumbnail = if let Some(cached) = cached_thumbnail(path) {
        size.set_size_request(cached.width, cached.height);
        pic.set_paintable(Some(&cached.texture));
        true
    } else {
        false
    };

    // Schedule background decode via the image scheduler.
    if !has_cached_thumbnail {
        let weak = pic.downgrade();
        let size_weak = size.downgrade();
        let viewport_weak = viewport.downgrade();
        crate::image::schedule_image_loads(vec![std::path::PathBuf::from(path)], Some(CHAT_THUMBNAIL_MAX_EDGE), {
            move |result| {
                if let (Some(pic), Some(size), Some(viewport)) =
                    (weak.upgrade(), size_weak.upgrade(), viewport_weak.upgrade())
                {
                    match result {
                        Ok(decoded) => {
                            let w = decoded.width as i32;
                            let h = decoded.height as i32;
                            let bytes = glib::Bytes::from_owned(decoded.pixels);
                            let texture = gtk::gdk::MemoryTexture::new(
                                w,
                                h,
                                gtk::gdk::MemoryFormat::R8g8b8a8,
                                &bytes,
                                w as usize * 4,
                            )
                            .upcast::<gtk::gdk::Texture>();
                            let (new_w, new_h) = thumbnail_size(w, h, MAX_W, MAX_H);

                            let old_h = size.height_request();
                            size.set_size_request(new_w, new_h);
                            if old_h != new_h {
                                maybe_adjust_scroll_for_thumbnail(
                                    viewport.upcast_ref(),
                                    old_h,
                                    new_h,
                                );
                            }
                            pic.set_paintable(Some(&texture));
                            store_thumbnail(&path_string, &texture, new_w, new_h);
                            log::debug!("image thumbnail decoded: {w}x{h} for {path_string}");
                        }
                        Err(e) => log::warn!("image thumbnail decode failed for {path_string}: {e}"),
                    }
                }
            }
        });
    }

    let save_name = suggested_save_name(name, path);

    // Click to enlarge: find the lightbox host overlay and layer the full image.
    let gesture = gtk::GestureClick::new();
    let path_owned = path.to_string();
    let save_name_owned = save_name.clone();
    let motion_path_owned = motion_path.map(str::to_owned);
    let pic_weak = pic.downgrade();
    gesture.connect_released(move |_, _, _, _| {
        log::debug!("image click handler fired for {path_owned}");
        let Some(pic) = pic_weak.upgrade() else {
            log::debug!("image click: pic_weak.upgrade() returned None for {path_owned}");
            return;
        };
        let Some(host) = find_lightbox_host(pic.upcast_ref()) else {
            log::debug!("image click: find_lightbox_host returned None for {path_owned}");
            return;
        };
        show_lightbox(&host, &path_owned, &save_name_owned, motion_path_owned.as_deref());
    });
    pic.add_controller(gesture);

    // Offered by the message's menu; see `reactions::attach_menu`.
    let actions = gtk::gio::SimpleActionGroup::new();
    let save = gtk::gio::SimpleAction::new("save", None);
    let path_owned = path.to_string();
    let pic_weak = pic.downgrade();
    save.connect_activate(move |_, _| {
        if let Some(pic) = pic_weak.upgrade() {
            save_attachment_as(&pic, &path_owned, &save_name);
        }
    });
    actions.add_action(&save);
    pic.insert_action_group("image", Some(&actions));
    pic.add_css_class("can-save");

    let Some(motion_path) = motion_path else {
        return viewport.upcast();
    };

    let overlay = gtk::Overlay::new();
    overlay.set_halign(gtk::Align::Start);
    overlay.set_child(Some(&viewport));

    let live_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
    live_button.add_css_class("live-photo-button");
    live_button.set_tooltip_text(Some("Play Live Photo"));
    live_button.set_halign(gtk::Align::End);
    live_button.set_valign(gtk::Align::End);
    live_button.set_margin_end(8);
    live_button.set_margin_bottom(8);

    let motion_path_owned = motion_path.to_string();
    let inline_playback: Rc<RefCell<Option<InlineVideoPlayback>>> = Rc::new(RefCell::new(None));
    let inline_playback_for_cleanup = inline_playback.clone();
    overlay.connect_unrealize(move |_| {
        // Removing an attachment can leave the GTK object alive briefly via
        // signal closures.  Drop the pipeline explicitly rather than letting
        // that lifetime keep playback running after the thumbnail is gone.
        inline_playback_for_cleanup.borrow_mut().take();
    });

    let pic_for_motion = pic.downgrade();
    let inline_playback_for_click = inline_playback.clone();
    live_button.connect_clicked(move |_| {
        let Some(pic) = pic_for_motion.upgrade() else {
            return;
        };

        // Keep the motion preview in the existing Picture allocation.  In
        // particular, do not create a lightbox or change the still's size
        // request when its paired video starts.
        crate::video::ensure_gst_init();
        let Some(playback) = InlineVideoPlayback::new(&motion_path_owned) else {
            log::warn!("Live Photo play: could not create pipeline for {motion_path_owned}");
            return;
        };
        pic.set_paintable(Some(&playback.paintable));
        *inline_playback_for_click.borrow_mut() = Some(playback);
    });
    overlay.add_overlay(&live_button);

    overlay.upcast()
}

/// A playbin and its paintable for an inline Live Photo preview.
///
/// The pipeline is owned by the thumbnail's widget tree and is stopped as
/// soon as that tree is unrooted (or when a new playback replaces it).
struct InlineVideoPlayback {
    playbin: gstreamer::Element,
    paintable: gtk::gdk::Paintable,
}

impl InlineVideoPlayback {
    fn new(path: &str) -> Option<Self> {
        use gstreamer as gst;
        use gst::prelude::ElementExt;

        let playbin = gst::ElementFactory::make("playbin")
            .name("inline-playbin")
            .build()
            .ok()?;
        let uri = glib::filename_to_uri(path, None).ok()?;
        playbin.set_property("uri", uri.as_str());

        let video_sink = gst::ElementFactory::make("gtk4paintablesink")
            .name("inline-video-sink")
            .build()
            .ok()?;
        playbin.set_property("video-sink", &video_sink);
        let paintable: gtk::gdk::Paintable = video_sink.property("paintable");

        playbin.set_state(gst::State::Playing).ok()?;
        Some(Self { playbin, paintable })
    }
}

impl Drop for InlineVideoPlayback {
    fn drop(&mut self) {
        use gstreamer::prelude::ElementExt;
        let _ = self.playbin.set_state(gstreamer::State::Null);
    }
}

/// A video thumbnail widget that decodes a single frame on a background thread
/// and swaps in the finished texture when ready.  Returns a placeholder with a
/// centered play-button overlay immediately so the chat opens without blocking.
pub(super) fn video_widget(
    path: &str,
    dimensions: Option<(i32, i32)>,
    captions: super::audio::Captions,
) -> gtk::Widget {
    const CHAT_THUMBNAIL_MAX_EDGE: u32 = 1024;
    const MAX_W: f64 = 260.0;
    const MAX_H: f64 = 340.0;

    let pic = gtk::Picture::new();
    pic.set_content_fit(gtk::ContentFit::Cover);
    pic.set_overflow(gtk::Overflow::Hidden);
    pic.add_css_class("attachment-image");
    pic.set_cursor_from_name(Some("pointer"));

    // Play-button overlay on top of the thumbnail.
    let play_icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
    play_icon.set_pixel_size(48);
    play_icon.set_can_target(false);

    // As for photos: this decides the size, not the picture's own.
    let size = gtk::Box::new(gtk::Orientation::Vertical, 0);
    size.set_size_request(MAX_W as i32, MAX_H as i32);
    let overlay = gtk::Overlay::new();
    overlay.set_halign(gtk::Align::Start);
    overlay.set_overflow(gtk::Overflow::Hidden);
    overlay.add_css_class("attachment-image");
    overlay.set_child(Some(&size));
    overlay.add_overlay(&pic);
    overlay.set_measure_overlay(&pic, false);
    overlay.add_overlay(&play_icon);
    play_icon.set_halign(gtk::Align::Center);
    play_icon.set_valign(gtk::Align::Center);

    // Owned for the 'static decode callback below.
    let path_string = path.to_string();

    if let Some((width, height)) = dimensions {
        let (thumb_w, thumb_h) = preview_size(width, height, MAX_W, MAX_H);
        size.set_size_request(thumb_w, thumb_h);
    }

    let has_cached_thumbnail = if let Some(cached) = cached_thumbnail(path) {
        size.set_size_request(cached.width, cached.height);
        pic.set_paintable(Some(&cached.texture));
        true
    } else {
        false
    };

    // Schedule background decode via the video scheduler.
    if !has_cached_thumbnail {
        let weak = pic.downgrade();
        let size = size.downgrade();
        crate::video::schedule_video_thumbnails(
            vec![std::path::PathBuf::from(path)],
            CHAT_THUMBNAIL_MAX_EDGE,
            {
                move |result| {
                    if let (Some(pic), Some(size)) = (weak.upgrade(), size.upgrade()) {
                        match result {
                            Ok(decoded) => {
                                let w = decoded.width as i32;
                                let h = decoded.height as i32;
                                let bytes = glib::Bytes::from_owned(decoded.pixels);
                                let texture = gtk::gdk::MemoryTexture::new(
                                    w,
                                    h,
                                    gtk::gdk::MemoryFormat::R8g8b8a8,
                                    &bytes,
                                    w as usize * 4,
                                )
                                .upcast::<gtk::gdk::Texture>();
                                let (new_w, new_h) = preview_size(w, h, MAX_W, MAX_H);

                                let old_h = size.height_request();
                                size.set_size_request(new_w, new_h);
                                if old_h != new_h {
                                    maybe_adjust_scroll_for_thumbnail(
                                        pic.upcast_ref(),
                                        old_h,
                                        new_h,
                                    );
                                }
                                pic.set_paintable(Some(&texture));
                                store_thumbnail(&path_string, &texture, new_w, new_h);
                                log::debug!("video thumbnail decoded: {w}x{h} for {path_string}");
                            }
                            Err(e) => {
                                log::warn!("video thumbnail decode failed for {path_string}: {e}")
                            }
                        }
                    }
                }
            },
        );
    }

    // Click to enlarge: find the lightbox host overlay and open the video
    // lightbox.
    let gesture = gtk::GestureClick::new();
    let path_owned = path.to_string();
    let overlay_weak = overlay.downgrade();
    let (o, c) = (overlay.downgrade(), captions.clone());
    let prepare: Rc<dyn Fn()> = Rc::new(move || {
        if let (Some(overlay), Some(guid)) = (o.upgrade(), c.missing()) {
            let _ = overlay.activate_action("msg.captions", Some(&guid.to_variant()));
        }
    });
    super::playback::InChat { path: path.into(), captions: captions.clone(), prepare: prepare.clone() }.put_on(overlay.upcast_ref());
    // Pulled out of the chat, it plays in a window of its own.
    let (o, p, c, ready) = (overlay.downgrade(), path_owned.clone(), captions.clone(), prepare.clone());
    dragged_out(&overlay, move || {
        let Some(host) = o.upgrade().and_then(|o| find_lightbox_host(o.upcast_ref())) else { return };
        ready();
        if let Some(video) = start_video(&host, &p, c.clone()) {
            super::floating::show(&host, video, true);
        }
    });
    gesture.connect_released(move |_, _, _, _| {
        log::debug!("video click handler fired for {path_owned}");
        let Some(overlay) = overlay_weak.upgrade() else {
            log::debug!("video click: overlay_weak.upgrade() returned None for {path_owned}");
            return;
        };
        let Some(host) = find_lightbox_host(overlay.upcast_ref()) else {
            log::debug!("video click: find_lightbox_host returned None for {path_owned}");
            return;
        };
        prepare();
        show_video_lightbox(&host, &path_owned, captions.clone());
    });
    overlay.add_controller(gesture);

    overlay.upcast()
}

/// Walk up from `w` to the named overlay we wrap the messaging UI in.
pub(super) fn find_lightbox_host(w: &gtk::Widget) -> Option<gtk::Overlay> {
    let mut cur = w.parent();
    while let Some(p) = cur {
        if p.widget_name().as_str() == "lightbox-host" {
            return p.downcast::<gtk::Overlay>().ok();
        }
        cur = p.parent();
    }
    None
}

thread_local! {
    /// The folder the last image was saved to, offered first next time.
    static LAST_SAVE_FOLDER: RefCell<Option<gtk::gio::File>> = const { RefCell::new(None) };
}

/// Ask where to save the attachment at `src_path`, offering `suggested_name`,
/// then copy it there unchanged (HEIC stays HEIC). The copy runs through GIO's
/// async I/O, so the main loop never blocks. Starts in the folder used last
/// time, or in Pictures.
pub(super) fn save_attachment_as(
    anchor: &impl IsA<gtk::Widget>,
    src_path: &str,
    suggested_name: &str,
) {
    use gtk::gio;

    let dialog = gtk::FileDialog::builder()
        .title("Save Image")
        .modal(true)
        .initial_name(suggested_name)
        .build();
    let folder = LAST_SAVE_FOLDER
        .with_borrow(|f| f.clone())
        .or_else(|| glib::user_special_dir(glib::UserDirectory::Pictures).map(gio::File::for_path));
    if let Some(folder) = folder {
        dialog.set_initial_folder(Some(&folder));
    }

    let window = anchor.as_ref().root().and_then(|r| r.downcast::<gtk::Window>().ok());
    let source = gio::File::for_path(src_path);
    let alert_parent = window.clone();
    dialog.save(window.as_ref(), gio::Cancellable::NONE, move |res| {
        let dest = match res {
            Ok(dest) => dest,
            Err(e)
                if e.matches(gtk::DialogError::Dismissed)
                    || e.matches(gtk::DialogError::Cancelled) =>
            {
                return;
            }
            Err(e) => {
                log::warn!("save image: file dialog failed: {e}");
                return;
            }
        };
        LAST_SAVE_FOLDER.with_borrow_mut(|f| *f = dest.parent());
        // Default permissions, not the cache file's private ones.
        let flags = gio::FileCopyFlags::OVERWRITE | gio::FileCopyFlags::TARGET_DEFAULT_PERMS;
        source.copy_async(
            &dest,
            flags,
            glib::Priority::DEFAULT,
            gio::Cancellable::NONE,
            None,
            move |res| match res {
                Ok(()) => log::info!("save image: saved"),
                Err(e) => {
                    log::warn!("save image: copy failed: {e}");
                    let alert = adw::AlertDialog::new(
                        Some("Couldn't Save Image"),
                        Some(&e.to_string()),
                    );
                    alert.add_response("ok", "OK");
                    alert.present(alert_parent.as_ref());
                }
            },
        );
    });
}

/// The file name to offer when saving an attachment: the sender's own name
/// for it when there is one, otherwise the cached file's name. Directory parts
/// are dropped, so a name can't reach outside the chosen folder, and a name
/// without an extension borrows the cached file's.
pub(super) fn suggested_save_name(name: Option<&str>, local_path: &str) -> String {
    let local = std::path::Path::new(local_path);
    let base = |n: &str| -> Option<String> {
        let last = n.rsplit(['/', '\\']).next().unwrap_or("").trim();
        (!last.is_empty() && last != "." && last != "..").then(|| last.to_string())
    };
    let Some(mut chosen) = name.and_then(base) else {
        return local
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(base)
            .unwrap_or_else(|| "image".to_string());
    };
    if std::path::Path::new(&chosen).extension().is_none() {
        if let Some(ext) = local.extension().and_then(|e| e.to_str()) {
            chosen.push('.');
            chosen.push_str(ext);
        }
    }
    chosen
}

/// Layer a dimmed, centered, full-size image over the UI. Click anywhere or
/// press Escape to dismiss. A paired motion file gets a corner play affordance
/// which opens the video lightbox without changing dismissal behavior. A
/// corner button (or Ctrl+S) saves the image under `save_name`.
pub(super) fn show_lightbox(host: &gtk::Overlay, path: &str, save_name: &str, motion_path: Option<&str>) {
    log::debug!("show_lightbox: opening {path}");
    let Some(texture) = load_texture(path) else {
        log::warn!("show_lightbox: load_texture returned None for {path}");
        return;
    };

    let dim = gtk::Box::new(gtk::Orientation::Vertical, 0);
    dim.add_css_class("lightbox-dim");
    dim.set_hexpand(true);
    dim.set_vexpand(true);

    let pic = gtk::Picture::new();
    let turned = super::rotated::Rotated::new(&texture);
    pic.set_paintable(Some(&turned));
    super::rotated::twist(&pic, &turned);
    pic.set_content_fit(gtk::ContentFit::ScaleDown);
    pic.set_can_shrink(true);
    pic.set_hexpand(true);
    pic.set_vexpand(true);
    pic.set_margin_top(32);
    pic.set_margin_bottom(32);
    pic.set_margin_start(32);
    pic.set_margin_end(32);
    let content = gtk::Overlay::new();
    content.set_hexpand(true);
    content.set_vexpand(true);
    content.set_child(Some(&pic));

    let live_button = if let Some(motion_path) = motion_path {
        let live_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
        live_button.add_css_class("live-photo-button");
        live_button.set_tooltip_text(Some("Play Live Photo"));
        live_button.set_halign(gtk::Align::End);
        live_button.set_valign(gtk::Align::End);
        live_button.set_margin_end(16);
        live_button.set_margin_bottom(16);

        content.add_overlay(&live_button);
        Some((live_button, motion_path.to_string()))
    } else {
        None
    };

    // The button claims its own clicks, so pressing it doesn't dismiss.
    let save_button = gtk::Button::from_icon_name("document-save-symbolic");
    save_button.add_css_class("media-overlay-button");
    save_button.set_tooltip_text(Some("Save Image… (Ctrl+S)"));
    save_button.set_halign(gtk::Align::End);
    save_button.set_valign(gtk::Align::Start);
    save_button.set_margin_end(16);
    save_button.set_margin_top(16);
    {
        let path = path.to_string();
        let save_name = save_name.to_string();
        save_button.connect_clicked(move |b| save_attachment_as(b, &path, &save_name));
    }
    content.add_overlay(&save_button);
    let turn_button = gtk::Button::from_icon_name("object-rotate-right-symbolic");
    turn_button.add_css_class("media-overlay-button");
    turn_button.set_tooltip_text(Some("Rotate (R)"));
    turn_button.set_halign(gtk::Align::End);
    turn_button.set_valign(gtk::Align::Start);
    turn_button.set_margin_end(64);
    turn_button.set_margin_top(16);
    let turn = turned.clone();
    turn_button.connect_clicked(move |_| turn.turn());
    content.add_overlay(&turn_button);
    dim.append(&content);

    // Toplevel window for reliable key event capture.
    let toplevel = host.root().and_then(|r| r.downcast::<gtk::Window>().ok());

    // Escape handler on the toplevel window in Capture phase.
    // Capture fires before focus routing, so focus location doesn't matter.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let keys_for_click = keys.clone();
    let host_k = host.clone();
    let dim_k = dim.clone();
    let tl_esc = toplevel.clone();
    let path_k = path.to_string();
    let save_name_k = save_name.to_string();
    keys.connect_key_pressed(move |ctrl, key, _, modifiers| {
        let ctrl_s = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            && (key == gtk::gdk::Key::s || key == gtk::gdk::Key::S);
        if ctrl_s && dim_k.parent().is_some() {
            save_attachment_as(&dim_k, &path_k, &save_name_k);
            glib::Propagation::Stop
        } else if key == gtk::gdk::Key::r && dim_k.parent().is_some()
            && !modifiers.intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK)
        {
            turned.turn();
            glib::Propagation::Stop
        } else if key == gtk::gdk::Key::Escape && dim_k.parent().is_some() {
            if let Some(ref win) = tl_esc {
                win.remove_controller(ctrl);
            }
            host_k.remove_overlay(&dim_k);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    let keys_for_motion = keys.clone();
    if let Some(ref win) = toplevel {
        win.add_controller(keys);
    }

    // Move from the still preview to the video viewer rather than stacking two
    // lightboxes. This keeps Escape and outside-click dismissal unambiguous.
    if let Some((live_button, motion_path)) = live_button {
        let host_for_motion = host.clone();
        let dim_for_motion = dim.clone();
        let tl_motion = toplevel.clone();
        live_button.connect_clicked(move |_| {
            if let Some(ref win) = tl_motion {
                win.remove_controller(&keys_for_motion);
            }
            host_for_motion.remove_overlay(&dim_for_motion);
            show_video_lightbox(&host_for_motion, &motion_path, Default::default());
        });
    }

    // Click on the dim layer dismisses (also removes the key controller).
    let click = gtk::GestureClick::new();
    let host_c = host.clone();
    let dim_c = dim.clone();
    let tl_click = toplevel.clone();
    click.connect_released(move |_, _, _, _| {
        if let Some(ref win) = tl_click {
            win.remove_controller(&keys_for_click);
        }
        host_c.remove_overlay(&dim_c);
    });
    dim.add_controller(click);

    host.add_overlay(&dim);
    let (host, dim) = (host.clone(), dim.downgrade());
    VIEWER.set(Some(Rc::new(move || {
        if let Some(dim) = dim.upgrade().filter(|d| d.parent().is_some()) {
            host.remove_overlay(&dim);
        }
    })));
}

thread_local! {
    /// Closes the photo or video that was opened last, if it still is.
    static VIEWER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

pub(super) fn close_viewer() {
    if let Some(close) = VIEWER.take() {
        close();
    }
}

/// Open the fullscreen viewer for a video at `path`. Auto-plays with audio.
/// Click the video to toggle play/pause. Click outside (dim area) or press
/// Escape to dismiss (stopping the audio pipeline).
pub(super) fn show_video_lightbox(host: &gtk::Overlay, path: &str, captions: super::audio::Captions) {
    if let Some(video) = start_video(host, path, captions) {
        view_video(host, video);
    }
}

fn start_video(host: &gtk::Overlay, path: &str, captions: super::audio::Captions) -> Option<super::playback::Playing> {
    use gstreamer as gst;
    use gst::prelude::ElementExt;

    // Initialise gstreamer and register the static gtk4paintablesink plugin
    // exactly once per process (see src/video.rs).
    crate::video::ensure_gst_init();

    // Build a playbin pipeline that auto-demuxes and handles audio.  The
    // video sink is a gtk4paintablesink whose Paintable feeds our Picture.
    let playbin = gst::ElementFactory::make("playbin")
        .name("playbin")
        .build()
        .expect("Failed to create playbin");

    match glib::filename_to_uri(path, None) {
        Ok(uri) => playbin.set_property("uri", uri.as_str()),
        Err(e) => {
            log::warn!("a video has a strange path: {e}");
            return None;
        }
    }
    super::playback::keep_pitch(&playbin);

    let video_sink = gst::ElementFactory::make("gtk4paintablesink")
        .name("video-sink")
        .build()
        .expect("Failed to create gtk4paintablesink");
    playbin.set_property("video-sink", &video_sink);
    super::floating::pause();
    super::audio::pause();

    // Obtain the Paintable that the sink renders into.
    let paintable: gtk::gdk::Paintable = video_sink.property("paintable");

    let turned = super::rotated::Rotated::new(&paintable);
    // Auto-play.
    if let Err(e) = playbin.set_state(gst::State::Playing) {
        log::warn!("a video can't be played: {e}");
    }
    Some(super::playback::Playing::new(playbin, turned, host, path, captions))
}

/// Whether a place in a widget of the size `room` is on the picture in its
/// middle, which is made smaller to fit but never larger.
fn on_picture(at: (f64, f64), room: (i32, i32), picture: (i32, i32)) -> bool {
    let [rw, rh, pw, ph] = [room.0, room.1, picture.0, picture.1].map(f64::from);
    if pw <= 0.0 || ph <= 0.0 {
        return true; // Not known yet.
    }
    let scale = (rw / pw).min(rh / ph).min(1.0);
    (at.0 - rw / 2.0).abs() <= pw * scale / 2.0 && (at.1 - rh / 2.0).abs() <= ph * scale / 2.0
}

/// Run `out` once `widget` is dragged with the mouse. Fingers scroll.
fn dragged_out(widget: &impl IsA<gtk::Widget>, out: impl Fn() + 'static) {
    let (drag, out) = (gtk::GestureDrag::new(), Rc::new(out));
    drag.connect_drag_update(move |g, x, y| {
        let finger = g.device().is_none_or(|d| d.source() == gtk::gdk::InputSource::Touchscreen);
        if x.hypot(y) < 14.0 || finger {
            return;
        }
        g.set_state(gtk::EventSequenceState::Claimed);
        g.reset();
        // What is dragged may go away: not in the middle of its own gesture.
        let out = out.clone();
        glib::idle_add_local_once(move || out());
    });
    widget.add_controller(drag);
}

/// The viewer for a video that is already playing, such as one that comes back
/// from its own window.
pub(super) fn view_video(host: &gtk::Overlay, video: super::playback::Playing) {
    use gst::prelude::ElementExt;
    use gstreamer as gst;

    // --- UI: dim layer + picture + dismissal pattern (mirrors show_lightbox) ---

    let dim = gtk::Box::new(gtk::Orientation::Vertical, 0);
    dim.add_css_class("lightbox-dim");
    dim.set_hexpand(true);
    dim.set_vexpand(true);

    let pic = gtk::Picture::new();
    pic.set_paintable(Some(&video.picture));
    pic.set_content_fit(gtk::ContentFit::ScaleDown);
    pic.set_can_shrink(true);
    pic.set_hexpand(true);
    pic.set_vexpand(true);
    pic.set_margin_top(32);
    pic.set_margin_bottom(32);
    pic.set_margin_start(32);
    pic.set_margin_end(32);
    dim.append(&pic);

    // What is being said.
    let words = gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .halign(gtk::Align::Center)
        .margin_bottom(24)
        .height_request(56)
        .css_classes(["captions"])
        .build();
    dim.append(&words);

    // Toplevel window for reliable key event capture.
    let toplevel = host.root().and_then(|r| r.downcast::<gtk::Window>().ok());
    let was_fullscreen = toplevel.as_ref().is_some_and(|w| w.is_fullscreen());
    let keys = gtk::EventControllerKey::new();
    // `true` ends the video, `false` leaves it to somebody else.
    let leave: Rc<dyn Fn(bool)> = {
        let (host, dim, playbin) = (host.clone(), dim.downgrade(), video.player.clone());
        let (toplevel, keys) = (toplevel.clone(), keys.downgrade());
        Rc::new(move |stop| {
            let Some(dim) = dim.upgrade().filter(|d| d.parent().is_some()) else { return };
            if stop {
                let _ = playbin.set_state(gst::State::Null);
            }
            if let Some(window) = &toplevel {
                if let Some(keys) = keys.upgrade() {
                    window.remove_controller(&keys);
                }
                if window.is_fullscreen() && !was_fullscreen {
                    window.unfullscreen();
                }
            }
            host.remove_overlay(&dim);
        })
    };

    host.add_overlay(&dim);
    super::audio::follow_captions(&words, &video.player, video.captions.clone());
    let close: Rc<dyn Fn()> = {
        let leave = leave.clone();
        Rc::new(move || leave(true))
    };
    VIEWER.set(Some(close.clone()));
    let float = super::playback::button("view-restore-symbolic", "Float in Its Own Window (P)");
    {
        let (h, v, l) = (host.clone(), video.clone(), leave.clone());
        float.connect_clicked(move |_| {
            l(false);
            super::floating::show(&h, v.clone(), false);
        });
        let (host, video) = (host.clone(), video.clone());
        dragged_out(&pic, move || {
            leave(false);
            super::floating::show(&host, video.clone(), true);
        });
    }
    let controls = super::playback::Controls::new(&video, &words, false, &[float.clone().upcast()], close.clone());
    dim.append(&controls.widget);

    super::rotated::twist(&pic, &video.picture);

    // Click on the video picture toggles play/pause.
    let toggle_gesture = gtk::GestureClick::new();
    toggle_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (c, end) = (controls.clone(), close.clone());
    toggle_gesture.connect_released(move |gesture, _, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let on_video = gesture.widget().and_downcast::<gtk::Picture>().is_none_or(|pic| {
            let video = pic.paintable().map_or((0, 0), |p| (p.intrinsic_width(), p.intrinsic_height()));
            on_picture((x, y), (pic.width(), pic.height()), video)
        });
        // Beside it, where the widget is empty, closes it.
        if on_video { c.toggle() } else { end() }
    });
    pic.add_controller(toggle_gesture);

    // Capture fires before focus routing, so focus location doesn't matter.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let close_by_key = close.clone();
    keys.connect_key_pressed(move |_, key, _, held| {
        if key == gtk::gdk::Key::Escape {
            close_by_key();
            return glib::Propagation::Stop;
        }
        let plain = !held.intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK);
        if plain && key == gtk::gdk::Key::p {
            float.emit_clicked();
            return glib::Propagation::Stop;
        }
        if plain && controls.key(key) { glib::Propagation::Stop } else { glib::Propagation::Proceed }
    });
    if let Some(ref win) = toplevel {
        win.add_controller(keys);
    }

    // Click on the dim background (outside the picture) dismisses.
    let dismiss_gesture = gtk::GestureClick::new();
    dismiss_gesture.connect_released(move |_, _, _, _| close());
    dim.add_controller(dismiss_gesture);
}

#[cfg(test)]
mod save_name_tests {
    use super::{on_picture, preview_size, suggested_save_name};

    #[test]
    fn beside_the_video_is_not_on_it() {
        let tall = |x, y| on_picture((x, y), (800, 400), (360, 720));
        assert!(tall(400.0, 5.0) && tall(310.0, 200.0));
        assert!(!tall(290.0, 200.0) && !tall(700.0, 200.0));
        assert!(!on_picture((400.0, 20.0), (800, 400), (100, 100)), "small ones aren't enlarged");
    }

    #[test]
    fn previews_keep_their_shape() {
        assert_eq!(preview_size(576, 1024, 260.0, 340.0), (191, 340));
        assert_eq!(preview_size(1024, 576, 260.0, 340.0), (260, 146));
        assert_eq!(preview_size(1024, 200, 260.0, 340.0), (260, 130), "cropped");
    }

    const CACHED: &str = "/home/u/.local/share/bubbles/attachments/1b9d6bcd-bbfd-4b2d-9b5d-ab8dfbbd4bed_0.heic";

    #[test]
    fn offers_the_senders_name() {
        assert_eq!(suggested_save_name(Some("IMG_4821.HEIC"), CACHED), "IMG_4821.HEIC");
    }

    #[test]
    fn drops_directory_parts_of_the_senders_name() {
        assert_eq!(suggested_save_name(Some("../../.ssh/IMG_1.jpeg"), CACHED), "IMG_1.jpeg");
        assert_eq!(suggested_save_name(Some("C:\\Users\\x\\IMG_2.jpeg"), CACHED), "IMG_2.jpeg");
    }

    #[test]
    fn falls_back_to_the_cached_file_name() {
        let cached = "1b9d6bcd-bbfd-4b2d-9b5d-ab8dfbbd4bed_0.heic";
        assert_eq!(suggested_save_name(None, CACHED), cached);
        assert_eq!(suggested_save_name(Some("  "), CACHED), cached);
        assert_eq!(suggested_save_name(Some(".."), CACHED), cached);
        assert_eq!(suggested_save_name(Some("photos/"), CACHED), cached);
    }

    #[test]
    fn borrows_the_cached_extension_when_the_name_has_none() {
        assert_eq!(suggested_save_name(Some("image"), CACHED), "image.heic");
    }

    #[test]
    fn says_image_when_nothing_usable_is_left() {
        assert_eq!(suggested_save_name(None, "/"), "image");
    }
}
