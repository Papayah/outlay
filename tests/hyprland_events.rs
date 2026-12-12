//! Hyprland's event socket for `outlay watch`: which lines wake it, which socket belongs to the
//! compositor behind `$WAYLAND_DISPLAY`, and reading a fake `.socket2.sock`.

use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use outlay::wayland::events::{Events, Wake, socket, wake};

const SHORT: Duration = Duration::from_millis(200);

#[test]
fn lines_wake_the_watch_as_documented() {
    [
        ("configreloaded>>", Some(Wake::Reloaded)),
        ("monitoradded>>DP-1", Some(Wake::Displays)),
        ("monitoraddedv2>>1,DP-1,desc", Some(Wake::Displays)),
        ("monitorremoved>>DP-1", Some(Wake::Displays)),
        ("monitorremovedv2>>1,DP-1,desc", Some(Wake::Displays)),
        ("workspace>>2", None),
        ("activewindow>>a,b", None),
        ("monitoraddedfoo>>x", None),
    ]
    .into_iter()
    .for_each(|(line, expected)| assert_eq!(wake(line), expected, "{line}"));
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("outlay-hypr-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn instance(runtime: &Path, lock: Option<&str>) -> PathBuf {
    let dir = runtime.join("hypr").join("sig");
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(lock) = lock {
        std::fs::write(dir.join("hyprland.lock"), lock).unwrap();
    }
    dir
}

fn env_of(runtime: &Path, signature: &str, display: &str) -> impl Fn(&str) -> Option<String> {
    let vars = [
        ("XDG_RUNTIME_DIR", runtime.to_str().unwrap().to_owned()),
        ("HYPRLAND_INSTANCE_SIGNATURE", signature.to_owned()),
        ("WAYLAND_DISPLAY", display.to_owned()),
    ];
    move |name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.clone())
    }
}

#[test]
fn the_socket_is_the_instance_behind_the_wayland_display() {
    let runtime = scratch("socket");
    let dir = instance(&runtime, Some("1234\nwayland-1\n"));
    assert_eq!(
        socket(&env_of(&runtime, "sig", "wayland-1")),
        Some(dir.join(".socket2.sock"))
    );
    std::fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn no_socket_for_another_compositors_display() {
    let runtime = scratch("other");
    instance(&runtime, Some("1234\nwayland-1\n"));
    assert_eq!(socket(&env_of(&runtime, "sig", "wayland-2")), None);
    std::fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn no_socket_without_a_lock_file() {
    let runtime = scratch("nolock");
    instance(&runtime, None);
    assert_eq!(socket(&env_of(&runtime, "sig", "wayland-1")), None);
    std::fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn no_socket_for_an_unset_or_empty_variable() {
    let runtime = scratch("vars");
    instance(&runtime, Some("1234\nwayland-1\n"));
    [
        "XDG_RUNTIME_DIR",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "WAYLAND_DISPLAY",
    ]
    .into_iter()
    .flat_map(|name| [(name, false), (name, true)])
    .for_each(|(name, empty)| {
        let full = env_of(&runtime, "sig", "wayland-1");
        let env = |key: &str| {
            if key == name {
                empty.then(String::new)
            } else {
                full(key)
            }
        };
        assert_eq!(socket(&env), None, "{name} empty: {empty}");
    });
    std::fs::remove_dir_all(runtime).unwrap();
}

/// A fake `.socket2.sock` that writes each chunk sent on the channel and closes the socket when
/// the sender is dropped.
fn fake_socket(tag: &str) -> (Events, Sender<&'static str>, PathBuf) {
    let dir = scratch(tag);
    let path = dir.join(".socket2.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (tx, rx) = channel::<&'static str>();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        rx.iter()
            .try_for_each(|chunk| {
                stream
                    .write_all(chunk.as_bytes())
                    .and_then(|()| stream.flush())
            })
            .unwrap();
    });
    (Events::listen(&path).unwrap(), tx, dir)
}

fn wait_for_event(events: &mut Events) -> Wake {
    (0..10)
        .map(|_| events.wait(SHORT).unwrap())
        .find(|wake| *wake != Wake::Timeout)
        .unwrap_or(Wake::Timeout)
}

#[test]
fn no_event_is_a_timeout() {
    let (mut events, tx, dir) = fake_socket("timeout");
    assert_eq!(events.wait(SHORT).unwrap(), Wake::Timeout);
    drop(tx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ignored_events_are_a_timeout() {
    let (mut events, tx, dir) = fake_socket("ignored");
    tx.send("workspace>>1\nactivewindow>>a,b\n").unwrap();
    assert_eq!(events.wait(SHORT).unwrap(), Wake::Timeout);
    drop(tx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_monitor_event_among_others_is_displays() {
    let (mut events, tx, dir) = fake_socket("displays");
    tx.send("workspace>>1\nmonitoradded>>DP-1\n").unwrap();
    assert_eq!(wait_for_event(&mut events), Wake::Displays);
    drop(tx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_reload_wins_over_displays() {
    let (mut events, tx, dir) = fake_socket("reloaded");
    tx.send("monitoradded>>DP-1\nconfigreloaded>>\nmonitorremoved>>DP-2\n")
        .unwrap();
    assert_eq!(wait_for_event(&mut events), Wake::Reloaded);
    drop(tx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_line_split_over_two_writes_is_one_event() {
    let (mut events, tx, dir) = fake_socket("split");
    tx.send("monitorad").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    tx.send("ded>>DP-1\n").unwrap();
    assert_eq!(wait_for_event(&mut events), Wake::Displays);
    drop(tx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn events_read_before_the_socket_closed_are_not_lost() {
    let (mut events, tx, dir) = fake_socket("closing");
    tx.send("configreloaded>>\n").unwrap();
    drop(tx);
    let first = (0..10)
        .map(|_| events.wait(SHORT))
        .find(|r| !matches!(r, Ok(Wake::Timeout)));
    assert!(matches!(first, Some(Ok(Wake::Reloaded))), "{first:?}");
    assert!(events.wait(SHORT).is_err(), "then the closed socket");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_closed_socket_is_an_error() {
    let (mut events, tx, dir) = fake_socket("closed");
    drop(tx);
    let result = (0..10)
        .map(|_| events.wait(SHORT))
        .find(|r| !matches!(r, Ok(Wake::Timeout)));
    assert!(matches!(result, Some(Err(_))), "{result:?}");
    std::fs::remove_dir_all(dir).unwrap();
}
