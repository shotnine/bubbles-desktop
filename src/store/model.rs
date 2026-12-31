//! Backend-agnostic data the [`super::Store`] ingests and returns. Deliberately
//! free of rustpush and GTK types, so the store layer builds and is unit-tested
//! on its own. The rustpush -> [`Ingest`] mapping lives in the backend layer
//! (`protocol::rustpush_backend::ingest_from`), keeping this module portable.

/// A chat referenced by its participant set (full `tel:`/`mailto:` addresses).
#[derive(Clone, Debug, Default)]
pub struct ChatRef {
    /// All members, *including* self, exactly as received.
    pub participants: Vec<String>,
    /// Group name (`cv_name`); `None` for 1:1s.
    pub display_name: Option<String>,
    /// "iMessage" / "SMS", when known.
    pub service: Option<String>,
}

impl ChatRef {
    /// Whether its messages are texts (SMS, MMS or RCS) and not iMessages.
    pub fn is_sms(&self) -> bool {
        is_sms(self.service.as_deref())
    }
}

/// Whether a message or chat with this service uses texts.
pub fn is_sms(service: Option<&str>) -> bool {
    matches!(service, Some("SMS" | "RCS"))
}

/// Our own registered addresses, lowercased. One person can be reached at
/// several, and which one a message used says nothing about which
/// conversation it belongs to, so they all count as one member.
static MY_HANDLES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

pub fn set_my_handles(handles: &[String]) {
    let mut mine: Vec<String> = handles.iter().map(|h| h.to_lowercase()).collect();
    mine.sort();
    *MY_HANDLES.write().unwrap_or_else(|p| p.into_inner()) = mine;
}

