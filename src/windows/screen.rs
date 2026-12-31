//! Screen sharing: the whole main screen.

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;

use super::make;

pub struct Shared;

impl Shared {
    pub async fn pick() -> Result<Option<Self>> {
        Ok(Some(Self))
    }

    /// The capture elements for a call.
    pub fn elements(&self) -> Result<Vec<gst::Element>> {
        let source = make("d3d11screencapturesrc")?;
        source.set_property("show-cursor", true);
        source.set_property("do-timestamp", true);
        let rate = make("videorate")?;
        rate.set_property("drop-only", true);
        rate.set_property("max-rate", 15i32);
        Ok(vec![source, make("d3d11download")?, make("videoconvert")?, rate])
    }
}
