//! Screenlayout profiles: the user's own scripts (copied into `tests/fixtures/screenlayout/`)
//! loaded onto captured and synthetic xrandr states, the remap of outputs that are not
//! connected, and the round trip layout → script → layout.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use common::{ix, keys, link, rect, stuck};
use outlay::backend::{Backend, FixtureBackend, Plan};
use outlay::model::geometry::{Dir, Rect};
use outlay::model::layout::Layout;
use outlay::model::links::{Align, Side};
use outlay::model::profile::{ModeRequest, Profile, Remap, Target, description};
use outlay::model::{Dpi, Kind, Reflection, Rotation, Scaling, Snapshot};
use outlay::profiles::{self, ProfileStore, ReadError};
use outlay::script;
use outlay::tui::app::{App, Options, UiMode};
use outlay::tui::session::{Input, Session, Settings};
use outlay::wayland;
use outlay::xrandr::command;
use ratatui::crossterm::event::Event;

fn capture(name: &str) -> Snapshot {
    let path = format!(
        "{}/tests/fixtures/xrandr/{name}.txt",
        env!("CARGO_MANIFEST_DIR")
    );
    FixtureBackend::from_file(path.as_ref())
        .unwrap()
        .query()
        .unwrap()
}

fn profile(name: &str) -> Profile {
    let path = format!(
        "{}/tests/fixtures/screenlayout/{name}.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    Profile::parse(&std::fs::read_to_string(path).unwrap())
}

/// The profile loaded with its default remap.
fn load(snap: &Snapshot, name: &str) -> (Layout, Vec<String>) {
    let p = profile(name);
    let remap = p.default_remap(snap);
    p.layout(snap, &remap)
}

fn remap(snap: &Snapshot, pairs: &[(&str, Option<&str>)]) -> Remap {
    pairs
        .iter()
        .map(|&(from, to)| (from.to_owned(), to.map(|n| snap.find(n).unwrap())))
        .collect()
}

fn mode_of(layout: &Layout, name: &str) -> String {
    let i = ix(layout, name);
    layout.outputs[i].mode.as_ref().unwrap().summary()
}

#[test]
fn home_setup_maps_edp2_to_the_laptop_panel() {
    let snap = FixtureBackend::demo().query().unwrap();
    let p = profile("home-setup");
    assert_eq!(p.unmatched(&snap), ["eDP-2"]);
    assert_eq!(
        p.default_remap(&snap),
        remap(&snap, &[("eDP-2", Some("eDP-1"))]),
        "a free output with the same connector"
    );
    let (layout, notes) = load(&snap, "home-setup");
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(0, 853, 1920, 1080));
    assert_eq!(rect(&layout, "DP-1-2"), Rect::new(1920, 0, 2560, 1440));
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(1920, 1440, 1920, 1080));
    assert_eq!(mode_of(&layout, "eDP-1"), "1920x1080@165.01");
    assert_eq!(mode_of(&layout, "DP-1-2"), "2560x1440@143.91");
    assert_eq!(
        mode_of(&layout, "HDMI-1-0"),
        "1920x1080@59.94",
        "no --rate: the first mode with that name"
    );
    assert_eq!(layout.primary(), Some(ix(&layout, "DP-1-2")));
    assert!(
        !layout.is_enabled(ix(&layout, "DP-1-3")),
        "not mentioned: left as it is"
    );
    assert_eq!(
        link(&layout, "eDP-1"),
        stuck("DP-1-2", Side::Below, Align::Start, 0)
    );
    assert_eq!(
        link(&layout, "HDMI-1-0"),
        stuck("DP-1-2", Side::LeftOf, Align::End, 493)
    );
}

#[test]
fn home_setup_save_on_the_demo() {
    let snap = FixtureBackend::demo().query().unwrap();
    let (layout, notes) = load(&snap, "home-setup_save");
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(mode_of(&layout, "HDMI-1-0"), "1920x1080@60.00");
    assert_eq!(rect(&layout, "DP-1-2"), Rect::new(0, 0, 2560, 1440));
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(2560, 0, 1920, 1080));
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(0, 1440, 1920, 1080));
}

#[test]
fn a_rate_that_does_not_exist_picks_the_nearest_and_a_missing_output_is_skipped() {
    let snap = capture("laptop-edp-hdmi");
    let p = profile("home-setup_save");
    assert_eq!(p.unmatched(&snap), ["eDP-2", "DP-1-2"]);
    assert_eq!(
        p.default_remap(&snap),
        remap(&snap, &[("eDP-2", Some("eDP-1")), ("DP-1-2", None)])
    );
    let (layout, notes) = load(&snap, "home-setup_save");
    assert_eq!(notes, ["DP-1-2 is not connected; skipped."]);
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(0, 1440, 1920, 1080));
    // The profile asks for 60.00 Hz; the TV offers 59.94, 50.00 and slower at 1920x1080.
    assert_eq!(mode_of(&layout, "HDMI-1-0"), "1920x1080@59.94");
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(2560, 0, 1920, 1080));
    assert_eq!(
        layout.primary(),
        Some(ix(&layout, "eDP-1")),
        "the profile's primary was skipped, so the live one stays"
    );
}

#[test]
fn tv_home_on_the_live_capture() {
    let snap = capture("laptop-edp-hdmi");
    let p = profile("tv-home");
    assert!(p.unmatched(&snap).is_empty());
    let (layout, notes) = load(&snap, "tv-home");
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(0, 0, 2560, 1440));
    assert_eq!(mode_of(&layout, "HDMI-1-0"), "2560x1440@59.95");
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(0, 1440, 1920, 1080));
    assert_eq!(layout.primary(), Some(ix(&layout, "eDP-1")));
    assert_eq!(
        link(&layout, "HDMI-1-0"),
        stuck("eDP-1", Side::Above, Align::Start, 0),
        "the primary is the root"
    );
    let changes: Vec<String> = layout.diff(&snap).iter().map(|d| d.to_string()).collect();
    assert_eq!(changes.len(), 2, "{changes:?}");
}

#[test]
fn a_repeated_off_and_a_profile_that_leaves_an_output_alone() {
    let snap = FixtureBackend::demo().query().unwrap();
    let (layout, notes) = load(&snap, "monitors-only-dynamic");
    assert!(notes.is_empty(), "{notes:?}");
    assert!(!layout.is_enabled(ix(&layout, "eDP-1")));
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(0, 0, 1920, 1080));
    assert_eq!(rect(&layout, "DP-1-2"), Rect::new(1920, 0, 1920, 1080));
    assert_eq!(mode_of(&layout, "DP-1-2"), "1920x1080@119.88");
    assert_eq!(layout.primary(), Some(ix(&layout, "DP-1-2")));
}

