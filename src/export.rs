//! Export chats to a folder: a web page that looks like the conversation,
//! plain text, or JSON, each with every timestamp, and optionally the photos
//! and files (fetched from iCloud when they aren't on this computer).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::protocol::Backend;
use crate::store::{live_tapbacks, Contact, MessageLinkPreview, Store, StoredAttachment, StoredMessage};

/// Files fetched and copied at the same time.
const AT_ONCE: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Web,
    Text,
    Json,
}

impl Format {
    fn file_name(self) -> &'static str {
        match self {
            Format::Web => "index.html",
            Format::Text => "messages.txt",
            Format::Json => "messages.json",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChatToExport {
    pub id: i64,
    pub title: String,
    pub is_group: bool,
    pub participants: Vec<String>,
}

pub struct Job {
    pub chats: Vec<ChatToExport>,
    pub format: Format,
    pub media: bool,
    /// The folder to make the export's own folder in.
    pub into: PathBuf,
    pub handles: Vec<String>,
    pub contacts: Vec<Contact>,
}

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub chat: String,
    pub chats_done: usize,
    pub files_done: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Done {
    pub folder: PathBuf,
    pub messages: usize,
    pub files: usize,
    /// Files that could not be had, from iCloud or this computer.
    pub missing: usize,
}

/// Why an export stopped. What it had written is removed again.
#[derive(Debug, PartialEq)]
pub enum Stopped {
    Cancelled,
    Failed(String),
}

fn failed(what: &str, e: impl std::fmt::Display) -> Stopped {
    Stopped::Failed(format!("{what}: {e}"))
}

/// One attachment as exported.
#[derive(Clone, Debug, Default)]
struct File {
    name: String,
    mime: String,
    bytes: Option<i64>,
    /// Path within the chat's folder.
    path: Option<String>,
    audio: bool,
    /// A copy that browsers can show or play, when they can't do so with this.
    shown: Option<String>,
    /// What is said in it, if it was transcribed.
    said: Option<String>,
    /// Why there is no file.
    note: &'static str,
}

struct Line {
    m: StoredMessage,
    who: String,
    reactions: Vec<(String, String)>,
    reply: Option<(String, String)>,
    link: Option<MessageLinkPreview>,
    files: Vec<File>,
}

/// Export everything in `job`. Tells `progress` as it goes and stops soon
/// after `cancel` is set.
pub async fn run(
    job: Job,
    store: Store,
    backend: Arc<dyn Backend>,
    progress: async_channel::Sender<Progress>,
    cancel: Arc<AtomicBool>,
) -> Result<Done, Stopped> {
    let today = time(now_ms(), "%Y-%m-%d");
    let name = match &job.chats[..] {
        [one] => format!("{} {today}", one.title),
        many => format!("{} chats {today}", many.len()),
    };
    let folder = new_folder(&job.into, &name).map_err(|e| failed("Cannot make the folder", e))?;
    let result = write_all(&job, &store, backend, &progress, &cancel, &folder).await;
    if result.is_err() {
        // Only what this export made itself.
        if let Err(e) = std::fs::remove_dir_all(&folder) {
            log::warn!("could not remove the unfinished export: {e}");
        }
    }
    result
}

async fn write_all(
    job: &Job,
    store: &Store,
    backend: Arc<dyn Backend>,
    progress: &async_channel::Sender<Progress>,
    cancel: &Arc<AtomicBool>,
    folder: &Path,
) -> Result<Done, Stopped> {
    let mut done = Done { folder: folder.to_path_buf(), ..Default::default() };
    let mut index: Vec<(String, String, usize)> = Vec::new();
    for (n, chat) in job.chats.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Stopped::Cancelled);
        }
        let mut at = Progress { chat: chat.title.clone(), chats_done: n, files_done: done.files + done.missing };
        let _ = progress.try_send(at.clone());
        let dir = if job.chats.len() == 1 {
            folder.to_path_buf()
        } else {
            new_folder(folder, &chat.title).map_err(|e| failed("Cannot make a folder", e))?
        };
        let mut lines = read_chat(job, store, chat).await?;
        done.messages += lines.len();
        if job.media {
            save_files(&mut lines, &dir, job.format, store, backend.clone(), cancel, |ok| {
                if ok { done.files += 1 } else { done.missing += 1 }
                at.files_done += 1;
                let _ = progress.try_send(at.clone());
            })
            .await?;
        }
        let text = match job.format {
            Format::Web => to_html(chat, &lines),
            Format::Text => to_text(chat, &lines),
            Format::Json => to_json(chat, &lines, &job.handles, &job.contacts),
        };
        std::fs::write(dir.join(job.format.file_name()), text).map_err(|e| failed("Cannot write the messages", e))?;
        let sub = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        index.push((chat.title.clone(), sub, lines.len()));
    }
    if job.chats.len() > 1 && job.format == Format::Web {
        std::fs::write(folder.join("index.html"), index_html(&index)).map_err(|e| failed("Cannot write the list", e))?;
    }
    Ok(done)
}

