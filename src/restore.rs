//! `outlay restore CAPTURE`: puts back, at once, the layout a capture describes. The Wayland
//! `revert.sh` runs it with the state from before an apply. It reads no config file, so a broken
//! one cannot block a revert, and it has no countdown, writes no revert file and runs no hooks.
//! It reads the state back afterwards, and anything that did not come back is an error, except
//! a display that was unplugged meanwhile.
//!
//! With `--kanshi-undo FILE BACKUP` (an apply that went through kanshi's profile), it first puts
//! kanshi's config back from the copy and has kanshi reload it; only if the displays do not come
//! back that way does it apply the capture itself.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::backend::{Backend, Plan, PrimaryRule, parse_capture};
use crate::cli::Cli;
use crate::files::write_atomic;
use crate::model::Snapshot;
use crate::model::layout::{restore_mismatches, unplugged};
use crate::wayland::kanshictl::{KanshiCtl, KanshiSocket, settle};

/// How long the displays may take to come back after kanshi reloaded its old config.
const KANSHI_SETTLE: Duration = Duration::from_secs(3);

/// Restores the capture in the file `source`, or on stdin for `-`. With `kanshi_undo` (kanshi's
/// config file and the copy from before outlay wrote it), it first puts the copy back and lets
/// kanshi apply it. Problems go to stderr, and any problem is an error.
pub fn restore(cli: &Cli, source: &str, kanshi_undo: Option<(&Path, &Path)>) -> Result<()> {
    let text = if source == "-" {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .context("could not read the capture from stdin")?;
        text
    } else {
        std::fs::read_to_string(source).with_context(|| format!("could not read {source}"))?
    };
    let captured = parse_capture(&text).context("could not read the capture")?;
    // Before any backend is opened: the config comes back even when the display is gone.
    let config_back = match kanshi_undo {
        None => None,
        Some((file, backup)) => match put_config_back(file, backup) {
            Ok(()) => Some(true),
            Err(err) => {
                let _ = writeln!(io::stderr(), "{err:#}");
                Some(false)
            }
        },
    };
    let backend = cli.backend()?;
    let live = backend.query()?;
    if live.caps.kind != captured.caps.kind {
        bail!(
            "the capture is from {}, but this session is {}",
            captured.caps.kind.name(),
            live.caps.kind.name()
        );
    }
    // A simulated backend has no kanshi of its own: the one on the socket drives the real screens.
    if config_back == Some(true) && backend.is_live() {
        let socket = KanshiSocket::from_env(&|name| std::env::var(name).ok());
        let ctl = socket.as_ref().map(|s| s as &dyn KanshiCtl);
        if let Some(after) = through_kanshi(backend.as_ref(), &captured, ctl, KANSHI_SETTLE)? {
            report_unplugged(&captured, &after);
            return Ok(());
        }
    }
    direct(backend.as_ref(), &captured, &live)?;
    if config_back == Some(false) {
        bail!("the layout is back, but kanshi's config is not");
    }
    Ok(())
}

/// Writes the bytes of `backup` to kanshi's config `file`.
fn put_config_back(file: &Path, backup: &Path) -> Result<()> {
    let old = std::fs::read_to_string(backup).with_context(|| {
        format!(
            "could not read {}, so {} is not put back",
            backup.display(),
            file.display()
        )
    })?;
    write_atomic(file, &old, 0o644)
        .with_context(|| format!("could not put {} back", file.display()))
}

/// Has kanshi reload its config, now put back, and waits up to `timeout` for the displays to
/// come back as captured. Returns the state when they did. A kanshi that cannot be reached or
/// refuses is a note on stderr, not an error: the caller then applies the capture itself.
fn through_kanshi(
    backend: &dyn Backend,
    captured: &Snapshot,
    ctl: Option<&dyn KanshiCtl>,
    timeout: Duration,
) -> Result<Option<Snapshot>> {
    let reloaded = match ctl {
        None => Err("kanshi's socket is not known".to_owned()),
        Some(ctl) => ctl.reload().map_err(|err| err.to_string()),
    };
    if let Err(why) = reloaded {
        let _ = writeln!(
            io::stderr(),
            "kanshi's config is back, but kanshi did not reload it ({why}): run `kanshictl reload`."
        );
        return Ok(None);
    }
    let (after, back) = settle(backend, timeout, &|s| {
        restore_mismatches(captured, s).is_empty()
    })?;
    Ok(back.then_some(after))
}

