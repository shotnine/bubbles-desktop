//! FaceTime calls: rustpush does the signalling and transport, this module
//! does the sound, the pictures and the life of a call.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use gstreamer as gst;
use rustpush::facetime::{FTClient, FTMember, FTMessage, FTMode, FTState, LetMeInRequest};
use rustpush::{APSConnection, APSMessage, IdentityManager, OSConfig};
use tokio::sync::broadcast;

pub mod audio;
pub mod call;
pub mod evs;
#[cfg(unix)]
pub mod portal;
#[cfg(windows)]
#[path = "../windows/screen.rs"]
pub mod portal;
pub mod video;

use call::Call;

const TOPIC: &str = "com.apple.private.alloy.facetime.multi";
/// Name our reusable invitation link is kept under.
const LINK: &str = "bubbles";
/// An invitation older than this was missed while the app was closed.
const FRESH_MS: u64 = 60_000;

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory)
        .build()
        .with_context(|| format!("GStreamer's {factory} is missing"))
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Connected,
    /// Over, with the reason to show.
    Ended(String),
}

/// What the window is told about.
#[derive(Clone, Debug)]
pub enum Event {
    Incoming { guid: String, caller: String, members: Vec<String>, video: bool },
    /// An incoming call stopped ringing without being answered here.
    StoppedRinging { guid: String, missed: bool },
    State { guid: String, state: State },
    /// Who is in the call changed; ask [`FaceTime::people`].
    People { guid: String },
    NewVideo { guid: String, stream: call::StreamKey, h264: bool },
    /// `group: None` means every picture from that person.
    VideoGone { guid: String, participant: u64, group: Option<u32> },
    /// Somebody opened our link and waits to be let in.
    Knock { id: u64, name: String },
    /// Somebody in the call asks to see our screen.
    ScreenAsked { guid: String, handle: String, request: String },
    /// That question, or one of ours, is settled without a screen.
    ScreenAskOver { guid: String, request: String, denied: bool },
    History,
}

/// Somebody in a call.
#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub handle: String,
    /// The name a link guest typed in.
    pub nickname: Option<String>,
    /// Their connections; empty while they haven't joined.
    pub participants: Vec<u64>,
    /// Their device can be asked to share its screen.
    pub can_share: bool,
}

/// A past or running call for the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Recent {
    pub guid: String,
    pub others: Vec<String>,
    pub video: bool,
    pub outgoing: bool,
    pub missed: bool,
    /// People are in it right now, so it can be joined.
    pub ongoing: bool,
    pub time_ms: u64,
}

pub struct FaceTime {
    client: FTClient,
    handles: Vec<String>,
    events: async_channel::Sender<Event>,
    current: Mutex<Option<Arc<Call>>>,
    ringing: Mutex<HashSet<String>>,
    knocks: Mutex<HashMap<u64, LetMeInRequest>>,
}

impl FaceTime {
    /// Listen for calls on an existing sign-in.
    pub async fn start(
        conn: APSConnection,
        identity: IdentityManager,
        config: Arc<dyn OSConfig>,
        handles: Vec<String>,
        state_dir: PathBuf,
        events: async_channel::Sender<Event>,
    ) -> Arc<Self> {
        let path = state_dir.join("facetime.plist");
        let state: FTState = match std::fs::read(&path) {
            Ok(bytes) => plist::from_bytes(&bytes).unwrap_or_else(|e| {
                log::warn!("calls: the saved call list can't be read: {e}");
                FTState::default()
            }),
            Err(_) => FTState::default(),
        };
        let messages = conn.messages_cont.subscribe();
        let save = Box::new(move |state: &FTState| {
            let mut buf = Vec::new();
            let written = plist::to_writer_binary(&mut buf, state)
                .map_err(anyhow::Error::from)
                .and_then(|_| Ok(crate::persist::write_atomic(&path, &buf)?));
            if let Err(e) = written {
                log::warn!("calls: could not save the call list: {e:#}");
            }
        });
        let client = FTClient::new(state, save, conn, identity, config).await;
        client.set_local_interfaces(&local_addresses()).await;
        let this = Arc::new(Self {
            client,
            handles,
            events,
            current: Mutex::default(),
            ringing: Mutex::default(),
            knocks: Mutex::default(),
        });
        tokio::spawn(listen(Arc::downgrade(&this), messages));
        this
    }