#[test]
fn work_setup_on_a_dock_with_a_chosen_remap() {
    let snap = capture("dock-mst-3");
    let p = profile("work-setup-2");
    assert_eq!(p.unmatched(&snap), ["DP-4"]);
    assert_eq!(
        p.default_remap(&snap),
        remap(&snap, &[("DP-4", Some("DP-2.3"))]),
        "the first free DP output"
    );
    let (layout, notes) = p.layout(&snap, &remap(&snap, &[("DP-4", Some("eDP-1"))]));
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(rect(&layout, "DP-2.1"), Rect::new(0, 0, 2560, 1440));
    assert_eq!(rect(&layout, "DP-2.2"), Rect::new(2560, 0, 2560, 1440));
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(5120, 360, 1920, 1080));
    assert!(!layout.is_enabled(ix(&layout, "DP-2.3")));
    assert_eq!(layout.primary(), Some(ix(&layout, "DP-2.2")));
    assert!(
        layout.diff(&snap).is_empty(),
        "the dock capture is this very layout"
    );
}

#[test]
fn identical_positions_become_a_mirror() {
    let snap = FixtureBackend::demo().query().unwrap();
    let p = profile("mirror-work-setup");
    assert_eq!(p.unmatched(&snap), ["DVI-I-3-2", "DVI-I-2-1"]);
    assert_eq!(
        p.default_remap(&snap),
        remap(&snap, &[("DVI-I-3-2", None), ("DVI-I-2-1", None)]),
        "no free DVI output"
    );
    let chosen = remap(
        &snap,
        &[("DVI-I-3-2", Some("DP-1-3")), ("DVI-I-2-1", Some("DP-1-2"))],
    );
    let (layout, notes) = p.layout(&snap, &chosen);
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(rect(&layout, "DP-1-3"), Rect::new(0, 0, 2560, 1440));
    assert_eq!(rect(&layout, "DP-1-2"), Rect::new(2560, 0, 2560, 1440));
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(2560, 0, 2560, 1440));
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(5120, 360, 1920, 1080));
    assert_eq!(
        link(&layout, "HDMI-1-0"),
        stuck("DP-1-2", Side::Same, Align::Start, 0),
        "the primary is the one mirrored"
    );
    assert!(layout.overlapping_pairs().is_empty());

    // Skipping both: the mirror has nothing to mirror, and says so.
    let (layout, notes) = load(&snap, "mirror-work-setup");
    assert_eq!(
        notes,
        [
            "DVI-I-3-2 is not connected; skipped.",
            "DVI-I-2-1 is not connected; skipped."
        ]
    );
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(0, 0, 2560, 1440));
}

#[test]
fn a_rotated_profile_starting_at_x_16_is_normalised() {
    let snap = FixtureBackend::demo().query().unwrap();
    let p = profile("home-setup-rotr");
    let chosen = remap(
        &snap,
        &[
            ("DP-4", Some("eDP-1")),
            ("DP-2", Some("DP-1-2")),
            ("HDMI-0", Some("HDMI-1-0")),
        ],
    );
    let (layout, notes) = p.layout(&snap, &chosen);
    assert!(notes.is_empty(), "{notes:?}");
    // xrandr moves the top-left corner to 0,0 too.
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(0, 0, 1920, 1080));
    assert_eq!(rect(&layout, "DP-1-2"), Rect::new(1920, 0, 1440, 2560));
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(1440, 2560, 1920, 1080));
    assert_eq!(
        link(&layout, "eDP-1"),
        stuck("DP-1-2", Side::Below, Align::End, 0)
    );
}

#[test]
fn relative_options_become_links() {
    let snap = FixtureBackend::demo().query().unwrap();
    let p = Profile::parse(
        "xrandr --output DP-1-2 --primary --mode 2560x1440 --pos 0x0 \
         --output eDP-1 --mode 1920x1080 --below DP-1-2 \
         --output HDMI-1-0 --auto --left-of eDP-1 --output DP-1-3 --off\n",
    );
    let (layout, notes) = p.layout(&snap, &Vec::new());
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(
        link(&layout, "eDP-1"),
        stuck("DP-1-2", Side::Below, Align::Start, 0)
    );
    assert_eq!(
        link(&layout, "HDMI-1-0"),
        stuck("eDP-1", Side::LeftOf, Align::Start, 0)
    );
    assert_eq!(rect(&layout, "HDMI-1-0"), Rect::new(0, 1440, 3840, 2160));
    assert_eq!(rect(&layout, "eDP-1"), Rect::new(3840, 1440, 1920, 1080));
    assert_eq!(rect(&layout, "DP-1-2"), Rect::new(3840, 0, 2560, 1440));
}

/// Layouts that went through the editor: they must survive a save and a load unchanged.
fn edited_layouts() -> Vec<(String, Snapshot, Layout)> {
    let mut out = Vec::new();
    for name in [
        "demo",
        "scaled",
        "mirror",
        "rotated-left",
        "dock-mst-3",
        "laptop-edp-hdmi",
    ] {
        let snap = if name == "demo" {
            FixtureBackend::demo().query().unwrap()
        } else {
            capture(name)
        };
        out.push((
            format!("{name} as it is"),
            snap.clone(),
            Layout::inferred(&snap),
        ));
    }
    let snap = FixtureBackend::demo().query().unwrap();
    let mut layout = Layout::inferred(&snap);
    let dp13 = ix(&layout, "DP-1-3");
    let edp = ix(&layout, "eDP-1");
    layout.toggle(&snap, dp13).unwrap();
    layout.rotate(dp13, true).unwrap();
    layout.nudge(edp, Dir::Right, 50).unwrap();
    layout.set_primary(edp).unwrap();
    layout
        .stick(
            &snap,
            ix(&layout, "HDMI-1-0"),
            edp,
            Side::Below,
            Align::Center,
        )
        .unwrap();
    out.push(("demo, edited".to_owned(), snap, layout));
    out
}

#[test]
fn the_dock_scripts_keep_their_dpi() {
    // `--dpi 96` went into both scripts after the X screen lost its millimetres: without it,
    // xrandr scales 0 mm to 0 mm and the server rejects the new screen size.
    let snap = capture("dock-mst-3");
    let p = profile("work-setup-monitors-only");
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    assert_eq!(p.physical.dpi, Some(Dpi::Value(96.0)));
    let (layout, notes) = load(&snap, "work-setup-monitors-only");
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(rect(&layout, "DP-2.2"), Rect::new(0, 0, 2560, 1440));
    assert_eq!(rect(&layout, "DP-2.1"), Rect::new(2560, 0, 2560, 1440));
    assert!(!layout.is_enabled(ix(&layout, "eDP-1")));
    assert_eq!(layout.physical.dpi, Some(Dpi::Value(96.0)));
    let argv = command::argv(&Plan::pending(&layout, &snap));
    assert_eq!(argv[..3], ["--dpi", "96", "--output"], "{argv:?}");

    let snap = FixtureBackend::demo().query().unwrap();
    let (layout, notes) = load(&snap, "no-setup");
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(layout.physical.dpi, Some(Dpi::Value(96.0)));
}

