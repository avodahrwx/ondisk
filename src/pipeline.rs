//! Reader, folder workers and an emitter that keeps input order.

use std::collections::HashMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver, RecvTimeoutError, Sender, TryRecvError, bounded, select, unbounded,
};

use crate::classify::{Classifier, FolderVerdict, ItemVerdict};
use crate::path::{normalize, split_parent};

/// Where accepted items go: stdout, or a command runner.
pub trait Sink {
    fn accept(&mut self, raw: &[u8]) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()>;
}

pub struct WriteSink<W: Write> {
    out: BufWriter<W>,
    separator: u8,
}

impl<W: Write> WriteSink<W> {
    pub fn new(out: W, separator: u8) -> Self {
        Self {
            out: BufWriter::with_capacity(1 << 16, out),
            separator,
        }
    }
}

impl<W: Write> Sink for WriteSink<W> {
    fn accept(&mut self, raw: &[u8]) -> io::Result<()> {
        self.out.write_all(raw)?;
        self.out.write_all(&[self.separator])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub struct Settings {
    /// Input record separator: `b'\n'` (a trailing `\r` is dropped) or `0`.
    pub separator: u8,
    /// Accept only items that are not on disk.
    pub invert: bool,
    pub threads: usize,
    /// Normalized current folder, for relative input paths.
    pub cwd: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub input: u64,
    pub on_disk: u64,
    pub not_on_disk: u64,
    pub missing: u64,
    pub remote_skipped: u64,
}

/// One folder and its verdict. Whoever claims it first does the check: a worker, or the
/// emitter when the item reaches the front of the line before any worker took the job.
struct Slot {
    folder: String,
    claimed: AtomicBool,
    verdict: OnceLock<FolderVerdict>,
}

impl Slot {
    fn new(folder: String) -> Self {
        Self {
            folder,
            claimed: AtomicBool::new(false),
            verdict: OnceLock::new(),
        }
    }
}

/// A drive root's own verdict (the item is the root itself), claimed the same way.
struct RootSlot {
    root: String,
    claimed: AtomicBool,
    verdict: OnceLock<ItemVerdict>,
}

impl RootSlot {
    fn new(root: String) -> Self {
        Self {
            root,
            claimed: AtomicBool::new(false),
            verdict: OnceLock::new(),
        }
    }
}

/// True for the first caller only.
fn claim(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::AcqRel)
}

enum Pending {
    Ready(ItemVerdict),
    /// The folder's slot and the item's lowercase name.
    Folder(Arc<Slot>, String),
    Root(Arc<RootSlot>),
}

struct Item {
    raw: Vec<u8>,
    pending: Pending,
}

/// The previous line's folder, keyed by its raw bytes up to the last separator. fd prints a
/// folder's files together, so most lines reuse it without being normalized.
struct LastFolder {
    parent: Vec<u8>,
    slot: Arc<Slot>,
}

enum Job {
    Folder(Arc<Slot>),
    Root(Arc<RootSlot>),
}

/// Slots kept for reuse by later items of the same folder. Evicting one is safe:
/// items already queued hold their own reference. Kept small: a slot can hold a whole
/// folder listing, and listers rarely come back to a folder.
const SLOT_CACHE_CAP: usize = 256;
/// Items read ahead of the emitter; bounds memory on huge inputs.
const IN_FLIGHT: usize = 65_536;
/// How long the emitter waits for more input before flushing what it has. Short enough that
/// a viewer like fzf shows results at once; long enough that a fast input isn't flushed line
/// by line. With steady input, output is also flushed once `FLUSH_AT_MOST_EVERY` has passed
/// since the last flush (see `emit`).
const FLUSH_AFTER: Duration = Duration::from_millis(2);
/// Output waiting this long is flushed even while input keeps coming, so a viewer never lags
/// far behind a steady input.
const FLUSH_AT_MOST_EVERY: Duration = Duration::from_millis(50);

pub fn run<R: BufRead + Send + 'static>(
    input: R,
    settings: &Settings,
    classifier: &Classifier<'_>,
    sink: &mut dyn Sink,
) -> io::Result<Counts> {
    let (item_tx, item_rx) = bounded::<Item>(IN_FLIGHT);
    let (job_tx, job_rx) = unbounded::<Job>();
    // Never carries a value: dropping its sender tells the workers to stop.
    let (stop_tx, stop_rx) = bounded::<()>(0);
    let panicked = AtomicBool::new(false);
    let reader_job = ReaderJob {
        separator: settings.separator,
        cwd: settings.cwd.clone(),
        everything_passes: classifier.passes_everything(),
    };
    let (emitted, reader) = std::thread::scope(|scope| {
        for _ in 0..settings.threads.max(1) {
            let job_rx = job_rx.clone();
            let stop_rx = stop_rx.clone();
            let panicked = &panicked;
            scope.spawn(move || run_worker(classifier, &job_rx, &stop_rx, panicked));
        }
        drop(job_rx);
        drop(stop_rx);
        // Detached: it may sit in a read on idle input, which must not delay an early exit.
        let reader = std::thread::spawn(move || read_items(input, &reader_job, &item_tx, &job_tx));
        let emitted = emit(&item_rx, settings.invert, classifier, &panicked, sink);
        // Whether the emitter finished or failed, no worker is needed any more. On failure this
        // also makes the reader's next send fail so it ends.
        drop(stop_tx);
        drop(item_rx);
        (emitted, reader)
    });
    let counts = emitted?;
    if panicked.load(Ordering::SeqCst) {
        return Err(io::Error::other("internal error: a folder check panicked"));
    }
    // The emitter saw the end of the input, so the reader has finished.
    reader.join().expect("reader thread panicked")?;
    Ok(counts)
}

