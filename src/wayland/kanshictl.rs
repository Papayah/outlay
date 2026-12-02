//! kanshi's control socket: which profile kanshi has applied, and asking it to read its config
//! again and apply the first profile that fits. This is what `kanshictl status` and
//! `kanshictl reload` do; outlay speaks the protocol itself rather than running them.
//!
//! The protocol is varlink (`fr.emersion.kanshi.varlink` in kanshi 1.9.0): one JSON object per
//! message, each ending in a NUL byte, over `$XDG_RUNTIME_DIR/fr.emersion.kanshi.$WAYLAND_DISPLAY`
//! (`ipc-addr.c`).

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

/// How long kanshi may take to say which profile it applied: it answers at once.
const STATUS_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a reload may take: kanshi answers only once the compositor has said whether the
/// profile took (`ipc.c`), and a compositor may take a while to set up a display.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(5);

/// Which profile kanshi has applied, and which one it is applying now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub current: Option<String>,
    pub pending: Option<String>,
}

/// Why kanshi did not answer as asked.
#[derive(Debug)]
pub enum CtlError {
    /// Nothing listens on the socket: kanshi does not run (or runs for another display).
    NotRunning,
    /// kanshi answered with an error, such as `fr.emersion.kanshi.ProfileNotMatched`.
    Refused(String),
    /// The socket broke, kanshi took too long, or its answer made no sense.
    Io(io::Error),
}

impl fmt::Display for CtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => write!(f, "kanshi is not running"),
            Self::Refused(name) => {
                let short = name.rsplit('.').next().unwrap_or(name);
                write!(f, "kanshi refused: {short}")
            }
            Self::Io(err) => write!(f, "could not talk to kanshi: {err}"),
        }
    }
}

impl std::error::Error for CtlError {}

impl From<io::Error> for CtlError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// What outlay asks kanshi. A trait, so tests run the session with a fake kanshi.
pub trait KanshiCtl: fmt::Debug + Send + Sync {
    /// Which profile kanshi has applied.
    fn status(&self) -> Result<Status, CtlError>;
    /// Reads the config again and applies the first profile that fits; returns once the
    /// compositor has taken it.
    fn reload(&self) -> Result<(), CtlError>;
}

/// kanshi's control socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KanshiSocket {
    path: PathBuf,
}

impl KanshiSocket {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The socket of the kanshi that runs for this Wayland display, if `XDG_RUNTIME_DIR` and
    /// `WAYLAND_DISPLAY` are both set. Whether kanshi listens there shows when outlay asks.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let var = |name: &str| env(name).filter(|v| !v.is_empty());
        let runtime = var("XDG_RUNTIME_DIR")?;
        let display = var("WAYLAND_DISPLAY")?;
        Some(Self::new(
            Path::new(&runtime).join(format!("fr.emersion.kanshi.{display}")),
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Calls `method` on a fresh connection and returns the reply's parameters.
    fn call(&self, method: &str, timeout: Duration) -> Result<Value, CtlError> {
        let mut stream = UnixStream::connect(&self.path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => CtlError::NotRunning,
            _ => CtlError::Io(err),
        })?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut request = serde_json::to_vec(
            &json!({"method": format!("fr.emersion.kanshi.{method}"), "parameters": {}}),
        )
        .map_err(io::Error::other)?;
        request.push(0);
        stream.write_all(&request)?;
        let reply = read_message(&mut stream)?;
        let reply: Value = serde_json::from_slice(&reply).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("kanshi's answer is not JSON: {err}"),
            )
        })?;
        if let Some(error) = reply.get("error") {
            let name = error.as_str().unwrap_or("an unnamed error").to_owned();
            return Err(CtlError::Refused(name));
        }
        Ok(reply.get("parameters").cloned().unwrap_or(Value::Null))
    }
}

