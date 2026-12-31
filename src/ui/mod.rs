//! Conversations UI, styled after Fractal: an `AdwNavigationSplitView` with an
//! avatar-led sidebar (unread badges) on the left and, on the right, a flat
//! sender-grouped message timeline plus a compose bar.
//!
//! Presentation only — the store, receive loop, and send paths are untouched.
//! Everything here reads from [`crate::store::Store`] and refreshes when the
//! backend pulses the notifier.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::PathBuf;
use std::sync::{Arc, Once};
use tokio::sync::oneshot;

use adw::prelude::*;

use crate::gtk_bridge;
use crate::protocol::{Backend, Connection, ImClient, RecvEvent, friendly_category_message};
use crate::store::{
    group_tapbacks_by_target, live_tapbacks, AttachmentKind, AttachmentRecord,
    ChatSummary, Contact, IncomingMessage, Ingest, LiveReactionSummary, MessageLinkPreview,
    NewMessage, Store, StoredAttachment, StoredMessage,
};
#[cfg(feature = "rustpush")]
use crate::store::Tapback;
#[cfg(feature = "rustpush")]
use rustpush::{Reaction, ReactMessageType};

mod avatar;
mod pending;
mod pins;
mod style;
mod looks;
mod reactions;
mod plan;
mod chips;
mod builder;
mod media;
mod audio;
mod floating;
mod hidden;
mod playback;
mod rotated;
mod chat_list;
mod dates;
mod desktop_notify;
mod export_dialog;
mod link_preview;
mod messaging;
mod send;
mod notifications;
mod helpers;
mod text_format;
mod avatar_edit;
pub mod av_test;
mod calls;
mod keychain;
mod library;

#[allow(unused_imports)]
pub use plan::{ChatUpdatePlan, ChipChange, ReceiptAction, plan_chat_update};
use plan::{extract_target_text, receipt_status};
#[allow(unused_imports)]
use chips::{code_to_emoji, REACTIONS};

pub(crate) use chat_list::ChatSelectionState;

// Re-export extracted free-function helpers so existing call sites in this
// module (and within the crate) resolve without prefix changes.
use helpers::*;
use text_format::*;
pub use avatar_edit::{AvatarEdit, apply_chat_edit};
#[allow(unused_imports)]
pub use keychain::{
    build_bottle_aware_prompt_closure, build_clique_password_dialog,
    build_password_prompt_closure, build_reauth_dialog, describe_escrow_metadata_for_user,
    present_reauth_dialog, present_reauth_dialog_with,
};
use builder::*;
use media::*;
use link_preview::*;

/// Debounce duration for coalescing desktop notifications per chat.
const NOTIFICATION_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);
/// Max age before a pending notification fires unconditionally.
const NOTIFICATION_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(5);

/// Callback type for the reaction emoji picker: receives the target message
/// GUID, what was picked, and the target message's text (for the
/// wire-level `ams` field).
type ReactionHandler = dyn Fn(String, reactions::Picked, String);

/// Callback type for the "Edit" menu option on own messages: receives the
/// target message GUID and the current text. The handler is responsible for
/// opening the editor (Unit 6 wires this up).
type EditHandler = dyn Fn(String, String);

/// Callback type for the "Retry" menu option on failed own messages: receives
/// the target message GUID and the text to resend.
type RetryHandler = dyn Fn(String, String);

/// Callback type for the editor's Save button: receives the target message
/// GUID and the new text. Unit 6 leaves this as a no-op; Unit 7 wires the
/// real send.
type EditSaveHandler = dyn Fn(String, String);

/// What the composer is replying to: the target for the send, and how the
/// "Replying to …" bar names it.
#[derive(Clone, Debug)]
pub(super) struct ReplyTarget {
    pub(super) to: crate::store::ReplyTo,
    pub(super) who: String,
    pub(super) snippet: String,
}

/// Default: send read receipts when a chat is viewed.
pub(super) const SEND_READ_RECEIPTS: bool = true;

/// New sender header after this idle gap (5 min), even for the same person.
pub(super) const GROUP_GAP_MS: i64 = 5 * 60 * 1000;
/// How many messages to load per page (initial open and each scroll-up).
pub(super) const PAGE_SIZE: i64 = 20;
/// How long the "New Messages" divider lingers after a chat is opened and read
/// before it dismisses itself.
pub(super) const UNREAD_DIVIDER_TTL_SECS: u64 = 4;

