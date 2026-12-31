//! A self-contained demo sandbox for exercising the messaging UI without any
//! network or onboarding. Enabled with `BUBBLES_DEMO=1`.
//!
//! It opens an in-memory store, seeds a handful of chats (including one with 50
//! unread, to exercise pagination and the "earlier unread" pill), and hands the
//! messaging UI the no-op [`StubBackend`]. Sends go through the optimistic path
//! and simply land in the in-memory store — nothing leaves the machine, and
//! nothing persists between runs.

use std::sync::Arc;

use crate::power::PowerMonitor;
use crate::protocol::stub::StubBackend;
use crate::protocol::{Backend, Connection, ImClient};
use crate::runtime;
use crate::store::{ChatRef, IncomingMessage, Ingest, Receipt, Store};

/// Our own handle in the demo. Excluded from chat titles; shown as "You".
const ME: &str = "mailto:me@demo.test";
const ALICE: &str = "mailto:Alice";
const BOB: &str = "mailto:Bob";
const CAROL: &str = "mailto:Carol";
const NEWS: &str = "mailto:News Bot";

/// Minutes between messages within a chat.
const STEP: i64 = 60_000;

/// Build a window that drops straight into a seeded, offline messaging UI.
pub fn build_demo_window(app: &adw::Application, _monitor: Arc<PowerMonitor>) -> adw::ApplicationWindow {
    let store = runtime::runtime().block_on(async {
        let store = Store::open_in_memory()
            .await
            .expect("open in-memory demo store");
        seed(&store).await;
        store
    });

    let backend: Arc<dyn Backend> = Arc::new(StubBackend::default());
    let connection = Connection::new(());
    let client = ImClient::new(());
    let handles = vec![ME.to_string(), "tel:+15555550100".to_string()];

    // The group chat with the inline reply, for the screenshot below.
    let trip_id = runtime::runtime()
        .block_on(store.chats())
        .ok()
        .and_then(|chats| chats.into_iter().find(|c| c.display_name.as_deref() == Some("Weekend Trip")))
        .map(|c| c.id);

    let nav = adw::NavigationView::new();
    crate::ui::enter_messaging(&nav, &backend, store, connection, client, handles, &_monitor);

    // Tall enough in screenshot mode that the whole group chat fits without
    // scrolling (a window the compositor isn't drawing doesn't relayout a
    // scroll, so a capture could show a stale position).
    let screenshot = std::env::var("BUBBLES_SCREENSHOT").ok();
    // BUBBLES_DEMO_SIZE=440x800 for the one-pane layout.
    let size = std::env::var("BUBBLES_DEMO_SIZE")
        .ok()
        .and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))))
        .unwrap_or((920, if screenshot.is_some() { 820 } else { 640 }));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Bubbles — Demo")
        .default_width(size.0)
        .default_height(size.1)
        .content(&nav)
        .build();
    if let (Some(path), Some(trip_id)) = (screenshot, trip_id) {
        screenshot_reply_view(app, &window, trip_id, path);
    }
    window
}

