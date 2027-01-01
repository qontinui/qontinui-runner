//! Which error is this? The same signature for the same error on every
//! computer, and the class that says when it is reported.
//!
//! `census.py` in qontinui-dev-notes
//! (`investigation-results/2026-12-30-runner-error-census/`) is the reference
//! for these rules. It was written first, and `testdata/census.tsv` holds what
//! it made of 71 real lines; a change here that moves a signature has to raise
//! [`VERSION`].

use std::borrow::Cow;
use std::collections::BTreeSet;

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::session::redact::redact_secrets;

/// Goes into every signature.
const VERSION: &str = "v1";
/// Longest text that is searched for secrets, in characters.
pub const READ_MAX: usize = 16_000;
/// Longest text that is kept, in characters.
pub const TEXT_MAX: usize = 2_000;
/// How much of the replaced text goes into the signature, in characters.
const SIGNED_MAX: usize = 150;
/// Stands in place of the text of a file's common entry.
const MORE: &str = "more";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// Reported at once.
    Defect,
    /// The network, a sign-in, a full disk: reported once it was seen on three
    /// days.
    Outside,
}

/// What an `error!` call says about itself with the field `error_of`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum About {
    /// The failure of something the runner ran for the user.
    Child,
    /// Another check has posted a finding about it.
    OwnFinding,
}

impl About {
    /// An unknown mark counts as none: it must not silence an error.
    pub fn parse(mark: &str) -> Option<Self> {
        match mark {
            "child" => Some(Self::Child),
            "own_finding" => Some(Self::OwnFinding),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    pub const HERE: Self = if cfg!(target_os = "windows") {
        Self::Windows
    } else if cfg!(target_os = "macos") {
        Self::Macos
    } else {
        Self::Linux
    };

    /// The same failure has another number on each system.
    fn failure(self, number: i32) -> Option<Failure> {
        use Failure::*;
        Some(match (self, number) {
            (_, 2) | (Self::Windows, 3) => NoSuchFile,
            (Self::Linux | Self::Macos, 13) | (Self::Windows, 5) => PermissionDenied,
            (Self::Linux | Self::Macos, 28) | (Self::Windows, 39 | 112) => NoSpaceLeft,
            (Self::Linux, 101 | 113) | (Self::Macos, 51 | 65) | (Self::Windows, 10051 | 10065) => {
                Unreachable
            }
            (Self::Linux, 104) | (Self::Macos, 54) | (Self::Windows, 10054) => ConnectionReset,
            (Self::Linux, 110) | (Self::Macos, 60) | (Self::Windows, 10060) => TimedOut,
            (Self::Linux, 111) | (Self::Macos, 61) | (Self::Windows, 10061) => ConnectionRefused,
            (Self::Windows, 11001) => NameNotResolved,
            _ => return None,
        })
    }
}

/// The named failures. In alphabetical order: it is the order in a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    AllocationFailed,
    Certificate,
    ChannelClosed,
    ConnectionRefused,
    ConnectionReset,
    MissingField,
    NameNotResolved,
    NoSpaceLeft,
    NoSuchFile,
    PermissionDenied,
    RequestNotSent,
    TimedOut,
    Unreachable,
}

/// Name in a signature, and the phrases (lower case) that say it.
const FAILURES: &[(Failure, &str, &[&str])] = &[
    (
        Failure::AllocationFailed,
        "allocation_failed",
        &["memory allocation of"],
    ),
    (Failure::Certificate, "certificate", &["certificate"]),
    (
        Failure::ChannelClosed,
        "channel_closed",
        &["channel closed"],
    ),
    (
        Failure::ConnectionRefused,
        "connection_refused",
        &["connection refused"],
    ),
    (
        Failure::ConnectionReset,
        "connection_reset",
        &[
            "connection reset",
            "connection closed before message completed",
        ],
    ),
    (Failure::MissingField, "missing_field", &["missing field"]),
    (
        Failure::NameNotResolved,
        "name_not_resolved",
        &[
            "dns error",
            "failed to lookup address",
            "name or service not known",
        ],
    ),
    (
        Failure::NoSpaceLeft,
        "no_space_left",
        &["no space left", "not enough space on the disk", "low disk"],
    ),
    (Failure::NoSuchFile, "no_such_file", &["no such file"]),
    (
        Failure::PermissionDenied,
        "permission_denied",
        &["permission denied"],
    ),
    // reqwest, Chromium, WebKit
    (
        Failure::RequestNotSent,
        "request_not_sent",
        &[
            "error sending request",
            "typeerror: failed to fetch",
            "typeerror: load failed",
        ],
    ),
    (
        Failure::TimedOut,
        "timed_out",
        &["timed out", "deadline has elapsed"],
    ),
    (
        Failure::Unreachable,
        "unreachable",
        &["network is unreachable", "no route to host", "host is down"],
    ),
];

impl Failure {
    fn is_outside(self) -> bool {
        matches!(
            self,
            Self::Certificate
                | Self::ConnectionRefused
                | Self::ConnectionReset
                | Self::NameNotResolved
                | Self::NoSpaceLeft
                | Self::RequestNotSent
                | Self::TimedOut
                | Self::Unreachable
        )
    }

