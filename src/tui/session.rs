//! Carries out the effects the editor asks for: apply → verify → countdown → keep or revert,
//! refresh, copy. Everything that talks to the display server, the file system or the terminal's
//! clipboard happens here, behind the [`Backend`] and [`Input`] traits, so tests run the whole flow with
//! a fake backend, a scripted clock and an injected signal flag.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ratatui::crossterm::event::Event;

use crate::backend::{Backend, Plan, Verdict};
use crate::files::{line_diff, write_atomic, write_atomic_unsynced};
use crate::model::layout::{restore_mismatches, unplugged};
use crate::model::validate::Severity;
use crate::model::{Kind, Snapshot};
use crate::profiles::ProfileStore;
use crate::wayland;
use crate::wayland::kanshi;
use crate::wayland::kanshictl::{CtlError, KanshiCtl, Status, put_back, settle};
use crate::wm::{Focus, Placed, Wm};
use crate::xrandr::command;

use super::app::{
    App, ApplyRequest, Effect, KanshiPlan, Message, ProfileItem, RevertReason, SavePlan, UiMode,
};
use super::keys::{Action, Context};

/// Where input comes from, as far as the session cares: after an apply returns, keys pressed
/// while the screens were dark are thrown away.
pub trait Input {
    fn drain(&mut self);
}

/// How the session applies layouts.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Seconds to keep an applied layout before it reverts; 0 keeps it at once.
    pub revert_seconds: u64,
    /// Where to write `revert.sh` before applying. Only set for a live backend.
    pub revert_file: Option<PathBuf>,
    /// Shell commands run after every change outlay makes to the screens: once an apply checks
    /// out (before the countdown), and after every revert. Never set for a simulated backend.
    pub hooks: Vec<String>,
    /// How long each hook may run before it is stopped.
    pub hook_timeout: Duration,
    /// Where screenlayout scripts live (X11). Unset, `w` and `e` only report that.
    pub layouts_dir: Option<PathBuf>,
    /// kanshi's config file (Wayland). Unset, `w` and `e` only report that.
    pub kanshi_config: Option<PathBuf>,
    /// The program a Wayland `revert.sh` runs (`PROGRAM restore -`): outlay itself. Unset, it
    /// is `outlay` on `PATH`.
    pub restore_program: Option<PathBuf>,
    /// The window manager: i3 or sway gets the keyboard focus back after each change to the
    /// screens, Hyprland can refit a window. Never set for a simulated backend.
    pub wm: Option<Wm>,
    /// Whether the floating window an apply is asked in takes the same share of its screen
    /// again after each change to the screens. Only the editor does that: it has a window.
    pub refit: bool,
    /// kanshi's control socket (Wayland): when kanshi's profile holds the displays, the
    /// compositor may keep kanshi's settings over outlay's. Never set for a simulated backend.
    pub kanshi: Option<Arc<dyn KanshiCtl>>,
    /// Whether to offer to apply a layout the compositor ignored through kanshi's profile.
    /// `outlay apply` does not ask.
    pub ask_kanshi: bool,
    /// How long the displays may take to settle after kanshi applied a profile.
    pub kanshi_settle: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            revert_seconds: 15,
            revert_file: None,
            hooks: Vec::new(),
            hook_timeout: Duration::from_secs(10),
            layouts_dir: None,
            kanshi_config: None,
            restore_program: None,
            wm: None,
            refit: true,
            kanshi: None,
            ask_kanshi: true,
            kanshi_settle: Duration::from_secs(3),
        }
    }
}

/// A path as the status line shows it: `~/.screenlayout/home.sh`.
pub fn tilde(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_owned)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// `$XDG_STATE_HOME/outlay/revert.sh`
pub fn default_revert_file() -> Option<PathBuf> {
    dirs::state_dir().map(|d| d.join("outlay").join("revert.sh"))
}

/// The copy of kanshi's config that `revert.sh` puts back, beside `revert.sh`.
pub const KANSHI_BACKUP: &str = "kanshi-config.bak";

/// An apply waiting for its answer.
struct Applied {
    /// The live state just before the apply; the revert restores it.
    before: Snapshot,
    /// The state read back after it.
    after: Snapshot,
    /// What the apply changed in kanshi's config, when it went through kanshi.
    kanshi: Option<KanshiUndo>,
}

/// What an apply through kanshi wrote into kanshi's config, so a revert can put it back.
struct KanshiUndo {
    /// The file outlay wrote.
    file: PathBuf,
    /// What it held before.
    old: String,
    /// What outlay wrote.
    new: String,
    /// The profile the layout went into.
    profile: String,
    /// The copy of `old` that `revert.sh` puts back, when there is a `revert.sh`.
    backup: Option<PathBuf>,
}

/// A revert that did not bring back the state from before the apply.
struct RevertFailure {
    /// What went wrong, ending with how to restore by hand when there is a `revert.sh`.
    lines: Vec<String>,
    /// The state read back after the revert, if the read worked.
    snap: Option<Snapshot>,
}