impl KanshiCtl for KanshiSocket {
    fn status(&self) -> Result<Status, CtlError> {
        let parameters = self.call("Status", STATUS_TIMEOUT)?;
        // A profile kanshi has not got is `null`, or left out.
        let name = |key: &str| {
            parameters
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Ok(Status {
            current: name("current_profile"),
            pending: name("pending_profile"),
        })
    }

    fn reload(&self) -> Result<(), CtlError> {
        self.call("Reload", RELOAD_TIMEOUT).map(drop)
    }
}

/// Reads one message: everything up to the NUL byte that ends it.
fn read_message(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut message = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "kanshi hung up before it answered",
            ));
        }
        if let Some(end) = chunk[..n].iter().position(|&b| b == 0) {
            message.extend_from_slice(&chunk[..end]);
            return Ok(message);
        }
        message.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    /// A socket in a fresh scratch directory that answers each connection with `reply` (a NUL
    /// is added), and sends what it was asked on the channel.
    fn serve(name: &str, replies: Vec<&'static str>) -> (KanshiSocket, mpsc::Receiver<String>) {
        let dir = scratch(name);
        let path = dir.join("fr.emersion.kanshi.wayland-1");
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (stream, reply) in listener.incoming().zip(replies) {
                let Ok(mut stream) = stream else { break };
                let request = read_message(&mut stream).unwrap();
                // A test may not listen.
                let _ = tx.send(String::from_utf8(request).unwrap());
                let mut bytes = reply.as_bytes().to_vec();
                bytes.push(0);
                stream.write_all(&bytes).unwrap();
            }
        });
        (KanshiSocket::new(path), rx)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("outlay-kanshictl-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn status_reads_the_current_profile() {
        let (kanshi, asked) = serve(
            "status",
            vec![r#"{"parameters":{"current_profile":"aoc-hp-home","pending_profile":"desk"}}"#],
        );
        assert_eq!(
            kanshi.status().unwrap(),
            Status {
                current: Some("aoc-hp-home".to_owned()),
                pending: Some("desk".to_owned()),
            }
        );
        let request: Value = serde_json::from_str(&asked.recv().unwrap()).unwrap();
        assert_eq!(
            request,
            json!({"method": "fr.emersion.kanshi.Status", "parameters": {}})
        );
    }

    #[test]
    fn a_null_profile_is_none() {
        let (kanshi, _) = serve(
            "null",
            vec![
                r#"{"parameters":{"current_profile":null,"pending_profile":null}}"#,
                r#"{"parameters":{}}"#,
            ],
        );
        assert_eq!(kanshi.status().unwrap(), Status::default());
        assert_eq!(kanshi.status().unwrap(), Status::default(), "left out");
    }

    #[test]
    fn a_refused_reload_names_the_error() {
        let (kanshi, asked) = serve(
            "refused",
            vec![
                r#"{"parameters":{}}"#,
                r#"{"error":"fr.emersion.kanshi.ProfileNotMatched","parameters":{}}"#,
            ],
        );
        kanshi.reload().unwrap();
        let err = kanshi.reload().unwrap_err();
        assert!(
            matches!(&err, CtlError::Refused(name) if name == "fr.emersion.kanshi.ProfileNotMatched"),
            "{err:?}"
        );
        assert_eq!(err.to_string(), "kanshi refused: ProfileNotMatched");
        assert!(asked.recv().unwrap().contains("fr.emersion.kanshi.Reload"));
    }

    #[test]
    fn no_socket_is_not_running() {
        let dir = scratch("none");
        let kanshi = KanshiSocket::new(dir.join("fr.emersion.kanshi.wayland-1"));
        assert!(matches!(kanshi.status(), Err(CtlError::NotRunning)));

        // A socket file that nobody listens on any more.
        let path = dir.join("stale");
        drop(UnixListener::bind(&path).unwrap());
        let kanshi = KanshiSocket::new(path);
        assert!(matches!(kanshi.reload(), Err(CtlError::NotRunning)));
    }

    #[test]
    fn a_silent_kanshi_times_out() {
        let dir = scratch("silent");
        let path = dir.join("sock");
        let listener = UnixListener::bind(&path).unwrap();
        let kanshi = KanshiSocket::new(path);
        // Connected (the backlog takes it), but nothing ever answers.
        let err = kanshi.status().unwrap_err();
        drop(listener);
        assert!(matches!(err, CtlError::Io(_)), "{err:?}");
    }

    #[test]
    fn from_env_needs_both_variables() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(
            KanshiSocket::from_env(&env(&[
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ])),
            Some(KanshiSocket::new(
                "/run/user/1000/fr.emersion.kanshi.wayland-1"
            ))
        );
        assert_eq!(
            KanshiSocket::from_env(&env(&[("XDG_RUNTIME_DIR", "/run/user/1000")])),
            None
        );
        assert_eq!(
            KanshiSocket::from_env(&env(&[("WAYLAND_DISPLAY", "wayland-1")])),
            None
        );
        assert_eq!(
            KanshiSocket::from_env(&env(&[
                ("XDG_RUNTIME_DIR", ""),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ])),
            None,
            "an empty variable is not set"
        );
    }
}
