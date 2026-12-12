# outlay — notes for coding sessions

Keyboard-driven monitor layout editor for X11 (xrandr) and wlroots Wayland compositors (Rust
2024, ratatui). `docs/PLAN.md` is the design brief and
the source of truth for behaviour; read `MISTAKES.md` before starting work.
`docs/PLAN-wayland.md` plans the Wayland work (neutral backend, wlroots, kanshi, scale editing)
phase by phase; where the two differ, it wins. `ROADMAP.md` lists the future work that has no
session yet.

## Commands

Every commit must pass all three, exactly as CI runs them:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Run modes

- `cargo run -- --demo <cmd>`: built-in four-output fixture (`tests/fixtures/xrandr/demo.txt`).
  Never touches X.
- `cargo run -- --demo=wayland <cmd>`: the same desk as a Wayland capture
  (`tests/fixtures/wayland/demo.json`). Never touches a display.
- `cargo run -- --from-file tests/fixtures/xrandr/<name>.txt <cmd>`: reads an
  `xrandr --verbose` capture. Never touches X.
- `cargo run -- --from-file tests/fixtures/wayland/<name>.json <cmd>`: reads a `wlr-randr --json`
  or `outlay dump` capture. Never touches a display.
- `cargo run -- list`, `cargo run -- show`, `cargo run -- dump`: query the live display server
  read-only. `dump` prints what `--from-file` reads (`xrandr --verbose`, or JSON on Wayland).
- `tools/pty_drive.py SCENARIO -- --demo`: runs the release build in a pseudo-terminal (no window)
  and checks the rendered screen; the way to test the event loop, signals and the apply flow.
- `OUTLAY_TEST_SWAY=$(command -v sway) cargo test --test wayland_live`: the Wayland backend
  against headless sway (no window, a private runtime dir). Without the variable these tests
  print "skipped" and pass. `OUTLAY_TEST_KANSHI=$(command -v kanshi)` adds the kanshi tests:
  the interplay, the control socket, and the editor's apply through kanshi (a deaf backend
  stands in for Hyprland, which keeps the first client's settings).
- `OUTLAY_TEST_XVFB=$(command -v Xvfb) cargo test --test x11_events -- --nocapture`: the RandR
  events of `outlay watch` from Xvfb (no window). Without the variable the test prints
  "skipped" and passes.
- `OUTLAY_BIN=$PWD/target/release/outlay tools/pty_wayland.sh`: the pty scenarios against
  headless sway, with temporary config and state dirs; it needs `OUTLAY_BIN` set to a built
  binary (default `target/release/outlay`).
- `tools/shot.sh`: the screenshot loop for `docs/screenshots/`. It opens a kitty window on the
  developer's display: ask first, every time.

## Rules

- **Live displays.** The developer's screens are live. Never run an xrandr command that changes
  state (`--output`, `--auto`, `--off`, a layout script, an outlay apply, `outlay watch` without
  `-n` or a fixture) without asking first.
  Always allowed: `xrandr --verbose`, `--query`, `--current`, `--listmonitors`, `--listproviders`.
  Tests never call the real `xrandr`; they use `FixtureBackend` or captured fixtures.
- **`~/.screenlayout` is read-only.** Copy scripts into `tests/fixtures/screenlayout/`, and point
  test saves at temporary directories.
- **Never read or write `~/.config/kanshi/`.** kanshi configs for tests live in
  `tests/fixtures/kanshi/`; tests copy them into temporary directories and always pass
  `--kanshi-config` (or `Settings.kanshi_config`) with a temporary path. A live kanshi runs only
  through the headless sway harness, with `-c` and a temporary config.
- **Headless sway** may run without asking, but only the way `tests/common/sway.rs` and
  `tools/pty_wayland.sh` run it: `WLR_BACKENDS=headless`, without `DISPLAY` or `WAYLAND_DISPLAY`,
  in a short private runtime dir. Nested sway (`WLR_BACKENDS=x11`) opens a window: ask first.