    fn name(self) -> &'static str {
        FAILURES
            .iter()
            .find(|(failure, ..)| *failure == self)
            .map_or("", |(_, name, _)| name)
    }
}

/// Python 3.13's built-in exceptions, then JavaScript's. A class of anybody's
/// own is not a fact: its name could say anything.
const EXCEPTIONS: &[&str] = &[
    "ArithmeticError",
    "AssertionError",
    "AttributeError",
    "BaseException",
    "BaseExceptionGroup",
    "BlockingIOError",
    "BrokenPipeError",
    "BufferError",
    "ChildProcessError",
    "ConnectionAbortedError",
    "ConnectionError",
    "ConnectionRefusedError",
    "ConnectionResetError",
    "EOFError",
    "EnvironmentError",
    "Exception",
    "ExceptionGroup",
    "FileExistsError",
    "FileNotFoundError",
    "FloatingPointError",
    "GeneratorExit",
    "IOError",
    "ImportError",
    "IndentationError",
    "IndexError",
    "InterruptedError",
    "IsADirectoryError",
    "KeyError",
    "KeyboardInterrupt",
    "LookupError",
    "MemoryError",
    "ModuleNotFoundError",
    "NameError",
    "NotADirectoryError",
    "NotImplementedError",
    "OSError",
    "OverflowError",
    "PermissionError",
    "ProcessLookupError",
    "PythonFinalizationError",
    "RecursionError",
    "ReferenceError",
    "RuntimeError",
    "StopAsyncIteration",
    "StopIteration",
    "SyntaxError",
    "SystemError",
    "SystemExit",
    "TabError",
    "TimeoutError",
    "TypeError",
    "UnboundLocalError",
    "UnicodeDecodeError",
    "UnicodeEncodeError",
    "UnicodeError",
    "UnicodeTranslateError",
    "ValueError",
    "ZeroDivisionError",
    "AggregateError",
    "DOMException",
    "EvalError",
    "InternalError",
    "RangeError",
    "URIError",
];

/// What is known about an error without its words. Of each kind the first one
/// in the text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<u16>,
    /// A number that has no name in [`Failure`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlstate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
    /// Of a Windows exception that ended the process, `0xc0000005`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception_code: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        deserialize_with = "known_ones"
    )]
    pub failures: BTreeSet<Failure>,
}

/// Without those that only another version has a name for.
fn known_ones<'de, D: Deserializer<'de>>(from: D) -> Result<BTreeSet<Failure>, D::Error> {
    let all = Vec::<Value>::deserialize(from)?;
    let known = all
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok());
    Ok(known.collect())
}

fn literal(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is a valid literal")
}

static HTTP: Lazy<Regex> = Lazy::new(|| {
    literal(concat!(
        r"(?i)(?:\bHTTP(?:/\d(?:\.\d)?)?\s+|\bstatus(?:\s*code)?\s*[:=]?\s*(?:Some\()?|\breturned\s+|->\s*)([1-5]\d\d)\b",
        // "error (401 Unauthorized)", but not "3 failed (450 passed)"
        r"|\b(?:failed|rejected|refused|error)\s*\(([45]\d\d)(?:\)|\s(?-i:[A-Z]))",
    ))
});
static OS_ERROR: Lazy<Regex> = Lazy::new(|| literal(r"\bos error (\d+)\b"));
static SQLSTATE: Lazy<Regex> =
    Lazy::new(|| literal(r"\bSqlState\((?:E)?([0-9A-Z]{5})\)|\bSQLSTATE[:\s]+([0-9A-Z]{5})\b"));
static EXIT: Lazy<Regex> = Lazy::new(|| literal(r"\bexit (?:code|status):?\s*(?:Some\()?(-?\d+)"));
static EXCEPTION: Lazy<Regex> = Lazy::new(|| {
    literal(r"\b([A-Z][A-Za-z]+(?:Error|Exception|Interrupt|Exit|Iteration|Group))\b")
});

