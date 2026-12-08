//! The apply flow through `Session`, with a fake backend: apply → verify → countdown → keep or
//! revert, with a scripted clock, a queue of pending keys, and an injected signal flag.

mod common;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use common::wm::{FakeHyprland, FakeWm, GONE};
use common::{ix, keys, unplugged};
use outlay::backend::{ApplyOutcome, Backend, FixtureBackend, Plan, Verdict};
use outlay::model::Snapshot;
use outlay::model::layout::Layout;
use outlay::model::{Reflection, Rotation, Scaling};
use outlay::profile::apply_settings;
use outlay::tui::app::{App, ApplyRequest, Effect, Message, Options, UiMode, WATCH_INTERVAL};
use outlay::tui::session::{Input, KANSHI_BACKUP, Session, Settings};
use outlay::wayland::kanshi;
use outlay::wayland::kanshictl::{CtlError, KanshiCtl, Status};
use outlay::wm::{Focus, Wm};
use outlay::xrandr::command;
use ratatui::crossterm::event::Event;

/// What the fake does with the next apply.
#[derive(Clone, Debug)]
enum Next {
    /// Applies it like xrandr would.
    Works,
    /// Exits non-zero, optionally after changing the screens anyway.
    Fails { stderr: &'static str, changes: bool },
    /// Succeeds but skips one planned output, as xrandr does for an output it cannot find.
    Skips(&'static str),
    /// Cannot even run.
    Breaks,
    /// Applies it with every Wayland scale it sets off by this much, as a compositor that rounds.
    Rounds(f64),
    /// Succeeds and changes nothing.
    Ignores,
    /// Applies it, then this output is unplugged and gone, as a Wayland head goes.
    Unplugs(&'static str),
    /// Applies it, but the read-back that follows fails.
    Unread,
}

/// A backend that records every plan, counts full probes and re-queries, and misbehaves on
/// request.
struct Fake {
    /// Shared, so a fake kanshi can change the displays as the compositor would.
    inner: Arc<FixtureBackend>,
    next: Mutex<VecDeque<Next>>,
    /// What `test` answers, in turn; `Untested` once they run out.
    verdicts: Mutex<VecDeque<Verdict>>,
    calls: Mutex<Vec<Plan>>,
    probes: Mutex<usize>,
    requeries: Mutex<usize>,
    /// How many of the next re-queries fail.
    blind: Mutex<usize>,
    /// Runs on every apply, as the window manager reacts to the changed screens.
    on_apply: Option<Box<dyn Fn() + Send>>,
}

impl Fake {
    fn new(inner: FixtureBackend) -> Self {
        Self {
            inner: Arc::new(inner),
            next: Mutex::new(VecDeque::new()),
            verdicts: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            probes: Mutex::new(0),
            requeries: Mutex::new(0),
            blind: Mutex::new(0),
            on_apply: None,
        }
    }

    fn demo() -> Self {
        Self::new(FixtureBackend::demo())
    }

    fn wayland() -> Self {
        Self::new(FixtureBackend::demo_wayland())
    }

    fn answering(self, verdict: Verdict) -> Self {
        self.verdicts.lock().unwrap().push_back(verdict);
        self
    }

    /// (full probes, re-queries) so far.
    fn reads(&self) -> (usize, usize) {
        (
            *self.probes.lock().unwrap(),
            *self.requeries.lock().unwrap(),
        )
    }

    /// Runs `f` on every apply, the revert's too.
    fn on_apply(mut self, f: impl Fn() + Send + 'static) -> Self {
        self.on_apply = Some(Box::new(f));
        self
    }

    fn then(self, next: Next) -> Self {
        self.next.lock().unwrap().push_back(next);
        self
    }

    fn calls(&self) -> Vec<Plan> {
        self.calls.lock().unwrap().clone()
    }

    /// The plans as the xrandr arguments that carry them out.
    fn calls_argv(&self) -> Vec<Vec<String>> {
        self.calls().iter().map(command::argv).collect()
    }
}

impl Backend for Fake {
    fn query(&self) -> Result<Snapshot> {
        *self.probes.lock().unwrap() += 1;
        self.inner.query()
    }

    fn requery(&self) -> Result<Snapshot> {
        *self.requeries.lock().unwrap() += 1;
        let mut blind = self.blind.lock().unwrap();
        if *blind > 0 {
            *blind -= 1;
            return Err(anyhow!("the display server hung up"));
        }
        self.inner.requery()
    }

    fn test(&self, _plan: &Plan) -> Result<Verdict> {
        Ok(self
            .verdicts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Verdict::Untested))
    }

    fn apply(&self, plan: &Plan) -> Result<ApplyOutcome> {
        self.calls.lock().unwrap().push(plan.clone());
        if let Some(f) = &self.on_apply {
            f();
        }
        let next = self.next.lock().unwrap().pop_front().unwrap_or(Next::Works);
        match next {
            Next::Works => self.inner.apply(plan),
            Next::Fails { stderr, changes } => {
                if changes {
                    self.inner.apply(plan)?;
                }
                Ok(ApplyOutcome {
                    success: false,
                    stdout: String::new(),
                    stderr: stderr.to_owned(),
                })
            }
            Next::Skips(name) => {
                let mut kept = plan.clone();
                kept.outputs.retain(|p| p.name != name);
                let mut outcome = self.inner.apply(&kept)?;
                outcome.stderr = format!("warning: output {name} not found; ignoring\n");
                Ok(outcome)
            }
            Next::Breaks => Err(anyhow!("xrandr crashed")),
            Next::Rounds(by) => {
                let mut rounded = plan.clone();
                for on in rounded.outputs.iter_mut().filter_map(|p| p.on.as_mut()) {
                    if let Scaling::Logical(s) = on.scaling {
                        on.scaling = Scaling::Logical(s + by);
                    }
                }
                self.inner.apply(&rounded)
            }
            Next::Ignores => Ok(ApplyOutcome {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            }),
            Next::Unplugs(name) => {
                let outcome = self.inner.apply(plan)?;
                let mut snap = self.inner.query()?;
                snap.outputs.retain(|o| o.name != name);
                self.inner.set_state(snap);
                Ok(outcome)
            }
            Next::Unread => {
                *self.blind.lock().unwrap() += 1;
                self.inner.apply(plan)
            }
        }
    }

    fn dump(&self) -> Result<String> {
        self.inner.dump()
    }
}

/// kanshi's control socket: which profile it has applied, how often it was asked to reload,
/// and failures on request.
#[derive(Default)]
struct FakeKanshi {
    current: Mutex<Option<String>>,
    reloads: Mutex<usize>,
    /// kanshi does not run: every request fails as with no socket.
    down: bool,
    /// The error kanshi answers a reload with.
    refuse: Option<&'static str>,
    /// The config a reload reads and the displays it sets: like kanshi, it applies the first
    /// profile that fits them. Unset, a reload changes nothing.
    world: Option<(PathBuf, Arc<FixtureBackend>)>,
    /// A reload goes through and changes nothing, as when the compositor keeps the settings of
    /// a program that set the displays before this kanshi.
    inert: bool,
    /// A file whose text each reload notes in `seen`.
    watch: Option<PathBuf>,
    seen: Mutex<Vec<String>>,
}

impl std::fmt::Debug for FakeKanshi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeKanshi")
            .field("current", &self.current)
            .field("reloads", &self.reloads)
            .finish_non_exhaustive()
    }
}

impl FakeKanshi {
    fn holding(profile: &str) -> Arc<Self> {
        Arc::new(Self {
            current: Mutex::new(Some(profile.to_owned())),
            ..Self::default()
        })
    }

    fn reloads(&self) -> usize {
        *self.reloads.lock().unwrap()
    }
}

impl KanshiCtl for FakeKanshi {
    fn status(&self) -> Result<Status, CtlError> {
        if self.down {
            return Err(CtlError::NotRunning);
        }
        Ok(Status {
            current: self.current.lock().unwrap().clone(),
            pending: None,
        })
    }

    fn reload(&self) -> Result<(), CtlError> {
        if self.down {
            return Err(CtlError::NotRunning);
        }
        *self.reloads.lock().unwrap() += 1;
        if let Some(path) = &self.watch {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            self.seen.lock().unwrap().push(text);
        }
        if let Some(name) = self.refuse {
            return Err(CtlError::Refused(name.to_owned()));
        }
        let Some((config, backend)) = &self.world else {
            return Ok(());
        };
        if self.inert {
            return Ok(());
        }
        let config = kanshi::read(config)?;
        let snap = backend.requery().unwrap();
        let Some(block) = config.profiles.iter().find(|b| b.holds(&snap)) else {
            return Err(CtlError::Refused(
                "fr.emersion.kanshi.ProfileNotMatched".to_owned(),
            ));
        };
        let remap = block.profile.default_remap(&snap);
        let (layout, _) = block.profile.layout(&snap, &remap);
        backend.apply(&Plan::whole(&layout)).unwrap();
        *self.current.lock().unwrap() = Some(block.name.clone());
        Ok(())
    }
}

/// Settings with `kanshi` as kanshi's control socket; the session does not offer to apply
/// through it.
fn with_kanshi(kanshi: &Arc<FakeKanshi>) -> Settings {
    Settings {
        kanshi: Some(Arc::clone(kanshi) as Arc<dyn KanshiCtl>),
        ask_kanshi: false,
        ..Settings::default()
    }
}

/// Keys that arrived while xrandr ran; the session must throw them away.
#[derive(Default)]
struct Queue {
    events: Vec<Event>,
}

impl Input for Queue {
    fn drain(&mut self) {
        self.events.clear();
    }
}

struct Rig<'a> {
    session: Session<'a>,
    signal: Arc<AtomicBool>,
    input: Queue,
}

impl<'a> Rig<'a> {
    fn new(backend: &'a Fake, settings: Settings) -> Self {
        Self::with(backend, Options::default(), settings)
    }

    /// A rig whose editor watches for displays that are plugged in, as the live editor does.
    fn watching(backend: &'a Fake, settings: Settings) -> Self {
        let options = Options {
            watch: Some(WATCH_INTERVAL),
            ..Options::default()
        };
        Self::with(backend, options, settings)
    }