    fn is_me(&self, handle: &str) -> bool {
        self.handles.iter().any(|h| h.eq_ignore_ascii_case(handle))
    }

    pub fn current(&self) -> Option<Arc<Call>> {
        self.current.lock().unwrap().clone()
    }

    /// Ring `people` from our address `from`. Returns the new call.
    pub async fn call(self: &Arc<Self>, from: String, people: Vec<String>, video: bool) -> Result<Arc<Call>> {
        if self.current().is_some() {
            bail!("You're already in a call.");
        }
        let people: Vec<String> = people.into_iter().filter(|p| !self.is_me(p)).collect();
        if people.is_empty() {
            bail!("There's nobody to call.");
        }
        let able = self.client.identity.validate_targets(&people, TOPIC, &from).await?;
        if able.is_empty() {
            bail!("They can't be reached with FaceTime. Send them a FaceTime link instead.");
        }
        let guid = new_guid();
        self.open(guid.clone(), true, async {
            self.client.create_session(guid.clone(), from, &able, video).await
        })
        .await
    }

    /// Join a call that rings here or is still going on.
    pub async fn answer(self: &Arc<Self>, guid: &str) -> Result<Arc<Call>> {
        if self.current().is_some() {
            bail!("You're already in a call.");
        }
        self.ringing.lock().unwrap().remove(guid);
        self.open(guid.to_string(), false, async {
            let mut state = self.client.state.write().await;
            let session = state.sessions.get_mut(guid).ok_or(rustpush::PushError::BadMsg)?;
            // Each join needs fresh stream keys.
            session.av_config = rustpush::avconference::AVConfig::new();
            self.client.join(session, false).await?;
            session.is_ringing_inaccurate = false;
            Ok(())
        })
        .await
    }

    async fn open(
        self: &Arc<Self>,
        guid: String,
        outgoing: bool,
        connect: impl std::future::Future<Output = Result<(), rustpush::PushError>>,
    ) -> Result<Arc<Call>> {
        self.client.set_local_interfaces(&local_addresses()).await;
        let evs = tokio::task::spawn_blocking(|| Evs::cached_or_none()).await?;
        if let Err(e) = connect.await {
            self.leave(&guid).await;
            return Err(anyhow::anyhow!("{e}")).context("The call couldn't be started");
        }
        let session = {
            let state = self.client.state.read().await;
            state.sessions.get(&guid).and_then(|s| s.connection.clone())
        }
        .context("The call has no connection")?;
        let (ended, id) = (Arc::downgrade(self), guid.clone());
        let started = Call::start(guid.clone(), session, evs, outgoing, self.events.clone(), move |reason| {
            let Some(this) = ended.upgrade() else { return };
            tokio::spawn(async move { this.finish(&id, reason).await });
        })
        .await;
        self.client.save().await;
        match started {
            Ok(call) => {
                *self.current.lock().unwrap() = Some(Arc::clone(&call));
                Ok(call)
            }
            Err(e) => {
                self.leave(&guid).await;
                Err(e)
            }
        }
    }

