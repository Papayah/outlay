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
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::backend::Backend;
use crate::files::write_atomic;
use crate::model::Snapshot;

/// How often [`settle`] reads the displays back.
const SETTLE_STEP: Duration = Duration::from_millis(100);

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

/// Puts kanshi's config back as it was (`old`, the bytes from before outlay wrote it) and has
/// kanshi read it again. A failed reload is an error, but the file is back by then.
pub fn put_back(ctl: &dyn KanshiCtl, file: &Path, old: &str) -> Result<()> {
    write_atomic(file, old, 0o644)
        .with_context(|| format!("could not put {} back", file.display()))?;
    ctl.reload()
        .with_context(|| format!("{} is back, but kanshi did not reload it", file.display()))
}

/// Reads the displays back until `done` holds for them or `timeout` has passed, every 100 ms: a
/// compositor may report a layout kanshi asked for a moment after kanshi said it took. Returns
/// the last state read and whether `done` held for it. A zero timeout reads once.
pub fn settle(
    backend: &dyn Backend,
    timeout: Duration,
    done: &dyn Fn(&Snapshot) -> bool,
) -> Result<(Snapshot, bool)> {
    let start = Instant::now();
    loop {
        let snapshot = backend.requery()?;
        if done(&snapshot) {
            return Ok((snapshot, true));
        }
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok((snapshot, false));
        }
        std::thread::sleep(left.min(SETTLE_STEP));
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

        // A socket file that nobody listens on any more. A test that forks a child while the
        // listener is open hands the child a copy until its exec closes it, and meanwhile a
        // connect goes through; so try for a while.
        let path = dir.join("stale");
        drop(UnixListener::bind(&path).unwrap());
        let kanshi = KanshiSocket::new(path);
        let mut last = None;
        for _ in 0..50 {
            match kanshi.reload() {
                Err(CtlError::NotRunning) => return,
                other => last = Some(other),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("a stale socket is not running: {last:?}");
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

    /// A kanshi that notes what its config file held at each reload.
    #[derive(Debug)]
    struct Recorder {
        file: PathBuf,
        seen: std::sync::Mutex<Vec<String>>,
    }

    impl KanshiCtl for Recorder {
        fn status(&self) -> Result<Status, CtlError> {
            Ok(Status::default())
        }

        fn reload(&self) -> Result<(), CtlError> {
            let text = std::fs::read_to_string(&self.file)?;
            self.seen.lock().unwrap().push(text);
            Ok(())
        }
    }

    #[test]
    fn put_back_writes_then_reloads() {
        let dir = scratch("put-back");
        let file = dir.join("config");
        std::fs::write(&file, "profile new {\n\toutput DP-1 disable\n}\n").unwrap();
        let kanshi = Recorder {
            file: file.clone(),
            seen: Default::default(),
        };
        let old = "profile old {\n\toutput DP-1 enable\n}\n";
        put_back(&kanshi, &file, old).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
        assert_eq!(
            *kanshi.seen.lock().unwrap(),
            [old],
            "reloaded once, after the write"
        );

        // A kanshi that does not run: the file is back all the same.
        std::fs::write(&file, "changed").unwrap();
        let gone = KanshiSocket::new(dir.join("no-socket"));
        let err = put_back(&gone, &file, old).unwrap_err();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
        assert!(
            format!("{err:#}").ends_with("did not reload it: kanshi is not running"),
            "{err:#}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A backend that counts its reads and never settles.
    struct Counting {
        inner: crate::backend::FixtureBackend,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl Backend for Counting {
        fn query(&self) -> Result<Snapshot> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.query()
        }

        fn apply(&self, plan: &crate::backend::Plan) -> Result<crate::backend::ApplyOutcome> {
            self.inner.apply(plan)
        }

        fn dump(&self) -> Result<String> {
            self.inner.dump()
        }
    }

    #[test]
    fn settle_reads_once_with_a_zero_timeout() {
        let backend = Counting {
            inner: crate::backend::FixtureBackend::demo_wayland(),
            reads: Default::default(),
        };
        let reads = || backend.reads.load(std::sync::atomic::Ordering::SeqCst);
        let (snapshot, done) = settle(&backend, Duration::ZERO, &|_| false).unwrap();
        assert!(!done);
        assert_eq!(reads(), 1);
        assert_eq!(snapshot, backend.inner.query().unwrap());

        let (_, done) = settle(&backend, Duration::from_secs(5), &|_| true).unwrap();
        assert!(done, "settled at the first read");
        assert_eq!(reads(), 2);

        let (_, done) = settle(&backend, Duration::from_millis(250), &|_| false).unwrap();
        assert!(!done);
        assert!((3..=6).contains(&(reads() - 2)), "{} reads", reads() - 2);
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