pub(super) fn my_handles() -> Vec<String> {
    MY_HANDLES.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The address chosen in Preferences to send from; `None` for automatic.
static SEND_FROM: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub fn set_send_from(address: Option<String>) {
    *SEND_FROM.write().unwrap_or_else(|p| p.into_inner()) = address;
}

pub fn send_from() -> Option<String> {
    SEND_FROM.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The address a new conversation starts from: the one chosen, or like the
/// iPhone, the phone number when there is one.
pub fn sender_for_new_chat(mine: &[String], chosen: Option<&str>) -> Option<String> {
    let known = |a: &&String| chosen.is_some_and(|c| c.eq_ignore_ascii_case(a));
    mine.iter().find(known).or_else(|| mine.iter().find(|a| a.starts_with("tel:"))).or(mine.first()).cloned()
}

/// Put the address to send from in a conversation's member list, in place of
/// any other of ours: two of them would make a group of a 1:1. `choices` are
/// tried in order (the chat's own, then the one from Preferences); one that
/// isn't registered any more is passed over. Without a choice the address the
/// chat last used stays. Groups keep theirs, since the other members' phones
/// would start a new group for a changed one.
pub(super) fn use_sender(participants: &mut Vec<String>, is_group: bool, mine: &[String], choices: [Option<&str>; 2]) {
    if is_group || mine.is_empty() || participants.iter().any(|p| is_placeholder(p)) {
        return;
    }
    let is_mine = |p: &String| mine.iter().any(|m| m.eq_ignore_ascii_case(p));
    let chosen = choices.into_iter().flatten().find_map(|c| mine.iter().find(|m| m.eq_ignore_ascii_case(c)));
    let sender = match chosen {
        Some(address) => address.clone(),
        None if participants.iter().filter(|p| is_mine(p)).count() == 1 => return,
        None => match participants.iter().find(|p| is_mine(p)).cloned().or_else(|| sender_for_new_chat(mine, None)) {
            Some(address) => address,
            None => return,
        },
    };
    participants.retain(|p| !is_mine(p));
    participants.push(sender);
}

/// Stands for a group whose member list isn't known, followed by its id.
pub const UNKNOWN_GROUP: &str = "unknown-group:";

/// Whether a participant is a placeholder and not somebody's address.
pub fn is_placeholder(participant: &str) -> bool {
    participant.starts_with("unknown-")
}

impl ChatRef {
    /// Lowercased, de-duped, sorted members, with ourselves (`mine`, sorted)
    /// in there exactly once however many of our addresses are listed.
    fn members(&self, mine: &[String]) -> Vec<String> {
        let mut p: Vec<String> = self.participants.iter().map(|s| s.to_lowercase()).collect();
        if let Some(me) = mine.first() {
            let before = p.len();
            p.retain(|a| !mine.contains(a));
            if p.len() < before || !p.iter().any(|a| is_placeholder(a)) {
                p.push(me.clone());
            }
        }
        p.sort();
        p.dedup();
        p
    }

    /// Stable identity key: what distinguishes one conversation from another.
    /// Includes self, so threads with different membership stay separate. A
    /// group of unknown membership is known by its id alone.
    pub fn key(&self) -> String {
        self.key_for(&my_handles())
    }

    pub(super) fn key_for(&self, mine: &[String]) -> String {
        let members = self.members(mine);
        match members.iter().find(|m| m.starts_with(UNKNOWN_GROUP)) {
            Some(group) => group.clone(),
            None => members.join(";"),
        }
    }

    /// Members include self, so >2 distinct ones is a group.
    pub fn is_group(&self) -> bool {
        self.is_group_for(&my_handles())
    }

    pub(super) fn is_group_for(&self, mine: &[String]) -> bool {
        let members = self.members(mine);
        members.len() > 2 || members.iter().any(|m| m.starts_with(UNKNOWN_GROUP))
    }
}

/// The message an outgoing inline reply answers: its guid, and the part
/// Apple names (`0:0:<length>` for the whole of a plain message).
#[derive(Clone, Debug, PartialEq)]
pub struct ReplyTo {
    pub guid: String,
    pub part: String,
}

impl ReplyTo {
    /// A reply to the whole of a message whose text is `text`. The length is
    /// in UTF-16 units, as Apple counts it; never 0 (an attachment-only
    /// message is one placeholder character).
    pub fn to_message(guid: &str, text: &str) -> Self {
        let len = text.encode_utf16().count().max(1);
        Self { guid: guid.to_owned(), part: format!("0:0:{len}") }
    }
}

/// A content message to insert. Idempotent on `guid`.
#[derive(Clone, Debug, Default)]
pub struct IncomingMessage {
    pub guid: String,
    pub chat: ChatRef,
    pub sender: Option<String>,
    pub is_from_me: bool,
    pub text: Option<String>,
    pub subject: Option<String>,
    pub service: Option<String>,
    /// Unix epoch milliseconds.
    pub date: i64,
    pub effect: Option<String>,
    pub reply_to_guid: Option<String>,
    pub reply_part: Option<String>,
    /// 0 = normal text; non-zero reserved for rename/participant-change/etc.
    pub item_type: i64,
    /// Files attached to this message (already downloaded to `local_path`).
    pub attachments: Vec<AttachmentRecord>,
    /// Whether this message is still pending/in-flight (hasn't been confirmed
    /// sent by the server).  Default `false` via `..Default::default()`.
    pub pending: bool,
}

/// An attachment as ingested: metadata plus a local file we've already saved.
#[derive(Clone, Debug, Default)]
pub struct AttachmentRecord {
    pub guid: Option<String>,
    pub mime: Option<String>,
    pub name: Option<String>,
    pub total_bytes: Option<i64>,
    pub local_path: Option<String>,
    pub part_index: Option<i64>,
    pub is_sticker: bool,
    /// True when rustpush decoded this file as part of an Apple Live Photo.
    pub is_live_photo: bool,
    /// Stable key shared by the still and motion files of one Live Photo.
    pub pairing_id: Option<String>,
}

/// A delivery/read receipt updating an existing message (referenced by its guid).
#[derive(Clone, Debug)]
pub enum Receipt {
    Delivered { guid: String, date: i64 },
    Read { guid: String, date: i64 },
}

/// Category of send failure stored on an outgoing message.
///
/// Persisted in `message.error` as a small integer:
///   * 0 / NULL = no error
///   * 1 = [`Timeout`]
///   * 2 = [`ConnectionLost`]
///   * 3 = [`Other`]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendErrorCategory {
    Timeout = 1,
    ConnectionLost = 2,
    Other = 3,
}

impl SendErrorCategory {
    /// Convert from the wire value stored in the DB.
    pub fn from_i64(v: Option<i64>) -> Option<Self> {
        match v? {
            1 => Some(Self::Timeout),
            2 => Some(Self::ConnectionLost),
            3 => Some(Self::Other),
            _ => None,
        }
    }
}

/// A tapback/reaction. Stored as a message row carrying `associated_*`.
#[derive(Clone, Debug, Default)]
pub struct Tapback {
    /// The reaction message's own guid (for dedupe).
    pub guid: String,
    pub chat: ChatRef,
    pub sender: Option<String>,
    pub is_from_me: bool,
    pub date: i64,
    /// Target message guid.
    pub associated_guid: String,
    pub associated_part: Option<String>,
    /// Apple tapback code: 2000-2005 add a classic reaction, 2006 any emoji,
    /// 2007 a sticker, 1000 a sticker stuck on the bubble; 3000-3007 remove.
    pub associated_type: i64,
    /// The emoji (2006), or the sticker's file on disk, or `icloud:<guid>`
    /// for a sticker not downloaded yet.
    pub detail: Option<String>,
}

/// The largest reaction index: 0..=5 classic, 6 any emoji, 7 sticker.
pub const EMOJI_REACTION: u8 = 6;
pub const STICKER_REACTION: u8 = 7;
/// Prefix of a sticker's `detail` while its file is only in iCloud.
pub const CLOUD_STICKER: &str = "icloud:";

/// What a tapback code means: its reaction index, and whether it adds one.
pub fn reaction_code(code: i64) -> Option<(u8, bool)> {
    match code {
        1000 => Some((STICKER_REACTION, true)),
        2000..=2007 => Some(((code - 2000) as u8, true)),
        3000..=3007 => Some(((code - 3000) as u8, false)),
        _ => None,
    }
}

/// Apple writes a reaction's target as `p:<part>/<guid>`, `bp:<guid>` for a
/// link's bubble, or the bare guid. Returns the guid and the part.
pub fn split_reaction_target(target: &str) -> (String, Option<String>) {
    if let Some(guid) = target.strip_prefix("bp:") {
        return (guid.to_string(), Some("0".into()));
    }
    match target.strip_prefix("p:").and_then(|t| t.split_once('/')) {
        Some((part, guid)) => (guid.to_string(), Some(part.to_string())),
        None => (target.to_string(), None),
    }
}

/// One inbound event — the single thing the store ingests.
#[derive(Clone, Debug)]
pub enum Ingest {
    Message(IncomingMessage),
    Receipt(Receipt),
    Tapback(Tapback),
    /// A sender-supplied link preview (iMessage rich link). Persisted in
    /// `message_link_preview`, upserted on `(message_guid, part_idx)`.
    LinkPreview(MessageLinkPreview),
    /// Mark an outgoing message as having failed to send, with a category
    /// describing the failure mode.
    SendFailed {
        guid: String,
        category: SendErrorCategory,
    },
    /// An edit to an existing message.
    Edited {
        guid: String,
        text: String,
    },
    /// Files for a message that was stored before its attachments finished
    /// downloading. A no-op if the message is unknown or already has files.
    Attachments {
        guid: String,
        attachments: Vec<AttachmentRecord>,
    },
    /// The CloudKit record name under which `guid` was synced. A deletion
    /// tombstone carries only the record name, so this is how it finds the
    /// row later.
    CloudRecordSeen { record_id: String, guid: String },
    /// A CloudKit deletion tombstone: the record was deleted on another
    /// device. Removes the message, its reactions and previews, and the chat
    /// itself once nothing is left in it. Unknown records are a no-op.
    CloudRecordDeleted { record_id: String },
    /// A CloudKit record Apple flagged as spam. Any copy already stored
    /// (for example one that arrived live before the flag synced) is removed
    /// with its reactions and previews, and its chat once nothing is left in
    /// it. Unknown guids are a no-op.
    MessageSpam { guid: String },
    /// A recognized-but-unstored control event; the &str names the variant.
    #[allow(dead_code)]
    Ignored(&'static str),
}

// --- read side ---

#[derive(Clone, Debug, Default)]
pub struct ChatSummary {
    pub id: i64,
    pub key: String,
    pub display_name: Option<String>,
    pub is_group: bool,
    pub service: Option<String>,
    #[allow(dead_code)]
    pub last_message_date: Option<i64>,
    pub participants: Vec<String>,
    pub unread: i64,
    /// User-set name overriding the derived title; `None` falls back to the
    /// Apple group name or the participants.
    pub custom_name: Option<String>,
    /// User-set custom avatar path overriding any derived avatar; `None` falls
    /// back to the derived avatar (participant photos, group initials, etc.).
    #[allow(dead_code)]
    pub custom_avatar_path: Option<String>,
    /// The address of ours chosen for this chat alone.
    pub send_from: Option<String>,
    /// Place among the pinned chats; `None` when not pinned.
    pub pinned: Option<i64>,
    /// The list the user moved it to: "inbox" or "spam". `None`: not chosen.
    pub folder: Option<String>,
    /// No notifications.
    pub muted: bool,
    /// Only in the list behind the passcode.
    pub hidden: bool,
    /// Whether the user ever wrote in it.
    pub replied: bool,
    /// The newest message, for the line under the title.
    pub last_message: Option<LastMessage>,
}

/// What the chat list shows of a chat's newest message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LastMessage {
    pub text: Option<String>,
    pub is_from_me: bool,
    pub sender: Option<String>,
    pub has_attachments: bool,
}

/// A freshly-arrived inbound message, used to drive desktop notifications.
#[derive(Clone, Debug)]
pub struct NewMessage {
    pub chat_id: i64,
    pub sender: Option<String>,
    pub text: Option<String>,
    pub has_attachment: bool,
    pub date: i64,
    /// Sent by the user to themselves.
    pub own: bool,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct StoredMessage {
    pub id: i64,
    pub guid: String,
    pub chat_id: i64,
    pub sender: Option<String>,
    pub is_from_me: bool,
    pub text: Option<String>,
    pub subject: Option<String>,
    pub service: Option<String>,
    pub date: i64,
    pub date_delivered: Option<i64>,
    pub date_read: Option<i64>,
    pub effect: Option<String>,
    pub reply_to_guid: Option<String>,
    pub reply_part: Option<String>,
    /// The message this one replies to, when it's stored (it may be in
    /// another page, or not synced at all).
    pub reply_preview: Option<ReplyPreview>,
    pub associated_guid: Option<String>,
    pub associated_type: Option<i64>,
    pub item_type: i64,
    pub send_error: Option<SendErrorCategory>,
    pub pending: bool,
    pub attachments: Vec<StoredAttachment>,
}

/// How much there is to export.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExportSize {
    pub messages: i64,
    pub files: i64,
    pub bytes: i64,
    /// Of the files, the ones to fetch from iCloud.
    pub in_cloud: i64,
    pub cloud_bytes: i64,
}

/// What a reply shows of the message it answers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReplyPreview {
    pub sender: Option<String>,
    pub is_from_me: bool,
    pub text: Option<String>,
    pub has_attachments: bool,
}