/// The first group that took part in the first match.
fn found<'t>(pattern: &Regex, text: &'t str) -> Option<&'t str> {
    let groups = pattern.captures(text)?;
    groups.iter().skip(1).flatten().next().map(|m| m.as_str())
}

impl Facts {
    pub fn read(text: &str, os: Os) -> Self {
        let low = text.to_lowercase();
        let mut failures: BTreeSet<Failure> = FAILURES
            .iter()
            .filter(|(.., phrases)| phrases.iter().any(|phrase| low.contains(phrase)))
            .map(|(failure, ..)| *failure)
            .collect();
        let mut os_error = found(&OS_ERROR, text).and_then(|n| n.parse().ok());
        if let Some(failure) = os_error.and_then(|number| os.failure(number)) {
            failures.insert(failure);
            os_error = None;
        }
        Self {
            http: found(&HTTP, text).and_then(|n| n.parse().ok()),
            os_error,
            sqlstate: found(&SQLSTATE, text).map(str::to_owned),
            exit: found(&EXIT, text).and_then(|n| n.parse().ok()),
            exception: found(&EXCEPTION, text)
                .filter(|name| EXCEPTIONS.contains(name))
                .map(str::to_owned),
            exception_code: None,
            failures,
        }
    }

    /// No rule fits: a defect. A wrong class may delay a report, never prevent
    /// one.
    pub fn class(&self) -> Class {
        let refused = self
            .http
            .is_some_and(|s| matches!(s, 401 | 403 | 407 | 408 | 429 | 500..=599));
        if refused || self.failures.iter().any(|f| f.is_outside()) {
            Class::Outside
        } else {
            Class::Defect
        }
    }

    /// As it goes into the signature: the names in alphabetical order.
    fn signed(&self) -> String {
        let failures: Vec<_> = self.failures.iter().map(|f| f.name()).collect();
        let number = |n: Option<i64>| n.map(|n| n.to_string());
        [
            ("exception", self.exception.clone()),
            ("exception_code", self.exception_code.clone()),
            ("exit", number(self.exit)),
            (
                "failure",
                (!failures.is_empty()).then(|| failures.join("+")),
            ),
            ("http", number(self.http.map(i64::from))),
            ("os_error", number(self.os_error.map(i64::from))),
            ("sqlstate", self.sqlstate.clone()),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some(format!("{name}={}", value?)))
        .collect::<Vec<_>>()
        .join(";")
    }
}

/// `text` without secrets, at most [`TEXT_MAX`] characters. The secrets go
/// first: one that was cut in two would no longer be recognised.
pub fn shortened(text: &str) -> String {
    let clean = redact_secrets(cut(text, READ_MAX).as_bytes());
    cut(&String::from_utf8_lossy(&clean), TEXT_MAX).to_owned()
}

fn cut(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((end, _)) => text.get(..end).unwrap_or(text),
        None => text,
    }
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or_default()
}

// ------------------------------------------------ the parts that differ from one time to the next