const CSS: &str = "
.search-row { padding: 6px 8px; margin: 0 4px; font-weight: normal; }
.search-more { margin: 0 12px; }
.search-icon { border-radius: 8px; background-color: alpha(currentColor, 0.08); }
.media-tile { border-radius: 6px; background-color: alpha(currentColor, 0.08); }
.media-grid { background: none; padding: 6px; }
.media-grid > child { padding: 2px; }
.cloud-file { border-radius: 16px; font-weight: normal; }
.unread-badge {
  background-color: @accent_bg_color;
  color: @accent_fg_color;
  border-radius: 999px;
  padding: 0px 7px;
  margin: 4px 2px;
  font-weight: bold;
  font-size: 0.85em;
}
.sender-name {
  font-weight: bold;
  font-size: 0.9em;
  color: @accent_color;
  margin-left: 2px;
}
.unread-marker {
  color: @accent_color;
  font-size: 0.8em;
  font-weight: bold;
}
.bubble {
  border-radius: 18px;
  padding: 6px 12px;
}
.bubble-in {
  background-color: #e7e7ea;
  color: #161616;
}
.bubble-out {
  background-color: #1b7ffb;
  color: #ffffff;
}
.attachment-image {
  border-radius: 14px;
  background-color: #00000010;
}
.live-photo-button, .media-overlay-button {
  min-width: 32px;
  min-height: 32px;
  padding: 4px;
  border-radius: 999px;
  background-color: alpha(#000000, 0.72);
  color: #ffffff;
}
.live-photo-button:hover, .media-overlay-button:hover {
  background-color: alpha(#000000, 0.86);
}
.lightbox-dim {
  background-color: rgba(0, 0, 0, 0.8);
}
/* Empty-state illustration: double the default AdwStatusPage icon size
   (128px) so the artwork reads as a proper hero graphic, not an icon. */
statuspage.empty-hero > scrolledwindow > viewport > box > clamp > box > .icon {
  -gtk-icon-size: 168px;
}
/* Hide the built-in pencil/edit icon on AdwEntryRow — the rows are clearly
   editable, and the icon is a hard-coded widget in the template with no
   Rust API to disable. `-gtk-icon-source: none` doesn't work because the
   icon is set via GtkImage's `icon-name` property, so we use opacity. */
row.entry image.edit-icon {
  opacity: 0;
}
.unread-pill {
  padding: 4px 14px;
  font-size: 0.9em;
}
.typing-dot {
  min-width: 7px;
  min-height: 7px;
  border-radius: 99px;
  background-color: #7c7c80;
  animation: typing-pulse 1.3s infinite ease-in-out;
}
.typing-dot-2 {
  animation-delay: 0.18s;
}
.typing-dot-3 {
  animation-delay: 0.36s;
}
@keyframes typing-pulse {
  0%, 65%, 100% {
    opacity: 0.3;
  }
  32% {
    opacity: 0.95;
  }
}
@keyframes bubble-appear {
  from {
    opacity: 0;
  }
  to {
    opacity: 1;
  }
}
.bubble-appear {
  animation: bubble-appear 0.2s ease-out;
}

/* Reactions on message bubbles: grey from others, blue from me, with a rim
   that sets them off from the bubble under them. */
.reaction-chip,
.reaction-chip-self {
  font-size: 0.9em;
  padding: 2px 7px;
  border-radius: 999px;
  border: 2px solid @window_bg_color;
  background-color: #e7e7ea;
  color: #161616;
}
/* Mine, as on the phone. */
.reaction-chip-self {
  background-color: #1b7ffb;
  color: #ffffff;
}
popover.message-menu button { min-height: 36px; }
popover.message-menu button.circular { min-width: 38px; min-height: 38px; }

/* iMessage rich link (sender-generated preview) card. */
.link-preview {
  padding: 8px;
  border-radius: 12px;
  border: 1px solid alpha(currentColor, 0.08);
  background-color: alpha(currentColor, 0.03);
  min-width: 0;
}
.link-preview:hover {
  background-color: alpha(currentColor, 0.06);
}
.link-preview-thumb {
  border-radius: 8px;
  background-color: alpha(currentColor, 0.08);
}
.link-preview-title {
  font-weight: 600;
}
.link-preview-desc {
  color: alpha(currentColor, 0.65);
}
.link-preview-host {
  color: alpha(currentColor, 0.55);
  font-size: 0.85em;
}
.link-preview-placeholder {
  color: alpha(currentColor, 0.55);
  font-style: italic;
}
.link-preview-thumb-fallback {
  border-radius: 8px;
  background-color: alpha(currentColor, 0.08);
  color: alpha(currentColor, 0.5);
}
.crop-indicator {
  border-radius: 999px;
  border: 2px solid @accent_bg_color;
  background-color: rgba(255, 255, 255, 0.25);
}
.crop-viewport {
  border: 1px solid alpha(currentColor, 0.4);
}
/* Chat-list row in selection mode when its chat is selected. The accent
   colour is visually distinct against both light and dark themes. */
.chat-row-selected {
  background-color: alpha(@accent_bg_color, 0.25);
  border-left: 4px solid @accent_bg_color;
}
/* Inline replies: the quote of the original on a tinted band at the top of
   a reply's bubble (currentColor keeps it right on both bubble colours), a
   brief highlight on the original when jumped to, and the composer's bar. */
button.reply-quote {
  background-color: alpha(currentColor, 0.06);
  background-image: none;
  border: none;
  border-left: 3px solid alpha(currentColor, 0.45);
  font-weight: normal;
  border-radius: 8px;
  box-shadow: none;
  color: inherit;
  padding: 3px 8px;
  margin: 3px -6px 5px -6px;
  min-height: 0;
}
button.reply-quote:hover {
  background-color: alpha(currentColor, 0.12);
}
.reply-quote-name {
  font-weight: bold;
  font-size: 0.82em;
}
.reply-quote-text {
  font-size: 0.85em;
  font-weight: normal;
  opacity: 0.8;
}
.reply-flash {
  outline: 2px solid @accent_bg_color;
  outline-offset: 2px;
  border-radius: 18px;
}
.reply-banner {
  background-color: alpha(currentColor, 0.05);
  border-left: 3px solid @accent_bg_color;
  border-radius: 8px;
  padding: 4px 4px 4px 10px;
}
.reply-banner-title {
  color: @accent_color;
  font-weight: bold;
  font-size: 0.85em;
}
.reply-banner-text {
  font-size: 0.9em;
  opacity: 0.75;
}
";


/// Cheap-to-clone bundle the UI closures share.
#[derive(Clone)]
struct Ui {
    store: Store,
    backend: Arc<dyn Backend>,
    /// Receive-loop event channel; used to refresh after an automatic
    /// post-re-verification sync.
    notify: async_channel::Sender<RecvEvent>,
    split: adw::NavigationSplitView,
    content_page: adw::NavigationPage,
    /// The open chat's face, over its name in the header.
    header_face: gtk::Box,
    /// The sidebar's floating bars; its list leaves room for them.
    sidebar_bars: adw::ToolbarView,
    pins: Rc<RefCell<pins::PinState>>,
    recording: Rc<RefCell<audio::Recording>>,
    /// Takes the composer's place while a voice message is recorded.
    recording_bar: gtk::Box,
    compose: gtk::Box,
    /// The progress of the export under way.
    export_running: Rc<RefCell<Option<adw::Dialog>>>,
    rename_button: gtk::Button,
    /// Audio and video call buttons for the open chat.
    call_buttons: gtk::Box,
    calls: Rc<calls::Calls>,
    // The sidebar: a ListView over `chat_model` (one BoxedAnyObject holding a
    // ChatSummary per chat, in `chats` order). It only builds rows that are
    // on screen, so ~1,500 chats show as fast as 20.
    chat_list: gtk::ListView,
    chat_model: gtk::gio::ListStore,
    chat_selection_model: gtk::SingleSelection,
    chats: Rc<RefCell<Vec<ChatSummary>>>,
    /// Those among them in the list that is open, as the sidebar has them.
    shown: Rc<RefCell<Vec<ChatSummary>>>,
    folder: Rc<Cell<crate::filter::Folder>>,
    folder_action: gtk::gio::SimpleAction,
    /// The lists in the filter menu, as labelled and by name.
    lists: Rc<RefCell<Vec<(String, &'static str)>>>,
    search_field: gtk::SearchEntry,
    /// The passcode was given, and nothing locked the hidden chats since.
    hidden_open: Rc<Cell<bool>>,
    hidden_draft: Rc<RefCell<Option<(i64, String)>>>,
    passcode_dialog: Rc<RefCell<Option<adw::Dialog>>>,
    /// Counts the times the window lost or got back the focus.
    away: Rc<Cell<u64>>,
    filter_menu: gtk::gio::Menu,
    filter_button: gtk::MenuButton,
    sidebar_page: adw::NavigationPage,
    // BoxedAnyObjects currently in `chat_model`, parallel to `chats`. Reused
    // across refreshes so unchanged rows keep their widget and avatar.
    chat_objects: Rc<RefCell<Vec<glib::BoxedAnyObject>>>,
    chat_paint_pending: Rc<Cell<bool>>,
    msg_container: gtk::Box,
    scroller: gtk::ScrolledWindow,
    /// The chat's background.
    wall: gtk::Picture,
    client: ImClient,
    connection: Connection,
    handles: Vec<String>,
    contacts: Rc<RefCell<Vec<Contact>>>,
    open_summary: Rc<RefCell<Option<ChatSummary>>>,
    // Pagination state for the open chat.
    page_oldest: Rc<RefCell<Option<(i64, i64)>>>,
    /// Set while an old part of the chat is shown that ends before now.
    page_newest: Rc<RefCell<Option<(i64, i64)>>>,
    latest_pill: gtk::Button,
    /// More of what comes after `page_newest` is on its way.
    newer_loading: Rc<Cell<bool>>,
    /// The next refresh adds to the end without following it.
    reading_on: Rc<Cell<bool>>,
    /// The next refresh of the open chat draws everything again.
    force_rebuild: Rc<Cell<bool>>,
    /// Attachments already asked for from iCloud in this run.
    cloud_asked: Rc<RefCell<HashSet<String>>>,
    /// The open "Photos, Links & Files" dialog.
    library: Rc<RefCell<Option<adw::Dialog>>>,
    library_button: gtk::Button,
    page_has_more: Rc<RefCell<bool>>,
    page_loading: Rc<RefCell<bool>>,
    // First-unread anchor for the open chat: (guid, date). The divider is placed
    // before this message; while it isn't loaded, the floating pill is shown.
    unread: Rc<RefCell<Option<(String, i64)>>>,
    unread_marker_shown: Rc<RefCell<bool>>,
    // Handle to the drawn divider widget (so it can be removed in place) and a
    // generation guard for its self-dismiss timer.
    unread_marker: Rc<RefCell<Option<gtk::Widget>>>,
    unread_dismiss_gen: Rc<Cell<u64>>,
    unread_pill: gtk::Button,
    // Compose entry, and outbound-typing bookkeeping: whether we currently have
    // a typing=true outstanding, and a generation guard for the idle-stop timer.
    // `entry` is retained on the Ui for completeness but read-back happens via
    // the per-handler clones captured at build time, so the field itself is
    // unread — kept rather than dropped to avoid churning the struct layout.
    #[allow(dead_code)]
    entry: gtk::Entry,
    typing_sent: Rc<Cell<bool>>,
    typing_idle_gen: Rc<Cell<u64>>,
    // Inbound typing indicator lives as the trailing item in the timeline. We
    // track whether it's active (so it can be re-added after a rebuild clears the
    // container) and hold a handle to the live row (so it can be removed without
    // a rebuild). `typing_gen` guards the auto-expire timer.
    typing_active: Rc<Cell<bool>>,
    typing_row: Rc<RefCell<Option<gtk::Widget>>>,
    typing_gen: Rc<Cell<u64>>,
    // Set when a message supersedes the typing indicator, so the next rebuild
    // fades the new bubble in (in place of the dots) instead of popping it.
    morph_pending: Rc<Cell<bool>>,
    // Whether the window currently has focus. Messages that arrive while it
    // doesn't are held as unread until the user comes back.
    focused: Rc<Cell<bool>>,
    // While a rebuild's layout settles, transient scroll resets must not toggle
    // the bottom-follow. `settling` suppresses that; `settle_gen` lets the latest
    // scroll request own the clear so overlapping rebuilds don't end it early.
    settling: Rc<Cell<bool>>,
    settle_gen: Rc<Cell<u64>>,
    // Coalesces the receive-loop's per-message refresh pulses so a burst (e.g.
    // the backlog drained on startup) collapses into a single sidebar rebuild
    // instead of flickering through dozens.
    refresh_gen: Rc<Cell<u64>>,
    // Desktop notifications: highest message date already considered, and the
    // toplevel window (for raising it when a notification is clicked).
    notify_watermark: Rc<Cell<i64>>,
    window: Rc<RefCell<Option<gtk::Window>>>,
    // Chats we currently have a desktop notification posted for, so we can
    // withdraw it once the chat is read — including reads synced from another
    // device, which clear unread without us opening the chat here.
    notified_chats: Rc<RefCell<HashSet<i64>>>,
    /// Those among them about a note to oneself, which never counts as unread.
    notified_notes: Rc<RefCell<HashSet<i64>>>,
    // Debounce registry for pending notifications.
    pending_notifications: Rc<RefCell<pending::PendingNotifications>>,
    // Cleared once on the first chat load, to sweep stale notifications left in
    // the center by a previous session (read elsewhere while we were closed).
    notify_swept: Rc<Cell<bool>>,
    // Live link preview cards currently shown in the open chat, keyed by
    // `(guid, part_idx)`. Lets the in-place `refresh_link_card` find the card
    // and replace it on a placeholder→fillin without rebuilding the whole
    // timeline. Cleared on every `populate_messages` rebuild.
    preview_cards: Rc<RefCell<std::collections::HashMap<(String, i64), gtk::Widget>>>,
    // File the user has picked but not yet sent. While `Some`, the compose
    // area shows a chip with the file name + a remove button. Either path —
    // typing a caption and pressing send, or pressing send with an empty
    // entry — clears this and dispatches backend.send_attachment with the
    // entry text (or None when the entry is empty).
    pending_attachment: Rc<RefCell<Option<PendingAttachment>>>,
    pending_chip: gtk::Box,
    pending_chip_label: gtk::Label,
    pending_chip_icon: gtk::Image,
    // The message the next send answers (an inline reply), while the
    // "Replying to …" bar shows. Cleared on send, on cancel, and on
    // switching chats.
    reply_target: Rc<RefCell<Option<ReplyTarget>>>,
    reply_chip: gtk::Box,
    reply_chip_title: gtk::Label,
    reply_chip_text: gtk::Label,
    compose_outer: gtk::Box,
    /// Swaps the content pane between the empty-state illustration (no chat
    /// open) and the timeline + compose view.
    content_stack: gtk::Stack,
    /// Guids of non-tapback messages currently rendered as bubbles, in order.
    /// Used by `plan_chat_update` to decide between Noop / Append / UpdateReceipt /
    /// Rebuild. Updated after every populate_messages call and after every in-place
    /// update path.
    rendered_guids: Rc<RefCell<Vec<String>>>,
    /// Text currently shown in the receipt label, or `None` if no label is shown.
    /// The placeholder ("\u{200b}") counts as `Some("\u{200b}")`.
    current_receipt_text: Rc<RefCell<Option<String>>>,
    /// Handle to the receipt label widget currently in msg_container, or `None` if
    /// no label is shown. Used for in-place text updates and for removal.
    receipt_label: Rc<RefCell<Option<gtk::Label>>>,
    /// Maps target message guid → ChipEntry. Populated after every populate_messages
    /// rebuild and after every append/prepend, used by `reload_messages` to apply
    /// `UpdateChips` in place without rebuilding the view.
    current_chips: Rc<RefCell<std::collections::HashMap<String, ChipEntry>>>,
    /// Snapshot of the `LiveReactionSummary` maps currently rendered. Used to
    /// compute chip changes (prev_reactions) in `reload_messages`.
    current_reactions: Rc<RefCell<std::collections::BTreeMap<String, Vec<LiveReactionSummary>>>>,
    /// Text currently rendered in each bubble, keyed by guid. Used by
    /// `plan_chat_update` to detect text changes (edits) and pick `EditText`
    /// instead of `Noop` or `Rebuild`. Updated after every populate_messages
    /// rebuild and after every in-place text update.
    current_text: Rc<RefCell<std::collections::HashMap<String, String>>>,
    /// Attachments currently rendered for each message, keyed by guid. Used to
    /// detect when a refresh makes a locally available image renderable.
    current_attachments: Rc<RefCell<std::collections::HashMap<String, Vec<StoredAttachment>>>>,
    /// Banner shown at the top of the content pane reflecting the iMessage
    /// identity registration state (re-registering, transient failure, logged
    /// out by Apple).
    reg_banner: adw::Banner,
    /// Banner shown when an automatic iCloud sync failed because Apple
    /// requires the user to re-verify their Apple ID.
    sync_banner: adw::Banner,
    /// Guards repeated LoggedOut desktop notifications: set to true once a
    /// notification has been sent for the current LoggedOut episode, reset
    /// back to false when Registered arrives.
    reg_notified: Rc<Cell<bool>>,
    /// True while an automatic 6005 registration recovery is running.
    heal_in_flight: Rc<Cell<bool>>,
    /// Set when that recovery failed on the Apple ID password itself. No
    /// further automatic attempts until the user re-enters it, so a bad
    /// saved password is never replayed against Apple on every retry cycle.
    heal_blocked: Rc<Cell<bool>>,
    /// True while the banner button opens the re-auth dialog rather than
    /// preferences.
    banner_reauth: Rc<Cell<bool>>,
    /// Selection mode state for the chat list. When `is_selecting()`, left-click
    /// on a row toggles selection instead of opening the chat. Right-click shows
    /// a context menu with Select/Delete actions.
    chat_selection: Rc<RefCell<ChatSelectionState>>,
}

/// Swap the window over to the messaging UI and start receiving. Called once a
/// live session exists (restored or freshly registered).
/// What started an automatic catch-up sync. Only the log and the retry
/// policy differ.
#[cfg(feature = "rustpush")]
#[derive(Clone, Copy, Debug)]
enum CatchUpTrigger {
    Launch,
    Wake,
    Periodic,
}

/// When this process last started a catch-up sync (unix ms, 0 = never), so
/// the periodic timer retries a failing sync once per interval.
#[cfg(feature = "rustpush")]
static LAST_CATCH_UP_ATTEMPT_MS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

/// Everything an automatic catch-up sync needs, cloned into each trigger.
#[cfg(feature = "rustpush")]
#[derive(Clone)]
struct CatchUp {
    backend: Arc<dyn Backend>,
    store: Store,
    /// The receive loop's event channel: a sync that stored anything pulses
    /// the UI through it, as a pushed message would.
    notify: async_channel::Sender<RecvEvent>,
}

#[cfg(feature = "rustpush")]
impl CatchUp {
    /// Pull from iCloud whatever push did not deliver, if
    /// [`crate::sync::catch_up_due`] says one is due.
    async fn run(&self, trigger: CatchUpTrigger) {
        let state_dir = glib::user_data_dir().join("bubbles");
        let now = now_ms();
        let last_success = crate::sync::read_last_cloud_sync(&state_dir);
        let last_attempt = match trigger {
            CatchUpTrigger::Periodic => {
                Some(LAST_CATCH_UP_ATTEMPT_MS.load(Ordering::Relaxed)).filter(|t| *t > 0)
            }
            CatchUpTrigger::Launch | CatchUpTrigger::Wake => None,
        };
        let scan_pending = crate::sync::scan_pending(&state_dir);
        if !crate::sync::catch_up_due(
            last_success,
            last_attempt,
            scan_pending,
            now,
            crate::sync::CATCH_UP_INTERVAL_MS,
        ) {
            if !matches!(trigger, CatchUpTrigger::Periodic) {
                log::info!(
                    "catch-up sync ({trigger:?}): skipped, last clean sync {} s ago",
                    last_success.map_or(-1, |t| (now - t) / 1000)
                );
            }
            return;
        }
        LAST_CATCH_UP_ATTEMPT_MS.store(now, Ordering::Relaxed);

        // Resume fires before Wi-Fi has re-associated; a sync started in that
        // gap fails on its first lookup.
        let after_resume = matches!(trigger, CatchUpTrigger::Wake);
        if after_resume && !crate::sync::wait_for_network(std::time::Duration::from_secs(60)).await {
            log::warn!("catch-up sync ({trigger:?}): network not back after 60s; trying anyway");
        }
        // Only an unfinished initial scan looks at the cutoff; keep it where
        // the launch sync always had it.
        let day2 = 48 * 60 * 60 * 1000;
        let cutoff_ms = crate::sync::read_last_alive(&state_dir)
            .unwrap_or(now - day2)
            .max(now - day2);
        let mut result = self.backend.sync_missed_messages(&self.store, cutoff_ms, false).await;
        if after_resume
            && result.error.as_deref().is_some_and(crate::sync::is_connectivity_error)
        {
            log::warn!(
                "catch-up sync ({trigger:?}): connectivity failure ({}); retrying in 15s",
                result.error.as_deref().unwrap_or_default()
            );
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            result = self.backend.sync_missed_messages(&self.store, cutoff_ms, false).await;
        }
        log::info!("catch-up sync ({trigger:?}): {result:?}");
        if let Some(error) = result.error.as_deref() {
            if error.contains(crate::protocol::APPLE_LOGIN_FAILED_PREFIX) {
                let _ = self
                    .notify
                    .send(RecvEvent::SyncNeedsReverify {
                        reason: error.to_string(),
                    })
                    .await;
            }
        } else {
            let _ = self.notify.send(RecvEvent::SyncClean).await;
        }
        if result.messages_processed > 0 || result.deleted > 0 || result.spam_hidden > 0 {
            let _ = self.notify.send(RecvEvent::Applied).await;
        }
    }
}


pub fn enter_messaging(
    nav: &adw::NavigationView,
    backend: &Arc<dyn Backend>,
    store: Store,
    connection: Connection,
    client: ImClient,
    handles: Vec<String>,
    monitor: &Arc<crate::power::PowerMonitor>,
) {
    install_css();

    // Receive loop -> persist -> pulse -> refresh.
    let (tx, rx) = async_channel::unbounded::<RecvEvent>();

    // --- sidebar (chat list) ---
    // Rows are built by `chat_factory` (wired below, once `ui` exists) only
    // for the chats on screen.
    let chat_model = gtk::gio::ListStore::new::<glib::BoxedAnyObject>();
    let chat_selection_model = gtk::SingleSelection::builder()
        .model(&chat_model)
        .autoselect(false)
        .can_unselect(true)
        .build();
    let chat_factory = gtk::SignalListItemFactory::new();
    let chat_list = gtk::ListView::builder()
        .model(&chat_selection_model)
        .factory(&chat_factory)
        .single_click_activate(true)
        .build();
    chat_list.add_css_class("navigation-sidebar");

    // Compose entry is hoisted out of the `compose` box so the chat-list and
    // message-container click handlers can capture it and clear its own text
    // selection when the user clicks elsewhere.
    let entry = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("Message")
        .build();
    // GTK's built-in emoji picker: a dim emoji glyph inside the entry (right
    // side) that opens the chooser and inserts into the text — functional.
    entry.set_show_emoji_icon(true);
    entry.set_has_frame(false);
    // Gaining focus on the compose box is the reliable signal that the user
    // just clicked into it (the entry's own GestureClick swallows the event
    // for cursor placement, so a Bubble-phase gesture never sees it). Drop
    // any in-progress text selection/cursor in the open message at that point.
    let entry_focus = gtk::EventControllerFocus::new();
    entry_focus.connect_enter(move |_ctrl| deselect_all_labels());
    entry.add_controller(entry_focus);

    // Hamburger menu at the end of the sidebar header.
    let main_menu = gtk::gio::Menu::new();
    main_menu.append(Some("Mark All as Read"), Some("menu.mark-all-read"));
    main_menu.append(Some("Export All Chats…"), Some("menu.export-all"));
    main_menu.append(Some("FaceTime"), Some("menu.facetime"));
    main_menu.append(Some("Camera & Sound Test"), Some("menu.av-test"));
    main_menu.append(Some("Preferences"), Some("menu.preferences"));
    main_menu.append(Some("About"), Some("menu.about"));
    // Closing the window only hides it; this really stops the app.
    let quit_section = gtk::gio::Menu::new();
    quit_section.append(Some("Restart Bubbles"), Some("menu.restart"));
    quit_section.append(Some("Quit Bubbles"), Some("menu.quit"));
    main_menu.append_section(None, &quit_section);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Main Menu")
        .menu_model(&main_menu)
        .css_classes(["glass"])
        .valign(gtk::Align::Center)
        .margin_start(6)
        .build();
    // New chat, beside the search field at the bottom of the sidebar.
    let plus_button = gtk::Button::from_icon_name("document-edit-symbolic");
    plus_button.add_css_class("glass");
    plus_button.set_tooltip_text(Some("New Chat"));
    // iCloud sync status at the bottom of the sidebar, like Messages on a
    // Mac: a one-line label over a progress bar, hidden unless a sync is
    // running. It polls `Backend::sync_progress` twice a second (a cheap
    // snapshot read), so every sync trigger, manual or automatic, shows here
    // without any extra wiring.
    let sync_status_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    sync_status_label.add_css_class("dim-label");
    sync_status_label.add_css_class("caption");
    let sync_status_bar = gtk::ProgressBar::builder().hexpand(true).build();
    let sync_status = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .margin_start(12)
        .margin_end(12)
        .margin_top(6)
        .margin_bottom(6)
        .visible(false)
        .build();
    sync_status.append(&sync_status_label);
    sync_status.append(&sync_status_bar);
    {
        let backend = backend.clone();
        let status = sync_status.clone();
        let label = sync_status_label.clone();
        let bar = sync_status_bar.clone();
        let active_since: Cell<Option<std::time::Instant>> = Cell::new(None);
        glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
            let p = backend.sync_progress();
            if !p.active {
                active_since.set(None);
                if status.is_visible() {
                    status.set_visible(false);
                }
                return glib::ControlFlow::Continue;
            }
            let started = active_since.get().unwrap_or_else(|| {
                let now = std::time::Instant::now();
                active_since.set(Some(now));
                now
            });
            if !show_sync_banner(p.scanning, started.elapsed()) {
                return glib::ControlFlow::Continue;
            }
            // One short line that fits the sidebar at any width; the bar
            // carries the progress.
            label.set_text("Syncing with iCloud…");
            match p.total_estimate {
                Some(total) if p.scanning && total >= p.records_scanned => {
                    bar.set_fraction(p.records_scanned as f64 / total as f64);
                }
                _ => bar.pulse(),
            }
            if !status.is_visible() {
                status.set_visible(true);
            }
            glib::ControlFlow::Continue
        });
    }

    // Search field above the list; results take the list's place.
    let search_field = gtk::SearchEntry::builder()
        .placeholder_text("Search")
        .search_delay(150)
        .hexpand(true)
        .css_classes(["glass", "search-glass"])
        .build();
    let search_results = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let sidebar_stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(180)
        .build();
    sidebar_stack.add_named(&scrolled(&chat_list), Some("chats"));
    sidebar_stack.add_named(&scrolled(&search_results), Some("results"));
    let search_line = gtk::Box::builder()
        .spacing(8)
        .margin_start(12)
        .margin_end(12)
        .margin_top(8)
        .margin_bottom(12)
        .build();
    search_line.append(&search_field);
    search_line.append(&plus_button);
    let sidebar_bottom = gtk::Box::new(gtk::Orientation::Vertical, 0);
    sidebar_bottom.append(&sync_status);
    sidebar_bottom.append(&search_line);

    let filter_menu = gtk::gio::Menu::new();
    let filter_button = gtk::MenuButton::builder()
        .icon_name("ob-filter-symbolic")
        .tooltip_text("Filter Messages")
        .menu_model(&filter_menu)
        .css_classes(["glass"])
        .valign(gtk::Align::Center)
        .build();
    let (sidebar, sidebar_bars) = page(
        "Messages",
        &sidebar_stack,
        Some(sidebar_bottom.upcast_ref()),
        Some(menu_button.upcast_ref()),
        Some(filter_button.upcast_ref()),
        None,
    );
    sidebar_bars.bind_property("top-bar-height", &search_results, "margin-top").sync_create().build();
    sidebar_bars.bind_property("bottom-bar-height", &search_results, "margin-bottom").sync_create().build();

    // --- content (persistent timeline + compose) ---
    let msg_container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .margin_top(8)
        .margin_bottom(8)
        .build();
    // Click anywhere in the message area that ISN'T a selectable label's
    // text — i.e. the bubble background, an attachment, empty timeline
    // space — should drop the in-progress text selection and cursor. The
    // label's internal textview consumes clicks on the text itself, so
    // those clicks never reach this gesture and don't get spuriously cleared.
    // Also clear any text selection the user has made inside the compose
    // entry — they're now interacting with messages, not drafting one.
    let entry_for_msg = entry.clone();
    let msg_container_click = gtk::GestureClick::new();
    msg_container_click.set_propagation_phase(gtk::PropagationPhase::Bubble);
    msg_container_click.connect_released(move |_gesture, _n, _x, _y| {
        log::debug!("msg_container click fired");
        deselect_all_labels();
        defocus_entry(&entry_for_msg);
    });
    msg_container.add_controller(msg_container_click);
    let msg_scroller = scrolled(&msg_container);
    // The container gesture above only sees clicks that hit the container
    // or bubble up from its children. Clicks on the scrolled window's empty
    // viewport (the chat-view background below all messages) target the
    // viewport, not the container, so they never reach that gesture. This
    // one catches them — same bubble phase, same handlers — so the entry
    // selection clears no matter where in the chat view the user clicks.
    let entry_for_scroller = entry.clone();
    let msg_scroller_click = gtk::GestureClick::new();
    msg_scroller_click.set_propagation_phase(gtk::PropagationPhase::Bubble);
    msg_scroller_click.connect_released(move |_gesture, _n, _x, _y| {
        deselect_all_labels();
        defocus_entry(&entry_for_scroller);
    });
    msg_scroller.add_controller(msg_scroller_click);

    // Floating "more unread above" pill, layered over the timeline. Hidden until
    // a chat with not-yet-loaded unread messages is opened.
    let unread_pill = gtk::Button::builder()
        .label("↑ Earlier unread messages")
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Start)
        .margin_top(10)
        .visible(false)
        .build();
    apply_text_scale(&unread_pill, 12.0);
    unread_pill.add_css_class("osd");
    unread_pill.add_css_class("pill");
    unread_pill.add_css_class("unread-pill");

    let msg_overlay = gtk::Overlay::new();
    let (over_wall, wall) = looks::behind(&msg_scroller);
    msg_overlay.set_child(Some(&over_wall));
    msg_overlay.add_overlay(&unread_pill);
    // Shown while an old part of the chat is open.
    let latest_pill = gtk::Button::builder()
        .label("Newest messages ↓")
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .margin_bottom(10)
        .visible(false)
        .css_classes(["osd", "pill", "unread-pill"])
        .build();
    apply_text_scale(&latest_pill, 12.0);
    msg_overlay.add_overlay(&latest_pill);

    let attach = gtk::Button::from_icon_name("list-add-symbolic");
    attach.add_css_class("glass");
    attach.set_valign(gtk::Align::Center);
    attach.set_tooltip_text(Some("Attach a file"));
    // `entry` is created up top (right after `chat_list`) so the chat-list
    // and message-container click handlers can reach it.
    let send = gtk::Button::from_icon_name("ob-send-symbolic");
    send.add_css_class("circular");
    send.add_css_class("send");
    send.set_valign(gtk::Align::Center);
    send.set_tooltip_text(Some("Send"));

    let compose = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(8)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    let compose_pill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    compose_pill.add_css_class("glass");
    compose_pill.add_css_class("compose-pill");
    compose_pill.append(&entry);
    // The microphone is where the send button comes up once there is text.
    let mic = gtk::Button::from_icon_name("audio-input-microphone-symbolic");
    mic.set_css_classes(&["circular", "flat", "mic"]);
    mic.set_valign(gtk::Align::Center);
    mic.set_tooltip_text(Some("Record a Voice Message"));
    let ends = gtk::Overlay::builder().child(&mic).build();
    ends.add_overlay(&send);
    compose_pill.append(&ends);
    compose.append(&attach);
    compose.append(&compose_pill);

    // Pending-attachment chip row: icon + file name + close button.
    let pending_chip = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_start(8)
        .margin_end(8)
        .margin_top(4)
        .margin_bottom(0)
        .visible(false)
        .build();
    let pending_chip_icon = gtk::Image::new();
    pending_chip_icon.set_pixel_size(48);
    pending_chip.append(&pending_chip_icon);
    let pending_chip_label = gtk::Label::new(None);
    pending_chip.append(&pending_chip_label);
    let pending_chip_close = gtk::Button::from_icon_name("window-close-symbolic");
    pending_chip_close.add_css_class("flat");
    pending_chip_close.set_valign(gtk::Align::Center);
    pending_chip_close.set_focus_on_click(false);
    pending_chip.append(&pending_chip_close);

    // The send button is there only when there is something to send.
    {
        let (send, entry, chip, mic) = (send.clone(), entry.clone(), pending_chip.clone(), mic.clone());
        let arm = Rc::new(move || {
            let armed = !entry.text().trim().is_empty() || chip.get_visible();
            send.set_can_target(armed);
            mic.set_opacity(if armed { 0.0 } else { 1.0 });
            mic.set_sensitive(!armed);
            if armed {
                send.add_css_class("armed");
            } else {
                send.remove_css_class("armed");
            }
        });
        arm();
        let arm2 = arm.clone();
        pending_chip.connect_visible_notify(move |_| arm2());
        compose_pill.connect_map({
            let arm = arm.clone();
            move |_| arm()
        });
        send_arming(&compose_pill, arm);
    }

    // "Replying to …" bar: shown while the next send is an inline reply.
    // Who, in the accent colour, over a one-line taste of their message.
    let reply_chip = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_start(10)
        .margin_end(10)
        .margin_top(6)
        .margin_bottom(2)
        .visible(false)
        .build();
    reply_chip.add_css_class("glass");
    reply_chip.add_css_class("reply-banner");
    let reply_chip_lines = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let reply_chip_title = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    reply_chip_title.add_css_class("reply-banner-title");
    let reply_chip_text = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    reply_chip_text.add_css_class("reply-banner-text");
    reply_chip_lines.append(&reply_chip_title);
    reply_chip_lines.append(&reply_chip_text);
    reply_chip.append(&reply_chip_lines);
    let reply_chip_close = gtk::Button::from_icon_name("window-close-symbolic");
    reply_chip_close.add_css_class("flat");
    reply_chip_close.set_valign(gtk::Align::Center);
    reply_chip_close.set_focus_on_click(false);
    reply_chip_close.set_tooltip_text(Some("Cancel reply"));
    reply_chip.append(&reply_chip_close);

    // Outer vertical box: chip rows above the compose bar.
    let compose_outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .build();
    compose_outer.append(&reply_chip);
    compose_outer.append(&pending_chip);
    compose_outer.append(&compose);
    let recording_bar = gtk::Box::builder()
        .spacing(8)
        .margin_top(8)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .visible(false)
        .css_classes(["glass", "compose-pill"])
        .build();
    compose_outer.append(&recording_bar);
    // Hidden until a chat is opened — the compose bar only makes sense
    // when the user is inside a conversation.
    compose_outer.set_visible(false);

    // Rename action in the chat header; only meaningful with a chat open, so it
    // starts insensitive and open_chat enables it.
    let rename_button = gtk::Button::from_icon_name("document-edit-symbolic");
    rename_button.set_tooltip_text(Some("Rename conversation"));
    rename_button.set_sensitive(false);
    let call_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    call_buttons.set_sensitive(false);
    let header_end = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header_end.add_css_class("glass");
    header_end.set_valign(gtk::Align::Center);
    header_end.append(&call_buttons);
    let library_button = gtk::Button::from_icon_name("image-x-generic-symbolic");
    library_button.set_tooltip_text(Some("Photos, Links & Files"));
    library_button.set_sensitive(false);
    let date_button = gtk::MenuButton::builder()
        .icon_name("x-office-calendar-symbolic")
        .tooltip_text("Go to Date")
        .build();
    header_end.append(&date_button);
    header_end.append(&library_button);
    header_end.append(&rename_button);

    // Whose chat it is: their face over their name. Opens the same page as the
    // photos button.
    let header_face = gtk::Box::builder().halign(gtk::Align::Center).build();
    let header_name = gtk::Label::builder()
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes(["glass", "chat-heading-name"])
        .halign(gtk::Align::Center)
        .build();
    let heading_lines = gtk::Box::new(gtk::Orientation::Vertical, 0);
    heading_lines.set_margin_top(4);
    heading_lines.append(&header_face);
    heading_lines.append(&header_name);
    let heading = gtk::Button::builder()
        .child(&heading_lines)
        .css_classes(["flat", "chat-heading"])
        .sensitive(false)
        .build();
    library_button.bind_property("sensitive", &heading, "sensitive").sync_create().build();
    // Neither means anything until a chat is open.
    library_button.bind_property("sensitive", &heading, "visible").sync_create().build();
    library_button.bind_property("sensitive", &header_end, "visible").sync_create().build();
    {
        let library_button = library_button.clone();
        heading.connect_clicked(move |_| library_button.emit_clicked());
    }

    // Empty-state illustration shown in the content pane before any chat is
    // opened. Sits behind the same content page as the timeline, swapped in via
    // a Stack. In collapsed (narrow) mode the split view hides the content pane
    // entirely until a chat is opened, so this only appears when both the
    // sidebar and the content pane are visible — the side-by-side layout.
    let empty_state = adw::StatusPage::builder()
        .icon_name("empty-state")
        .description("Pick a conversation from the sidebar to start messaging.")
        .build();
    empty_state.add_css_class("empty-hero");
    let content_stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(200)
        .build();
    content_stack.add_named(&empty_state, Some("empty"));
    content_stack.add_named(&msg_overlay, Some("chat"));
    content_stack.set_visible_child_name("empty");

    // Registration-status banner sits at the top of the content pane, above
    // the stack, so it's visible whether a chat is open or not.
    let reg_banner = adw::Banner::new("");
    reg_banner.set_revealed(false);
    let sync_banner = adw::Banner::new("");
    sync_banner.set_revealed(false);
    let (content_page, content_bars) = page(
        "Bubbles",
        &content_stack,
        Some(compose_outer.upcast_ref()),
        None,
        Some(header_end.upcast_ref()),
        Some(heading.upcast_ref()),
    );
    content_bars.add_top_bar(&sync_banner);
    content_bars.add_top_bar(&reg_banner);
    content_page.bind_property("title", &header_name, "label").sync_create().build();
    // The timeline runs under the bars; leave them room at its ends.
    let leave_room = |bar: &str, widget: &gtk::Widget, side: &str, more: i32| {
        content_bars
            .bind_property(bar, widget, side)
            .transform_to(move |_, height: i32| Some(height + more))
            .sync_create()
            .build();
    };
    leave_room("top-bar-height", msg_container.upcast_ref(), "margin-top", 8);
    leave_room("bottom-bar-height", msg_container.upcast_ref(), "margin-bottom", 8);
    leave_room("top-bar-height", unread_pill.upcast_ref(), "margin-top", 6);
    leave_room("bottom-bar-height", latest_pill.upcast_ref(), "margin-bottom", 6);

    // --- split view ---
    let split = adw::NavigationSplitView::new();
    // Room for a name, a time and an unread badge side by side.
    split.set_min_sidebar_width(280.0);
    split.set_max_sidebar_width(360.0);
    split.set_sidebar_width_fraction(0.32);
    split.set_sidebar(Some(&sidebar));
    split.set_content(Some(&content_page));

    let ui = Ui {
        store: store.clone(),
        backend: backend.clone(),
        notify: tx.clone(),
        split: split.clone(),
        content_page: content_page.clone(),
        header_face: header_face.clone(),
        sidebar_bars: sidebar_bars.clone(),
        pins: Rc::default(),
        export_running: Rc::default(),
        recording: Rc::default(),
        recording_bar: recording_bar.clone(),
        compose: compose.clone(),
        rename_button: rename_button.clone(),
        call_buttons: call_buttons.clone(),
        calls: Rc::default(),
        chat_list: chat_list.clone(),
        chat_model: chat_model.clone(),
        chat_selection_model: chat_selection_model.clone(),
        chats: Rc::new(RefCell::new(Vec::new())),
        shown: Rc::default(),
        folder: Rc::default(),
        folder_action: gtk::gio::SimpleAction::new_stateful(
            "folder",
            Some(glib::VariantTy::STRING),
            &crate::filter::Folder::Messages.name().to_variant(),
        ),
        lists: Rc::default(),
        search_field: search_field.clone(),
        hidden_open: Rc::default(),
        hidden_draft: Rc::default(),
        passcode_dialog: Rc::default(),
        away: Rc::default(),
        filter_menu,
        filter_button,
        sidebar_page: sidebar.clone(),
        chat_objects: Rc::new(RefCell::new(Vec::new())),
        chat_paint_pending: Rc::new(Cell::new(false)),
        msg_container: msg_container.clone(),
        scroller: msg_scroller.clone(),
        wall,
        client: client.clone(),
        connection: connection.clone(),
        handles: handles.clone(),
        contacts: Rc::new(RefCell::new(Vec::new())),
        open_summary: Rc::new(RefCell::new(None)),
        page_oldest: Rc::new(RefCell::new(None)),
        page_newest: Rc::new(RefCell::new(None)),
        latest_pill: latest_pill.clone(),
        newer_loading: Rc::default(),
        reading_on: Rc::default(),
        force_rebuild: Rc::new(Cell::new(false)),
        cloud_asked: Rc::new(RefCell::new(HashSet::new())),
        library: Rc::new(RefCell::new(None)),
        library_button: library_button.clone(),
        page_has_more: Rc::new(RefCell::new(false)),
        page_loading: Rc::new(RefCell::new(false)),
        unread: Rc::new(RefCell::new(None)),
        unread_marker_shown: Rc::new(RefCell::new(false)),
        unread_marker: Rc::new(RefCell::new(None)),
        unread_dismiss_gen: Rc::new(Cell::new(0)),
        unread_pill: unread_pill.clone(),
        entry: entry.clone(),
        typing_sent: Rc::new(Cell::new(false)),
        typing_idle_gen: Rc::new(Cell::new(0)),
        typing_active: Rc::new(Cell::new(false)),
        typing_row: Rc::new(RefCell::new(None)),
        typing_gen: Rc::new(Cell::new(0)),
        morph_pending: Rc::new(Cell::new(false)),
        focused: Rc::new(Cell::new(true)),
        settling: Rc::new(Cell::new(false)),
        settle_gen: Rc::new(Cell::new(0)),
        refresh_gen: Rc::new(Cell::new(0)),
        // Start the watermark at "now" so the startup backlog (past-dated) doesn't
        // fire a flood of notifications; only messages arriving live will notify.
        notify_watermark: Rc::new(Cell::new(now_ms())),
        window: Rc::new(RefCell::new(None)),
        notified_chats: Rc::new(RefCell::new(HashSet::new())),
        notified_notes: Rc::default(),
        pending_notifications: Rc::new(RefCell::new(pending::PendingNotifications::new(
            NOTIFICATION_DEBOUNCE,
            NOTIFICATION_MAX_AGE,
        ))),
        notify_swept: Rc::new(Cell::new(false)),
        preview_cards: Rc::new(RefCell::new(std::collections::HashMap::new())),
        pending_attachment: Rc::new(RefCell::new(None)),
        pending_chip: pending_chip.clone(),
        pending_chip_label: pending_chip_label.clone(),
        pending_chip_icon,
        reply_target: Rc::new(RefCell::new(None)),
        reply_chip: reply_chip.clone(),
        reply_chip_title: reply_chip_title.clone(),
        reply_chip_text: reply_chip_text.clone(),
        compose_outer: compose_outer.clone(),
        content_stack: content_stack.clone(),
        rendered_guids: Rc::new(RefCell::new(Vec::new())),
        current_receipt_text: Rc::new(RefCell::new(None)),
        receipt_label: Rc::new(RefCell::new(None)),
        current_chips: Rc::new(RefCell::new(std::collections::HashMap::new())),
        current_reactions: Rc::new(RefCell::new(std::collections::BTreeMap::new())),
        current_text: Rc::new(RefCell::new(std::collections::HashMap::new())),
        current_attachments: Rc::new(RefCell::new(std::collections::HashMap::new())),
        reg_banner: reg_banner.clone(),
        sync_banner: sync_banner.clone(),
        reg_notified: Rc::new(Cell::new(false)),
        heal_in_flight: Rc::new(Cell::new(false)),
        heal_blocked: Rc::new(Cell::new(false)),
        banner_reauth: Rc::new(Cell::new(false)),
        chat_selection: Rc::new(RefCell::new(ChatSelectionState::new())),
    };

    // Sync the compose bar visibility with the split view's content panel.
    // In collapsed (mobile) mode, pressing back hides the content panel —
    // the compose bar should hide with it. In expanded mode this is a no-op
    // because show-content stays true once open_chat sets it.
    {
        let compose_outer = compose_outer.clone();
        split.connect_notify_local(Some("show-content"), move |split, _| {
            compose_outer.set_visible(split.shows_content());
        });
    }

    // Sidebar rows: built when a chat scrolls into view, dropped when it
    // scrolls out.
    {
        let ui = ui.clone();
        chat_factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
            let Some(obj) = item.item().and_downcast::<glib::BoxedAnyObject>() else { return };
            let row = obj.borrow::<chat_list::SidebarRow>();
            let is_chat = matches!(&*row, chat_list::SidebarRow::Chat(_));
            item.set_activatable(is_chat);
            item.set_selectable(is_chat);
            item.set_focusable(is_chat);
            item.set_child(Some(&ui.sidebar_row(&row)));
        });
        chat_factory.connect_unbind(|_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                item.set_child(None::<&gtk::Widget>);
            }
        });
    }

    // Open a chat when its row is activated (or toggle selection in selection mode).
    {
        let ui = ui.clone();
        let entry_for_chat_list = entry.clone();
        chat_list.connect_activate(move |_list, position| {
            // Drop any in-progress text selection/cursor in the open message
            // (and in the entry), or the highlight lingers across chats.
            deselect_all_labels();
            defocus_entry(&entry_for_chat_list);
            let chat = chat_list::chat_at_row(&ui.shown.borrow(), position as usize).cloned();
            if let Some(chat) = chat {
                if ui.chat_selection.borrow().is_selecting() {
                    // In selection mode, toggle this chat instead of opening it,
                    // and rebind its row so its selected look follows.
                    ui.chat_selection.borrow_mut().toggle_chat(chat.id);
                    ui.redraw_chat_rows(position, 1);
                } else {
                    ui.open_chat(&chat);
                }
            }
        });
    }

    // Rename the open conversation.
    {
        let ui = ui.clone();
        rename_button.connect_clicked(move |_| ui.prompt_edit_chat());
    }
    ui.install_calls();
    ui.install_dates(&date_button);
    {
        let ui = ui.clone();
        chat_selection_model.connect_selected_notify(move |_| ui.mark_open_row());
    }
    ui.install_search(&search_field, &sidebar_stack, &search_results);
    {
        let ui = ui.clone();
        library_button.connect_clicked(move |_| ui.show_chat_library());
    }
    {
        let ui = ui.clone();
        latest_pill.connect_clicked(move |_| ui.show_latest());
    }
    {
        // Ctrl+F from anywhere in the window.
        let keys = gtk::ShortcutController::new();
        keys.set_scope(gtk::ShortcutScope::Global);
        let (field, view) = (search_field.clone(), split.clone());
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>f"),
            Some(gtk::CallbackAction::new(move |_, _| {
                view.set_show_content(false);
                field.grab_focus();
                glib::Propagation::Stop
            })),
        ));
        split.add_controller(keys);
    }

    // New Chat button in the sidebar header.
    {
        let ui = ui.clone();
        plus_button.connect_clicked(move |_| ui.show_new_chat_dialog());
    }

    // Close button on the pending-attachment chip clears it.
    {
        let ui = ui.clone();
        pending_chip_close.connect_clicked(move |_| ui.clear_pending_attachment());
    }

    // Close button on the reply bar cancels the reply.
    {
        let ui = ui.clone();
        reply_chip_close.connect_clicked(move |_| ui.clear_reply_target());
    }

    // Sidebar hamburger menu actions ("menu" group, resolved via the split).
    {
        let actions = gtk::gio::SimpleActionGroup::new();
        let mark_all_read = gtk::gio::SimpleAction::new("mark-all-read", None);
        mark_all_read.connect_activate({
            let ui = ui.clone();
            move |_, _| ui.confirm_mark_all_read()
        });
        actions.add_action(&mark_all_read);
        let export_all = gtk::gio::SimpleAction::new("export-all", None);
        export_all.connect_activate({
            let ui = ui.clone();
            move |_, _| {
                let ids = ui.chats.borrow().iter().filter(|c| ui.in_reach(c)).map(|c| c.id).collect();
                ui.show_export(ids);
            }
        });
        actions.add_action(&export_all);
        let quit = gtk::gio::SimpleAction::new("quit", None);
        quit.connect_activate(|_, _| {
            if let Some(app) = gtk::gio::Application::default() {
                app.quit();
            }
        });
        actions.add_action(&quit);
        let restart = gtk::gio::SimpleAction::new("restart", None);
        restart.connect_activate(|_, _| {
            if let Some(app) = gtk::gio::Application::default() {
                crate::restart::request(&app);
            }
        });
        actions.add_action(&restart);
        let preferences = gtk::gio::SimpleAction::new("preferences", None);
        preferences.connect_activate({
            let ui = ui.clone();
            move |_, _| ui.show_preferences()
        });
        actions.add_action(&preferences);
        ui.folder_action.connect_activate({
            let ui = ui.clone();
            move |_, name| {
                let Some(name) = name else { return };
                let chosen = crate::filter::Folder::ALL.into_iter().find(|f| Some(f.name()) == name.str());
                ui.go_to_folder(chosen.unwrap_or_default());
            }
        });
        actions.add_action(&ui.folder_action);
        let passcode = gtk::gio::SimpleAction::new("hidden-passcode", None);
        passcode.connect_activate({
            let ui = ui.clone();
            move |_, _| ui.change_passcode(|| {})
        });
        actions.add_action(&passcode);
        let facetime = gtk::gio::SimpleAction::new("facetime", None);
        facetime.connect_activate({
            let ui = ui.clone();
            move |_, _| ui.show_calls()
        });
        actions.add_action(&facetime);
        let av_test = gtk::gio::SimpleAction::new("av-test", None);
        av_test.connect_activate({
            let split = split.downgrade();
            move |_, _| {
                let win = split
                    .upgrade()
                    .and_then(|s| s.root())
                    .and_then(|r| r.downcast::<gtk::Window>().ok());
                av_test::open(None, win.as_ref(), false);
            }
        });
        actions.add_action(&av_test);
        let about = gtk::gio::SimpleAction::new("about", None);
        about.connect_activate({
            let ui = ui.clone();
            move |_, _| ui.show_about()
        });
        actions.add_action(&about);
        split.insert_action_group("menu", Some(&actions));
    }

    // Message actions ("msg" group): Reply from a bubble's menu, carrying the
    // original's (guid, who, text, has attachments); and jumping to the
    // original from a reply's quote, carrying its guid.
    {
        let actions = gtk::gio::SimpleActionGroup::new();
        let reply_ty = glib::VariantTy::new("(sssb)").expect("valid variant type");
        let reply = gtk::gio::SimpleAction::new("reply", Some(reply_ty));
        reply.connect_activate({
            let ui = ui.clone();
            move |_, param| {
                let Some((guid, who, text, has_attachments)) =
                    param.and_then(|p| p.get::<(String, String, String, bool)>())
                else {
                    return;
                };
                ui.set_reply_target(ReplyTarget {
                    to: crate::store::ReplyTo::to_message(&guid, &text),
                    who,
                    snippet: helpers::reply_snippet(Some(&text), has_attachments),
                });
            }
        });
        actions.add_action(&reply);
        let jump = gtk::gio::SimpleAction::new("jump", Some(glib::VariantTy::STRING));
        jump.connect_activate({
            let ui = ui.clone();
            move |_, param| {
                if let Some(guid) = param.and_then(|p| p.get::<String>()) {
                    ui.jump_to_message(&guid);
                }
            }
        });
        actions.add_action(&jump);
        let fetch = gtk::gio::SimpleAction::new("fetch", Some(glib::VariantTy::STRING));
        fetch.connect_activate({
            let ui = ui.clone();
            move |_, target| {
                if let Some(guid) = target.and_then(|t| t.str()) {
                    ui.fetch_clicked(guid);
                }
            }
        });
        actions.add_action(&fetch);
        let transcribe = gtk::gio::SimpleAction::new("transcribe", Some(glib::VariantTy::STRING));
        transcribe.connect_activate({
            let ui = ui.clone();
            move |_, target| {
                if let Some(guid) = target.and_then(|t| t.str()) {
                    ui.transcribe_clicked(guid);
                }
            }
        });
        actions.add_action(&transcribe);
        let link = gtk::gio::SimpleAction::new("link", Some(&<(String, String)>::static_variant_type()));
        link.connect_activate({
            let ui = ui.clone();
            move |_, target| {
                if let Some((guid, url)) = target.and_then(|t| t.get::<(String, String)>()) {
                    ui.load_link(&guid, &url);
                }
            }
        });
        actions.add_action(&link);
        let captions = gtk::gio::SimpleAction::new("captions", Some(glib::VariantTy::STRING));
        captions.connect_activate({
            let ui = ui.clone();
            move |_, target| {
                let Some(guid) = target.and_then(|t| t.str()) else { return };
                let att = ui.current_attachments.borrow().values().flatten().find(|a| a.guid.as_deref() == Some(guid)).cloned();
                if let Some(att) = att {
                    ui.transcribe(&att, true);
                }
            }
        });
        actions.add_action(&captions);
        split.insert_action_group("msg", Some(&actions));
    }

    // Load the previous page when the user scrolls near the top (ignoring the
    // transient resets a rebuild produces while it settles). The same handler
    // also tracks whether the viewport is parked at the bottom of the chat,
    // which the sticky-bottom logic below uses to keep the latest message
    // visible across viewport-size changes (window resize, sidebar collapse)
    // without yanking the user away from older history they're reading.
    {
        let ui = ui.clone();
        let adj = msg_scroller.vadjustment();
        let was_at_bottom = Rc::new(Cell::new(false));

        // value-changed: refresh the parked flag and run the existing
        // pagination check (which is suppressed during rebuild settles).
        let was_at_bottom_v = was_at_bottom.clone();
        let ui_v = ui.clone();
        adj.connect_value_changed(move |a| {
            // 8px of slop for sub-pixel jitter — anything further means the
            // user deliberately scrolled up to read; not "at the bottom".
            let at_bot = a.value() >= a.upper() - a.page_size() - 8.0;
            was_at_bottom_v.set(at_bot);

            if ui_v.settling.get() {
                return;
            }
            // Only a genuine near-top with real scrollback counts — a transient
            // reset during a rebuild collapses upper to the viewport and is ignored.
            if a.value() <= 64.0 && a.upper() > a.page_size() + 4.0 {
                ui_v.maybe_load_older();
            }
            if a.value() + a.page_size() >= a.upper() - 400.0 {
                ui_v.maybe_load_newer();
            }
        });

        // changed (fires when lower/upper/page-size/step change): sticky-bottom
        // snap. GTK preserves the absolute scroll value when the viewport is
        // reallocated, so a content height that grew under it (reflow on a
        // narrower window, or the sidebar collapsing into a single pane and
        // expanding the content view) leaves the bottom of the viewport cut
        // off below the visible area. Re-snap to the new bottom iff we were
        // parked there and we're not mid-rebuild — scroll_to owns positioning
        // during a rebuild.
        let was_at_bottom_c = was_at_bottom.clone();
        let ui_c = ui.clone();
        // Sticky-bottom re-pin, synchronously inside `changed`.
        //
        // GTK keeps the scroll value at its old absolute position across a
        // viewport reallocation: when the content grows under it (a narrowing
        // resize reflowing text, or — critically — the compose-area chip row
        // appearing/disappearing on attach/clear, which resizes the scrolled
        // window and fires `changed` via the page-size change), the old value
        // is now too LOW and the newest message drops behind the input bar.
        // We re-pin to the new bottom in the same frame `changed` fires.
        //
        // Use the adjustment's own `upper`, NOT a `measure()` of the container.
        // `changed` is emitted by GtkViewport *after* it has configured the
        // adjustment in size_allocate, so `upper` is already the fresh, real
        // content height. The viewport's default `vscroll-policy = MINIMUM`
        // sizes `upper` from the child's minimum height — and a size-requested
        // GtkPicture's minimum height is its *scaled* size (the real on-screen
        // height). A `measure().1` (natural) call instead returns the picture's
        // *intrinsic* (unscaled) height, which is thousands of pixels for a
        // photo. Raising `upper` to that overstated value (as this handler used
        // to) and scrolling to `overstated - page` parks the viewport in empty
        // space past the real content — the chat goes blank and scroll events
        // become no-ops until a rebuild. This was the attach-a-file bug. The
        // EPS guard avoids a no-op set_value when already parked at the bottom.
        adj.connect_changed(move |a| {
            if !ui_c.settling.get() && was_at_bottom_c.get() {
                let page = a.page_size();
                let bottom = (a.upper() - page).max(0.0);
                if (a.value() - bottom).abs() > 0.5 {
                    a.set_value(bottom);
                }
            }
        });
    }

    // The bars at the bottom float over the timeline. When they grow (a reply,
    // a file to send) while the newest message shows, keep it above them.
    {
        let ui = ui.clone();
        let before = Cell::new(0);
        content_bars.connect_bottom_bar_height_notify(move |bars| {
            let height = bars.bottom_bar_height();
            // From nothing: a chat is being opened, which scrolls by itself.
            if before.replace(height) == 0 || height == 0 || ui.settling.get() {
                return;
            }
            let adj = ui.scroller.vadjustment();
            if adj.value() >= adj.upper() - adj.page_size() - 8.0 {
                ui.scroll_to(ScrollTo::Bottom);
            }
        });
    }

    // Tapping the floating pill jumps straight to the first unread message.
    {
        let ui = ui.clone();
        unread_pill.connect_clicked(move |_| ui.jump_to_first_unread());
    }

    {
        let ui = ui.clone();
        mic.connect_clicked(move |_| ui.start_recording());
    }
    // Compose send (button + Enter).
    {
        let ui = ui.clone();
        let entry = entry.clone();
        send.connect_clicked(move |_| ui.compose_send(&entry));
    }
    {
        let ui = ui.clone();
        let entry2 = entry.clone();
        entry.connect_activate(move |_| ui.compose_send(&entry2));
    }
    // Drive the outbound typing indicator from edits to the compose entry.
    {
        let ui = ui.clone();
        entry.connect_changed(move |e| ui.note_typing_activity(!e.text().trim().is_empty()));
    }

    // Ctrl+V paste-from-clipboard: intercept before the Entry's default handler.
    {
        let paste_ctrl = gtk::EventControllerKey::new();
        paste_ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
        let ui = ui.clone();
        paste_ctrl.connect_key_pressed(move |_ctrl, keyval, _keycode, state| {
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            if !ctrl {
                return glib::Propagation::Proceed;
            }
            if keyval != gtk::gdk::Key::v && keyval != gtk::gdk::Key::V {
                return glib::Propagation::Proceed;
            }
            ui.try_attach_from_clipboard()
        });
        entry.add_controller(paste_ctrl);
    }

    // Escape in the entry cancels a reply in progress.
    {
        let escape_ctrl = gtk::EventControllerKey::new();
        let ui = ui.clone();
        escape_ctrl.connect_key_pressed(move |_ctrl, keyval, _keycode, _state| {
            if keyval == gtk::gdk::Key::Escape && ui.reply_target.borrow().is_some() {
                ui.clear_reply_target();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        entry.add_controller(escape_ctrl);
    }

    // Attach: open the system file picker, then set a pending attachment.
    {
        let ui = ui.clone();
        attach.connect_clicked(move |btn| {
            let dialog = gtk::FileDialog::builder().title("Attach a file").build();
            let win = btn
                .root()
                .and_then(|r| r.downcast::<gtk::Window>().ok());
            let ui = ui.clone();
            dialog.open(win.as_ref(), gtk::gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".to_string());
                        let mime = guess_mime(&name);
                        ui.set_pending_attachment(PendingAttachment {
                            path,
                            name,
                            mime,
                        });
                    }
                }
            });
        });
    }

    // Track window focus once the UI is placed in a window (shown or not: the app
    // can start hidden in the tray). Messages arriving
    // while unfocused stay unread; on return we re-show the chat with the unread
    // divider (and pill, if they're past the loaded window).
    {
        let ui_focus = ui.clone();
        let connected = Rc::new(Cell::new(false));
        split.connect_root_notify(move |w| {
            if connected.get() {
                return;
            }
            if let Some(win) = w.root().and_then(|r| r.downcast::<gtk::Window>().ok()) {
                connected.set(true);
                *ui_focus.window.borrow_mut() = Some(win.clone());
                ui_focus.focused.set(win.is_active());
                let ui2 = ui_focus.clone();
                win.connect_visible_notify(move |win| {
                    if !win.is_visible() {
                        ui2.lock_hidden();
                    }
                });
                let ui2 = ui_focus.clone();
                win.connect_is_active_notify(move |win| {
                    let active = win.is_active();
                    let was = ui2.focused.replace(active);
                    ui2.hidden_away(!active);
                    if active && !was {
                        ui2.on_window_focus();
                    }
                });
            }
        });
    }

    // Clicking a desktop notification raises the window and opens the chat it
    // targets (the notification carries the chat id as its action target).
    if let Some(app) = gtk::gio::Application::default() {
        let action = gtk::gio::SimpleAction::new("open-chat", Some(glib::VariantTy::INT64));
        let ui_act = ui.clone();
        action.connect_activate(move |_, param| {
            if let Some(id) = param.and_then(|p| p.get::<i64>()) {
                ui_act.activate_chat(id);
            }
        });
        app.add_action(&action);
        app.connect_shutdown(|_| desktop_notify::withdraw_all());
    }

    // Host the split view inside the existing navigation stack, wrapped in an
    // overlay so we can layer an enlarged-image lightbox over everything.
    let overlay = gtk::Overlay::new();
    overlay.set_widget_name("lightbox-host");

    // Adaptive layout. Below the breakpoint the split collapses into a single
    // pane: the sidebar is the visible page, activating a chat pushes the chat
    // view over it, and the content header bar gets an automatic back button —
    // the phone-style flow. Above it, the side-by-side split returns.
    //
    // Sizing. AdwNavigationSplitView reports its uncollapsed natural width as
    // `sidebar_nat + content_nat` (see measure_uncollapsed in libadwaita),
    // where sidebar_nat is derived from content via `sidebar_width_fraction`.
    // With our 0.32 fraction and 280sp min_sidebar_width, that's
    // ~280 + the widest message row — easily 660–710px once a chat with image
    // attachments or max-width text bubbles is open. We size the BreakpointBin
    // and the breakpoint threshold so the bin's allocation is *always* at least
    // the active layout's natural width:
    //   - collapsed natural ≈ max(sidebar page, content page) ≈ max chat row,
    //     widest message row — bounded above by ~430px for typical chats.
    //   - uncollapsed natural ≈ 280 + content ≈ 660–710px.
    // Putting the breakpoint at 720sp keeps the split collapsed for any size
    // where the uncollapsed natural would overflow the bin, and width_request
    // of 440 sets the window minimum above the collapsed natural so we never
    // clip the bottom of the phone-mode range either. AdwBreakpointBin forces
    // its own minimum to 0 when breakpoints are present, so width_request is
    // the only floor — set it carefully.
    //
    // We drive this from a BreakpointBin (rather than the window) so it works
    // under both the real and demo windows without either needing to know
    // about it.
    let bp_bin = adw::BreakpointBin::builder()
        .width_request(440)
        .height_request(294)
        .child(&split)
        .build();
    let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        720.0,
        adw::LengthUnit::Sp,
    ));
    breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
    bp_bin.add_breakpoint(breakpoint);
    overlay.set_child(Some(&bp_bin));

    let host = adw::NavigationPage::builder()
        .title("Bubbles")
        .child(&overlay)
        .build();
    nav.replace(&[host]);

    // --- Contact cache: load persisted cache, then first sidebar render,
    //     then background EDS refresh. ---
    // Load the on-disk cache (from the previous run) into memory *before*
    // the first `reload_chats` so the sidebar renders with contact names
    // immediately — no flash of bare addresses on second+ launch.
    let ui_for_cache = ui.clone();
    let store_for_cache = ui.store.clone();
    let my_handles = ui.handles.clone();
    log::info!("startup: messaging view at {} ms", crate::since_start_ms());
    gtk_bridge::spawn(
        async move {
            let config = glib::user_data_dir().join("bubbles").join(crate::sync::CONFIG_FILENAME);
            crate::store::set_send_from(Some(crate::sync::read_config(&config).send_from).filter(|a| !a.is_empty()));
            match store_for_cache.set_my_handles(&my_handles).await {
                Ok(0) => {}
                Ok(n) => log::info!("startup: merged {n} chats that were split by our own addresses"),
                Err(e) => log::warn!("startup: could not tidy the chats: {e:#}"),
            }
            let t = std::time::Instant::now();
            let cached = store_for_cache.all_contacts().await;
            (cached, t.elapsed().as_millis())
        },
        move |(result, took)| {
            if let Ok(cached) = result {
                log::info!(
                    "startup: {} cached contacts loaded in {took} ms (at {} ms)",
                    cached.len(),
                    crate::since_start_ms()
                );
                *ui_for_cache.contacts.borrow_mut() = cached;
            }
            ui_for_cache.reload_chats(|_| {});

            // Now read them again from their sources, in the background. If
            // every source fails, the cached ones stay.
            ui_for_cache.load_contacts();
        },
    );

    // iCloud contacts: now, after waking, and every quarter of an hour. When
    // little changed this is three small requests.
    #[cfg(feature = "rustpush")]
    {
        let (tell, changed) = async_channel::unbounded::<()>();
        let ui_for_changes = ui.clone();
        gtk_bridge::forward(changed, move |()| ui_for_changes.load_contacts());
        let woke = std::sync::Arc::new(tokio::sync::Notify::new());
        let wake = woke.clone();
        monitor.on_resume(move || wake.notify_one());
        let backend = backend.clone();
        crate::runtime::runtime().spawn(async move {
            crate::sync::wait_for_network(std::time::Duration::from_secs(60)).await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            loop {
                let wait = match backend.sync_contacts().await {
                    Ok(true) => {
                        let _ = tell.send(()).await;
                        15
                    }
                    Ok(false) => 15,
                    Err(e) => {
                        log::warn!("iCloud contacts sync failed: {e}");
                        60
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(wait * 60)) => {}
                    _ = woke.notified() => {
                        crate::sync::wait_for_network(std::time::Duration::from_secs(60)).await;
                    }
                }
            }
        });
    }

    // Receive loop -> persist -> pulse -> refresh.
    #[cfg(feature = "rustpush")]
    let catch_up_notify = tx.clone();
    let kick = backend.start_receiving(&connection, &client, handles, store.clone(), tx);
    // Wire the wake-from-sleep handler to the receive loop's kick signal.
    crate::power::wire_wake_to_receive_loop(monitor, std::sync::Arc::clone(&kick));

    // --- Catch-up sync: launch, wake, and every few minutes ---
    // Push misses messages: whatever reached the phone while this device
    // slept, restarted or was left out by the sender never arrives here
    // again. An incremental cloud sync brings it in, so run one at launch,
    // on resume, and on a timer, each skipped while the last clean sync is
    // under `CATCH_UP_INTERVAL_MS` old (so a restart does not sign in to
    // iCloud again).
    #[cfg(feature = "rustpush")]
    {
        let catch_up = CatchUp {
            backend: backend.clone(),
            store: store.clone(),
            notify: catch_up_notify,
        };

        let launch = catch_up.clone();
        crate::runtime::runtime().spawn(async move {
            launch.run(CatchUpTrigger::Launch).await;
        });

        let wake = catch_up.clone();
        monitor.on_resume(move || {
            let wake = wake.clone();
            crate::runtime::runtime().spawn(async move {
                wake.run(CatchUpTrigger::Wake).await;
            });
        });

        // Ticks every minute so the interval is honoured within a minute of
        // the last sync whoever ran it, and so a tick after resume (tokio's
        // clock stops while suspended) comes promptly. Most ticks only read
        // the stamp file.
        crate::runtime::runtime().spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                catch_up.run(CatchUpTrigger::Periodic).await;
            }
        });
    }

    // --- Proactive APS refresh on resume ---
    // After wake, wait for the network to come back, then force a fresh
    // APS connection so the receive loop can re-subscribe without waiting
    // for the 60-second keepalive ping. Refreshing before DNS works only
    // fails and leaves the reconnect to the connection's own backoff,
    // which can add half a minute after the network is already up.
    #[cfg(feature = "rustpush")]
    {
        let connection = connection.clone();
        monitor.on_resume(move || {
            let connection = connection.clone();
            crate::runtime::runtime().spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if !crate::sync::wait_for_network(std::time::Duration::from_secs(60)).await {
                    log::warn!("APS refresh on resume: network not back after 60s; trying anyway");
                }
                match crate::protocol::rustpush_backend::refresh_aps(&connection).await {
                    Ok(()) => log::info!("APS connection refreshed on resume"),
                    Err(e) => log::warn!("APS refresh on resume failed: {e}"),
                }
            });
        });
    }

    // --- Periodic last_alive save ---
    // Write the current timestamp every 5 minutes; the catch-up sync uses
    // it as the cutoff for an unfinished initial scan. Best-effort: crashes
    // lose up to 5 minutes of staleness.
    #[cfg(feature = "rustpush")]
    {
        crate::runtime::runtime().spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                let state_dir = glib::user_data_dir().join("bubbles");
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if let Err(e) = crate::sync::write_last_alive(&state_dir, now_ms) {
                    log::warn!("periodic last_alive save failed: {e}");
                }
            }
        });
    }
    // Banner button: "Re-enter Password…" while a registration recovery is
    // waiting on the Apple ID password, otherwise "Sign Out…" which opens
    // the preferences page with the sign-out confirmation.
    let ui_for_banner = ui.clone();
    reg_banner.connect_button_clicked(move |_| {
        if ui_for_banner.banner_reauth.get() {
            ui_for_banner.registration_heal().prompt_password();
        } else {
            ui_for_banner.show_preferences();
        }
    });

    let ui_for_sync_banner = ui.clone();
    sync_banner.connect_button_clicked(move |_| {
        ui_for_sync_banner.prompt_sync_reauth();
    });

    let ui_refresh = ui.clone();
    gtk_bridge::forward(rx, move |ev| match ev {
        RecvEvent::Applied => ui_refresh.schedule_refresh(),
        #[cfg(feature = "rustpush")]
        RecvEvent::FaceTime(event) => ui_refresh.on_call_event(event),
        RecvEvent::Dropped { count } => {
            log::error!(
                "{count} pushed messages were dropped before they could be stored; \
                 requesting a cloud sync to backfill them"
            );
            #[cfg(feature = "rustpush")]
            {
                let backend = ui_refresh.backend.clone();
                let store = ui_refresh.store.clone();
                let notify = ui_refresh.notify.clone();
                crate::runtime::runtime().spawn(async move {
                    let now_unix_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let cutoff_ms = now_unix_ms - 48 * 60 * 60 * 1000;
                    // Not forced: respects the cloud-sync toggle and backoff.
                    let result = backend.sync_missed_messages(&store, cutoff_ms, false).await;
                    log::info!("drop-triggered sync: {result:?}");
                    if let Some(error) = result.error.as_deref() {
                        if error.contains(crate::protocol::APPLE_LOGIN_FAILED_PREFIX) {
                            let _ = notify
                                .send(RecvEvent::SyncNeedsReverify {
                                    reason: error.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
        }
        RecvEvent::SyncNeedsReverify { reason } => {
            ui_refresh
                .sync_banner
                .set_title("Apple ID verification needed for iCloud sync");
            ui_refresh
                .sync_banner
                .set_button_label(Some("Re-verify…"));
            ui_refresh.sync_banner.set_tooltip_text(Some(&reason));
            ui_refresh.sync_banner.set_revealed(true);
        }
        RecvEvent::SyncClean => {
            ui_refresh.sync_banner.set_revealed(false);
        }
        RecvEvent::LinkPreviewUpdated { guid, part_idx } => {
            ui_refresh.refresh_link_card(&guid, part_idx)
        }
        RecvEvent::Typing {
            chat_key,
            from,
            typing,
            superseded,
        } => ui_refresh.handle_typing(&chat_key, from.as_deref(), typing, superseded),
        RecvEvent::Registration(status) => {
            use crate::protocol::RegistrationStatus;
            match &status {
                RegistrationStatus::Registered => {
                    ui_refresh.reg_banner.set_revealed(false);
                    // Withdraw the registration notification if one was shown.
                    if let Some(app) = gtk::gio::Application::default() {
                        app.withdraw_notification("registration");
                    }
                    ui_refresh.reg_notified.set(false);
                    ui_refresh.heal_blocked.set(false);
                    ui_refresh.banner_reauth.set(false);
                }
                RegistrationStatus::AuthExpired { error } => {
                    // Apple rejected the auth cert. Refresh the credentials
                    // behind the same device identity rather than telling the
                    // user to sign out. While a previous attempt is waiting on
                    // the password, keep that banner in place.
                    if !ui_refresh.heal_blocked.get() {
                        ui_refresh
                            .reg_banner
                            .set_title("iMessage registration expired — refreshing…");
                        ui_refresh.reg_banner.set_button_label(None::<&str>);
                        ui_refresh.reg_banner.set_tooltip_text(Some(error));
                        ui_refresh.reg_banner.set_revealed(true);
                        ui_refresh.banner_reauth.set(false);
                    }
                    ui_refresh.registration_heal().start();
                }
                RegistrationStatus::Registering => {
                    ui_refresh
                        .reg_banner
                        .set_title("Re-registering with iMessage…");
                    ui_refresh.reg_banner.set_button_label(None::<&str>);
                    ui_refresh.reg_banner.set_revealed(true);
                }
                RegistrationStatus::TransientFailure {
                    retry_in_s,
                    error,
                } => {
                    ui_refresh.reg_banner.set_title(&format!(
                        "iMessage registration failed — retrying in {retry_in_s}s"
                    ));
                    ui_refresh.reg_banner.set_tooltip_text(Some(error));
                    ui_refresh.reg_banner.set_button_label(None::<&str>);
                    ui_refresh.reg_banner.set_revealed(true);
                }
                RegistrationStatus::LoggedOut { error } => {
                    ui_refresh
                        .reg_banner
                        .set_title("Logged out by Apple — sign in again");
                    ui_refresh.reg_banner.set_button_label(Some("Sign Out…"));
                    ui_refresh.reg_banner.set_tooltip_text(Some(error));
                    ui_refresh.reg_banner.set_revealed(true);
                    // Send a desktop notification once. The `reg_notified` guard
                    // prevents re-sending on every repeated LoggedOut event.
                    if !ui_refresh.reg_notified.replace(true) {
                        if let Some(app) = gtk::gio::Application::default() {
                            let n = gtk::gio::Notification::new("Logged out by Apple");
                            n.set_body(Some(error));
                            app.send_notification(Some("registration"), &n);
                        }
                    }
                }
            }
        }
    });
}

/// Everything the automatic 6005 registration recovery needs, cloneable so
/// the dialog and task callbacks can carry it around.
#[derive(Clone)]
struct RegistrationHeal {
    backend: Arc<dyn Backend>,
    client: ImClient,
    banner: adw::Banner,
    in_flight: Rc<Cell<bool>>,
    blocked_on_password: Rc<Cell<bool>>,
    banner_reauth: Rc<Cell<bool>>,
    notified: Rc<Cell<bool>>,
}

impl RegistrationHeal {
    /// Run `Backend::heal_registration` once, unless one is already running
    /// or a previous run is waiting on the Apple ID password.
    fn start(&self) {
        if self.in_flight.get() || self.blocked_on_password.get() {
            return;
        }
        self.in_flight.set(true);
        let backend = self.backend.clone();
        let client = self.client.clone();
        let (tx, rx) = oneshot::channel();
        crate::runtime::runtime().spawn(async move {
            let _ = tx.send(backend.heal_registration(&client).await);
        });
        let heal = self.clone();
        glib::spawn_future_local(async move {
            let result = rx.await;
            heal.in_flight.set(false);
            match result {
                Ok(Ok(())) => {
                    // The resource watcher reports Registered (or another
                    // failure) once the re-registration finishes.
                    log::info!("registration heal: credentials refreshed; re-registration submitted");
                }
                Ok(Err(reason)) if reason.contains(crate::protocol::APPLE_LOGIN_FAILED_PREFIX) => {
                    log::warn!("registration heal needs the Apple ID password: {reason}");
                    heal.blocked_on_password.set(true);
                    heal.show_password_needed(&reason);
                    heal.prompt_password();
                }
                Ok(Err(reason)) => {
                    log::error!("registration heal failed: {reason}");
                    heal.show_logged_out(&reason);
                }
                Err(_) => {
                    log::error!("registration heal task was cancelled");
                    heal.show_logged_out("registration recovery was interrupted");
                }
            }
        });
    }

    fn show_password_needed(&self, reason: &str) {
        self.banner
            .set_title("Apple ID password needed to restore iMessage");
        self.banner.set_button_label(Some("Re-enter Password…"));
        self.banner.set_tooltip_text(Some(reason));
        self.banner.set_revealed(true);
        self.banner_reauth.set(true);
    }

    fn show_logged_out(&self, reason: &str) {
        self.banner.set_title("Logged out by Apple — sign in again");
        self.banner.set_button_label(Some("Sign Out…"));
        self.banner.set_tooltip_text(Some(reason));
        self.banner.set_revealed(true);
        self.banner_reauth.set(false);
        if !self.notified.replace(true) {
            if let Some(app) = gtk::gio::Application::default() {
                let n = gtk::gio::Notification::new("Logged out by Apple");
                n.set_body(Some(reason));
                app.send_notification(Some("registration"), &n);
            }
        }
    }

    /// Open the re-enter-password dialog; on success, clear the password
    /// block and run the recovery again with the fresh credentials.
    fn prompt_password(&self) {
        let status_banner = self.banner.clone();
        let heal = self.clone();
        present_reauth_dialog_with(
            self.backend.clone(),
            move |status| status_banner.set_title(status),
            move || {
                heal.blocked_on_password.set(false);
                heal.banner_reauth.set(false);
                heal.banner.set_button_label(None::<&str>);
                heal.banner
                    .set_title("Signed in — refreshing iMessage registration…");
                heal.start();
            },
        );
    }
}

impl Ui {
    fn registration_heal(&self) -> RegistrationHeal {
        RegistrationHeal {
            backend: self.backend.clone(),
            client: self.client.clone(),
            banner: self.reg_banner.clone(),
            in_flight: self.heal_in_flight.clone(),
            blocked_on_password: self.heal_blocked.clone(),
            banner_reauth: self.banner_reauth.clone(),
            notified: self.reg_notified.clone(),
        }
    }

    /// Sync-banner button: run the Apple ID re-verification flow and, on
    /// success, hide the banner and sync again. Kept separate from the
    /// registration-heal prompt so this never mints an IDS auth cert.
    fn prompt_sync_reauth(&self) {
        let banner_status = self.sync_banner.clone();
        let banner_success = self.sync_banner.clone();
        let backend = self.backend.clone();
        let store = self.store.clone();
        let notify = self.notify.clone();
        present_reauth_dialog_with(
            self.backend.clone(),
            move |status| banner_status.set_title(status),
            move || {
                banner_success.set_revealed(false);
                let backend = backend.clone();
                let store = store.clone();
                let notify = notify.clone();
                crate::runtime::runtime().spawn(async move {
                    let cutoff = crate::sync::manual_sync_cutoff_ms(now_ms());
                    let result = backend.sync_missed_messages(&store, cutoff, false).await;
                    log::info!("post-reverify sync: {result:?}");
                    if let Some(error) = result.error.as_deref() {
                        if error.contains(crate::protocol::APPLE_LOGIN_FAILED_PREFIX) {
                            let _ = notify
                                .send(RecvEvent::SyncNeedsReverify {
                                    reason: error.to_string(),
                                })
                                .await;
                            return;
                        }
                    }
                    let _ = notify.send(RecvEvent::Applied).await;
                });
            },
        );
    }
}

/// A file the user has picked but not yet sent.
#[derive(Clone, Debug)]
struct PendingAttachment {
    path: std::path::PathBuf,
    name: String,
    mime: String,
}

impl Ui {
    /// Prompt to edit the open conversation's name and/or photo.
    /// The photo section is a placeholder — picking a file stashes it but
    /// does not yet apply it (see Unit 4b).
    fn prompt_edit_chat(&self) {
        let Some(chat) = self.open_summary.borrow().clone() else {
            return;
        };
        // Derived title (what the field value falls back to when empty).
        let derived = {
            let mut c = chat.clone();
            c.custom_name = None;
            chat_title(&c, &self.handles, &self.contacts.borrow())
        };

        // --- Name section ---
        let name_label = gtk::Label::builder()
            .label("Name")
            .halign(gtk::Align::Start)
            .build();
        let entry = gtk::Entry::builder()
            .activates_default(true)
            .text(chat.custom_name.clone().unwrap_or_default())
            .build();
        entry.set_placeholder_text(Some(&derived));

        // --- Photo section ---
        let photo_label = gtk::Label::builder()
            .label("Photo")
            .halign(gtk::Align::Start)
            .build();

        let status_label = gtk::Label::builder()
            .label("No photo selected")
            .halign(gtk::Align::Start)
            .build();
        let choose_btn = gtk::Button::builder()
            .label("Choose Photo…")
            .build();
        let remove_btn = gtk::Button::builder()
            .label("Remove Photo")
            .build();

        // Photo edit state shared across closures.
        let state: Rc<RefCell<PhotoEditState>> = Rc::new(RefCell::new(PhotoEditState {
            picked_path: None,
            decoded: None,
            params: None,
            removal_requested: false,
        }));

        // File picker: set up filter and dialog once.
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Images"));
        filter.add_mime_type("image/png");
        filter.add_mime_type("image/jpeg");
        filter.add_mime_type("image/heic");
        filter.add_mime_type("image/heif");

        let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);

        let file_dialog = gtk::FileDialog::builder()
            .title("Choose a chat photo")
            .default_filter(&filter)
            .filters(&filters)
            .build();

        // --- Crop UI widgets ---
        let crop_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .build();
        let frame = gtk::Frame::builder()
            .width_request(256)
            .height_request(256)
            .build();
        let overlay = gtk::Overlay::new();
        let picture = gtk::Picture::builder()
            .can_shrink(true)
            // Cover: the source fills the 256×256 frame (sides clipped for
            // non-square images).  Pairs with the `connect_get_child_position`
            // math below so the visible circle is aligned with the displayed
            // image instead of the letterbox.
            .content_fit(gtk::ContentFit::Cover)
            .build();
        overlay.set_child(Some(&picture));
        // Viewport: a thin rectangle outline that fills the overlay, so the
        // user can see the photo's full extent.  The circle indicator (drawn
        // on top, below) shows the actual crop inside the viewport.
        let viewport = gtk::Frame::builder()
            .css_classes(["crop-viewport"])
            .build();
        viewport.set_can_target(false);
        overlay.add_overlay(&viewport);
        overlay.set_measure_overlay(&viewport, false);
        overlay.set_clip_overlay(&viewport, false);
        let indicator = gtk::Frame::builder()
            .css_classes(["crop-indicator"])
            .build();
        indicator.set_can_target(false);
        overlay.add_overlay(&indicator);
        // Measure the indicator with the overlay's allocation (so the
        // get_child_position Rectangle sets the actual size, not a
        // separate measure pass) and don't clip it (so the circle can
        // extend past the overlay's bounds when the user drags the crop
        // off the photo's edge).
        overlay.set_measure_overlay(&indicator, false);
        overlay.set_clip_overlay(&indicator, false);
        // Position the indicator at explicit coordinates via
        // `get_child_position`.  This is NOT a CSS margin — it's an
        // absolute `gdk::Rectangle` that GTK uses directly, so negative
        // coordinates are legal and the indicator can extend past the
        // overlay's bounds.  Same pattern as `bubble_with_chip` (which
        // positions a reaction chip half-on, half-off the bubble's edge).
        // The callback reads the current crop state on every layout pass
        // and returns the indicator's rectangle; the call sites just need
        // `overlay.queue_allocate()` after mutating the state to refresh.
        let state_for_position = state.clone();
        let viewport_for_position = viewport.clone();
        overlay.connect_get_child_position(move |overlay, child| {
            // Viewport: fills the overlay so the user can see the photo's
            // full extent (the "rectangle the same size as the photo" that
            // frames the crop circle).
            if child == &viewport_for_position {
                let w = overlay.width();
                let h = overlay.height();
                if w <= 0 || h <= 0 {
                    return None;
                }
                return Some(gtk::gdk::Rectangle::new(0, 0, w, h));
            }
            // Circle: the actual crop, drawn on top of the viewport.
            let s = state_for_position.borrow();
            let (decoded, params) = match (s.decoded.as_ref(), s.params.as_ref()) {
                (Some(d), Some(p)) => (d, p),
                _ => return None,
            };
            let src_w = decoded.width as f64;
            let src_h = decoded.height as f64;
            // Use the overlay's actual allocated size, not a hardcoded 256.
            // The frame is `width_request(256)` — a minimum, not a fixed size;
            // GTK can (and does, when the dialog content is wider) allocate
            // it larger.  Hardcoding 256 here would position the indicator at
            // the top-left of a larger frame, making the visible circle
            // appear off-centre to the left.
            let frame_w = overlay.width() as f64;
            let frame_h = overlay.height() as f64;
            if frame_w <= 0.0 || frame_h <= 0.0 {
                return None;
            }
            let scale = (frame_w / src_w).max(frame_h / src_h);
            let scaled_w = src_w * scale;
            let scaled_h = src_h * scale;
            let x_offset = ((scaled_w - frame_w) / 2.0).max(0.0);
            let y_offset = ((scaled_h - frame_h) / 2.0).max(0.0);
            let display_r = params.r * scale;
            let display_cx = params.cx * scale - x_offset;
            let display_cy = params.cy * scale - y_offset;
            // The circle's diameter is the actual crop in display coords —
            // no clamp to `min(frame_w, frame_h)`.  For a non-square source
            // where `r = min(src_w, src_h) / 2`, the circle can be wider
            // (or taller) than the frame; `set_clip_overlay(&indicator,
            // false)` lets it extend past the overlay's bounds.  The
            // viewport outline shows the full photo extent so the user
            // can see the circle's position relative to the photo.
            let dia = (display_r * 2.0).round().max(1.0) as i32;
            let x = (display_cx - display_r).round() as i32;
            let y = (display_cy - display_r).round() as i32;
            Some(gtk::gdk::Rectangle::new(x, y, dia, dia))
        });
        frame.set_child(Some(&overlay));
        crop_box.append(&frame);
        crop_box.set_visible(false);

        // Show "Remove Photo" when the chat already has a custom avatar.
        let has_existing_avatar = chat
            .custom_avatar_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .is_some();
        remove_btn.set_visible(has_existing_avatar);

        // --- Remove button ---
        {
            let state = state.clone();
            let status = status_label.clone();
            let crop_box = crop_box.clone();
            let remove_btn = remove_btn.clone();
            remove_btn.clone().connect_clicked(move |_| {
                let mut s = state.borrow_mut();
                s.removal_requested = true;
                s.picked_path = None;
                s.decoded = None;
                s.params = None;
                status.set_label("Photo will be removed on save");
                crop_box.set_visible(false);
                if !has_existing_avatar {
                    remove_btn.set_visible(false);
                }
            });
        }

        // --- Drag gesture for panning the crop ---
        //
        // Attached to the `frame` (the 256×256 container), NOT the picture,
        // and configured to claim the button-drag sequence in capture phase.
        //
        // Why: an earlier version attached the gesture only to `picture` and
        // returned `Proceed` from the handler.  That left the button-drag
        // sequence unclaimed, so the window manager (or some upstream
        // handler) won the sequence and dragged the app window instead of
        // panning the crop.  Capturing on the frame + claiming the sequence
        // explicitly + returning `Propagation::Stop` from `drag_update` fixes
        // it.  (Same pattern the scroll controller below already uses.)
        {
            let state = state.clone();
            let overlay = overlay.clone();
            let drag_start: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
            let gesture = gtk::GestureDrag::new();
            // Run before the event is delivered to the target so the gesture
            // can win the sequence ahead of the window-drag handler.
            gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
            // No other gesture in our group should also handle this drag.
            gesture.set_exclusive(true);

            {
                let drag_start = drag_start.clone();
                let state = state.clone();
                gesture.connect_drag_begin(move |gesture, _start_x, _start_y| {
                    if let Some(ref params) = state.borrow().params {
                        *drag_start.borrow_mut() = Some((params.cx, params.cy));
                    }
                    // Claim the sequence so the window drag handler does
                    // not take over.
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                });
            }
            {
                let drag_start = drag_start.clone();
                let state = state.clone();
                let overlay = overlay.clone();
                gesture.connect_drag_update(move |_gesture, offset_x, offset_y| {
                    // 1. Read current state values without holding a mutable borrow.
                    let (src_w, src_h, r) = {
                        let s = state.borrow();
                        let d = match s.decoded.as_ref() {
                            Some(v) => v,
                            None => return,
                        };
                        let p = match s.params.as_ref() {
                            Some(v) => v,
                            None => return,
                        };
                        (d.width as f64, d.height as f64, p.r)
                    };
                    // Cover scale: matches the picture's content_fit so
                    // display coords map to source coords correctly even for
                    // non-square images.  Uses the overlay's ACTUAL allocated
                    // size (not a hardcoded 256) so the math matches the
                    // get_child_position callback when the dialog's content
                    // box stretches the frame wider than 256.
                    let frame_w = overlay.width() as f64;
                    let frame_h = overlay.height() as f64;
                    let scale = (frame_w / src_w).max(frame_h / src_h);
                    // Drag offsets are relative to the widget; the
                    // conversion to source coords is `offset / scale`.  The
                    // clip offset used by the get_child_position callback
                    // is a constant per-frame, so it cancels out for
                    // relative deltas — no extra compensation needed here.
                    let (start_cx, start_cy) = match *drag_start.borrow() {
                        Some(v) => v,
                        None => return,
                    };
                    let new_cx = (start_cx + offset_x / scale)
                        .clamp(r, src_w - r);
                    let new_cy = (start_cy + offset_y / scale)
                        .clamp(r, src_h - r);
                    // 2. Write the updated params back.
                    if let Some(ref mut params) = state.borrow_mut().params {
                        params.cx = new_cx;
                        params.cy = new_cy;
                    }
                    // 3. Trigger a re-layout so the overlay's
                    // `get_child_position` callback fires and repositions
                    // the indicator at the new crop.
                    overlay.queue_allocate();
                    // Sequence is already claimed in drag_begin, so the
                    // event won't bubble to the window drag handler.
                });
            }
            frame.add_controller(gesture);
        }

        // --- Scroll gesture for zoom ---
        {
            let state = state.clone();
            let overlay = overlay.clone();
            let scroll = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::VERTICAL,
            );
            scroll.connect_scroll(move |_scroll, _dx, dy| {
                // Read current state values.
                let (src_w, src_h, r, cx, cy) = {
                    let s = state.borrow();
                    let d = match s.decoded.as_ref() {
                        Some(v) => v,
                        None => return glib::Propagation::Proceed,
                    };
                    let p = match s.params.as_ref() {
                        Some(v) => v,
                        None => return glib::Propagation::Proceed,
                    };
                    (d.width as f64, d.height as f64, p.r, p.cx, p.cy)
                };
                let factor = if dy > 0.0 { 1.1 } else { 0.9 };
                let new_r =
                    (r * factor).clamp(32.0, src_w.min(src_h) / 2.0);
                let new_cx = cx.clamp(new_r, src_w - new_r);
                let new_cy = cy.clamp(new_r, src_h - new_r);
                // Write back.
                if let Some(ref mut params) = state.borrow_mut().params {
                    params.r = new_r;
                    params.cx = new_cx;
                    params.cy = new_cy;
                }
                // Trigger a re-layout so the overlay's get_child_position
                // callback fires and repositions the indicator at the new
                // crop.
                overlay.queue_allocate();
                glib::Propagation::Stop
            });
            picture.add_controller(scroll);
        }

        // --- File picker callback ---
        {
            let state = state.clone();
            let status = status_label.clone();
            let picture = picture.clone();
            let crop_box = crop_box.clone();
            let overlay = overlay.clone();
            let remove_btn_for_fp = remove_btn.clone();
            choose_btn.connect_clicked(move |btn| {
                let win = btn
                    .root()
                    .and_then(|r| r.downcast::<gtk::Window>().ok());
                let dialog = file_dialog.clone();
                let state = state.clone();
                let status = status.clone();
                let picture = picture.clone();
                let crop_box = crop_box.clone();
                let overlay = overlay.clone();
                let remove_btn = remove_btn_for_fp.clone();
                dialog.open(win.as_ref(), gtk::gio::Cancellable::NONE, move |res| {
                    if let Ok(file) = res {
                        if let Some(path) = file.path() {
                            let basename = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "file".to_string());
                            // Decode on the main thread (acceptable for v1).
                            match crate::image::decode_image_rgba(&path, None) {
                                Ok(decoded) => {
                                    let src_w = decoded.width as f64;
                                    let src_h = decoded.height as f64;
                                    let r_val = src_w.min(src_h) / 2.0;
                                    let params_val = crate::image::CropParams {
                                        cx: src_w / 2.0,
                                        cy: src_h / 2.0,
                                        r: r_val,
                                    };
                                    // Store in state
                                    {
                                        let mut s = state.borrow_mut();
                                        s.picked_path = Some(path.clone());
                                        s.decoded = Some(decoded);
                                        s.params = Some(params_val);
                                        s.removal_requested = false;
                                    }
                                    // Show the image in the picture widget
                                    if let Some(texture) =
                                        load_texture(&path.to_string_lossy())
                                    {
                                        picture.set_paintable(Some(&texture));
                                    }
                                    // Trigger a re-layout so the overlay's
                                    // get_child_position callback fires and
                                    // positions the indicator at the
                                    // centered crop.
                                    overlay.queue_allocate();
                                    crop_box.set_visible(true);
                                    status.set_label(&format!("Picked: {basename}"));
                                    remove_btn.set_visible(true);
                                }
                                Err(e) => {
                                    eprintln!("Failed to decode image: {e}");
                                    status.set_label(&format!(
                                        "Failed to load: {basename}"
                                    ));
                                }
                            }
                        }
                    }
                });
            });
        }

        // Photo row: [Choose Photo… button] + [status label] + [Remove Photo]
        let photo_hbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .build();
        photo_hbox.append(&choose_btn);
        photo_hbox.append(&status_label);
        photo_hbox.append(&remove_btn);

        // Main extra child: vertical box containing both sections
        let box_ = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        box_.append(&name_label);
        box_.append(&entry);
        box_.append(&photo_label);
        box_.append(&photo_hbox);
        box_.append(&crop_box);

        let dialog = adw::AlertDialog::new(Some("Edit Chat"), None);
        dialog.set_extra_child(Some(&box_));
        dialog.add_responses(&[("cancel", "Cancel"), ("save", "Save")]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");

        let ui = self.clone();
        let chat_id = chat.id;
        let avatars_dir = glib::user_data_dir().join("bubbles").join("avatars");
        dialog.connect_response(None, move |_dlg, resp| {
            if resp != "save" {
                return;
            }
            let trimmed = entry.text().trim().to_string();
            let name = if trimmed.is_empty() { None } else { Some(trimmed) };
            let store = ui.store.clone();
            let ui2 = ui.clone();
            let name_for_db = name.clone();
            let avatars_dir = avatars_dir.clone();

            // Determine AvatarEdit from photo edit state.
            let avatar_edit = {
                let s = state.borrow();
                if s.removal_requested {
                    crate::ui::AvatarEdit::Remove
                } else if let (Some(_path), Some(decoded), Some(params)) =
                    (s.picked_path.as_ref(), s.decoded.as_ref(), s.params.as_ref())
                {
                    match crate::image::render_avatar(decoded, params) {
                        Ok(rendered) => {
                            // Encode the 256×256 rendered RGBA to PNG bytes,
                            // matching the encoding in image::save_png.
                            let stride = rendered.width as usize * 4;
                            let pixbuf_bytes =
                                glib::Bytes::from_owned(rendered.pixels);
                            let pb = gtk::gdk_pixbuf::Pixbuf::from_bytes(
                                &pixbuf_bytes,
                                gtk::gdk_pixbuf::Colorspace::Rgb,
                                true,
                                8,
                                rendered.width as i32,
                                rendered.height as i32,
                                stride as i32,
                            );
                            match pb.save_to_bufferv("png", &[]) {
                                Ok(png_bytes) => {
                                    crate::ui::AvatarEdit::Replace(png_bytes)
                                }
                                Err(e) => {
                                    eprintln!("PNG encode failed: {e}");
                                    crate::ui::AvatarEdit::NoChange
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("render_avatar failed: {e}");
                            crate::ui::AvatarEdit::NoChange
                        }
                    }
                } else {
                    crate::ui::AvatarEdit::NoChange
                }
            };

            let state_for_done = state.clone();
            let avatars_dir_for_done = avatars_dir.clone();
            gtk_bridge::spawn(
                async move {
                    crate::ui::apply_chat_edit(
                        &store,
                        chat_id,
                        &avatars_dir,
                        name_for_db,
                        avatar_edit,
                    )
                    .await
                },
                move |res| {
                    if let Err(e) = res {
                        eprintln!("edit chat error: {e:#}");
                        return;
                    }
                    // Reflect in the open chat's header right away, then rebuild the
                    // sidebar from the DB so its row picks up the new name too.
                    {
                        let mut g = ui2.open_summary.borrow_mut();
                        if let Some(open) = g.as_mut().filter(|o| o.id == chat_id) {
                            open.custom_name = name.clone();
                            // Update the in-memory avatar path to keep the UI
                            // consistent until the sidebar reloads.
                            let s = state_for_done.borrow();
                            if s.removal_requested {
                                open.custom_avatar_path = None;
                            } else if s.picked_path.is_some() {
                                // A Replace was committed — the DB now has the
                                // path to {avatars_dir}/{chat_id}.png.
                                let target =
                                    avatars_dir_for_done.join(format!("{chat_id}.png"));
                                if let Ok(abs) = std::path::absolute(&target) {
                                    open.custom_avatar_path = Some(
                                        abs.to_string_lossy().into_owned(),
                                    );
                                }
                            }
                            // NoChange: leave custom_avatar_path as-is.
                            ui2.content_page
                                .set_title(&chat_title(open, &ui2.handles, &ui2.contacts.borrow()));
                            ui2.show_header_face(open);
                        }
                    }
                    ui2.reload_chats(|_| {});
                },
            );
        });
        dialog.present(Some(&self.split));
    }

    /// Snapshot the current reactions map for computing chip changes on the
    /// next refresh. Returns a clone of the internal map.
    fn collect_current_reactions(&self) -> std::collections::BTreeMap<String, Vec<LiveReactionSummary>> {
        self.current_reactions.borrow().clone()
    }

    /// Coalesce refresh pulses: a burst of inbound messages (notably the backlog
    /// drained on startup) would otherwise rebuild the sidebar once per message,
    /// flickering the hover/selection. Defer and collapse to a single refresh once
    /// the burst settles.
    fn schedule_refresh(&self) {
        let gen = self.refresh_gen.get().wrapping_add(1);
        self.refresh_gen.set(gen);
        let ui = self.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
            // Only the most recent pulse in the burst actually refreshes.
            if ui.refresh_gen.get() == gen {
                ui.refresh();
            }
        });
    }

    fn refresh(&self) {
        self.process_notifications();
        let open = self.open_summary.borrow().clone();
        if let Some(chat) = open {
            self.reload_messages(chat.id, chat.is_group);
            // Only mark read while we're actually being looked at. Messages that
            // land while the window is in the background stay unread, so the user
            // gets the "new messages" divider when they come back.
            if self.focused.get() {
                // Marking read also refreshes the sidebar, after the DB update,
                // so the unread badge never flashes on the focused chat.
                self.maybe_send_read(&chat);
                return;
            }
        }
        self.reload_chats(|_| {});
    }

}

/// Build the row widgets for a message slice with intra-slice grouping/spacing.
/// Inserts the "new messages" divider before the message whose guid matches
/// `unread_anchor` (if present in this slice). No receipt indicator. Used to
/// prepend an older page or to append new messages; returns the divider widget
/// if it landed here.
///
/// When `prev` is `Some`, the group state is seeded from that message so the
/// first widget in the batch gets the correct spacing relative to its actual
/// predecessor (not a default "new batch" gap). Used by the `Append` path.
///
/// When `divider_prev_date` is `Some`, it overrides the date-divider comparison
/// date that is normally derived from `prev`. (Currently unused — the prepend
/// path passes `None` and instead removes any now-redundant old-top date divider
/// after building, which avoids duplicates without affecting group spacing.)
#[allow(clippy::too_many_arguments)]
fn build_message_widgets(
    msgs: &[StoredMessage],
    is_group: bool,
    unread_anchor: Option<&str>,
    previews: &std::collections::HashMap<(String, i64), MessageLinkPreview>,
    preview_cards: &Rc<RefCell<std::collections::HashMap<(String, i64), gtk::Widget>>>,
    on_reaction: Option<&Rc<ReactionHandler>>,
    on_edit: Option<&Rc<EditHandler>>,
    on_retry: Option<&Rc<RetryHandler>>,
    reactions: &std::collections::BTreeMap<String, Vec<LiveReactionSummary>>,
    prev: Option<&StoredMessage>,
    handles: &[String],
    contacts: &[Contact],
    divider_prev_date: Option<i64>,
) -> (Vec<gtk::Widget>, Option<gtk::Widget>, std::collections::HashMap<String, ChipEntry>) {
    let mut out = Vec::with_capacity(msgs.len());
    let mut marker: Option<gtk::Widget> = None;
    let mut chip_map: std::collections::HashMap<String, ChipEntry> = std::collections::HashMap::new();
    let (mut last_key, mut last_date, mut last_from_me) = match prev {
        Some(p) => (Some(group_key(p)), p.date, Some(p.is_from_me)),
        None => (None, 0i64, None),
    };
    let mut previous_visible_date = prev.map(|p| p.date);
    // Date-divider tracking: seeded from `divider_prev_date` when present
    // (prepend path — compares against the adjacent old content's date so
    // duplicate dividers are avoided when the batch shares a date with
    // already-rendered messages below), otherwise from `prev` (append path).
    // When both are `None` (no adjacent context), `should_show_date_divider`
    // handles the first-non-today case correctly and returns `true`.
    let now = now_ms();
    let mut prev_date: Option<i64> = divider_prev_date.or_else(|| prev.map(|p| p.date));
    for m in msgs {
        if marker.is_none() && unread_anchor == Some(m.guid.as_str()) {
            let mk = unread_marker();
            out.push(mk.clone());
            marker = Some(mk);
            last_key = None;
            last_from_me = None;
            // prev_date continues across the unread marker boundary,
            // matching populate_messages behavior.
        }
        // Skip tapback rows — they render as reaction chips on the target message.
        if m.associated_guid.is_some() {
            continue;
        }
        // Insert a centered date divider when crossing into a different
        // calendar date (mirroring populate_messages). When prev_date is None
        // (start of a batch without prior context), should_show_date_divider
        // correctly returns true for the first non-today message.
        if crate::time_format::should_show_date_divider(prev_date, m.date, now) {
            let label = crate::time_format::format_date_label(m.date);
            out.push(date_divider(&label));
        }
        let key = group_key(m);
        let show_header =
            last_key.as_deref() != Some(key.as_str()) || m.date - last_date > GROUP_GAP_MS;
        let show_timestamp = crate::time_format::should_show_chunk_timestamp(previous_visible_date, m.date);
        let side_changed = last_from_me != Some(m.is_from_me);
        let top = if last_from_me.is_none() {
            8
        } else if side_changed {
            16
        } else if show_header {
            8
        } else {
            2
        };
        // Look up the chip for this message in the reactions map (same as
        // populate_messages does for the initial page). Without this, messages
        // loaded by maybe_load_older never get reaction chips.
        let chip = reactions
            .get(&m.guid)
            .map(|chips| reaction_chips_row(chips));
        let ctx = MessageContext { m, show_header, show_timestamp, top, previews, preview_cards, handles, contacts };
        let (row, bubble_or_overlay) = message_widget(ctx, is_group, on_reaction, on_edit, on_retry, chip.as_ref());
        let bubble_widget = match &bubble_or_overlay {
            Some(b) => b.clone(),
            None => row.clone(),
        };
        // Record chip entry for in-place update support.
        let entry = ChipEntry {
            bubble: bubble_widget,
            timestamp: first_message_timestamp(&row).expect("message row has timestamp"),
            is_from_me: m.is_from_me,
            who: group_key(m),
            date: m.date,
            chip: chip.clone(),
        };
        chip_map.insert(m.guid.clone(), entry);
        out.push(row);

        last_key = Some(key);
        last_date = m.date;
        last_from_me = Some(m.is_from_me);
        previous_visible_date = Some(m.date);
        prev_date = Some(m.date);
    }
    (out, marker, chip_map)
}

/// After a full `populate_messages` rebuild, resync the tracked state to
/// match the new container. `msgs` is the full message list the container
/// was built from (including tapback rows; we filter them).
fn sync_tracked_state_after_rebuild(
    container: &gtk::Box,
    msgs: &[StoredMessage],
    rendered_guids: &Rc<RefCell<Vec<String>>>,
    current_receipt_text: &Rc<RefCell<Option<String>>>,
    receipt_label: &Rc<RefCell<Option<gtk::Label>>>,
    current_text: &Rc<RefCell<std::collections::HashMap<String, String>>>,
    current_attachments: &Rc<RefCell<std::collections::HashMap<String, Vec<StoredAttachment>>>>,
) {
    // The old receipt_label handle is now stale (the widget was destroyed by
    // clear_box). Drop it before re-extracting.
    *receipt_label.borrow_mut() = None;
    *current_receipt_text.borrow_mut() = None;
    *rendered_guids.borrow_mut() = msgs
        .iter()
        .filter(|m| m.associated_guid.is_none())
        .map(|m| m.guid.clone())
        .collect();
    *current_text.borrow_mut() = msgs
        .iter()
        .filter(|m| m.associated_guid.is_none())
        .filter_map(|m| m.text.as_ref().map(|t| (m.guid.clone(), t.clone())))
        .collect();
    *current_attachments.borrow_mut() = msgs
        .iter()
        .filter(|m| m.associated_guid.is_none())
        .map(|m| (m.guid.clone(), m.attachments.clone()))
        .collect();
    if let Some(label) = extract_receipt_label(container) {
        let text = label.text().to_string();
        *receipt_label.borrow_mut() = Some(label);
        *current_receipt_text.borrow_mut() = Some(text);
    }
}

/// Walk the bubble widget tree to find the inner `gtk::Label`. The bubble
/// may be a bare `gtk::Box` (no chip) or a `gtk::Overlay` (with chip); in
/// the latter case, the label is the first child of the overlay's wrapped
/// bubble box.
fn find_label_in_bubble(bubble: &gtk::Widget) -> Option<gtk::Label> {
    let inner = if bubble.is::<gtk::Overlay>() {
        bubble.first_child()?
    } else {
        bubble.clone()
    };
    let label_widget = inner.first_child()?;
    label_widget.downcast::<gtk::Label>().ok()
}

/// Walk msg_container to find the receipt label. The typing indicator row
/// is a `gtk::Box`, not a `gtk::Label`, so downcasting is sufficient to
/// distinguish them.
fn extract_receipt_label(container: &gtk::Box) -> Option<gtk::Label> {
    let mut child = container.last_child();
    while let Some(c) = child {
        // Clone before downcast so we can still walk to prev_sibling.
        if let Ok(label) = c.clone().downcast::<gtk::Label>() {
            if label.has_css_class("dim-label") && label.has_css_class("caption") {
                return Some(label);
            }
        }
        child = c.prev_sibling();
    }
    None
}

/// Find the first message timestamp in timeline order, descending through each
/// row's widget tree. Used when an older page changes the predecessor of the
/// previously first visible message.
fn first_message_timestamp(widget: &gtk::Widget) -> Option<gtk::Label> {
    if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
        if label.has_css_class("message-timestamp") {
            return Some(label);
        }
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(label) = first_message_timestamp(&current) {
            return Some(label);
        }
        child = current.next_sibling();
    }
    None
}

/// Run `arm` whenever the text of the entry in `pill` changes.
fn send_arming(pill: &gtk::Box, arm: Rc<impl Fn() + 'static>) {
    if let Some(entry) = pill.first_child().and_downcast::<gtk::Entry>() {
        entry.connect_changed(move |_| arm());
    }
}

/// Mark the last bubble of every run by the same side, which gets the corner
/// that points at who wrote it.
fn update_tails(guids: &[String], entries: &std::collections::HashMap<String, ChipEntry>) {
    let shown: Vec<&ChipEntry> = guids.iter().filter_map(|g| entries.get(g)).collect();
    for (i, entry) in shown.iter().enumerate() {
        let last = shown.get(i + 1).is_none_or(|next| {
            next.who != entry.who || next.date - entry.date > GROUP_GAP_MS
        });
        if last {
            entry.bubble.add_css_class("tail");
        } else {
            entry.bubble.remove_css_class("tail");
        }
    }
}

/// Reapply timestamp visibility after an append, using the complete loaded
/// timeline so an incoming tail does not displace the latest outgoing bubble.
fn update_timeline_timestamps(
    msgs: &[StoredMessage],
    entries: &std::collections::HashMap<String, ChipEntry>,
) {
    let latest_outgoing = crate::ui::plan::latest_visible_message_index(msgs, true);
    let latest_incoming = crate::ui::plan::latest_visible_message_index(msgs, false);
    let mut previous = None;
    for (i, m) in msgs.iter().enumerate() {
        if m.associated_guid.is_some() {
            continue;
        }
        if let Some(entry) = entries.get(&m.guid) {
            entry.timestamp.set_visible(crate::time_format::should_show_message_timestamp(
                previous,
                m.date,
                Some(i) == latest_outgoing || Some(i) == latest_incoming,
            ));
        }
        previous = Some(m.date);
    }
    let guids: Vec<String> = msgs.iter().filter(|m| m.associated_guid.is_none()).map(|m| m.guid.clone()).collect();
    update_tails(&guids, entries);
}

/// Recompute timestamps over the rendered order after older pages are prepended.
fn update_rendered_timestamps(
    guids: &[String],
    entries: &std::collections::HashMap<String, ChipEntry>,
) {
    let latest_outgoing = guids.iter().rposition(|guid| {
        entries.get(guid).is_some_and(|entry| entry.is_from_me)
    });
    let latest_incoming = guids.iter().rposition(|guid| {
        entries.get(guid).is_some_and(|entry| !entry.is_from_me)
    });
    let mut previous = None;
    for (i, guid) in guids.iter().enumerate() {
        if let Some(entry) = entries.get(guid) {
            entry.timestamp.set_visible(crate::time_format::should_show_message_timestamp(
                previous,
                entry.date,
                Some(i) == latest_outgoing || Some(i) == latest_incoming,
            ));
            previous = Some(entry.date);
        }
    }
    update_tails(guids, entries);
}

#[allow(clippy::too_many_arguments)]
fn populate_messages(
    container: &gtk::Box,
    msgs: &[StoredMessage],
    is_group: bool,
    unread_anchor: Option<&str>,
    previews: &std::collections::HashMap<(String, i64), MessageLinkPreview>,
    preview_cards: &Rc<RefCell<std::collections::HashMap<(String, i64), gtk::Widget>>>,
    on_reaction: Option<&Rc<ReactionHandler>>,
    on_edit: Option<&Rc<EditHandler>>,
    on_retry: Option<&Rc<RetryHandler>>,
    reactions: &std::collections::BTreeMap<String, Vec<LiveReactionSummary>>,
    handles: &[String],
    contacts: &[Contact],
) -> (Option<gtk::Widget>, std::collections::HashMap<String, ChipEntry>) {
    clear_box(container);
    // Stale card handles from the previous render are about to be destroyed
    // when their old container is cleared. Drop them so `refresh_link_card`
    // doesn't try to swap into a detached widget.
    preview_cards.borrow_mut().clear();
    let mut last_key: Option<String> = None;
    let mut last_date = 0i64;
    let mut previous_visible_date: Option<i64> = None;
    let mut last_from_me: Option<bool> = None;
    let mut marker: Option<gtk::Widget> = None;
    let mut chip_map: std::collections::HashMap<String, ChipEntry> = std::collections::HashMap::new();
    // The single message that carries the Delivered/Read indicator.
    // Skip tapback rows — they render as chips on the target message.
    let last_sent_idx = crate::ui::plan::latest_visible_message_index(msgs, true);
    let last_received_idx = crate::ui::plan::latest_visible_message_index(msgs, false);

    // Date-divider tracking: the last non-tapback message's timestamp so we
    // can decide whether a new calendar-date divider is needed.
    let now = now_ms();
    let mut prev_date: Option<i64> = None;

    for (i, m) in msgs.iter().enumerate() {
        // Tapback rows are rendered as reaction chips on the target message,
        // not as standalone bubbles. Skip them here.
        if m.associated_guid.is_some() {
            continue;
        }

        // Place the "new messages" divider immediately before the exact first
        // unread message (matched by guid), so it can't drift to the top of a
        // partially-loaded window.
        if marker.is_none() && unread_anchor == Some(m.guid.as_str()) {
            let mk = unread_marker();
            container.append(&mk);
            marker = Some(mk);
            // Start the unread run with a fresh header.
            last_key = None;
            last_from_me = None;
        }

        // Insert a centered date divider before the first message of each
        // non-today calendar date and when crossing into a different calendar
        // date. No divider for an all-today run and no duplicate dividers for
        // consecutive messages on the same date.
        if crate::time_format::should_show_date_divider(prev_date, m.date, now) {
            let label = crate::time_format::format_date_label(m.date);
            container.append(&date_divider(&label));
        }

        let key = group_key(m);
        let show_header =
            last_key.as_deref() != Some(key.as_str()) || m.date - last_date > GROUP_GAP_MS;
        let show_timestamp = crate::time_format::should_show_message_timestamp(
            previous_visible_date,
            m.date,
            Some(i) == last_sent_idx || Some(i) == last_received_idx,
        );
        // Bigger gap on a received <-> sent flip, medium for a new same-side
        // group, tight within a group.
        let side_changed = last_from_me != Some(m.is_from_me);
        let top = if last_from_me.is_none() {
            8
        } else if side_changed {
            16
        } else if show_header {
            8
        } else {
            2
        };

        // Reaction chips: the chip is built here and passed into the message
        // widget so it can be placed at the top corner of the bubble
        // (inside `bubble_box`, which is now vertical). The chip's `halign` is
        // set by `bubble_box` based on `own` so it lands at the correct
        // corner for incoming (top-right) vs sent (top-left) messages.
        let chip = reactions
            .get(&m.guid)
            .map(|chips| reaction_chips_row(chips));
        let ctx = MessageContext { m, show_header, show_timestamp, top, previews, preview_cards, handles, contacts };
        let (row, bubble_or_overlay) = message_widget(ctx, is_group, on_reaction, on_edit, on_retry, chip.as_ref());
        let bubble_widget = match &bubble_or_overlay {
            Some(b) => b.clone(),
            None => row.clone(),
        };
        container.append(&row);
        // Record chip entry for in-place update support.
        let entry = ChipEntry {
            bubble: bubble_widget,
            timestamp: first_message_timestamp(&row).expect("message row has timestamp"),
            is_from_me: m.is_from_me,
            who: group_key(m),
            date: m.date,
            chip: chip.clone(),
        };
        chip_map.insert(m.guid.clone(), entry);

        // Delivered/Read indicator: only under the most recent sent message, so
        // it moves forward as new messages are sent and never lingers on older ones.
        if Some(i) == last_sent_idx {
            match receipt_status(m) {
                Some(status) => container.append(&receipt_label(&status)),
                // When the freshly sent message is at the very bottom, reserve the
                // receipt line ahead of time (an invisible, same-height placeholder)
                // so the bubble doesn't bump up the moment "Delivered" arrives.
                None if i == msgs.len() - 1 => {
                    container.append(&receipt_label("\u{200b}"))
                }
                None => {}
            }
        }

        last_key = Some(key);
        last_date = m.date;
        last_from_me = Some(m.is_from_me);
        previous_visible_date = Some(m.date);
        prev_date = Some(m.date);
    }
    let guids: Vec<String> = msgs.iter().filter(|m| m.associated_guid.is_none()).map(|m| m.guid.clone()).collect();
    update_tails(&guids, &chip_map);
    (marker, chip_map)
}

/// A centered date-separator divider with hairlines on each side.
/// Used to separate groups of messages from different calendar dates.
enum ScrollTo {
    Bottom,
    Value(f64),
    Widget(gtk::Widget),
}

/// Photo-editing state shared across the crop-UI closures inside
/// `prompt_edit_chat`.  Not `pub` — internal to this module.
#[allow(dead_code)]
struct PhotoEditState {
    /// The path the file picker returned, if the user picked a photo.
    picked_path: Option<PathBuf>,
    /// The decoded source image (RGBA).  `None` before a pick or after decode failure.
    decoded: Option<crate::image::DecodedRgba>,
    /// The current crop selection in source coordinates.
    params: Option<crate::image::CropParams>,
    /// `true` when the user clicked "Remove Photo".
    removal_requested: bool,
}

/// Reposition and resize the circular crop indicator to match `params` for
/// the given source image dimensions.  Called whenever the crop changes
/// (initial load, drag pan, scroll zoom).
///
/// Uses the same `max` scale as the picture's `ContentFit::Cover`, so for
/// non-square images (where the picture is side-clipped, not letterboxed)
/// the visible circle sits over the displayed image.  The `x_offset` /
/// `y_offset` terms account for the symmetric clip: when the source is
/// scaled up to fill the frame, any excess (above the frame size) is split
/// evenly between the two sides and must be subtracted to land the
/// indicator on the visible image.
///
/// NOTE: this helper is no longer called directly.  The crop UI now uses
/// `GtkOverlay::connect_get_child_position` (set up in `prompt_edit_chat`)
/// which returns an absolute `gdk::Rectangle` for the indicator — not a CSS
/// margin.  That is what allows negative coordinates, so the circle can
/// extend past the overlay's bounds when the user drags the crop off the
/// photo's edge.  Callers that previously invoked this function now just
/// call `overlay.queue_allocate()` to retrigger the layout pass that fires
/// the callback.  This function is kept only for the comment block above
/// the math, which documents the symmetric clip math that the callback
/// reproduces inline.
#[allow(dead_code)]
fn _update_crop_indicator_math_doc(
    _indicator: &gtk::Frame,
    src_w: f64,
    src_h: f64,
    params: &crate::image::CropParams,
) {
    let frame_size = 256.0;
    let scale = (frame_size / src_w).max(frame_size / src_h);
    let scaled_w = src_w * scale;
    let scaled_h = src_h * scale;
    // Symmetric clip from Cover: half the excess on each side.  For a
    // square source, both offsets are 0 and the math reduces to the
    // simple `params.cx * scale` form.
    let x_offset = ((scaled_w - frame_size) / 2.0).max(0.0);
    let y_offset = ((scaled_h - frame_size) / 2.0).max(0.0);
    let display_r = params.r * scale;
    let display_cx = params.cx * scale - x_offset;
    let display_cy = params.cy * scale - y_offset;
    let dia = (display_r * 2.0).round().max(1.0) as i32;
    let x = (display_cx - display_r).round() as i32;
    let y = (display_cy - display_r).round() as i32;
    let _ = (dia, x, y);
}
