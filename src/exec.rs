//! `-x` (one command per file) and `-X` (batched) with fd-style placeholders.

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::Sender;

use crate::pipeline::Sink;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placeholder {
    /// `{}`
    Path,
    /// `{/}`
    Name,
    /// `{//}`
    Parent,
    /// `{.}`
    NoExt,
    /// `{/.}`
    NameNoExt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    Hole(Placeholder),
}

/// Longest tokens first, so `{//}` is not read as `{/}` followed by text.
const TOKENS: [(&str, Placeholder); 5] = [
    ("{//}", Placeholder::Parent),
    ("{/.}", Placeholder::NameNoExt),
    ("{/}", Placeholder::Name),
    ("{.}", Placeholder::NoExt),
    ("{}", Placeholder::Path),
];

const EXE_LIMIT: usize = 32_767;
/// .bat and .cmd files run through cmd.exe, whose command line is much shorter.
const BATCH_FILE_LIMIT: usize = 8_191;
/// What Rust's std puts in front of a batch file's command line: it runs
/// `cmd.exe /e:ON /v:OFF /d /c "<program> <args>"`, so these characters count toward the limit.
const BATCH_FILE_PREFIX: &str = "cmd.exe /e:ON /v:OFF /d /c \"\"";
/// Slack below each command-line limit, for rounding in the length estimate and for
/// anything the environment adds. The cmd.exe prefix is counted exactly in `BATCH_FILE_PREFIX`.
const MARGIN: usize = 512;

#[derive(Clone, Debug)]
pub struct Template {
    program: String,
    args: Vec<Vec<Piece>>,
}

impl Template {
    /// `words[0]` is the program. Without any placeholder, `{}` is appended as the
    /// last argument, as fd does. With `batch`, a placeholder must be a whole argument.
    pub fn parse(words: &[String], batch: bool) -> Result<Self, String> {
        let (program, rest) = words
            .split_first()
            .ok_or_else(|| "missing command after -x/-X".to_string())?;
        let mut args: Vec<Vec<Piece>> = rest.iter().map(|arg| parse_arg(arg)).collect();
        if !args
            .iter()
            .flatten()
            .any(|piece| matches!(piece, Piece::Hole(_)))
        {
            args.push(vec![Piece::Hole(Placeholder::Path)]);
        }
        if batch
            && args
                .iter()
                .any(|arg| arg.len() > 1 && arg.iter().any(|piece| matches!(piece, Piece::Hole(_))))
        {
            return Err("with -X, a placeholder must be a whole argument, such as {}".to_string());
        }
        Ok(Self {
            program: program.clone(),
            args,
        })
    }

    pub fn program(&self) -> &str {
        &self.program
    }

    /// Arguments for one file.
    pub fn expand(&self, path: &str) -> Vec<String> {
        self.args
            .iter()
            .map(|arg| {
                arg.iter()
                    .map(|piece| match piece {
                        Piece::Text(text) => text.clone(),
                        Piece::Hole(hole) => fill(*hole, path),
                    })
                    .collect()
            })
            .collect()
    }

    /// Arguments for a batch: each placeholder argument becomes one argument per file.
    pub fn batch_args(&self, paths: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for arg in &self.args {
            match arg.as_slice() {
                [Piece::Hole(hole)] => out.extend(paths.iter().map(|path| fill(*hole, path))),
                pieces => out.push(text_of(pieces)),
            }
        }
        out
    }
}

fn parse_arg(arg: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut rest = arg;
    'scan: while !rest.is_empty() {
        for (token, hole) in TOKENS {
            if let Some(after) = rest.strip_prefix(token) {
                if !text.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut text)));
                }
                pieces.push(Piece::Hole(hole));
                rest = after;
                continue 'scan;
            }
        }
        let ch = rest.chars().next().expect("rest is not empty");
        text.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    pieces
}

fn text_of(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|piece| match piece {
            Piece::Text(text) => text.as_str(),
            Piece::Hole(_) => "",
        })
        .collect()
}