/// Applies the capture directly and checks that it came back.
fn direct(backend: &dyn Backend, captured: &Snapshot, live: &Snapshot) -> Result<()> {
    let mut plan = Plan::restore(captured);
    // A display unplugged since the capture cannot come back, and xrandr would warn about it.
    plan.outputs.retain(|p| live.find(&p.name).is_some());
    if let PrimaryRule::Output(name) = &plan.primary
        && live.find(name).is_none()
    {
        plan.primary = PrimaryRule::Keep;
    }
    let outcome = backend.apply(&plan)?;
    let problems: Vec<&str> = outcome
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for problem in &problems {
        // After a SIGHUP there is no terminal; eprintln! would panic.
        let _ = writeln!(io::stderr(), "{problem}");
    }
    if !outcome.success {
        bail!("the restore failed");
    }
    // The display server's word is not enough: read the state back and compare.
    let after = backend
        .requery()
        .context("the restore ran, but the state could not be read back")?;
    report_unplugged(captured, &after);
    let mismatches = restore_mismatches(captured, &after);
    for mismatch in &mismatches {
        let _ = writeln!(io::stderr(), "{mismatch}");
    }
    if !problems.is_empty() || !mismatches.is_empty() {
        bail!("the restore left something out");
    }
    Ok(())
}

/// Names the displays that were unplugged since the capture, which no restore brings back.
fn report_unplugged(captured: &Snapshot, after: &Snapshot) {
    for name in unplugged(captured, after) {
        let _ = writeln!(io::stderr(), "{name} was unplugged, so it is not back.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::FixtureBackend;
    use crate::wayland::kanshictl::{CtlError, Status};
    use std::sync::Mutex;

    /// A kanshi whose reload puts `profile` on the displays, or that refuses.
    struct Fake<'a> {
        backend: &'a FixtureBackend,
        profile: Snapshot,
        refuse: bool,
        reloads: Mutex<usize>,
    }

    impl std::fmt::Debug for Fake<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Fake")
        }
    }

    impl KanshiCtl for Fake<'_> {
        fn status(&self) -> Result<Status, CtlError> {
            Ok(Status::default())
        }

        fn reload(&self) -> Result<(), CtlError> {
            *self.reloads.lock().unwrap() += 1;
            if self.refuse {
                return Err(CtlError::Refused(
                    "fr.emersion.kanshi.ProfileNotMatched".into(),
                ));
            }
            self.backend.set_state(self.profile.clone());
            Ok(())
        }
    }

    #[test]
    fn kanshi_brings_the_capture_back_or_hands_over() {
        let backend = FixtureBackend::demo_wayland();
        let captured = backend.query().unwrap();
        let mut moved = captured.clone();
        let on = moved
            .outputs
            .iter_mut()
            .find(|o| o.active.is_some())
            .unwrap();
        on.active.as_mut().unwrap().pos.x += 100;
        backend.set_state(moved.clone());

        let kanshi = Fake {
            backend: &backend,
            profile: captured.clone(),
            refuse: false,
            reloads: Mutex::new(0),
        };
        let after = through_kanshi(&backend, &captured, Some(&kanshi), Duration::ZERO).unwrap();
        assert_eq!(after.as_ref(), Some(&captured));
        assert_eq!(*kanshi.reloads.lock().unwrap(), 1);
        assert!(backend.applied().is_empty(), "kanshi did it, not outlay");

        // kanshi applies some other layout: the caller has to restore it itself.
        backend.set_state(moved.clone());
        let elsewhere = Fake {
            profile: moved.clone(),
            ..kanshi
        };
        assert_eq!(
            through_kanshi(&backend, &captured, Some(&elsewhere), Duration::ZERO).unwrap(),
            None
        );

        let refusing = Fake {
            refuse: true,
            ..elsewhere
        };
        assert_eq!(
            through_kanshi(&backend, &captured, Some(&refusing), Duration::ZERO).unwrap(),
            None
        );
        assert_eq!(
            through_kanshi(&backend, &captured, None, Duration::ZERO).unwrap(),
            None
        );
    }
}
