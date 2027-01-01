//! From an `error!` call to the list.
//!
//! [`CaptureLayer`] runs on the thread that logs: it puts the event into a
//! queue and never waits. [`Recorder`] empties the queue on a thread of its own
//! and keeps the file.

use std::fs::{File, TryLockError};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fmt, mem};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_log::NormalizeEvent;
use tracing_subscriber::fmt::format::{DefaultVisitor, Writer};
use tracing_subscriber::layer::{Context, Layer};
use uuid::Uuid;

use super::crash::Ended;
use super::kind::{shortened, source_path, About, Kind, Os, READ_MAX};
use super::ledger::{Build, Ledger, Sendable, Sighting, Source};
use crate::egress::{self, EgressVerdict, Flow, LevelSource};

const QUEUE: usize = 1_000;
/// Lines of one `error!` call that are taken in per second.
const PER_SECOND: u32 = 50;
/// Counters are written at most this often; a new error at once.
const SAVE_EVERY: Duration = Duration::seconds(30);
/// Our own warnings and errors would feed the queue that raised them.
const OWN_MODULES: &str = concat!(env!("CARGO_CRATE_NAME"), "::runner_errors");

// ------------------------------------------------------------- the logging side

/// An ERROR event as it was logged.
#[derive(Debug)]
pub struct Logged {
    at: DateTime<Utc>,
    target: String,
    file: String,
    line: Option<u32>,
    fields: Fields,
}

/// The fields of an event, with those taken out that speak to this module.
#[derive(Debug, Default)]
struct Fields {
    text: String,
    about: Option<About>,
    /// Of the panic hook's event: the panic's own place and message.
    panic_file: Option<String>,
    panic_line: Option<u32>,
    panic_message: Option<String>,
    /// The name of the crash file the hook wrote.
    panic_dump: Option<String>,
}

/// Where the layer puts events. One per process, but for tests.
#[derive(Debug)]
pub struct Inbox {
    send: SyncSender<Logged>,
    pub(super) lost: AtomicU32,
    /// Per call the second it logged in last and how often, in one number. Two
    /// calls can share a place; then they share the limit.
    calls: [AtomicU64; 512],
}

impl Inbox {
    pub fn new() -> (Arc<Self>, Receiver<Logged>) {
        let (send, receive) = sync_channel(QUEUE);
        let inbox = Self {
            send,
            lost: AtomicU32::new(0),
            calls: [const { AtomicU64::new(0) }; 512],
        };
        (Arc::new(inbox), receive)
    }

    fn put(&self, logged: Logged) {
        if !self.is_within_limit(&logged) || self.send.try_send(logged).is_err() {
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn is_within_limit(&self, logged: &Logged) -> bool {
        let mut call = DefaultHasher::new();
        (&logged.target, &logged.file, logged.line).hash(&mut call);
        let second = u64::try_from(logged.at.timestamp()).unwrap_or_default() << 32;
        let place = usize::try_from(call.finish() % 512).unwrap_or_default();
        let Some(place) = self.calls.get(place) else {
            return true;
        };
        let count = |seen: u64| {
            if seen >> 32 == second >> 32 {
                seen + 1
            } else {
                second + 1
            }
        };
        let before = place
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |seen| {
                Some(count(seen))
            })
            .unwrap_or_default();
        count(before) - second <= u64::from(PER_SECOND)
    }
}

/// Gives every ERROR event to the list. It has no filter of its own and no
/// level hint, so that no other layer gets less because of it.
pub struct CaptureLayer(Arc<Inbox>);

impl CaptureLayer {
    pub fn new(inbox: Arc<Inbox>) -> Self {
        Self(inbox)
    }
}

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        // An event of the `log` crate says its place in fields.
        let normalized = event.normalized_metadata();
        let meta = normalized.as_ref().unwrap_or_else(|| event.metadata());
        if *meta.level() != Level::ERROR || meta.target().starts_with(OWN_MODULES) {
            return;
        }
        self.0.put(Logged {
            at: Utc::now(),
            target: meta.target().to_owned(),
            file: meta.file().unwrap_or_default().to_owned(),
            line: meta.line(),
            fields: Fields::read(event),
        });
    }
}

impl Fields {
    /// The text is what the log file shows after the module's name.
    fn read(event: &Event<'_>) -> Self {
        let mut text = Capped::default();
        let mut reader = Reader {
            text: DefaultVisitor::new(Writer::new(&mut text), true),
            fields: Self::default(),
        };
        event.record(&mut reader);
        let mut fields = mem::take(&mut reader.fields);
        drop(reader);
        fields.text = text.text;
        fields
    }
}

