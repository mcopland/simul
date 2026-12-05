//! Agent states a stopping daemon hands to the next one, in a file beside its socket.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::log;
use crate::protocol::PaneRecord;

/// One tmux server's lifetime. Pane ids start again at `%0` when a server restarts, so a
/// saved `%3` belongs only to the server that saved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerId {
    pub pid: u32,
    pub start_time: u64,
}

impl ServerId {
    /// The format that `parse` reads.
    pub const FORMAT: &str = "#{pid} #{start_time}";

    pub fn parse(out: &str) -> Result<ServerId> {
        let mut fields = out.split_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (Some(pid), Some(start), None) => Ok(ServerId {
                pid: pid
                    .parse()
                    .with_context(|| format!("bad tmux pid in {out:?}"))?,
                start_time: start
                    .parse()
                    .with_context(|| format!("bad tmux start time in {out:?}"))?,
            }),
            _ => anyhow::bail!("expected \"pid start_time\" from tmux, got {out:?}"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Saved {
    pub version: u32,
    pub server: ServerId,
    pub saved_ms: u64,
    pub panes: Vec<PaneRecord>,
}

/// Goes up when a saved field changes meaning; a daemon ignores a file of another version.
pub const VERSION: u32 = 1;

pub fn path(socket: &Path) -> PathBuf {
    socket.with_extension("state")
}

/// Writes `saved` to `path`, readable only by its owner: records hold paths and session ids.
pub fn save(path: &Path, saved: &Saved) -> Result<()> {
    let text = serde_json::to_string(saved).context("failed to encode the agent states")?;
    crate::cli::install_hooks::replace_file(path, &text, false)?;
    Ok(())
}

/// The fields every version keeps, read first so a newer layout is dropped, not an error.
#[derive(Deserialize)]
struct Header {
    version: u32,
    server: ServerId,
}

/// The states saved at `path` for `server`, deleting the file so it is used once. `None` if
/// there is no file, or it belongs to another server or version.
pub fn take(path: &Path, server: ServerId) -> Result<Option<Saved>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    std::fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))?;
    let header: Header = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse saved agent states in {}", path.display()))?;
    if header.version != VERSION {
        log!(
            "ignoring saved agent states in {}: format {} is not {VERSION}",
            path.display(),
            header.version
        );
        return Ok(None);
    }
    if header.server != server {
        log!(
            "ignoring saved agent states in {}: they belong to another tmux server",
            path.display()
        );
        return Ok(None);
    }
    let saved: Saved = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse saved agent states in {}", path.display()))?;
    Ok(Some(saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Agent, State};

    const SERVER: ServerId = ServerId {
        pid: 42,
        start_time: 1_700_000_000,
    };

    fn saved(server: ServerId) -> Saved {
        let mut rec = PaneRecord::new("%3", Agent::Claude, State::Done, 100);
        rec.model = Some("opus".into());
        Saved {
            version: VERSION,
            server,
            saved_ms: 200,
            panes: vec![rec],
        }
    }

    #[test]
    fn server_ids_parse_from_tmux() {
        assert_eq!(ServerId::parse("42 1700000000\n").unwrap(), SERVER);
        for bad in ["", "42", "42 x", "x 1700000000", "42 1700000000 9"] {
            let err = format!("{:#}", ServerId::parse(bad).unwrap_err());
            assert!(err.contains(&format!("{bad:?}")), "{err}");
        }
    }

    #[test]
    fn a_saved_state_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("simul.sock"));
        save(&file, &saved(SERVER)).unwrap();
        let panes = take(&file, SERVER).unwrap().unwrap().panes;
        assert_eq!(panes.len(), 1);
        assert_eq!((panes[0].state, panes[0].since_ms), (State::Done, 100));
        assert_eq!(panes[0].model.as_deref(), Some("opus"));
        assert!(!file.exists(), "a taken file is deleted");
        assert!(take(&file, SERVER).unwrap().is_none(), "a missing file");
    }

    #[test]
    fn another_servers_or_versions_state_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("simul.sock"));
        let other = ServerId { pid: 43, ..SERVER };
        save(&file, &saved(other)).unwrap();
        assert!(take(&file, SERVER).unwrap().is_none());
        assert!(!file.exists());

        let mut newer = saved(SERVER);
        newer.version = VERSION + 1;
        save(&file, &newer).unwrap();
        assert!(take(&file, SERVER).unwrap().is_none());
        assert!(!file.exists());
    }

    #[test]
    fn a_corrupt_file_is_an_error_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("simul.sock"));
        std::fs::write(&file, "{not json").unwrap();
        let err = format!("{:#}", take(&file, SERVER).unwrap_err());
        assert!(err.contains(&file.display().to_string()), "{err}");
        assert!(!file.exists(), "a corrupt file is not read again");
    }

    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("simul.sock"));
        save(&file, &saved(SERVER)).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "records hold paths and session ids");
    }
}