/// Checks every job it takes that nobody has claimed yet.
fn run_worker(
    classifier: &Classifier<'_>,
    jobs: &Receiver<Job>,
    stop: &Receiver<()>,
    panicked: &AtomicBool,
) {
    loop {
        let job = select! {
            recv(jobs) -> job => match job {
                Ok(job) => job,
                Err(_) => return,
            },
            recv(stop) -> _ => return,
        };
        match job {
            Job::Folder(slot) => {
                if claim(&slot.claimed) {
                    check_folder(classifier, &slot, panicked);
                }
            }
            Job::Root(slot) => {
                if claim(&slot.claimed) {
                    check_root(classifier, &slot, panicked);
                }
            }
        }
    }
}

/// Fills the folder's verdict. A panicking check leaves the folder unreadable and sets
/// `panicked`, so nobody waits on a slot that is never filled.
fn check_folder(classifier: &Classifier<'_>, slot: &Slot, panicked: &AtomicBool) {
    let verdict = catch_unwind(AssertUnwindSafe(|| classifier.folder_verdict(&slot.folder)))
        .unwrap_or_else(|_| {
            panicked.store(true, Ordering::SeqCst);
            FolderVerdict::Unreadable
        });
    let _ = slot.verdict.set(verdict);
}

/// Fills the root's verdict; a panic counts as above.
fn check_root(classifier: &Classifier<'_>, slot: &RootSlot, panicked: &AtomicBool) {
    let verdict = catch_unwind(AssertUnwindSafe(|| classifier.root_verdict(&slot.root)))
        .unwrap_or_else(|_| {
            panicked.store(true, Ordering::SeqCst);
            ItemVerdict::Missing
        });
    let _ = slot.verdict.set(verdict);
}

/// Everything the detached reader thread needs, owned.
struct ReaderJob {
    separator: u8,
    cwd: String,
    everything_passes: bool,
}