/// `BUBBLES_SCREENSHOT=out.png` (with `BUBBLES_DEMO=1`): open the group chat
/// with an inline reply, start replying to a message so the composer's bar
/// shows, save just this window as a PNG, and quit. For checking the reply UI
/// without a real account.
fn screenshot_reply_view(app: &adw::Application, window: &adw::ApplicationWindow, chat_id: i64, path: String) {
    use gtk::prelude::*;
    let app = app.clone();
    let window = window.clone();
    // BUBBLES_SCREENSHOT_VIEW=search:<words> shows a search instead, and
    // =details:<words> the details page of the first chat found.
    if let Some((view, words)) =
        std::env::var("BUBBLES_SCREENSHOT_VIEW").ok().and_then(|v| v.split_once(':').map(|(a, b)| (a.to_string(), b.to_string())))
    {
        let after = |ms, run: Box<dyn FnOnce()>| {
            glib::timeout_add_local_once(std::time::Duration::from_millis(ms), run);
        };
        if view == "folder" {
            let (win, name) = (window.clone(), words.clone());
            after(700, Box::new(move || {
                if let Some(w) = find_widget(win.upcast_ref(), &|w| w.has_css_class("glass")) {
                    let _ = w.activate_action("menu.folder", Some(&name.to_variant()));
                }
            }));
            return after(2500, Box::new(move || {
                save_window(&window, &path);
                app.quit();
            }));
        }
        let win = window.clone();
        after(1200, Box::new(move || {
            if let Some(field) = find_widget(win.upcast_ref(), &|w| w.is::<gtk::SearchEntry>()) {
                field.downcast_ref::<gtk::SearchEntry>().unwrap().set_text(&words);
            }
        }));
        if view == "preferences" {
            let win = window.clone();
            after(2000, Box::new(move || {
                activate_plain(win.upcast_ref(), "menu.preferences");
            }));
            after(3500, Box::new(move || {
                save_window(&window, &path);
                app.quit();
            }));
            return;
        }
        if view == "react" {
            // The reaction menu of the newest message in the group chat.
            let opener = app.clone();
            after(1500, Box::new(move || opener.activate_action("open-chat", Some(&chat_id.to_variant()))));
            let win = window.clone();
            after(3200, Box::new(move || {
                if let Some(row) = find_widget(win.upcast_ref(), &|w| w.has_css_class("can-react")) {
                    let _ = row.activate_action("reaction.open", None);
                }
            }));
            after(4200, Box::new(move || {
                let menu = find_widget(window.upcast_ref(), &|w| {
                    w.is::<gtk::Popover>() && w.is_mapped() && w.parent().is_some_and(|p| p.has_css_class("can-react"))
                });
                save_window(&window, &path);
                match menu {
                    Some(menu) => save_widget(&menu, &path.replace(".png", "-menu.png")),
                    None => eprintln!("screenshot: no reaction menu"),
                }
                app.quit();
            }));
            return;
        }
        if view == "voice" || view == "recorded" || view == "open" || view == "listen" {
            let press = |ms, test: Box<dyn Fn(&gtk::Widget) -> bool>| {
                let win = window.clone();
                after(ms, Box::new(move || match find_widget(win.upcast_ref(), &*test) {
                    Some(b) => b.downcast_ref::<gtk::Button>().unwrap().emit_clicked(),
                    None => eprintln!("screenshot: button not found"),
                }));
            };
            press(2200, Box::new(|w| w.has_css_class("search-row")));
            if view == "listen" {
                // As if the second piece of the transcript was clicked.
                let win = window.clone();
                after(3000, Box::new(move || {
                    match find_widget(win.upcast_ref(), &|w| w.has_css_class("transcript")) {
                        Some(l) => { l.emit_by_name::<bool>("activate-link", &[&"3300"]); }
                        None => eprintln!("screenshot: no transcript"),
                    }
                }));
            } else if view != "open" {
                press(3000, Box::new(|w| w.has_css_class("mic")));
            }
            if view == "recorded" {
                press(4300, Box::new(|w| w.tooltip_text().as_deref() == Some("Stop and Listen")));
            }
        }
        if view == "details" || view == "export" {
            let press = |win: &adw::ApplicationWindow, test: &dyn Fn(&gtk::Widget) -> bool| {
                match find_widget(win.upcast_ref(), test) {
                    Some(b) => b.downcast_ref::<gtk::Button>().unwrap().emit_clicked(),
                    None => eprintln!("screenshot: button not found"),
                }
            };
            let win = window.clone();
            after(2200, Box::new(move || press(&win, &|w| w.has_css_class("search-row"))));
            let win = window.clone();
            after(3200, Box::new(move || press(&win, &|w| w.tooltip_text().is_some_and(|t| t.starts_with("Photos,")))));
            if view == "export" {
                let win = window.clone();
                after(4000, Box::new(move || {
                    press(&win, &|w| w.downcast_ref::<gtk::Button>().is_some_and(|b| b.label().as_deref() == Some("Export…")))
                }));
            }
        }
        let wait = std::env::var("BUBBLES_SCREENSHOT_WAIT").ok().and_then(|w| w.parse().ok()).unwrap_or(5000);
        after(wait, Box::new(move || {
            // Nothing can be captured while a redraw is due, as it often is
            // when a video plays: try again until it works.
            let tries = std::cell::Cell::new(0);
            glib::timeout_add_local(std::time::Duration::from_millis(7), move || {
                tries.set(tries.get() + 1);
                let _ = std::fs::remove_file(&path);
                save_window(&window, &path);
                if std::path::Path::new(&path).exists() || tries.get() > 300 {
                    app.quit();
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            });
        }));
        return;
    }
    glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
        app.activate_action("open-chat", Some(&chat_id.to_variant()));
        // Opening a chat with unread messages marks them read and rebuilds
        // the timeline; let that settle before scrolling.
        glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
            // Jump to Bob's reply (the newest message, so the view parks at
            // the bottom), then start a reply of our own so the composer's
            // bar shows: the view should stay pinned to the bottom.
            activate_in_tree(window.upcast_ref(), "msg.jump", &"demo-trip-6".to_variant());
            let target = ("demo-trip-3".to_string(), "Carol".to_string(), "I'll bring snacks 🍫".to_string(), false);
            activate_in_tree(window.upcast_ref(), "msg.reply", &target.to_variant());
            glib::timeout_add_local_once(std::time::Duration::from_millis(1000), move || {
                save_window(&window, &path);
                app.quit();
            });
        });
    });
}