    /// Tell the others we left. Harmless when we never got in.
    async fn leave(&self, guid: &str) {
        {
            let mut state = self.client.state.write().await;
            let Some(session) = state.sessions.get_mut(guid) else { return };
            if session.connection.is_some() {
                // A dead connection must not keep the call list locked.
                let left = tokio::time::timeout(std::time::Duration::from_secs(10), self.client.leave(session));
                match left.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log::warn!("calls: could not leave cleanly: {e}"),
                    Err(_) => log::warn!("calls: leaving took too long; gave up"),
                }
            }
            session.is_ringing_inaccurate = false;
        }
        self.client.save().await;
    }

    /// End our side of a call and tell the window why.
    async fn finish(&self, guid: &str, reason: String) {
        let call = {
            let mut current = self.current.lock().unwrap();
            if current.as_ref().is_some_and(|c| c.guid == guid) { current.take() } else { None }
        };
        let Some(call) = call else { return };
        call.stop().await;
        log::info!("calls: over: {reason}");
        let _ = self.events.send(Event::State { guid: guid.into(), state: State::Ended(reason) }).await;
        self.leave(guid).await;
        let _ = self.events.send(Event::History).await;
    }

    pub async fn hang_up(&self) {
        if let Some(call) = self.current() {
            self.finish(&call.guid.clone(), "Call ended".into()).await;
        }
    }

    pub async fn decline(&self, guid: &str) -> Result<()> {
        self.ringing.lock().unwrap().remove(guid);
        {
            let mut state = self.client.state.write().await;
            let session = state.sessions.get_mut(guid).context("That call is gone")?;
            session.is_ringing_inaccurate = false;
            self.client.decline_invite(session).await?;
        }
        self.client.save().await;
        Ok(())
    }

    /// Ask people into the running call.
    pub async fn invite(&self, people: Vec<String>) -> Result<()> {
        let call = self.current().context("There's no call to add to")?;
        let from = self.handles.first().context("No address to call from")?;
        let able = self.client.identity.validate_targets(&people, TOPIC, from).await?;
        if able.is_empty() {
            bail!("They can't be reached with FaceTime.");
        }
        let members = able.into_iter().map(|handle| FTMember { nickname: None, handle }).collect();
        let mut state = self.client.state.write().await;
        let session = state.sessions.get_mut(&call.guid).context("The call is over")?;
        self.client.add_members(session, members, false, None).await?;
        drop(state);
        let _ = self.events.send(Event::People { guid: call.guid.clone() }).await;
        Ok(())
    }

    /// Turn a sound-only call into a video call for everybody.
    pub async fn upgrade_to_video(&self) -> Result<()> {
        if let Some(call) = self.current() {
            self.client.upgrade_to_video(&call.guid, true).await?;
        }
        Ok(())
    }

    /// Ask somebody in the call to share their screen. `request` names the
    /// question, to take it back or recognise the answer.
    pub async fn ask_screen(&self, handle: &str, request: &str) -> Result<()> {
        let call = self.current().context("There's no call")?;
        self.client.ask_screen_share(&call.guid, handle, request, false).await.context("They couldn't be asked")
    }

    pub async fn stop_asking(&self, handle: &str, request: &str) -> Result<()> {
        if let Some(call) = self.current() {
            self.client.ask_screen_share(&call.guid, handle, request, true).await?;
        }
        Ok(())
    }

    /// Turn down somebody who asked to see our screen.
    pub async fn refuse_screen(&self, handle: &str, request: &str) -> Result<()> {
        if let Some(call) = self.current() {
            self.client.deny_screen_share(&call.guid, handle, request).await?;
        }
        Ok(())
    }

    /// Our lasting invitation link, for people without FaceTime.
    pub async fn link(&self) -> Result<String> {
        let handle = self.handles.first().context("No address to make a link for")?;
        Ok(self.client.get_link_for_usage(handle, LINK).await?)
    }

    /// Make every link given out so far stop working.
    pub async fn reset_links(&self) -> Result<()> {
        Ok(self.client.clear_links().await?)
    }

    /// Answer somebody who opened our link. Letting them in starts a call if
    /// there is none.
    pub async fn admit(self: &Arc<Self>, id: u64, allow: bool) -> Result<Option<Arc<Call>>> {
        let request = self.knocks.lock().unwrap().remove(&id).context("They're no longer waiting")?;
        if !allow {
            self.client.respond_letmein(request, None).await?;
            return Ok(None);
        }
        let (call, new) = match self.current() {
            Some(call) => (call, false),
            None => {
                let from = self.handles.first().context("No address to call from")?.clone();
                let guid = new_guid();
                let call = self
                    .open(guid.clone(), false, async {
                        self.client.create_session(guid.clone(), from, &[], true).await
                    })
                    .await?;
                (call, true)
            }
        };
        if let Err(e) = self.client.respond_letmein(request, Some(&call.guid)).await {
            if new {
                self.finish(&call.guid.clone(), "They couldn't be let in".into()).await;
            }
            return Err(e.into());
        }
        Ok(new.then_some(call))
    }

    pub async fn people(&self, guid: &str) -> Vec<Person> {
        let state = self.client.state.read().await;
        let Some(session) = state.sessions.get(guid) else { return Vec::new() };
        let mut people: Vec<Person> = session
            .members
            .iter()
            .filter(|m| !self.is_me(&m.handle))
            .map(|m| Person {
                handle: m.handle.clone(),
                nickname: m.nickname.clone(),
                participants: session
                    .participants
                    .values()
                    .filter(|p| p.handle == m.handle)
                    .map(|p| p.participant_id)
                    .collect(),
                can_share: session.participants.values().filter(|p| p.handle == m.handle).any(|p| {
                    p.active.as_ref().is_some_and(|a| a.supports_request_to_screen_share == Some(true))
                }),
            })
            .collect();
        people.sort_by(|a, b| a.handle.cmp(&b.handle));
        people
    }

    /// Whether `guid` was started as (or became) a video call.
    pub async fn is_video(&self, guid: &str) -> bool {
        self.client.state.read().await.sessions.get(guid).is_some_and(|s| s.is_video)
    }

    /// Calls, newest first.
    pub async fn recents(&self) -> Vec<Recent> {
        let state = self.client.state.read().await;
        let mut all: Vec<Recent> = state
            .sessions
            .values()
            .filter_map(|s| {
                let others: Vec<String> =
                    s.members.iter().map(|m| m.handle.clone()).filter(|h| !self.is_me(h)).collect();
                if others.is_empty() {
                    return None;
                }
                Some(Recent {
                    guid: s.group_id.clone(),
                    others,
                    video: s.is_video,
                    outgoing: matches!(s.mode, Some(FTMode::Outgoing | FTMode::MissedOutgoing)),
                    missed: matches!(s.mode, Some(FTMode::Missed)),
                    ongoing: s.participants.values().any(|p| p.active.is_some() && !self.is_me(&p.handle)),
                    time_ms: s.start_time.unwrap_or(s.creation_time),
                })
            })
            .collect();
        all.sort_by_key(|r| std::cmp::Reverse(r.time_ms));
        all
    }

    pub async fn forget(&self, guid: &str) {
        if self.current().is_some_and(|c| c.guid == guid) {
            return;
        }
        self.client.state.write().await.sessions.remove(guid);
        self.client.save().await;
    }

    async fn on_message(self: &Arc<Self>, message: APSMessage) {
        let event = match self.client.handle(message).await {
            Ok(Some(e)) => e,
            Ok(None) => return,
            Err(e) => {
                log::warn!("calls: a call message couldn't be read: {e}");
                return;
            }
        };
        match event {
            FTMessage::JoinEvent { guid, ring: true, .. }
            | FTMessage::AddMembers { guid, ring: true, .. }
            | FTMessage::Ring { guid } => self.ring(guid).await,
            FTMessage::JoinEvent { guid, .. }
            | FTMessage::AddMembers { guid, .. }
            | FTMessage::RemoveMembers { guid, .. }
            | FTMessage::LinkChanged { guid } => self.changed(guid).await,
            FTMessage::LeaveEvent { guid, .. } => {
                let empty = {
                    let state = self.client.state.read().await;
                    state.sessions.get(&guid).is_none_or(|s| {
                        s.participants.values().all(|p| p.active.is_none() || self.is_me(&p.handle))
                    })
                };
                if empty {
                    self.stop_ringing(&guid, true).await;
                }
                self.changed(guid).await;
            }
            FTMessage::Decline { guid } => {
                self.finish(&guid, "Call declined".into()).await;
            }
            FTMessage::RespondedElsewhere { guid } => {
                self.stop_ringing(&guid, false).await;
            }
            FTMessage::LetMeInRequest(request) => {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let name = request.nickname.clone().unwrap_or_else(|| "Somebody".into());
                self.knocks.lock().unwrap().insert(id, request);
                let _ = self.events.send(Event::Knock { id, name }).await;
            }
            FTMessage::ScreenShareAsked { guid, handle, request } => {
                if self.current().is_some_and(|c| c.guid == guid) {
                    let _ = self.events.send(Event::ScreenAsked { guid, handle, request }).await;
                }
            }
            FTMessage::ScreenShareOver { guid, request, denied, .. } => {
                let _ = self.events.send(Event::ScreenAskOver { guid, request, denied }).await;
            }
            FTMessage::Connected { .. } | FTMessage::Disconnected { .. } => {}
        }
    }

    async fn changed(&self, guid: String) {
        let _ = self.events.send(Event::People { guid }).await;
        let _ = self.events.send(Event::History).await;
    }

    async fn ring(&self, guid: String) {
        if self.current().is_some_and(|c| c.guid == guid) {
            return;
        }
        let event = {
            let mut state = self.client.state.write().await;
            let Some(session) = state.sessions.get_mut(&guid) else { return };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let joined = session.participants.values().filter_map(|p| p.last_join_date).max();
            if joined.is_some_and(|t| now.saturating_sub(t) > FRESH_MS) {
                log::info!("calls: an old invitation arrived late; counting it as missed");
                session.is_ringing_inaccurate = false;
                session.mode = Some(FTMode::Missed);
                None
            } else {
                let members: Vec<String> =
                    session.members.iter().map(|m| m.handle.clone()).filter(|h| !self.is_me(h)).collect();
                let caller = session
                    .participants
                    .values()
                    .filter(|p| p.active.is_some() && !self.is_me(&p.handle))
                    .max_by_key(|p| p.last_join_date)
                    .map(|p| p.handle.clone())
                    .or_else(|| members.first().cloned());
                caller.map(|caller| Event::Incoming {
                    guid: guid.clone(),
                    caller,
                    members,
                    video: session.is_video,
                })
            }
        };
        if let Some(event) = event {
            if self.ringing.lock().unwrap().insert(guid) {
                let _ = self.events.send(event).await;
            }
        }
        let _ = self.events.send(Event::History).await;
    }

    async fn stop_ringing(&self, guid: &str, missed: bool) {
        if self.ringing.lock().unwrap().remove(guid) {
            let _ = self.events.send(Event::StoppedRinging { guid: guid.into(), missed }).await;
        }
    }
}

