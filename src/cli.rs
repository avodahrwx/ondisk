//! Argument parsing. Hand-written: the grammar is small, and -x/-X take the rest
//! of the line up to `;` or `--`, which generic parsers handle poorly.

use crate::classify::RemoteMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exec {
    Each(Vec<String>),
    Batch(Vec<String>),
}

// One bool per independent command-line switch; a state machine would only obscure them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub null: bool,
    pub print0: bool,
    pub invert: bool,
    pub exec: Option<Exec>,
    pub threads: Option<usize>,
    pub all_paths: bool,
    pub remote: RemoteMode,
    pub stats: bool,
    pub sync_roots: Vec<String>,
    /// The lister command and its arguments, after `--`. Empty: read stdin.
    pub lister: Vec<String>,
}

/// Folder checks stop getting faster past about 8 threads (docs/perf-spec.md), so their
/// default stops there.
pub const MAX_DEFAULT_FOLDER_THREADS: usize = 8;

impl Options {
    /// Threads for folder checks: `-j`, else the logical CPUs, at most 8.
    pub fn folder_threads(&self, cpus: usize) -> usize {
        self.threads.unwrap_or(cpus.min(MAX_DEFAULT_FOLDER_THREADS))
    }

    /// Commands `-x` runs at once: `-j`, else the logical CPUs, as fd does.
    pub fn command_threads(&self, cpus: usize) -> usize {
        self.threads.unwrap_or(cpus)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run(Options),
    Help,
    Version,
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let mut options = Options::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg, None),
        };
        let takes_no_value = matches!(
            name,
            "--help"
                | "--version"
                | "--null"
                | "--print0"
                | "--invert"
                | "--all-paths"
                | "--stats"
                | "--exec"
                | "--exec-batch"
                | "--"
        );
        if inline.is_some() && takes_no_value {
            return Err(format!("{name} takes no value"));
        }
        match name {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "-0" | "--null" => options.null = true,
            "--print0" => options.print0 = true,
            "-v" | "--invert" => options.invert = true,
            "--all-paths" => options.all_paths = true,
            "--stats" => options.stats = true,
            "-j" | "--threads" => {
                options.threads = Some(parse_threads(&value(args, &mut i, inline, name)?)?);
            }
            "--remote" => {
                options.remote = match value(args, &mut i, inline, name)?.as_str() {
                    "keep" => RemoteMode::Keep,
                    "skip" => RemoteMode::Skip,
                    other => return Err(format!("--remote takes keep or skip, not {other}")),
                };
            }
            "--sync-root" => options.sync_roots.push(value(args, &mut i, inline, name)?),
            "-x" | "--exec" | "-X" | "--exec-batch" => {
                if options.exec.is_some() {
                    return Err("give only one -x or -X".to_string());
                }
                let mut words = Vec::new();
                while i < args.len() && args[i] != "--" {
                    i += 1;
                    if args[i - 1] == ";" {
                        break;
                    }
                    words.push(args[i - 1].clone());
                }
                if words.is_empty() {
                    return Err(format!("{name} needs a command"));
                }
                options.exec = Some(if matches!(name, "-X" | "--exec-batch") {
                    Exec::Batch(words)
                } else {
                    Exec::Each(words)
                });
            }
            "--" => {
                options.lister = args[i..].to_vec();
                if options.lister.is_empty() {
                    return Err("-- needs a command to run".to_string());
                }
                break;
            }
            _ if name.starts_with("-j") && name.len() > 2 => {
                options.threads = Some(parse_threads(&name[2..])?);
            }
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }
    if options.invert && options.exec.is_some() {
        return Err(
            "-v can't be combined with -x/-X: it would run commands on files that aren't on disk"
                .to_string(),
        );
    }
    Ok(Command::Run(options))
}

fn value(
    args: &[String],
    i: &mut usize,
    inline: Option<&str>,
    name: &str,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value.to_string());
    }
    let value = args
        .get(*i)
        .ok_or_else(|| format!("{name} needs a value"))?;
    *i += 1;
    Ok(value.clone())
}

fn parse_threads(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(n @ 1..=512) => Ok(n),
        _ => Err(format!("-j takes a number from 1 to 512, not {text}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(items: &[&str]) -> Result<Command, String> {
        parse(&items.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    fn options(items: &[&str]) -> Options {
        match parse_words(items).unwrap() {
            Command::Run(options) => options,
            other => panic!("expected options, got {other:?}"),
        }
    }

    #[test]
    fn flags_and_values() {
        let o = options(&[
            "-0",
            "--print0",
            "-v",
            "--all-paths",
            "--stats",
            "-j",
            "3",
            "--remote=skip",
            "--sync-root",
            r"D:\x",
        ]);
        assert!(o.null && o.print0 && o.invert && o.all_paths && o.stats);
        assert_eq!(o.threads, Some(3));
        assert_eq!(o.remote, RemoteMode::Skip);
        assert_eq!(o.sync_roots, [r"D:\x"]);
        assert_eq!(options(&["-j8"]).threads, Some(8));
        assert_eq!(options(&["--threads=2"]).threads, Some(2));
        assert_eq!(options(&[r"--sync-root=D:\x"]).sync_roots, [r"D:\x"]);
    }

    #[test]
    fn exec_ends_at_semicolon_or_double_dash() {
        let o = options(&["-x", "echo", "{}", ";", "--stats"]);
        assert_eq!(o.exec, Some(Exec::Each(vec!["echo".into(), "{}".into()])));
        assert!(o.stats);
        let o = options(&["-X", "rg", "-n", "TODO", "--", "fd", "-e", "md"]);
        assert_eq!(
            o.exec,
            Some(Exec::Batch(vec!["rg".into(), "-n".into(), "TODO".into()]))
        );
        assert_eq!(o.lister, ["fd", "-e", "md"]);
    }

    #[test]
    fn errors() {
        assert!(parse_words(&["--bogus"]).is_err());
        assert!(parse_words(&["-x"]).is_err());
        assert!(parse_words(&["--"]).is_err());
        assert!(parse_words(&["--remote", "maybe"]).is_err());
        assert!(parse_words(&["-j", "0"]).is_err());
        assert!(parse_words(&["-j", "513"]).is_err());
        assert!(parse_words(&["--threads=100000"]).is_err());
        assert_eq!(options(&["-j512"]).threads, Some(512));
        for stray in [
            "--invert=false",
            "--stats=0",
            "--exec=rm",
            "--help=x",
            "--exec-batch=rm",
            "--null=1",
        ] {
            assert!(parse_words(&[stray, "{}", ";"]).is_err(), "{stray}");
        }
        assert!(parse_words(&["--=x", "fd"]).is_err());
        assert!(parse_words(&["-x", "a", ";", "-X", "b"]).is_err());
        assert!(parse_words(&["-v", "-x", "echo"]).is_err());
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parse_words(&["--help"]), Ok(Command::Help));
        assert_eq!(parse_words(&["-V"]), Ok(Command::Version));
    }

    #[test]
    fn thread_defaults() {
        let none = options(&[]);
        assert_eq!(none.folder_threads(20), 8);
        assert_eq!(none.folder_threads(4), 4);
        assert_eq!(none.command_threads(20), 20);
        let set = options(&["-j", "16"]);
        assert_eq!(set.folder_threads(20), 16);
        assert_eq!(set.command_threads(20), 16);
    }
}