    fn with(backend: &'a Fake, options: Options, settings: Settings) -> Self {
        let app = App::new(backend.query().unwrap(), options);
        let signal = Arc::new(AtomicBool::new(false));
        Rig {
            session: Session::new(app, backend, settings, Arc::clone(&signal)),
            signal,
            input: Queue::default(),
        }
    }

    /// Presses keys at `now`, then carries out what they asked for.
    fn press_at(&mut self, script: &str, now: Instant) {
        for key in keys(script) {
            self.session.handle_event(&Event::Key(key), now);
        }
        self.session.perform(&mut self.input);
    }

    fn press(&mut self, script: &str) {
        let now = self.session.app.now;
        self.press_at(script, now);
    }

    fn app(&self) -> &App {
        &self.session.app
    }

    /// Lets the clock run to `now` without input, then carries out what came of it.
    fn wait_until(&mut self, now: Instant) {
        self.session.tick(now);
        self.session.perform(&mut self.input);
    }

    fn countdown(&self) -> outlay::tui::app::Countdown {
        match &self.app().mode {
            UiMode::Countdown(c) => *c,
            other => panic!("no countdown: {other:?}"),
        }
    }

    fn status(&self) -> String {
        self.app()
            .status
            .as_ref()
            .map(|s| s.text.clone())
            .unwrap_or_default()
    }

    fn message(&self) -> String {
        match &self.app().mode {
            UiMode::Message(m) => format!("{}: {}", m.title, m.lines.join(" | ")),
            other => panic!("no message: {other:?}"),
        }
    }
}

fn edp_x(backend: &Fake) -> i32 {
    let snap = backend.query().unwrap();
    snap.outputs[snap.find("eDP-1").unwrap()]
        .active
        .as_ref()
        .unwrap()
        .pos
        .x
}

#[test]
fn a_kept_layout_stays() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a");
    let UiMode::ConfirmApply(plan) = &rig.app().mode else {
        panic!("no confirmation")
    };
    assert_eq!(plan.changes, ["eDP-1  pos 2240,1440 → 2250,1440"]);
    let expected = Plan::pending(&rig.app().layout, &rig.app().snap);
    assert_eq!(plan.plan, expected);
    assert_eq!(
        plan.command,
        command::command_line(&command::argv(&expected))
    );

    rig.press("<Enter>");
    let c = rig.countdown();
    assert_eq!(c.deadline - c.started, Duration::from_secs(15));
    assert_eq!(backend.calls(), std::slice::from_ref(&expected));
    assert_eq!(backend.calls_argv(), [command::argv(&expected)]);
    assert_eq!(edp_x(&backend), 2250);

    rig.press_at("y", c.blocked_until);
    assert_eq!(rig.app().mode, UiMode::Normal);
    assert_eq!(backend.calls().len(), 1, "no revert");
    assert!(rig.app().pending().is_empty());
    assert_eq!(rig.status(), "Kept the new layout.");
    assert_eq!(
        rig.app().layout.rect(ix(&rig.app().layout, "eDP-1")).x,
        2250
    );
    assert!(!rig.session.awaiting_answer());
}

#[test]
fn no_answer_reverts_and_keeps_the_edits_pending() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    let before = backend.query().unwrap();
    rig.press("3<A-l>a<Enter>");
    let c = rig.countdown();

    rig.session.tick(c.deadline - Duration::from_millis(1));
    rig.session.perform(&mut rig.input);
    assert!(matches!(rig.app().mode, UiMode::Countdown(_)));

    rig.session.tick(c.deadline);
    rig.session.perform(&mut rig.input);
    let calls = backend.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1], Plan::restore(&before));
    assert_eq!(
        command::command_line(&backend.calls_argv()[1]),
        "xrandr --output HDMI-1-0 --mode 0x1c3 --pos 0x360 --rotate normal --reflect normal --transform none \
         --output DP-1-2 --primary --mode 0x1cb --pos 1920x0 --rotate normal --reflect normal --transform none \
         --output eDP-1 --mode 0x1cf --pos 2240x1440 --rotate normal --reflect normal --transform none \
         --output DP-1-3 --off"
    );
    assert_eq!(backend.query().unwrap(), before, "the screens are back");
    assert_eq!(rig.app().mode, UiMode::Normal);
    assert_eq!(rig.app().pending().len(), 1, "the edit is still pending");
    assert!(
        rig.status().starts_with("No answer in 15 s"),
        "{}",
        rig.status()
    );
}

#[test]
fn n_escape_and_ctrl_c_revert() {
    for (script, quits) in [("n", false), ("<Esc>", false), ("<C-c>", true)] {
        let backend = Fake::demo();
        let mut rig = Rig::new(&backend, Settings::default());
        rig.press("3<A-l>a<Enter>");
        let c = rig.countdown();
        rig.press_at(script, c.blocked_until);
        assert_eq!(backend.calls().len(), 2, "{script} reverts");
        assert_eq!(edp_x(&backend), 2240);
        assert_eq!(rig.session.quit, quits, "{script}");
        assert!(rig.status().starts_with("Reverted"), "{}", rig.status());
    }
}

#[test]
fn keys_pressed_while_the_screens_were_dark_do_not_answer() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a");
    // Enter confirms; an Enter and a y are already queued behind it.
    let [enter] = keys("<Enter>")[..] else {
        unreachable!()
    };
    rig.session.handle_event(&Event::Key(enter), rig.app().now);
    rig.input.events = keys("<Enter>y").into_iter().map(Event::Key).collect();
    rig.session.perform(&mut rig.input);
    assert!(rig.input.events.is_empty(), "the queue was drained");
    let c = rig.countdown();

    // Within the first second no key counts, not even y.
    rig.press_at("y", c.blocked_until - Duration::from_millis(1));
    assert!(matches!(rig.app().mode, UiMode::Countdown(_)));
    // Enter never keeps.
    rig.press_at("<Enter>", c.blocked_until);
    assert!(matches!(rig.app().mode, UiMode::Countdown(_)));
    assert_eq!(backend.calls().len(), 1);
    rig.press_at("y", c.blocked_until);
    assert_eq!(rig.status(), "Kept the new layout.");
}

#[test]
fn a_failed_apply_that_changed_the_screens_is_reverted() {
    let backend = Fake::demo().then(Next::Fails {
        stderr: "xrandr: Configure crtc 2 failed\n",
        changes: true,
    });
    let mut rig = Rig::new(&backend, Settings::default());
    let before = backend.query().unwrap();
    rig.press("3<A-l>a<Enter>");
    assert_eq!(backend.calls().len(), 2, "apply, then revert");
    assert_eq!(backend.query().unwrap(), before);
    let message = rig.message();
    assert!(message.starts_with("Apply failed"), "{message}");
    assert!(
        message.contains("xrandr: Configure crtc 2 failed"),
        "{message}"
    );
    assert!(
        message.contains("Reverted to the previous layout."),
        "{message}"
    );
    assert_eq!(rig.app().pending().len(), 1, "the edit is still pending");
    rig.press("<Esc>");
    assert_eq!(rig.app().mode, UiMode::Normal);
}

#[test]
fn a_failed_apply_that_changed_nothing_is_not_reverted() {
    let backend = Fake::demo().then(Next::Fails {
        stderr: "xrandr: cannot find mode\n",
        changes: false,
    });
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    assert_eq!(backend.calls().len(), 1);
    assert!(rig.message().contains("Nothing changed."));

    let backend = Fake::demo().then(Next::Breaks);
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    assert!(
        rig.message()
            .contains("Could not run xrandr: xrandr crashed")
    );
}

#[test]
fn verification_catches_what_xrandr_ignored() {
    // xrandr exits 0 but skips DP-1-3, which was to be turned on; eDP-1 did move.
    let backend = Fake::demo().then(Next::Skips("DP-1-3"));
    let mut rig = Rig::new(&backend, Settings::default());
    let before = backend.query().unwrap();
    rig.press("3<A-l>4 a<Enter>");
    assert_eq!(backend.calls().len(), 2, "apply, then revert");
    assert_eq!(backend.query().unwrap(), before);
    let message = rig.message();
    assert!(
        message.contains("xrandr: warning: output DP-1-3 not found; ignoring"),
        "{message}"
    );
    assert!(
        message.contains("DP-1-3 is off; it should be on."),
        "{message}"
    );
    assert!(
        message.contains("Reverted to the previous layout."),
        "{message}"
    );
}

#[test]
fn verification_catches_an_ignored_turn() {
    // xrandr exits 0 but skips eDP-1, whose only change is a turn: the rectangle stays the same.
    let backend = Fake::demo().then(Next::Skips("eDP-1"));
    let mut rig = Rig::new(&backend, Settings::default());
    let before = backend.query().unwrap();
    rig.press("3:rotate inverted<Enter>a<Enter>");
    assert_eq!(backend.calls().len(), 1, "nothing to revert");
    assert_eq!(backend.query().unwrap(), before);
    let message = rig.message();
    assert!(message.starts_with("Apply failed"), "{message}");
    assert!(
        message.contains("eDP-1 is normal instead of inverted."),
        "{message}"
    );
    assert!(message.contains("Nothing changed."), "{message}");
    assert_eq!(rig.app().pending().len(), 1, "the edit is still pending");
}

#[test]
fn a_hangup_during_the_countdown_reverts_then_quits() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    rig.signal.store(true, Ordering::SeqCst);
    assert!(rig.session.has_work());
    rig.session.perform(&mut rig.input);
    assert_eq!(backend.calls().len(), 2);
    assert_eq!(edp_x(&backend), 2240);
    assert!(rig.session.quit);

    // Without an apply waiting, a signal just quits.
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.signal.store(true, Ordering::SeqCst);
    rig.session.perform(&mut rig.input);
    assert!(rig.session.quit);
    assert!(backend.calls().is_empty());
}