/// An attachment as read back for display.
#[derive(Clone, Debug, Default)]
pub struct StoredAttachment {
    pub mime: Option<String>,
    pub name: Option<String>,
    pub local_path: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    #[allow(dead_code)]
    pub is_sticker: bool,
    #[allow(dead_code)]
    pub is_live_photo: bool,
    #[allow(dead_code)]
    pub pairing_id: Option<String>,
    pub guid: Option<String>,
    /// Set when the file can be downloaded from iCloud.
    pub cloud_record: Option<String>,
    pub total_bytes: Option<i64>,
    /// What is said in it, once somebody asked. Empty when nobody speaks.
    pub transcript: Option<Vec<Segment>>,
}

/// Some words said in a recording, and when.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Segment {
    pub from_ms: i64,
    pub to_ms: i64,
    pub text: String,
}

impl Segment {
    pub fn from_srt(srt: &str) -> Vec<Self> {
        let ms = |t: &str| -> Option<i64> {
            let (clock, ms) = t.trim().split_once([',', '.'])?;
            let seconds = clock.split(':').try_fold(0, |all, part| Some(all * 60 + part.parse::<i64>().ok()?))?;
            Some(seconds * 1000 + ms.parse::<i64>().ok()?)
        };
        let mut all: Vec<Self> = Vec::new();
        let mut open = false;
        for line in srt.lines() {
            if let Some((from, to)) = line.split_once(" --> ") {
                if let (Some(from_ms), Some(to_ms)) = (ms(from), ms(to)) {
                    all.push(Self { from_ms, to_ms, text: String::new() });
                    open = true;
                }
            } else if line.trim().is_empty() {
                open = false;
            } else if let Some(s) = all.last_mut().filter(|_| open) {
                if !s.text.is_empty() {
                    s.text.push(' ');
                }
                s.text.push_str(line.trim());
            }
        }
        all.retain(|s| !s.text.is_empty());
        all
    }

