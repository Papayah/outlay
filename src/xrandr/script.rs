//! The xrandr calls of a screenlayout script, read into the neutral [`Profile`]. The script
//! around them is [`crate::script`]'s.

use crate::model::geometry::Point;
use crate::model::links::Side;
use crate::model::profile::{ModeRequest, Profile};
use crate::model::{Reflection, Rotation, Scaling, Transform};
use crate::script::{Options, Outcome, read_options};

/// Options outlay reads.
const UNDERSTOOD: &[&str] = &[
    "--output",
    "--mode",
    "--rate",
    "--refresh",
    "--pos",
    "--rotate",
    "--orientation",
    "--reflect",
    "--primary",
    "--noprimary",
    "--off",
    "--auto",
    "--preferred",
    "--scale",
    "--transform",
    "--filter",
    "--same-as",
    "--left-of",
    "--right-of",
    "--above",
    "--below",
    "--dpi",
    "--fbmm",
];

/// Options outlay ignores, with how many values each takes, so the values are skipped too.
const IGNORED: &[(&str, usize)] = &[
    ("--verbose", 0),
    ("-q", 0),
    ("--query", 0),
    ("--current", 0),
    ("--nograb", 0),
    ("--dryrun", 0),
    ("-display", 1),
    ("-d", 1),
    ("--display", 1),
    ("--screen", 1),
    ("-s", 1),
    ("--size", 1),
    ("--fb", 1),
    ("--crtc", 1),
    ("--panning", 1),
    ("--gamma", 1),
    ("--brightness", 1),
    ("--scale-from", 1),
    ("--set", 2),
    ("--addmode", 2),
    ("--delmode", 2),
    ("--rmmode", 1),
    ("--delmonitor", 1),
    ("--setmonitor", 3),
    ("--setprovideroutputsource", 2),
    ("--setprovideroffloadsink", 2),
];

fn parse_pos(v: &str) -> Option<Point> {
    let (x, y) = v.split_once('x')?;
    Some(Point::new(x.parse().ok()?, y.parse().ok()?))
}

/// `--mode`: an XID such as `0x1c3`, else a mode name.
fn parse_mode(v: &str) -> ModeRequest {
    match v
        .strip_prefix("0x")
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
    {
        Some(xid) => ModeRequest::Xid(xid),
        None => ModeRequest::Name(v.to_owned()),
    }
}

fn parse_scale(v: &str) -> Option<Transform> {
    let (sx, sy) = v.split_once('x').unwrap_or((v, v));
    let (sx, sy): (f64, f64) = (sx.parse().ok()?, sy.parse().ok()?);
    (sx > 0.0 && sy > 0.0).then(|| {
        if (sx - 1.0).abs() < 1e-9 && (sy - 1.0).abs() < 1e-9 {
            Transform::identity()
        } else {
            Transform::scale(sx, sy)
        }
    })
}

const OPTIONS: Options = Options {
    understood: UNDERSTOOD,
    ignored: IGNORED,
    flags: &["--primary", "--noprimary", "--off", "--auto", "--preferred"],
};

/// Reads the arguments of one xrandr call into `profile`.
pub(crate) fn read_call(profile: &mut Profile, args: &[String]) {
    read_options(profile, args, &OPTIONS, read_option);
}

fn read_option(profile: &mut Profile, current: Option<&str>, arg: &str, value: &str) -> Outcome {
    match (arg, current) {
        ("--noprimary", _) => {
            profile.primary = Some(None);
            Outcome::Done
        }
        // The whole screen's: they may come anywhere.
        ("--dpi", _) => {
            match super::parse_dpi_arg(value) {
                Some(dpi) => profile.physical.dpi = Some(dpi),
                None => profile
                    .warnings
                    .push(format!("--dpi: {value:?} is not a valid DPI; ignored.")),
            }
            Outcome::Done
        }
        ("--fbmm", _) => {
            match super::parse_fbmm_arg(value) {
                Some(mm) => profile.physical.mm = Some(mm),
                None => profile
                    .warnings
                    .push(format!("--fbmm: {value:?} is not a valid size; ignored.")),
            }
            Outcome::Done
        }
        (_, None) => Outcome::NeedsOutput,
        (_, Some(name)) => read_for_output(profile, name, arg, value),
    }
}