/// Ends quietly after [`READ_MAX`] characters.
#[derive(Default)]
struct Capped {
    text: String,
    chars: usize,
}

impl fmt::Write for Capped {
    fn write_str(&mut self, more: &str) -> fmt::Result {
        for c in more.chars().take(READ_MAX - self.chars) {
            self.text.push(c);
            self.chars += 1;
        }
        Ok(())
    }
}

struct Reader<'a> {
    text: DefaultVisitor<'a>,
    fields: Fields,
}

impl Reader<'_> {
    /// Is it one of the fields that are for this module?
    fn takes(&mut self, field: &Field, value: &dyn fmt::Display) -> bool {
        let fields = &mut self.fields;
        match field.name() {
            "error_of" => fields.about = About::parse(&value.to_string()),
            "panic_file" => fields.panic_file = Some(value.to_string()),
            "panic_line" => fields.panic_line = value.to_string().parse().ok(),
            "panic_message" => fields.panic_message = Some(value.to_string()),
            "panic_dump" => fields.panic_dump = Some(value.to_string()),
            _ => return false,
        }
        true
    }
}

impl Visit for Reader<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        if !self.takes(field, &value) {
            self.text.record_str(field, value);
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.text.record_error(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if !self.takes(field, &format_args!("{value:?}")) {
            self.text.record_debug(field, value);
        }
    }
}

// ----------------------------------------------------------- the recording side

/// May a report say what this build met?
pub(super) fn sendable(build: &Build) -> Sendable {
    may_be_sent(build.clean, telemetry())
}

fn may_be_sent(clean: bool, telemetry: Option<bool>) -> Sendable {
    match telemetry {
        _ if !clean => Sendable::Never,
        Some(true) => Sendable::Yes,
        Some(false) => Sendable::Never,
        None => Sendable::NotYetKnown,
    }
}

/// The organisation that receives the reports, once the sender knows it.
static RECEIVER: Mutex<Option<Uuid>> = Mutex::new(None);

pub(super) fn reports_go_to(owner: Uuid) {
    *RECEIVER.lock().unwrap_or_else(PoisonError::into_inner) = Some(owner);
}

/// What the Telemetry switches say, of this computer and of the organisation
/// that receives the reports; `None` before they were ever read.
fn telemetry() -> Option<bool> {
    let receiver = *RECEIVER.lock().unwrap_or_else(PoisonError::into_inner);
    let there = receiver.map(|owner| egress::permit_for(Flow::Telemetry, Some(owner)));
    both(egress::permit(Flow::Telemetry), there)
}

fn both(here: EgressVerdict, there: Option<EgressVerdict>) -> Option<bool> {
    let mut all = Some(true);
    for verdict in [Some(here), there].into_iter().flatten() {
        if verdict.source == LevelSource::Unknown {
            all = None;
        } else if !verdict.allowed {
            return Some(false);
        }
    }
    all
}

impl Logged {
    fn into_sighting(self, build: &Build) -> (Sighting, Option<String>) {
        let Fields {
            text,
            about,
            panic_file,
            panic_line,
            panic_message,
            panic_dump,
        } = self.fields;
        let sighting = match panic_file {
            Some(file) => panic(
                &file,
                panic_line,
                &panic_message.unwrap_or_default(),
                self.at,
                build.clone(),
                sendable(build),
            ),
            None => {
                let file = source_path(&self.file);
                let text = shortened(&text);
                Sighting {
                    source: Source::Log,
                    kind: Kind::of(&self.target, &file, &text, about, Os::HERE),
                    target: self.target,
                    file,
                    line: self.line,
                    frames: Vec::new(),
                    text,
                    about,
                    build: build.clone(),
                    at: self.at,
                    sendable: sendable(build),
                }
            }
        };
        (sighting, panic_dump)
    }
}

/// A panic is its own place and message, whether its event or its crash file
/// tells of it.
pub fn panic(
    file: &str,
    line: Option<u32>,
    message: &str,
    at: DateTime<Utc>,
    build: Build,
    sendable: Sendable,
) -> Sighting {
    let (target, file, text) = ("panic", source_path(file), shortened(message));
    Sighting {
        source: Source::Panic,
        kind: Kind::of(target, &file, &text, None, Os::HERE),
        target: target.to_owned(),
        file,
        line,
        frames: Vec::new(),
        text,
        about: None,
        build,
        at,
        sendable,
    }
}

/// Why this process does not keep the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trouble {
    /// Another process of this instance does.
    OtherProcess,
    /// The file could not be locked, read or written.
    Failed(String),
}