    pub fn to_srt(all: &[Self]) -> String {
        let clock = |ms: i64| format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
        all.iter()
            .enumerate()
            .map(|(i, s)| format!("{}\n{} --> {}\n{}\n\n", i + 1, clock(s.from_ms), clock(s.to_ms), s.text))
            .collect()
    }

    /// Everything said, as one text.
    pub fn whole(all: &[Self]) -> String {
        all.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ")
    }
}

impl StoredAttachment {
    /// A sound file: a voice message or music.
    pub fn is_audio(&self) -> bool {
        // Voice messages come without a type, so the name has to tell.
        self.mime.as_deref().is_some_and(|m| m.starts_with("audio/"))
            || self.name.as_deref().and_then(|n| n.rsplit_once('.')).is_some_and(|(_, e)| {
                ["caf", "amr", "m4a", "mp3", "aac", "wav", "ogg", "opus", "flac"].contains(&e.to_lowercase().as_str())
            })
    }

    #[allow(clippy::unnecessary_map_or)]
    pub fn is_image(&self) -> bool {
        self.mime
            .as_deref()
            .map_or(false, |m| m.starts_with("image/"))
    }

    #[allow(dead_code, clippy::unnecessary_map_or)]
    pub fn is_video(&self) -> bool {
        self.mime
            .as_deref()
            .map_or(false, |m| m.starts_with("video/"))
    }
}