fn fill(hole: Placeholder, path: &str) -> String {
    let cut = path.rfind(['\\', '/']);
    let name = cut.map_or(path, |i| &path[i + 1..]);
    let stem = |name: &str| match name.rfind('.') {
        Some(0) | None => name.to_string(),
        Some(dot) => name[..dot].to_string(),
    };
    match hole {
        Placeholder::Path => path.to_string(),
        Placeholder::Name => name.to_string(),
        Placeholder::Parent => {
            cut.map_or_else(|| ".".to_string(), |i| path[..i.max(1)].to_string())
        }
        Placeholder::NoExt => match cut {
            Some(i) => format!("{}{}", &path[..=i], stem(name)),
            None => stem(name),
        },
        Placeholder::NameNoExt => stem(name),
    }
}

/// UTF-16 units `arg` takes in a Windows command line, quoting included, plus one separating space.
/// Quotes only when the argument needs them, as an executable's arguments are passed.
pub fn quoted_len(arg: &str) -> usize {
    quoted_len_with(arg, false)
}

/// Like `quoted_len`, but always quoted: std quotes the program name of every command, and
/// every argument of a batch file, even when no quotes are needed.
pub fn quoted_len_always(arg: &str) -> usize {
    quoted_len_with(arg, true)
}

fn quoted_len_with(arg: &str, always_quoted: bool) -> usize {
    let needs_quotes = always_quoted || arg.is_empty() || arg.contains([' ', '\t']);
    let mut len = 1;
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                len += backslashes + 1;
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        len += ch.len_utf16();
    }
    if needs_quotes {
        len += 2 + backslashes;
    }
    len
}

/// True for `.bat` and `.cmd` programs, which run through cmd.exe.
fn is_batch_file(program: &str) -> bool {
    Path::new(program)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

pub fn command_line_limit(program: &str) -> usize {
    let limit = if is_batch_file(program) {
        BATCH_FILE_LIMIT
    } else {
        EXE_LIMIT
    };
    limit - MARGIN
}

/// Splits `paths` into groups whose command lines fit in `limit`. A single path
/// too long for any command line still gets its own group; the command then fails.
pub fn batches<'p>(template: &Template, paths: &'p [String], limit: usize) -> Vec<&'p [String]> {
    // A batch file's arguments are all quoted by std and sit inside cmd.exe's wrapper.
    let batch_file = is_batch_file(&template.program);
    let arg_len: fn(&str) -> usize = if batch_file {
        quoted_len_always
    } else {
        quoted_len
    };
    let prefix = if batch_file {
        BATCH_FILE_PREFIX.encode_utf16().count()
    } else {
        0
    };
    let base = quoted_len_always(&template.program)
        + prefix
        + template
            .args
            .iter()
            .filter(|arg| !matches!(arg.as_slice(), [Piece::Hole(_)]))
            .map(|arg| arg_len(&text_of(arg)))
            .sum::<usize>();
    let mut groups = Vec::new();
    let mut start = 0;
    let mut used = base;
    for (index, path) in paths.iter().enumerate() {
        let cost: usize = template
            .args
            .iter()
            .filter_map(|arg| match arg.as_slice() {
                [Piece::Hole(hole)] => Some(arg_len(&fill(*hole, path))),
                _ => None,
            })
            .sum();
        if index > start && used + cost > limit {
            groups.push(&paths[start..index]);
            start = index;
            used = base;
        }
        used += cost;
    }
    if start < paths.len() {
        groups.push(&paths[start..]);
    }
    groups
}

/// The message for a command that could not start. `file` names the file a `-x` run was for.
fn spawn_error_message(program: &str, file: Option<&str>, error: &io::Error) -> String {
    match file {
        Some(path) => format!("ondisk: {program} ({path}): {error}"),
        None => format!("ondisk: {program}: {error}"),
    }
}

fn run_command(program: &str, args: &[String], file: Option<&str>) -> bool {
    // No stdin: ondisk reads its own input from it, and a command must never take part of it.
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .status()
    {
        Ok(status) => status.success(),
        Err(error) => {
            eprintln!("{}", spawn_error_message(program, file, &error));
            false
        }
    }
}

