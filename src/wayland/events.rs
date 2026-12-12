//! Hyprland's event socket (`.socket2.sock`), so `outlay watch` reads the displays when they
//! change and applies its layout again after Hyprland reloads its config.

use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

/// What woke a wait on Hyprland's events, from the least to the most urgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Wake {
    /// No event before the timeout, or a signal.
    Timeout,
    /// A monitor came or went.
    Displays,
    /// Hyprland reloaded its config, which drops the layout outlay applied.
    Reloaded,
}

/// What one event line means for `outlay watch`; `None` for events it ignores.
pub fn wake(line: &str) -> Option<Wake> {
    match line.split_once(">>")?.0 {
        "configreloaded" => Some(Wake::Reloaded),
        "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" => {
            Some(Wake::Displays)
        }
        _ => None,
    }
}

/// Hyprland's event socket, when `$HYPRLAND_INSTANCE_SIGNATURE` names the compositor behind
/// `$WAYLAND_DISPLAY`.
pub fn socket(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    crate::wm::hyprland_instance(env).map(|dir| dir.join(".socket2.sock"))
}

/// A connection to Hyprland's event socket.
pub struct Events {
    stream: UnixStream,
    /// The start of a line whose end has not come yet.
    pending: Vec<u8>,
}

impl Events {
    pub fn listen(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .with_context(|| format!("cannot connect to {}", socket.display()))?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            pending: Vec::new(),
        })
    }

    /// Waits up to `timeout` and takes every event that came. `Reloaded` wins over `Displays`.
    /// Events outlay ignores do not end the wait. A closed socket is an error.
    pub fn wait(&mut self, timeout: Duration) -> Result<Wake> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))
                .context("timeout too long")?;
            let ready = poll(&mut [PollFd::new(&self.stream, PollFlags::IN)], Some(&left));
            match ready {
                Ok(0) | Err(Errno::INTR) => return Ok(Wake::Timeout),
                Ok(_) => match self.take()? {
                    Wake::Timeout => {}
                    wake => return Ok(wake),
                },
                Err(err) => return Err(err).context("cannot wait for Hyprland's events"),
            }
        }
    }

    /// Reads what is there and maps the complete lines. The events read before the socket
    /// closed count; the next call reports the close.
    fn take(&mut self) -> Result<Wake> {
        let mut chunk = [0; 4096];
        let closed = loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => break true,
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break false,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err).context("cannot read Hyprland's events"),
            }
        };
        let end = self
            .pending
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |at| at + 1);
        let lines: Vec<u8> = self.pending.drain(..end).collect();
        let woken = String::from_utf8_lossy(&lines)
            .lines()
            .filter_map(wake)
            .fold(Wake::Timeout, Ord::max);
        match (woken, closed) {
            (Wake::Timeout, true) => bail!("Hyprland closed its event socket"),
            (woken, _) => Ok(woken),
        }
    }
}