async fn read_chat(job: &Job, store: &Store, chat: &ChatToExport) -> Result<Vec<Line>, Stopped> {
    let unreadable = |e: anyhow::Error| failed("Cannot read the messages", format!("{e:#}"));
    let name = |address: Option<&str>, me: bool| match address {
        _ if me => "You".to_string(),
        Some(a) => crate::contacts::participant_display_name(a, &job.handles, &job.contacts),
        None => "Unknown".to_string(),
    };
    let messages = store.messages_from(chat.id, None).await.map_err(unreadable)?;
    let messages: Vec<StoredMessage> = messages.into_iter().filter(|m| m.associated_guid.is_none()).collect();

    let mut links: HashMap<String, MessageLinkPreview> = HashMap::new();
    let guids: Vec<String> = messages.iter().map(|m| m.guid.clone()).collect();
    for some in guids.chunks(500) {
        let found = store.message_link_previews_for(some.to_vec()).await.map_err(unreadable)?;
        links.extend(found.into_values().filter(|p| !p.is_placeholder).map(|p| (p.message_guid.clone(), p)));
    }
    let mut reactions: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for r in live_tapbacks(&store.tapbacks_for_chat(chat.id).await.map_err(unreadable)?) {
        let what = match r.reaction_index {
            i @ 0..=5 => ["❤️", "👍", "👎", "😂", "‼️", "❓"][i as usize].to_string(),
            crate::store::EMOJI_REACTION => r.detail.unwrap_or_else(|| "?".into()),
            _ => "sticker".into(),
        };
        reactions.entry(r.target_guid).or_default().push((name(r.sender.as_deref(), r.is_from_me), what));
    }

    Ok(messages
        .into_iter()
        .map(|m| {
            let mut reactions = reactions.remove(&m.guid).unwrap_or_default();
            reactions.sort();
            Line {
                who: name(m.sender.as_deref(), m.is_from_me),
                reactions,
                reply: m.reply_preview.as_ref().map(|r| {
                    let text = clean(r.text.as_deref());
                    let text = if text.is_empty() { "Attachment".into() } else { text };
                    (name(r.sender.as_deref(), r.is_from_me), text)
                }),
                link: links.remove(&m.guid),
                files: m
                    .attachments
                    .iter()
                    .map(|a| File {
                        name: a.name.clone().unwrap_or_else(|| "attachment".into()),
                        mime: a.mime.clone().unwrap_or_default(),
                        bytes: a.total_bytes,
                        said: a.transcript.as_ref().map(|t| crate::store::Segment::whole(t)).filter(|t| !t.is_empty()),
                        audio: a.is_audio(),
                        note: "not included",
                        ..Default::default()
                    })
                    .collect(),
                m,
            }
        })
        .collect())
}

// --- files ---

/// Put the attachments of `lines` in `media/`, calling `each` for every one
/// with whether it worked.
async fn save_files(
    lines: &mut [Line],
    dir: &Path,
    format: Format,
    store: &Store,
    backend: Arc<dyn Backend>,
    cancel: &AtomicBool,
    mut each: impl FnMut(bool),
) -> Result<(), Stopped> {
    let media = dir.join("media");
    let mut used = HashSet::new();
    let mut waiting = Vec::new();
    for (l, line) in lines.iter().enumerate() {
        for (f, att) in line.m.attachments.iter().enumerate() {
            let name = file_name(line.m.date, att, &mut used);
            waiting.push((l, f, att.clone(), name, line.m.date));
        }
    }
    if waiting.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(&media).map_err(|e| failed("Cannot make the media folder", e))?;
    waiting.reverse(); // popped from the end: oldest first
    let mut running = tokio::task::JoinSet::new();
    loop {
        while running.len() < AT_ONCE {
            let Some((l, f, att, name, date)) = waiting.pop() else { break };
            let (store, backend, media) = (store.clone(), backend.clone(), media.clone());
            running.spawn(async move {
                let result = save_file(att, &name, date, &media, format, &store, &*backend).await;
                (l, f, name, result)
            });
        }
        // Wakes up now and then to notice a cancel during a long download.
        let next = tokio::time::timeout(std::time::Duration::from_millis(200), running.join_next()).await;
        if cancel.load(Ordering::Relaxed) {
            running.shutdown().await;
            return Err(Stopped::Cancelled);
        }
        let Ok(next) = next else { continue };
        let Some(next) = next else { return Ok(()) };
        let Ok((l, f, name, result)) = next else {
            each(false);
            continue;
        };
        let file = &mut lines[l].files[f];
        match result {
            Ok(shown) => {
                file.path = Some(format!("media/{name}"));
                file.shown = shown.map(|s| format!("media/{s}"));
                file.bytes = std::fs::metadata(media.join(&name)).ok().map(|m| m.len() as i64).or(file.bytes);
                each(true);
            }
            Err(Missing::Gone) => {
                file.note = "no longer available";
                each(false);
            }
            Err(Missing::Disk(e)) => {
                running.shutdown().await;
                return Err(failed("Cannot save the files", e));
            }
        }
    }
}