fn read_items<R: BufRead>(
    mut input: R,
    job: &ReaderJob,
    items: &Sender<Item>,
    jobs: &Sender<Job>,
) -> io::Result<()> {
    let mut slots: HashMap<String, Arc<Slot>> = HashMap::new();
    let mut last: Option<LastFolder> = None;
    let mut record = Vec::new();
    loop {
        record.clear();
        if input.read_until(job.separator, &mut record)? == 0 {
            return Ok(());
        }
        if record.last() == Some(&job.separator) {
            record.pop();
        }
        if job.separator == b'\n' && record.last() == Some(&b'\r') {
            record.pop();
        }
        if record.is_empty() {
            continue;
        }
        let pending = if job.everything_passes {
            Pending::Ready(ItemVerdict::OnDisk)
        } else {
            pending_for(&record, &job.cwd, &mut slots, &mut last, jobs)
        };
        // Moved, not copied: the next line starts a new buffer.
        let raw = std::mem::take(&mut record);
        if items.send(Item { raw, pending }).is_err() {
            return Ok(());
        }
    }
}

fn pending_for(
    record: &[u8],
    cwd: &str,
    slots: &mut HashMap<String, Arc<Slot>>,
    last: &mut Option<LastFolder>,
    jobs: &Sender<Job>,
) -> Pending {
    let split = raw_parent(record);
    if let (Some((parent, name)), Some(previous)) = (split, last.as_ref())
        && previous.parent == parent
    {
        return Pending::Folder(Arc::clone(&previous.slot), name_key(name));
    }
    *last = None;
    let text = String::from_utf8_lossy(record);
    let Some(full) = normalize(&text, cwd) else {
        return Pending::Ready(ItemVerdict::Missing);
    };
    // The send results below are ignored: a send fails only once every worker has exited,
    // and the emitter checks any slot nobody claimed.
    let Some((folder, name)) = split_parent(&full) else {
        // A drive root has no parent to list. Roots are rare, so they aren't cached.
        let slot = Arc::new(RootSlot::new(full.clone()));
        let _ = jobs.send(Job::Root(Arc::clone(&slot)));
        return Pending::Root(slot);
    };
    let key = folder.to_lowercase();
    let slot = if let Some(slot) = slots.get(&key) {
        Arc::clone(slot)
    } else {
        if slots.len() >= SLOT_CACHE_CAP {
            slots.clear();
        }
        let slot = Arc::new(Slot::new(folder.to_string()));
        slots.insert(key, Arc::clone(&slot));
        let _ = jobs.send(Job::Folder(Arc::clone(&slot)));
        slot
    };
    if let Some((parent, _)) = split {
        *last = Some(LastFolder {
            parent: parent.to_vec(),
            slot: Arc::clone(&slot),
        });
    }
    Pending::Folder(slot, name.to_lowercase())
}

/// Splits a raw line at its last separator (`\` or `/`) when the part after it is a plain
/// name, so the line's folder depends only on the part before. Names made only of `.`, `\r`
/// and `\n` don't count: `normalize` treats `.` and `..` as steps and trims a trailing
/// `\r`/`\n`, so such a line's folder is not the part before.
fn raw_parent(record: &[u8]) -> Option<(&[u8], &[u8])> {
    let cut = record
        .iter()
        .rposition(|&byte| byte == b'\\' || byte == b'/')?;
    let (parent, name) = (&record[..cut], &record[cut + 1..]);
    name.iter()
        .any(|&byte| !matches!(byte, b'.' | b'\r' | b'\n'))
        .then_some((parent, name))
}

/// The lowercase item name `normalize` and `split_parent` would give for a plain name.
/// Splitting at an ASCII separator never cuts a UTF-8 sequence, so decoding the name alone
/// gives the same text as decoding the whole line.
fn name_key(name: &[u8]) -> String {
    String::from_utf8_lossy(name)
        .trim_end_matches(['\r', '\n'])
        .to_lowercase()
}

/// The slot's value. If nobody has started the check, the caller does it now (`check`);
/// if a worker is on it, flush the output first, so nothing waits unseen.
fn ready<'s, T>(
    claimed: &AtomicBool,
    value: &'s OnceLock<T>,
    check: impl FnOnce(),
    sink: &mut dyn Sink,
) -> io::Result<&'s T> {
    if value.get().is_none() {
        if claim(claimed) {
            check();
        } else {
            sink.flush()?;
        }
    }
    Ok(value.wait())
}

