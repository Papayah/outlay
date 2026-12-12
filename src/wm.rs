//! The window manager around the editor, in two respects.
//!
//! The keyboard focus, through the IPC protocol that i3 and sway share: what has it, and giving
//! it back. A change to the screens can move the focus (i3 and sway move the workspaces of an
//! output that goes off, and the window that ends up under the pointer takes it), so the session
//! puts it back after every change it makes. Then the answer to "Keep this layout?" lands in
//! outlay.
//!
//! The place of the editor's own window, through Hyprland's control socket. A floating window
//! keeps its size in pixels when its screen is turned or gets another mode: a popup that took
//! 85% of an upright screen is taller than the same screen lying down. So the session notes
//! where the window is before a change ([`Wm::placed`]) and afterwards gives it the same share
//! of its screen again ([`Wm::refit`]). Tiled windows are the window manager's own business.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::model::geometry::Rect;

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const GET_TREE: u32 = 4;
/// How long the window manager may take to answer. It answers at once; a stuck one must not
/// hold up the apply.
const TIMEOUT: Duration = Duration::from_millis(500);

/// What has the keyboard focus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Focus {
    /// A window, by its container id.
    Container(u64),
    /// A workspace with no window, by its name: sway's criteria do not match workspaces.
    Workspace(String),
}

impl Focus {
    /// The command that gives the focus back.
    fn command(&self) -> String {
        match self {
            Focus::Container(id) => format!("[con_id={id}] focus"),
            // A plain `workspace` command on the focused workspace would go back to the
            // previous one with workspace_auto_back_and_forth.
            Focus::Workspace(name) => format!(
                "workspace --no-auto-back-and-forth \"{}\"",
                name.replace('\\', "\\\\").replace('"', "\\\"")
            ),
        }
    }
}

/// Which protocol a socket speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// i3 and sway: the keyboard focus.
    I3,
    /// Hyprland: the place of the editor's window.
    Hyprland,
}

/// A window manager's IPC socket: i3's or sway's, or Hyprland's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wm {
    socket: PathBuf,
    kind: Kind,
}

/// A floating window before a change to the screens: where it is, and the screen it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// The window as Hyprland names it: `0x…`.
    address: String,
    rect: Rect,
    screen: Rect,
}