fn read_for_output(profile: &mut Profile, name: &str, arg: &str, value: &str) -> Outcome {
    let mut invalid = None;
    {
        let e = profile.entry(name);
        match arg {
            "--off" => {
                e.off = true;
                e.mode = None;
                e.rate = None;
            }
            "--auto" | "--preferred" => {
                e.off = false;
                e.mode = Some(ModeRequest::Preferred);
            }
            "--primary" => {}
            "--mode" => {
                e.off = false;
                e.mode = Some(parse_mode(value));
            }
            "--rate" | "--refresh" => match value.parse::<f64>() {
                Ok(r) if r.is_finite() && r > 0.0 => e.rate = Some(r),
                _ => invalid = Some("rate"),
            },
            "--pos" => match parse_pos(value) {
                Some(p) => {
                    e.pos = Some(p);
                    e.relative = None;
                }
                None => invalid = Some("position"),
            },
            "--rotate" | "--orientation" => match Rotation::parse(value) {
                Some(r) => e.rotation = Some(r),
                None => invalid = Some("rotation"),
            },
            "--reflect" => match Reflection::parse(value) {
                Some(r) => e.reflection = Some(r),
                None => invalid = Some("reflection"),
            },
            "--scale" => match parse_scale(value) {
                Some(t) => e.scaling = Some(Scaling::X11(t)),
                None => invalid = Some("scale"),
            },
            "--transform" => match super::parse_transform_arg(value) {
                Some(t) => e.scaling = Some(Scaling::X11(t)),
                None => invalid = Some("transform"),
            },
            "--filter" => e.filter = Some(value.to_owned()),
            relative => {
                let side = match relative {
                    "--left-of" => Side::LeftOf,
                    "--right-of" => Side::RightOf,
                    "--above" => Side::Above,
                    "--below" => Side::Below,
                    _ => Side::Same,
                };
                e.relative = Some((side, value.to_owned()));
                e.pos = None;
            }
        }
    }
    if arg == "--primary" {
        profile.primary = Some(Some(name.to_owned()));
    }
    invalid.map_or(Outcome::Done, Outcome::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::profile::Target;
    use crate::model::{Dpi, PhysicalSize};

    #[test]
    fn parses_options_and_later_ones_win() {
        let p = Profile::parse(
            "xrandr --output A --mode 1920x1080 --rate 60 --pos 10x-5 --rotate left \
             --reflect xy --primary --output B --off --output A --scale 1.5 --output B --auto \
             --right-of A --output C --same-as A --dpi 96 --frob\n",
        );
        let a = &p.entries[0];
        assert_eq!(a.target, Target::Name("A".to_owned()));
        assert_eq!(a.mode, Some(ModeRequest::Name("1920x1080".to_owned())));
        assert_eq!(a.rate, Some(60.0));
        assert_eq!(a.pos, Some(Point::new(10, -5)));
        assert_eq!(a.rotation, Some(Rotation::Left));
        assert_eq!(a.reflection, Some(Reflection::XY));
        assert_eq!(a.scaling, Some(Scaling::X11(Transform::scale(1.5, 1.5))));
        let b = &p.entries[1];
        assert!(
            !b.off && b.mode == Some(ModeRequest::Preferred),
            "--auto after --off turns it on: {b:?}"
        );
        assert_eq!(b.relative, Some((Side::RightOf, "A".to_owned())));
        assert_eq!(p.entries[2].relative, Some((Side::Same, "A".to_owned())));
        assert_eq!(p.primary, Some(Some("A".to_owned())));
        assert_eq!(p.physical.dpi, Some(Dpi::Value(96.0)));
        assert_eq!(p.warnings, ["Unknown option --frob; ignored."]);
    }

    #[test]
    fn screen_options_may_come_anywhere_and_later_ones_win() {
        let p = Profile::parse(
            "xrandr --dpi 120 --output A --auto --fbmm 600x340 --fb 3840x1080\n\
             xrandr --output A --dpi B --dpi 0 --fbmm 600 --scale-from 1920x1080\n",
        );
        assert_eq!(
            p.physical,
            PhysicalSize {
                dpi: Some(Dpi::Output("B".to_owned())),
                mm: Some((600, 340)),
            }
        );
        assert_eq!(
            p.warnings,
            [
                "--fb is not supported; ignored.",
                "--dpi: \"0\" is not a valid DPI; ignored.",
                "--fbmm: \"600\" is not a valid size; ignored.",
                "--scale-from is not supported; ignored."
            ]
        );
        assert!(
            Profile::parse("xrandr --output A --auto")
                .physical
                .is_empty(),
            "nothing unless the script asks"
        );
    }

    #[test]
    fn warns_about_bad_values_and_scripts_without_xrandr() {
        let p = Profile::parse("xrandr --output A --pos 10,20 --rotate sideways --mode");
        assert_eq!(
            p.warnings,
            [
                "A: \"10,20\" is not a valid position; ignored.",
                "A: \"sideways\" is not a valid rotation; ignored.",
                "--mode is missing its value."
            ]
        );
        let p = Profile::parse("#!/bin/sh\nautorandr --change\n");
        assert_eq!(
            p.warnings,
            ["The script calls neither xrandr nor wlr-randr."]
        );
    }

    #[test]
    fn modes_by_name_or_xid() {
        let p = Profile::parse("xrandr --output A --mode 0x1c3 --output B --mode 0xZZ");
        assert_eq!(p.entries[0].mode, Some(ModeRequest::Xid(0x1c3)));
        assert_eq!(
            p.entries[1].mode,
            Some(ModeRequest::Name("0xZZ".to_owned()))
        );
    }
}