impl StoredAttachment {
    /// Which kind of widget to render this attachment as.
    /// Image takes precedence over Video (in the rare case a MIME matches both).
    pub fn kind(&self) -> AttachmentKind {
        if self.is_image() {
            AttachmentKind::Image
        } else if self.is_video() {
            AttachmentKind::Video
        } else {
            AttachmentKind::Other
        }
    }
}

/// Which kind of widget to render this attachment as.
/// Image takes precedence over Video (in the rare case a MIME matches both).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    Video,
    Other,
}

/// One logical attachment item. A Live Photo is represented by its still and
/// motion files together; ordinary attachments remain one item each.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum AttachmentGroup {
    Single(StoredAttachment),
    LivePhoto {
        still: StoredAttachment,
        motion: StoredAttachment,
    },
}

fn attachment_pairing_id(attachment: &StoredAttachment) -> Option<&str> {
    attachment.pairing_id.as_deref().or_else(|| {
        std::path::Path::new(attachment.name.as_deref()?)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
    })
}

/// Group matching Live Photo files while retaining the input order of logical
/// items. Files are paired only when either carries the decoded Live Photo flag
/// and both share a pairing key, so unrelated attachments are untouched.
#[allow(dead_code)]
pub fn group_attachments(attachments: &[StoredAttachment]) -> Vec<AttachmentGroup> {
    let mut groups = Vec::new();

    for attachment in attachments {
        let pair_index = groups.iter().position(|group| {
            let AttachmentGroup::Single(existing) = group else {
                return false;
            };
            let pairing_matches = attachment_pairing_id(attachment)
                .zip(attachment_pairing_id(existing))
                .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right));
            (attachment.is_live_photo || existing.is_live_photo)
                && pairing_matches
                && ((attachment.is_image() && existing.is_video())
                    || (attachment.is_video() && existing.is_image()))
        });

        if let Some(index) = pair_index {
            let existing = match std::mem::replace(
                &mut groups[index],
                AttachmentGroup::Single(attachment.clone()),
            ) {
                AttachmentGroup::Single(existing) => existing,
                AttachmentGroup::LivePhoto { .. } => unreachable!(),
            };
            let (still, motion) = if existing.is_image() {
                (existing, attachment.clone())
            } else {
                (attachment.clone(), existing)
            };
            groups[index] = AttachmentGroup::LivePhoto { still, motion };
        } else {
            groups.push(AttachmentGroup::Single(attachment.clone()));
        }
    }

    groups
}