#[test]
fn leaving_the_loop_reverts_an_unanswered_apply() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    assert!(rig.session.awaiting_answer());
    rig.session.revert_if_waiting();
    assert_eq!(backend.calls().len(), 2);
    assert_eq!(edp_x(&backend), 2240);
}

#[test]
fn revert_sh_is_written_before_applying() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("outlay-apply-{}", std::process::id()));
    let path = dir.join("outlay").join("revert.sh");
    let backend = Fake::demo();
    let settings = Settings {
        revert_file: Some(path.clone()),
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    let before = backend.query().unwrap();
    rig.press("3<A-l>a<Enter>");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("#!/bin/sh\n"), "{text}");
    assert_eq!(text, command::revert_script(&Plan::restore(&before)));
    assert!(
        text.ends_with(
            "\nxrandr --output HDMI-1-0 --mode 0x1c3 --pos 0x360 --rotate normal --reflect normal --transform none \
             --output DP-1-2 --primary --mode 0x1cb --pos 1920x0 --rotate normal --reflect normal --transform none \
             --output eDP-1 --mode 0x1cf --pos 2240x1440 --rotate normal --reflect normal --transform none \
             --output DP-1-3 --off\n"
        ),
        "{text}"
    );
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    rig.press_at("n", rig.countdown().blocked_until);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_zero_timeout_keeps_at_once() {
    let backend = Fake::demo();
    let settings = Settings {
        revert_seconds: 0,
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    rig.press("3<A-l>a<Enter>");
    assert_eq!(rig.app().mode, UiMode::Normal);
    assert_eq!(rig.status(), "Kept the new layout.");
    assert_eq!(edp_x(&backend), 2250);
}

/// A scratch directory for a hook that counts its runs; removed on drop.
struct Counter {
    dir: PathBuf,
}

const BROKEN_HOOK: &str = "echo no wallpaper >&2; exit 4";
const BROKEN_TEXT: &str = "post_apply `echo no wallpaper >&2; exit 4` failed: no wallpaper.";

impl Counter {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("outlay-hooks-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Counter { dir }
    }

    /// A counting hook and one that always fails.
    fn settings(&self) -> Settings {
        Settings {
            hooks: vec![
                format!("echo x >> '{}/count'", self.dir.display()),
                BROKEN_HOOK.to_owned(),
            ],
            ..Settings::default()
        }
    }

    fn runs(&self) -> usize {
        std::fs::read_to_string(self.dir.join("count")).map_or(0, |t| t.lines().count())
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn hooks_run_once_the_apply_checks_out_and_not_again_on_keep() {
    let counter = Counter::new("keep");
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, counter.settings());
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(counter.runs(), 1, "before the countdown");
    // The fake is simulated, which the status says first.
    assert_eq!(
        rig.status(),
        format!("Simulated: nothing was sent to the displays. {BROKEN_TEXT}"),
        "shown during the countdown"
    );

    rig.press_at("y", rig.countdown().blocked_until);
    assert_eq!(rig.status(), "Kept the new layout.");
    assert_eq!(counter.runs(), 1, "keeping changes nothing");
}

#[test]
fn hooks_run_again_after_every_revert() {
    let revert = |rig: &mut Rig, how: &str| match how {
        "timeout" => {
            let c = rig.countdown();
            rig.session.tick(c.deadline);
            rig.session.perform(&mut rig.input);
        }
        "signal" => {
            rig.signal.store(true, Ordering::SeqCst);
            rig.session.perform(&mut rig.input);
        }
        "exit" => rig.session.revert_if_waiting(),
        keys => rig.press_at(keys, rig.countdown().blocked_until),
    };
    for how in ["timeout", "n", "<Esc>", "<C-c>", "signal", "exit"] {
        let counter = Counter::new(&how.replace(['<', '>'], ""));
        let backend = Fake::demo();
        let mut rig = Rig::new(&backend, counter.settings());
        rig.press("3<A-l>a<Enter>");
        revert(&mut rig, how);
        assert_eq!(backend.calls().len(), 2, "{how} reverts");
        assert_eq!(
            counter.runs(),
            2,
            "{how}: after the apply and after the revert"
        );
        if how != "exit" {
            let status = rig.status();
            assert!(
                status.contains("Your edits are still pending."),
                "{how}: {status}"
            );
            assert!(status.ends_with(BROKEN_TEXT), "{how}: {status}");
        }
    }
}

#[test]
fn a_zero_timeout_runs_the_hooks_once() {
    let counter = Counter::new("zero");
    let backend = Fake::demo();
    let settings = Settings {
        revert_seconds: 0,
        ..counter.settings()
    };
    let mut rig = Rig::new(&backend, settings);
    rig.press("3<A-l>a<Enter>");
    assert_eq!(rig.app().mode, UiMode::Normal);
    assert_eq!(counter.runs(), 1);
    assert_eq!(rig.status(), format!("Kept the new layout. {BROKEN_TEXT}"));
}

#[test]
fn hooks_run_after_the_revert_of_a_failed_apply_only() {
    let counter = Counter::new("fails");
    let backend = Fake::demo().then(Next::Fails {
        stderr: "xrandr: Configure crtc 2 failed\n",
        changes: true,
    });
    let mut rig = Rig::new(&backend, counter.settings());
    rig.press("3<A-l>a<Enter>");
    // Not after the apply, which did not check out, but after the revert that follows it.
    assert_eq!(counter.runs(), 1, "after the revert");
    let message = rig.message();
    assert!(
        message.contains("Reverted to the previous layout. | post_apply"),
        "{message}"
    );
    assert!(message.ends_with(BROKEN_TEXT), "{message}");

    let counter = Counter::new("fails-unchanged");
    let backend = Fake::demo().then(Next::Fails {
        stderr: "xrandr: cannot find mode\n",
        changes: false,
    });
    let mut rig = Rig::new(&backend, counter.settings());
    rig.press("3<A-l>a<Enter>");
    assert!(rig.message().contains("Nothing changed."));
    assert_eq!(counter.runs(), 0, "nothing changed, nothing to redraw");
}

#[test]
fn the_countdown_starts_once_the_hooks_are_done() {
    let backend = Fake::demo();
    let settings = Settings {
        hooks: vec!["sleep 0.3".to_owned()],
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    let before = Instant::now();
    rig.press("3<A-l>a<Enter>");
    let c = rig.countdown();
    assert!(
        c.started >= before + Duration::from_millis(300),
        "{:?}",
        c.started - before
    );
    assert_eq!(rig.status(), "Simulated: nothing was sent to the displays.");
}

/// The editor's window is 7. Every apply, the revert's too, moves the focus to window 3, as a
/// changed screen can; the hook writes into the window manager's log.
fn focus_rig<'a>(backend: &'a Fake, wm: &FakeWm) -> Rig<'a> {
    let settings = Settings {
        hooks: vec![wm.hook()],
        wm: Some(wm.wm()),
        ..Settings::default()
    };
    Rig::new(backend, settings)
}

#[test]
fn the_focus_goes_back_to_the_editor_after_the_apply() {
    let wm = FakeWm::start("apply", 7);
    let backend = Fake::demo().on_apply(wm.mover(3));
    let mut rig = focus_rig(&backend, &wm);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(wm.focused(), 7, "y and n go to the editor");
    // After the hooks, which might move it as well.
    assert_eq!(wm.log(), ["get_tree", "hook", "[con_id=7] focus"]);

    rig.press_at("y", rig.countdown().blocked_until);
    assert_eq!(wm.log().len(), 3, "keeping changes nothing");
}

#[test]
fn a_revert_leaves_the_focus_where_it_was() {
    for how in ["n", "timeout", "signal", "exit"] {
        let wm = FakeWm::start(how, 7);
        let backend = Fake::demo().on_apply(wm.mover(3));
        let mut rig = focus_rig(&backend, &wm);
        rig.press("3<A-l>a<Enter>");
        assert_eq!(wm.log().len(), 3, "{how}: the apply");
        match how {
            "n" => rig.press_at("n", rig.countdown().blocked_until),
            "timeout" => {
                // The user went to window 5 to try the layout and did not come back in time.
                wm.set_focus(5);
                rig.wait_until(rig.countdown().deadline);
            }
            "signal" => {
                rig.signal.store(true, Ordering::SeqCst);
                rig.session.perform(&mut rig.input);
            }
            _ => rig.session.revert_if_waiting(),
        }
        assert_eq!(backend.calls().len(), 2, "{how} reverts");
        let after = &wm.log()[3..];
        match how {
            "n" => assert_eq!(after, ["get_tree", "hook", "[con_id=7] focus"]),
            "timeout" => assert_eq!(after, ["get_tree", "hook", "[con_id=5] focus"]),
            // outlay ends: its window may be gone, and the focus is not its business.
            _ => {
                assert_eq!(after, ["hook"], "{how}");
                assert_eq!(wm.focused(), 3, "{how}");
            }
        }
    }
}

#[test]
fn the_focus_goes_back_after_the_revert_of_a_failed_apply() {
    let wm = FakeWm::start("failed", 7);
    let backend = Fake::demo().on_apply(wm.mover(3)).then(Next::Fails {
        stderr: "xrandr: Configure crtc 2 failed\n",
        changes: true,
    });
    let mut rig = focus_rig(&backend, &wm);
    rig.press("3<A-l>a<Enter>");
    assert!(rig.message().starts_with("Apply failed"));
    // The focus from before the apply: the editor, where the report is.
    assert_eq!(wm.log(), ["get_tree", "hook", "[con_id=7] focus"]);
    assert_eq!(wm.focused(), 7);

    let wm = FakeWm::start("unchanged", 7);
    let backend = Fake::demo().then(Next::Fails {
        stderr: "xrandr: cannot find mode\n",
        changes: false,
    });
    let mut rig = focus_rig(&backend, &wm);
    rig.press("3<A-l>a<Enter>");
    assert!(rig.message().contains("Nothing changed."));
    assert_eq!(
        wm.log(),
        ["get_tree"],
        "nothing changed, nothing to put back"
    );
}

#[test]
fn without_a_window_manager_the_apply_goes_on() {
    // The window is gone by the time the focus goes back.
    let wm = FakeWm::start("gone", GONE);
    let backend = Fake::demo();
    let mut rig = focus_rig(&backend, &wm);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(wm.log().last().unwrap(), &format!("[con_id={GONE}] focus"));
    assert_eq!(rig.status(), "Simulated: nothing was sent to the displays.");

    // Nothing listens on the socket.
    let settings = Settings {
        wm: Some(Wm::new(std::env::temp_dir().join("outlay-no-such-socket"))),
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(rig.status(), "Simulated: nothing was sent to the displays.");
}

/// The editor runs in the fake Hyprland's floating window. Every apply, the revert's too,
/// turns the window's screen.
fn refit_rig<'a>(backend: &'a Fake, hypr: &FakeHyprland) -> Rig<'a> {
    let settings = Settings {
        wm: Some(hypr.wm()),
        ..Settings::default()
    };
    Rig::new(backend, settings)
}