enum Missing {
    /// Not on this computer and not to be had from iCloud.
    Gone,
    /// The export folder can't be written: no use going on.
    Disk(std::io::Error),
}

/// Copy one attachment to `media/name`. Returns the name of a JPEG version
/// made next to it, if browsers need one.
async fn save_file(
    att: StoredAttachment,
    name: &str,
    date: i64,
    media: &Path,
    format: Format,
    store: &Store,
    backend: &dyn Backend,
) -> Result<Option<String>, Missing> {
    let local = att.local_path.as_ref().map(PathBuf::from).filter(|p| p.is_file());
    let from = match local {
        Some(path) => path,
        None => {
            let path = backend.download_cloud_attachment(&att).await.map_err(|e| {
                log::warn!("export: an attachment could not be downloaded: {e}");
                Missing::Gone
            })?;
            if let Some(guid) = att.guid.clone() {
                let _ = store.set_attachment_path(guid, path.to_string_lossy().into_owned()).await;
            }
            path
        }
    };
    let to = media.join(name);
    let lower = name.to_lowercase();
    if format == Format::Web && (lower.ends_with(".caf") || lower.ends_with(".amr")) {
        tokio::fs::copy(&from, &to).await.map_err(Missing::Disk)?;
        set_time(&to, date);
        let mp3 = format!("{name}.mp3");
        return Ok(match crate::speech::to_mp3(&to, &media.join(&mp3)).await {
            Ok(()) => Some(mp3),
            Err(e) => {
                log::warn!("export: no MP3 of a sound: {e:#}");
                None
            }
        });
    }
    let heic = format == Format::Web && is_heic(&att, name);
    let jpeg = heic.then(|| format!("{name}.jpg"));
    let jpeg_to = jpeg.as_ref().map(|j| media.join(j));
    tokio::task::spawn_blocking(move || {
        // Shares the blocks where the file system can, so takes no extra room.
        std::fs::copy(&from, &to).map_err(Missing::Disk)?;
        set_time(&to, date);
        let made = jpeg_to.is_some_and(|jpeg_to| match save_jpeg(&to, &jpeg_to) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("export: no JPEG of a photo: {e}");
                false
            }
        });
        Ok(jpeg.filter(|_| made))
    })
    .await
    .map_err(|_| Missing::Gone)?
}

fn set_time(file: &Path, date: i64) {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_millis(date.max(0) as u64);
    if let Ok(file) = std::fs::File::options().write(true).open(file) {
        let _ = file.set_modified(when);
    }
}

fn is_heic(att: &StoredAttachment, name: &str) -> bool {
    let name = name.to_lowercase();
    att.mime.as_deref().is_some_and(|m| m.starts_with("image/hei")) || name.ends_with(".heic") || name.ends_with(".heif")
}

fn save_jpeg(from: &Path, to: &Path) -> Result<(), String> {
    use gtk::gdk_pixbuf::{Colorspace, Pixbuf};
    let photo = crate::image::decode_heic_to_rgba(from).map_err(|e| format!("{e:?}"))?;
    let rgb: Vec<u8> = photo.pixels.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let (w, h) = (photo.width as i32, photo.height as i32);
    let pixbuf = Pixbuf::from_bytes(&glib::Bytes::from_owned(rgb), Colorspace::Rgb, false, 8, w, h, w * 3);
    pixbuf.savev(to, "jpeg", &[("quality", "88")]).map_err(|e| e.to_string())
}