#[test]
fn a_dpi_taken_from_an_output_follows_the_remap() {
    let snap = FixtureBackend::demo().query().unwrap();
    let p = Profile::parse("xrandr --dpi eDP-2 --output eDP-2 --mode 1920x1080 --pos 0x0\n");
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    let (layout, notes) = p.layout(&snap, &remap(&snap, &[("eDP-2", Some("eDP-1"))]));
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(layout.physical.dpi, Some(Dpi::Output("eDP-1".to_owned())));
    let (layout, notes) = p.layout(&snap, &remap(&snap, &[("eDP-2", None)]));
    assert_eq!(
        notes,
        [
            "eDP-2 is not connected; skipped.",
            "--dpi eDP-2: eDP-2 is not connected; ignored."
        ]
    );
    assert_eq!(layout.physical.dpi, None);
}

#[test]
fn a_saved_layout_loads_back_the_same() {
    for (what, snap, mut layout) in edited_layouts() {
        // Links are not stored in scripts; loading infers them from the positions.
        layout.infer_links();
        let text = command::script(&layout);
        let p = Profile::parse(&text);
        assert!(p.warnings.is_empty(), "{what}: {:?}", p.warnings);
        assert!(p.unmatched(&snap).is_empty(), "{what}");
        let (loaded, notes) = p.layout(&snap, &Vec::new());
        assert!(notes.is_empty(), "{what}: {notes:?}");
        layout.restore = loaded.restore.clone();
        assert_eq!(loaded, layout, "{what}\n{text}");
    }
}

// --- The editor: `w`, `e`, the picker and the remap dialog, through the session ------------------

/// A fresh, empty directory for one test; never `~/.screenlayout`.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("outlay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_fixture(dir: &Path, name: &str) {
    let from = format!(
        "{}/tests/fixtures/screenlayout/{name}.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::copy(from, dir.join(format!("{name}.sh"))).unwrap();
}

struct NoInput;

impl Input for NoInput {
    fn drain(&mut self) {}
}

fn session<'a>(backend: &'a FixtureBackend, dir: Option<&Path>) -> Session<'a> {
    let app = App::new(backend.query().unwrap(), Options::default());
    let settings = Settings {
        layouts_dir: dir.map(Path::to_owned),
        ..Settings::default()
    };
    Session::new(app, backend, settings, Arc::new(AtomicBool::new(false)))
}

fn press(s: &mut Session, script: &str) {
    for key in keys(script) {
        s.handle_event(&Event::Key(key), Instant::now());
        s.perform(&mut NoInput);
    }
}

fn status(s: &Session) -> String {
    s.app
        .status
        .as_ref()
        .map(|st| st.text.clone())
        .unwrap_or_default()
}

