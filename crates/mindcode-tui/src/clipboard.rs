//! Puts text on the clipboard of the machine the user sits at.

use base64::Engine;
use std::{
    env,
    io::{self, Write},
    process::{Command, Stdio},
};

/// How the text left.
#[derive(Debug, PartialEq)]
pub(crate) enum Via {
    /// A clipboard command of this machine took it.
    System,
    /// The terminal was asked to take it; whether it did cannot be known.
    Terminal,
}

pub(crate) fn copy(text: &str) -> io::Result<Via> {
    // Over SSH the clipboard of this machine is not the one the user pastes from.
    let remote = ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .iter()
        .any(|name| env::var_os(name).is_some());
    if !remote && commands().iter().any(|command| pipe(command, text)) {
        return Ok(Via::System);
    }
    let mut out = io::stdout();
    out.write_all(osc52(text, env::var_os("TMUX").is_some()).as_bytes())?;
    out.flush()?;
    Ok(Via::Terminal)
}

fn commands() -> Vec<&'static [&'static str]> {
    let mut commands: Vec<&[&str]> = Vec::new();
    if cfg!(target_os = "macos") {
        commands.push(&["pbcopy"]);
    } else {
        if env::var_os("WAYLAND_DISPLAY").is_some() {
            commands.push(&["wl-copy"]);
        }
        if env::var_os("DISPLAY").is_some() {
            commands.push(&["xclip", "-selection", "clipboard"]);
            commands.push(&["xsel", "--clipboard", "--input"]);
        }
    }
    commands
}

fn pipe(command: &[&str], text: &str) -> bool {
    // The tools for X11 and Wayland stay behind to serve the selection; an
    // inherited terminal would let them write over the screen.
    let child = Command::new(command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

/// The OSC 52 request to set the clipboard. tmux passes it on to the terminal
/// only inside its passthrough envelope.
pub(crate) fn osc52(text: &str, tmux: bool) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    if tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    }
}