static UUID: Lazy<Regex> = Lazy::new(|| {
    literal(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b")
});
static URL: Lazy<Regex> =
    Lazy::new(|| literal(r#"\b(?:https?|wss?|postgres(?:ql)?)://[^\s"'<>)\]]+"#));
/// The system's own sentence, which is in the system's language.
static OS_SENTENCE: Lazy<Regex> = Lazy::new(|| literal(r#"[^:;—"(]*\(os error \d+\)"#));
static DOUBLE_QUOTED: Lazy<Regex> = Lazy::new(|| literal(r#""(?:[^"\\]|\\.)*""#));
static SINGLE_QUOTED: Lazy<Regex> = Lazy::new(|| literal(r"'[^']*'"));
static WINDOWS_PATH: Lazy<Regex> = Lazy::new(|| literal(r#"\b[A-Za-z]:[\\/][^\s"'<>)\]]+"#));
static PATH: Lazy<Regex> = Lazy::new(|| literal(r"(?:~|/)(?:[\w.@+\-]+/)*[\w.@+\-]+/?"));
static HEX: Lazy<Regex> = Lazy::new(|| literal(r"\b[0-9a-f]{7,}\b"));
static NUMBER: Lazy<Regex> = Lazy::new(|| literal(r"\d+(?:\.\d+)?"));

/// Replace every match that `counts`, given the character before it, the match
/// and the character after it. This stands in for the look-around the `regex`
/// crate does not have.
fn replace_if(
    text: &str,
    pattern: &Regex,
    mark: &str,
    counts: impl Fn(Option<char>, &str, Option<char>) -> bool,
) -> String {
    let (mut out, mut copied, mut from) = (String::with_capacity(text.len()), 0, 0);
    while let Some(m) = pattern.find_at(text, from) {
        let (before, after) = (
            text.get(..m.start()).unwrap_or_default(),
            text.get(m.end()..).unwrap_or_default(),
        );
        if counts(before.chars().next_back(), m.as_str(), after.chars().next()) {
            out.push_str(text.get(copied..m.start()).unwrap_or_default());
            out.push_str(mark);
            copied = m.end();
            from = m.end();
        } else {
            from = m.start() + m.as_str().chars().next().map_or(1, char::len_utf8);
        }
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

fn is_letter(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphabetic())
}

/// The first line with its variable parts replaced, as it is signed.
fn signed_text(text: &str) -> String {
    let mut line = Cow::Borrowed(first_line(text));
    for (pattern, mark) in [
        (&UUID, "<uuid>"),
        (&URL, "<url>"),
        (&OS_SENTENCE, "<os>"),
        (&DOUBLE_QUOTED, "<q>"),
    ] {
        line = Cow::Owned(pattern.replace_all(&line, mark).into_owned());
    }
    // `can't` is no quotation mark
    let line = replace_if(&line, &SINGLE_QUOTED, "<q>", |before, _, after| {
        !is_letter(before) && !is_letter(after)
    });
    let line = WINDOWS_PATH.replace_all(&line, "<path>");
    // `and/or` and `<n>/<n>` are no paths
    let line = replace_if(&line, &PATH, "<path>", |before, _, _| {
        !before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '<')
    });
    // a plain number and a plain word are no hex string
    let line = replace_if(&line, &HEX, "<hex>", |_, hex, _| {
        hex.bytes().any(|b| b.is_ascii_digit()) && hex.bytes().any(|b| b.is_ascii_lowercase())
    });
    let line = NUMBER.replace_all(&line, "<n>");
    cut(&line, SIGNED_MAX).to_owned()
}

/// A source path that is the same on every computer.
pub fn source_path(raw: &str) -> String {
    static REGISTRY: Lazy<Regex> =
        Lazy::new(|| literal(r"/registry/src/[^/]+/(.+?)-\d+\.\d+\.\d+[^/]*/(.+)$"));
    static HOME: Lazy<Regex> = Lazy::new(|| literal(r"^(?:[A-Za-z]:)?/(?:home|Users)/[^/]+/"));
    let path = raw.replace('\\', "/");
    if let Some(parts) = REGISTRY.captures(&path) {
        return format!("{}/{}", &parts[1], &parts[2]);
    }
    let drive = path.as_bytes().get(1) == Some(&b':');
    if !path.starts_with('/') && !drive {
        return path;
    }
    // whose home it is says who built it
    let path = HOME.replace(&path, "");
    let parts: Vec<_> = path.split('/').collect();
    parts
        .get(parts.len().saturating_sub(4)..)
        .unwrap_or_default()
        .join("/")
}

/// What an error is, apart from when and how often it was seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kind {
    pub sig: String,
    pub class: Class,
    pub facts: Facts,
}

impl Kind {
    /// `file` as [`source_path`] writes it, `text` as [`shortened`] does.
    pub fn of(target: &str, file: &str, text: &str, about: Option<About>, os: Os) -> Self {
        // For the class the later lines count too: an error chain names its
        // cause there.
        let class = Facts::read(text, os).class();
        let facts = Facts::read(first_line(text), os);
        let sig = if about == Some(About::OwnFinding) {
            signature(target, file, "", &Facts::default())
        } else {
            signature(target, file, &signed_text(text), &facts)
        };
        Self { sig, class, facts }
    }

    /// A crash that left no panic: it has facts and no words.
    pub fn crash(facts: Facts) -> Self {
        Self {
            sig: signature("crash", "", "", &facts),
            class: Class::Defect,
            facts,
        }
    }

    /// The entry for all further errors of a file. What is relayed has its own,
    /// so that it cannot hide an error of the runner.
    pub fn more(target: &str, file: &str, about: Option<About>) -> Self {
        let text = match about {
            None => MORE,
            Some(About::Child) => "more of a child",
            Some(About::OwnFinding) => "more with a finding",
        };
        Self {
            sig: signature(target, file, text, &Facts::default()),
            class: Class::Defect,
            facts: Facts::default(),
        }
    }
}

fn signature(target: &str, file: &str, text: &str, facts: &Facts) -> String {
    let signed = [VERSION, target, file, text, &facts.signed()].join("\n");
    let digest = hex::encode(Sha256::digest(signed.as_bytes()));
    cut(&digest, 16).to_owned()
}

#[cfg(test)]
#[path = "kind_tests.rs"]
mod tests;
