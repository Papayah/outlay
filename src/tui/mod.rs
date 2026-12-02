//! The interactive editor: terminal setup and teardown, signals, the panic hook and the event
//! loop. The state lives in [`app`], the side effects in [`session`].

pub mod app;
pub mod canvas;
pub mod cmdline;
pub mod keys;
pub mod panels;
pub mod popups;
pub mod session;
pub mod theme;
pub mod ui;

use std::io::{self, Write, stdout};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, Event, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement, window_size,
};
use ratatui::{DefaultTerminal, Terminal};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::backend::Backend;
use app::{App, Options};
use session::{Input, Session, Settings};

/// The loop never blocks longer than this, so it notices signals and redraws the countdown.
const IDLE_POLL: Duration = Duration::from_millis(250);
const COUNTDOWN_POLL: Duration = Duration::from_millis(100);
/// About 60 frames a second while displays glide.
const ANIMATION_POLL: Duration = Duration::from_millis(16);
/// After a signal, how often the watchdog looks at whether the loop is stuck in a terminal read.
const WATCHDOG_CHECK: Duration = Duration::from_millis(100);
/// How long a terminal read may last after a signal before it counts as stuck: over crossterm's
/// 2 s timeout for the keyboard-enhancement query, the longest a healthy read takes (a bare pty
/// answers neither `CSI ? u` nor DA1; the loop's own polls last at most [`IDLE_POLL`]).
const WATCHDOG_GRACE: Duration = Duration::from_secs(3);

/// The `revert.sh` the panic hook runs while an applied layout waits for its answer.
static PANIC_REVERT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Counts the entries to and exits from a crossterm input call: odd while one is running. The
/// watchdog tells a stuck call (the same odd value for [`WATCHDOG_GRACE`]) from a loop that merely
/// polls most of the time (the value keeps changing).
static TERMINAL_READS: AtomicU64 = AtomicU64::new(0);

/// Whether the editor pushed the keyboard flags, so the watchdog pops them when it restores the
/// terminal.
static KEYBOARD_FLAGS_PUSHED: AtomicBool = AtomicBool::new(false);

/// Runs a crossterm input call (`event::poll`, `event::read`) so the watchdog can see it.
fn in_terminal_read<T>(call: impl FnOnce() -> T) -> T {
    TERMINAL_READS.fetch_add(1, Ordering::SeqCst);
    let out = call();
    TERMINAL_READS.fetch_add(1, Ordering::SeqCst);
    out
}

/// Arms (`Some`) or disarms the panic hook's revert.
pub fn arm_panic_revert(script: Option<PathBuf>) {
    *PANIC_REVERT.lock().unwrap_or_else(|e| e.into_inner()) = script;
}

/// Puts the terminal back: keyboard flags popped, raw mode off, main screen. Every step ignores
/// errors, since after a SIGHUP each write fails with EIO.
fn restore_terminal(pop_keyboard_flags: bool) {
    if pop_keyboard_flags {
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen);
}

/// Runs the armed `revert.sh`, if any. Before it, it hangs up on a Wayland compositor (see
/// [`crate::wayland::client::hang_up`]). It never prints, and does not touch the terminal.
/// Returns false when an armed `revert.sh` failed or could not run.
fn run_armed_revert() -> bool {
    let armed = PANIC_REVERT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(script) = armed else {
        return true;
    };
    crate::wayland::client::hang_up();
    Command::new("sh")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Wraps the current panic hook so a panic first pops the keyboard flags, runs `revert.sh`
/// during a countdown, and restores the terminal, then reports as usual. It never prints on its
/// own: ratatui's hook does, and `eprintln!` panics when the terminal is gone, which turns the
/// panic into an abort.
pub fn install_panic_hook(pop_keyboard_flags: bool) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        run_armed_revert();
        restore_terminal(pop_keyboard_flags);
        previous(info);
    }));
}