/// A sender-generated URL preview, attached to a specific message. This is the
/// iMessage rich-link / LinkPresentation data the sender's device shipped to us:
/// title, summary, URL, and the inline thumbnail bytes rustpush already pulled
/// from the balloon body. We do not fetch incoming URLs; this is the sender's
/// static snapshot, keyed by message.
///
/// `part_idx` distinguishes multiple links on the same message (rare; iMessage
/// typically carries one URL per message, but the schema allows more). The
/// `(message_guid, part_idx)` pair is the primary key so a placeholder can be
/// upserted in place when the fill-in arrives.
#[derive(Clone, Debug)]
pub struct MessageLinkPreview {
    pub message_guid: String,
    pub part_idx: i64,
    /// Canonical (post-redirect) URL the sender's device resolved to.
    pub url: Option<String>,
    /// Whatever the sender actually typed; preserved when it differs from `url`.
    pub original_url: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    /// Local cache path of the thumbnail (`$XDG_CACHE_HOME/.../previews/...`).
    /// `None` when the sender didn't include one.
    pub image_path: Option<String>,
    /// Width/height of `image_path` (best-effort, used for sizing).
    pub image_width: Option<i64>,
    pub image_height: Option<i64>,
    /// `is_incomplete == true` from the LPLinkMetadata — Apple sent a
    /// placeholder balloon, the real preview is on its way. Render the
    /// compact "loading…" state and replace in place when the fill-in arrives.
    pub is_placeholder: bool,
}

impl MessageLinkPreview {
    /// True when the title *and* summary are both empty (placeholder preview or
    /// a sender-supplied empty card). The renderer collapses such cards into a
    /// compact "loading preview…" state instead of an empty shell.
    pub fn is_sparse(&self) -> bool {
        let title_blank = self
            .title
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
        let summary_blank = self
            .summary
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
        title_blank && summary_blank
    }
}

/// A live (non-cancelled) tapback/reaction on a message.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTapback {
    pub target_guid: String,
    pub target_part: Option<String>,
    pub sender: Option<String>,
    pub is_from_me: bool,
    /// 0..=5 (heart, thumb up, thumb down, haha, exclamation, question),
    /// [`EMOJI_REACTION`] or [`STICKER_REACTION`].
    pub reaction_index: u8,
    pub detail: Option<String>,
}

/// Given a chat's `Tapback` rows in date order, return the reactions still
/// standing. As on the iPhone, a person has one reaction per message (part):
/// a new one replaces the last, and a removal only takes back the same one.
/// Stickers pile up instead. The order of the result is unspecified.
pub fn live_tapbacks(tapbacks: &[Tapback]) -> Vec<LiveTapback> {
    use std::collections::HashMap;

    /// Target guid, part, and sender (`None` = me, from any of my addresses).
    type Key<'a> = (&'a str, &'a str, Option<Option<&'a str>>);
    let mut reactions: HashMap<Key<'_>, &Tapback> = HashMap::new();
    let mut stickers: Vec<(Key<'_>, &Tapback)> = Vec::new();

    for t in tapbacks {
        let Some((idx, add)) = reaction_code(t.associated_type) else { continue };
        let key = (
            t.associated_guid.as_str(),
            t.associated_part.as_deref().unwrap_or("0"),
            (!t.is_from_me).then_some(t.sender.as_deref()),
        );
        match (idx, add) {
            (STICKER_REACTION, true) => stickers.push((key, t)),
            // Which sticker was peeled off isn't said; it's the last one.
            (STICKER_REACTION, false) => {
                if let Some(at) = stickers.iter().rposition(|(k, _)| *k == key) {
                    stickers.remove(at);
                }
            }
            (_, true) => {
                reactions.insert(key, t);
            }
            (_, false) => {
                let same = reactions.get(&key).is_some_and(|now| {
                    now.associated_type % 10 == t.associated_type % 10
                        && (idx != EMOJI_REACTION || t.detail.is_none() || now.detail == t.detail)
                });
                if same {
                    reactions.remove(&key);
                }
            }
        }
    }

    reactions
        .into_values()
        .chain(stickers.into_iter().map(|(_, t)| t))
        .map(|t| LiveTapback {
            target_guid: t.associated_guid.clone(),
            target_part: t.associated_part.clone(),
            sender: t.sender.clone(),
            is_from_me: t.is_from_me,
            reaction_index: reaction_code(t.associated_type).map_or(0, |(idx, _)| idx),
            detail: t.detail.clone(),
        })
        .collect()
}