/// "2024-06-15_13-30-05_IMG_0042.HEIC": sorts by time, safe in any file system
/// and in a link.
fn file_name(date: i64, att: &StoredAttachment, used: &mut HashSet<String>) -> String {
    let given = att.name.as_deref().unwrap_or("attachment");
    let mut safe: String =
        given.chars().map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' }).collect();
    if safe.len() > 100 {
        safe = safe.split_off(safe.len() - 100); // the end has the extension
    }
    let base = format!("{}_{safe}", time(date, "%Y-%m-%d_%H-%M-%S"));
    let mut name = base.clone();
    let mut n = 2;
    // Some file systems don't tell upper from lower case.
    while !used.insert(name.to_lowercase()) {
        name = match base.rsplit_once('.') {
            Some((stem, ext)) => format!("{stem}-{n}.{ext}"),
            None => format!("{base}-{n}"),
        };
        n += 1;
    }
    name
}

/// Make a new folder called `name`, or "name 2" and so on if that's taken.
/// Only the user can open it.
fn new_folder(into: &Path, name: &str) -> std::io::Result<PathBuf> {
    use crate::private_fs::Private;
    let safe: String = name
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '-' } else { c })
        .take(60)
        .collect();
    let safe = match safe.trim_matches(|c: char| c == '.' || c.is_whitespace()) {
        "" => "Chat",
        s => s,
    };
    for n in 1.. {
        let path = into.join(if n == 1 { safe.to_string() } else { format!("{safe} {n}") });
        match std::fs::DirBuilder::new().private().create(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            made => return made.map(|()| path),
        }
    }
    unreachable!()
}