/// Sets `signal` on SIGHUP, SIGTERM or SIGINT, from a thread of its own, and then watches the
/// event loop. The default action (die on the spot, leaving an unconfirmed layout) is replaced:
/// the loop notices the flag between its polls, reverts, and returns.
///
/// But when the terminal goes away, crossterm 0.29 spins forever inside `event::poll` (its unix
/// reader retries a read that returns EOF or EIO without end, crossterm#793), so the loop never
/// looks at the flag. If the main thread stays in such a call for [`WATCHDOG_GRACE`] after the
/// signal, the watchdog reverts what is armed, restores the terminal and exits. Nothing is
/// mid-apply then: an apply is not a terminal read. Like the panic hook, this emergency path
/// only runs `revert.sh`: no `post_apply` hooks and no read-back (accepted trade-off).
fn handle_signals(signal: Arc<AtomicBool>) -> io::Result<()> {
    let mut signals = Signals::new([SIGHUP, SIGTERM, SIGINT])?;
    thread::spawn(move || {
        if signals.forever().next().is_none() {
            return;
        }
        signal.store(true, Ordering::SeqCst);
        let mut seen = TERMINAL_READS.load(Ordering::SeqCst);
        let mut stuck_for = Duration::ZERO;
        loop {
            thread::sleep(WATCHDOG_CHECK);
            let now = TERMINAL_READS.load(Ordering::SeqCst);
            if now == seen && !now.is_multiple_of(2) {
                stuck_for += WATCHDOG_CHECK;
                if stuck_for >= WATCHDOG_GRACE {
                    // The terminal is most likely gone, so no printing; restoring it ignores
                    // every error, and covers a live one. The status is that of the normal path,
                    // where `run` returns the unseen "Revert failed" report as an error.
                    let reverted = run_armed_revert();
                    restore_terminal(KEYBOARD_FLAGS_PUSHED.load(Ordering::SeqCst));
                    std::process::exit(if reverted { 0 } else { 1 });
                }
            } else {
                seen = now;
                stuck_for = Duration::ZERO;
            }
        }
    });
    Ok(())
}

/// Cell height over cell width from the terminal's pixel size, or `None` when the terminal does
/// not report pixels (tmux reports 0).
pub fn detect_cell_aspect() -> Option<f64> {
    let size = window_size().ok()?;
    if size.width == 0 || size.height == 0 || size.columns == 0 || size.rows == 0 {
        return None;
    }
    let cell_w = f64::from(size.width) / f64::from(size.columns);
    let cell_h = f64::from(size.height) / f64::from(size.rows);
    Some(cell_h / cell_w)
}

/// Keys queued in the terminal.
struct TerminalInput;

impl Input for TerminalInput {
    fn drain(&mut self) {
        while matches!(in_terminal_read(|| event::poll(Duration::ZERO)), Ok(true)) {
            if in_terminal_read(event::read).is_err() {
                break;
            }
        }
    }
}

/// Options and settings made safe for `backend`. A simulated backend (`--demo`, `--from-file`,
/// `-n`) must never reach the real desktop: no `revert.sh` that would change the real screens,
/// no `post_apply` hook that would redraw the real wallpaper, and no window manager to move the
/// focus in. Its state only changes through outlay, so there is nothing to watch either.
pub fn confine(
    backend: &dyn Backend,
    mut options: Options,
    mut settings: Settings,
) -> (Options, Settings) {
    if !backend.is_live() {
        options.watch = None;
        settings.revert_file = None;
        settings.hooks.clear();
        settings.wm = None;
        settings.kanshi = None;
    }
    (options, settings)
}