pub struct Session<'a> {
    pub app: App,
    backend: &'a dyn Backend,
    settings: Settings,
    signal: Arc<AtomicBool>,
    applied: Option<Applied>,
    queue: VecDeque<Effect>,
    /// Bytes for the terminal, written between two draws (OSC 52).
    pub outbox: Vec<u8>,
    pub quit: bool,
    /// Whether the last applied layout was kept.
    pub kept: bool,
    /// The `revert.sh` the panic hook runs, if it is armed.
    panic_revert: Option<PathBuf>,
    /// The window the last apply was asked in, if it floats: where it was before that apply.
    placed: Option<Placed>,
    /// How many reports had opened when the screen was last drawn.
    drawn_reports: u64,
}

impl<'a> Session<'a> {
    pub fn new(
        app: App,
        backend: &'a dyn Backend,
        settings: Settings,
        signal: Arc<AtomicBool>,
    ) -> Self {
        let app_reports = app.reports();
        Self {
            app,
            backend,
            settings,
            signal,
            applied: None,
            queue: VecDeque::new(),
            outbox: Vec::new(),
            quit: false,
            kept: false,
            panic_revert: None,
            placed: None,
            drawn_reports: app_reports,
        }
    }

    /// The editor drew the screen: the report open now, if any, has been shown.
    pub fn drawn(&mut self) {
        self.drawn_reports = self.app.reports();
    }

    /// The report open now if the screen has not shown it: one made by the last effects or on
    /// the way out, such as a revert on Ctrl-C or a signal that failed. The editor prints it
    /// once the alternate screen has taken the popup away.
    pub fn unseen_report(&self) -> Option<&Message> {
        match &self.app.mode {
            UiMode::Message(message) if self.app.reports() != self.drawn_reports => Some(message),
            _ => None,
        }
    }

    /// The `revert.sh` the panic hook runs now, if it is armed.
    pub fn panic_revert(&self) -> Option<&Path> {
        self.panic_revert.as_deref()
    }

    /// Arms (`Some`) or disarms the panic hook's revert, and remembers which.
    fn arm_panic_revert(&mut self, script: Option<PathBuf>) {
        self.panic_revert.clone_from(&script);
        super::arm_panic_revert(script);
    }

    /// Hands one terminal event to the editor at time `now`.
    pub fn handle_event(&mut self, event: &Event, now: Instant) {
        let effects = self.app.tick(now);
        self.queue.extend(effects);
        if let Event::Key(key) = event {
            let effects = self.app.handle_key(*key);
            self.queue.extend(effects);
        }
    }

    /// Advances the clock without input; the countdown may run out.
    pub fn tick(&mut self, now: Instant) {
        let effects = self.app.tick(now);
        self.queue.extend(effects);
    }

    /// Queues work, as a key would: `outlay apply` asks for the apply and the answer this way.
    pub fn push(&mut self, effect: Effect) {
        self.queue.push_back(effect);
    }

    /// Whether effects are waiting. The loop draws once before performing them, so "applying…"
    /// is on screen while the apply runs.
    pub fn has_work(&self) -> bool {
        !self.queue.is_empty() || self.signalled()
    }

    pub fn signalled(&self) -> bool {
        self.signal.load(Ordering::SeqCst)
    }

    /// Whether an applied layout is still waiting for its answer.
    pub fn awaiting_answer(&self) -> bool {
        self.applied.is_some()
    }

    /// Carries out the queued effects. A SIGHUP or SIGTERM reverts an unconfirmed apply first,
    /// then quits.
    pub fn perform(&mut self, input: &mut dyn Input) {
        if self.signalled() {
            self.queue.clear();
            if self.applied.is_some() {
                self.revert(RevertReason::Signal);
            }
            self.quit = true;
            return;
        }
        while let Some(effect) = self.queue.pop_front() {
            match effect {
                Effect::Quit => {
                    self.quit = true;
                    self.queue.clear();
                }
                Effect::Refresh { probe: true } => match self.backend.query() {
                    Ok(snap) => self.app.refreshed(snap, true),
                    Err(err) => self
                        .app
                        .say(Severity::Error, format!("Refresh failed: {err:#}")),
                },
                // The watch: a re-query that does not probe, so it never wakes a sleeping GPU.
                // A failed read is tried again on the next round.
                Effect::Refresh { probe: false } => {
                    if let Ok(snap) = self.backend.requery() {
                        self.app.refreshed(snap, false);
                    }
                }
                Effect::Test(plan) => {
                    let verdict = self
                        .backend
                        .test(&plan)
                        .unwrap_or_else(|err| Verdict::Rejected(format!("{err:#}")));
                    self.app.tested(verdict);
                }
                Effect::Apply(request) => self.apply(request, input),
                Effect::Revert(reason) => self.revert(reason),
                Effect::Keep => self.keep(),
                Effect::Copy(text) => {
                    self.outbox.extend(osc52(&text).into_bytes());
                    self.app.say(
                        Severity::Info,
                        "Copied the command to the clipboard (OSC 52).",
                    );
                }
                Effect::ListProfiles => self.list_profiles(),
                Effect::OpenProfile(name) => self.open_profile(&name),
                Effect::SaveProfile(name) => self.save_profile(&name),
                Effect::WriteProfile(plan) => self.write_profile(&plan),
                Effect::ApplyThroughKanshi(plan) => self.apply_through_kanshi(*plan, input),
            }
        }
    }

