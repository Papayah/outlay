//! `outlay watch`: what it decides for a set of displays, and the loop that decides when.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use common::{ix, unplugged};
use outlay::backend::{ApplyOutcome, Backend, FixtureBackend, Plan};
use outlay::model::geometry::Rect;
use outlay::model::layout::Layout;
use outlay::model::profile::Remap;
use outlay::model::validate::{Severity, validate};
use outlay::model::{Kind, Snapshot};
use outlay::profiles::{ProfileStore, Stored};
use outlay::tui::app::Options;
use outlay::tui::session::Settings;
use outlay::watch::{Watch, decide};

fn capture(path: &str) -> Snapshot {
    let path = format!("{}/tests/fixtures/{path}", env!("CARGO_MANIFEST_DIR"));
    FixtureBackend::from_file(path.as_ref())
        .unwrap()
        .query()
        .unwrap()
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("outlay-watch-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn store(dir: &Path, kind: Kind) -> ProfileStore {
    ProfileStore {
        dir: dir.to_owned(),
        kind,
    }
}

/// Saves `layout` on `snap` as profile `name` in `dir`, as `w` does, for the kind of `snap`.
fn save(dir: &Path, name: &str, layout: &Layout, snap: &Snapshot) {
    save_as(store(dir, snap.caps.kind), name, layout, snap);
}

fn save_as(store: ProfileStore, name: &str, layout: &Layout, snap: &Snapshot) {
    let save = store.save(name, layout, snap).unwrap();
    outlay::profiles::write(&save.path, &save.text).unwrap();
}

/// The profiles of `dir` that fit `snap`, with their remaps.
fn profiles(dir: &Path, snap: &Snapshot) -> Vec<(Stored, Remap)> {
    store(dir, snap.caps.kind).fitting(snap).unwrap()
}

/// A profile `name` of the Wayland demo with output `off` turned off.
fn wayland_profile(dir: &Path, name: &str, off: usize, wl: &Snapshot) {
    let mut layout = Layout::inferred(wl);
    layout.turn_off(off).unwrap();
    save(dir, name, &layout, wl);
}

/// The demo with every external monitor unplugged after the panel was turned off: the outputs
/// that were on stay active, as xrandr leaves them.
fn panel_dark() -> Snapshot {
    let backend = FixtureBackend::demo();
    let snap = backend.query().unwrap();
    let mut layout = Layout::inferred(&snap);
    layout.turn_off(ix(&layout, "eDP-1")).unwrap();
    backend.apply(&Plan::pending(&layout, &snap)).unwrap();
    let mut snap = backend.query().unwrap();
    for name in ["HDMI-1-0", "DP-1-2", "DP-1-3"] {
        snap = unplugged(&snap, name);
    }
    snap
}

/// `snap` with a monitor gone from port `name` that the driver still reports connected: no EDID,
/// and no modes unless `keep_modes`. An output that was on stays active.
fn ghost(snap: &Snapshot, name: &str, keep_modes: bool) -> Snapshot {
    let mut snap = snap.clone();
    let i = snap.find(name).unwrap();
    let out = &mut snap.outputs[i];
    out.edid = None;
    out.identity = None;
    if !keep_modes {
        out.modes.clear();
    }
    snap
}

/// `panel_dark` with the HDMI monitor still plugged in, so it alone is lit.
fn hdmi_alone() -> Snapshot {
    let backend = FixtureBackend::demo();
    let snap = backend.query().unwrap();
    let mut layout = Layout::inferred(&snap);
    for name in ["eDP-1", "DP-1-2"] {
        layout.turn_off(ix(&layout, name)).unwrap();
    }
    backend.apply(&Plan::pending(&layout, &snap)).unwrap();
    let mut snap = backend.query().unwrap();
    for name in ["DP-1-2", "DP-1-3"] {
        snap = unplugged(&snap, name);
    }
    snap
}

fn assert_valid(d: &outlay::watch::Decision, snap: &Snapshot) {
    let errors: Vec<_> = validate(&d.layout, snap)
        .into_iter()
        .filter(|i| i.severity == Severity::Error)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
}

fn on(layout: &Layout, name: &str) -> bool {
    layout.is_enabled(ix(layout, name))
}

#[test]
fn decide_takes_a_profile_that_fits() {
    let demo = capture("xrandr/demo.txt");
    let dir = scratch("fits");
    let mut layout = Layout::inferred(&demo);
    layout.turn_off(ix(&layout, "HDMI-1-0")).unwrap();
    save(&dir, "desk", &layout, &demo);
    let d = decide(&demo, &profiles(&dir, &demo));
    assert_eq!(d.profile.as_deref(), Some("desk"));
    assert!(!on(&d.layout, "HDMI-1-0"));
    assert_eq!(d.summary(), "desk fits.");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn decide_takes_the_first_by_name_when_two_fit() {
    let demo = capture("xrandr/demo.txt");
    let dir = scratch("two");
    let layout = Layout::inferred(&demo);
    save(&dir, "work", &layout, &demo);
    save(&dir, "home", &layout, &demo);
    // Fits nothing: saved with one monitor less.
    let three = unplugged(&demo, "DP-1-3");
    save(&dir, "away", &Layout::inferred(&three), &three);
    let d = decide(&demo, &profiles(&dir, &demo));
    assert_eq!(d.profile.as_deref(), Some("home"));
    assert_eq!(d.others, ["work"]);
    assert_eq!(d.summary(), "home fits. Also fits: work.");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn decide_turns_off_an_unplugged_output_when_no_profile_fits() {
    let snap = capture("xrandr/active-disconnected.txt");
    let d = decide(&snap, &[]);
    assert_eq!(d.profile, None);
    assert!(on(&d.layout, "eDP-1"));
    assert!(!on(&d.layout, "DP-1"));
    assert!(!d.layout.diff(&snap).is_empty());
    assert_eq!(
        d.summary(),
        "No profile fits. DP-1 is disconnected but still active; turning it off."
    );
}

#[test]
fn decide_changes_nothing_when_nothing_fits_and_nothing_is_stale() {
    let demo = capture("xrandr/demo.txt");
    let d = decide(&demo, &[]);
    assert_eq!(d.profile, None);
    assert!(d.layout.diff(&demo).is_empty());
}

#[test]
fn decide_turns_the_panel_on_when_the_last_external_goes() {
    let snap = panel_dark();
    let d = decide(&snap, &[]);
    assert_eq!(d.profile, None);
    for name in ["HDMI-1-0", "DP-1-2", "DP-1-3"] {
        assert!(!on(&d.layout, name), "{name}");
    }
    assert!(on(&d.layout, "eDP-1"));
    assert!(
        d.summary()
            .contains("Only eDP-1 is connected: turning it on."),
        "{}",
        d.summary()
    );
}

#[test]
fn decide_turns_on_a_panel_that_is_the_only_output_and_off() {
    // Hyprland after an undock: the panel is the only head left, still off, and no other
    // display is on to place it beside.
    let snap = capture("wayland/panel-off-alone.json");
    let d = decide(&snap, &[]);
    let p = ix(&d.layout, "eDP-1");
    assert!(d.layout.is_enabled(p));
    assert_eq!(d.layout.rect(p), Rect::new(0, 0, 1920, 1080));
    assert!(
        d.summary()
            .ends_with("Only eDP-1 is connected: turning it on."),
        "{}",
        d.summary()
    );
    assert_valid(&d, &snap);
}

#[test]
fn decide_turns_the_panel_on_beside_hyprlands_fallback_head() {
    // The real undock on Hyprland: besides the dark panel, Hyprland lists its enabled
    // `FALLBACK` head. It used to count as an external display, so nothing changed.
    let snap = capture("wayland/hyprland-fallback.json");
    let d = decide(&snap, &[]);
    let p = ix(&d.layout, "eDP-1");
    assert!(d.layout.is_enabled(p));
    assert_eq!(d.layout.rect(p), Rect::new(0, 0, 1920, 1080));
    assert!(
        d.summary()
            .ends_with("Only eDP-1 is connected: turning it on."),
        "{}",
        d.summary()
    );
}

#[test]
fn decide_leaves_the_panel_off_while_a_real_monitor_is_there() {
    let snap = hdmi_alone();
    let d = decide(&snap, &[]);
    assert!(d.layout.diff(&snap).is_empty(), "{}", d.summary());
    assert!(!on(&d.layout, "eDP-1"));
}

#[test]
fn decide_turns_the_panel_on_and_a_ghost_port_off() {
    let snap = ghost(&hdmi_alone(), "HDMI-1-0", false);
    let d = decide(&snap, &[]);
    assert!(on(&d.layout, "eDP-1"));
    assert!(!on(&d.layout, "HDMI-1-0"));
    assert_eq!(
        d.summary(),
        "No profile fits. Only eDP-1 is connected: turning it on. \
         HDMI-1-0 reports a connection but shows nothing; turning it off."
    );
    assert_valid(&d, &snap);
}

#[test]
fn decide_turns_the_panel_on_beside_a_ghost_port_with_modes() {
    let snap = ghost(&hdmi_alone(), "HDMI-1-0", true);
    let d = decide(&snap, &[]);
    assert!(on(&d.layout, "eDP-1"));
    assert!(on(&d.layout, "HDMI-1-0"));
    assert!(
        d.summary()
            .contains("HDMI-1-0 reports a connection without an EDID; not counted as a display."),
        "{}",
        d.summary()
    );
    assert_valid(&d, &snap);
}

#[test]
fn decide_turns_the_panel_on_with_a_laptop_profile_and_against_one_that_leaves_it_off() {
    let snap = panel_dark();
    let dir = scratch("laptop");
    // Saved on the panel alone, from the editor's view of it: stale outputs off.
    let alone = unplugged(
        &unplugged(
            &unplugged(&capture("xrandr/demo.txt"), "HDMI-1-0"),
            "DP-1-2",
        ),
        "DP-1-3",
    );
    save(&dir, "laptop", &Layout::from_snapshot(&alone).0, &alone);
    let d = decide(&snap, &profiles(&dir, &snap));
    assert_eq!(d.profile.as_deref(), Some("laptop"));
    assert!(on(&d.layout, "eDP-1"));
    assert!(!on(&d.layout, "HDMI-1-0"));

    // A profile that fits the panel but turns it off: the fail-safe wins.
    let text = std::fs::read_to_string(dir.join("laptop.sh")).unwrap();
    let dark = text.replace("--output eDP-1 --primary", "--output eDP-1 --off --primary");
    assert_ne!(dark, text);
    std::fs::write(dir.join("laptop.sh"), dark).unwrap();
    let d = decide(&snap, &profiles(&dir, &snap));
    assert_eq!(d.profile.as_deref(), Some("laptop"));
    assert!(on(&d.layout, "eDP-1"), "{}", d.summary());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn decide_takes_a_wlr_randr_profile_that_fits_on_wayland() {
    let wl = capture("wayland/demo.json");
    let dir = scratch("wayland-fits");
    wayland_profile(&dir, "away", 1, &wl);
    let d = decide(&wl, &profiles(&dir, &wl));
    assert_eq!(d.profile.as_deref(), Some("away"));
    assert!(!d.layout.is_enabled(1));
    assert!(!d.layout.diff(&wl).is_empty());
    assert_eq!(d.summary(), "away fits.");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn decide_passes_over_an_x11_script_on_wayland() {
    let wl = capture("wayland/demo.json");
    let dir = scratch("wayland-x11");
    save_as(store(&dir, Kind::X11), "desk", &Layout::inferred(&wl), &wl);
    assert_eq!(store(&dir, Kind::X11).fitting(&wl).unwrap().len(), 1);
    let d = decide(&wl, &profiles(&dir, &wl));
    assert_eq!(d.profile, None);
    assert_eq!(d.summary(), "No profile fits.");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn decide_takes_the_first_by_name_on_wayland_when_two_fit() {
    let wl = capture("wayland/demo.json");
    let dir = scratch("wayland-two");
    wayland_profile(&dir, "other", 0, &wl);
    wayland_profile(&dir, "away", 1, &wl);
    let d = decide(&wl, &profiles(&dir, &wl));
    assert_eq!(d.profile.as_deref(), Some("away"));
    assert_eq!(d.others, ["other"]);
    assert!(d.summary().starts_with("away fits. Also fits: other."));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_missing_directory_has_no_profiles() {
    let dir = scratch("missing");
    let wl = capture("wayland/demo.json");
    assert!(profiles(&dir.join("none"), &wl).is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A fixture whose next apply changes the screens and then reports a failure.
struct Flaky {
    inner: FixtureBackend,
    fail: AtomicBool,
}

impl Backend for Flaky {
    fn query(&self) -> Result<Snapshot> {
        self.inner.query()
    }

    fn apply(&self, plan: &Plan) -> Result<ApplyOutcome> {
        let mut outcome = self.inner.apply(plan)?;
        if self.fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
            outcome.success = false;
            outcome.stderr = "xrandr: Configure crtc 2 failed\n".to_owned();
        }
        Ok(outcome)
    }

    fn dump(&self) -> Result<String> {
        self.inner.dump()
    }
}

fn watch(dir: &Path) -> Watch {
    let settings = Settings {
        revert_seconds: 0,
        layouts_dir: Some(dir.to_owned()),
        ..Settings::default()
    };
    Watch::new(
        Options::default(),
        settings,
        false,
        Arc::new(AtomicBool::new(false)),
    )
}

#[test]
fn the_loop_acts_on_the_second_equal_reading_only() {
    let dir = scratch("loop");
    let backend = Flaky {
        inner: FixtureBackend::demo(),
        fail: AtomicBool::new(false),
    };
    let demo = backend.query().unwrap();
    let mut w = watch(&dir);
    assert!(
        w.step(&backend).unwrap(),
        "a new set waits for a second reading"
    );
    assert!(!w.step(&backend).unwrap(), "acted");
    assert!(backend.inner.applied().is_empty(), "the demo needs nothing");

    backend.inner.set_state(unplugged(&demo, "DP-1-2"));
    assert!(w.step(&backend).unwrap(), "one reading is not enough");
    assert!(
        backend.inner.applied().is_empty(),
        "one reading is not enough"
    );
    assert!(!w.step(&backend).unwrap(), "acted");
    assert_eq!(backend.inner.applied().len(), 1);
    let now = backend.query().unwrap();
    assert!(now.outputs[now.find("DP-1-2").unwrap()].active.is_none());
    // The service's own apply sends RandR events: the next reading must not start another round.
    assert!(!w.step(&backend).unwrap(), "acted on this set already");
    assert_eq!(
        backend.inner.applied().len(),
        1,
        "acted on this set already"
    );

    // Moved by hand: the connections are the same, so the hand wins.
    let mut layout = Layout::inferred(&now);
    let hdmi = ix(&layout, "HDMI-1-0");
    layout.outputs[hdmi].pos.x += 100;
    backend.apply(&Plan::pending(&layout, &now)).unwrap();
    let moved = backend.query().unwrap();
    for _ in 0..3 {
        assert!(!w.step(&backend).unwrap(), "moved by hand");
    }
    assert_eq!(backend.inner.applied().len(), 2, "only the move");
    assert_eq!(backend.query().unwrap(), moved);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_loop_lights_the_panel_when_the_monitor_leaves_a_ghost_port() {
    let dir = scratch("ghost");
    let backend = FixtureBackend::demo();
    let lit = hdmi_alone();
    backend.set_state(ghost(&lit, "HDMI-1-0", false));
    let mut w = watch(&dir);
    w.step(&backend).unwrap();
    w.step(&backend).unwrap();
    assert_eq!(backend.applied().len(), 1);
    let now = backend.query().unwrap();
    assert!(now.outputs[now.find("eDP-1").unwrap()].active.is_some());
    assert!(now.outputs[now.find("HDMI-1-0").unwrap()].active.is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_apply_reverts_and_the_loop_goes_on() {
    let dir = scratch("failed");
    let backend = Flaky {
        inner: FixtureBackend::demo(),
        fail: AtomicBool::new(true),
    };
    let demo = backend.query().unwrap();
    let mut w = watch(&dir);
    let three = unplugged(&demo, "DP-1-2");
    backend.inner.set_state(three.clone());
    w.step(&backend).unwrap();
    assert!(w.step(&backend).is_err(), "the failure is reported");
    assert_eq!(backend.inner.applied().len(), 2, "the apply and its revert");
    assert_eq!(
        backend.inner.applied()[1],
        Plan::restore(&three),
        "reverted"
    );
    w.step(&backend).unwrap();
    assert_eq!(
        backend.inner.applied().len(),
        2,
        "not tried again on the same set"
    );

    backend.inner.set_state(unplugged(&three, "DP-1-3"));
    w.step(&backend).unwrap();
    w.step(&backend).unwrap();
    assert_eq!(
        backend.inner.applied().len(),
        3,
        "the next change is acted on"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_loop_acts_again_on_the_same_set_after_forget() {
    let dir = scratch("forget");
    let backend = FixtureBackend::demo();
    let demo = backend.query().unwrap();
    let three = unplugged(&demo, "DP-1-2");
    backend.set_state(three.clone());
    let mut w = watch(&dir);
    w.step(&backend).unwrap();
    w.step(&backend).unwrap();
    assert_eq!(backend.applied().len(), 1);

    backend.set_state(three);
    for _ in 0..3 {
        w.step(&backend).unwrap();
    }
    assert_eq!(backend.applied().len(), 1, "acted on this set already");

    w.forget();
    assert!(w.step(&backend).unwrap(), "forget: the set waits again");
    assert_eq!(backend.applied().len(), 1, "not yet");
    assert!(!w.step(&backend).unwrap(), "acted");
    assert_eq!(backend.applied().len(), 2, "acted again after forget");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn act_applies_the_wlr_randr_profile_that_fits_on_wayland() {
    let dir = scratch("act-wayland");
    let backend = FixtureBackend::demo_wayland();
    let wl = backend.query().unwrap();
    wayland_profile(&dir, "away", 1, &wl);
    watch(&dir).act(&backend, wl).unwrap();
    assert_eq!(backend.applied().len(), 1);
    let now = backend.query().unwrap();
    assert!(now.outputs[1].active.is_none(), "the profile turned it off");
    assert!(now.outputs[0].active.is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn act_without_a_layouts_directory_has_no_profiles() {
    let dir = scratch("act-no-dir");
    let backend = FixtureBackend::demo_wayland();
    let wl = backend.query().unwrap();
    watch(&dir.join("missing")).act(&backend, wl).unwrap();
    assert!(backend.applied().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}