/// Opens the editor on `backend`'s state and runs it until the user quits.
pub fn run(backend: &dyn Backend, options: Options, settings: Settings) -> Result<()> {
    let (options, settings) = confine(backend, options, settings);
    let fixed_aspect = options.cell_aspect;
    let app = App::new(backend.query()?, options);
    let signal = Arc::new(AtomicBool::new(false));
    handle_signals(Arc::clone(&signal))?;
    let mut session = Session::new(app, backend, settings, signal);

    // Set up by hand rather than with ratatui::init, whose panic hook prints (see above).
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    let mut terminal = match Terminal::new(CrosstermBackend::new(stdout())) {
        Ok(terminal) => terminal,
        Err(err) => {
            restore_terminal(false);
            return Err(err.into());
        }
    };
    // The alternate screen is on; only now push the keyboard flags, and only where supported.
    // It reads the terminal's answer through the same crossterm loop, so the watchdog must see it.
    let enhanced = matches!(in_terminal_read(supports_keyboard_enhancement), Ok(true));
    if enhanced {
        execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        KEYBOARD_FLAGS_PUSHED.store(true, Ordering::SeqCst);
    }
    install_panic_hook(enhanced);
    session
        .app
        .set_cell_aspect(fixed_aspect.or_else(detect_cell_aspect).unwrap_or(2.0));

    let result = event_loop(&mut terminal, &mut session, fixed_aspect);
    // Whatever stopped the loop, an unconfirmed layout does not outlive the editor.
    session.revert_if_waiting();
    if terminal.show_cursor().is_err() {
        // The terminal is gone. Dropping it would retry and eprintln!, which panics on EIO.
        std::mem::forget(terminal);
    }
    restore_terminal(enhanced);
    // A report the screen never showed, such as a revert that failed on the way out, went with
    // the alternate screen: print it, and fail with it.
    let report = session
        .unseen_report()
        .map_or(Ok(()), |message| Err(message.print(&mut std::io::stderr())));
    if session.signalled() {
        // The terminal may be gone, and the loop's error with it; the report still counts.
        return report;
    }
    result.and(report)
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    session: &mut Session,
    fixed_aspect: Option<f64>,
) -> Result<()> {
    let mut input = TerminalInput;
    loop {
        if session.signalled() {
            session.perform(&mut input);
            return Ok(());
        }
        terminal.draw(|frame| ui::draw(frame, &mut session.app))?;
        session.drawn();
        if !session.outbox.is_empty() {
            // Written between two draws, so the escape sequence never splits a frame.
            let mut out = stdout();
            out.write_all(&session.outbox)?;
            out.flush()?;
            session.outbox.clear();
        }
        if session.has_work() {
            session.perform(&mut input);
            if session.quit {
                return Ok(());
            }
            continue;
        }
        let timeout = if session.app.animating() {
            ANIMATION_POLL
        } else if session.app.counting_down() {
            COUNTDOWN_POLL
        } else {
            IDLE_POLL
        };
        if !in_terminal_read(|| event::poll(timeout))? {
            session.tick(Instant::now());
            continue;
        }
        loop {
            let event = in_terminal_read(event::read)?;
            if matches!(event, Event::Resize(..))
                && fixed_aspect.is_none()
                && let Some(aspect) = detect_cell_aspect()
            {
                session.app.set_cell_aspect(aspect);
            }
            session.handle_event(&event, Instant::now());
            // Stop at the first effect so it is drawn ("applying…") before it runs.
            if session.has_work() || !in_terminal_read(|| event::poll(Duration::ZERO))? {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::FixtureBackend;
    use crate::wm::Wm;

    #[test]
    fn a_simulated_backend_gets_no_revert_file_no_hooks_no_wm_and_no_watch() {
        let options = || Options {
            watch: Some(app::WATCH_INTERVAL),
            nudge_step: 5,
            ..Options::default()
        };
        let settings = Settings {
            revert_file: Some(PathBuf::from("/state/outlay/revert.sh")),
            hooks: vec!["feh --bg-fill ~/wall/*".to_owned()],
            revert_seconds: 7,
            wm: Some(Wm::new("/run/user/1000/i3/ipc-socket.1")),
            ..Settings::default()
        };
        let backend = FixtureBackend::demo();
        assert!(!backend.is_live());
        let (opts, confined) = confine(&backend, options(), settings);
        assert_eq!(confined.revert_file, None);
        assert!(confined.hooks.is_empty());
        assert_eq!(confined.wm, None);
        assert_eq!(opts.watch, None);
        assert_eq!(confined.revert_seconds, 7, "the rest stays");
        assert_eq!(opts.nudge_step, 5, "the rest stays");

        // The live backend keeps them all; nothing here runs xrandr.
        let live = crate::xrandr::XrandrCli::new();
        let (_, kept) = confine(&live, options(), confined.clone());
        assert_eq!(kept.hooks, confined.hooks);
        let settings = Settings {
            revert_file: Some(PathBuf::from("/state/outlay/revert.sh")),
            hooks: vec!["true".to_owned()],
            wm: Some(Wm::new("/run/user/1000/i3/ipc-socket.1")),
            ..Settings::default()
        };
        let (opts, kept) = confine(&live, options(), settings);
        assert!(kept.revert_file.is_some());
        assert_eq!(kept.hooks, ["true"]);
        assert!(kept.wm.is_some());
        assert_eq!(opts.watch, Some(app::WATCH_INTERVAL));
    }

    /// The watchdog exits 1 when this returns false. No other test here arms the revert.
    #[test]
    fn the_emergency_revert_says_whether_revert_sh_worked() {
        let dir = std::env::temp_dir().join(format!("outlay-emergency-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            path
        };

        arm_panic_revert(None);
        assert!(run_armed_revert(), "nothing armed, nothing failed");
        arm_panic_revert(Some(script("good.sh", "exit 0")));
        assert!(run_armed_revert());
        arm_panic_revert(Some(script("bad.sh", "exit 1")));
        assert!(!run_armed_revert(), "revert.sh failed");
        arm_panic_revert(Some(dir.join("gone.sh")));
        assert!(!run_armed_revert(), "revert.sh is not there");

        arm_panic_revert(None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