/// Runs the command once per accepted file on a pool of threads.
pub struct EachSink {
    sender: Option<Sender<String>>,
    workers: Vec<JoinHandle<bool>>,
}

impl EachSink {
    pub fn start(template: Template, threads: usize) -> Self {
        let (sender, receiver) = crossbeam_channel::bounded::<String>(1_024);
        let template = Arc::new(template);
        let workers = (0..threads.max(1))
            .map(|_| {
                let receiver = receiver.clone();
                let template = Arc::clone(&template);
                std::thread::spawn(move || {
                    let mut all_ok = true;
                    for path in receiver {
                        let args = template.expand(&path);
                        all_ok &= run_command(template.program(), &args, Some(&path));
                    }
                    all_ok
                })
            })
            .collect();
        Self {
            sender: Some(sender),
            workers,
        }
    }

    /// Waits for every command; true if all succeeded.
    pub fn finish(mut self) -> bool {
        self.sender.take();
        let results: Vec<bool> = self
            .workers
            .drain(..)
            .map(|worker| worker.join().unwrap_or(false))
            .collect();
        results.into_iter().all(|ok| ok)
    }
}

impl Sink for EachSink {
    fn accept(&mut self, raw: &[u8]) -> io::Result<()> {
        let sender = self.sender.as_ref().expect("accept after finish");
        sender
            .send(String::from_utf8_lossy(raw).into_owned())
            .map_err(|_| io::Error::other("command workers stopped"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Collects accepted files and runs the command in batches at the end, as fd's -X does.
pub struct BatchSink {
    template: Template,
    paths: Vec<String>,
}

impl BatchSink {
    pub fn new(template: Template) -> Self {
        Self {
            template,
            paths: Vec::new(),
        }
    }

    /// Runs every batch; true if all succeeded.
    pub fn finish(self) -> bool {
        let limit = command_line_limit(&self.template.program);
        batches(&self.template, &self.paths, limit)
            .into_iter()
            .map(|group| {
                run_command(
                    &self.template.program,
                    &self.template.batch_args(group),
                    None,
                )
            })
            .fold(true, |all_ok, ok| all_ok & ok)
    }
}

impl Sink for BatchSink {
    fn accept(&mut self, raw: &[u8]) -> io::Result<()> {
        self.paths.push(String::from_utf8_lossy(raw).into_owned());
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn placeholders_fill_like_fd() {
        let template = Template::parse(
            &words(&["conv", "{}", "{/}", "{//}", "{.}", "{/.}", "out/{/.}.png"]),
            false,
        )
        .unwrap();
        assert_eq!(
            template.expand(r"pics\cat.photo.jpg"),
            [
                r"pics\cat.photo.jpg",
                "cat.photo.jpg",
                "pics",
                r"pics\cat.photo",
                "cat.photo",
                "out/cat.photo.png"
            ]
        );
        assert_eq!(template.program(), "conv");
    }

    #[test]
    fn bare_names_and_dotfiles() {
        let template = Template::parse(&words(&["e", "{//}", "{.}"]), false).unwrap();
        assert_eq!(template.expand(".bashrc"), [".", ".bashrc"]);
    }

    #[test]
    fn path_is_appended_when_no_placeholder_is_given() {
        let template = Template::parse(&words(&["echo", "hi"]), false).unwrap();
        assert_eq!(template.expand("a"), ["hi", "a"]);
    }

    #[test]
    fn batch_needs_whole_argument_placeholders() {
        assert!(Template::parse(&words(&["c", "out/{}"]), true).is_err());
        let template = Template::parse(&words(&["c", "-n", "{}"]), true).unwrap();
        assert_eq!(template.batch_args(&words(&["a", "b"])), ["-n", "a", "b"]);
    }

    #[test]
    fn quoted_len_follows_windows_rules() {
        assert_eq!(quoted_len("abc"), 4);
        assert_eq!(quoted_len("a b"), 6);
        assert_eq!(quoted_len(""), 3);
        // Quotes, plus the trailing backslash doubled before the closing quote.
        assert_eq!(quoted_len(r"C:\dir with space\"), 1 + 18 + 2 + 1);
        // An embedded quote is escaped with a backslash.
        assert_eq!(quoted_len(r#"a"b"#), 1 + 3 + 1);
    }

    #[test]
    fn batches_respect_the_limit() {
        let template = Template::parse(&words(&["prog", "{}"]), true).unwrap();
        let paths: Vec<String> = (0..10).map(|i| format!("file{i}")).collect();
        // "prog" is always quoted, so it costs 7; each "fileN" costs 6.
        let groups = batches(&template, &paths, 7 + 6 * 3);
        assert_eq!(
            groups.iter().map(|group| group.len()).collect::<Vec<_>>(),
            [3, 3, 3, 1]
        );
    }

    #[test]
    fn batch_files_get_the_cmd_limit() {
        assert_eq!(command_line_limit("x.CMD"), 8_191 - 512);
        assert_eq!(command_line_limit("run.bat"), 8_191 - 512);
        assert_eq!(command_line_limit("magick"), 32_767 - 512);
    }

    #[test]
    fn quoted_len_always_quotes_every_argument() {
        assert_eq!(quoted_len_always("abc"), 6);
        assert_eq!(quoted_len_always("a b"), 6);
        assert_eq!(quoted_len_always(r"x\"), 1 + 2 + 2 + 1);
    }

    #[test]
    fn batches_cost_batch_files_with_quotes() {
        let template = Template::parse(&words(&["run.cmd", "{}"]), true).unwrap();
        let paths: Vec<String> = (0..20).map(|i| format!("file{i}")).collect();
        // Each "fileN" is 5 characters: 5 + 2 quotes + 1 separator = 8.
        let base = quoted_len_always("run.cmd") + BATCH_FILE_PREFIX.encode_utf16().count();
        let groups = batches(&template, &paths, base + 8 * 3);
        let sizes: Vec<usize> = groups.iter().map(|group| group.len()).collect();
        assert_eq!(&sizes[..2], [3, 3]);
        assert_eq!(sizes.iter().sum::<usize>(), 20);
    }

    #[test]
    fn batches_cost_filled_placeholders() {
        let template = Template::parse(&words(&["prog", "{/}"]), true).unwrap();
        // Costs are the filled names "aa" (3), "bbbb" (5), "cc" (3) on top of "prog" (7).
        let paths: Vec<String> = [r"dir\aa", r"dir\bbbb", r"dir\cc"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let whole = batches(&template, &paths, 7 + 3 + 5 + 3);
        assert_eq!(whole.len(), 1);
        let split = batches(&template, &paths, 7 + 3 + 5 + 3 - 1);
        assert_eq!(
            split.iter().map(|group| group.len()).collect::<Vec<_>>(),
            [2, 1]
        );
    }

    #[test]
    fn spawn_error_names_the_file_for_each() {
        let error = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(
            spawn_error_message("magick", Some(r"pics\cat.png"), &error),
            format!(r"ondisk: magick (pics\cat.png): {error}")
        );
        assert_eq!(
            spawn_error_message("magick", None, &error),
            format!("ondisk: magick: {error}")
        );
    }

    #[test]
    fn sinks_run_commands_and_report_failures() {
        // `rem <path>` always succeeds; `dir /b <missing> <path>` always fails.
        let ok = Template::parse(&words(&["cmd", "/c", "rem", "{}"]), false).unwrap();
        let mut each = EachSink::start(ok, 2);
        each.accept(b"a").unwrap();
        each.accept(b"b").unwrap();
        assert!(each.finish());

        let fail = Template::parse(
            &words(&["cmd", "/c", "dir", "/b", "ondisk-no-such-file", "{}"]),
            true,
        )
        .unwrap();
        let mut batch = BatchSink::new(fail);
        batch.accept(b"a").unwrap();
        assert!(!batch.finish());

        let missing = Template::parse(&words(&["no-such-program-ondisk"]), false).unwrap();
        let mut each = EachSink::start(missing, 1);
        each.accept(b"a").unwrap();
        assert!(!each.finish());
    }
}