/// Empties the queue into the list and keeps the list's file.
///
/// One process per instance owns `runner-errors.json` and holds a lock as long
/// as it runs. Another one, such as the successor of an upgrade that gives up
/// while the old runner still lives, writes what it saw into a file of its own,
/// and the owner takes that in.
#[derive(Debug)]
pub struct Recorder {
    pub(super) inbox: Arc<Inbox>,
    receive: Receiver<Logged>,
    pub(super) build: Build,
    path: PathBuf,
    crash_dir: PathBuf,
    lock: Option<File>,
    /// The list is the one of the file, and this process writes it.
    loaded: bool,
    trouble: Option<Trouble>,
    pub(super) list: Ledger,
    /// How the run before ended, until the list is there to take it.
    pub ended: Option<Ended>,
    pub(super) changed: bool,
    /// Not only counts: it is written at the next tick.
    pub(super) urgent: bool,
    saved_at: Option<DateTime<Utc>>,
    /// Parts that are in the list, and go when that is written.
    taken: Vec<PathBuf>,
    /// Said once until a write succeeds again.
    save_failed: Option<String>,
}

impl Recorder {
    pub fn new(
        inbox: Arc<Inbox>,
        receive: Receiver<Logged>,
        build: Build,
        dir: &Path,
        crash_dir: PathBuf,
    ) -> Self {
        Self {
            inbox,
            receive,
            build,
            path: dir.join("runner-errors.json"),
            crash_dir,
            lock: None,
            loaded: false,
            trouble: None,
            list: Ledger::new(Utc::now()),
            taken: Vec::new(),
            ended: None,
            changed: false,
            urgent: false,
            saved_at: None,
            save_failed: None,
        }
    }

    pub fn list(&self) -> &Ledger {
        &self.list
    }

    /// The list, when this process keeps it.
    pub fn own_list(&self) -> Option<&Ledger> {
        self.loaded.then_some(&self.list)
    }

    /// `None`: all is well, or nothing was tried yet.
    pub fn trouble(&self) -> Option<Trouble> {
        let unsaved = self.save_failed.clone().map(Trouble::Failed);
        unsaved.or_else(|| self.trouble.clone())
    }

    /// Change the list; it is written at the next tick. `None`: this process
    /// does not keep it, see [`Recorder::trouble`].
    pub fn change<T>(&mut self, f: impl FnOnce(&mut Ledger) -> T) -> Option<T> {
        self.own_list()?;
        self.changed = true;
        self.urgent = true;
        Some(f(&mut self.list))
    }

    /// Take in what was logged, and write the file: a new error at once, counts
    /// every [`SAVE_EVERY`], or when `write_now`.
    pub fn tick(&mut self, now: DateTime<Utc>, write_now: bool) {
        let first_look = self.open(now);
        let mut new = mem::take(&mut self.urgent);
        if self.loaded {
            new |= self.take_in_parts(first_look.is_some(), now);
        }

        // At most a queue's worth, so that a flood cannot keep us from writing.
        for _ in 0..QUEUE {
            let Ok(logged) = self.receive.try_recv() else {
                break;
            };
            let (sighting, dump) = logged.into_sighting(&self.build);
            self.list.crash_files.extend(dump);
            new |= self.list.see(sighting, now).1;
            self.changed = true;
        }
        // After the queue: a panic in it has named the crash file it wrote.
        if let Some(first) = first_look {
            self.changed |= super::crash::import(&mut self.list, &self.crash_dir, first, now);
        }
        if self.loaded {
            if let Some(end) = self.ended.take() {
                super::crash::ended(&mut self.list, end, now);
                new = true;
            }
        }
        let lost = self.inbox.lost.swap(0, Ordering::Relaxed);
        if lost > 0 {
            self.list.lose(lost, now);
            self.changed = true;
        }
        if let Some(allowed) = telemetry() {
            new |= self.list.telemetry_is(allowed, now);
        }

        let old = self
            .saved_at
            .is_none_or(|at| (now - at).abs() >= SAVE_EVERY);
        if new || (self.changed && (old || write_now)) {
            self.save(now);
        }
    }

    /// Read the list, unless that is done or another process keeps it. When it
    /// was read just now: was there none before?
    fn open(&mut self, now: DateTime<Utc>) -> Option<bool> {
        if self.loaded {
            return None;
        }
        match self.lock_and_load(now) {
            Ok(list) => {
                let first = list.crash_files.is_empty() && list.entries().is_empty();
                // The copy is made: without them in the file, no start makes another.
                self.urgent |= list.left_out.is_some_and(|left_out| left_out.at == now);
                let ours = mem::replace(&mut self.list, list);
                self.list.adopt(ours);
                self.loaded = true;
                self.trouble = None;
                Some(first)
            }
            Err(trouble) => {
                let trouble = Some(trouble);
                if self.trouble != trouble {
                    let path = self.path.display();
                    tracing::warn!("runner_errors: {path} is not kept here: {trouble:?}");
                    self.trouble = trouble;
                }
                None
            }
        }
    }