#[test]
fn the_editors_window_takes_the_same_share_of_a_turned_screen() {
    let hypr = FakeHyprland::start("turn");
    let backend = Fake::demo().on_apply(hypr.turner());
    let mut rig = refit_rig(&backend, &hypr);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(
        hypr.window(),
        [2064, 71, 1632, 918],
        "85% of the screen lying down, in the middle"
    );
    assert_eq!(
        hypr.log(),
        [
            // Before the apply: the window and its screen.
            "activewindow",
            "monitors",
            // After it.
            "clients",
            "monitors",
            "resize 1632 918",
            "move 2064 71"
        ]
    );

    rig.press_at("y", rig.countdown().blocked_until);
    assert_eq!(hypr.log().len(), 6, "keeping changes nothing");
    assert_eq!(hypr.window(), [2064, 71, 1632, 918]);
}

#[test]
fn a_revert_puts_the_editors_window_back() {
    for how in ["n", "timeout", "signal", "exit"] {
        let hypr = FakeHyprland::start(how);
        let backend = Fake::demo().on_apply(hypr.turner());
        let mut rig = refit_rig(&backend, &hypr);
        rig.press("3<A-l>a<Enter>");
        assert_eq!(hypr.window(), [2064, 71, 1632, 918], "{how}: the apply");
        match how {
            "n" => rig.press_at("n", rig.countdown().blocked_until),
            "timeout" => {
                // The user dragged the window aside to look at the layout.
                hypr.set_window([1930, 10, 1632, 918]);
                rig.wait_until(rig.countdown().deadline);
            }
            "signal" => {
                rig.signal.store(true, Ordering::SeqCst);
                rig.session.perform(&mut rig.input);
            }
            _ => rig.session.revert_if_waiting(),
        }
        assert_eq!(backend.calls().len(), 2, "{how} reverts");
        assert_eq!(hypr.window(), [2001, 127, 918, 1632], "{how}: where it was");
        assert_eq!(
            hypr.log()[6..],
            ["clients", "monitors", "resize 918 1632", "move 2001 127"],
            "{how}"
        );
    }
}

#[test]
fn a_failed_apply_refits_only_when_the_screens_changed() {
    let hypr = FakeHyprland::start("failed");
    let backend = Fake::demo().on_apply(hypr.turner()).then(Next::Fails {
        stderr: "xrandr: Configure crtc 2 failed\n",
        changes: true,
    });
    let mut rig = refit_rig(&backend, &hypr);
    rig.press("3<A-l>a<Enter>");
    assert!(rig.message().starts_with("Apply failed"));
    // The apply turned the screen and the revert turned it back: the window is where it was,
    // so nothing is sent.
    assert_eq!(
        hypr.log(),
        ["activewindow", "monitors", "clients", "monitors"]
    );
    assert_eq!(hypr.window(), [2001, 127, 918, 1632]);

    let hypr = FakeHyprland::start("unchanged");
    let backend = Fake::demo().then(Next::Fails {
        stderr: "xrandr: cannot find mode\n",
        changes: false,
    });
    let mut rig = refit_rig(&backend, &hypr);
    rig.press("3<A-l>a<Enter>");
    assert!(rig.message().contains("Nothing changed."));
    assert_eq!(hypr.log(), ["activewindow", "monitors"], "nothing to refit");
}

#[test]
fn only_the_editors_floating_window_is_refitted() {
    // A tiled window is the window manager's business.
    let hypr = FakeHyprland::start("tiled");
    hypr.tile();
    let backend = Fake::demo().on_apply(hypr.turner());
    let mut rig = refit_rig(&backend, &hypr);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(hypr.log(), ["activewindow"]);

    // The window is closed while the countdown runs: the revert finds none.
    let hypr = FakeHyprland::start("closed");
    let backend = Fake::demo().on_apply(hypr.turner());
    let mut rig = refit_rig(&backend, &hypr);
    rig.press("3<A-l>a<Enter>");
    hypr.close();
    rig.session.revert_if_waiting();
    assert_eq!(hypr.log()[6..], ["clients"]);

    // `outlay apply` and `outlay watch` have no window of their own.
    let hypr = FakeHyprland::start("apply");
    let backend = Fake::demo().on_apply(hypr.turner());
    let settings = apply_settings(Settings {
        wm: Some(hypr.wm()),
        ..Settings::default()
    });
    let mut rig = Rig::new(&backend, settings);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert!(hypr.log().is_empty(), "{:?}", hypr.log());

    // Nothing listens on the socket.
    let settings = Settings {
        wm: Some(Wm::hyprland(
            std::env::temp_dir().join("outlay-no-such-hyprland"),
        )),
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    assert_eq!(rig.status(), "Simulated: nothing was sent to the displays.");
}

#[test]
fn the_window_manager_says_why_the_focus_did_not_move() {
    let wm = FakeWm::start("client", 7);
    assert_eq!(wm.wm().focused().unwrap(), Focus::Container(7));
    wm.wm().focus(&Focus::Container(9)).unwrap();
    assert_eq!(wm.wm().focused().unwrap(), Focus::Container(9));
    let err = wm.wm().focus(&Focus::Container(GONE)).unwrap_err();
    assert_eq!(err.to_string(), "No matching node.");
    assert_eq!(
        wm.log(),
        [
            "get_tree",
            "[con_id=9] focus",
            "get_tree",
            "[con_id=404] focus"
        ]
    );
}

#[test]
fn applying_without_changes_re_applies_the_live_layout() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    let before = backend.query().unwrap();
    rig.press("a");
    let UiMode::ConfirmApply(plan) = &rig.app().mode else {
        panic!()
    };
    assert_eq!(
        plan.changes,
        ["No changes: this re-applies the current layout."]
    );
    rig.press("<Enter>");
    rig.press_at("y", rig.countdown().blocked_until);
    assert_eq!(rig.status(), "Kept the new layout.");
    assert_eq!(backend.query().unwrap(), before);
}

#[test]
fn errors_block_the_apply() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3:pos 20000 0<Enter>a");
    let UiMode::ConfirmApply(plan) = &rig.app().mode else {
        panic!()
    };
    assert_eq!(plan.errors.len(), 1, "{:?}", plan.errors);
    assert!(plan.errors[0].contains("screen maximum"));
    rig.press("<Enter>");
    assert!(matches!(rig.app().mode, UiMode::ConfirmApply(_)));
    assert_eq!(rig.status(), "Fix the errors before applying.");
    assert!(backend.calls().is_empty());
    rig.press("<Esc>");
    assert_eq!(rig.app().mode, UiMode::Normal);
}

#[test]
fn y_copies_the_portable_command() {
    let backend = Fake::demo();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>y");
    let expected = command::command_line(&command::portable_argv(&Plan::pending(
        &rig.app().layout,
        &rig.app().snap,
    )));
    let out = String::from_utf8(rig.session.outbox.clone()).unwrap();
    assert_eq!(out, outlay::tui::session::osc52(&expected));
    assert!(
        expected.contains("--mode 1920x1080 --rate 165.01 --pos 2250x1440"),
        "{expected}"
    );
    assert!(backend.calls().is_empty(), "copying applies nothing");
}

#[test]
fn the_watch_re_queries_and_never_applies() {
    let backend = Fake::demo();
    let mut rig = Rig::watching(&backend, Settings::default());
    let start = rig.app().now;
    let (probes, _) = backend.reads();
    let at = |rounds: u32| start + WATCH_INTERVAL * rounds;

    rig.wait_until(start + Duration::from_secs(1));
    assert_eq!(backend.reads(), (probes, 0), "not yet");
    rig.wait_until(at(1));
    assert_eq!(backend.reads(), (probes, 1), "a re-query, not a probe");
    assert_eq!(rig.status(), "", "nothing changed, nothing to say");

    let live = backend.query().unwrap();
    backend.inner.set_state(unplugged(&live, "DP-1-3"));
    rig.wait_until(at(2));
    assert_eq!(rig.status(), "DP-1-3 disconnected.");
    let dp13 = ix(&rig.app().layout, "DP-1-3");
    assert_eq!(rig.app().layout.numbers[dp13], None);

    backend.inner.set_state(live);
    rig.wait_until(at(3));
    assert_eq!(rig.status(), "DP-1-3 connected: Space turns it on.");
    assert_eq!(rig.app().layout.numbers[dp13], Some(4));
    assert_eq!(rig.app().focus, dp13);
    assert_eq!(backend.reads().1, 3);
    assert!(backend.calls().is_empty(), "the watch applies nothing");
    assert!(rig.app().pending().is_empty());

    // R is a full probe.
    let (probes, requeries) = backend.reads();
    rig.press("R");
    assert_eq!(backend.reads(), (probes + 1, requeries));
    assert_eq!(rig.status(), "No display changes.");
}