fn save_window(window: &adw::ApplicationWindow, path: &str) {
    use gtk::prelude::*;
    save_widget(window.upcast_ref(), path);
}

pub(crate) fn save_widget(window: &gtk::Widget, path: &str) {
    use gtk::prelude::*;
    let (w, h) = (f64::from(window.width()), f64::from(window.height()));
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, w, h);
    match (snapshot.to_node(), window.native().and_then(|n| n.renderer())) {
        (Some(node), Some(renderer)) => {
            if let Err(e) = renderer.render_texture(&node, None).save_to_png(path) {
                eprintln!("screenshot: {e}");
            }
        }
        _ => eprintln!("screenshot: nothing rendered"),
    }
}

/// The first visible widget in `root`'s tree that passes `test`.
fn find_widget(root: &gtk::Widget, test: &dyn Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    use gtk::prelude::*;
    if root.is_visible() && test(root) {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_widget(&c, test) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

/// Activate `action` from the first widget in `root`'s tree that can see it
/// (the "msg" group lives on the split view, below the window).
/// Activate `action`, which takes no argument, wherever it's defined.
fn activate_plain(root: &gtk::Widget, action: &str) -> bool {
    use gtk::prelude::*;
    find_widget(root, &|w| w.activate_action(action, None).is_ok()).is_some()
}

fn activate_in_tree(root: &gtk::Widget, action: &str, arg: &glib::Variant) -> bool {
    use gtk::prelude::*;
    if root.activate_action(action, Some(arg)).is_ok() {
        return true;
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if activate_in_tree(&c, action, arg) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

async fn seed(store: &Store) {
    let now = now_ms();
    let hour = 3_600_000i64;

    // --- News feed: 5 read + 50 unread = 55 total; the headline test case for
    //     pagination + the "earlier unread" pill. Newest chat, so it's on top.
    let mut news: Vec<(bool, &str, String)> = Vec::with_capacity(55);
    // BUBBLES_DEMO_NEWS: how many, to try long chats.
    let count = std::env::var("BUBBLES_DEMO_NEWS").ok().and_then(|n| n.parse().ok()).unwrap_or(55).max(50);
    for i in 1..=count {
        news.push((false, NEWS, format!("News item #{i} — lorem ipsum dolor sit amet.")));
    }
    let news: Vec<(bool, &str, &str)> =
        news.iter().map(|(m, s, t)| (*m, *s, t.as_str())).collect();
    seed_chat(store, "news", &[NEWS], None, now - STEP, &news, count - 50, false, &[]).await;

    // --- Texts: one answered, a verification code and a scam.
    let sms: &[(bool, &str, &str)] = &[
        (false, "tel:+15555550123", "Hi, this is the bike shop. Your wheel is ready"),
        (true, ME, "Great, I'll come by at 5"),
        (false, "tel:+15555550123", "We close at 6, see you then"),
        (true, ME, "Thanks!"),
    ];
    seed_chat(store, "shop", &["tel:+15555550123"], None, now - 2 * hour, sms, 4, false, &[]).await;
    let code: &[(bool, &str, &str)] = &[(false, "tel:22395", "Your verification code is 482913. Don't share it.")];
    seed_chat(store, "code", &["tel:22395"], None, now - hour, code, 0, false, &[]).await;
    let scam: &[(bool, &str, &str)] =
        &[(false, "tel:+15555550166", "E-ZPass: You have an unpaid toll balance. Pay now: ezpass-pay.top/i")];
    seed_chat(store, "scam", &["tel:+15555550166"], None, now - 2 * hour, scam, 0, false, &[]).await;

    // --- Group chat with one unread; exercises sender names + group avatars.
    let trip: &[(bool, &str, &str)] = &[
        (false, ALICE, "Who's driving Saturday?"),
        (true, ME, "I can drive if we leave by 9"),
        (false, BOB, "Works for me"),
        (false, CAROL, "I'll bring snacks 🍫"),
        (true, ME, "Perfect, see you all then"),
        (false, ALICE, "Actually can we make it 9:30?"),
        (false, BOB, "+1 for 9:30"),
    ];
    seed_chat(
        store,
        "trip",
        &[ALICE, BOB, CAROL],
        Some("Weekend Trip"),
        now - 2 * hour,
        trip,
        6,
        false,
        // Inline replies: our "Perfect, see you all then" answers Carol, and
        // Bob's "+1 for 9:30" answers Alice's question.
        &[(4, 3), (6, 5)],
    )
    .await;

    // --- 1:1 with two unread at the tail; first-unread lands inside the initial
    //     page, so the divider shows inline on open (no pill).
    let alice: &[(bool, &str, &str)] = &[
        (false, ALICE, "Hey! Are we still on for lunch?"),
        (true, ME, "Yes! 12:30 at the usual spot?"),
        (false, ALICE, "Perfect"),
        (true, ME, "Great, see you there"),
        (false, ALICE, "Running 5 min late, sorry!"),
        (true, ME, "No worries 🙂"),
        (false, ALICE, "Here now, grabbing a table"),
        (false, ALICE, "Got the window seat"),
    ];
    seed_chat(store, "alice", &[ALICE], None, now - 5 * hour, alice, 6, false, &[]).await;

    // --- 1:1 fully read, ending on our own message with a Read receipt.
    let bob: &[(bool, &str, &str)] = &[
        (false, BOB, "Did you see the game last night?"),
        (true, ME, "Yeah, what a finish"),
        (false, BOB, "Unreal. Same time next week?"),
        (true, ME, "I'm in"),
        (false, BOB, "👍"),
        (true, ME, "Bringing the good snacks this time"),
    ];
    seed_chat(store, "bob", &[BOB], None, now - 26 * hour, bob, 6, true, &[]).await;

    // --- Photos, a link and a file, for search and the details page.
    let carol: &[(bool, &str, &str)] = &[
        (false, CAROL, "\u{fffc}"),
        (false, CAROL, "The cabin for lunch by the lake: https://www.example.com/cabins/lakeside"),
        (true, ME, "\u{fffc}"),
        (false, CAROL, "Signed the lease, thanks!"),
    ];
    seed_chat(store, "carol", &[CAROL], None, now - 80 * hour, carol, 4, false, &[]).await;
    let icon = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons/hicolor/256x256/apps/io.github.shotnine.Bubbles.png");
    let file = |name: &str, mime: &str, path: Option<&str>| crate::store::AttachmentRecord {
        guid: Some(format!("demo-{name}")),
        mime: Some(mime.into()),
        name: Some(name.into()),
        total_bytes: Some(182_000),
        local_path: path.map(String::from),
        ..Default::default()
    };
    let photos = vec![file("lake.png", "image/png", Some(icon)), file("Lunch.heic", "image/heic", None)];
    for (guid, attachments) in
        [("demo-carol-0", photos), ("demo-carol-2", vec![file("Lunch menu.pdf", "application/pdf", None)])]
    {
        let _ = store.apply(Ingest::Attachments { guid: guid.into(), attachments }).await;
    }
    let voice = glib::user_runtime_dir().join("bubbles-demo-voice.caf");
    let hum: Vec<i16> = (0..crate::voice::RATE * 7).map(|i| ((i as f32 * 0.06).sin() * 3000.0) as i16).collect();
    let saved = voice.clone();
    let _ = tokio::task::spawn_blocking(move || crate::voice::save(&hum, &saved)).await;
    for (guid, id) in [("demo-carol-1", "in"), ("demo-carol-3", "out")] {
        let mut att = file(crate::voice::NAME, "application/octet-stream", voice.to_str());
        att.guid = Some(format!("demo-voice-{id}"));
        let _ = store.apply(Ingest::Attachments { guid: guid.into(), attachments: vec![att] }).await;
    }
    let said = crate::store::Segment { from_ms: 0, to_ms: 7000, text: "Hey, I got the keys! The cabin is ours from Friday.".into() };
    let _ = store.set_transcript("demo-voice-in".into(), vec![said]).await;
    // Real speech: BUBBLES_DEMO_MEDIA is a folder with voice.wav and video.mp4.
    if let Some(dir) = std::env::var_os("BUBBLES_DEMO_MEDIA").map(std::path::PathBuf::from) {
        let talk: &[(bool, &str, &str)] = &[(false, ALICE, "\u{fffc}"), (false, ALICE, "\u{fffc}"), (false, ALICE, "Watch the speech"), (false, ALICE, "Speech: https://github.com/rust-lang/rust")];
        seed_chat(store, "talk", &[ALICE, BOB], None, now - 90 * hour, talk, 3, false, &[]).await;
        for (n, name, mime) in [(0, "voice.wav", "audio/wav"), (1, "video.mp4", "video/mp4"), (2, "photo.png", "image/png")] {
            let mut att = file(name, mime, dir.join(name).to_str());
            // The video as if it had just arrived: without a guid.
            att.guid = (n == 0).then(|| format!("demo-talk-{name}"));
            let _ = store.apply(Ingest::Attachments { guid: format!("demo-talk-{n}"), attachments: vec![att] }).await;
        }
        let piece = |from_ms, to_ms, text: &str| crate::store::Segment { from_ms, to_ms, text: text.into() };
        let said = vec![
            piece(300, 3300, "And so, my fellow Americans,"),
            piece(3300, 8200, "ask not what your country can do for you,"),
            piece(8200, 11000, "ask what you can do for your country."),
        ];
        let _ = store.set_transcript("demo-talk-voice.wav".into(), said).await;
    }
    // Two sounds and two videos to play one after the other, if they are there.
    if let Some(dir) = std::env::var_os("BUBBLES_DEMO_MEDIA").map(std::path::PathBuf::from).filter(|d| d.join("next1.wav").exists()) {
        seed_chat(store, "next", &[ALICE, CAROL], None, now, &[(false, ALICE, "\u{fffc}"); 4], 4, false, &[]).await;
        for (n, name, mime) in [(0, "next1.wav", "audio/wav"), (1, "next2.wav", "audio/wav"), (2, "next1.mp4", "video/mp4"), (3, "next2.mp4", "video/mp4")] {
            let mut att = file(name, mime, dir.join(name).to_str());
            att.guid = Some(format!("demo-{name}"));
            let _ = store.apply(Ingest::Attachments { guid: format!("demo-next-{n}"), attachments: vec![att] }).await;
        }
    }
    let cloud = |name: &str| crate::store::CloudAttachmentMeta {
        guid: format!("demo-{name}"),
        record_id: name.into(),
        ..Default::default()
    };
    let _ = store.put_cloud_attachments(vec![cloud("Lunch.heic"), cloud("Lunch menu.pdf")], vec![]).await;
    seed_reactions(store).await;
    // Three pinned, one of them with something unread.
    if std::env::var_os("BUBBLES_DEMO_NOPINS").is_none() {
        let chats = store.chats().await.unwrap_or_default();
        for key in [ALICE, BOB, CAROL] {
            if let Some(chat) = chats.iter().find(|c| !c.is_group && c.participants.iter().any(|p| p.eq_ignore_ascii_case(key))) {
                let _ = store.set_chat_pinned(chat.id, true).await;
            }
        }
    }
}

/// Every kind of reaction, on others' messages and on one of ours.
async fn seed_reactions(store: &Store) {
    let sticker = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons/hicolor/256x256/apps/io.github.shotnine.Bubbles.png");
    for (n, (target, sender, code, detail)) in [
        ("demo-trip-1", BOB, 2001, None),
        ("demo-trip-1", CAROL, 2006, Some("🎉")),
        ("demo-trip-3", ME, 2006, Some("😋")),
        ("demo-trip-3", ALICE, 2000, None),
        ("demo-trip-5", BOB, 1000, Some(sticker)),
        ("demo-talk-1", BOB, 2000, None),
    ]
    .into_iter()
    .enumerate()
    {
        let _ = store
            .apply(Ingest::Tapback(crate::store::Tapback {
                guid: format!("demo-react-{n}"),
                chat: ChatRef {
                    participants: if target.starts_with("demo-talk") {
                        vec![ME.into(), ALICE.into(), BOB.into()]
                    } else {
                        vec![ME.into(), ALICE.into(), BOB.into(), CAROL.into()]
                    },
                    display_name: target.starts_with("demo-trip").then(|| "Weekend Trip".into()),
                    service: Some("iMessage".into()),
                },
                sender: Some(sender.into()),
                is_from_me: sender == ME,
                date: 1,
                associated_guid: target.into(),
                associated_part: Some("0".into()),
                associated_type: code,
                detail: detail.map(String::from),
            }))
            .await;
    }
}

async fn seed_chat(
    store: &Store,
    tag: &str,
    others: &[&str],
    display: Option<&str>,
    last_at: i64,
    msgs: &[(bool, &str, &str)],
    read_count: usize,
    read_receipt_last_sent: bool,
    replies: &[(usize, usize)],
) {
    let mut participants: Vec<String> = others.iter().map(|s| s.to_string()).collect();
    participants.push(ME.to_string());
    let chat = ChatRef {
        participants: participants.clone(),
        display_name: display.map(|s| s.to_string()),
        service: Some(if others.iter().all(|o| o.starts_with("tel:")) { "SMS" } else { "iMessage" }.into()),
    };

    let n = msgs.len() as i64;
    let base = last_at - (n - 1).max(0) * STEP;
    let mut last_sent: Option<(String, i64)> = None;

    for (i, (from_me, sender, text)) in msgs.iter().enumerate() {
        let date = base + i as i64 * STEP;
        let guid = format!("demo-{tag}-{i}");
        // An inline reply: (this message, the one it answers).
        let reply_to = replies.iter().find(|(m, _)| *m == i).map(|(_, to)| *to);
        let im = IncomingMessage {
            guid: guid.clone(),
            chat: chat.clone(),
            sender: Some(if *from_me { ME.to_string() } else { sender.to_string() }),
            is_from_me: *from_me,
            text: Some(text.to_string()),
            service: chat.service.clone(),
            date,
            reply_to_guid: reply_to.map(|to| format!("demo-{tag}-{to}")),
            reply_part: reply_to.map(|to| format!("0:0:{}", msgs[to].2.encode_utf16().count())),
            ..Default::default()
        };
        let _ = store.apply(Ingest::Message(im)).await;
        if *from_me {
            last_sent = Some((guid, date));
        }
    }

    // Resolve the chat id by its normalized key to mark the read run.
    let key = chat.key();
    let chats = store.chats().await.unwrap_or_default();
    if let Some(c) = chats.iter().find(|c| c.key == key) {
        if read_count > 0 {
            let cutoff = base + (read_count as i64 - 1) * STEP;
            let _ = store.mark_read_through(c.id, cutoff).await;
        }
    }

    if read_receipt_last_sent {
        if let Some((guid, date)) = last_sent {
            let _ = store
                .apply(Ingest::Receipt(Receipt::Read { guid, date: date + 30_000 }))
                .await;
        }
    }
}