    fn lock_and_load(&mut self, now: DateTime<Utc>) -> Result<Ledger, Trouble> {
        let failed = |e: std::io::Error| Trouble::Failed(e.to_string());
        if self.lock.is_none() {
            let path = self.path.with_extension("lock");
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(failed)?;
            }
            let file = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(failed)?;
            file.try_lock().map_err(|e| match e {
                TryLockError::WouldBlock => Trouble::OtherProcess,
                TryLockError::Error(e) => failed(e),
            })?;
            self.lock = Some(file);
        }
        Ledger::load(&self.path, now).map_err(failed)
    }

    fn save(&mut self, now: DateTime<Utc>) {
        let result = if self.loaded {
            self.list.save(&self.path)
        } else if self.list.is_empty() {
            Ok(())
        } else {
            let part = format!("runner-errors.{}.json", std::process::id());
            let part = self.path.with_file_name(part);
            // What nobody has taken in yet goes along: one file per process.
            self.take_part(&part, now);
            let result = self.list.save(&part);
            if result.is_ok() {
                self.list = Ledger::new(now);
            }
            result
        };
        self.saved_at = Some(now);
        self.changed = result.is_err();
        match result {
            Ok(()) => {
                self.save_failed = None;
                for taken in self.taken.drain(..) {
                    if let Err(e) = std::fs::remove_file(&taken) {
                        let taken = taken.display();
                        tracing::warn!("runner_errors: {taken} is counted again at a start: {e}");
                    }
                }
            }
            Err(e) => {
                if self.save_failed.is_none() {
                    let path = self.path.display();
                    tracing::warn!("runner_errors: {path} could not be written: {e}");
                }
                self.save_failed = Some(e.to_string());
            }
        }
    }

    /// Add what other processes of this instance wrote, and at the `first` look
    /// what was taken and never written down. Whether there was any.
    fn take_in_parts(&mut self, first: bool, now: DateTime<Utc>) -> bool {
        let Some(files) = self.path.parent().and_then(|dir| dir.read_dir().ok()) else {
            return false;
        };
        let mut any = false;
        // All names first: taking a part adds one.
        let files: Vec<_> = files.flatten().collect();
        for file in files {
            let name = file.file_name();
            let ending = name
                .to_str()
                .and_then(|n| n.strip_prefix("runner-errors.")?.rsplit_once('.'));
            any |= match ending {
                Some((_, "json")) => self.take_part(&file.path(), now),
                Some((_, "taken")) if first => self.take_part(&file.path(), now),
                _ => false,
            };
        }
        any
    }

    /// Add a part. First it gets a name nobody else uses, so that nobody else
    /// takes it too.
    fn take_part(&mut self, path: &Path, now: DateTime<Utc>) -> bool {
        let name = format!("runner-errors.{}.taken", Uuid::new_v4().simple());
        let taken = path.with_file_name(name);
        if std::fs::rename(path, &taken).is_err() {
            return false;
        }
        let bytes = std::fs::read(&taken).map_err(|e| e.to_string());
        let (part, trouble) = match bytes.and_then(|bytes| Ledger::parse(&bytes)) {
            Ok((part, 0)) => (Some(part), None),
            Ok((mut part, unread)) => {
                part.leave_out(unread, now);
                (
                    Some(part),
                    Some(format!("{unread} entries are unknown here")),
                )
            }
            Err(reason) => (None, Some(reason)),
        };
        if let Some(trouble) = trouble {
            let aside = taken.with_extension("unreadable");
            let _ = std::fs::rename(&taken, &aside);
            let aside = aside.display();
            tracing::warn!("runner_errors: {aside} could not be read whole ({trouble})");
        } else {
            self.taken.push(taken);
        }
        let any = part.is_some();
        if let Some(part) = part {
            self.list.adopt(part);
        }
        any
    }
}

/// For the tests of other modules: the mark of the one error `log` logs.
#[cfg(test)]
pub fn logged_mark(log: impl FnOnce()) -> Option<About> {
    use tracing_subscriber::layer::SubscriberExt;
    let (inbox, receive) = Inbox::new();
    let subscriber = tracing_subscriber::Registry::default().with(CaptureLayer::new(inbox));
    tracing::subscriber::with_default(subscriber, log);
    receive
        .try_recv()
        .expect("an error was logged")
        .fields
        .about
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
