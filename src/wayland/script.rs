//! The `wlr-randr` calls of a profile script, read into the neutral [`Profile`]. The script
//! around them is [`crate::script`]'s.

use super::{parse_mode, parse_position, parse_scale, parse_transform};
use crate::model::Scaling;
use crate::model::links::Side;
use crate::model::profile::{ModeRequest, Profile};
use crate::script::{Options, Outcome, read_options};

/// Options outlay reads.
const UNDERSTOOD: &[&str] = &[
    "--output",
    "--on",
    "--off",
    "--preferred",
    "--mode",
    "--custom-mode",
    "--pos",
    "--transform",
    "--scale",
    "--left-of",
    "--right-of",
    "--above",
    "--below",
];

/// Options outlay ignores, with how many values each takes, so the values are skipped too.
const IGNORED: &[(&str, usize)] = &[
    ("--toggle", 0),
    ("--adaptive-sync", 1),
    ("--render-bit-depth", 1),
    ("--json", 0),
    ("--dryrun", 0),
];

const OPTIONS: Options = Options {
    understood: UNDERSTOOD,
    ignored: IGNORED,
    flags: &["--on", "--off", "--preferred"],
};

/// Reads the arguments of one `wlr-randr` call into `profile`.
pub(crate) fn read_call(profile: &mut Profile, args: &[String]) {
    read_options(profile, args, &OPTIONS, read_option);
}

fn read_option(profile: &mut Profile, current: Option<&str>, arg: &str, value: &str) -> Outcome {
    let Some(name) = current else {
        return Outcome::NeedsOutput;
    };
    let mut invalid = None;
    let e = profile.entry(name);
    match arg {
        "--on" => e.off = false,
        "--off" => {
            e.off = true;
            e.mode = None;
            e.rate = None;
        }
        "--preferred" => {
            e.off = false;
            e.mode = Some(ModeRequest::Preferred);
            e.rate = None;
        }
        "--mode" | "--custom-mode" => match parse_mode(value) {
            Some((width, height, rate)) => {
                e.off = false;
                e.mode = Some(if arg == "--mode" {
                    ModeRequest::Size { width, height }
                } else {
                    ModeRequest::Custom { width, height }
                });
                e.rate = rate;
            }
            None => invalid = Some("mode"),
        },
        "--pos" => match parse_position(value) {
            Some(p) => {
                e.pos = Some(p);
                e.relative = None;
            }
            None => invalid = Some("position"),
        },
        "--transform" => match parse_transform(value) {
            Some((rotation, reflection)) => {
                e.rotation = Some(rotation);
                e.reflection = Some(reflection);
            }
            None => invalid = Some("transform"),
        },
        "--scale" => match parse_scale(value) {
            Some(s) => e.scaling = Some(Scaling::Logical(s)),
            None => invalid = Some("scale"),
        },
        relative => {
            let side = match relative {
                "--left-of" => Side::LeftOf,
                "--right-of" => Side::RightOf,
                "--above" => Side::Above,
                _ => Side::Below,
            };
            e.relative = Some((side, value.to_owned()));
            e.pos = None;
        }
    }
    invalid.map_or(Outcome::Done, Outcome::Invalid)
}
