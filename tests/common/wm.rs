//! A fake i3/sway IPC socket for the focus tests. It knows one focused container, answers
//! `get_tree` with it and `[con_id=N] focus` by moving the focus, as i3 does. Every message goes
//! into a log file that hooks can write to as well, so a test sees what came in which order.
//!
//! And a fake Hyprland control socket for the refit tests ([`FakeHyprland`]): one floating
//! window on one monitor, with the resize and move dispatchers carried out as Hyprland does.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use outlay::wm::Wm;

/// A container that no longer exists: focusing it fails, as for a closed window.
pub const GONE: u64 = 404;

pub struct FakeWm {
    dir: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    focused: Arc<Mutex<u64>>,
}

impl FakeWm {
    /// Listens in a fresh scratch directory, with `focused` holding the focus.
    pub fn start(name: &str, focused: u64) -> Self {
        let dir = std::env::temp_dir().join(format!("outlay-wm-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("ipc.sock");
        let log = dir.join("log");
        std::fs::write(&log, "").unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let focused = Arc::new(Mutex::new(focused));
        let (shared, path) = (Arc::clone(&focused), log.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                serve(stream, &shared, &path);
            }
        });
        FakeWm {
            dir,
            socket,
            log,
            focused,
        }
    }

    pub fn wm(&self) -> Wm {
        Wm::new(&self.socket)
    }

    /// The user (or a changed screen) puts the focus on `id`.
    pub fn set_focus(&self, id: u64) {
        *self.focused.lock().unwrap() = id;
    }

    /// Moves the focus to `id` when called, as a changed screen can: the backend calls it on
    /// every apply.
    pub fn mover(&self, id: u64) -> impl Fn() + Send + 'static {
        let focused = Arc::clone(&self.focused);
        move || *focused.lock().unwrap() = id
    }

    pub fn focused(&self) -> u64 {
        *self.focused.lock().unwrap()
    }

    /// `get_tree`, or the command text, per message; `hook` where the hook below ran.
    pub fn log(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// A `post_apply` hook that writes `hook` into the log.
    pub fn hook(&self) -> String {
        format!("echo hook >> '{}'", self.log.display())
    }
}

impl Drop for FakeWm {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Answers messages on one connection until the client closes it.
fn serve(mut stream: UnixStream, focused: &Mutex<u64>, log: &PathBuf) {
    loop {
        let mut header = [0; 14];
        if stream.read_exact(&mut header).is_err() {
            return;
        }
        assert_eq!(&header[..6], b"i3-ipc");
        let word = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap());
        let (length, kind) = (word(6) as usize, word(10));
        let mut payload = vec![0; length];
        stream.read_exact(&mut payload).unwrap();
        let payload = String::from_utf8(payload).unwrap();
        let reply = match kind {
            4 => {
                append(log, "get_tree");
                let id = *focused.lock().unwrap();
                format!(
                    r#"{{"id": 1, "focused": false, "nodes": [{{"id": 2, "focused": false,
                    "nodes": [], "floating_nodes": [{{"id": {id}, "focused": true}}]}}]}}"#
                )
            }
            0 => {
                append(log, &payload);
                let id = payload
                    .strip_prefix("[con_id=")
                    .and_then(|rest| rest.strip_suffix("] focus"))
                    .and_then(|id| id.parse::<u64>().ok());
                match id {
                    Some(id) if id != GONE => {
                        *focused.lock().unwrap() = id;
                        r#"[{"success": true}]"#.to_owned()
                    }
                    _ => r#"[{"success": false, "error": "No matching node."}]"#.to_owned(),
                }
            }
            other => panic!("unexpected message type {other}"),
        };
        let mut message = b"i3-ipc".to_vec();
        message.extend_from_slice(&u32::try_from(reply.len()).unwrap().to_ne_bytes());
        message.extend_from_slice(&kind.to_ne_bytes());
        message.extend_from_slice(reply.as_bytes());
        stream.write_all(&message).unwrap();
    }
}

fn append(log: &PathBuf, line: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(log).unwrap();
    writeln!(file, "{line}").unwrap();
}

/// The address of the fake Hyprland's only window.
pub const WINDOW: &str = "0x5a";

struct Hypr {
    /// The window: x, y, width, height.
    window: [i32; 4],
    floating: bool,
    /// Whether the window still exists.
    open: bool,
    /// The monitor's transform: 1 upright (a 1920x1080 mode is 1080 wide), 0 lying down.
    transform: i64,
    log: Vec<String>,
}

/// A fake Hyprland control socket. Its monitor is a 1920x1080 mode at 1920,0, turned upright,
/// and its window is the displays popup of the maintainer's desk: 85% of the screen, centred
/// above a 34 px bar.
pub struct FakeHyprland {
    dir: PathBuf,
    socket: PathBuf,
    state: Arc<Mutex<Hypr>>,
}