    /// Where profiles live for the display server the editor shows; says why when there is no
    /// such place.
    fn store(&mut self) -> Option<ProfileStore> {
        let kind = self.app.snap.caps.kind;
        let settings = &self.settings;
        match ProfileStore::for_kind(
            kind,
            settings.layouts_dir.as_deref(),
            settings.kanshi_config.as_deref(),
        ) {
            Ok(store) => Some(store),
            Err(why) => {
                self.app.say(Severity::Warning, why);
                None
            }
        }
    }

    fn list_profiles(&mut self) {
        let Some(store) = self.store() else {
            return;
        };
        let stored = match store.list() {
            Ok(stored) => stored,
            Err(err) => {
                let text = format!("Could not read {}: {err}.", tilde(store.location()));
                self.app.say(Severity::Error, text);
                return;
            }
        };
        let items = stored
            .into_iter()
            .map(|s| ProfileItem::new(&self.app.snap, s))
            .collect();
        self.app.open_profiles(items, &tilde(store.location()));
    }

    fn open_profile(&mut self, name: &str) {
        let Some(store) = self.store() else {
            return;
        };
        match store.read(name) {
            Ok(stored) => {
                let item = ProfileItem::new(&self.app.snap, stored);
                self.app.open_profile(item);
            }
            Err(err) => {
                let text = err.sentence(&tilde(err.path()));
                self.app.say(Severity::Error, text);
            }
        }
    }

    /// Saves the pending layout. An existing file keeps its other lines; when the result
    /// differs from it, the editor asks first and shows the diff.
    fn save_profile(&mut self, name: &str) {
        let Some(store) = self.store() else {
            return;
        };
        let save = match store.save(name, &self.app.layout, &self.app.snap) {
            Ok(save) => save,
            Err(err) => {
                let text = err.sentence(&tilde(err.path()));
                self.app.say(Severity::Error, text);
                return;
            }
        };
        match save.old {
            Some(old) if old == save.text => {
                let text = format!("{} is up to date.", tilde(&save.path));
                self.app.say(Severity::Info, text);
            }
            Some(old) => self.app.confirm_overwrite(SavePlan {
                diff: line_diff(&old, &save.text),
                name: save.name,
                path: save.path,
                text: save.text,
            }),
            None => self.write_profile(&SavePlan {
                name: save.name,
                path: save.path,
                text: save.text,
                diff: Vec::new(),
            }),
        }
    }

    fn write_profile(&mut self, plan: &SavePlan) {
        let Some(store) = self.store() else {
            return;
        };
        match store.write(&plan.path, &plan.text) {
            Ok(()) => self
                .app
                .saved(plan.name.clone(), &tilde(&plan.path), store.after_save()),
            Err(err) => {
                let text = format!("Could not write {}: {err}.", tilde(&plan.path));
                self.app.say(Severity::Error, text);
            }
        }
    }

    /// Reverts an apply that is still waiting for its answer. The loop calls this on the way
    /// out, whatever made it stop, so no unconfirmed layout outlives the editor.
    pub fn revert_if_waiting(&mut self) {
        if self.applied.is_some() {
            self.revert(RevertReason::Signal);
        }
    }

