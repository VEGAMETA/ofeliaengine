//! `ofeliaengine build [DIR]`: the game at DIR built into its folder (ADR 0126), as the
//! editor's Build does (`engine_build`). Its build file (`game.build`) is made the first
//! time, from the game's package name and its `scenes/main.scene` (else its first scene).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use engine_build::{BUILD_FILE, BuildFile, Kind, Options, Step};

/// What `ofeliaengine build` was asked.
pub(crate) struct BuildArgs {
    /// The game's folder.
    pub(crate) dir: PathBuf,
    /// A Build or a Ship in place of the file's.
    pub(crate) kind: Option<Kind>,
    /// Where builds go in place of the file's.
    pub(crate) out: Option<PathBuf>,
    /// The outcome as one line of JSON on stdout (for tools and the Claude Code layer).
    pub(crate) json: bool,
    /// The folder zipped beside it too.
    pub(crate) zip: bool,
}

pub(crate) fn parse_build(args: impl Iterator<Item = String>) -> Result<BuildArgs, String> {
    let mut parsed = BuildArgs {
        dir: PathBuf::from("."),
        kind: None,
        out: None,
        json: false,
        zip: false,
    };
    let mut dir = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--ship" => parsed.kind = Some(Kind::Ship),
            "--build" => parsed.kind = Some(Kind::Build),
            "--json" => parsed.json = true,
            "--zip" => parsed.zip = true,
            "--out" => {
                parsed.out = Some(
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| String::from("--out: a folder"))?,
                );
            }
            other if other.starts_with('-') => return Err(format!("unknown option `{other}`")),
            path if dir.is_none() => dir = Some(PathBuf::from(path)),
            extra => return Err(format!("unexpected `{extra}`")),
        }
    }
    if let Some(dir) = dir {
        parsed.dir = dir;
    }
    Ok(parsed)
}

/// The game's build file, made the first time (said on stderr).
fn build_file(dir: &Path) -> Result<BuildFile, String> {
    let (file, made) = BuildFile::open_or_make(dir, None).map_err(|e| e.to_string())?;
    if made {
        eprintln!(
            "made {BUILD_FILE}: {}, starting in {}",
            file.name, file.start
        );
    }
    Ok(file)
}

/// `text` as a JSON string.
fn json(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn run_build(args: &BuildArgs) -> Result<ExitCode, String> {
    let file = build_file(&args.dir)?;
    let options = Options {
        kind: args.kind,
        output: args.out.clone(),
        engine_shaders: Some(PathBuf::from(crate::ENGINE_SHADERS)),
        zip: args.zip,
    };
    let quiet = args.json;
    let result = engine_build::build(&args.dir, &file, &options, |step| match step {
        Step::Planned { files } if !quiet => eprintln!("{files} files"),
        Step::Cargo(line) if !quiet => eprintln!("{line}"),
        Step::Deriving if !quiet => eprintln!("compressing textures, cooking colliders"),
        Step::Materials { types } if !quiet => {
            eprintln!(
                "compiling {types} material type{}",
                if types == 1 { "" } else { "s" }
            );
        }
        _ => {}
    });
    match result {
        Ok(built) => {
            if args.json {
                println!(
                    "{{\"ok\":true,\"folder\":{},\"program\":{},\"kind\":{},\"files\":{},\
                     \"material_types\":{},\"textures\":{},\"brush_groups\":{},\"derived_bytes\":{},\
                     \"bytes\":{},\"copied\":{},\"removed\":{},\
                     \"compile_seconds\":{:.1},\"seconds\":{:.1},\"report\":{},\"zip\":{}}}",
                    json(&built.folder.to_string_lossy()),
                    json(&built.program.to_string_lossy()),
                    json(built.kind.profile()),
                    built.files,
                    built.material_types,
                    built.derived.textures,
                    built.derived.brush_groups,
                    built.derived.bytes,
                    built.bytes,
                    built.copied,
                    built.removed,
                    built.compile_seconds,
                    built.seconds,
                    json(&built.report.to_string_lossy()),
                    built
                        .zip
                        .as_ref()
                        .map_or_else(|| String::from("null"), |z| json(&z.to_string_lossy()))
                );
            } else {
                println!(
                    "built {} ({}): {} files, {:.1} MB ({} copied, {} removed) in {:.1} s, \
                     {:.1} s of it compiling; {} textures, {} models' colliders and {} brush groups in \
                     derived.pack ({:.1} MB, {:.1} s)",
                    built.program.display(),
                    built.kind.profile(),
                    built.files,
                    built.bytes as f64 / 1e6,
                    built.copied,
                    built.removed,
                    built.seconds,
                    built.compile_seconds,
                    built.derived.textures,
                    built.derived.models,
                    built.derived.brush_groups,
                    built.derived.bytes as f64 / 1e6,
                    built.derived.seconds
                );
                println!("size report: {}", built.report.display());
                if let Some(zip) = &built.zip {
                    println!("zipped: {}", zip.display());
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            if args.json {
                let missing: Vec<String> = e
                    .missing
                    .iter()
                    .map(|m| format!("{{\"path\":{},\"from\":{}}}", json(&m.path), json(&m.from)))
                    .collect();
                println!(
                    "{{\"ok\":false,\"error\":{},\"missing\":[{}]}}",
                    json(&e.what),
                    missing.join(",")
                );
            } else {
                eprintln!("error: {e}");
            }
            Ok(ExitCode::from(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_build_commands() {
        let parse = |line: &str| parse_build(line.split_whitespace().map(str::to_owned));
        let a = parse("../game --ship --json --zip --out D:/out").unwrap();
        assert!(a.zip);
        assert_eq!(a.dir, PathBuf::from("../game"));
        assert_eq!(a.kind, Some(Kind::Ship));
        assert_eq!(a.out, Some(PathBuf::from("D:/out")));
        assert!(a.json);
        let b = parse("").unwrap();
        assert_eq!((b.dir, b.kind, b.json), (PathBuf::from("."), None, false));
        assert!(parse("--fast").is_err());
        assert_eq!(json("a \"b\"\\\n"), "\"a \\\"b\\\"\\\\\\n\"");
    }
}