impl FakeHyprland {
    pub fn start(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("outlay-hypr-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(".socket.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(Hypr {
            window: [2001, 127, 918, 1632],
            floating: true,
            open: true,
            transform: 1,
            log: Vec::new(),
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                answer(stream, &shared);
            }
        });
        FakeHyprland { dir, socket, state }
    }

    pub fn wm(&self) -> Wm {
        Wm::hyprland(&self.socket)
    }

    /// Turns the monitor when called, upright to lying down and back: the backend calls it on
    /// every apply, the revert's too.
    pub fn turner(&self) -> impl Fn() + Send + 'static {
        let state = Arc::clone(&self.state);
        move || {
            let mut hypr = state.lock().unwrap();
            hypr.transform = 1 - hypr.transform;
        }
    }

    /// The window: x, y, width, height.
    pub fn window(&self) -> [i32; 4] {
        self.state.lock().unwrap().window
    }

    /// The user moves and resizes the window.
    pub fn set_window(&self, window: [i32; 4]) {
        self.state.lock().unwrap().window = window;
    }

    /// The window is tiled from now on.
    pub fn tile(&self) {
        self.state.lock().unwrap().floating = false;
    }

    /// The window is closed.
    pub fn close(&self) {
        self.state.lock().unwrap().open = false;
    }

    /// One line per request: the command, or `resize W H` and `move X Y` for the dispatchers.
    pub fn log(&self) -> Vec<String> {
        self.state.lock().unwrap().log.clone()
    }
}

impl Drop for FakeHyprland {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Answers the one request of a connection and hangs up, as Hyprland does.
fn answer(mut stream: UnixStream, state: &Mutex<Hypr>) {
    let mut buffer = [0; 4096];
    let Ok(n) = stream.read(&mut buffer) else {
        return;
    };
    let request = String::from_utf8_lossy(&buffer[..n]).into_owned();
    let mut hypr = state.lock().unwrap();
    let window = |hypr: &Hypr| {
        let [x, y, w, h] = hypr.window;
        format!(
            r#"{{"address": "{WINDOW}", "at": [{x}, {y}], "size": [{w}, {h}],
            "floating": {}, "fullscreen": 0, "monitor": 1, "class": "tui-displays"}}"#,
            hypr.floating
        )
    };
    let reply = match request.as_str() {
        "j/activewindow" => {
            hypr.log.push("activewindow".to_owned());
            if hypr.open {
                window(&hypr)
            } else {
                "{}".to_owned()
            }
        }
        "j/clients" => {
            hypr.log.push("clients".to_owned());
            if hypr.open {
                format!("[{}]", window(&hypr))
            } else {
                "[]".to_owned()
            }
        }
        "j/monitors" => {
            hypr.log.push("monitors".to_owned());
            format!(
                r#"[{{"id": 0, "x": 0, "y": 0, "width": 1920, "height": 1080, "scale": 1.0,
                "transform": 0}}, {{"id": 1, "x": 1920, "y": 0, "width": 1920, "height": 1080,
                "scale": 1.00, "transform": {}}}]"#,
                hypr.transform
            )
        }
        other => match dispatcher(other) {
            Some((what, a, b, address)) => {
                hypr.log.push(format!("{what} {a} {b}"));
                // A window that does not exist: nothing happens, and the answer is still `ok`.
                if address == WINDOW && hypr.open {
                    match what {
                        "resize" => (hypr.window[2], hypr.window[3]) = (a, b),
                        _ => (hypr.window[0], hypr.window[1]) = (a, b),
                    }
                }
                "ok".to_owned()
            }
            None => {
                hypr.log.push(other.to_owned());
                "unknown request".to_owned()
            }
        },
    };
    let _ = stream.write_all(reply.as_bytes());
}

/// `/dispatch hl.dsp.window.resize({ x = 1, y = 2, window = "address:0x5a" })`, or `move`:
/// the dispatcher, its two numbers and the window's address.
fn dispatcher(request: &str) -> Option<(&'static str, i32, i32, &str)> {
    let rest = request.strip_prefix("/dispatch hl.dsp.window.")?;
    let (what, rest) = [("resize", "resize"), ("move", "move")]
        .into_iter()
        .find_map(|(name, what)| Some((what, rest.strip_prefix(name)?)))?;
    let rest = rest.strip_prefix("({ x = ")?;
    let (x, rest) = rest.split_once(", y = ")?;
    let (y, rest) = rest.split_once(", window = \"address:")?;
    let address = rest.strip_suffix("\" })")?;
    Some((what, x.parse().ok()?, y.parse().ok()?, address))
}