    fn apply(&mut self, request: ApplyRequest, input: &mut dyn Input) {
        let before = match self.backend.requery() {
            Ok(snap) => snap,
            Err(err) => {
                self.app.report(
                    "Apply failed",
                    vec![format!("Could not read the live state: {err:#}")],
                );
                return;
            }
        };
        // The compositor may know better than validation; then nothing is touched.
        if let Ok(Verdict::Rejected(why)) = self.backend.test(&request.plan) {
            self.app
                .report("Apply failed", vec![why, "Nothing changed.".to_owned()]);
            return;
        }
        let restore = Plan::restore(&before);
        if let Some(path) = &self.settings.revert_file {
            let text = match before.caps.kind {
                Kind::X11 => command::revert_script(&restore),
                Kind::Wayland => {
                    let program = self.settings.restore_program.clone();
                    wayland::revert_script(
                        &program.unwrap_or_else(|| PathBuf::from("outlay")),
                        &before,
                        None,
                    )
                }
            };
            if let Err(err) = write_atomic_unsynced(path, &text, 0o755) {
                self.app.report(
                    "Apply failed",
                    vec![format!(
                        "Could not write {}: {err}. Nothing was applied.",
                        path.display()
                    )],
                );
                return;
            }
            self.arm_panic_revert(Some(path.clone()));
        }

        // The window the apply was asked for in: the editor's, or the terminal of `outlay apply`.
        let focused = self.focused();
        self.note_place();
        let outcome = self.backend.apply(&request.plan);
        // Keys pressed while the screens were dark must not answer the countdown.
        input.drain();
        let after = self.backend.requery();

        let mut problems = Vec::new();
        let x11 = before.caps.kind == Kind::X11;
        match &outcome {
            Ok(o) if o.success => {}
            Ok(_) if x11 => problems.push("xrandr reported an error.".to_owned()),
            Ok(_) => {}
            Err(err) if x11 => problems.push(format!("Could not run xrandr: {err:#}")),
            Err(err) => problems.push(format!("{err:#}")),
        }
        if let Ok(o) = &outcome {
            // xrandr's messages get its name; the compositor's are sentences of outlay's own.
            let prefix = if x11 { "xrandr: " } else { "" };
            problems.extend(
                o.stderr
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| format!("{prefix}{}", l.trim())),
            );
        }
        let failed_run = !matches!(&outcome, Ok(o) if o.success);
        let after = match after {
            Ok(snap) => snap,
            Err(err) => {
                problems.push(format!("Could not read the state back: {err:#}"));
                // Assume the worst: something changed.
                let applied = Applied {
                    before: before.clone(),
                    after: before,
                    kanshi: None,
                };
                self.revert_after_failure(applied, focused, &mut problems);
                self.app.report("Apply failed", problems);
                return;
            }
        };
        let mismatches = request.layout.mismatches(&after);
        if failed_run || !mismatches.is_empty() {
            if !mismatches.is_empty() {
                problems.push("The layout did not come out as asked:".to_owned());
                problems.extend(mismatches.iter().map(|m| format!("  {m}")));
            }
            if after != before {
                let applied = Applied {
                    before,
                    after: after.clone(),
                    kanshi: None,
                };
                self.revert_after_failure(applied, focused, &mut problems);
            } else {
                self.arm_panic_revert(None);
                problems.push("Nothing changed.".to_owned());
                // An apply that went through and changed nothing: the compositor may keep the
                // settings of the program that set the displays first.
                if !failed_run
                    && before.caps.kind == Kind::Wayland
                    && let Some(status) = self.kanshi_status()
                    && let Some(name) = status.current.clone()
                {
                    let mut why = None;
                    if self.settings.ask_kanshi {
                        match self.kanshi_plan(&status, &name, &request, &before) {
                            Ok(plan) => {
                                self.app.confirm_kanshi(plan);
                                return;
                            }
                            Err(reason) => {
                                why = Some(format!(
                                    "outlay cannot apply it through kanshi: {reason}."
                                ));
                            }
                        }
                    }
                    problems.extend(self.kanshi_hint(&name));
                    problems.extend(why);
                }
            }
            self.app.report("Apply failed", problems);
            return;
        }

