//! What happened to a VM, in order, and when.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How many of the last events a failure shows.
const SHOWN: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// The test, on the host.
    Host,
    /// The guest's answer to it.
    Guest,
    Console,
    /// omega-vmm's log.
    Vmm,
}

#[derive(Debug)]
struct Event {
    at: Duration,
    source: Source,
    what: String,
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match self.source {
            Source::Host => "host",
            Source::Guest => "guest",
            Source::Console => "console",
            Source::Vmm => "vmm",
        };
        write!(f, "{:8.3} {source:7} {}", self.at.as_secs_f64(), self.what)
    }
}

/// Shared with the threads that read what omega-vmm writes.
#[derive(Clone, Debug)]
pub(crate) struct Timeline {
    path: PathBuf,
    start: Instant,
    events: Arc<Mutex<Events>>,
}

#[derive(Debug)]
struct Events {
    list: Vec<Event>,
    /// Has them all as they happen, for a run that is killed.
    file: File,
}

impl Timeline {
    /// One in a file of `dir` named for the test this thread runs.
    pub(crate) fn new(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.log", name()));
        let file = File::create(&path).with_context(|| path.display().to_string())?;
        let list = Vec::new();
        Ok(Self {
            path,
            start: Instant::now(),
            events: Arc::new(Mutex::new(Events { list, file })),
        })
    }

    fn events(&self) -> MutexGuard<'_, Events> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn add(&self, source: Source, what: String) {
        let mut events = self.events();
        let at = self.start.elapsed();
        let event = Event { at, source, what };
        // A full disk is no reason to fail the test.
        drop(writeln!(events.file, "{event}"));
        events.list.push(event);
    }

    /// Adds each line of `from`, until it ends.
    pub(crate) fn follow(
        &self,
        source: Source,
        from: impl Read + Send + 'static,
    ) -> JoinHandle<()> {
        let timeline = self.clone();
        thread::spawn(move || {
            for line in BufReader::new(from).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                timeline.add(source, line.trim_end().to_owned());
            }
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.events().list.len()
    }

    /// Leaves out, but not of the file, what the guest answered since there
    /// were `len` events: the attempts before the last.
    pub(crate) fn forget_answers(&self, len: usize) {
        let mut at = 0;
        self.events().list.retain(|event| {
            at += 1;
            at <= len || event.source != Source::Guest
        });
    }

    /// What omega-vmm logged.
    pub(crate) fn vmm_log(&self) -> String {
        let events = self.events();
        let log = events.list.iter().filter(|e| e.source == Source::Vmm);
        log.map(|e| e.what.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// The first line of the console that has `text`.
    pub(crate) fn console(&self, text: &str) -> Option<String> {
        (self.events().list.iter())
            .find(|e| e.source == Source::Console && e.what.contains(text))
            .map(|e| e.what.clone())
    }
}

/// The last events, and where the others are.
impl fmt::Display for Timeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let events = self.events();
        let from = events.list.len().saturating_sub(SHOWN);
        for event in &events.list[from..] {
            writeln!(f, "{event}")?;
        }
        write!(f, "all of it: {}", self.path.display())
    }
}

/// The test's name, and a number from its second VM on. Rust names a test's
/// thread for it, but for `--test-threads=1`, which runs them all in one.
fn name() -> String {
    static SEEN: Mutex<BTreeMap<String, u32>> = Mutex::new(BTreeMap::new());
    let thread = thread::current();
    let name = thread.name().unwrap_or("vm").replace("::", "-");
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let n = seen.entry(name.clone()).or_default();
    *n += 1;
    match *n {
        1 => name,
        n => format!("{name}-{n}"),
    }
}