impl Wm {
    /// An i3 or sway socket.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            kind: Kind::I3,
        }
    }

    /// Hyprland's control socket (`.socket.sock`).
    pub fn hyprland(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            kind: Kind::Hyprland,
        }
    }

    /// The window manager the environment names: `$SWAYSOCK`, else `$I3SOCK`. sway sets both;
    /// a `SWAYSOCK` that points at another sway (the headless one of the tests) wins over the
    /// `I3SOCK` of the session around it. Without either, the Hyprland that
    /// `$HYPRLAND_INSTANCE_SIGNATURE` names, if it is the compositor behind `$WAYLAND_DISPLAY`.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        ["SWAYSOCK", "I3SOCK"]
            .into_iter()
            .find_map(|name| env(name).filter(|v| !v.is_empty()))
            .map(Self::new)
            .or_else(|| hyprland_instance(env).map(|dir| Self::hyprland(dir.join(".socket.sock"))))
    }

    /// What has the keyboard focus: a window, or a workspace with none. Only i3 and sway say.
    pub fn focused(&self) -> Result<Focus> {
        if self.kind != Kind::I3 {
            bail!("the keyboard focus is only known on i3 and sway");
        }
        let tree: Value = serde_json::from_slice(&self.request(GET_TREE, "")?)
            .context("the window manager's tree is not JSON")?;
        find_focused(&tree).context("nothing has the focus")
    }

    /// Gives the keyboard focus back. A window on a workspace that is not on any screen brings
    /// its workspace up.
    pub fn focus(&self, focus: &Focus) -> Result<()> {
        if self.kind != Kind::I3 {
            bail!("the keyboard focus is only given back on i3 and sway");
        }
        let reply: Value = serde_json::from_slice(&self.request(RUN_COMMAND, &focus.command())?)
            .context("the window manager's answer is not JSON")?;
        // One result per command: [{"success": false, "error": "…"}] when it failed.
        match reply.get(0) {
            Some(result) if result["success"] == true => Ok(()),
            Some(result) => bail!(
                "{}",
                result["error"]
                    .as_str()
                    .unwrap_or("the focus command failed")
            ),
            None => bail!("the window manager did not answer the focus command"),
        }
    }

    /// Sends one message on a fresh connection and returns the payload of the reply. Nothing
    /// subscribes to events, so the next message is the reply.
    fn request(&self, kind: u32, payload: &str) -> Result<Vec<u8>> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("could not connect to {}", self.socket.display()))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.write_all(&encode(kind, payload.as_bytes())?)?;
        let mut header = [0; 14];
        stream.read_exact(&mut header)?;
        let (length, reply) = decode_header(&header)?;
        if reply != kind {
            bail!("the window manager answered message {kind} with message {reply}");
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body)?;
        Ok(body)
    }

    /// The window with the keyboard focus and the screen it is on, if it floats and does not
    /// fill the screen: the window an apply is asked in. `None` on i3 and sway, whose floating
    /// windows are left alone.
    pub fn placed(&self) -> Result<Option<Placed>> {
        if self.kind != Kind::Hyprland {
            return Ok(None);
        }
        let window = self.ask_json("j/activewindow")?;
        let Some((address, rect, monitor)) = floating(&window) else {
            return Ok(None);
        };
        let Some(screen) = screen(&self.ask_json("j/monitors")?, monitor) else {
            return Ok(None);
        };
        Ok(Some(Placed {
            address,
            rect,
            screen,
        }))
    }

    /// After the screens changed: gives the window the same share of its screen as before
    /// (see [`refit`]), on whichever screen it is now. A window that is gone, tiled or
    /// fullscreen by now is left alone.
    pub fn refit(&self, placed: &Placed) -> Result<()> {
        if self.kind != Kind::Hyprland {
            return Ok(());
        }
        let clients = self.ask_json("j/clients")?;
        let Some((_, now, monitor)) = clients
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["address"] == placed.address.as_str())
            .and_then(floating)
        else {
            return Ok(());
        };
        let Some(screen) = screen(&self.ask_json("j/monitors")?, monitor) else {
            return Ok(());
        };
        let want = refit(placed.rect, placed.screen, screen);
        // The size first: wherever Hyprland anchors the resize, the move puts the window right.
        if want.size() != now.size() {
            self.dispatch(&format!(
                "hl.dsp.window.resize({{ x = {}, y = {}, window = \"address:{}\" }})",
                want.w, want.h, placed.address
            ))?;
        }
        if want != now {
            self.dispatch(&format!(
                "hl.dsp.window.move({{ x = {}, y = {}, window = \"address:{}\" }})",
                want.x, want.y, placed.address
            ))?;
        }
        Ok(())
    }

    /// Runs one dispatcher. With a Lua config (Hyprland 0.57) `dispatch` evaluates
    /// `hl.dispatch(…)` and answers `ok`.
    fn dispatch(&self, dispatcher: &str) -> Result<()> {
        let reply = self.ask(&format!("/dispatch {dispatcher}"))?;
        if reply.trim() != "ok" {
            bail!("Hyprland answered: {}", reply.trim());
        }
        Ok(())
    }

    fn ask_json(&self, request: &str) -> Result<Value> {
        serde_json::from_str(&self.ask(request)?).context("Hyprland's answer is not JSON")
    }

    /// Sends one request to Hyprland on a fresh connection (`FLAGS/COMMAND`, `j` for JSON) and
    /// returns the reply: everything up to the hangup.
    fn ask(&self, request: &str) -> Result<String> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("could not connect to {}", self.socket.display()))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.write_all(request.as_bytes())?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply)
    }
}

/// The runtime directory of the Hyprland instance `$HYPRLAND_INSTANCE_SIGNATURE` names, when it
/// is the compositor behind `$WAYLAND_DISPLAY`: its `hyprland.lock` holds its pid and the name of
/// its Wayland socket. A session variable alone could send requests to the Hyprland around a
/// nested compositor.
pub(crate) fn hyprland_instance(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    let runtime = PathBuf::from(set("XDG_RUNTIME_DIR")?);
    let instance = runtime
        .join("hypr")
        .join(set("HYPRLAND_INSTANCE_SIGNATURE")?);
    let lock = std::fs::read_to_string(instance.join("hyprland.lock")).ok()?;
    let its_display = lock.lines().nth(1).filter(|name| !name.is_empty())?;
    // A relative `WAYLAND_DISPLAY` is a name in the runtime directory.
    let ours = runtime.join(set("WAYLAND_DISPLAY")?);
    (ours == runtime.join(its_display)).then_some(instance)
}

