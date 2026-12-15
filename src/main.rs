#[cfg(not(windows))]
compile_error!("ondisk supports Windows only for now");

mod classify;
mod cli;
mod exec;
mod lister;
mod path;
mod pipeline;
mod reparse;
mod source;
mod sys;

use std::io::{self, BufRead, BufReader};
use std::process::ExitCode;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

const USAGE: &str = "\
ondisk: pass on only the paths whose data is on the local disk

Usage:
  <lister> | ondisk [OPTIONS]
  ondisk [OPTIONS] -- <lister> [ARGS...]

Options:
  -0, --null                 NUL-separated input and output
      --print0               NUL-separated output
  -v, --invert               print only the items that are not on disk
  -x, --exec <cmd>...        run cmd once per local file (ends at ';' or '--')
  -X, --exec-batch <cmd>...  run cmd with as many local files per call as fit
  -j, --threads <n>          threads for folder checks and -x
                             (default: logical CPUs; at most 8 for folder checks)
      --all-paths            check every folder, not only sync roots
      --remote <keep|skip>   paths on network drives (default: keep)
      --sync-root <path>     also treat path as a sync root (repeatable)
      --stats                print counts to stderr when done
  -h, --help                 show this help
  -V, --version              show the version

Placeholders for -x/-X: {} path, {/} name, {//} parent folder,
{.} path without extension, {/.} name without extension.
Batch files need their extension: npm.cmd, not npm.
";

fn main() -> ExitCode {
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect();
    let args = match args {
        Ok(args) => args,
        Err(bad) => {
            eprintln!(
                "ondisk: argument is not valid Unicode: {}",
                bad.to_string_lossy()
            );
            return ExitCode::from(1);
        }
    };
    match cli::parse(&args) {
        Err(message) => {
            eprintln!("ondisk: {message}\n\n{USAGE}");
            ExitCode::from(1)
        }
        Ok(cli::Command::Help) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(cli::Command::Version) => {
            println!("ondisk {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(cli::Command::Run(options)) => match run(&options) {
            Ok(code) => code,
            // The reader went away (`ondisk | head`): not an error.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("ondisk: {error}");
                ExitCode::from(1)
            }
        },
    }
}

enum Runner {
    Print,
    Each(exec::Template),
    Batch(exec::Template),
}

fn run(options: &cli::Options) -> io::Result<ExitCode> {
    let started = Instant::now();
    if let Some(flag) = lister::refused_flag(&options.lister) {
        eprintln!(
            "ondisk: `{flag}` would run before ondisk filters; use ondisk's own -x/-X instead"
        );
        return Ok(ExitCode::from(1));
    }
    let runner = match &options.exec {
        None => Runner::Print,
        Some(cli::Exec::Each(words)) => {
            Runner::Each(exec::Template::parse(words, false).map_err(io::Error::other)?)
        }
        Some(cli::Exec::Batch(words)) => {
            Runner::Batch(exec::Template::parse(words, true).map_err(io::Error::other)?)
        }
    };

    let cwd_raw = std::env::current_dir()?.to_string_lossy().into_owned();
    let cwd = path::normalize(&cwd_raw, &cwd_raw).unwrap_or(cwd_raw);
    let mut roots = sys::registered_sync_roots();
    roots.extend(options.sync_roots.iter().cloned());
    let sync_roots = roots
        .iter()
        .filter_map(|root| path::normalize(root, &cwd))
        .map(|root| root.to_lowercase())
        .collect();

    let source = sys::Win32Source;
    let classifier = classify::Classifier::new(
        &source,
        classify::Config {
            sync_roots,
            all_paths: options.all_paths,
            remote: options.remote,
        },
    );
    let cpus = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let settings = pipeline::Settings {
        separator: if options.null { 0 } else { b'\n' },
        invert: options.invert,
        threads: options.folder_threads(cpus),
        cwd,
    };
    let out_separator = if options.null || options.print0 {
        0
    } else {
        b'\n'
    };

    let mut child = if options.lister.is_empty() {
        None
    } else {
        Some(lister::spawn(&options.lister)?)
    };
    let input: Box<dyn BufRead + Send> = match child.as_mut() {
        Some(child) => Box::new(BufReader::with_capacity(
            1 << 16,
            child.stdout.take().expect("stdout is piped"),
        )),
        None => Box::new(BufReader::with_capacity(1 << 16, io::stdin())),
    };

    // Single exit point after the spawn: on error the lister is reaped, not left running.
    let outcome = match runner {
        Runner::Print => {
            let mut sink = pipeline::WriteSink::new(io::stdout().lock(), out_separator);
            pipeline::run(input, &settings, &classifier, &mut sink).map(|counts| (counts, true))
        }
        Runner::Each(template) => {
            let mut sink = exec::EachSink::start(template, options.command_threads(cpus));
            pipeline::run(input, &settings, &classifier, &mut sink)
                .map(|counts| (counts, sink.finish()))
        }
        Runner::Batch(template) => {
            let mut sink = exec::BatchSink::new(template);
            pipeline::run(input, &settings, &classifier, &mut sink)
                .map(|counts| (counts, sink.finish()))
        }
    };
    let (counts, commands_ok) = match outcome {
        Ok(done) => done,
        Err(error) => {
            if let Some(mut child) = child {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(error);
        }
    };

    let lister_code = match child {
        Some(mut child) => child.wait()?.code(),
        None => Some(0),
    };
    if options.stats {
        print_stats(&counts, &classifier, started);
    }
    Ok(match lister_code {
        Some(0) if commands_ok => ExitCode::SUCCESS,
        Some(0) | None => ExitCode::from(1),
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
    })
}

fn print_stats(counts: &pipeline::Counts, classifier: &classify::Classifier<'_>, started: Instant) {
    eprintln!(
        "ondisk: {} in, {} on disk, {} not on disk, {} missing, {} remote skipped; \
         {} folders listed, {} parents listed, {} attribute reads, {} links followed; {} ms",
        counts.input,
        counts.on_disk,
        counts.not_on_disk,
        counts.missing,
        counts.remote_skipped,
        classifier.listings.load(Relaxed),
        classifier.parent_listings.load(Relaxed),
        classifier.queries.load(Relaxed),
        classifier.links.load(Relaxed),
        started.elapsed().as_millis(),
    );
}