#[test]
fn w_saves_and_asks_before_overwriting() {
    let dir = scratch("save");
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, Some(&dir));
    press(&mut s, "w");
    assert_eq!(s.app.mode, UiMode::SavePrompt(String::new()));
    press(&mut s, "desk<Enter>");
    let path = dir.join("desk.sh");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(
        saved.starts_with("#!/bin/sh\n# generated by outlay "),
        "{saved}"
    );
    assert!(saved.contains("--output DP-1-2 --primary --mode 2560x1440 --rate 143.91"));
    assert!(status(&s).starts_with("Saved "), "{}", status(&s));
    assert!(status(&s).ends_with("desk.sh."), "{}", status(&s));
    assert_eq!(s.app.profile.as_deref(), Some("desk"));
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    assert!(backend.applied().is_empty(), "saving never runs xrandr");

    // A change: the prompt starts with the profile's name and the save asks first.
    press(&mut s, "3<A-l>w");
    assert_eq!(s.app.mode, UiMode::SavePrompt("desk".to_owned()));
    press(&mut s, "<Enter>");
    let UiMode::Overwrite(plan) = &s.app.mode else {
        panic!("no question: {:?}", s.app.mode)
    };
    let changed: Vec<&String> = plan.diff.iter().filter(|l| !l.starts_with("  ")).collect();
    assert_eq!(changed.len(), 2, "{changed:?}");
    assert!(changed[0].starts_with("- ") && changed[0].contains("--pos 2240x1440"));
    assert!(changed[1].starts_with("+ ") && changed[1].contains("--pos 2250x1440"));
    press(&mut s, "n");
    assert_eq!(status(&s), "Not saved.");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);

    press(&mut s, ":w<Enter>y");
    let now = std::fs::read_to_string(&path).unwrap();
    assert!(now.contains("--pos 2250x1440"), "{now}");
    press(&mut s, ":w desk<Enter>");
    assert!(
        status(&s).ends_with("desk.sh is up to date."),
        "{}",
        status(&s)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn saving_over_a_hand_written_script_keeps_its_other_lines() {
    let dir = scratch("keep-lines");
    let path = dir.join("mine.sh");
    let mine = "#!/bin/sh\n# my desk\nxrandr --output eDP-1 --auto\nfeh --bg-fill ~/wall.png\n";
    std::fs::write(&path, mine).unwrap();
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, Some(&dir));
    press(&mut s, ":w mine<Enter>y");
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "#!/bin/sh");
    assert!(lines[1].starts_with("# generated by outlay "));
    assert_eq!(
        lines[2..6],
        [
            "# outlay: HDMI-1-0 = Philips Philips FTV 16843009",
            "# outlay: DP-1-2 = Dell DELL U2719D 7K5VQ93",
            "# outlay: eDP-1 = AUO B156HAN12.H Unknown",
            "# outlay: DP-1-3 = LG LG HDR 4K 104NTAB9N123",
        ]
    );
    assert_eq!(lines[6], "# my desk");
    assert!(lines[7].starts_with("xrandr --output HDMI-1-0 "));
    assert_eq!(lines.last(), Some(&"feh --bg-fill ~/wall.png"));

    // A second save replaces the identity lines of another desk and keeps the rest.
    let other = text.replace("Dell DELL U2719D 7K5VQ93", "Other Monitor 1") + "# outlay: X = Y\n";
    std::fs::write(&path, &other).unwrap();
    press(&mut s, ":w mine<Enter>y");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn saving_over_a_script_keeps_its_dpi() {
    let dir = scratch("keep-dpi");
    copy_fixture(&dir, "work-setup-monitors-only");
    let path = dir.join("work-setup-monitors-only.sh");
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, Some(&dir));
    press(&mut s, ":w work-setup-monitors-only<Enter>y");
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "#!/bin/sh");
    assert!(lines[1].starts_with("# generated by outlay "));
    assert!(lines[2].starts_with("# outlay: HDMI-1-0 = "));
    assert!(
        lines[6].starts_with("xrandr --dpi 96 --output HDMI-1-0 --mode 1920x1080 "),
        "{text}"
    );
    assert_eq!(text.matches("--dpi").count(), 1, "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_opened_profile_applies_and_saves_its_dpi_until_undone() {
    let dir = scratch("open-dpi");
    copy_fixture(&dir, "no-setup");
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, Some(&dir));
    press(&mut s, ":e no-setup<Enter>");
    assert!(
        status(&s).starts_with("Opened no-setup: "),
        "no warning about --dpi: {}",
        status(&s)
    );
    press(&mut s, ":w copy<Enter>");
    let copy = std::fs::read_to_string(dir.join("copy.sh")).unwrap();
    assert!(copy.contains("\nxrandr --dpi 96 --output "), "{copy}");

    press(&mut s, "u:w undone<Enter>");
    let undone = std::fs::read_to_string(dir.join("undone.sh")).unwrap();
    assert!(
        !undone.contains("--dpi"),
        "the undo step takes the DPI back:\n{undone}"
    );

    press(&mut s, "<C-r>a");
    let UiMode::ConfirmApply(preview) = &s.app.mode else {
        panic!("no confirmation: {:?} {}", s.app.mode, status(&s))
    };
    assert!(
        preview.command.starts_with("xrandr --dpi 96 --output "),
        "{}",
        preview.command
    );
    press(&mut s, "<Enter>");
    let applied = backend.applied_argv();
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_eq!(applied[0][..3], ["--dpi", "96", "--output"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn e_opens_the_picker_and_a_profile_becomes_pending() {
    let dir = scratch("open");
    copy_fixture(&dir, "tv-home");
    copy_fixture(&dir, "home-setup");
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, Some(&dir));
    press(&mut s, "e");
    let UiMode::Profiles(picker) = &s.app.mode else {
        panic!("no picker: {:?} {}", s.app.mode, status(&s))
    };
    let names: Vec<&str> = picker.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["home-setup", "tv-home"]);
    assert_eq!(picker.items[0].unmatched, ["eDP-2"]);
    assert!(picker.items[1].unmatched.is_empty());

    press(&mut s, "j<Enter>");
    assert_eq!(s.app.mode, UiMode::Normal);
    assert_eq!(s.app.profile.as_deref(), Some("tv-home"));
    assert_eq!(rect(&s.app.layout, "HDMI-1-0"), Rect::new(0, 0, 2560, 1440));
    assert_eq!(rect(&s.app.layout, "eDP-1"), Rect::new(0, 1440, 1920, 1080));
    assert!(!s.app.layout.is_enabled(ix(&s.app.layout, "DP-1-2")));
    assert!(
        status(&s).starts_with("Opened tv-home: 3 pending changes."),
        "{}",
        status(&s)
    );
    assert!(
        backend.applied().is_empty(),
        "opening only stages the changes"
    );

    press(&mut s, "u");
    assert!(
        s.app.pending().is_empty(),
        "one undo step for the whole profile"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_missing_output_is_remapped_in_a_dialog() {
    let dir = scratch("remap");
    copy_fixture(&dir, "home-setup");
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, Some(&dir));
    press(&mut s, ":e home-setup<Enter>");
    let UiMode::Remap(dialog) = &s.app.mode else {
        panic!("no remap: {:?} {}", s.app.mode, status(&s))
    };
    let edp = ix(&s.app.layout, "eDP-1");
    let dp13 = ix(&s.app.layout, "DP-1-3");
    assert_eq!(dialog.rows, [("eDP-2".to_owned(), Some(edp))]);
    assert_eq!(dialog.free, [edp, dp13]);
    press(&mut s, "l");
    let UiMode::Remap(dialog) = &s.app.mode else {
        panic!()
    };
    assert_eq!(dialog.rows[0].1, Some(dp13));
    press(&mut s, "l");
    let UiMode::Remap(dialog) = &s.app.mode else {
        panic!()
    };
    assert_eq!(dialog.rows[0].1, None, "then skip");
    press(&mut s, "h<Enter>");
    assert_eq!(s.app.mode, UiMode::Normal);
    assert_eq!(
        rect(&s.app.layout, "DP-1-3"),
        Rect::new(1920, 1440, 1920, 1080)
    );
    assert_eq!(mode_of(&s.app.layout, "DP-1-3"), "1920x1080@60.00");
    assert!(
        status(&s).contains("DP-1-3 has no 165.01 Hz at 1920x1080; using 60.00 Hz."),
        "a 165 Hz request on a 60 Hz monitor: {}",
        status(&s)
    );

    // Esc leaves everything as it was.
    press(&mut s, "u:e home-setup<Enter><Esc>");
    assert_eq!(s.app.mode, UiMode::Normal);
    assert!(s.app.pending().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn profile_errors_are_reported() {
    let backend = FixtureBackend::demo();
    let mut s = session(&backend, None);
    press(&mut s, "e");
    assert_eq!(status(&s), "No layouts directory is set.");
    press(&mut s, "wx<Enter>");
    assert_eq!(status(&s), "No layouts directory is set.");

    let dir = scratch("errors");
    let mut s = session(&backend, Some(&dir));
    press(&mut s, "e");
    assert!(
        status(&s).starts_with("There are no profiles in "),
        "{}",
        status(&s)
    );
    press(&mut s, ":e nothing<Enter>");
    assert!(status(&s).starts_with("Could not read "), "{}", status(&s));
    press(&mut s, "w<Enter>");
    assert_eq!(status(&s), "Type a name for the profile.");
    assert!(matches!(s.app.mode, UiMode::SavePrompt(_)));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The profile `ProfileStore::save` would write for the layout `snap` shows.
fn saved(snap: &Snapshot) -> Profile {
    let ids: Vec<(String, String)> = snap
        .outputs
        .iter()
        .filter(|o| o.is_connected())
        .map(|o| (o.name.clone(), description(o)))
        .collect();
    let command = command::script_command(&Layout::inferred(snap));
    Profile::parse(&script::save_text(None, &ids, &command))
}

/// `snap` with the monitors on outputs `a` and `b` swapped.
fn swapped(snap: &Snapshot, a: &str, b: &str) -> Snapshot {
    let mut snap = snap.clone();
    let (a, b) = (snap.find(a).unwrap(), snap.find(b).unwrap());
    let id = snap.outputs[a].identity.take();
    snap.outputs[a].identity = std::mem::replace(&mut snap.outputs[b].identity, id);
    snap
}

#[test]
fn fit_the_same_monitors_on_the_same_ports() {
    let demo = capture("demo");
    assert_eq!(saved(&demo).fit(&demo), Some(vec![]));
}

#[test]
fn fit_a_monitor_on_another_port_is_remapped() {
    let demo = capture("demo");
    let three = common::unplugged(&demo, "DP-1-3");
    let p = saved(&three);
    // The Dell moves from DP-1-2 to DP-1-3.
    let moved = common::unplugged(&swapped(&demo, "DP-1-2", "DP-1-3"), "DP-1-2");
    let found = p.fit(&moved).unwrap();
    assert_eq!(found, remap(&moved, &[("DP-1-2", Some("DP-1-3"))]));
    let (layout, _) = p.layout(&moved, &found);
    let was = Layout::inferred(&three);
    let i = moved.find("DP-1-3").unwrap();
    assert!(layout.outputs[i].enabled);
    assert_eq!(
        layout.outputs[i].pos,
        was.outputs[three.find("DP-1-2").unwrap()].pos
    );
}

#[test]
fn fit_two_monitors_that_swapped_ports() {
    let demo = capture("demo");
    let p = saved(&demo);
    let other = swapped(&demo, "HDMI-1-0", "DP-1-2");
    let found = p.fit(&other).unwrap();
    assert_eq!(
        found,
        remap(
            &other,
            &[("HDMI-1-0", Some("DP-1-2")), ("DP-1-2", Some("HDMI-1-0"))]
        )
    );
}

#[test]
fn fit_needs_the_same_monitor_on_a_port() {
    let demo = capture("demo");
    let p = saved(&demo);
    let mut other = demo.clone();
    let i = other.find("DP-1-2").unwrap();
    other.outputs[i].identity.as_mut().unwrap().serial = Some("ANOTHER".to_owned());
    assert_eq!(p.fit(&other), None);
}

#[test]
fn fit_needs_exactly_the_saved_monitors() {
    let demo = capture("demo");
    let three = common::unplugged(&demo, "DP-1-3");
    assert_eq!(saved(&three).fit(&demo), None, "one monitor more");
    assert_eq!(saved(&demo).fit(&three), None, "one monitor less");
}

#[test]
fn fit_never_takes_a_script_without_identity_lines() {
    let demo = capture("demo");
    let two = common::unplugged(&common::unplugged(&demo, "HDMI-1-0"), "DP-1-3");
    // Its ports are exactly the connected ones, but it may have been made for other monitors.
    let both = Profile::parse(
        "xrandr --output eDP-1 --auto --output DP-1-2 --auto --output HDMI-1-0 --off",
    );
    assert_eq!(both.fit(&two), None);
}

// --- Wayland: wlr-randr scripts ---------------------------------------------------------------------

fn wayland_demo() -> Snapshot {
    FixtureBackend::demo_wayland().query().unwrap()
}

fn wayland_capture(name: &str) -> Snapshot {
    let path = format!(
        "{}/tests/fixtures/wayland/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    FixtureBackend::from_file(path.as_ref())
        .unwrap()
        .query()
        .unwrap()
}

fn store(dir: &Path, kind: Kind) -> ProfileStore {
    ProfileStore {
        dir: dir.to_owned(),
        kind,
    }
}

fn identities(snap: &Snapshot) -> Vec<(String, String)> {
    snap.outputs
        .iter()
        .filter(|o| o.is_connected())
        .map(|o| (o.name.clone(), description(o)))
        .collect()
}

const HOME_WLR: &str = "#!/bin/sh\n\
    # generated by outlay 0.0.0\n\
    # outlay: eDP-1 = Samsung Display Corp. ATNA40YK07-1 Unknown\n\
    wlr-randr --output eDP-1 --on --mode 2880x1800@60.001Hz --pos 560,1440 --transform 90 --scale 2 \\\n          \
    --output DP-3 --on --custom-mode 1280x720 --pos 0,0 --transform flipped --scale 1.25 \\\n          \
    --output DP-4 --off\n";

#[test]
fn a_wlr_randr_script_reads_into_entries() {
    let p = Profile::parse(HOME_WLR);
    assert_eq!(p.kind, Some(Kind::Wayland));
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    assert_eq!(
        p.identities,
        [(
            "eDP-1".to_owned(),
            "Samsung Display Corp. ATNA40YK07-1 Unknown".to_owned()
        )]
    );
    let targets: Vec<&Target> = p.entries.iter().map(|e| &e.target).collect();
    assert_eq!(
        targets,
        [
            &Target::Name("eDP-1".to_owned()),
            &Target::Name("DP-3".to_owned()),
            &Target::Name("DP-4".to_owned()),
        ]
    );
    let edp = &p.entries[0];
    assert!(!edp.off);
    assert_eq!(
        edp.mode,
        Some(ModeRequest::Size {
            width: 2880,
            height: 1800
        })
    );
    assert_eq!(edp.rate, Some(60.001));
    assert_eq!(edp.pos.map(|p| (p.x, p.y)), Some((560, 1440)));
    assert_eq!(edp.rotation, Some(Rotation::Left));
    assert_eq!(edp.reflection, Some(Reflection::Normal));
    assert_eq!(edp.scaling, Some(Scaling::Logical(2.0)));
    let dp3 = &p.entries[1];
    assert_eq!(
        dp3.mode,
        Some(ModeRequest::Custom {
            width: 1280,
            height: 720
        })
    );
    assert_eq!(dp3.rate, None);
    assert_eq!(dp3.rotation, Some(Rotation::Normal));
    assert_eq!(dp3.reflection, Some(Reflection::X));
    assert_eq!(dp3.scaling, Some(Scaling::Logical(1.25)));
    assert!(p.entries[2].off);
}

#[test]
fn a_wlr_randr_call_is_found_among_other_commands() {
    for line in [
        "/usr/bin/wlr-randr --output A --off",
        "exec wlr-randr --output A --off",
        "WAYLAND_DISPLAY=wayland-1 wlr-randr --output A --off",
        "sleep 1; wlr-randr --output A --off",
        "wlr-randr \\\n  --output A \\\n  --off",
    ] {
        let p = Profile::parse(&format!("#!/bin/sh\n{line}\n"));
        assert_eq!(p.kind, Some(Kind::Wayland), "{line}");
        assert!(p.warnings.is_empty(), "{line}: {:?}", p.warnings);
        assert_eq!(p.entries.len(), 1, "{line}");
        assert!(p.entries[0].off, "{line}");
    }
    let commented = Profile::parse("# wlr-randr --output A --off\n");
    assert_eq!(commented.kind, None);
}

#[test]
fn the_program_a_script_calls_is_its_kind() {
    assert_eq!(
        Profile::parse("xrandr --output A --off\n").kind,
        Some(Kind::X11)
    );
    assert_eq!(
        Profile::parse("wlr-randr --output A --off\n").kind,
        Some(Kind::Wayland)
    );
    let neither = Profile::parse("#!/bin/sh\nfeh --bg-fill x.png\n");
    assert_eq!(neither.kind, None);
    assert_eq!(
        neither.warnings,
        ["The script calls neither xrandr nor wlr-randr."]
    );
    assert!(neither.entries.is_empty());
}

#[test]
fn a_script_that_calls_both_programs_reads_one_of_them() {
    for text in [
        "xrandr --output X --off\nwlr-randr --output W --off\n",
        "wlr-randr --output W --off\nxrandr --output X --off\n",
    ] {
        let p = Profile::parse(text);
        let (program, only) = match p.kind {
            Some(Kind::X11) => ("xrandr", "X"),
            Some(Kind::Wayland) => ("wlr-randr", "W"),
            None => panic!("a script that calls programs has a kind: {text}"),
        };
        assert_eq!(
            p.warnings,
            [format!(
                "The script calls both xrandr and wlr-randr; only the {program} calls are read."
            )],
            "{text}"
        );
        let targets: Vec<&Target> = p.entries.iter().map(|e| &e.target).collect();
        assert_eq!(targets, [&Target::Name(only.to_owned())], "{text}");
    }
}

#[test]
fn wlr_randr_options_outlay_ignores_are_skipped_with_their_values() {
    let p = Profile::parse(
        "wlr-randr --output A --toggle --adaptive-sync enabled --render-bit-depth 10 \
         --json --dryrun --pos 5,6 --scale 2\n",
    );
    assert_eq!(
        p.warnings,
        [
            "--toggle is not supported; ignored.",
            "--adaptive-sync is not supported; ignored.",
            "--render-bit-depth is not supported; ignored.",
            "--json is not supported; ignored.",
            "--dryrun is not supported; ignored.",
        ]
    );
    let a = &p.entries[0];
    assert_eq!(a.pos.map(|p| (p.x, p.y)), Some((5, 6)));
    assert_eq!(a.scaling, Some(Scaling::Logical(2.0)));
}

#[test]
fn a_value_that_is_not_valid_is_ignored_with_a_warning() {
    for (option, value, what) in [
        ("--pos", "1x2", "position"),
        ("--pos", "left", "position"),
        ("--mode", "fast", "mode"),
        ("--transform", "sideways", "transform"),
        ("--scale", "0", "scale"),
        ("--scale", "-1", "scale"),
        ("--scale", "big", "scale"),
    ] {
        let p = Profile::parse(&format!("wlr-randr --output A --on {option} {value}\n"));
        assert_eq!(p.warnings.len(), 1, "{option} {value}: {:?}", p.warnings);
        assert!(
            p.warnings[0].ends_with(&format!(": {value:?} is not a valid {what}; ignored.")),
            "{option} {value}: {:?}",
            p.warnings
        );
        let a = &p.entries[0];
        assert_eq!(
            (a.pos, a.mode.as_ref(), a.rotation, a.scaling.as_ref()),
            (None, None, None, None),
            "{option} {value}"
        );
    }
}

#[test]
fn xrandr_scripts_still_read_as_before() {
    let p = profile("home-setup");
    assert_eq!(p.kind, Some(Kind::X11));
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn a_mode_text_reads_its_size_and_rate() {
    assert_eq!(wayland::parse_mode("1920x1080"), Some((1920, 1080, None)));
    assert_eq!(
        wayland::parse_mode("1920x1080@60Hz"),
        Some((1920, 1080, Some(60.0)))
    );
    assert_eq!(
        wayland::parse_mode("2560x1440@143.912"),
        Some((2560, 1440, Some(143.912)))
    );
    assert_eq!(
        wayland::parse_mode("1920x1080@0Hz"),
        Some((1920, 1080, None))
    );
    for bad in [
        "fast",
        "1920x",
        "x1080",
        "1920x1080@fast",
        "1920x1080@-1Hz",
        "",
    ] {
        assert_eq!(wayland::parse_mode(bad), None, "{bad:?}");
    }
}

#[test]
fn layouts_survive_the_round_trip_through_a_wayland_script() {
    let dir = scratch("wl-round");
    let store = store(&dir, Kind::Wayland);
    for name in [
        "demo",
        "laptop-scaled",
        "rotated",
        "disabled-head",
        "custom-mode",
        "no-current-mode",
        "no-serial",
    ] {
        let snap = wayland_capture(name);
        let mut layout = Layout::inferred(&snap);
        layout.restore = vec![None; layout.len()];
        let saved = store.save("p", &layout, &snap).unwrap();
        let p = Profile::parse(&saved.text);
        assert_eq!(p.kind, Some(Kind::Wayland), "{name}");
        assert!(p.warnings.is_empty(), "{name}: {:?}", p.warnings);
        assert!(p.unmatched(&snap).is_empty(), "{name}");
        let (mut loaded, notes) = p.layout(&snap, &Vec::new());
        assert!(notes.is_empty(), "{name}: {notes:?}");
        for i in 0..layout.len() {
            if !layout.is_enabled(i) && !loaded.is_enabled(i) {
                loaded.outputs[i] = layout.outputs[i].clone();
            }
        }
        assert_eq!(loaded, layout, "{name}: {}", saved.text);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wayland_save_is_a_script_with_identity_lines_and_one_call() {
    let dir = scratch("wl-save-text");
    let snap = wayland_demo();
    let layout = Layout::inferred(&snap);
    let saved = store(&dir, Kind::Wayland)
        .save("desk", &layout, &snap)
        .unwrap();
    assert_eq!(saved.name, "desk");
    assert_eq!(saved.path, dir.join("desk.sh"));
    assert_eq!(saved.old, None);
    let identity_lines: String = identities(&snap)
        .iter()
        .map(|(name, desc)| format!("# outlay: {name} = {desc}\n"))
        .collect();
    assert_eq!(
        saved.text,
        format!(
            "#!/bin/sh\n{}\n{identity_lines}{}\n",
            script::script_header(),
            outlay::wayland::command::script_command(&layout)
        )
    );
    assert!(!saved.path.exists(), "save only says what it would write");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wayland_save_keeps_the_other_lines_of_a_script() {
    let dir = scratch("wl-keep");
    let snap = wayland_demo();
    let layout = Layout::inferred(&snap);
    let store = store(&dir, Kind::Wayland);
    let old = "#!/bin/sh\n# my desk\nwlr-randr --output eDP-1 --on \\\n  --scale 3\nswaybg -i  ~/wall.png\n";
    std::fs::write(dir.join("mine.sh"), old).unwrap();
    let saved = store.save("mine", &layout, &snap).unwrap();
    assert_eq!(saved.old.as_deref(), Some(old));
    let lines: Vec<&str> = saved.text.lines().collect();
    assert_eq!(lines[0], "#!/bin/sh");
    assert!(lines[1].starts_with("# generated by outlay "), "{lines:?}");
    let n = identities(&snap).len();
    assert_eq!(lines[2 + n], "# my desk");
    assert_eq!(
        lines[3 + n..],
        [
            outlay::wayland::command::script_command(&layout)
                .lines()
                .collect::<Vec<_>>()
                .as_slice(),
            &["swaybg -i  ~/wall.png"]
        ]
        .concat()
    );
    assert_eq!(saved.text.matches("wlr-randr").count(), 1, "{}", saved.text);
    let again = store_save_over(&store, "mine", &saved.text, &layout, &snap);
    assert_eq!(again, saved.text, "saving twice changes nothing");
    std::fs::remove_dir_all(dir).unwrap();
}

fn store_save_over(
    store: &ProfileStore,
    name: &str,
    text: &str,
    layout: &Layout,
    snap: &Snapshot,
) -> String {
    std::fs::write(store.dir.join(format!("{name}.sh")), text).unwrap();
    store.save(name, layout, snap).unwrap().text
}

#[test]
fn a_store_lists_only_the_scripts_of_its_kind() {
    let dir = scratch("wl-list");
    std::fs::write(dir.join("a-x11.sh"), "xrandr --output A --off\n").unwrap();
    std::fs::write(dir.join("b-wl.sh"), "wlr-randr --output A --off\n").unwrap();
    std::fs::write(dir.join("c-wl.sh"), "wlr-randr --output B --off\n").unwrap();
    std::fs::write(dir.join("notes.txt"), "wlr-randr --output B --off\n").unwrap();
    let names = |kind| -> Vec<String> {
        store(&dir, kind)
            .list()
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect()
    };
    assert_eq!(names(Kind::Wayland), ["b-wl", "c-wl"]);
    assert_eq!(names(Kind::X11), ["a-x11"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wayland_store_finds_the_profiles_that_fit() {
    let dir = scratch("wl-fit");
    let snap = wayland_demo();
    let wl = store(&dir, Kind::Wayland);
    let layout = Layout::inferred(&snap);
    let saved = wl.save("desk", &layout, &snap).unwrap();
    profiles::write(&saved.path, &saved.text).unwrap();
    let fitting = wl.fitting(&snap).unwrap();
    assert_eq!(fitting.len(), 1);
    assert_eq!(fitting[0].0.name, "desk");
    assert!(
        store(&dir, Kind::X11).fitting(&snap).unwrap().is_empty(),
        "an X11 store does not take a wlr-randr script"
    );
    let two = common::unplugged(&snap, "DP-4");
    assert!(wl.fitting(&two).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_store_says_what_it_could_not_read() {
    let dir = scratch("wl-store");
    let wl = store(&dir, Kind::Wayland);
    let err = wl.read("nothing").unwrap_err();
    assert_eq!(err.path(), dir.join("nothing.sh"));
    assert!(
        matches!(&err, ReadError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound),
        "{err:?}"
    );
    assert!(
        err.sentence("~/nothing.sh")
            .starts_with("Could not read ~/nothing.sh"),
        "{}",
        err.sentence("~/nothing.sh")
    );
    assert!(
        store(&dir.join("missing"), Kind::Wayland)
            .list()
            .unwrap()
            .is_empty()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_store_refuses_to_read_a_script_of_the_other_kind() {
    let dir = scratch("other-kind");
    std::fs::write(dir.join("x.sh"), "xrandr --output A --off\n").unwrap();
    std::fs::write(dir.join("w.sh"), "wlr-randr --output A --off\n").unwrap();
    std::fs::write(dir.join("n.sh"), "#!/bin/sh\nfeh x.png\n").unwrap();
    let wl = store(&dir, Kind::Wayland);
    let x11 = store(&dir, Kind::X11);
    assert_eq!(wl.read("w").unwrap().profile.kind, Some(Kind::Wayland));
    assert_eq!(x11.read("x").unwrap().profile.kind, Some(Kind::X11));

    let err = wl.read("x").unwrap_err();
    assert!(
        matches!(
            &err,
            ReadError::OtherKind {
                kind: Kind::X11,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.path(), dir.join("x.sh"));
    assert_eq!(
        err.sentence("~/x.sh"),
        "~/x.sh calls xrandr, for X11; this is Wayland."
    );
    let err = x11.read("w").unwrap_err();
    assert!(
        matches!(
            &err,
            ReadError::OtherKind {
                kind: Kind::Wayland,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(
        err.sentence("~/w.sh"),
        "~/w.sh calls wlr-randr, for Wayland; this is X11."
    );

    assert!(wl.read("n").is_ok());
    assert!(x11.read("n").is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_mode_turns_an_output_on_in_a_wlr_randr_script() {
    for args in [
        "--off --mode 1920x1080",
        "--off --custom-mode 1920x1080",
        "--on --mode 1920x1080",
    ] {
        let p = Profile::parse(&format!("wlr-randr --output A {args}\n"));
        assert!(!p.entries[0].off, "{args}");
    }
    let p = Profile::parse("wlr-randr --output A --off\n");
    assert!(p.entries[0].off);
}

#[test]
fn saving_over_a_script_of_the_other_kind_replaces_its_call() {
    let dir = scratch("swap-kind");
    let old = "#!/bin/sh\n# mine\nxrandr --dpi 96 --output eDP-1 --auto\nfeh --bg-fill x.png\n";
    std::fs::write(dir.join("home.sh"), old).unwrap();
    let snap = wayland_demo();
    let layout = Layout::inferred(&snap);
    let saved = store(&dir, Kind::Wayland)
        .save("home", &layout, &snap)
        .unwrap();
    assert_eq!(saved.old.as_deref(), Some(old));
    assert!(!saved.text.contains("xrandr"), "{}", saved.text);
    assert!(!saved.text.contains("--dpi"), "{}", saved.text);
    assert_eq!(saved.text.matches("wlr-randr").count(), 1, "{}", saved.text);
    assert!(saved.text.contains("\n# mine\n"), "{}", saved.text);
    assert!(
        saved.text.ends_with("\nfeh --bg-fill x.png\n"),
        "{}",
        saved.text
    );
    let p = Profile::parse(&saved.text);
    assert_eq!(p.kind, Some(Kind::Wayland));
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);

    let old = "#!/bin/sh\n# mine\nwlr-randr --output eDP-1 --off\nfeh --bg-fill x.png\n";
    std::fs::write(dir.join("away.sh"), old).unwrap();
    let snap = capture("demo");
    let layout = Layout::inferred(&snap);
    let saved = store(&dir, Kind::X11).save("away", &layout, &snap).unwrap();
    assert!(!saved.text.contains("wlr-randr"), "{}", saved.text);
    assert_eq!(saved.text.matches("xrandr").count(), 1, "{}", saved.text);
    assert!(saved.text.contains("\n# mine\n"), "{}", saved.text);
    assert!(
        saved.text.ends_with("\nfeh --bg-fill x.png\n"),
        "{}",
        saved.text
    );
    assert_eq!(Profile::parse(&saved.text).kind, Some(Kind::X11));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_written_wayland_script_is_executable() {
    let dir = scratch("wl-write");
    let path = dir.join("x.sh");
    profiles::write(&path, "#!/bin/sh\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

// --- Wayland: `w` and `e` through the session --------------------------------------------------------

fn wayland_session<'a>(
    backend: &'a FixtureBackend,
    dir: Option<&Path>,
    kanshi: Option<&Path>,
) -> Session<'a> {
    let app = App::new(backend.query().unwrap(), Options::default());
    let settings = Settings {
        layouts_dir: dir.map(Path::to_owned),
        kanshi_config: kanshi.map(Path::to_owned),
        ..Settings::default()
    };
    Session::new(app, backend, settings, Arc::new(AtomicBool::new(false)))
}

#[test]
fn w_saves_a_wlr_randr_script_and_asks_before_overwriting() {
    let dir = scratch("wl-w");
    let kanshi = dir.join("kanshi-config");
    let kanshi_text = "profile untouched {\n\toutput eDP-1 enable\n}\n";
    std::fs::write(&kanshi, kanshi_text).unwrap();
    let backend = FixtureBackend::demo_wayland();
    let mut s = wayland_session(&backend, Some(&dir), Some(&kanshi));
    press(&mut s, "wdesk<Enter>");
    let path = dir.join("desk.sh");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(
        saved.starts_with("#!/bin/sh\n# generated by outlay "),
        "{saved}"
    );
    assert!(saved.contains("\nwlr-randr --output "), "{saved}");
    assert!(!saved.contains("xrandr "), "{saved}");
    assert!(status(&s).starts_with("Saved "), "{}", status(&s));
    assert!(status(&s).ends_with("desk.sh."), "{}", status(&s));
    assert_eq!(s.app.profile.as_deref(), Some("desk"));
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    assert!(backend.applied().is_empty(), "saving applies nothing");
    assert_eq!(std::fs::read_to_string(&kanshi).unwrap(), kanshi_text);

    press(&mut s, "2<A-l>w");
    assert_eq!(s.app.mode, UiMode::SavePrompt("desk".to_owned()));
    press(&mut s, "<Enter>");
    let UiMode::Overwrite(plan) = &s.app.mode else {
        panic!("no question: {:?} {}", s.app.mode, status(&s))
    };
    let changed: Vec<&String> = plan.diff.iter().filter(|l| !l.starts_with("  ")).collect();
    assert!(
        changed
            .iter()
            .any(|l| l.starts_with("- ") && l.contains("--pos")),
        "{changed:?}"
    );
    assert!(
        changed
            .iter()
            .any(|l| l.starts_with("+ ") && l.contains("--pos")),
        "{changed:?}"
    );
    press(&mut s, "n");
    assert_eq!(status(&s), "Not saved.");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    press(&mut s, ":w<Enter>y");
    assert_ne!(std::fs::read_to_string(&path).unwrap(), saved);
    press(&mut s, ":w desk<Enter>");
    assert!(
        status(&s).ends_with("desk.sh is up to date."),
        "{}",
        status(&s)
    );
    assert_eq!(std::fs::read_to_string(&kanshi).unwrap(), kanshi_text);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn e_lists_the_wlr_randr_scripts_and_opens_one() {
    let dir = scratch("wl-e");
    let snap = wayland_demo();
    let wl = store(&dir, Kind::Wayland);
    let mut layout = Layout::inferred(&snap);
    layout.turn_off(snap.find("HDMI-A-1").unwrap()).unwrap();
    layout
        .nudge(snap.find("DP-3").unwrap(), Dir::Right, 100)
        .unwrap();
    let saved = wl.save("moved", &layout, &snap).unwrap();
    profiles::write(&saved.path, &saved.text).unwrap();
    std::fs::write(dir.join("x11.sh"), "xrandr --output DP-3 --off\n").unwrap();

    let backend = FixtureBackend::demo_wayland();
    let mut s = wayland_session(&backend, Some(&dir), None);
    press(&mut s, "e");
    let UiMode::Profiles(picker) = &s.app.mode else {
        panic!("no picker: {:?} {}", s.app.mode, status(&s))
    };
    let names: Vec<&str> = picker.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["moved"]);
    press(&mut s, "<Enter>");
    assert_eq!(s.app.mode, UiMode::Normal);
    assert_eq!(s.app.profile.as_deref(), Some("moved"));
    assert!(status(&s).starts_with("Opened moved: "), "{}", status(&s));
    assert!(!s.app.pending().is_empty());
    assert!(
        backend.applied().is_empty(),
        "opening only stages the changes"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn wayland_profile_errors_are_reported() {
    let backend = FixtureBackend::demo_wayland();
    let mut s = wayland_session(&backend, None, None);
    press(&mut s, "e");
    assert_eq!(status(&s), "No layouts directory is set.");
    let dir = scratch("wl-errors");
    let mut s = wayland_session(&backend, Some(&dir), None);
    press(&mut s, "e");
    assert!(
        status(&s).starts_with("There are no profiles in "),
        "{}",
        status(&s)
    );
    press(&mut s, ":e nothing<Enter>");
    assert!(status(&s).starts_with("Could not read "), "{}", status(&s));
    std::fs::remove_dir_all(dir).unwrap();
}
