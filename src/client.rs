use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;

use crate::protocol::{Request, Status};

pub fn connect(socket: &Path) -> Result<UnixStream> {
    UnixStream::connect(socket).with_context(|| {
        format!(
            "failed to connect to the simul daemon at {} (is it running? try `simul doctor`)",
            socket.display()
        )
    })
}

fn send(stream: &mut UnixStream, req: &Request) -> Result<()> {
    let mut line = serde_json::to_string(req).context("failed to encode request")?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .context("failed to send request to the simul daemon")
}

fn read_line<T: DeserializeOwned>(reader: &mut impl BufRead) -> Result<T> {
    let mut line = String::new();
    if reader
        .read_line(&mut line)
        .context("failed to read reply from the simul daemon")?
        == 0
    {
        bail!("the simul daemon closed the connection without replying");
    }
    serde_json::from_str(&line).with_context(|| format!("failed to decode daemon reply: {line}"))
}

pub fn request<T: DeserializeOwned>(socket: &Path, req: &Request) -> Result<T> {
    let mut stream = connect(socket)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .context("failed to set socket timeout")?;
    send(&mut stream, req)?;
    read_line(&mut BufReader::new(stream))
}

/// Streams a `Status` per daemon change, starting with the current one.
pub fn subscribe(socket: &Path) -> Result<impl Iterator<Item = Result<Status>>> {
    let mut stream = connect(socket)?;
    send(&mut stream, &Request::Subscribe)?;
    let mut reader = BufReader::new(stream);
    Ok(std::iter::from_fn(move || Some(read_line(&mut reader))))
}

/// How long a subscription keeps trying to reconnect after the daemon goes away, which
/// covers a daemon replacing itself on update.
const RECONNECT_FOR: Duration = Duration::from_secs(5);

/// A `Subscribe` stream for clients that wait with a deadline, such as `wait` and `send`.
pub struct Subscription {
    socket: PathBuf,
    reader: BufReader<UnixStream>,
    /// Bytes of a line not yet complete when a read timed out.
    pending: Vec<u8>,
    reconnect_for: Duration,
    /// Set when a reconnect replaced the stream; see `take_reconnected`.
    reconnected: bool,
}

impl Subscription {
    pub fn open(socket: &Path) -> Result<Subscription> {
        Ok(Subscription {
            socket: socket.to_path_buf(),
            reader: BufReader::new(subscribe_stream(socket)?),
            pending: Vec::new(),
            reconnect_for: RECONNECT_FOR,
            reconnected: false,
        })
    }

    /// The next `Status`, or `None` if `deadline` passes first. A new connection after the
    /// daemon restarts starts with a fresh snapshot, so callers see no gap in state.
    pub fn next(&mut self, deadline: Option<Instant>) -> Result<Option<Status>> {
        loop {
            let timeout = match deadline {
                Some(d) => match d.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => Some(left),
                    _ => return Ok(None),
                },
                None => None,
            };
            match self.reader.get_ref().set_read_timeout(timeout) {
                Ok(()) => {}
                // macOS refuses timeouts once the peer has closed; reads then never block,
                // and the data still buffered must be read before reconnecting.
                Err(e) if e.kind() == ErrorKind::InvalidInput => {}
                Err(e) => return Err(e).context("failed to set socket timeout"),
            }
            match self.reader.read_until(b'\n', &mut self.pending) {
                Ok(0) => self.reconnect("the daemon closed the connection".into())?,
                Ok(_) if self.pending.ends_with(b"\n") => {
                    let line = std::mem::take(&mut self.pending);
                    let status = serde_json::from_slice(&line).with_context(|| {
                        format!(
                            "failed to decode daemon status: {}",
                            String::from_utf8_lossy(&line)
                        )
                    })?;
                    return Ok(Some(status));
                }
                // A partial line at EOF: the daemon died mid-write.
                Ok(_) => self.reconnect("the daemon closed the connection mid-line".into())?,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => self.reconnect(format!("failed to read from the daemon: {e}"))?,
            }
        }
    }

    /// Whether a reconnect happened since the last call. A daemon that restarted after a crash
    /// saved no states, so it may list an agent only after the agent's next hook.
    pub fn take_reconnected(&mut self) -> bool {
        std::mem::take(&mut self.reconnected)
    }

    fn reconnect(&mut self, cause: String) -> Result<()> {
        self.pending.clear();
        self.reconnected = true;
        let end = Instant::now() + self.reconnect_for;
        loop {
            match subscribe_stream(&self.socket) {
                Ok(stream) => {
                    self.reader = BufReader::new(stream);
                    return Ok(());
                }
                Err(e) if Instant::now() >= end => {
                    return Err(e.context(format!(
                        "lost the simul daemon ({cause}) and could not reconnect within {:?}",
                        self.reconnect_for
                    )));
                }
                // Expected while a replacing daemon starts; the last error is reported above.
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

fn subscribe_stream(socket: &Path) -> Result<UnixStream> {
    let mut stream = connect(socket)?;
    send(&mut stream, &Request::Subscribe)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn status_line(now_ms: u64) -> String {
        format!(r#"{{"now_ms":{now_ms},"sidebar":false,"panes":[]}}"#)
    }

    fn accept_subscribe(listener: &UnixListener) -> UnixStream {
        let (stream, _) = listener.accept().unwrap();
        let mut req = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut req)
            .unwrap();
        assert!(req.contains("subscribe"), "{req}");
        stream
    }

    #[test]
    fn subscription_times_out_keeps_partial_lines_and_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let mut first = accept_subscribe(&listener);
            first.write_all(status_line(1).as_bytes()).unwrap();
            first.write_all(b"\n").unwrap();
            // Half a line, then the rest after the client's deadline passed once.
            let line = status_line(2);
            let (head, tail) = line.split_at(10);
            first.write_all(head.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(150));
            first.write_all(tail.as_bytes()).unwrap();
            first.write_all(b"\n").unwrap();
            drop(first);
            // The client reconnects and gets a fresh snapshot.
            let mut second = accept_subscribe(&listener);
            second.write_all(status_line(3).as_bytes()).unwrap();
            second.write_all(b"\n").unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        let mut sub = Subscription::open(&sock).unwrap();
        let soon = || Some(Instant::now() + Duration::from_millis(50));
        assert_eq!(sub.next(None).unwrap().unwrap().now_ms, 1);
        assert!(sub.next(soon()).unwrap().is_none());
        assert_eq!(sub.next(None).unwrap().unwrap().now_ms, 2);
        assert!(!sub.take_reconnected());
        assert_eq!(sub.next(None).unwrap().unwrap().now_ms, 3);
        assert!(sub.take_reconnected());
        assert!(!sub.take_reconnected());
        server.join().unwrap();
    }

    #[test]
    fn subscription_fails_when_the_daemon_stays_gone() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            drop(accept_subscribe(&listener));
            drop(listener);
        });
        let mut sub = Subscription::open(&sock).unwrap();
        sub.reconnect_for = Duration::from_millis(200);
        server.join().unwrap();
        std::fs::remove_file(&sock).unwrap();
        let err = format!("{:#}", sub.next(None).unwrap_err());
        assert!(err.contains("could not reconnect"), "{err}");
        assert!(err.contains("closed the connection"), "{err}");
        assert!(err.contains("s.sock"), "{err}");
    }
}