use evs::Evs;

impl Evs {
    /// The user's codec if they added a working one.
    fn cached_or_none() -> Option<Evs> {
        Evs::cached(&evs::codec_path())
            .map_err(|e| log::warn!("calls: no voice codec: {e:#}"))
            .ok()
    }
}

/// Check a codec file and keep a copy. Blocking.
pub fn add_codec(from: &std::path::Path) -> Result<()> {
    Evs::load(from)?;
    let to = evs::codec_path();
    std::fs::create_dir_all(to.parent().context("no data folder")?)?;
    std::fs::copy(from, &to)?;
    Ok(())
}

pub fn has_codec() -> bool {
    evs::codec_path().exists()
}

pub fn new_guid() -> String {
    uuid::Uuid::new_v4().to_string().to_uppercase()
}

/// Handle call messages in order. Each runs as its own task, so a message
/// that trips a bug can't stop later calls from arriving.
async fn listen(facetime: std::sync::Weak<FaceTime>, mut messages: broadcast::Receiver<APSMessage>) {
    loop {
        match messages.recv().await {
            Ok(message) => {
                let Some(this) = facetime.upgrade() else { return };
                let done = tokio::spawn(async move { this.on_message(message).await }).await;
                if let Err(e) = done {
                    log::error!("calls: handling a call message failed: {e}");
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                log::warn!("calls: {n} messages were skipped");
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// The addresses this computer uses to reach the internet, so two people on
/// the same network can connect directly. Nothing is sent to find out.
fn local_addresses() -> Vec<IpAddr> {
    [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")]
        .iter()
        .filter_map(|(bind, to)| {
            let socket = UdpSocket::bind(bind).ok()?;
            socket.connect(to).ok()?;
            Some(socket.local_addr().ok()?.ip())
        })
        .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
        .collect()
}