/// My standing reaction (not a sticker) on `target`, as its index and emoji.
pub fn my_reaction(tapbacks: &[Tapback], target: &str) -> Option<(u8, Option<String>)> {
    live_tapbacks(tapbacks)
        .into_iter()
        .find(|t| t.is_from_me && t.target_guid == target && t.reaction_index != STICKER_REACTION)
        .map(|t| (t.reaction_index, t.detail))
}

/// Summary of live reactions on one target message, grouped by reaction type.
/// Returned by [`group_tapbacks_by_target`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveReactionSummary {
    pub reaction_index: u8, // 0..=7
    /// Which emoji, or which sticker; see [`Tapback::detail`].
    pub detail: Option<String>,
    pub count: usize,
    pub my_reacted: bool,
}

/// Group live tapbacks by target GUID, then by reaction (and by emoji or
/// sticker). `count` is the number of distinct senders, and `my_reacted` is
/// true if any of them is me.
pub fn group_tapbacks_by_target(
    live: Vec<LiveTapback>,
) -> std::collections::BTreeMap<String, Vec<LiveReactionSummary>> {
    use std::collections::{BTreeMap, HashSet};

    /// Accumulator: set of distinct senders + whether any is_from_me.
    type Group = (HashSet<Option<String>>, bool);
    let mut groups: BTreeMap<(String, u8, Option<String>), Group> = BTreeMap::new();
    for tb in live {
        let entry = groups.entry((tb.target_guid, tb.reaction_index, tb.detail)).or_default();
        entry.0.insert(tb.sender);
        entry.1 |= tb.is_from_me;
    }

    let mut result: BTreeMap<String, Vec<LiveReactionSummary>> = BTreeMap::new();
    for ((target, reaction_index, detail), (senders, my_reacted)) in groups {
        result.entry(target).or_default().push(LiveReactionSummary {
            reaction_index,
            detail,
            count: senders.len(),
            my_reacted,
        });
    }
    result
}

/// A URL-keyed, fetched preview. Distinct from [`MessageLinkPreview`]: that one
/// is message-scoped, sender-supplied, and immutable. This one is keyed by URL
/// (so re-opening the same link reuses the result), TTL'd, and the result of
/// *us* fetching the page. The schema lives alongside `message_link_preview`
/// in the same migration so a future fetcher can land as one atomic bump.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct LinkPreview {
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub site_name: Option<String>,
    pub image_path: Option<String>,
    /// Unix epoch ms when the row was last refreshed.
    pub fetched_at: i64,
    /// 0 = ok, 1 = failed (so a 404 isn't re-hit every render).
    pub status: i64,
    pub error: Option<String>,
}

// --- contact cache ---

/// A cached contact — the contact-store equivalent of a row in the device's
/// address book, keyed by an opaque stable identifier (`uid`) and carrying a
/// set of normalized addresses (phone / email) for lookup.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct Contact {
    pub uid: String,
    pub display_name: String,
    pub avatar: Option<Vec<u8>>,
    pub addresses: Vec<ContactAddress>,
}

