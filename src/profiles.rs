//! Where profiles live: one script per file in a directory (`~/.screenlayout`), calling `xrandr`
//! on X11 and `wlr-randr` on Wayland. The editor (`w`, `e`) and `outlay apply`/`outlay save` all
//! go through a [`ProfileStore`], picked by the kind of display server, so both read and write
//! profiles alike.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::files::write_atomic;
use crate::model::layout::Layout;
use crate::model::profile::{Profile, Remap, description};
use crate::model::{Kind, Snapshot};
use crate::script;
use crate::wayland;
use crate::xrandr::command;

/// Where profiles are read from and saved to: a directory of `#!/bin/sh` scripts,
/// `<dir>/<name>.sh`, written for the `kind` of display server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileStore {
    pub dir: PathBuf,
    pub kind: Kind,
}

/// A profile read from a store.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub name: String,
    /// The file that holds it.
    pub path: PathBuf,
    pub profile: Profile,
}

/// What saving a profile would write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Save {
    pub name: String,
    pub path: PathBuf,
    /// The file as it is now; `None` when it does not exist yet.
    pub old: Option<String>,
    /// The whole file after the save.
    pub text: String,
}

/// A profile file that could not be read, or that is a script for the other kind of display
/// server.
#[derive(Debug)]
pub enum ReadError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// The script calls the program of `kind`, which is not the store's.
    OtherKind {
        path: PathBuf,
        kind: Kind,
    },
}

/// `shown calls wlr-randr, for Wayland; this is X11`, for a script of `kind` in a store of the
/// other kind.
fn other_kind_text(shown: &str, kind: Kind) -> String {
    let this = match kind {
        Kind::X11 => Kind::Wayland,
        Kind::Wayland => Kind::X11,
    };
    format!(
        "{shown} calls {}, for {}; this is {}",
        script::program(kind),
        kind.name(),
        this.name()
    )
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "could not read {}: {source}", path.display()),
            Self::OtherKind { path, kind } => {
                write!(f, "{}", other_kind_text(&path.display().to_string(), *kind))
            }
        }
    }
}

impl std::error::Error for ReadError {}

impl ReadError {
    pub fn path(&self) -> &Path {
        match self {
            Self::Io { path, .. } | Self::OtherKind { path, .. } => path,
        }
    }

    /// The error as the editor's status line says it, with `shown` for the path.
    pub fn sentence(&self, shown: &str) -> String {
        match self {
            Self::Io { source, .. } => format!("Could not read {shown}: {source}."),
            Self::OtherKind { kind, .. } => format!("{}.", other_kind_text(shown, *kind)),
        }
    }
}

/// Reads a file that may not exist yet.
fn read_optional(path: &Path) -> Result<Option<String>, ReadError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ReadError::Io {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Writes a save, atomically. A new script is executable.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    write_atomic(path, text, 0o755)
}

impl ProfileStore {
    /// Every profile of this store's kind, sorted by name, in the order the picker lists them.
    /// Scripts that call only the other kind's program are left out, a script that calls neither
    /// is kept. A missing directory has none; files that cannot be read are left out.
    pub fn list(&self) -> io::Result<Vec<Stored>> {
        let paths = match script::list_profiles(&self.dir) {
            Ok(paths) => paths,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        Ok(paths
            .into_iter()
            .filter_map(|path| {
                let text = std::fs::read_to_string(&path).ok()?;
                let profile = Profile::parse(&text);
                profile
                    .kind
                    .is_none_or(|kind| kind == self.kind)
                    .then(|| Stored {
                        name: script::profile_name(&path),
                        profile,
                        path,
                    })
            })
            .collect())
    }

    /// The profiles that fit `snap`'s displays, each with its remap, in the order of
    /// [`Self::list`].
    pub fn fitting(&self, snap: &Snapshot) -> io::Result<Vec<(Stored, Remap)>> {
        Ok(self
            .list()?
            .into_iter()
            .filter_map(|stored| {
                let remap = stored.profile.fit(snap)?;
                Some((stored, remap))
            })
            .collect())
    }

    /// One profile, by name; a script may also be named by its path. A script that calls only the
    /// other kind's program is refused.
    pub fn read(&self, name: &str) -> Result<Stored, ReadError> {
        let path = script::profile_path(&self.dir, name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(source) => return Err(ReadError::Io { path, source }),
        };
        let profile = Profile::parse(&text);
        match profile.kind {
            Some(kind) if kind != self.kind => Err(ReadError::OtherKind { path, kind }),
            _ => Ok(Stored {
                name: script::profile_name(&path),
                profile,
                path,
            }),
        }
    }

    /// What saving `layout`, on `snap`, as profile `name` would write. An existing file keeps
    /// everything but the profile itself. An existing script also keeps its `--dpi` and
    /// `--fbmm` unless the layout sets its own.
    pub fn save(&self, name: &str, layout: &Layout, snap: &Snapshot) -> Result<Save, ReadError> {
        let path = script::profile_path(&self.dir, name);
        let old = read_optional(&path)?;
        let kept = old
            .as_deref()
            .map(|text| Profile::parse(text).physical)
            .filter(|_| layout.physical.is_empty());
        let script_command = match self.kind {
            Kind::X11 => command::script_command,
            Kind::Wayland => wayland::command::script_command,
        };
        let command = match kept {
            Some(physical) => script_command(&Layout {
                physical,
                ..layout.clone()
            }),
            None => script_command(layout),
        };
        let identities: Vec<(String, String)> = snap
            .outputs
            .iter()
            .filter(|o| o.is_connected())
            .map(|o| (o.name.clone(), description(o)))
            .collect();
        let text = script::save_text(old.as_deref(), &identities, &command);
        Ok(Save {
            name: script::profile_name(&path),
            path,
            old,
            text,
        })
    }
}