// --- the three formats ---

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn time(ms: i64, format: &str) -> String {
    glib::DateTime::from_unix_local(ms.div_euclid(1000))
        .and_then(|t| t.format(format))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Date, time and distance from UTC, which unlike "PST" has only one meaning.
const WITH_ZONE: &str = "%Y-%m-%d %H:%M:%S %:z";

fn iso(ms: i64) -> String {
    time(ms, "%Y-%m-%dT%H:%M:%S%:z")
}

/// Text without the marks that stand for attachments.
fn clean(text: Option<&str>) -> String {
    text.unwrap_or_default().replace('\u{fffc}', "").trim().to_string()
}

fn size(bytes: Option<i64>) -> String {
    bytes.filter(|b| *b > 0).map(|b| glib::format_size(b as u64).to_string()).unwrap_or_default()
}

fn address(a: &str) -> &str {
    a.strip_prefix("mailto:").or_else(|| a.strip_prefix("tel:")).unwrap_or(a)
}

fn to_text(chat: &ChatToExport, lines: &[Line]) -> String {
    let mut out = format!(
        "{}\nParticipants: {}\nExported: {}\nMessages: {}\n\n",
        chat.title,
        chat.participants.iter().map(|p| address(p)).collect::<Vec<_>>().join(", "),
        time(now_ms(), WITH_ZONE),
        lines.len()
    );
    for line in lines {
        let text = clean(line.m.text.as_deref());
        let _ = write!(out, "[{}] {}:", time(line.m.date, WITH_ZONE), line.who);
        if let Some((who, quote)) = &line.reply {
            let _ = write!(out, " (replying to {who}: \"{}\")", quote.replace('\n', " "));
        }
        if let Some(subject) = line.m.subject.as_deref().filter(|s| !s.is_empty()) {
            let _ = write!(out, " <{subject}>");
        }
        if !text.is_empty() {
            let _ = write!(out, " {}", text.replace('\n', "\n    "));
        }
        out.push('\n');
        for f in &line.files {
            let what = [f.mime.clone(), size(f.bytes)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
            let at = f.path.as_deref().unwrap_or(f.note);
            let _ = writeln!(out, "    [attachment: {} ({what}) {at}]", f.name);
            if let Some(said) = &f.said {
                let _ = writeln!(out, "    [transcript: {said}]");
            }
        }
        if !line.reactions.is_empty() {
            let all: Vec<String> = line.reactions.iter().map(|(who, what)| format!("{what} {who}")).collect();
            let _ = writeln!(out, "    [reactions: {}]", all.join(", "));
        }
        for status in status(&line.m, WITH_ZONE) {
            let _ = writeln!(out, "    [{status}]");
        }
    }
    out
}

/// What became of a message we sent.
fn status(m: &StoredMessage, format: &str) -> Vec<String> {
    if !m.is_from_me {
        return vec![];
    }
    if m.send_error.is_some() {
        return vec!["Not delivered".into()];
    }
    let mut all = Vec::new();
    if let Some(t) = m.date_delivered.filter(|t| *t > 0) {
        all.push(format!("Delivered {}", time(t, format)));
    }
    if let Some(t) = m.date_read.filter(|t| *t > 0) {
        all.push(format!("Read {}", time(t, format)));
    }
    all
}

fn json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_or_null(s: Option<&str>) -> String {
    s.map_or("null".into(), json)
}

fn to_json(chat: &ChatToExport, lines: &[Line], handles: &[String], contacts: &[Contact]) -> String {
    let people: Vec<String> = chat
        .participants
        .iter()
        .map(|p| {
            let me = handles.iter().any(|h| h.eq_ignore_ascii_case(p));
            let name = crate::contacts::participant_display_name(p, handles, contacts);
            format!("{{\"address\": {}, \"name\": {}, \"is_me\": {me}}}", json(address(p)), json(&name))
        })
        .collect();
    let mut out = format!(
        "{{\n\"chat\": {},\n\"is_group\": {},\n\"participants\": [{}],\n\"exported_at\": {},\n\"messages\": [",
        json(&chat.title),
        chat.is_group,
        people.join(", "),
        json(&iso(now_ms()))
    );
    for (i, line) in lines.iter().enumerate() {
        let m = &line.m;
        let when = |t: Option<i64>| json_or_null(t.filter(|t| *t > 0).map(iso).as_deref());
        let files: Vec<String> = line
            .files
            .iter()
            .map(|f| {
                format!(
                    "{{\"name\": {}, \"type\": {}, \"bytes\": {}, \"file\": {}, \"transcript\": {}}}",
                    json(&f.name),
                    json(&f.mime),
                    f.bytes.map_or("null".into(), |b| b.to_string()),
                    json_or_null(f.path.as_deref()),
                    json_or_null(f.said.as_deref())
                )
            })
            .collect();
        let reactions: Vec<String> = line
            .reactions
            .iter()
            .map(|(who, what)| format!("{{\"by\": {}, \"reaction\": {}}}", json(who), json(what)))
            .collect();
        let link = line.link.as_ref().map_or("null".to_string(), |l| {
            let url = l.url.as_deref().or(l.original_url.as_deref());
            format!("{{\"url\": {}, \"title\": {}}}", json_or_null(url), json_or_null(l.title.as_deref()))
        });
        let _ = write!(
            out,
            "{}\n{{\"id\": {}, \"date\": {}, \"date_ms\": {}, \"from\": {}, \"address\": {}, \"is_from_me\": {}, \
             \"text\": {}, \"subject\": {}, \"service\": {}, \"delivered\": {}, \"read\": {}, \"failed\": {}, \
             \"effect\": {}, \"reply_to\": {}, \"link\": {link}, \"reactions\": [{}], \"attachments\": [{}]}}",
            if i == 0 { "" } else { "," },
            json(&m.guid),
            json(&iso(m.date)),
            m.date,
            json(&line.who),
            json_or_null(m.sender.as_deref().map(address)),
            m.is_from_me,
            json(&clean(m.text.as_deref())),
            json_or_null(m.subject.as_deref()),
            json_or_null(m.service.as_deref()),
            when(m.date_delivered),
            when(m.date_read),
            m.send_error.is_some(),
            json_or_null(m.effect.as_deref()),
            json_or_null(m.reply_to_guid.as_deref()),
            reactions.join(", "),
            files.join(", ")
        );
    }
    out.push_str("\n]\n}\n");
    out
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// Only addresses that open a page: a message can't make the export run code.
fn web_address(url: &str) -> Option<String> {
    let lower = url.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(url.to_string())
    } else {
        lower.starts_with("www.").then(|| format!("https://{url}"))
    }
}

/// Escaped text with its links clickable.
fn linked(text: &str) -> String {
    use std::sync::OnceLock;
    static URL: OnceLock<regex::Regex> = OnceLock::new();
    let url = URL.get_or_init(|| regex::Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s<>"]+[^\s<>".,:;!?')\]]"#).unwrap());
    let mut out = String::new();
    let mut from = 0;
    for hit in url.find_iter(text) {
        out.push_str(&esc(&text[from..hit.start()]));
        let to = web_address(hit.as_str()).unwrap_or_default();
        let _ = write!(out, "<a href=\"{}\" rel=\"noreferrer\">{}</a>", esc(&to), esc(hit.as_str()));
        from = hit.end();
    }
    out.push_str(&esc(&text[from..]));
    out
}

const STYLE: &str = include_str!("export.css");

fn page_start(title: &str) -> String {
    // The policy keeps the page to its own files: nothing is loaded from the web.
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src 'self' file:; \
         media-src 'self' file:; style-src 'unsafe-inline'\">\
         <title>{}</title><style>{STYLE}</style></head><body>\n",
        esc(title)
    )
}

fn to_html(chat: &ChatToExport, lines: &[Line]) -> String {
    let mut out = page_start(&chat.title);
    let _ = write!(
        out,
        "<header><h1>{}</h1><p>{}</p><p>{} messages &middot; exported {}</p></header>\n<main>\n",
        esc(&chat.title),
        esc(&chat.participants.iter().map(|p| address(p)).collect::<Vec<_>>().join(", ")),
        lines.len(),
        esc(&time(now_ms(), "%B %-e, %Y, %H:%M %Z"))
    );
    let mut day = String::new();
    let mut last: Option<(&str, i64)> = None;
    for (i, line) in lines.iter().enumerate() {
        let m = &line.m;
        let today = time(m.date, "%A, %B %-e, %Y");
        if today != day {
            let _ = writeln!(out, "<h2>{}</h2>", esc(&today));
            day = today;
            last = None;
        }
        let starts = last.is_none_or(|(who, date)| who != line.who || m.date - date > 5 * 60_000);
        last = Some((&line.who, m.date));
        let ends = lines.get(i + 1).is_none_or(|n| n.who != line.who || n.m.date - m.date > 5 * 60_000);
        let side = match (m.is_from_me, m.service.as_deref()) {
            (true, Some("SMS" | "RCS")) => "me sms",
            (true, _) => "me",
            _ => "them",
        };
        let _ = write!(out, "<article class=\"{side}{}\" id=\"{}\">", if ends { " tail" } else { "" }, esc(&m.guid));
        if chat.is_group && starts && !m.is_from_me {
            let _ = write!(out, "<b class=\"who\">{}</b>", esc(&line.who));
        }
        for f in &line.files {
            file_html(&mut out, f);
            if let Some(said) = &f.said {
                let _ = write!(out, "<p class=\"said\">{}</p>", esc(said));
            }
        }
        let text = clean(m.text.as_deref());
        let subject = m.subject.as_deref().filter(|s| !s.is_empty());
        if !text.is_empty() || line.reply.is_some() || subject.is_some() || line.files.is_empty() {
            out.push_str("<div class=\"bubble\">");
            if let Some((who, quote)) = &line.reply {
                let to = m.reply_to_guid.as_deref().unwrap_or_default();
                let _ = write!(out, "<a class=\"quote\" href=\"#{}\"><b>{}</b> {}</a>", esc(to), esc(who), esc(quote));
            }
            if let Some(subject) = subject {
                let _ = write!(out, "<b>{}</b><br>", esc(subject));
            }
            out.push_str(&if text.is_empty() && line.files.is_empty() { "<i>(no text)</i>".into() } else { linked(&text) });
            out.push_str("</div>");
        }
        if let Some((title, url)) = line.link.as_ref().and_then(|l| {
            Some((l.title.clone().filter(|t| !t.is_empty())?, web_address(l.url.as_deref().or(l.original_url.as_deref())?)?))
        }) {
            let _ = write!(out, "<a class=\"card\" href=\"{}\" rel=\"noreferrer\">{}</a>", esc(&url), esc(&title));
        }
        if !line.reactions.is_empty() {
            out.push_str("<div class=\"reactions\">");
            for (who, what) in &line.reactions {
                let _ = write!(out, "<span>{} {}</span>", esc(what), esc(who));
            }
            out.push_str("</div>");
        }
        let _ = write!(
            out,
            "<footer><time datetime=\"{}\" title=\"{}\">{}</time>",
            iso(m.date),
            esc(&time(m.date, "%A, %B %-e, %Y %H:%M:%S %:z")),
            esc(&time(m.date, "%H:%M:%S %Z"))
        );
        for s in status(m, "%Y-%m-%d %H:%M:%S %Z") {
            let _ = write!(out, " &middot; {}", esc(&s));
        }
        out.push_str("</footer></article>\n");
    }
    out.push_str("</main></body></html>\n");
    out
}

fn file_html(out: &mut String, f: &File) {
    let Some(path) = &f.path else {
        let what = [size(f.bytes), f.note.to_string()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
        let _ = write!(out, "<div class=\"file gone\">📎 {} <small>{}</small></div>", esc(&f.name), esc(&what));
        return;
    };
    let (path, name) = (esc(path), esc(&f.name));
    let shown = f.shown.as_deref().map(esc);
    let lower = path.to_lowercase();
    let picture = !f.audio && (shown.is_some()
        || [".jpg", ".jpeg", ".png", ".gif", ".webp"].iter().any(|e| lower.ends_with(e))
        || ["image/jpeg", "image/png", "image/gif", "image/webp"].contains(&f.mime.as_str()));
    let _ = if picture {
        let src = shown.as_deref().unwrap_or(&path);
        write!(out, "<a class=\"media\" href=\"{path}\"><img src=\"{src}\" alt=\"{name}\" loading=\"lazy\"></a>")
    } else if f.mime.starts_with("video/") {
        write!(
            out,
            "<video class=\"media\" src=\"{path}\" controls preload=\"none\"></video><a class=\"file\" href=\"{path}\">🎬 {name}</a>"
        )
    } else if f.audio {
        let src = shown.as_deref().unwrap_or(&path);
        write!(out, "<audio src=\"{src}\" controls preload=\"none\"></audio>")
    } else {
        write!(out, "<a class=\"file\" href=\"{path}\">📎 {name} <small>{}</small></a>", esc(&size(f.bytes)))
    };
}

fn index_html(chats: &[(String, String, usize)]) -> String {
    let mut out = page_start("Exported chats");
    let _ = write!(out, "<header><h1>Exported chats</h1><p>{}</p></header><main><ul>", time(now_ms(), "%B %-e, %Y, %H:%M %Z"));
    for (title, folder, messages) in chats {
        let link: String = glib::Uri::escape_string(folder, None, true).to_string();
        let _ = write!(out, "<li><a href=\"{}/index.html\">{}</a> <small>{messages} messages</small></li>", esc(&link), esc(title));
    }
    out.push_str("</ul></main></body></html>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AttachmentRecord, ChatRef, IncomingMessage, Ingest, Tapback};

    const BOB: &str = "tel:+15550000001";
    const ME: &str = "tel:+15550000009";

    fn message(guid: &str, me: bool, text: &str, date: i64) -> IncomingMessage {
        IncomingMessage {
            guid: guid.into(),
            chat: ChatRef { participants: vec![BOB.into(), ME.into()], display_name: None, service: Some("iMessage".into()) },
            sender: Some(if me { ME } else { BOB }.into()),
            is_from_me: me,
            text: Some(text.into()),
            date,
            ..Default::default()
        }
    }

    async fn export(format: Format, media: bool, cancel: bool) -> (Result<Done, Stopped>, tempdir::Dir) {
        let dir = tempdir::Dir::new();
        let store = Store::open_in_memory().await.unwrap();
        let photo = dir.0.join("source.png");
        std::fs::write(&photo, b"not really a png").unwrap();
        let mut first = message("A", false, "<script>alert(1)</script> \"hi\"\nsee https://example.com/a?b=1&c=2.", 1_718_458_205_000);
        let file = |name: &str, path: Option<&Path>| AttachmentRecord {
            guid: Some(format!("att-{name}")),
            mime: Some("image/png".into()),
            name: Some(name.into()),
            local_path: path.map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        };
        first.attachments = vec![file("../my photo.png", Some(&photo)), file("lost.png", None)];
        store.apply(Ingest::Message(first)).await.unwrap();
        let mut reply = message("B", true, "yes", 1_718_458_300_000);
        reply.reply_to_guid = Some("A".into());
        store.apply(Ingest::Message(reply)).await.unwrap();
        store
            .apply(Ingest::Tapback(Tapback {
                guid: "T".into(),
                chat: message("x", true, "", 0).chat,
                sender: Some(BOB.into()),
                date: 1_718_458_400_000,
                associated_guid: "B".into(),
                associated_type: 2000,
                ..Default::default()
            }))
            .await
            .unwrap();
        let chat = &store.chats().await.unwrap()[0];
        let job = Job {
            chats: vec![ChatToExport {
                id: chat.id,
                title: "Bob / Work".into(),
                is_group: false,
                participants: chat.participants.clone(),
            }],
            format,
            media,
            into: dir.0.clone(),
            handles: vec![ME.into()],
            contacts: vec![],
        };
        let (tx, _rx) = async_channel::unbounded();
        let backend = Arc::new(crate::protocol::stub::StubBackend::default());
        (run(job, store, backend, tx, Arc::new(AtomicBool::new(cancel))).await, dir)
    }

    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let path = std::env::temp_dir().join(format!("bubbles-export-{}", glib::uuid_string_random()));
                std::fs::create_dir_all(&path).unwrap();
                Dir(path)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[tokio::test]
    async fn web_page_has_everything_and_runs_nothing() {
        let (done, _dir) = export(Format::Web, true, false).await;
        let done = done.unwrap();
        assert_eq!((done.messages, done.files, done.missing), (2, 1, 1));
        let page = std::fs::read_to_string(done.folder.join("index.html")).unwrap();
        assert!(!page.contains("<script"), "message text must be escaped");
        assert!(page.contains("&lt;script&gt;"));
        assert!(page.contains("href=\"https://example.com/a?b=1&amp;c=2\""), "{page}");
        assert!(page.contains(&format!("datetime=\"{}\"", iso(1_718_458_205_000))));
        assert!(page.contains(&format!(">{}</time>", time(1_718_458_205_000, "%H:%M:%S %Z"))));
        assert!(page.contains("no longer available"));
        assert!(page.contains("❤️"));
        let files: Vec<_> = std::fs::read_dir(done.folder.join("media")).unwrap().map(|f| f.unwrap()).collect();
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().into_string().unwrap();
        assert!(name.ends_with("_.._my_photo.png"), "{name}");
        assert!(page.contains(&format!("src=\"media/{name}\"")));
        let modified = files[0].metadata().unwrap().modified().unwrap();
        assert_eq!(modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), 1_718_458_205);
    }

    #[tokio::test]
    async fn text_and_json_keep_the_times() {
        let (done, _dir) = export(Format::Text, false, false).await;
        let folder = done.unwrap().folder;
        let text = std::fs::read_to_string(folder.join("messages.txt")).unwrap();
        assert!(text.contains(&format!("[{}] You:", time(1_718_458_300_000, WITH_ZONE))), "{text}");
        assert!(text.contains("replying to"));
        assert!(text.contains("not included"));
        assert!(!folder.join("media").exists());

        let (done, _dir) = export(Format::Json, false, false).await;
        let text = std::fs::read_to_string(done.unwrap().folder.join("messages.json")).unwrap();
        assert!(text.contains("\"date_ms\": 1718458205000"));
        assert!(text.contains(r#""text": "<script>alert(1)</script> \"hi\"\nsee https"#), "{text}");
    }

    #[tokio::test]
    async fn cancelling_leaves_nothing_behind() {
        let (done, dir) = export(Format::Web, true, true).await;
        assert_eq!(done, Err(Stopped::Cancelled));
        let left: Vec<_> = std::fs::read_dir(&dir.0).unwrap().map(|f| f.unwrap().file_name()).collect();
        assert_eq!(left, ["source.png"]);
    }

    /// Exports real chats from a *copy* of a database, for checking by hand:
    /// BUBBLES_EXPORT_DB=copy.db BUBBLES_EXPORT_TO=folder cargo test real_chats -- --ignored
    #[tokio::test]
    #[ignore]
    async fn real_chats() {
        let store = Store::open(PathBuf::from(std::env::var("BUBBLES_EXPORT_DB").unwrap())).await.unwrap();
        let into = PathBuf::from(std::env::var("BUBBLES_EXPORT_TO").unwrap());
        let contacts = store.all_contacts().await.unwrap();
        let chats = store.chats().await.unwrap();
        let all: Vec<ChatToExport> = chats
            .iter()
            .map(|c| ChatToExport {
                id: c.id,
                title: crate::contacts::chat_display_title(c, &[], &contacts),
                is_group: c.is_group,
                participants: c.participants.clone(),
            })
            .collect();
        for (format, media) in [(Format::Web, true), (Format::Text, false), (Format::Json, false)] {
            let started = std::time::Instant::now();
            let job = Job { chats: all.clone(), format, media, into: into.clone(), handles: vec![], contacts: contacts.clone() };
            let (tx, _rx) = async_channel::unbounded();
            let backend = Arc::new(crate::protocol::stub::StubBackend::default());
            let done = run(job, store.clone(), backend, tx, Arc::default()).await.unwrap();
            eprintln!("{format:?}: {} messages, {} files, {} missing in {:?}", done.messages, done.files, done.missing, started.elapsed());
        }
    }

    #[test]
    fn names_are_safe_and_never_clash() {
        let dir = tempdir::Dir::new();
        let a = new_folder(&dir.0, "../../etc").unwrap();
        assert_eq!(a.parent(), Some(dir.0.as_path()));
        assert_ne!(new_folder(&dir.0, "../../etc").unwrap(), a);
        let att = StoredAttachment { name: Some("IMG 1.JPG".into()), ..Default::default() };
        let mut used = HashSet::new();
        let first = file_name(0, &att, &mut used);
        let second = file_name(0, &att, &mut used);
        assert!(first.ends_with("_IMG_1.JPG") && second.ends_with("_IMG_1-2.JPG"), "{first} {second}");
    }
}