/// A single normalized address belonging to a [`Contact`].
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct ContactAddress {
    /// A normalized "tel:+…" / "mailto:…" URI.
    pub value: String,
    /// "phone" or "email".
    pub kind: String,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------------------------------
    // is_video() — real video MIME types
    // -------------------------------------------------------------------

    #[test]
    fn is_video_returns_true_for_video_mp4() {
        let att = StoredAttachment {
            mime: Some("video/mp4".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(att.is_video());
    }

    #[test]
    fn is_video_returns_true_for_video_quicktime() {
        let att = StoredAttachment {
            mime: Some("video/quicktime".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(att.is_video());
    }

    #[test]
    fn is_video_returns_true_for_video_hevc() {
        let att = StoredAttachment {
            mime: Some("video/hevc".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(att.is_video());
    }

    #[test]
    fn is_video_returns_true_for_video_heic() {
        let att = StoredAttachment {
            mime: Some("video/heic".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(att.is_video());
    }

    // -------------------------------------------------------------------
    // is_video() — image MIME types must NOT be classified as video
    // -------------------------------------------------------------------

    #[test]
    fn is_video_returns_false_for_image_jpeg() {
        let att = StoredAttachment {
            mime: Some("image/jpeg".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    #[test]
    fn is_video_returns_false_for_image_png() {
        let att = StoredAttachment {
            mime: Some("image/png".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    #[test]
    fn is_video_returns_false_for_image_heic_still() {
        // image/heic is the still-image variant; it must NOT be classified as video.
        let att = StoredAttachment {
            mime: Some("image/heic".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    // -------------------------------------------------------------------
    // is_video() — arbitrary non-video MIME types
    // -------------------------------------------------------------------

    #[test]
    fn is_video_returns_false_for_application_pdf() {
        let att = StoredAttachment {
            mime: Some("application/pdf".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    #[test]
    fn is_video_returns_false_for_text_plain() {
        let att = StoredAttachment {
            mime: Some("text/plain".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    #[test]
    fn is_video_returns_false_for_audio_mpeg() {
        let att = StoredAttachment {
            mime: Some("audio/mpeg".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    // -------------------------------------------------------------------
    // is_video() — None MIME
    // -------------------------------------------------------------------

    #[test]
    fn is_video_returns_false_for_none_mime() {
        let att = StoredAttachment {
            mime: None,
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_video());
    }

    // -------------------------------------------------------------------
    // Regression: is_image() must still work correctly
    // -------------------------------------------------------------------

    #[test]
    fn is_image_still_returns_true_for_image_jpeg() {
        let att = StoredAttachment {
            mime: Some("image/jpeg".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(att.is_image());
    }

    #[test]
    fn is_image_returns_false_for_video_mp4() {
        let att = StoredAttachment {
            mime: Some("video/mp4".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert!(!att.is_image());
    }

    // -------------------------------------------------------------------
    // StoredAttachment::kind() — dispatch to widget kind
    // -------------------------------------------------------------------

    #[test]
    fn attachment_kind_returns_image_for_image_jpeg() {
        let att = StoredAttachment {
            mime: Some("image/jpeg".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Image);
    }

    #[test]
    fn attachment_kind_returns_video_for_video_mp4() {
        let att = StoredAttachment {
            mime: Some("video/mp4".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Video);
    }

    #[test]
    fn attachment_kind_returns_video_for_video_quicktime() {
        let att = StoredAttachment {
            mime: Some("video/quicktime".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Video);
    }

    #[test]
    fn attachment_kind_returns_video_for_video_hevc() {
        let att = StoredAttachment {
            mime: Some("video/hevc".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Video);
    }

    #[test]
    fn attachment_kind_returns_other_for_application_pdf() {
        let att = StoredAttachment {
            mime: Some("application/pdf".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Other);
    }

    #[test]
    fn attachment_kind_returns_other_for_audio_mpeg() {
        let att = StoredAttachment {
            mime: Some("audio/mpeg".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Other);
    }

    #[test]
    fn attachment_kind_returns_other_for_none_mime() {
        let att = StoredAttachment {
            mime: None,
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Other);
    }

    #[test]
    fn attachment_kind_returns_image_for_image_heic() {
        // image/heic is the still-image variant; must be Image, not Video or Other.
        let att = StoredAttachment {
            mime: Some("image/heic".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Image);
    }

    #[test]
    fn attachment_kind_returns_image_for_image_png() {
        let att = StoredAttachment {
            mime: Some("image/png".into()),
            name: None,
            local_path: None,
            width: None,
            height: None,
            is_sticker: false,
            is_live_photo: false,
            pairing_id: None,
            ..Default::default()
        };
        assert_eq!(att.kind(), AttachmentKind::Image);
    }
}