/// A window of Hyprland's `clients` or `activewindow`, if it floats and is not fullscreen: its
/// address, where it is, and the id of its monitor.
fn floating(window: &Value) -> Option<(String, Rect, i64)> {
    if window["floating"] != true || window["fullscreen"].as_i64().unwrap_or(0) != 0 {
        return None;
    }
    let address = window["address"].as_str()?;
    // The address goes into a dispatcher's text.
    let hex = address.strip_prefix("0x")?;
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let pair = |key: &str| {
        let number = |at: usize| window[key][at].as_i64().and_then(|n| i32::try_from(n).ok());
        Some((number(0)?, number(1)?))
    };
    let ((x, y), (w, h)) = (pair("at")?, pair("size")?);
    Some((
        address.to_owned(),
        Rect::new(x, y, w, h),
        window["monitor"].as_i64()?,
    ))
}

/// The monitor `id` of Hyprland's `monitors` as the windows see it: turned and scaled.
fn screen(monitors: &Value, id: i64) -> Option<Rect> {
    let monitor = monitors.as_array()?.iter().find(|m| m["id"] == id)?;
    let int = |key: &str| monitor[key].as_i64().and_then(|n| i32::try_from(n).ok());
    let (mut w, mut h) = (f64::from(int("width")?), f64::from(int("height")?));
    if monitor["transform"].as_i64().unwrap_or(0) % 2 == 1 {
        (w, h) = (h, w);
    }
    let scale = monitor["scale"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(1.0);
    Some(Rect::new(
        int("x")?,
        int("y")?,
        (w / scale).round() as i32,
        (h / scale).round() as i32,
    ))
}

/// Where a window that was at `rect` on the screen `was` belongs on the screen as it is `now`:
/// it takes the same share of the width and of the height, and leaves the same share of the
/// free space to its left and above it. So a centred window stays centred, and on the same
/// screen as before it is back where it was.
pub fn refit(rect: Rect, was: Rect, now: Rect) -> Rect {
    // `part` of `whole`, of `other`, rounded.
    let share = |part: i32, whole: i32, other: i32| {
        let (part, whole, other) = (i64::from(part), i64::from(whole), i64::from(other));
        ((part * other + whole / 2) / whole) as i32
    };
    let length = |len: i32, was: i32, now: i32| {
        if was <= 0 {
            return len.clamp(1, now.max(1));
        }
        share(len, was, now).clamp(1, now.max(1))
    };
    let (w, h) = (length(rect.w, was.w, now.w), length(rect.h, was.h, now.h));
    let offset = |pos: i32, len: i32, was_pos: i32, was_len: i32, now_len: i32, new_len: i32| {
        let (free_was, free_now) = (was_len - len, (now_len - new_len).max(0));
        if free_was <= 0 {
            // It filled the screen, or stuck out of it: in the middle.
            return free_now / 2;
        }
        share((pos - was_pos).clamp(0, free_was), free_was, free_now)
    };
    Rect::new(
        now.x + offset(rect.x, rect.w, was.x, was.w, now.w, w),
        now.y + offset(rect.y, rect.h, was.y, was.h, now.h, h),
        w,
        h,
    )
}

/// `i3-ipc`, the payload's length and the message type (both in native byte order), the payload.
fn encode(kind: u32, payload: &[u8]) -> Result<Vec<u8>> {
    let length = u32::try_from(payload.len()).context("the message is too long")?;
    let mut message = Vec::with_capacity(14 + payload.len());
    message.extend_from_slice(MAGIC);
    message.extend_from_slice(&length.to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(payload);
    Ok(message)
}

/// The payload's length and the message type from a reply's header.
fn decode_header(header: &[u8; 14]) -> Result<(usize, u32)> {
    if &header[..6] != MAGIC {
        bail!("not an i3 IPC reply");
    }
    let word = |at: usize| {
        u32::from_ne_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    Ok((usize::try_from(word(6))?, word(10)))
}

/// The focused node in a `get_tree` answer: tiled windows are in `nodes`, floating ones in
/// `floating_nodes`.
fn find_focused(node: &Value) -> Option<Focus> {
    if node["focused"] == true {
        return if node["type"] == "workspace" {
            node["name"]
                .as_str()
                .map(|name| Focus::Workspace(name.to_owned()))
        } else {
            node["id"].as_u64().map(Focus::Container)
        };
    }
    ["nodes", "floating_nodes"]
        .into_iter()
        .filter_map(|key| node[key].as_array())
        .flatten()
        .find_map(find_focused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sway_wins_over_i3() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(
            Wm::from_env(&env(&[("I3SOCK", "/run/i3")])),
            Some(Wm::new("/run/i3"))
        );
        assert_eq!(
            Wm::from_env(&env(&[("I3SOCK", "/run/i3"), ("SWAYSOCK", "/run/sway")])),
            Some(Wm::new("/run/sway"))
        );
        assert_eq!(
            Wm::from_env(&env(&[("I3SOCK", "/run/i3"), ("SWAYSOCK", "")])),
            Some(Wm::new("/run/i3")),
            "an empty variable is not set"
        );
        assert_eq!(Wm::from_env(&env(&[])), None);
    }

    #[test]
    fn messages_have_the_i3_header() {
        let message = encode(RUN_COMMAND, b"[con_id=7] focus").unwrap();
        assert_eq!(&message[..6], b"i3-ipc");
        let header: [u8; 14] = message[..14].try_into().unwrap();
        assert_eq!(decode_header(&header).unwrap(), (16, RUN_COMMAND));
        assert_eq!(&message[14..], b"[con_id=7] focus");

        let mut bad = header;
        bad[0] = b'x';
        assert!(decode_header(&bad).is_err());
    }

    #[test]
    fn the_focused_node_may_float() {
        let tree = json!({
            "id": 1, "type": "root", "focused": false, "nodes": [
                {"id": 2, "type": "output", "focused": false, "nodes": [
                    {"id": 3, "type": "workspace", "name": "1", "focused": false, "nodes": [],
                     "floating_nodes": [
                        {"id": 9, "type": "floating_con", "focused": true, "nodes": []}
                    ]},
                    {"id": 4, "type": "workspace", "name": "2", "focused": false}
                ]}
            ]
        });
        assert_eq!(find_focused(&tree), Some(Focus::Container(9)));
        assert_eq!(find_focused(&json!({"id": 1, "focused": false})), None);
        assert_eq!(
            find_focused(&json!({"id": 1, "nodes": [{"id": 5, "type": "con", "focused": true}]})),
            Some(Focus::Container(5))
        );
    }

    #[test]
    fn an_empty_workspace_is_focused_by_name() {
        let tree = json!({"id": 1, "focused": false, "nodes": [
            {"id": 4, "type": "workspace", "name": "2: web", "focused": true, "nodes": []}
        ]});
        assert_eq!(
            find_focused(&tree),
            Some(Focus::Workspace("2: web".to_owned()))
        );
        assert_eq!(
            Focus::Workspace(r#"3 "a\b""#.to_owned()).command(),
            r#"workspace --no-auto-back-and-forth "3 \"a\\b\"""#
        );
        assert_eq!(Focus::Container(7).command(), "[con_id=7] focus");
    }

    #[test]
    fn a_window_keeps_its_share_of_a_turned_screen() {
        // The displays popup: 85% of an upright screen, centred above a 34 px bar.
        let popup = Rect::new(2001, 127, 918, 1632);
        let upright = Rect::new(1920, 0, 1080, 1920);
        let lying = Rect::new(1920, 0, 1920, 1080);
        assert_eq!(refit(popup, upright, lying), Rect::new(2064, 71, 1632, 918));
        assert_eq!(refit(popup, upright, upright), popup, "the same screen");
        // Its workspace went to another screen, of another size and place.
        assert_eq!(
            refit(popup, upright, Rect::new(0, 0, 2560, 1440)),
            Rect::new(192, 95, 2176, 1224)
        );
    }

    #[test]
    fn a_window_in_a_corner_stays_in_the_corner() {
        let was = Rect::new(0, 0, 1000, 1000);
        let now = Rect::new(100, 50, 2000, 500);
        let bottom_right = refit(Rect::new(800, 900, 200, 100), was, now);
        assert_eq!(bottom_right, Rect::new(1700, 500, 400, 50));
        assert_eq!(
            (bottom_right.right(), bottom_right.bottom()),
            (now.right(), now.bottom())
        );
        assert_eq!(
            refit(Rect::new(0, 0, 200, 100), was, now),
            Rect::new(100, 50, 400, 50)
        );
    }

    #[test]
    fn a_window_that_did_not_fit_fits_afterwards() {
        let was = Rect::new(0, 0, 1000, 1000);
        // Wider than its screen and hanging out on the left: as wide as the screen, in the
        // middle.
        assert_eq!(
            refit(
                Rect::new(-100, 200, 1200, 400),
                was,
                Rect::new(0, 0, 500, 500)
            ),
            Rect::new(0, 100, 500, 200)
        );
        // A screen without a size divides nothing.
        assert_eq!(
            refit(
                Rect::new(0, 0, 100, 100),
                Rect::default(),
                Rect::new(0, 0, 800, 600)
            ),
            Rect::new(350, 250, 100, 100)
        );
    }

    #[test]
    fn a_screen_is_a_monitor_turned_and_scaled() {
        let monitors = json!([
            {"id": 1, "x": 1920, "y": 0, "width": 1920, "height": 1080, "scale": 1.0, "transform": 1},
            {"id": 2, "x": 0, "y": 0, "width": 3840, "height": 2160, "scale": 1.5, "transform": 0},
            {"id": 3, "x": -1080, "y": 0, "width": 3840, "height": 2160, "scale": 2.0, "transform": 7}
        ]);
        assert_eq!(screen(&monitors, 1), Some(Rect::new(1920, 0, 1080, 1920)));
        assert_eq!(screen(&monitors, 2), Some(Rect::new(0, 0, 2560, 1440)));
        assert_eq!(screen(&monitors, 3), Some(Rect::new(-1080, 0, 1080, 1920)));
        assert_eq!(screen(&monitors, 4), None);
        assert_eq!(screen(&json!({}), 1), None);
    }

    #[test]
    fn only_a_floating_window_is_placed() {
        let window = |floating: bool, fullscreen: i64, address: &str| {
            json!({"address": address, "at": [2001, 127], "size": [918, 1632],
                   "floating": floating, "fullscreen": fullscreen, "monitor": 1})
        };
        assert_eq!(
            floating(&window(true, 0, "0x563fa937dba0")),
            Some((
                "0x563fa937dba0".to_owned(),
                Rect::new(2001, 127, 918, 1632),
                1
            ))
        );
        assert_eq!(floating(&window(false, 0, "0x5a")), None, "tiled");
        assert_eq!(floating(&window(true, 2, "0x5a")), None, "fullscreen");
        // Hyprland answers `{}` when no window has the focus.
        assert_eq!(floating(&json!({})), None);
        // The address becomes part of a dispatcher's text.
        for address in ["5a", "0x", "0x5a\" }) os.exit() --"] {
            assert_eq!(floating(&window(true, 0, address)), None, "{address}");
        }
    }

    #[test]
    fn hyprland_is_taken_only_when_it_is_the_compositor_in_use() {
        let dir = std::env::temp_dir().join(format!("outlay-wm-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let instance = dir.join("hypr").join("abc_1_2");
        std::fs::create_dir_all(&instance).unwrap();
        let runtime = dir.to_str().unwrap().to_owned();
        let from = |display: &str, sway: Option<&str>| {
            let (display, runtime) = (display.to_owned(), runtime.clone());
            let sway = sway.map(str::to_owned);
            Wm::from_env(&move |name: &str| match name {
                "XDG_RUNTIME_DIR" => Some(runtime.clone()),
                "HYPRLAND_INSTANCE_SIGNATURE" => Some("abc_1_2".to_owned()),
                "WAYLAND_DISPLAY" => Some(display.clone()),
                "SWAYSOCK" => sway.clone(),
                _ => None,
            })
        };
        assert_eq!(from("wayland-1", None), None, "no lock file: not running");

        // Its pid and the name of its Wayland socket.
        std::fs::write(instance.join("hyprland.lock"), "2432\nwayland-1\n").unwrap();
        let hyprland = Some(Wm::hyprland(instance.join(".socket.sock")));
        assert_eq!(from("wayland-1", None), hyprland);
        assert_eq!(from(&format!("{runtime}/wayland-1"), None), hyprland);
        assert_eq!(from("wayland-2", None), None, "a compositor nested in it");
        assert_eq!(from("/elsewhere/wayland-1", None), None);
        assert_eq!(
            from("wayland-1", Some("/run/sway")),
            Some(Wm::new("/run/sway")),
            "sway's socket wins, as over i3's"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_focus_is_i3s_and_the_place_is_hyprlands() {
        // Neither asks the other's socket: nothing listens on these.
        let hyprland = Wm::hyprland("/nonexistent/.socket.sock");
        assert!(hyprland.focused().is_err());
        assert!(hyprland.focus(&Focus::Container(7)).is_err());
        let i3 = Wm::new("/nonexistent/ipc.sock");
        assert_eq!(i3.placed().unwrap(), None);
        let placed = Placed {
            address: "0x5a".to_owned(),
            rect: Rect::new(0, 0, 10, 10),
            screen: Rect::new(0, 0, 100, 100),
        };
        assert!(i3.refit(&placed).is_ok());
        assert!(hyprland.placed().is_err(), "nothing answers");
    }
}
