//! The binary, run against fixtures only.

use std::process::Command;

fn outlay(args: &[&str]) -> (bool, String, String) {
    // Keep the developer's own config file out of the tests, and ~/.screenlayout out of reach.
    let out = Command::new(env!("CARGO_BIN_EXE_outlay"))
        .args(args)
        .env("XDG_CONFIG_HOME", "/nonexistent/outlay-test-config")
        .env("HOME", "/nonexistent/outlay-test-home")
        .output()
        .expect("run outlay");
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn fixture(name: &str) -> String {
    format!(
        "{}/tests/fixtures/xrandr/{name}.txt",
        env!("CARGO_MANIFEST_DIR")
    )
}

#[test]
fn list_prints_outputs_then_rates() {
    let (ok, stdout, stderr) = outlay(&["--demo", "list"]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("1  HDMI-1-0  connected · Philips FTV · 1440x810 mm · 34 dpi\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n    2560x1440  143.91*  119.88  99.95  59.95+\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n    1920x1080  60.00  60.00i  59.94*  50.00\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n4  DP-1-3  connected · LG HDR 4K · 600x340 mm\n"),
        "{stdout}"
    );
}

#[test]
fn list_names_the_outputs_that_are_not_connected() {
    let (ok, stdout, _) = outlay(&["list", "--from-file", &fixture("laptop-edp-hdmi")]);
    assert!(ok);
    assert!(
        stdout.contains("    1920x1080  165.01*+  60.01dbl  59.97dbl  59.96  59.93\n"),
        "{stdout}"
    );
    assert!(stdout.ends_with(
        "\nnot connected: DP-1 HDMI-1 DP-2 DP-3 DP-4 DP-5 DP-1-0 DP-1-1 DP-1-2 DP-1-3 DP-1-4\n"
    ));
}

#[test]
fn show_prints_the_table() {
    let (ok, stdout, stderr) = outlay(&["show", "--from-file", &fixture("laptop-edp-hdmi")]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("outlay · 2 on · 0 off · screen 3840x1080 of max 16384x16384\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n1  eDP-1 ★   1920x1080 @ 165.01  1920,0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("AUO B156HAN12.H · 344x193 mm · 142 dpi"),
        "{stdout}"
    );
}

#[test]
fn show_draws_the_layout_to_scale_above_the_table() {
    let (ok, stdout, stderr) = outlay(&["--demo", "show"]);
    assert!(ok, "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[1], "", "{stdout}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("│           1 HDMI-1-0           │")),
        "{stdout}"
    );
    assert!(
        lines.iter().any(|l| l.contains("▸")),
        "the stick link of HDMI-1-0 points at DP-1-2: {stdout}"
    );
    let table = lines
        .iter()
        .position(|l| l.starts_with("#  output"))
        .unwrap();
    assert!(table > 10, "the diagram comes first: {stdout}");
    assert!(
        !stdout.contains('\x1b'),
        "no colour when stdout is not a terminal"
    );
}

#[test]
fn a_bad_capture_is_reported() {
    let (ok, _, stderr) = outlay(&["--from-file", "/nonexistent/capture.txt", "show"]);
    assert!(!ok);
    assert!(
        stderr.starts_with("outlay: could not read /nonexistent/capture.txt"),
        "{stderr}"
    );
}

/// A fresh directory with copies of some fixture profiles; never `~/.screenlayout`.
fn layouts(tag: &str, profiles: &[&str]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("outlay-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in profiles {
        let from = format!(
            "{}/tests/fixtures/screenlayout/{name}.sh",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::copy(from, dir.join(format!("{name}.sh"))).unwrap();
    }
    dir
}

#[test]
fn apply_n_prints_the_command_only() {
    let dir = layouts("apply-n", &["tv-home"]);
    let d = dir.to_str().unwrap();
    let (ok, stdout, stderr) = outlay(&["--demo", "--layouts-dir", d, "apply", "tv-home", "-n"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stdout,
        "xrandr --output HDMI-1-0 --mode 0x1c2 --pos 0x0 --rotate normal --reflect normal \
         --output DP-1-2 --off \
         --output eDP-1 --primary --mode 0x1cf --pos 0x1440 --rotate normal --reflect normal \
         --output DP-1-3 --off\n"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn apply_n_and_save_n_keep_the_dpi_of_a_profile() {
    let dir = layouts("dpi", &["no-setup", "work-setup-monitors-only"]);
    let d = dir.to_str().unwrap();
    let (ok, stdout, stderr) = outlay(&["--demo", "--layouts-dir", d, "apply", "no-setup", "-n"]);
    assert!(ok, "{stderr}");
    assert_eq!(stderr, "", "no warning that --dpi is ignored");
    assert_eq!(
        stdout,
        "xrandr --dpi 96 --output HDMI-1-0 --off --output DP-1-2 --off \
         --output eDP-1 --mode 0x1cf --pos 0x0 --rotate normal --reflect normal \
         --output DP-1-3 --off --noprimary\n"
    );

    let args = [
        "--demo",
        "--layouts-dir",
        d,
        "save",
        "work-setup-monitors-only",
        "-n",
    ];
    let (ok, stdout, stderr) = outlay(&args);
    assert!(ok, "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines[2],
        "# outlay: HDMI-1-0 = Philips Philips FTV 16843009"
    );
    assert!(
        lines[6].starts_with("xrandr --dpi 96 --output HDMI-1-0 "),
        "{stdout}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn apply_keeps_at_once_without_a_countdown_and_remaps_missing_outputs() {
    let dir = layouts("apply-keep", &["home-setup"]);
    let d = dir.to_str().unwrap();
    let args = [
        "--demo",
        "--layouts-dir",
        d,
        "--revert-timeout",
        "0",
        "apply",
        "home-setup",
    ];
    let (ok, _, stderr) = outlay(&args);
    assert!(ok, "{stderr}");
    assert!(
        stderr.starts_with("eDP-2 is not connected; using eDP-1 instead.\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains("  HDMI-1-0  pos 0,360 → 0,853\n"),
        "{stderr}"
    );
    assert!(stderr.ends_with("Kept the new layout.\n"), "{stderr}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn apply_reverts_unless_kept() {
    let dir = layouts("apply-revert", &["tv-home"]);
    let d = dir.to_str().unwrap();
    let args = [
        "--demo",
        "--layouts-dir",
        d,
        "--revert-timeout",
        "1",
        "apply",
        "tv-home",
    ];
    let (ok, _, stderr) = outlay(&args);
    assert!(!ok, "{stderr}");
    assert!(
        stderr.contains("Keep this layout? Type y and Enter within 1 s"),
        "{stderr}"
    );
    assert!(stderr.contains("No answer in 1 s: reverted"), "{stderr}");
    assert!(
        stderr.ends_with("outlay: the layout was not kept\n"),
        "{stderr}"
    );

    // A y typed after the first second keeps it.
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_outlay"))
        .args([
            "--demo",
            "--layouts-dir",
            d,
            "--revert-timeout",
            "5",
            "apply",
            "tv-home",
        ])
        .env("XDG_CONFIG_HOME", "/nonexistent/outlay-test-config")
        .env("HOME", "/nonexistent/outlay-test-home")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Typed while the screens were dark: ignored.
    writeln!(stdin, "y").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1300));
    writeln!(stdin, "y").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.ends_with("Kept the new layout.\n"), "{stderr}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn save_writes_a_script_and_will_not_overwrite_a_different_one_unasked() {
    let dir = layouts("save", &[]);
    let d = dir.to_str().unwrap();
    let (ok, stdout, stderr) = outlay(&["--demo", "--layouts-dir", d, "save", "desk", "-n"]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("#!/bin/sh\n# generated by outlay "),
        "{stdout}"
    );
    assert!(!dir.join("desk.sh").exists(), "-n only prints");

    let (ok, _, stderr) = outlay(&["--demo", "--layouts-dir", d, "save", "desk"]);
    assert!(ok, "{stderr}");
    assert!(stderr.starts_with("Saved "), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.join("desk.sh")).unwrap(),
        stdout
    );
    let (ok, _, stderr) = outlay(&["--demo", "--layouts-dir", d, "save", "desk"]);
    assert!(ok, "{stderr}");
    assert!(stderr.ends_with("desk.sh is up to date.\n"), "{stderr}");

    let other = fixture("dock-mst-3");
    let (ok, _, stderr) = outlay(&["--from-file", &other, "--layouts-dir", d, "save", "desk"]);
    assert!(!ok);
    assert!(
        stderr.contains("exists and differs; pass --force"),
        "{stderr}"
    );
    assert!(
        stderr.contains("\n- xrandr --output HDMI-1-0"),
        "the diff: {stderr}"
    );
    let (ok, _, stderr) = outlay(&[
        "--from-file",
        &other,
        "--layouts-dir",
        d,
        "save",
        "-f",
        "desk",
    ]);
    assert!(ok, "{stderr}");
    let text = std::fs::read_to_string(dir.join("desk.sh")).unwrap();
    assert!(text.contains("--output DP-2.2 --primary"), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn keys_prints_the_keymap_without_touching_x() {
    let (ok, stdout, stderr) = outlay(&["keys"]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("Layout\n  h j k l / arrows  "),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n  Alt-h j k l / Alt-arrows  Nudge freely by the step"),
        "{stdout}"
    );
    assert!(stdout.contains("\nCommands (after :)\n"), "{stdout}");
}

#[test]
fn completions_for_each_shell() {
    for shell in ["bash", "zsh", "fish"] {
        let (ok, stdout, stderr) = outlay(&["completions", shell]);
        assert!(ok, "{shell}: {stderr}");
        assert!(stdout.contains("outlay"), "{shell}");
        assert!(stdout.contains("layouts-dir"), "{shell}: the global flags");
    }
}

fn wayland_fixture(name: &str) -> String {
    format!(
        "{}/tests/fixtures/wayland/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    )
}

#[test]
fn a_wayland_capture_shows_logical_sizes_and_percentages() {
    let (ok, stdout, stderr) = outlay(&["show", "--from-file", &wayland_fixture("laptop-scaled")]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("outlay · 2 on · 0 off · layout 4608x1440\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "\n1  eDP-1   2560x1600 @ 165.00  0,160     normal 125%  left-of 2 DP-1, bottom  \
             BOE 0x0BCA · 344x215 mm · 189 dpi\n"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("2  DP-1    3840x2160 @ 60.00   2048,0    normal 150%  anchor"),
        "{stdout}"
    );
    assert!(stdout.contains("2560x1600@165.00 125%"), "{stdout}");
    assert!(!stdout.contains("primary"), "{stdout}");
}

#[test]
fn a_wayland_head_with_no_current_mode_lists() {
    let (ok, stdout, stderr) =
        outlay(&["list", "--from-file", &wayland_fixture("no-current-mode")]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stdout,
        "1  eDP-1  connected \u{b7} AU Optronics 0x5895 \u{b7} 340x190 mm \u{b7} 143 dpi\n    1920x1080  165.01+  0.00*\n"
    );
}

#[test]
fn a_wayland_list_has_no_section_for_outputs_not_connected() {
    let (ok, stdout, stderr) = outlay(&["list", "--from-file", &wayland_fixture("disabled-head")]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stdout,
        "1  eDP-1  connected · AU Optronics 0x403D · 309x174 mm · 158 dpi\n\
         \x20   1920x1080  60.01*+  48.01\n\
         2  DP-2  connected\n\
         \x20   no modes\n\
         3  HDMI-A-1  connected · PHILIPS FTV · 1440x810 mm\n\
         \x20   3840x2160  30.00+  29.97\n\
         \x20   2560x1440  59.95\n\
         \x20   1920x1080  60.00  59.94  50.00\n\
         \x20   1280x720   60.00\n\
         \x20   1024x768   60.00\n\
         \x20   800x600    60.32\n\
         \x20   640x480    59.94\n"
    );
}

#[test]
fn the_wayland_demo() {
    let (ok, stdout, stderr) = outlay(&["--demo=wayland", "show"]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("outlay · 3 on · 1 off · layout 4480x2340\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n1  eDP-1     2880x1800 @ 60.00   2480,1440  normal 200%"),
        "{stdout}"
    );
    let (ok, stdout, _) = outlay(&["--demo", "show"]);
    assert!(ok && stdout.contains("HDMI-1-0"), "plain --demo is X11");
    let (ok, _, stderr) = outlay(&["--demo=gnome", "show"]);
    assert!(!ok);
    assert!(stderr.contains("invalid value 'gnome'"), "{stderr}");
}

#[test]
fn show_names_wayland_transforms_as_the_compositor_does() {
    let (ok, stdout, stderr) = outlay(&["show", "--from-file", &wayland_fixture("rotated")]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.contains("\n1  DP-1      1920x1080 @ 60.00   0,0       90 (left)    "),
        "{stdout}"
    );
    assert!(stdout.contains("  flipped-270 (right)  "), "{stdout}");
}

#[test]
fn dump_prints_the_capture_a_fixture_came_from() {
    let path = wayland_fixture("rotated");
    let (ok, stdout, stderr) = outlay(&["dump", "--from-file", &path]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, std::fs::read_to_string(&path).unwrap());
    let (ok, stdout, _) = outlay(&["--demo", "dump"]);
    assert!(ok);
    assert!(stdout.starts_with("Screen 0: minimum"), "{stdout}");
    let (ok, stdout, _) = outlay(&["--demo=wayland", "dump"]);
    assert!(ok);
    assert!(
        stdout.starts_with("[\n  {\n    \"name\": \"HDMI-A-1\""),
        "{stdout}"
    );
}

#[test]
fn a_mode_outlay_only_assumed_is_neither_dumped_nor_saved() {
    let path = wayland_fixture("no-current-mode");
    let (ok, stdout, stderr) = outlay(&["dump", "--from-file", &path]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stdout,
        std::fs::read_to_string(&path).unwrap(),
        "no current mode, as Hyprland gives it"
    );

    let dir = std::env::temp_dir().join(format!("outlay-cli-assumed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_str().unwrap();
    let (ok, stdout, stderr) = outlay(&[
        "--from-file",
        &path,
        "--layouts-dir",
        d,
        "save",
        "laptop",
        "-n",
    ]);
    assert!(ok, "{stderr}");
    assert!(
        stdout
            .ends_with("\nwlr-randr --output eDP-1 --on --pos 0,0 --transform normal --scale 1\n"),
        "{stdout}"
    );
    assert!(!dir.join("laptop.sh").exists(), "-n writes nothing");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn wayland_profiles_are_wlr_randr_scripts_in_the_layouts_dir() {
    let dir = layouts("wl-profiles", &[]);
    let d = dir.to_str().unwrap();
    let kanshi = dir.join("kanshi-config");
    let k = kanshi.to_str().unwrap();
    std::fs::write(&kanshi, "profile home {\n\toutput eDP-1 enable\n}\n").unwrap();
    let kanshi_before = std::fs::read_to_string(&kanshi).unwrap();

    let (ok, stdout, stderr) = outlay(&[
        "--demo=wayland",
        "--layouts-dir",
        d,
        "--kanshi-config",
        k,
        "save",
        "desk",
        "-n",
    ]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.starts_with("#!/bin/sh\n# generated by outlay "),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n# outlay: DP-3 = Dell Inc. DELL U2719D 7LQ2M43\n"),
        "{stdout}"
    );
    assert!(stdout.contains("\nwlr-randr --output "), "{stdout}");
    assert!(
        stdout.contains(" \\\n          --output "),
        "one output per line: {stdout}"
    );
    assert!(!stdout.contains("xrandr "), "{stdout}");
    assert!(!dir.join("desk.sh").exists(), "-n only prints");

    let (ok, _, stderr) = outlay(&["--demo=wayland", "--layouts-dir", d, "save", "desk"]);
    assert!(ok, "{stderr}");
    assert!(stderr.starts_with("Saved "), "{stderr}");
    assert!(!stderr.contains("kanshictl"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.join("desk.sh")).unwrap(),
        stdout
    );
    let (ok, _, stderr) = outlay(&["--demo=wayland", "--layouts-dir", d, "save", "desk"]);
    assert!(ok, "{stderr}");
    assert!(stderr.ends_with("desk.sh is up to date.\n"), "{stderr}");

    let other = wayland_fixture("laptop-scaled");
    let (ok, _, stderr) = outlay(&["--from-file", &other, "--layouts-dir", d, "save", "desk"]);
    assert!(!ok);
    assert!(
        stderr.contains("exists and differs; pass --force"),
        "{stderr}"
    );
    assert!(
        stderr.contains("\n- wlr-randr --output "),
        "the diff: {stderr}"
    );

    let (ok, stdout, stderr) =
        outlay(&["--demo=wayland", "--layouts-dir", d, "apply", "desk", "-n"]);
    assert!(ok, "{stderr}");
    assert!(stdout.starts_with("wlr-randr --output "), "{stdout}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert_eq!(std::fs::read_to_string(&kanshi).unwrap(), kanshi_before);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn apply_n_of_a_wayland_script_prints_the_command_it_stands_for() {
    let dir = layouts("wl-apply-n", &[]);
    let d = dir.to_str().unwrap();
    let script = "#!/bin/sh\n\
        # outlay: eDP-1 = Samsung Display Corp. ATNA40YK07-1 Unknown\n\
        wlr-randr --output eDP-1 --on --mode 2880x1800@60.001Hz --pos 560,1440 --transform normal --scale 2 \\\n          \
        --output DP-3 --on --mode 2560x1440@143.912Hz --pos 0,0 --transform normal --scale 1\n";
    std::fs::write(dir.join("two.sh"), script).unwrap();
    let (ok, stdout, stderr) =
        outlay(&["--demo=wayland", "--layouts-dir", d, "apply", "two", "-n"]);
    assert!(ok, "{stderr}");
    for group in [
        "--output eDP-1 --on --mode 2880x1800@60.001Hz --pos 560,1440 --transform normal --scale 2",
        "--output DP-3 --on --mode 2560x1440@143.912Hz --pos 0,0 --transform normal --scale 1",
    ] {
        assert!(stdout.contains(group), "{stdout}");
    }
    let (ok, _, stderr) = outlay(&["--demo=wayland", "--layouts-dir", d, "apply", "away", "-n"]);
    assert!(!ok);
    assert!(stderr.contains("could not read "), "{stderr}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn apply_n_of_a_script_for_the_other_display_server_says_so() {
    let dir = layouts("other-kind", &["tv-home"]);
    let d = dir.to_str().unwrap();
    let (ok, stdout, stderr) = outlay(&[
        "--demo=wayland",
        "--layouts-dir",
        d,
        "apply",
        "tv-home",
        "-n",
    ]);
    assert!(!ok);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("tv-home.sh calls xrandr, for X11; this is Wayland"),
        "{stderr}"
    );

    std::fs::write(dir.join("wl.sh"), "wlr-randr --output eDP-1 --off\n").unwrap();
    let (ok, stdout, stderr) = outlay(&["--demo", "--layouts-dir", d, "apply", "wl", "-n"]);
    assert!(!ok);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("wl.sh calls wlr-randr, for Wayland; this is X11"),
        "{stderr}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn keys_mark_what_only_x11_has() {
    let (ok, stdout, _) = outlay(&["keys"]);
    assert!(ok);
    assert!(
        stdout.contains("  p                         Make primary (X11)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Mirror the target (same-as) (X11)\n"),
        "{stdout}"
    );
    assert!(stdout.contains("  :primary [OUT]                      Make primary (X11)\n"));
}

#[test]
fn a_capture_that_is_not_one_says_why() {
    let dir = std::env::temp_dir().join(format!("outlay-cli-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.json");
    std::fs::write(
        &path,
        "[{\"name\": \"DP-1\", \"enabled\": true, \"modes\": []}]",
    )
    .unwrap();
    let (ok, _, stderr) = outlay(&["show", "--from-file", path.to_str().unwrap()]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!ok);
    assert!(
        stderr.ends_with("DP-1 is enabled, but none of its modes is current\n"),
        "{stderr}"
    );
}

/// Runs outlay with `stdin` and a config directory of the test's own.
fn outlay_in(args: &[&str], config_home: &std::path::Path, stdin: &str) -> (bool, String, String) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_outlay"))
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", "/nonexistent/outlay-test-home")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run outlay");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn restore_applies_a_capture_at_once() {
    let dir = std::env::temp_dir().join(format!("outlay-cli-restore-{}", std::process::id()));
    let config = dir.join("config");
    std::fs::create_dir_all(config.join("outlay")).unwrap();
    // A broken config file blocks everything but a restore.
    std::fs::write(
        config.join("outlay").join("config.toml"),
        "revert_seconds = [",
    )
    .unwrap();
    let demo = std::fs::read_to_string(wayland_fixture("demo")).unwrap();
    let moved = demo.replace("\"x\": 2480", "\"x\": 2000");
    let path = dir.join("before.json");
    std::fs::write(&path, &moved).unwrap();

    let (ok, _, stderr) = outlay_in(&["--demo=wayland", "show"], &config, "");
    assert!(!ok, "the config is broken");
    assert!(stderr.contains("config.toml"), "{stderr}");

    let (ok, stdout, stderr) = outlay_in(
        &["--demo=wayland", "restore", path.to_str().unwrap()],
        &config,
        "",
    );
    assert!(ok, "{stderr}");
    assert!(stdout.is_empty() && stderr.is_empty(), "{stdout}{stderr}");
    let (ok, _, stderr) = outlay_in(&["--demo=wayland", "restore", "-"], &config, &moved);
    assert!(ok, "from stdin: {stderr}");

    // A head that is not there is left out: one that was off is still off, and one that was on
    // was unplugged, which no restore can undo. Neither is a failure.
    let gone = demo.replace("\"name\": \"DP-4\"", "\"name\": \"DP-9\"");
    let (ok, _, stderr) = outlay_in(&["--demo=wayland", "restore", "-"], &config, &gone);
    assert!(ok, "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let gone = demo.replace("\"name\": \"eDP-1\"", "\"name\": \"eDP-9\"");
    let (ok, _, stderr) = outlay_in(&["--demo=wayland", "restore", "-"], &config, &gone);
    assert!(ok, "{stderr}");
    assert_eq!(stderr, "eDP-9 was unplugged, so it is not back.\n");

    let (ok, _, stderr) = outlay_in(&["--demo", "restore", "-"], &config, &demo);
    assert!(!ok);
    assert_eq!(
        stderr,
        "outlay: the capture is from Wayland, but this session is X11\n"
    );
    let (ok, _, stderr) = outlay_in(&["--demo", "restore", "-"], &config, "[{");
    assert!(!ok);
    assert!(
        stderr.starts_with("outlay: could not read the capture"),
        "{stderr}"
    );

    let (_, help, _) = outlay(&["--help"]);
    assert!(!help.contains("restore"), "hidden:\n{help}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Runs `outlay restore` with a cleared environment: no display, no kanshi socket.
fn restore_bare(args: &[&str], stdin: &str) -> (bool, String) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_outlay"))
        .args(args)
        .env_clear()
        .env("XDG_RUNTIME_DIR", "")
        .env("HOME", "/nonexistent/outlay-test-home")
        .env("XDG_CONFIG_HOME", "/nonexistent/outlay-test-config")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run outlay");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.stdout.is_empty());
    (out.status.success(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn restore_puts_the_kanshi_config_back_first() {
    let dir = std::env::temp_dir().join(format!("outlay-cli-kanshi-undo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("config");
    let backup = dir.join("kanshi's backup");
    let old = "profile desk {\n\toutput eDP-1 enable\n}\n";
    std::fs::write(&file, "profile desk {\n\toutput eDP-1 disable\n}\n").unwrap();
    std::fs::write(&backup, old).unwrap();
    let demo = std::fs::read_to_string(wayland_fixture("demo")).unwrap();
    let moved = demo.replace("\"x\": 2480", "\"x\": 2000");
    let args = [
        "--from-file",
        &wayland_fixture("demo"),
        "restore",
        "--kanshi-undo",
        file.to_str().unwrap(),
        backup.to_str().unwrap(),
        "-",
    ];

    let (ok, stderr) = restore_bare(&args, &moved);
    assert!(ok, "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), old, "kept");

    // Without the copy the config stays as it is, but the layout still comes back.
    std::fs::remove_file(&backup).unwrap();
    std::fs::write(&file, "changed").unwrap();
    let (ok, stderr) = restore_bare(&args, &moved);
    assert!(!ok);
    assert!(
        stderr.starts_with("could not read ")
            && stderr.contains("so ")
            && stderr.ends_with("outlay: the layout is back, but kanshi's config is not\n"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed");

    // The config comes back even when no display can be opened.
    std::fs::write(&backup, old).unwrap();
    let (ok, stderr) = restore_bare(&args[2..], &moved);
    assert!(!ok, "no display");
    assert!(!stderr.is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn watch_once_n_prints_the_decision_and_the_command() {
    let dir = layouts("watch-once", &[]);
    let d = dir.to_str().unwrap();
    let capture = fixture("active-disconnected");
    let args = [
        "--from-file",
        &capture,
        "--layouts-dir",
        d,
        "-n",
        "watch",
        "--once",
    ];
    let (ok, stdout, stderr) = outlay(&args);
    assert!(ok, "{stderr}");
    assert_eq!(
        stderr,
        "No profile fits. DP-1 is disconnected but still active; turning it off.\n"
    );
    assert!(
        stdout.starts_with("xrandr --output eDP-1 ") && stdout.ends_with("--output DP-1 --off\n"),
        "{stdout}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn watch_once_n_turns_on_a_lone_panel_that_is_off() {
    let dir = layouts("watch-lone-panel", &[]);
    let capture = wayland_fixture("panel-off-alone");
    let args = [
        "--from-file",
        &capture,
        "--layouts-dir",
        dir.to_str().unwrap(),
        "-n",
        "watch",
        "--once",
    ];
    let (ok, stdout, stderr) = outlay(&args);
    assert!(ok, "{stderr}");
    assert_eq!(
        stderr,
        "No profile fits. Only eDP-1 is connected: turning it on.\n"
    );
    assert_eq!(
        stdout,
        "wlr-randr --output eDP-1 --on --mode 1920x1080@165.010Hz --pos 0,0 --transform normal --scale 1\n"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn watch_once_n_applies_the_wayland_profile_that_fits() {
    let dir = layouts("watch-wayland-profile", &[]);
    let d = dir.to_str().unwrap();
    let (ok, _, stderr) = outlay(&["--demo=wayland", "--layouts-dir", d, "save", "desk"]);
    assert!(ok, "{stderr}");
    let args = [
        "--demo=wayland",
        "--layouts-dir",
        d,
        "-n",
        "watch",
        "--once",
    ];
    let (ok, stdout, stderr) = outlay(&args);
    assert!(ok, "{stderr}");
    assert_eq!(stderr, "desk fits.\nNothing to change.\n");
    assert_eq!(stdout, "");

    let script = dir.join("desk.sh");
    let text = std::fs::read_to_string(&script).unwrap();
    let moved = text.replace("--pos 2480,1440", "--pos 2580,1440");
    assert_ne!(moved, text);
    std::fs::write(&script, moved).unwrap();
    let (ok, stdout, stderr) = outlay(&args);
    assert!(ok, "{stderr}");
    assert_eq!(stderr, "desk fits.\n");
    assert!(stdout.starts_with("wlr-randr --output "), "{stdout}");
    assert!(stdout.contains("--output eDP-1 "), "{stdout}");
    assert!(stdout.contains("--pos 2580,1440"), "{stdout}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn watch_prints_a_systemd_unit() {
    let (ok, stdout, stderr) = outlay(&["watch", "--print-unit"]);
    assert!(ok, "{stderr}");
    let exe = env!("CARGO_BIN_EXE_outlay");
    assert!(
        stdout.contains(&format!("ExecStart=\"{exe}\" watch\n")),
        "{stdout}"
    );
    for line in [
        "Restart=on-failure",
        "PartOf=graphical-session.target",
        "WantedBy=graphical-session.target",
    ] {
        assert!(stdout.lines().any(|l| l == line), "{line} in {stdout}");
    }
    assert!(!outlay(&["watch", "--once", "--print-unit"]).0);
}