        let applied = Applied {
            before,
            after,
            kanshi: None,
        };
        self.start_countdown(applied, focused, input);
    }

    /// An apply checked out: runs the hooks, gives the focus back to `focused`, and starts the
    /// countdown (or keeps the layout at once).
    fn start_countdown(&mut self, applied: Applied, focused: Option<Focus>, input: &mut dyn Input) {
        self.applied = Some(applied);
        // Redraw the wallpaper first, so the layout is judged as it will look.
        let failures = self.redraw(focused);
        // The countdown and its input block start once the hooks are done.
        input.drain();
        let now = Instant::now();
        if self.settings.revert_seconds == 0 {
            self.keep();
        } else {
            self.app.countdown(now, self.settings.revert_seconds);
            if !self.backend.is_live() {
                self.app.say(
                    Severity::Info,
                    "Simulated: nothing was sent to the displays.",
                );
            }
        }
        self.warn(&failures);
    }

    /// Whether saving the ignored layout into kanshi's profile `name` and reloading kanshi can
    /// get it through, and what that would write. `Err` says why not, as a clause.
    fn kanshi_plan(
        &self,
        status: &Status,
        name: &str,
        request: &ApplyRequest,
        before: &Snapshot,
    ) -> Result<KanshiPlan, String> {
        if let Some(pending) = &status.pending
            && pending != name
        {
            return Err(format!("kanshi is busy applying `{pending}`"));
        }
        let main = self
            .settings
            .kanshi_config
            .as_deref()
            .ok_or("no kanshi config is set")?;
        let shown = tilde(main);
        // kanshi numbers profiles without a name with a counter that never goes back, so the
        // name it reports need not be the one outlay counts.
        if name.starts_with("<anonymous profile") {
            return Err(format!(
                "`{name}` has no name in the config, and kanshi numbers such profiles anew on \
                 every reload"
            ));
        }
        let config = kanshi::read(main).map_err(|err| format!("could not read {shown}: {err}"))?;
        if let Some(problem) = config.problems.first() {
            return Err(format!(
                "kanshi would reject {shown}: {}",
                problem.trim_end_matches('.')
            ));
        }
        let Some(at) = config.profiles.iter().position(|b| b.name == name) else {
            return Err(format!(
                "{shown} has no profile `{name}`, so kanshi may read another file"
            ));
        };
        if !config.profiles[at].holds(before) {
            return Err(format!(
                "`{name}` in {shown} does not fit these displays, so kanshi may read another file"
            ));
        }
        // A reload applies the first profile that fits. outlay does not read the criteria of
        // `...output` lines, so it leaves the profiles that have them to kanshi.
        if let Some(other) = config.profiles[..at]
            .iter()
            .find(|b| !b.any_number && b.holds(before))
        {
            return Err(format!("kanshi would pick `{}` after a reload", other.name));
        }
        let save = ProfileStore::Kanshi(main.to_owned())
            .save(name, &request.layout, before)
            .map_err(|err| err.to_string())?;
        let old = save
            .old
            .ok_or_else(|| format!("could not read {}", tilde(&save.path)))?;
        Ok(KanshiPlan {
            profile: name.to_owned(),
            save: SavePlan {
                diff: line_diff(&old, &save.text),
                name: save.name,
                path: save.path,
                text: save.text,
            },
            old,
            request: request.clone(),
        })
    }

    /// Saves the layout into kanshi's profile, has kanshi reload its config, and checks what
    /// came out; then the countdown runs as after a direct apply. A failure puts the config back.
    fn apply_through_kanshi(&mut self, plan: KanshiPlan, input: &mut dyn Input) {
        let KanshiPlan {
            profile,
            save,
            old,
            request,
        } = plan;
        let shown = tilde(&save.path);
        let Some(ctl) = self.settings.kanshi.clone() else {
            let line = "outlay has no way to talk to kanshi.".to_owned();
            self.app.report("Apply failed", vec![line]);
            return;
        };
        let before = match self.backend.requery() {
            Ok(snap) => snap,
            Err(err) => {
                self.app.report(
                    "Apply failed",
                    vec![format!("Could not read the live state: {err:#}")],
                );
                return;
            }
        };
        match std::fs::read_to_string(&save.path) {
            Ok(now) if now == old => {}
            Ok(_) => {
                self.app.report(
                    "Apply failed",
                    vec![
                        "kanshi's config changed since the question; nothing was written."
                            .to_owned(),
                    ],
                );
                return;
            }
            Err(err) => {
                self.app.report(
                    "Apply failed",
                    vec![format!(
                        "Could not read {shown}: {err}. Nothing was written."
                    )],
                );
                return;
            }
        }

        // The copy of the config and the `revert.sh` that puts it back, before it changes.
        let mut backup = None;
        if let Some(revert) = self.settings.revert_file.clone() {
            let copy = revert.with_file_name(KANSHI_BACKUP);
            let program = self.settings.restore_program.clone();
            let text = wayland::revert_script(
                &program.unwrap_or_else(|| PathBuf::from("outlay")),
                &before,
                Some((&save.path, &copy)),
            );
            let written = write_atomic(&copy, &old, 0o644)
                .map_err(|err| (copy.clone(), err))
                .and_then(|()| {
                    write_atomic_unsynced(&revert, &text, 0o755)
                        .map_err(|err| (revert.clone(), err))
                });
            if let Err((path, err)) = written {
                self.app.report(
                    "Apply failed",
                    vec![format!(
                        "Could not write {}: {err}. Nothing was written to {shown}.",
                        path.display()
                    )],
                );
                return;
            }
            self.arm_panic_revert(Some(revert));
            backup = Some(copy);
        }
        if let Err(err) = write_atomic(&save.path, &save.text, 0o644) {
            self.arm_panic_revert(None);
            self.app.report(
                "Apply failed",
                vec![format!(
                    "Could not write {shown}: {err}. Nothing was applied."
                )],
            );
            return;
        }
        let undo = KanshiUndo {
            file: save.path,
            old,
            new: save.text,
            profile: profile.clone(),
            backup,
        };

        let focused = self.focused();
        self.note_place();
        let reloaded = ctl.reload();
        // Keys pressed while the screens were dark must not answer the countdown.
        input.drain();
        // kanshi answers once the compositor took the profile, which may show a moment later.
        let wait = if reloaded.is_ok() {
            self.settings.kanshi_settle
        } else {
            Duration::ZERO
        };
        let settled = settle(self.backend, wait, &|s| {
            request.layout.mismatches(s).is_empty()
        });
        let current = ctl.status().map(|s| s.current);

        let mut problems = Vec::new();
        match (&reloaded, &current) {
            (Err(err), _) => problems.push(reload_failure(err)),
            (Ok(()), Ok(Some(name))) if *name == profile => {}
            (Ok(()), Ok(Some(other))) => {
                problems.push(format!("kanshi applied `{other}` instead of `{profile}`."));
            }
            (Ok(()), Ok(None)) => problems.push("kanshi applied no profile.".to_owned()),
            (Ok(()), Err(err)) => {
                problems.push(format!(
                    "Could not ask kanshi which profile it applied: {err}."
                ));
            }
        }
        let after = match settled {
            Ok((after, true)) if problems.is_empty() => {
                let applied = Applied {
                    before,
                    after,
                    kanshi: Some(undo),
                };
                self.start_countdown(applied, focused, input);
                return;
            }
            Ok((after, done)) => {
                // After a failed reload, the layout cannot have come out as asked.
                if !done && reloaded.is_ok() {
                    problems.push("The layout did not come out as asked:".to_owned());
                    let mismatches = request.layout.mismatches(&after);
                    problems.extend(mismatches.iter().map(|m| format!("  {m}")));
                }
                Some(after)
            }
            Err(err) => {
                problems.push(format!("Could not read the state back: {err:#}"));
                None
            }
        };

        // Assume the worst when the state could not be read: something changed.
        let changed = after.as_ref() != Some(&before);
        let held = reloaded.is_ok() && matches!(&current, Ok(Some(name)) if *name == profile);
        let applied = Applied {
            after: after.unwrap_or_else(|| before.clone()),
            before,
            kanshi: Some(undo),
        };
        let reverted = self.revert_quietly(applied);
        let failures = if changed {
            self.redraw(focused)
        } else {
            Vec::new()
        };
        match reverted {
            Ok((snap, notes)) => {
                self.app.adopt(snap);
                problems.push(if changed {
                    "Reverted to the previous layout.".to_owned()
                } else {
                    "Nothing changed.".to_owned()
                });
                problems.extend(notes);
            }
            Err(failure) => {
                if let Some(snap) = failure.snap {
                    self.app.adopt(snap);
                }
                problems.extend(failure.lines);
            }
        }
        // kanshi applied the profile and the displays did not move: the compositor keeps the
        // settings of a program that set them before this kanshi, such as another kanshi (a
        // kanshi that starts takes the control socket over).
        if held && !changed {
            problems.push(
                "Another program may have set these displays before this kanshi \
                 (`pgrep -a kanshi`)."
                    .to_owned(),
            );
        }
        problems.extend(failures);
        self.app.report("Apply failed", problems);
    }

    /// The automatic revert after a failed apply that changed the screens; what happened goes
    /// into the report. `focused` had the keyboard focus before the apply.
    fn revert_after_failure(
        &mut self,
        applied: Applied,
        focused: Option<Focus>,
        problems: &mut Vec<String>,
    ) {
        let reverted = self.revert_quietly(applied);
        let failures = self.redraw(focused);
        match reverted {
            Ok((snap, notes)) => {
                self.app.adopt(snap);
                problems.push("Reverted to the previous layout.".to_owned());
                problems.extend(notes);
            }
            Err(failure) => {
                if let Some(snap) = failure.snap {
                    self.app.adopt(snap);
                }
                problems.extend(failure.lines);
            }
        }
        problems.extend(failures);
    }

    /// After the screens changed: refits the window the apply was asked in, runs the
    /// `post_apply` hooks, then gives the keyboard focus back to `focused`, what had it before
    /// the change. Returns one message per hook failure.
    fn redraw(&mut self, focused: Option<Focus>) -> Vec<String> {
        if let (Some(wm), Some(placed)) = (&self.settings.wm, &self.placed) {
            // First, so the question is in sight while the hooks run. A window that is gone
            // or a window manager that does not answer leaves the window as it is.
            let _ = wm.refit(placed);
        }
        let failures = run_hooks(&self.settings.hooks, self.settings.hook_timeout);
        if let (Some(wm), Some(focus)) = (&self.settings.wm, focused) {
            // A window that is gone or a window manager that does not answer only leaves the
            // focus where the change put it.
            let _ = wm.focus(&focus);
        }
        failures
    }

    /// What kanshi says it has applied, if kanshi runs. A compositor that builds its monitor
    /// rules from the first output-management program's settings (Hyprland does) keeps the
    /// current profile's over an apply's.
    fn kanshi_status(&self) -> Option<Status> {
        self.settings.kanshi.as_ref()?.status().ok()
    }

    /// Why an apply that went through changed nothing while kanshi's profile `name` holds the
    /// displays, and how to get the layout through kanshi.
    fn kanshi_hint(&self, name: &str) -> Vec<String> {
        let mut lines = vec![format!(
            "kanshi's profile `{name}` holds these displays: kanshi set them first, and the \
             compositor keeps the first program's settings (Hyprland does)."
        )];
        lines.push(match &self.app.profile {
            Some(other) if other != name => {
                format!("Run `kanshictl switch {other}` to let kanshi apply it.")
            }
            // A switch to the profile kanshi has applied does nothing; a reload applies it again.
            Some(_) => format!("Run `kanshictl reload` to let kanshi apply `{name}` as saved."),
            None => {
                let save = self
                    .app
                    .keymap
                    .key_for(Context::Normal, Action::Save)
                    .map(|key| format!(" ({key})"))
                    .unwrap_or_default();
                format!(
                    "Save the layout into `{name}`{save}, then run `kanshictl reload` to let \
                     kanshi apply it."
                )
            }
        });
        lines
    }

    /// What has the keyboard focus (a window or a workspace), if the window manager says.
    fn focused(&self) -> Option<Focus> {
        self.settings.wm.as_ref()?.focused().ok()
    }

    /// Before a change to the screens: notes where the window with the focus is, if it floats
    /// and the window manager says (Hyprland), for [`Session::redraw`] to refit it.
    fn note_place(&mut self) {
        self.placed = match &self.settings.wm {
            Some(wm) if self.settings.refit => wm.placed().ok().flatten(),
            _ => None,
        };
    }

    /// Adds notes and hook failures to the status line, after what it already says.
    fn warn(&mut self, failures: &[String]) {
        if failures.is_empty() {
            return;
        }
        let mut text = failures.join(" ");
        if let Some(status) = self.app.status.take() {
            text = format!("{} {text}", status.text);
        }
        self.app.say(Severity::Warning, text);
    }

    /// Restores the state from before the apply, reads it back and checks it against that
    /// state: the display server's word that it worked is not enough. Returns the state read
    /// back, with a note for each display unplugged meanwhile. On failure the lines say what is
    /// wrong and how to restore by hand, and the panic hook still runs `revert.sh`.
    fn revert_quietly(
        &mut self,
        applied: Applied,
    ) -> Result<(Snapshot, Vec<String>), RevertFailure> {
        // What the undo of kanshi's config says, before what the restore says.
        let mut notes = Vec::new();
        if let Some(undo) = &applied.kanshi {
            match self.put_kanshi_back(undo) {
                Ok(()) => {
                    notes.push("Put kanshi's config back and reloaded it.".to_owned());
                    let back = settle(self.backend, self.settings.kanshi_settle, &|s| {
                        restore_mismatches(&applied.before, s).is_empty()
                    });
                    if let Ok((snap, true)) = back {
                        self.arm_panic_revert(None);
                        notes.extend(unplugged_notes(&applied.before, &snap));
                        return Ok((snap, notes));
                    }
                    // kanshi did not bring the old layout back: the direct restore follows.
                }
                Err(Undo::Left(lines)) => {
                    return Err(RevertFailure {
                        lines,
                        snap: self.backend.requery().ok(),
                    });
                }
                Err(Undo::Failed(lines)) => notes.extend(lines),
            }
        }
        let outcome = self.backend.apply(&Plan::restore(&applied.before));
        let after = self.backend.requery();
        let (mut lines, snap) = match (outcome, after) {
            (Ok(o), Ok(snap)) if o.success => {
                let mismatches = restore_mismatches(&applied.before, &snap);
                if mismatches.is_empty() {
                    self.arm_panic_revert(None);
                    notes.extend(unplugged_notes(&applied.before, &snap));
                    return Ok((snap, notes));
                }
                let mut lines = vec!["The revert did not restore everything:".to_owned()];
                lines.extend(mismatches.iter().map(|m| format!("  {m}")));
                (lines, Some(snap))
            }
            (Ok(o), Err(err)) if o.success => (
                vec![format!(
                    "The revert ran, but the state could not be read back: {err:#}."
                )],
                None,
            ),
            (outcome, after) => {
                let why = match outcome {
                    Ok(o) => o.stderr.trim().to_owned(),
                    Err(err) => format!("{err:#}"),
                };
                (vec![format!("The revert failed: {why}.")], after.ok())
            }
        };
        if let Some(path) = &self.settings.revert_file {
            lines.push(format!("Run {} to restore it.", path.display()));
        }
        notes.append(&mut lines);
        Err(RevertFailure { lines: notes, snap })
    }

    /// Puts kanshi's config back as it was before the apply wrote it, and has kanshi reload it.
    /// A file changed since is left alone.
    fn put_kanshi_back(&self, undo: &KanshiUndo) -> Result<(), Undo> {
        let shown = tilde(&undo.file);
        let by_hand = |lines: &mut Vec<String>| {
            if let Some(backup) = &undo.backup {
                lines.push(format!(
                    "Its text from before the apply is in {}.",
                    backup.display()
                ));
            }
        };
        if std::fs::read_to_string(&undo.file).ok().as_deref() != Some(undo.new.as_str()) {
            let mut lines = vec![format!(
                "{shown} changed since outlay wrote it, so outlay left it as it is."
            )];
            by_hand(&mut lines);
            return Err(Undo::Left(lines));
        }
        let Some(ctl) = self.settings.kanshi.as_deref() else {
            return Err(Undo::Failed(vec![
                "outlay has no way to talk to kanshi.".to_owned(),
            ]));
        };
        let Err(err) = put_back(ctl, &undo.file, &undo.old) else {
            return Ok(());
        };
        let mut lines = vec![format!("{err:#}.")];
        if std::fs::read_to_string(&undo.file).ok().as_deref() == Some(undo.old.as_str()) {
            lines.push("Run `kanshictl reload` to let kanshi read it.".to_owned());
        } else {
            by_hand(&mut lines);
        }
        Err(Undo::Failed(lines))
    }

    fn revert(&mut self, reason: RevertReason) {
        let Some(applied) = self.applied.take() else {
            return;
        };
        self.kept = false;
        // Whoever has the focus keeps it: the editor after `n`, or the window the user went to
        // while the countdown ran out. A signal ends outlay, so the focus is left alone.
        let focused = match reason {
            RevertReason::Signal => None,
            RevertReason::Timeout | RevertReason::Declined => self.focused(),
        };
        let reverted = self.revert_quietly(applied);
        // Even a failed revert may have changed the screens.
        let failures = self.redraw(focused);
        match reverted {
            Ok((snap, mut notes)) => {
                self.app
                    .reverted(snap, reason, self.settings.revert_seconds);
                notes.extend(failures);
                self.warn(&notes);
            }
            Err(failure) => {
                // The editor shows what is on the screens now; the edits stay pending.
                if let Some(snap) = failure.snap {
                    self.app.adopt(snap);
                }
                let mut lines = failure.lines;
                lines.extend(failures);
                self.app.report("Revert failed", lines);
            }
        }
    }

    fn keep(&mut self) {
        let Some(applied) = self.applied.take() else {
            return;
        };
        self.arm_panic_revert(None);
        self.kept = true;
        // Nothing changes on the screens, so the hooks do not run again.
        self.app.kept(applied.after);
        if let Some(undo) = applied.kanshi {
            self.app.say(
                Severity::Info,
                format!(
                    "Kept the new layout; it is saved in kanshi's profile `{}`.",
                    undo.profile
                ),
            );
            self.app.profile = Some(undo.profile);
        }
    }
}

