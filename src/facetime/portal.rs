//! Screen sharing through the desktop's own "choose what to share" dialog.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};

use anyhow::{bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use zbus::export::futures_util::StreamExt;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::make;

type Options<'a> = HashMap<&'a str, Value<'a>>;

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";

/// A screen or window the user picked. Sharing stops when this is dropped.
pub struct Shared {
    connection: zbus::Connection,
    session: OwnedObjectPath,
    fd: OwnedFd,
    node: u32,
}

impl Shared {
    /// Ask the user what to share. `None` when they cancel.
    pub async fn pick() -> Result<Option<Self>> {
        let connection = zbus::Connection::session().await?;
        let cast = zbus::Proxy::new(&connection, DESKTOP, PATH, CAST).await?;
        let mut options = Options::new();
        options.insert("session_handle_token", token().into());
        let Some(reply) = request(&connection, &cast, "CreateSession", &(), options).await? else {
            return Ok(None);
        };
        let session: String = reply
            .get("session_handle")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .context("the desktop gave no session")?;
        let session = OwnedObjectPath::try_from(session)?;

        let mut options = Options::new();
        options.insert("types", 3u32.into()); // whole screens and single windows
        options.insert("cursor_mode", 2u32.into()); // drawn into the picture
        if request(&connection, &cast, "SelectSources", &(&session,), options).await?.is_none() {
            return Ok(None);
        }
        let Some(reply) = request(&connection, &cast, "Start", &(&session, ""), Options::new()).await? else {
            return Ok(None);
        };
        let streams = reply.get("streams").context("nothing was picked")?.try_clone()?;
        let streams = Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(streams)?;
        let node = streams.first().context("nothing was picked")?.0;
        let fd: zbus::zvariant::OwnedFd =
            cast.call("OpenPipeWireRemote", &(&session, Options::new())).await?;
        Ok(Some(Self { connection, session, fd: fd.into(), node }))
    }

    /// The capture elements for a call.
    pub fn elements(&self) -> Result<Vec<gst::Element>> {
        let source = make("pipewiresrc")?;
        source.set_property("fd", self.fd.as_raw_fd());
        source.set_property("path", self.node.to_string());
        source.set_property("do-timestamp", true);
        source.set_property("always-copy", true);
        // A still screen sends nothing new; repeat it so late joiners see it.
        source.set_property("keepalive-time", 1000i32);
        let rate = make("videorate")?;
        rate.set_property("drop-only", true);
        rate.set_property("max-rate", 15i32);
        Ok(vec![source, make("videoconvert")?, rate])
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let (connection, session) = (self.connection.clone(), self.session.clone());
        crate::runtime::runtime().spawn(async move {
            let _ = connection
                .call_method(Some(DESKTOP), session.as_str(), Some("org.freedesktop.portal.Session"), "Close", &())
                .await;
        });
    }
}

fn token() -> String {
    format!("bubbles{}", rand::random::<u32>())
}

/// Call a portal method whose answer arrives later as a signal. `None` when
/// the user cancels.
async fn request<A>(
    connection: &zbus::Connection,
    cast: &zbus::Proxy<'_>,
    method: &str,
    args: &A,
    mut options: Options<'_>,
) -> Result<Option<HashMap<String, OwnedValue>>>
where
    A: PortalArgs,
{
    let token = token();
    options.insert("handle_token", token.clone().into());
    // The answer may beat the method's own reply, so listen first.
    let me = connection.unique_name().context("no session bus name")?;
    let me = me.trim_start_matches(':').replace('.', "_");
    let path = format!("{PATH}/request/{me}/{token}");
    let answer = zbus::Proxy::new(connection, DESKTOP, path, "org.freedesktop.portal.Request").await?;
    let mut answers = answer.receive_signal("Response").await?;
    args.call(cast, method, options).await?;
    let message = answers.next().await.context("the desktop didn't answer")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = message.body().deserialize()?;
    match code {
        0 => Ok(Some(results)),
        1 => Ok(None),
        _ => bail!("the desktop refused to share the screen"),
    }
}

/// The leading arguments of a portal method; options always come last.
trait PortalArgs {
    async fn call(&self, cast: &zbus::Proxy<'_>, method: &str, options: Options<'_>) -> zbus::Result<()>;
}

impl PortalArgs for () {
    async fn call(&self, cast: &zbus::Proxy<'_>, method: &str, options: Options<'_>) -> zbus::Result<()> {
        cast.call_method(method, &(options,)).await.map(drop)
    }
}

impl PortalArgs for (&OwnedObjectPath,) {
    async fn call(&self, cast: &zbus::Proxy<'_>, method: &str, options: Options<'_>) -> zbus::Result<()> {
        cast.call_method(method, &(self.0, options)).await.map(drop)
    }
}

impl PortalArgs for (&OwnedObjectPath, &str) {
    async fn call(&self, cast: &zbus::Proxy<'_>, method: &str, options: Options<'_>) -> zbus::Result<()> {
        cast.call_method(method, &(self.0, self.1, options)).await.map(drop)
    }
}