#[test]
fn the_watch_waits_while_the_countdown_runs() {
    let backend = Fake::demo();
    let mut rig = Rig::watching(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    let c = rig.countdown();
    let reads = backend.reads();
    let mut now = c.started;
    while now + Duration::from_millis(250) < c.deadline {
        now += Duration::from_millis(250);
        rig.wait_until(now);
    }
    assert_eq!(backend.reads(), reads, "no reads during the countdown");
    assert!(matches!(rig.app().mode, UiMode::Countdown(_)));

    rig.press_at("y", now);
    assert_eq!(rig.status(), "Kept the new layout.");
    rig.wait_until(now + Duration::from_millis(250));
    assert_eq!(
        backend.reads().1,
        reads.1 + 1,
        "the watch goes on after the answer"
    );
    assert_eq!(rig.status(), "Kept the new layout.");
}

#[test]
fn a_dock_plugged_in_brings_its_displays_and_keeps_the_edits() {
    let path = format!(
        "{}/tests/fixtures/xrandr/dock-mst-3.txt",
        env!("CARGO_MANIFEST_DIR")
    );
    let docked = FixtureBackend::from_file(path.as_ref())
        .unwrap()
        .query()
        .unwrap();
    let mut undocked = docked.clone();
    undocked.outputs.retain(|o| !o.name.starts_with("DP-2."));
    let backend = Fake::new(FixtureBackend::new(undocked));
    let mut rig = Rig::watching(&backend, Settings::default());
    assert_eq!(rig.app().snap.numbered().len(), 1, "the laptop alone");
    rig.press("o");
    let edp = ix(&rig.app().layout, "eDP-1");
    let rotated = rig.app().layout.outputs[edp].rotation;
    assert_ne!(rotated, Rotation::Normal);

    backend.inner.set_state(docked);
    let now = rig.app().now + WATCH_INTERVAL;
    rig.wait_until(now);

    let layout = &rig.app().layout;
    let number = |name: &str| layout.numbers[ix(layout, name)];
    assert_eq!(number("eDP-1"), Some(1), "the laptop keeps its number");
    assert_eq!(number("DP-2.1"), Some(2));
    assert_eq!(number("DP-2.2"), Some(3));
    assert_eq!(number("DP-2.3"), Some(4));
    let edp = ix(layout, "eDP-1");
    assert_eq!(layout.outputs[edp].rotation, rotated, "the edit survives");
    assert!(
        layout.is_enabled(ix(layout, "DP-2.1")),
        "on, as xrandr says"
    );
    assert!(layout.is_enabled(ix(layout, "DP-2.2")));
    assert_eq!(
        rig.app().focus,
        ix(layout, "DP-2.3"),
        "focus goes to the display that is off"
    );
    assert_eq!(
        rig.status(),
        "DP-2.1, DP-2.2 and DP-2.3 connected: Space turns DP-2.3 on."
    );
    assert!(backend.calls().is_empty());

    rig.press("u");
    assert!(
        rig.app().pending().is_empty(),
        "the undo survives: {:?}",
        rig.app().pending()
    );
    rig.press("<C-r>");
    let layout = &rig.app().layout;
    assert_eq!(layout.outputs[ix(layout, "eDP-1")].rotation, rotated);
}

// --- Wayland ----------------------------------------------------------------------------------

fn edp(backend: &Fake) -> outlay::model::ActiveConfig {
    let snap = backend.query().unwrap();
    snap.outputs[snap.find("eDP-1").unwrap()]
        .active
        .clone()
        .unwrap()
}

#[test]
fn a_wayland_layout_is_kept() {
    let backend = Fake::wayland();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1<lt><lt>a");
    let UiMode::ConfirmApply(preview) = &rig.app().mode else {
        panic!("no confirmation: {:?}", rig.app().mode)
    };
    assert_eq!(
        preview.changes,
        ["eDP-1  pos 2480,1440 → 2240,1440, scale 200% → 150%"]
    );
    assert!(
        preview
            .command
            .starts_with("wlr-randr --output eDP-1 --on ")
    );
    rig.press("<Enter>");
    let c = rig.countdown();
    assert_eq!(edp(&backend).scaling, Scaling::Logical(1.5));
    rig.press_at("y", c.blocked_until);
    assert_eq!(rig.status(), "Kept the new layout.");
    assert!(rig.app().pending().is_empty());
    assert_eq!(backend.calls().len(), 1);
}

#[test]
fn a_wayland_layout_reverts_without_an_answer() {
    let backend = Fake::wayland();
    let before = backend.query().unwrap();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1<lt><lt>a<Enter>");
    let c = rig.countdown();
    rig.wait_until(c.deadline);
    let calls = backend.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1], Plan::restore(&before));
    assert_eq!(backend.query().unwrap(), before);
    assert_eq!(rig.app().pending().len(), 1, "the edit is still pending");
}

#[test]
fn a_wayland_reflection_in_y_is_applied_as_flipped_180() {
    // Wayland reflects only in x: the editor stores `reflect y` as `flipped-180`, which goes out
    // and reads back as such.
    let backend = Fake::wayland();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1:reflect y<Enter>a<Enter>");
    let c = rig.countdown();
    let live = edp(&backend);
    assert_eq!(
        (live.rotation, live.reflection),
        (Rotation::Inverted, Reflection::X)
    );
    rig.press_at("y", c.blocked_until);
    assert_eq!(rig.status(), "Kept the new layout.");
}

#[test]
fn a_wayland_reflection_in_y_verifies_as_the_same_picture() {
    // The editor never sends `reflect y` to Wayland (see above), so send it as a plan from
    // elsewhere could: the compositor shows it as `flipped-180`, and the check after the apply
    // must take that for the picture asked for.
    let backend = Fake::wayland();
    let live = backend.query().unwrap();
    let mut rig = Rig::new(&backend, Settings::default());
    let mut layout = rig.app().layout.clone();
    let i = live.find("eDP-1").unwrap();
    layout.outputs[i].reflection = Reflection::Y;
    let plan = Plan::pending(&layout, &live);
    let on = plan.find("eDP-1").unwrap().on.as_ref().unwrap();
    assert_eq!(
        (on.rotation, on.reflection),
        (Rotation::Normal, Reflection::Y)
    );
    rig.session
        .push(Effect::Apply(ApplyRequest { plan, layout }));
    rig.session.perform(&mut rig.input);
    let c = rig.countdown();
    let live = edp(&backend);
    assert_eq!(
        (live.rotation, live.reflection),
        (Rotation::Inverted, Reflection::X)
    );
    rig.press_at("y", c.blocked_until);
    assert_eq!(rig.status(), "Kept the new layout.");
}

