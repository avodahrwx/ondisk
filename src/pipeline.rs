//! Reader, folder workers and an emitter that keeps input order.

use std::collections::HashMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, unbounded};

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

/// One folder's verdict, filled once by a worker and read by the emitter.
struct Slot(OnceLock<FolderVerdict>);

enum Pending {
    Ready(ItemVerdict),
    /// The folder's slot and the item's lowercase name.
    Folder(Arc<Slot>, String),
}

struct Item {
    raw: Vec<u8>,
    pending: Pending,
}

type Job = (String, Arc<Slot>);

/// Slots kept for reuse by later items of the same folder. Evicting one is safe:
/// items already queued hold their own reference.
const SLOT_CACHE_CAP: usize = 4_096;
/// Items read ahead of the emitter; bounds memory on huge inputs.
const IN_FLIGHT: usize = 65_536;

pub fn run<R: BufRead + Send>(
    input: R,
    settings: &Settings,
    classifier: &Classifier<'_>,
    sink: &mut dyn Sink,
) -> io::Result<Counts> {
    let (item_tx, item_rx) = bounded::<Item>(IN_FLIGHT);
    let (job_tx, job_rx) = unbounded::<Job>();
    std::thread::scope(|scope| {
        for _ in 0..settings.threads.max(1) {
            let job_rx = job_rx.clone();
            scope.spawn(move || {
                for (folder, slot) in job_rx {
                    let _ = slot.0.set(classifier.folder_verdict(&folder));
                }
            });
        }
        drop(job_rx);
        let reader =
            scope.spawn(move || read_items(input, settings, classifier, &item_tx, &job_tx));
        let emitted = emit(&item_rx, settings.invert, sink);
        // If the emitter stopped early, this makes the reader's next send fail so it ends.
        drop(item_rx);
        let read = reader.join().expect("reader thread panicked");
        let counts = emitted?;
        read?;
        Ok(counts)
    })
}

fn read_items<R: BufRead>(
    mut input: R,
    settings: &Settings,
    classifier: &Classifier<'_>,
    items: &Sender<Item>,
    jobs: &Sender<Job>,
) -> io::Result<()> {
    let everything_passes = classifier.passes_everything();
    let mut slots: HashMap<String, Arc<Slot>> = HashMap::new();
    let mut record = Vec::new();
    loop {
        record.clear();
        if input.read_until(settings.separator, &mut record)? == 0 {
            return Ok(());
        }
        if record.last() == Some(&settings.separator) {
            record.pop();
        }
        if settings.separator == b'\n' && record.last() == Some(&b'\r') {
            record.pop();
        }
        if record.is_empty() {
            continue;
        }
        let pending = if everything_passes {
            Pending::Ready(ItemVerdict::OnDisk)
        } else {
            pending_for(&record, &settings.cwd, &mut slots, jobs)
        };
        if items
            .send(Item {
                raw: record.clone(),
                pending,
            })
            .is_err()
        {
            return Ok(());
        }
    }
}

fn pending_for(
    record: &[u8],
    cwd: &str,
    slots: &mut HashMap<String, Arc<Slot>>,
    jobs: &Sender<Job>,
) -> Pending {
    let text = String::from_utf8_lossy(record);
    let Some(full) = normalize(&text, cwd) else {
        return Pending::Ready(ItemVerdict::Missing);
    };
    let Some((folder, name)) = split_parent(&full) else {
        return Pending::Ready(ItemVerdict::OnDisk);
    };
    let key = folder.to_lowercase();
    let slot = if let Some(slot) = slots.get(&key) {
        Arc::clone(slot)
    } else {
        if slots.len() >= SLOT_CACHE_CAP {
            slots.clear();
        }
        let slot = Arc::new(Slot(OnceLock::new()));
        slots.insert(key, Arc::clone(&slot));
        // Workers only stop once the reader drops its sender, so this can't fail here.
        let _ = jobs.send((folder.to_string(), Arc::clone(&slot)));
        slot
    };
    Pending::Folder(slot, name.to_lowercase())
}

fn emit(items: &Receiver<Item>, invert: bool, sink: &mut dyn Sink) -> io::Result<Counts> {
    let mut counts = Counts::default();
    loop {
        let item = match items.try_recv() {
            Ok(item) => item,
            Err(TryRecvError::Empty) => {
                // Nothing ready: show what we have before blocking (keeps fzf responsive).
                sink.flush()?;
                match items.recv() {
                    Ok(item) => item,
                    Err(_) => break,
                }
            }
            Err(TryRecvError::Disconnected) => break,
        };
        let verdict = match &item.pending {
            Pending::Ready(verdict) => *verdict,
            Pending::Folder(slot, name) => {
                let folder = if let Some(folder) = slot.0.get() {
                    folder
                } else {
                    sink.flush()?;
                    slot.0.wait()
                };
                folder.item(name)
            }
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
        }
    }
    sink.flush()?;
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{Config, RemoteMode};
    use crate::source::OFFLINE;
    use crate::source::fake::FakeSource;

    const FILE: u32 = 0x20;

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
        let counts = run(input, &settings, &classifier, &mut sink).unwrap();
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
        assert!(source.listed().is_empty());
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
}