/// Writes accepted items in input order, checking any folder no worker has started. A link
/// entry is resolved here, the first time an item names it (see `Classifier::item_verdict`);
/// a panic there counts like one in a worker.
fn emit(
    items: &Receiver<Item>,
    invert: bool,
    classifier: &Classifier<'_>,
    panicked: &AtomicBool,
    sink: &mut dyn Sink,
) -> io::Result<Counts> {
    let mut counts = Counts::default();
    let mut last_flush = Instant::now();
    // True while accepted output has not been flushed yet.
    let mut pending = false;
    loop {
        // Steady input never pauses long enough to flush below; cap how long output waits.
        if pending && last_flush.elapsed() >= FLUSH_AT_MOST_EVERY {
            sink.flush()?;
            pending = false;
            last_flush = Instant::now();
        }
        let item = match items.try_recv() {
            Ok(item) => item,
            Err(TryRecvError::Empty) => match items.recv_timeout(FLUSH_AFTER) {
                Ok(item) => item,
                Err(RecvTimeoutError::Timeout) => {
                    // The input has paused: show what we have before blocking.
                    sink.flush()?;
                    pending = false;
                    last_flush = Instant::now();
                    match items.recv() {
                        Ok(item) => item,
                        Err(_) => break,
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
            Err(TryRecvError::Disconnected) => break,
        };
        let verdict = match &item.pending {
            Pending::Ready(verdict) => *verdict,
            Pending::Folder(slot, name) => {
                let folder = ready(
                    &slot.claimed,
                    &slot.verdict,
                    || check_folder(classifier, slot, panicked),
                    sink,
                )?;
                catch_unwind(AssertUnwindSafe(|| {
                    classifier.item_verdict(&slot.folder, folder, name)
                }))
                .unwrap_or_else(|_| {
                    panicked.store(true, Ordering::SeqCst);
                    ItemVerdict::Missing
                })
            }
            Pending::Root(slot) => *ready(
                &slot.claimed,
                &slot.verdict,
                || check_root(classifier, slot, panicked),
                sink,
            )?,
        };
        counts.input += 1;
        match verdict {
            ItemVerdict::OnDisk => counts.on_disk += 1,
            ItemVerdict::NotOnDisk => counts.not_on_disk += 1,
            ItemVerdict::Missing => counts.missing += 1,
            ItemVerdict::RemoteSkipped => counts.remote_skipped += 1,
        }
        let wanted = if invert {
            ItemVerdict::NotOnDisk
        } else {
            ItemVerdict::OnDisk
        };
        if verdict == wanted {
            sink.accept(&item.raw)?;
            pending = true;
        }
    }
    sink.flush()?;
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{Config, RemoteMode};
    use crate::source::fake::{DIR, FILE, FakeSource};
    use crate::source::{DriveKind, OFFLINE};
    use std::fmt::Write as _;

    #[derive(Default)]
    struct VecSink(Vec<String>);

    impl Sink for VecSink {
        fn accept(&mut self, raw: &[u8]) -> io::Result<()> {
            self.0.push(String::from_utf8_lossy(raw).into_owned());
            Ok(())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run_with(
        source: &FakeSource,
        roots: &[&str],
        input: &[u8],
        separator: u8,
        invert: bool,
    ) -> (Vec<String>, Counts) {
        let classifier = Classifier::new(
            source,
            Config {
                sync_roots: roots.iter().map(|root| root.to_lowercase()).collect(),
                all_paths: false,
                remote: RemoteMode::Keep,
            },
        );
        let settings = Settings {
            separator,
            invert,
            threads: 8,
            cwd: r"C:\work".to_string(),
        };
        let mut sink = VecSink::default();
        let counts = run(
            std::io::Cursor::new(input.to_vec()),
            &settings,
            &classifier,
            &mut sink,
        )
        .unwrap();
        (sink.0, counts)
    }

    #[test]
    fn keeps_input_order_across_many_folders() {
        let mut source = FakeSource::default();
        let mut input = String::new();
        let mut expected = Vec::new();
        for folder in (0..200).rev() {
            source
                .add(&format!(r"C:\cloud\d{folder}\keep.txt"), FILE)
                .add(&format!(r"C:\cloud\d{folder}\skip.txt"), FILE | OFFLINE);
            for line in [
                format!(r"C:\cloud\d{folder}\skip.txt"),
                format!(r"C:\cloud\d{folder}\keep.txt"),
                format!(r"C:\work\x{folder}.txt"),
            ] {
                if !line.ends_with("skip.txt") {
                    expected.push(line.clone());
                }
                input.push_str(&line);
                input.push('\n');
            }
        }
        let (out, counts) = run_with(&source, &[r"C:\cloud"], input.as_bytes(), b'\n', false);
        assert_eq!(out, expected);
        assert_eq!(
            counts,
            Counts {
                input: 600,
                on_disk: 400,
                not_on_disk: 200,
                missing: 0,
                remote_skipped: 0
            }
        );
    }

    #[test]
    fn invert_prints_only_items_not_on_disk() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\a.txt", FILE)
            .add(r"C:\cloud\b.txt", FILE | OFFLINE);
        let (out, _) = run_with(
            &source,
            &[r"C:\cloud"],
            b"C:\\cloud\\a.txt\nC:\\cloud\\b.txt\nC:\\cloud\\gone.txt\n",
            b'\n',
            true,
        );
        assert_eq!(out, [r"C:\cloud\b.txt"]);
    }

    #[test]
    fn relative_paths_crlf_and_blank_lines() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\work\cloud\x.txt", FILE | OFFLINE)
            .add(r"C:\work\cloud\y.txt", FILE);
        let (out, counts) = run_with(
            &source,
            &[r"C:\work\cloud"],
            b"cloud/x.txt\r\n\r\ncloud/y.txt\r\n",
            b'\n',
            false,
        );
        assert_eq!(out, ["cloud/y.txt"]);
        assert_eq!(counts.input, 2);
    }

    #[test]
    fn device_and_volume_paths_fail_closed() {
        let mut source = FakeSource::default();
        source.add(r"C:\cloud\a.txt", FILE | OFFLINE);
        let input = b"\\\\?\\Volume{0000}\\cloud\\a.txt\n\\\\.\\C:\\cloud\\a.txt\n";
        let (out, counts) = run_with(&source, &[r"C:\cloud"], input, b'\n', false);
        assert_eq!(out, Vec::<String>::new());
        assert_eq!((counts.missing, counts.not_on_disk), (1, 1));
        let (out, _) = run_with(&source, &[r"C:\cloud"], input, b'\n', true);
        assert_eq!(out, [r"\\.\C:\cloud\a.txt"]);
    }

    #[test]
    fn drive_root_items_are_classified_in_order() {
        let mut source = FakeSource::default();
        source
            .drive(r"S:\", DriveKind::Subst(r"C:\cloud\gone".into()))
            .add(r"C:\cloud\gone", DIR | OFFLINE)
            .add(r"C:\cloud\a.txt", FILE);
        let input = b"S:\\\nC:\\cloud\\a.txt\nC:\\\n";
        let (out, counts) = run_with(&source, &[r"C:\cloud"], input, b'\n', false);
        assert_eq!(out, [r"C:\cloud\a.txt", r"C:\"]);
        assert_eq!(counts.not_on_disk, 1);
        let (out, _) = run_with(&source, &[r"C:\cloud"], input, b'\n', true);
        assert_eq!(out, [r"S:\"]);
    }

    #[test]
    fn nul_separated_input() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\a b.txt", FILE)
            .add(r"C:\cloud\c.txt", FILE | OFFLINE);
        let (out, _) = run_with(
            &source,
            &[r"C:\cloud"],
            b"C:\\cloud\\a b.txt\0C:\\cloud\\c.txt\0",
            0,
            false,
        );
        assert_eq!(out, [r"C:\cloud\a b.txt"]);
    }

    #[test]
    fn no_sync_roots_passes_everything_without_listing() {
        let source = FakeSource::default();
        let (out, counts) = run_with(&source, &[], b"a\nb\n", b'\n', false);
        assert_eq!(out, ["a", "b"]);
        assert_eq!(counts.on_disk, 2);
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    /// Serves `data`, then blocks forever, like idle stdin.
    struct IdleAfter(std::io::Cursor<Vec<u8>>);

    impl io::Read for IdleAfter {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            if n == 0 {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }
            }
            Ok(n)
        }
    }

    struct FailingSink(u32);

    impl Sink for FailingSink {
        fn accept(&mut self, _raw: &[u8]) -> io::Result<()> {
            self.0 += 1;
            if self.0 == 3 {
                // Let the reader consume the whole input and block on it first.
                std::thread::sleep(std::time::Duration::from_millis(300));
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct PanickingSource;

    impl crate::source::AttributeSource for PanickingSource {
        fn attributes(&self, _path: &str) -> Option<u32> {
            panic!("boom")
        }
        fn list(&self, _folder: &str) -> io::Result<Vec<crate::source::Entry>> {
            Ok(Vec::new())
        }
        fn drive_kind(&self, _root: &str) -> crate::source::DriveKind {
            crate::source::DriveKind::Local
        }
        fn link_target(&self, _path: &str) -> Option<String> {
            None
        }
    }

    fn within_five_seconds<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("run did not finish in 5 seconds")
    }

    fn config(root: &str) -> Config {
        Config {
            sync_roots: vec![root.to_lowercase()],
            all_paths: false,
            remote: RemoteMode::Keep,
        }
    }

    fn settings() -> Settings {
        Settings {
            separator: b'\n',
            invert: false,
            threads: 4,
            cwd: r"C:\work".to_string(),
        }
    }

    #[test]
    fn sink_error_returns_promptly() {
        let mut data = String::new();
        for line in 0..10 {
            writeln!(data, r"C:\work\f{line}.txt").unwrap();
        }
        let result = within_five_seconds(move || {
            let source = FakeSource::default();
            let classifier = Classifier::new(&source, config(r"C:\cloud"));
            let input = io::BufReader::new(IdleAfter(std::io::Cursor::new(data.into_bytes())));
            run(input, &settings(), &classifier, &mut FailingSink(0))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    /// Reports, at each flush, how many items were accepted and how long ago the last one was.
    struct FlushProbe {
        accepted: usize,
        last: std::time::Instant,
        flushes: std::sync::mpsc::Sender<(usize, std::time::Duration)>,
    }

    impl Sink for FlushProbe {
        fn accept(&mut self, _raw: &[u8]) -> io::Result<()> {
            self.accepted += 1;
            self.last = std::time::Instant::now();
            Ok(())
        }
        fn flush(&mut self) -> io::Result<()> {
            let _ = self.flushes.send((self.accepted, self.last.elapsed()));
            Ok(())
        }
    }

    #[test]
    fn waiting_output_is_flushed_soon_after_the_input_pauses() {
        let (tx, rx) = std::sync::mpsc::channel();
        // The run never ends (the input idles forever); the thread is left behind.
        std::thread::spawn(move || {
            let source = FakeSource::default();
            let classifier = Classifier::new(&source, config(r"C:\cloud"));
            let input = io::BufReader::new(IdleAfter(std::io::Cursor::new(
                b"C:\\work\\a.txt\nC:\\work\\b.txt\n".to_vec(),
            )));
            let mut sink = FlushProbe {
                accepted: 0,
                last: std::time::Instant::now(),
                flushes: tx,
            };
            let _ = run(input, &settings(), &classifier, &mut sink);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (accepted, since_last) = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("no flush with both items within 5 s");
            if accepted == 2 {
                // The target is 2 ms; the limit is loose because CI machines stall.
                assert!(
                    since_last < std::time::Duration::from_millis(500),
                    "{since_last:?}"
                );
                break;
            }
        }
    }

    /// Yields one path line every millisecond, `lines` in all, then blocks forever like idle stdin.
    struct SteadyLines {
        sent: usize,
        lines: usize,
        pending: std::io::Cursor<Vec<u8>>,
    }

    impl io::Read for SteadyLines {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pending.position() >= self.pending.get_ref().len() as u64 {
                if self.sent == self.lines {
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(3600));
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
                let line = format!("C:\\work\\f{}.txt\n", self.sent);
                self.sent += 1;
                self.pending = std::io::Cursor::new(line.into_bytes());
            }
            self.pending.read(buf)
        }
    }

    #[test]
    fn steady_input_is_flushed_within_the_cap() {
        let (tx, rx) = std::sync::mpsc::channel();
        // The run never ends (the input idles forever); the thread is left behind.
        std::thread::spawn(move || {
            let source = FakeSource::default();
            let classifier = Classifier::new(&source, config(r"C:\cloud"));
            let steady = SteadyLines {
                sent: 0,
                lines: 200,
                pending: std::io::Cursor::new(Vec::new()),
            };
            let input = io::BufReader::new(steady);
            let mut sink = FlushProbe {
                accepted: 0,
                last: std::time::Instant::now(),
                flushes: tx,
            };
            let _ = run(input, &settings(), &classifier, &mut sink);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (accepted, _) = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("no flush with some but not all of the input accepted within 5 s");
            if accepted > 0 {
                assert!(
                    accepted < 200,
                    "first flush came only after {accepted} of 200 lines"
                );
                break;
            }
        }
    }

    #[test]
    fn worker_panic_is_an_error_not_a_hang() {
        let result = within_five_seconds(|| {
            let classifier = Classifier::new(&PanickingSource, config(r"C:\cloud"));
            let mut sink = VecSink::default();
            run(
                std::io::Cursor::new(b"C:\\cloud\\a.txt\n".to_vec()),
                &settings(),
                &classifier,
                &mut sink,
            )
        });
        assert!(result.unwrap_err().to_string().contains("panicked"));
    }

    #[test]
    fn emitter_checks_a_folder_no_worker_has_taken() {
        let counts = within_five_seconds(|| {
            let mut source = FakeSource::default();
            source
                .add(r"C:\cloud\a.txt", FILE)
                .add(r"C:\cloud\b.txt", FILE | OFFLINE);
            let classifier = Classifier::new(&source, config(r"C:\cloud"));
            // No worker exists: the emitter must do the check itself.
            let slot = Arc::new(Slot::new(r"C:\cloud".to_string()));
            let (tx, rx) = bounded(4);
            for name in ["a.txt", "b.txt"] {
                tx.send(Item {
                    raw: format!(r"C:\cloud\{name}").into_bytes(),
                    pending: Pending::Folder(Arc::clone(&slot), name.to_string()),
                })
                .unwrap();
            }
            drop(tx);
            let mut sink = VecSink::default();
            let counts = emit(&rx, false, &classifier, &AtomicBool::new(false), &mut sink).unwrap();
            assert_eq!(sink.0, [r"C:\cloud\a.txt"]);
            counts
        });
        assert_eq!((counts.on_disk, counts.not_on_disk), (1, 1));
    }

    #[test]
    fn worker_skips_a_claimed_folder() {
        let source = FakeSource::default();
        let classifier = Classifier::new(&source, config(r"C:\cloud"));
        let slot = Arc::new(Slot::new(r"C:\cloud\x".to_string()));
        assert!(claim(&slot.claimed));
        let (job_tx, job_rx) = unbounded();
        let (_stop_tx, stop_rx) = bounded::<()>(0);
        job_tx.send(Job::Folder(Arc::clone(&slot))).unwrap();
        drop(job_tx);
        run_worker(&classifier, &job_rx, &stop_rx, &AtomicBool::new(false));
        assert!(slot.verdict.get().is_none());
        assert_eq!(source.listed(), Vec::<String>::new());
        assert_eq!(source.queried(), Vec::<String>::new());
    }

    #[test]
    fn many_folders_past_the_cache_cap() {
        let mut source = FakeSource::default();
        let mut input = String::new();
        let mut expected = Vec::new();
        for pass in 0..2 {
            for folder in 0..300 {
                for (name, attrs) in [("keep.txt", FILE), ("skip.txt", FILE | OFFLINE)] {
                    let line = format!(r"C:\cloud\d{folder}\{name}");
                    if pass == 0 {
                        source.add(&line, attrs);
                    }
                    if attrs == FILE {
                        expected.push(line.clone());
                    }
                    input.push_str(&line);
                    input.push('\n');
                }
            }
        }
        let (out, counts) = run_with(&source, &[r"C:\cloud"], input.as_bytes(), b'\n', false);
        assert_eq!(out, expected);
        assert_eq!(counts.input, 1200);
    }

    #[test]
    fn write_sink_appends_the_separator() {
        let mut buffer = Vec::new();
        {
            let mut sink = WriteSink::new(&mut buffer, 0);
            sink.accept(b"a").unwrap();
            sink.accept(b"b").unwrap();
            sink.flush().unwrap();
        }
        assert_eq!(buffer, b"a\0b\0");
    }

    #[test]
    fn raw_parent_splits_only_before_plain_names() {
        assert_eq!(
            raw_parent(br"C:\a\b.txt"),
            Some((&br"C:\a"[..], &b"b.txt"[..]))
        );
        assert_eq!(
            raw_parent(b"C:/a/b.txt"),
            Some((&b"C:/a"[..], &b"b.txt"[..]))
        );
        assert_eq!(raw_parent(b"b.txt"), None);
        assert_eq!(raw_parent(br"C:\a\.."), None);
        assert_eq!(raw_parent(br"C:\a\."), None);
        assert_eq!(raw_parent(br"C:\a\"), None);
        assert_eq!(raw_parent(b"C:\\a\\.\r"), None);
        assert_eq!(raw_parent(br"C:\a\..."), None);
        assert_eq!(raw_parent(b"C:\\a\\.\n"), None);
        assert_eq!(
            raw_parent(b"C:\\a\\\nx"),
            Some((&br"C:\a"[..], &b"\nx"[..]))
        );
    }

    #[test]
    fn a_dot_dot_line_never_shares_a_folder_with_its_neighbors() {
        // `C:\cloud\sub\..` is the item `cloud` in `C:\`, outside the sync root, so it passes.
        // `sub\b.txt` has the same raw parent but lives in `C:\cloud\sub`: it must be checked.
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\sub\a.txt", FILE)
            .add(r"C:\cloud\sub\b.txt", FILE | OFFLINE);
        let input = b"C:\\cloud\\sub\\..\nC:\\cloud\\sub\\b.txt\nC:\\cloud\\sub\\a.txt\n";
        let (out, counts) = run_with(&source, &[r"C:\cloud"], input, b'\n', false);
        assert_eq!(out, [r"C:\cloud\sub\..", r"C:\cloud\sub\a.txt"]);
        assert_eq!(counts.not_on_disk, 1);
    }

    #[test]
    fn lines_of_one_folder_share_one_check() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\a.txt", FILE)
            .add(r"C:\cloud\b.txt", FILE | OFFLINE)
            .add(r"C:\cloud\c.txt", FILE);
        let (out, counts) = run_with(
            &source,
            &[r"C:\cloud"],
            b"C:\\cloud\\a.txt\nC:\\cloud\\B.TXT\nC:\\cloud\\c.txt\r\n",
            b'\n',
            false,
        );
        assert_eq!(out, [r"C:\cloud\a.txt", r"C:\cloud\c.txt"]);
        // B.TXT must be found as b.txt (offline), not dropped as missing.
        assert_eq!(counts.not_on_disk, 1);
        let cloud_listings = source.listed().iter().filter(|p| *p == r"c:\cloud").count();
        assert_eq!(cloud_listings, 1);
    }

    #[test]
    fn a_reused_name_ending_in_a_newline_is_still_judged() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\cloud\a.txt", FILE)
            .add(r"C:\cloud\b.txt", FILE | OFFLINE);
        let (out, counts) = run_with(
            &source,
            &[r"C:\cloud"],
            b"C:\\cloud\\a.txt\0C:\\cloud\\B.TXT\n\0",
            b'\0',
            false,
        );
        assert_eq!(out, [r"C:\cloud\a.txt"]);
        assert_eq!(counts.not_on_disk, 1);
    }
}