#[test]
fn a_rejected_test_blocks_the_popup_and_the_apply() {
    let backend = Fake::wayland().answering(Verdict::Rejected(
        "The compositor rejects this layout.".into(),
    ));
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1<lt><lt>a");
    let UiMode::ConfirmApply(preview) = &rig.app().mode else {
        panic!("no confirmation")
    };
    assert_eq!(preview.errors, ["The compositor rejects this layout."]);
    rig.press("<Enter>");
    assert_eq!(rig.status(), "Fix the errors before applying.");
    assert!(backend.calls().is_empty());

    // `outlay apply` asks for the apply directly; the session tests the plan itself.
    let dir = std::env::temp_dir().join(format!("outlay-apply-wl-{}", std::process::id()));
    let path = dir.join("revert.sh");
    let backend = Fake::wayland().answering(Verdict::Rejected(
        "The compositor rejects this layout.".into(),
    ));
    let settings = Settings {
        revert_file: Some(path.clone()),
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    rig.press("1<lt><lt>");
    let app = rig.app();
    let plan = Plan::pending(&app.layout, &app.snap);
    let layout = app.layout.clone();
    rig.session
        .push(Effect::Apply(ApplyRequest { plan, layout }));
    rig.session.perform(&mut rig.input);
    assert_eq!(
        rig.message(),
        "Apply failed: The compositor rejects this layout. | Nothing changed."
    );
    assert!(backend.calls().is_empty());
    assert!(!path.exists(), "no revert.sh for an apply that never ran");
}

#[test]
fn a_scale_the_compositor_rounds_is_adopted() {
    let backend = Fake::wayland().then(Next::Rounds(0.004));
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1<lt><lt>a<Enter>");
    let c = rig.countdown();
    assert_eq!(edp(&backend).scaling, Scaling::Logical(1.504));
    rig.press_at("y", c.blocked_until);
    let app = rig.app();
    assert_eq!(
        app.layout.outputs[ix(&app.layout, "eDP-1")].scaling,
        Scaling::Logical(1.504),
        "the scale the display has now"
    );
    assert!(app.pending().is_empty());
}

#[test]
fn a_scale_that_came_out_different_is_a_mismatch() {
    let backend = Fake::wayland().then(Next::Rounds(0.25));
    let before = backend.query().unwrap();
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1<lt><lt>a<Enter>");
    let message = rig.message();
    assert!(
        message.contains("eDP-1 is at 175% instead of 150%."),
        "{message}"
    );
    assert!(
        message.ends_with("Reverted to the previous layout."),
        "{message}"
    );
    assert_eq!(backend.query().unwrap(), before);
}

#[test]
fn a_cancelled_wayland_apply_says_so_in_its_own_words() {
    let backend = Fake::wayland().then(Next::Fails {
        stderr: "The outputs changed while applying.\n",
        changes: false,
    });
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("1<lt><lt>a<Enter>");
    let message = rig.message();
    assert!(
        message.starts_with("Apply failed: The outputs changed while applying. | "),
        "{message}"
    );
    assert!(message.ends_with(" | Nothing changed."), "{message}");
    assert!(!message.contains("xrandr"), "{message}");
}

#[test]
fn the_wayland_revert_sh_hands_the_state_to_outlay_restore() {
    let dir = std::env::temp_dir().join(format!("outlay-revert-wl-{}", std::process::id()));
    let path = dir.join("revert.sh");
    let program = env!("CARGO_BIN_EXE_outlay");
    let backend = Fake::wayland();
    let before = backend.query().unwrap();
    let settings = Settings {
        revert_file: Some(path.clone()),
        restore_program: Some(program.into()),
        ..Settings::default()
    };
    let mut rig = Rig::new(&backend, settings);
    rig.press("1<lt><lt>a<Enter>");
    let text = std::fs::read_to_string(&path).unwrap();
    let capture = outlay::wayland::capture::write(&before);
    assert_eq!(
        text,
        format!(
            "#!/bin/sh\n# Written by outlay {} before an apply. It restores the layout from \
             before it.\nexec '{program}' restore - <<'OUTLAY-CAPTURE'\n{capture}OUTLAY-CAPTURE\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    // The shell hands the capture over unchanged.
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(text.replace(&format!("exec '{program}' restore -"), "cat"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), capture);
    assert_eq!(
        outlay::wayland::capture::parse(&capture).unwrap(),
        before,
        "it reads back as the state from before"
    );
    rig.press_at("n", rig.countdown().blocked_until);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Settings with a `revert.sh` in a scratch directory of its own; the directory goes on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("outlay-apply-{tag}-{}", std::process::id()));
        Scratch { dir }
    }

    fn revert_file(&self) -> PathBuf {
        self.dir.join("revert.sh")
    }

    fn settings(&self) -> Settings {
        Settings {
            revert_file: Some(self.revert_file()),
            ..Settings::default()
        }
    }

    fn hint(&self) -> String {
        format!("Run {} to restore it.", self.revert_file().display())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_declined_revert_that_was_ignored_says_so() {
    let scratch = Scratch::new("ignored");
    let backend = Fake::demo().then(Next::Works).then(Next::Ignores);
    let mut rig = Rig::new(&backend, scratch.settings());
    rig.press("3<A-l>a<Enter>");
    rig.press_at("n", rig.countdown().blocked_until);
    assert_eq!(backend.calls().len(), 2, "the revert was sent");
    assert_eq!(edp_x(&backend), 2250, "and ignored");
    assert_eq!(
        rig.app().mode,
        UiMode::Message(Message {
            title: "Revert failed".to_owned(),
            lines: vec![
                "The revert did not restore everything:".to_owned(),
                "  eDP-1 is at 1920x1080+2250+1440 instead of 1920x1080+2240+1440.".to_owned(),
                scratch.hint(),
            ],
        })
    );
    assert!(!rig.status().contains("Reverted"), "{}", rig.status());
    assert!(!rig.session.awaiting_answer());
    assert!(!rig.session.kept);
    assert_eq!(
        rig.session.panic_revert(),
        Some(scratch.revert_file().as_path()),
        "a panic still runs revert.sh"
    );
    // The editor shows what the screens show.
    let snap = &rig.app().snap;
    let edp = snap.outputs[snap.find("eDP-1").unwrap()]
        .active
        .as_ref()
        .unwrap();
    assert_eq!(edp.pos.x, 2250);
}

#[test]
fn a_revert_that_xrandr_refuses_says_how_to_restore() {
    let scratch = Scratch::new("refused");
    let backend = Fake::demo().then(Next::Works).then(Next::Fails {
        stderr: "xrandr: Configure crtc 0 failed\n",
        changes: false,
    });
    let mut rig = Rig::new(&backend, scratch.settings());
    rig.press("3<A-l>a<Enter>");
    rig.press_at("n", rig.countdown().blocked_until);
    assert_eq!(
        rig.message(),
        format!(
            "Revert failed: The revert failed: xrandr: Configure crtc 0 failed. | {}",
            scratch.hint()
        )
    );
}

#[test]
fn a_partial_revert_names_what_stayed() {
    // DP-1-3 is turned on and eDP-1 moved; the revert skips DP-1-3, so only eDP-1 comes back.
    let scratch = Scratch::new("partial");
    let backend = Fake::demo().then(Next::Works).then(Next::Skips("DP-1-3"));
    let mut rig = Rig::new(&backend, scratch.settings());
    rig.press("3<A-l>4 a<Enter>");
    let c = rig.countdown();
    rig.wait_until(c.deadline);
    assert_eq!(edp_x(&backend), 2240);
    assert_eq!(
        rig.message(),
        format!(
            "Revert failed: The revert did not restore everything: |   DP-1-3 is still on. | {}",
            scratch.hint()
        )
    );
}

#[test]
fn a_revert_that_cannot_be_read_back_is_not_called_done() {
    let scratch = Scratch::new("unread");
    let backend = Fake::demo().then(Next::Works).then(Next::Unread);
    let mut rig = Rig::new(&backend, scratch.settings());
    rig.press("3<A-l>a<Enter>");
    let c = rig.countdown();
    rig.wait_until(c.deadline);
    assert_eq!(edp_x(&backend), 2240, "the revert itself worked");
    assert_eq!(
        rig.message(),
        format!(
            "Revert failed: The revert ran, but the state could not be read back: the display \
             server hung up. | {}",
            scratch.hint()
        )
    );
    assert!(!rig.status().contains("Reverted"), "{}", rig.status());
}

#[test]
fn a_display_unplugged_during_the_revert_is_named() {
    // No revert can bring it back, so the rest counts as restored.
    let scratch = Scratch::new("unplugged");
    let backend = Fake::wayland()
        .then(Next::Works)
        .then(Next::Unplugs("eDP-1"));
    let mut rig = Rig::new(&backend, scratch.settings());
    rig.press("1<lt><lt>a<Enter>");
    rig.press_at("n", rig.countdown().blocked_until);
    assert_eq!(rig.app().mode, UiMode::Normal);
    assert_eq!(
        rig.status(),
        "Reverted to the previous layout. Your edits are still pending. eDP-1 was unplugged, so \
         it is not back."
    );
    assert!(
        rig.app().snap.find("eDP-1").is_none(),
        "the editor saw it go"
    );
    assert_eq!(rig.session.panic_revert(), None);
}

#[test]
fn a_panned_primary_is_primary_again_after_a_revert() {
    // eDP-1 has panning, so outlay leaves it alone, but it is primary. Make HDMI-1 primary and
    // decline: the revert gives eDP-1 the primary back.
    let scratch = Scratch::new("panned-primary");
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/xrandr/panning.txt"
    );
    let backend = Fake::new(FixtureBackend::from_file(std::path::Path::new(path)).unwrap());
    let before = backend.query().unwrap();
    let (edp, hdmi) = (
        before.find("eDP-1").unwrap(),
        before.find("HDMI-1").unwrap(),
    );
    assert!(before.outputs[edp].primary && before.outputs[edp].has_panning());
    let mut rig = Rig::new(&backend, scratch.settings());
    let n = rig.app().layout.numbers[hdmi].unwrap();
    rig.press(&format!("{n}pa<Enter>"));
    let c = rig.countdown();
    assert!(backend.query().unwrap().outputs[hdmi].primary);
    rig.press_at("n", c.blocked_until);
    assert!(
        rig.status().starts_with("Reverted to the previous layout."),
        "{:?} {}",
        rig.app().mode,
        rig.status()
    );
    let after = backend.query().unwrap();
    assert!(after.outputs[edp].primary);
    assert!(!after.outputs[hdmi].primary);
    assert_eq!(
        backend.calls_argv()[1].last().map(String::as_str),
        Some("--primary")
    );
}

#[test]
fn a_failed_revert_on_a_signal_is_reported_before_quitting() {
    let backend = Fake::demo().then(Next::Works).then(Next::Ignores);
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    rig.session.drawn();
    rig.signal.store(true, Ordering::SeqCst);
    rig.session.perform(&mut rig.input);
    assert!(rig.session.quit);
    assert!(
        rig.message().starts_with("Revert failed: "),
        "{}",
        rig.message()
    );
    assert!(
        rig.session.unseen_report().is_some(),
        "printed on the way out"
    );

    // Ctrl-C in the countdown reverts and quits the same way.
    let backend = Fake::demo().then(Next::Works).then(Next::Ignores);
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    rig.countdown();
    rig.session.drawn();
    rig.press_at("<C-c>", rig.countdown().blocked_until);
    assert!(rig.session.quit);
    assert!(
        rig.message().starts_with("Revert failed: "),
        "{}",
        rig.message()
    );
    assert!(
        rig.session.unseen_report().is_some(),
        "printed on the way out"
    );
}

#[test]
fn a_report_already_on_screen_is_not_printed_on_the_way_out() {
    // An "Apply failed" report left open, then a SIGTERM: it is not news.
    let backend = Fake::demo().then(Next::Fails {
        stderr: "Configure crtc 2 failed\n",
        changes: false,
    });
    let mut rig = Rig::new(&backend, Settings::default());
    rig.press("3<A-l>a<Enter>");
    assert!(
        rig.message().starts_with("Apply failed: "),
        "{}",
        rig.message()
    );
    assert!(rig.session.unseen_report().is_some(), "not drawn yet");
    rig.session.drawn();
    assert!(rig.session.unseen_report().is_none());
    rig.signal.store(true, Ordering::SeqCst);
    rig.session.perform(&mut rig.input);
    assert!(rig.session.quit);
    assert!(
        rig.message().starts_with("Apply failed: "),
        "{}",
        rig.message()
    );
    assert!(rig.session.unseen_report().is_none());
}

#[test]
fn a_failed_apply_and_a_failed_revert_make_one_report() {
    let scratch = Scratch::new("both");
    let backend = Fake::demo()
        .then(Next::Fails {
            stderr: "Configure crtc 2 failed\n",
            changes: true,
        })
        .then(Next::Ignores);
    let mut rig = Rig::new(&backend, scratch.settings());
    rig.press("3<A-l>a<Enter>");
    assert_eq!(backend.calls().len(), 2, "apply, then revert");
    assert_eq!(
        rig.message(),
        format!(
            "Apply failed: xrandr reported an error. | xrandr: Configure crtc 2 failed | The revert \
             did not restore everything: |   eDP-1 is at 1920x1080+2250+1440 instead of \
             1920x1080+2240+1440. | {}",
            scratch.hint()
        )
    );
    assert!(!rig.session.awaiting_answer());
}

#[test]
fn a_report_prints_its_lines_and_fails_with_its_title() {
    let message = Message {
        title: "Revert failed".to_owned(),
        lines: vec![
            "The revert did not restore everything:".to_owned(),
            "  DP-1-3 is still on.".to_owned(),
            "Run ~/.local/state/outlay/revert.sh to restore it.".to_owned(),
        ],
    };
    let mut out = Vec::new();
    let err = message.print(&mut out);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "The revert did not restore everything:\n  DP-1-3 is still on.\n\
         Run ~/.local/state/outlay/revert.sh to restore it.\n"
    );
    assert_eq!(err.to_string(), "revert failed");
}

/// The report of a Wayland apply the compositor took and ignored: eDP-1's scale 150% and its
/// move to 2240 did not happen.
const IGNORED: &str = "Apply failed: The layout did not come out as asked: |   eDP-1 is at 200% \
                       instead of 150%. |   eDP-1 is at 1440x900+2480+1440 instead of \
                       1920x1200+2240+1440. | Nothing changed.";

#[test]
fn an_ignored_wayland_apply_names_kanshis_profile() {
    let kanshi = FakeKanshi::holding("home");
    let backend = Fake::wayland().then(Next::Ignores);
    let mut rig = Rig::new(&backend, with_kanshi(&kanshi));
    rig.press("1<lt><lt>a<Enter>");
    let holds = "kanshi's profile `home` holds these displays: kanshi set them first, and the \
                 compositor keeps the first program's settings (Hyprland does).";
    assert_eq!(
        rig.message(),
        format!(
            "{IGNORED} | {holds} | Save the layout into `home` (w), then run `kanshictl reload` \
             to let kanshi apply it."
        )
    );
    assert_eq!(kanshi.reloads(), 0, "outlay only says so");
    assert!(!rig.session.awaiting_answer());

    // The editor holds another profile: kanshi switches to it.
    let backend = Fake::wayland().then(Next::Ignores);
    let mut rig = Rig::new(&backend, with_kanshi(&kanshi));
    rig.session.app.profile = Some("nomad".to_owned());
    rig.press("1<lt><lt>a<Enter>");
    assert_eq!(
        rig.message(),
        format!("{IGNORED} | {holds} | Run `kanshictl switch nomad` to let kanshi apply it.")
    );

    // The profile kanshi holds: a switch to it does nothing, a reload applies it again.
    let backend = Fake::wayland().then(Next::Ignores);
    let mut rig = Rig::new(&backend, with_kanshi(&kanshi));
    rig.session.app.profile = Some("home".to_owned());
    rig.press("1<lt><lt>a<Enter>");
    assert_eq!(
        rig.message(),
        format!(
            "{IGNORED} | {holds} | Run `kanshictl reload` to let kanshi apply `home` as saved."
        )
    );
    assert_eq!(kanshi.reloads(), 0);
}

#[test]
fn an_ignored_wayland_apply_without_kanshi_reads_as_before() {
    // No kanshi socket, kanshi not running, and kanshi with no profile applied.
    let idle = Arc::new(FakeKanshi::default());
    let down = Arc::new(FakeKanshi {
        down: true,
        ..FakeKanshi::default()
    });
    for settings in [Settings::default(), with_kanshi(&down), with_kanshi(&idle)] {
        let backend = Fake::wayland().then(Next::Ignores);
        let mut rig = Rig::new(&backend, settings);
        rig.press("1<lt><lt>a<Enter>");
        assert_eq!(rig.message(), IGNORED);
    }
    assert_eq!(idle.reloads() + down.reloads(), 0);

    // A failed run is the compositor's answer, not kanshi's doing.
    let kanshi = FakeKanshi::holding("home");
    let backend = Fake::wayland().then(Next::Fails {
        stderr: "The compositor refused the configuration.\n",
        changes: false,
    });
    let mut rig = Rig::new(&backend, with_kanshi(&kanshi));
    rig.press("1<lt><lt>a<Enter>");
    let message = rig.message();
    assert!(message.ends_with("Nothing changed."), "{message}");
    assert!(!message.contains("kanshi"), "{message}");

    // On X11 there is no kanshi to name.
    let backend = Fake::demo().then(Next::Ignores);
    let mut rig = Rig::new(&backend, with_kanshi(&kanshi));
    rig.press("3<A-l>a<Enter>");
    let message = rig.message();
    assert!(message.ends_with("Nothing changed."), "{message}");
}

// --- Through kanshi -------------------------------------------------------------------------

/// A desk whose kanshi profile `home`, in a config in `scratch`, holds the Wayland demo's
/// displays as they are, after the blocks in `earlier`. `kanshi` gets `home` as its current
/// profile and the config and displays to reload. The settings ask before going through kanshi
/// and write `revert.sh` into `scratch`.
struct Desk {
    kanshi: Arc<FakeKanshi>,
    settings: Settings,
    config: PathBuf,
    /// The config as written.
    old: String,
}

impl Desk {
    fn new(scratch: &Scratch, backend: &Fake, earlier: &str, kanshi: FakeKanshi) -> Self {
        std::fs::create_dir_all(&scratch.dir).unwrap();
        let config = scratch.dir.join("config");
        let old = format!("{earlier}{}", block(backend, &config, "home"));
        std::fs::write(&config, &old).unwrap();
        let kanshi = Arc::new(FakeKanshi {
            current: Mutex::new(Some("home".to_owned())),
            world: Some((config.clone(), Arc::clone(&backend.inner))),
            ..kanshi
        });
        let settings = Settings {
            kanshi: Some(Arc::clone(&kanshi) as Arc<dyn KanshiCtl>),
            kanshi_config: Some(config.clone()),
            kanshi_settle: Duration::from_millis(20),
            restore_program: Some(env!("CARGO_BIN_EXE_outlay").into()),
            ..scratch.settings()
        };
        Desk {
            kanshi,
            settings,
            config,
            old,
        }
    }

    fn config(&self) -> String {
        std::fs::read_to_string(&self.config).unwrap()
    }
}

/// A profile block `name` that holds the displays of `backend` as they are.
fn block(backend: &Fake, config: &std::path::Path, name: &str) -> String {
    let snap = backend.query().unwrap();
    let layout = Layout::from_snapshot(&snap).0;
    kanshi::save(None, config, name, &layout, &snap).1
}

/// The edit the compositor ignores: eDP-1 to 150% and 240 px to the left.
const EDIT: &str = "1<lt><lt>a<Enter>";

/// The holding line of the Phase 2 hint.
fn holds(name: &str) -> String {
    format!(
        "kanshi's profile `{name}` holds these displays: kanshi set them first, and the \
         compositor keeps the first program's settings (Hyprland does)."
    )
}

#[test]
fn kanshi_holds_asks_then_applies_through_kanshi_and_keeps() {
    let scratch = Scratch::new("kanshi-keep");
    let backend = Fake::wayland().then(Next::Ignores);
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    let UiMode::KanshiHolds(plan) = &rig.app().mode else {
        panic!("no question: {:?}", rig.app().mode)
    };
    assert_eq!(plan.profile, "home");
    assert_eq!(plan.old, desk.old);
    assert_eq!(plan.save.path, desk.config);
    assert!(
        plan.save.diff.iter().any(|l| l.starts_with('+')),
        "{:?}",
        plan.save.diff
    );
    let new = plan.save.text.clone();
    assert_eq!(
        desk.config(),
        desk.old,
        "nothing is written before the answer"
    );
    assert_eq!(desk.kanshi.reloads(), 0);
    assert!(!rig.session.awaiting_answer());

    rig.press("<Enter>");
    let c = rig.countdown();
    assert_eq!(desk.config(), new);
    assert_eq!(desk.kanshi.reloads(), 1);
    assert_eq!(
        edp(&backend).scaling,
        Scaling::Logical(1.5),
        "kanshi applied it"
    );
    assert_eq!(edp(&backend).pos.x, 2240);
    assert_eq!(backend.calls().len(), 1, "only the ignored direct apply");

    rig.press_at("y", c.blocked_until);
    assert_eq!(
        rig.status(),
        "Kept the new layout; it is saved in kanshi's profile `home`."
    );
    assert_eq!(rig.app().profile.as_deref(), Some("home"));
    assert!(rig.app().pending().is_empty());
    assert!(rig.session.kept);
    assert_eq!(desk.config(), new, "the profile keeps the layout");
    assert_eq!(desk.kanshi.reloads(), 1);
    assert_eq!(rig.session.panic_revert(), None);
}

#[test]
fn declining_the_kanshi_question_writes_nothing() {
    for answer in ["n", "<Esc>"] {
        let scratch = Scratch::new("kanshi-decline");
        let backend = Fake::wayland().then(Next::Ignores);
        let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
        let mut rig = Rig::new(&backend, desk.settings.clone());
        rig.press(EDIT);
        rig.press(answer);
        assert!(matches!(rig.app().mode, UiMode::Normal), "{answer}");
        assert_eq!(
            rig.status(),
            "Not applied: kanshi's profile `home` holds these displays."
        );
        assert_eq!(rig.app().pending().len(), 1, "the edit is still pending");
        assert_eq!(desk.config(), desk.old);
        assert_eq!(desk.kanshi.reloads(), 0);
        assert!(!scratch.dir.join(KANSHI_BACKUP).exists());
        assert!(!rig.session.awaiting_answer());
        assert_eq!(rig.session.panic_revert(), None);
    }
}

#[test]
fn no_answer_puts_the_kanshi_config_back_and_reloads() {
    let scratch = Scratch::new("kanshi-timeout");
    let backend = Fake::wayland().then(Next::Ignores);
    let before = backend.query().unwrap();
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    rig.press("<Enter>");
    let c = rig.countdown();
    rig.wait_until(c.deadline);
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 2);
    assert_eq!(backend.query().unwrap(), before);
    assert_eq!(
        backend.calls().len(),
        1,
        "kanshi brought it back, not a direct restore"
    );
    assert_eq!(
        rig.status(),
        "No answer in 15 s: reverted to the previous layout. Your edits are still pending. \
         Put kanshi's config back and reloaded it."
    );
    assert_eq!(rig.app().pending().len(), 1);
    assert_eq!(rig.app().profile, None);
    assert!(!rig.session.awaiting_answer());
    assert_eq!(rig.session.panic_revert(), None);
}