- **Xvfb** may run without asking, but only the way `tests/common/xvfb.rs` runs it: `-displayfd`,
  without `DISPLAY`, and every xrandr call to it with `env_clear()` plus its own `DISPLAY`.
- **Git identity.** This rule is for the maintainer's own clone only. Before committing, run
  `git config --local user.email`:
  - `maciej.chmiest@gmail.com`: the maintainer's clone. Author and committer must be
    `Papayah <maciej.chmiest@gmail.com>`; the global git identity there is a work address that
    must never appear in this repo. Check `git log -1 --format='%an <%ae> | %cn <%ce>'` after
    every commit.
  - Another address: a contributor's clone. Commit under that identity.
  - Nothing: ask the user which identity to use. Never set Papayah's on your own.
- **Keys.** The keymap table in `src/tui/keys.rs` is the only source of keys. Dispatch, the hint
  line, `?` help and `outlay keys` are all generated from it; never hard-code a key elsewhere.
- **Commits.** Conventional commits (`feat:`, `fix:`, `docs:` …), one commit per plan phase.
- **Releases.** Bump `version` in `Cargo.toml` and run `cargo check` to update `Cargo.lock`, commit
  `chore: release X.Y.Z`, then `git tag -a vX.Y.Z -m "outlay X.Y.Z"`. Push the tag **only on the
  user's go-ahead**: it publishes a GitHub release that every `curl | sh` install then picks up.
  The asset names are a contract with `install.sh` (`docs/PLAN.md`, "Distribution").
- **`install.sh` stays POSIX sh.** No `local`, no arrays, no GNU-only flags; `shellcheck -s sh`
  must pass (CI runs it). Here `/bin/sh` is bash, so `OUTLAY_TEST_SH=/path/to/dash cargo test
  --test install` runs the installer tests under another shell.

## Layout

- `src/backend/`: the `Backend` trait (`query`, `requery`, `test`, `apply`, `dump`, `is_live`),
  `Verdict`, `ApplyOutcome`, and the command text per kind; `plan.rs` the neutral `Plan` an
  apply carries out;
  `fixture.rs` `FixtureBackend` (simulates a plan on a capture, both kinds) and `DryRun`;
  `detect.rs` picks the live backend from the environment (Wayland, X11, or why neither).
- `src/xrandr/`: `XrandrCli`, the `xrandr --verbose` parser, command generation (`Plan` → argv /
  text), `script.rs`: the xrandr calls of a script read into the neutral profile spec, and
  `events.rs`: RandR events for `outlay watch`.
- `src/wayland/`: `capture.rs` (the `wlr-randr --json` capture ↔ `Snapshot`, `dump`, the
  Wayland `revert.sh`), `client.rs` (`WlrBackend`, the `zwlr_output_manager_v1` client,
  `hang_up` for the panic hook, and the second connection every read takes on Hyprland),
  `command.rs` (`Plan` → the equivalent `wlr-randr` command, and a layout → the profile script's
  call), `script.rs` (the wlr-randr calls of a script read into the neutral profile spec),
  `kanshi.rs` (kanshi config reader and rewriter of an existing profile block that keeps every
  other byte, and `Block::holds`, kanshi's rule for the profile that fits; only for the apply
  through kanshi), `kanshictl.rs` (kanshi's varlink control socket: `Status` and `Reload`,
  behind the `KanshiCtl` trait), and `events.rs` (Hyprland's event socket for `outlay watch`:
  displays changed, config reloaded).
- `src/model/`: snapshot types (with `Caps` and `Kind`, X11 or Wayland), geometry, the layout
  and its stick links, movement, validation, undo history, `profile.rs` (the neutral profile spec: targets by name, description glob or
  `*`, matched onto a snapshot, → layout with remap) and `orientation.rs` (rotation and
  reflection ↔ Wayland transform names). Everything here is pure and tested without a terminal
  or a display server.