/// Why kanshi's config could not be put back.
enum Undo {
    /// The file changed since outlay wrote it, so it was left alone.
    Left(Vec<String>),
    /// It could not be written, or kanshi did not reload it.
    Failed(Vec<String>),
}

/// One note per display that `before` had and `after` lacks.
fn unplugged_notes(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    unplugged(before, after)
        .iter()
        .map(|name| format!("{name} was unplugged, so it is not back."))
        .collect()
}

/// Why a reload through kanshi failed, as a sentence.
fn reload_failure(err: &CtlError) -> String {
    match err {
        CtlError::Refused(name) => format!(
            "kanshi refused the reload: {}.",
            name.rsplit('.').next().unwrap_or(name)
        ),
        CtlError::NotRunning => "kanshi is not running any more.".to_owned(),
        CtlError::Io(err) => format!("Could not talk to kanshi: {err}."),
    }
}

/// The OSC 52 sequence that puts `text` on the clipboard.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

/// How long to wait for a finished hook's stderr to close. A hook that starts a background
/// program (`nitrogen --restore &`) exits at once, but the program may keep the pipe open.
const STDERR_GRACE: Duration = Duration::from_millis(200);

/// Runs each hook with `sh -c`, with no terminal attached and a time limit. Returns one message
/// per hook that failed.
pub fn run_hooks(hooks: &[String], timeout: Duration) -> Vec<String> {
    let mut failures = Vec::new();
    for hook in hooks {
        let child = Command::new("sh")
            .arg("-c")
            .arg(hook)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                failures.push(format!("post_apply `{hook}` could not start: {err}."));
                continue;
            }
        };
        // Read stderr on the side, so a chatty hook cannot fill the pipe and stall.
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            // Read to the end even when nobody listens any more, so a background program that
            // still writes does not get SIGPIPE while outlay runs.
            while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                let _ = tx.send(chunk[..n].to_vec());
            }
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let text = collect_stderr(&rx);
        match status {
            Some(s) if s.success() => {}
            Some(s) => {
                let first = text.lines().next().unwrap_or("").trim();
                let detail = if first.is_empty() {
                    s.to_string()
                } else {
                    first.to_owned()
                };
                failures.push(format!("post_apply `{hook}` failed: {detail}."));
            }
            None => failures.push(format!(
                "post_apply `{hook}` took longer than {} s and was stopped.",
                timeout.as_secs()
            )),
        }
    }
    failures
}