#[test]
fn n_and_a_signal_undo_through_kanshi() {
    for signal in [false, true] {
        let scratch = Scratch::new("kanshi-undo");
        let backend = Fake::wayland().then(Next::Ignores);
        let before = backend.query().unwrap();
        let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
        let mut rig = Rig::new(&backend, desk.settings.clone());
        rig.press(EDIT);
        rig.press("<Enter>");
        let c = rig.countdown();
        assert_ne!(desk.config(), desk.old);
        if signal {
            rig.signal.store(true, Ordering::SeqCst);
            rig.session.perform(&mut rig.input);
            assert!(rig.session.quit);
        } else {
            rig.press_at("n", c.blocked_until);
            assert!(rig.status().starts_with("Reverted to the previous layout."));
        }
        assert_eq!(desk.config(), desk.old, "signal: {signal}");
        assert_eq!(desk.kanshi.reloads(), 2);
        assert_eq!(backend.query().unwrap(), before);
        assert!(!rig.session.awaiting_answer());
    }
}

#[test]
fn a_refused_reload_restores_the_config_and_names_kanshi() {
    let scratch = Scratch::new("kanshi-refused");
    let backend = Fake::wayland().then(Next::Ignores);
    let before = backend.query().unwrap();
    let refusing = FakeKanshi {
        refuse: Some("fr.emersion.kanshi.ProfileNotMatched"),
        ..FakeKanshi::default()
    };
    let desk = Desk::new(&scratch, &backend, "", refusing);
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    rig.press("<Enter>");
    assert_eq!(
        rig.message(),
        format!(
            "Apply failed: kanshi refused the reload: ProfileNotMatched. | Nothing changed. | {} \
             is back, but kanshi did not reload it: kanshi refused: ProfileNotMatched. | Run \
             `kanshictl reload` to let kanshi read it.",
            desk.config.display()
        )
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(backend.query().unwrap(), before);
    assert_eq!(rig.app().pending().len(), 1);
    assert!(!rig.session.awaiting_answer());
    assert_eq!(rig.session.panic_revert(), None);
}

#[test]
fn kanshi_picking_another_profile_is_undone() {
    // A profile before `home` with `...output`: outlay leaves those to kanshi, and this kanshi
    // picks it on the reload.
    let scratch = Scratch::new("kanshi-other");
    let backend = Fake::wayland().then(Next::Ignores);
    let before = backend.query().unwrap();
    let earlier = "profile anywhere {\n\toutput eDP-1 enable scale 2 position 0,2000\n\t...output * \
                   enable\n}\n\n";
    let desk = Desk::new(&scratch, &backend, earlier, FakeKanshi::default());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    assert!(matches!(rig.app().mode, UiMode::KanshiHolds(_)));
    rig.press("<Enter>");
    let message = rig.message();
    assert!(
        message.starts_with("Apply failed: kanshi applied `anywhere` instead of `home`. | "),
        "{message}"
    );
    assert!(
        message.ends_with(
            " | Reverted to the previous layout. | Put kanshi's config back and reloaded it."
        ),
        "{message}"
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 2);
    assert_eq!(
        backend.query().unwrap(),
        before,
        "kanshi picked `anywhere` again, so the direct restore put it back"
    );
    assert_eq!(backend.calls().len(), 2);
    assert!(!rig.session.awaiting_answer());
}

#[test]
fn a_reload_that_changes_nothing_hints_at_a_second_kanshi() {
    let scratch = Scratch::new("kanshi-inert");
    let backend = Fake::wayland().then(Next::Ignores);
    let inert = FakeKanshi {
        inert: true,
        ..FakeKanshi::default()
    };
    let desk = Desk::new(&scratch, &backend, "", inert);
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    rig.press("<Enter>");
    assert_eq!(
        rig.message(),
        "Apply failed: The layout did not come out as asked: |   eDP-1 is at 200% instead of \
         150%. |   eDP-1 is at 1440x900+2480+1440 instead of 1920x1200+2240+1440. | Nothing \
         changed. | Put kanshi's config back and reloaded it. | Another program may have set \
         these displays before this kanshi (`pgrep -a kanshi`)."
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 2);
    assert_eq!(
        backend.calls().len(),
        1,
        "no direct restore: nothing changed"
    );
}

#[test]
fn a_config_changed_since_the_question_is_not_overwritten() {
    let scratch = Scratch::new("kanshi-changed");
    let backend = Fake::wayland().then(Next::Ignores);
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    let edited = format!("{}# edited meanwhile\n", desk.old);
    std::fs::write(&desk.config, &edited).unwrap();
    rig.press("<Enter>");
    assert_eq!(
        rig.message(),
        "Apply failed: kanshi's config changed since the question; nothing was written."
    );
    assert_eq!(desk.config(), edited);
    assert_eq!(desk.kanshi.reloads(), 0);
    assert!(!scratch.dir.join(KANSHI_BACKUP).exists());
    let revert = std::fs::read_to_string(scratch.revert_file()).unwrap();
    assert!(
        !revert.contains("--kanshi-undo"),
        "the direct apply's: {revert}"
    );
    assert_eq!(rig.session.panic_revert(), None);
    assert_eq!(rig.app().pending().len(), 1);
}

#[test]
fn an_anonymous_or_missing_profile_only_reports() {
    let ignored = "Apply failed: The layout did not come out as asked: |   eDP-1 is at 200% \
                   instead of 150%. |   eDP-1 is at 1440x900+2480+1440 instead of \
                   1920x1200+2240+1440. | Nothing changed.";
    // kanshi holds a profile the config does not have: it reads another file.
    let scratch = Scratch::new("kanshi-missing");
    let backend = Fake::wayland().then(Next::Ignores);
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    *desk.kanshi.current.lock().unwrap() = Some("work".to_owned());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    assert_eq!(
        rig.message(),
        format!(
            "{ignored} | {} | Save the layout into `work` (w), then run `kanshictl reload` to let \
             kanshi apply it. | outlay cannot apply it through kanshi: {} has no profile `work`, \
             so kanshi may read another file.",
            holds("work"),
            desk.config.display()
        )
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 0);

    // An anonymous profile: kanshi's number for it need not be outlay's.
    let scratch = Scratch::new("kanshi-anonymous");
    let backend = Fake::wayland().then(Next::Ignores);
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    let anonymous = desk.old.replacen("profile home", "profile", 1);
    std::fs::write(&desk.config, &anonymous).unwrap();
    let name = "<anonymous profile 1>";
    *desk.kanshi.current.lock().unwrap() = Some(name.to_owned());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    let message = rig.message();
    assert!(
        message.ends_with(&format!(
            " | outlay cannot apply it through kanshi: `{name}` has no name in the config, and \
             kanshi numbers such profiles anew on every reload."
        )),
        "{message}"
    );
    assert!(message.contains(&holds(name)), "{message}");
    assert_eq!(desk.config(), anonymous);
    assert_eq!(desk.kanshi.reloads(), 0);
}

#[test]
fn an_earlier_fitting_profile_only_reports() {
    let scratch = Scratch::new("kanshi-earlier");
    let backend = Fake::wayland().then(Next::Ignores);
    let earlier = format!(
        "{}\n",
        block(&backend, &scratch.dir.join("config"), "first")
    );
    let desk = Desk::new(&scratch, &backend, &earlier, FakeKanshi::default());
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    let message = rig.message();
    assert!(
        message.ends_with(
            " | outlay cannot apply it through kanshi: kanshi would pick `first` after a reload."
        ),
        "{message}"
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 0);
}

#[test]
fn the_kanshi_revert_sh_is_armed_before_the_config_changes() {
    let scratch = Scratch::new("kanshi-armed");
    let backend = Fake::wayland().then(Next::Ignores);
    let watching = FakeKanshi {
        watch: Some(scratch.revert_file()),
        ..FakeKanshi::default()
    };
    let desk = Desk::new(&scratch, &backend, "", watching);
    let backup = scratch.dir.join(KANSHI_BACKUP);
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    rig.press("<Enter>");
    let c = rig.countdown();
    let seen = desk.kanshi.seen.lock().unwrap().clone();
    let undo = format!(
        "exec '{}' restore --kanshi-undo '{}' '{}' - <<'OUTLAY-CAPTURE'\n",
        env!("CARGO_BIN_EXE_outlay"),
        desk.config.display(),
        backup.display()
    );
    assert!(seen[0].contains(&undo), "{}", seen[0]);
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), desk.old);
    assert_eq!(
        rig.session.panic_revert(),
        Some(scratch.revert_file().as_path())
    );
    rig.press_at("n", c.blocked_until);
    assert_eq!(rig.session.panic_revert(), None);

    // A backup that cannot be written stops the apply before kanshi's config changes.
    let scratch = Scratch::new("kanshi-unarmed");
    let backend = Fake::wayland().then(Next::Ignores);
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    // A directory where the backup goes.
    let backup = scratch.dir.join(KANSHI_BACKUP);
    std::fs::create_dir_all(backup.join("in-the-way")).unwrap();
    let mut rig = Rig::new(&backend, desk.settings.clone());
    rig.press(EDIT);
    rig.press("<Enter>");
    let message = rig.message();
    assert!(
        message.starts_with(&format!(
            "Apply failed: Could not write {}: ",
            backup.display()
        )),
        "{message}"
    );
    assert!(
        message.ends_with(&format!(
            ". Nothing was written to {}.",
            desk.config.display()
        )),
        "{message}"
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 0);
    assert_eq!(rig.session.panic_revert(), None);
}

#[test]
fn outlay_apply_never_asks() {
    let scratch = Scratch::new("kanshi-cli");
    let backend = Fake::wayland().then(Next::Ignores);
    let desk = Desk::new(&scratch, &backend, "", FakeKanshi::default());
    let mut rig = Rig::new(&backend, apply_settings(desk.settings.clone()));
    rig.press(EDIT);
    let message = rig.message();
    assert!(
        message.ends_with(&format!(
            " | {} | Save the layout into `home` (w), then run `kanshictl reload` to let kanshi \
             apply it.",
            holds("home")
        )),
        "{message}"
    );
    assert_eq!(desk.config(), desk.old);
    assert_eq!(desk.kanshi.reloads(), 0);
}