- `src/script.rs`: profile scripts (lenient parser into the neutral profile spec, which sets
  `Profile.kind` from the program called; save that keeps other lines). `src/profiles.rs`:
  `ProfileStore`, a directory (`layouts_dir`) of such scripts, calling xrandr on X11 and
  wlr-randr on Wayland, picked from the snapshot's kind; it lists only its own kind's scripts.
  `src/files.rs`: atomic writes and line diffs.
  `src/wm.rs`: the window manager around the editor, after each change to the screens: the
  keyboard focus put back over the i3/sway IPC socket, and the editor's floating window
  refitted to its screen over Hyprland's control socket.
- `src/profile.rs`: `outlay apply` and `outlay save`; the apply reuses the editor's `Session`.
  `src/restore.rs`: the hidden `outlay restore` a Wayland `revert.sh` runs (with
  `--kanshi-undo FILE BACKUP` it first puts kanshi's config back and reloads it). `src/watch.rs`:
  `outlay watch`, the service that applies the first fitting profile of the `ProfileStore`
  (`layouts_dir`, xrandr or wlr-randr scripts alike) when displays change (`decide` is pure;
  `Watch::step` is one round), with the panel fail-safe. On live X11 it waits for RandR events
  (`src/xrandr/events.rs`, `x11rb` without libxcb), on Hyprland for its events, and applies
  again after a config reload or a hotplug (`Watch::forget`).
- `src/tui/`: the editor. `app.rs` holds the state and `handle_key` (pure: it returns effects),
  `session.rs` carries the effects out (test → apply → verify → countdown → keep/revert, hooks,
  OSC 52, profiles, and the apply through kanshi's profile when the compositor keeps kanshi's
  settings) behind the `Backend` and `Input` traits, `mod.rs` owns the terminal, signals
  and panic hook, `keys.rs` the keymap table, `canvas.rs` the to-scale drawing and sticky
  viewport (also used by `outlay show`), `ui.rs` the screen composition.
- `install.sh`: the `curl | sh` installer and updater. `.github/workflows/release.yml` builds the
  static musl release binaries on `v*` tags, checks the installer on them end to end, and
  publishes them with `install.sh` and `SHA256SUMS`.
- Tests: `tests/common/mod.rs` builds snapshots from a few lines (`on("A", 1920, 1080, 0, 0)`);
  `tests/scenarios.rs` holds golden desk layouts, `tests/properties.rs` the proptest invariants,
  `tests/commands.rs` the golden apply/revert/script commands, `tests/tui.rs` key sequences
  and insta screen snapshots (`tests/snapshots/`; review `.snap.new` files before renaming them),
  `tests/apply.rs` the apply flow with a fake backend, clock and signal flag (and the focus,
  with the fake i3 IPC socket in `tests/common/wm.rs`, and the refit with its fake Hyprland
  socket; kanshi with `FakeKanshi`),
  `tests/profiles.rs` the user's scripts (copied into `tests/fixtures/screenlayout/`) and the
  Wayland wlr-randr scripts on the fixtures, the remap, the round trip, and `w`/`e` through the
  session with temporary dirs,
  `tests/install.rs` `install.sh` piped into `sh -s --` against a `file://` fake release, with a
  cleared environment and a sandboxed home, `tests/kanshi.rs` the kanshi configs in
  `tests/fixtures/kanshi/` (parse, criteria, remap, byte-keeping saves),
  `tests/wayland_fixtures.rs` the captures in `tests/fixtures/wayland/`, `tests/watch.rs` the
  service's decisions and its loop on `FixtureBackend::set_state`,
  `tests/wayland_live.rs` the backend against headless sway (`tests/common/sway.rs`), and
  `tests/x11_events.rs` the RandR events from Xvfb (`tests/common/xvfb.rs`).
