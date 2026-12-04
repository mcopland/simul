use std::path::Path;

use anyhow::Result;

use crate::client;
use crate::paths;
use crate::protocol::{Request, Status};
use crate::target;
use crate::tmux::Tmux;

/// Prints the last `lines` lines of `spec`'s pane, scrollback included.
pub fn run(spec: &str, lines: usize, tmux_socket: Option<&Path>) -> Result<()> {
    let status: Status = client::request(&paths::client_socket(tmux_socket)?, &Request::List)?;
    let pane = target::resolve(&status, spec)?;
    let tmux = Tmux::new(paths::client_tmux_socket(tmux_socket)?);
    let start = format!("-{lines}");
    let text = tmux.run(&["capture-pane", "-p", "-J", "-t", &pane, "-S", &start])?;
    print!("{}", last_lines(&text, lines));
    Ok(())
}

/// The last `n` lines of a capture, without trailing spaces or the blank rows below the
/// cursor.
pub fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |i| i + 1);
    let start = end.saturating_sub(n);
    lines[start..end].iter().map(|l| format!("{l}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_lines_without_trailing_blanks() {
        let capture = "one  \ntwo\n\nthree \n\n\n   \n";
        assert_eq!(last_lines(capture, 2), "\nthree\n");
        assert_eq!(last_lines(capture, 10), "one\ntwo\n\nthree\n");
        assert_eq!(last_lines("\n\n", 5), "");
        assert_eq!(last_lines(capture, 0), "");
    }
}
