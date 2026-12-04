use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result};

use crate::client::Subscription;
use crate::events::Tracker;
use crate::paths;

/// Prints one line per tracked pane, then one per state change, until interrupted or the
/// reader goes away.
pub fn run(json: bool, tmux_socket: Option<&Path>) -> Result<()> {
    let mut sub = Subscription::open(&paths::client_socket(tmux_socket)?)?;
    let mut tracker = Tracker::default();
    let mut out = std::io::stdout().lock();
    loop {
        let Some(status) = sub.next(None)? else {
            continue;
        };
        for ev in tracker.update(&status) {
            let line = if json {
                serde_json::to_string(&ev).context("failed to encode event")?
            } else {
                ev.human()
            };
            match writeln!(out, "{line}").and_then(|()| out.flush()) {
                Ok(()) => {}
                // `simul watch --json | head` is done once head exits.
                Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(e).context("failed to write to stdout"),
            }
        }
    }
}