/// What a finished hook wrote to stderr: everything up to the end of the pipe, or what arrived
/// within [`STDERR_GRACE`] when a background program still holds it. The reader is left behind.
fn collect_stderr(rx: &mpsc::Receiver<Vec<u8>>) -> String {
    let deadline = Instant::now() + STDERR_GRACE;
    let mut bytes = Vec::new();
    while let Ok(chunk) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        bytes.extend(chunk);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_encodes_the_text() {
        assert_eq!(osc52("xrandr"), "\x1b]52;c;eHJhbmRy\x07");
    }

    #[test]
    fn hooks_report_failures_and_timeouts() {
        let hooks = vec![
            "true".to_owned(),
            "echo broken >&2; exit 3".to_owned(),
            "sleep 5".to_owned(),
        ];
        let failures = run_hooks(&hooks, Duration::from_millis(300));
        assert_eq!(
            failures,
            [
                "post_apply `echo broken >&2; exit 3` failed: broken.",
                "post_apply `sleep 5` took longer than 0 s and was stopped.",
            ]
        );
    }

    #[test]
    fn hooks_do_not_wait_for_what_they_leave_running() {
        let started = Instant::now();
        let failures = run_hooks(&["sleep 5 >&2 &".to_owned()], Duration::from_secs(10));
        assert!(failures.is_empty(), "{failures:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );

        // What a failing hook wrote before it exited still makes the report.
        let started = Instant::now();
        let hook = "sleep 5 >&2 & echo broken >&2; exit 1".to_owned();
        let failures = run_hooks(std::slice::from_ref(&hook), Duration::from_secs(10));
        assert_eq!(failures, [format!("post_apply `{hook}` failed: broken.")]);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );

        // A hook stopped on timeout does not wait for its children either.
        let started = Instant::now();
        let failures = run_hooks(&["sleep 5; true".to_owned()], Duration::from_millis(300));
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }
}
