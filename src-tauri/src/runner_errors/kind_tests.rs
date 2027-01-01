use super::*;

fn sig(text: &str) -> String {
    on(text, Os::Linux)
}

fn on(text: &str, os: Os) -> String {
    Kind::of("a::b", "a/b.rs", &shortened(text), None, os).sig
}

fn class(text: &str, os: Os) -> Class {
    Kind::of("a::b", "a/b.rs", &shortened(text), None, os).class
}

/// The reference script wrote the first three columns; nothing here computed
/// them.
#[test]
fn the_census_lines_get_the_signature_and_the_class_the_script_gave_them() {
    let mut entries = BTreeSet::new();
    let mut lines = 0;
    for row in include_str!("testdata/census.tsv").lines().skip(1) {
        let columns: Vec<_> = row.splitn(7, '\t').collect();
        let [entry, class, about, _os, target, file, text] = columns[..] else {
            panic!("seven columns: {row}");
        };
        let kind = Kind::of(
            target,
            file,
            &shortened(text),
            About::parse(about),
            Os::Linux,
        );
        assert_eq!(kind.sig, entry, "{text}");
        let expected = if class == "outside" {
            Class::Outside
        } else {
            Class::Defect
        };
        assert_eq!(kind.class, expected, "{text}");
        entries.insert(kind.sig);
        lines += 1;
    }
    assert_eq!((lines, entries.len()), (71, 27));
}

/// One pair per rule, so that each rule removed alone makes one fail.
#[test]
fn what_differs_from_one_time_to_the_next_is_no_part_of_the_signature() {
    for (rule, one, two) in [
        (
            "id",
            "job 3b1f0c5e-aaaa-4000-8000-000000000001 failed",
            "job AB1f0c5e-0000-4bbb-8000-00000000000f failed",
        ),
        ("address", "at https://a.b/c?d=e", "at wss://x.y:12"),
        ("double quotes", r#"no "a" here"#, r#"no "b \" c" here"#),
        ("single quotes", "no 'a' here", "no 'b c' here"),
        ("path", "in /home/a/x.rs", "in /b/c/y.toml"),
        ("Windows path", r"in C:\a\b.rs", "in D:/c/d"),
        ("hex", "at commit 4e1f0f5", "at commit abcdef0123"),
        ("number", "after 7 tries", "after 12.5 tries"),
        (
            "length",
            &format!("{}a", "x".repeat(150)),
            &format!("{}b", "x".repeat(150)),
        ),
        ("later lines", "it broke\n  File x", "it broke\n  File y"),
        (
            "traceback",
            "Python: ValueError: bad\n  File x",
            "Python: ValueError: bad",
        ),
        (
            "secret",
            "Authorization: Bearer abcdefgh1 refused",
            "Authorization: Bearer ijklmnop2 refused",
        ),
    ] {
        assert_eq!(sig(one), sig(two), "{rule}");
    }
}

#[test]
fn different_problems_have_different_signatures() {
    for (one, two) in [
        ("failed: HTTP 401", "failed: HTTP 403"),
        ("Python: KeyError", "Python: ValueError"),
        ("could not read", "could not write"),
        ("can't do and won't do", "can't be and won't do"),
        ("add and/or remove", "add and/xor remove"),
        ("the word defaced", "the word effaced"),
        ("exit status: 1", "exit status: 2"),
        ("SqlState(42501)", "SqlState(42P01)"),
    ] {
        assert_ne!(sig(one), sig(two), "{one} / {two}");
    }
    let here = Kind::of("a::b", "a/b.rs", "x", None, Os::Linux).sig;
    assert_ne!(here, Kind::of("a::c", "a/b.rs", "x", None, Os::Linux).sig);
    assert_ne!(here, Kind::of("a::b", "a/c.rs", "x", None, Os::Linux).sig);
}

#[test]
fn one_failure_is_the_same_in_every_language_and_on_every_system() {
    let german = "connect: Es konnte keine Verbindung hergestellt werden, da der Zielcomputer die Verbindung verweigerte. (os error 10061)";
    let english = "connect: No connection could be made because the target machine actively refused it. (os error 10061)";
    let linux = "connect: Connection refused (os error 111)";
    let macos = "connect: Connection refused (os error 61)";
    assert_eq!(on(german, Os::Windows), on(english, Os::Windows));
    assert_eq!(on(english, Os::Windows), on(linux, Os::Linux));
    assert_eq!(on(linux, Os::Linux), on(macos, Os::Macos));
    assert_eq!(class(german, Os::Windows), Class::Outside);
}

#[test]
fn the_facts_are_read_from_the_words() {
    let read = |text: &str| Facts::read(text, Os::Linux);
    for (text, status) in [
        ("failed: HTTP 401", 401),
        ("HTTP/1.1 502 Bad Gateway", 502),
        ("status: Some(404)", 404),
        ("the server returned 503", 503),
        ("token refresh REJECTED (401 Unauthorized)", 401),
        ("submission failed (503)", 503),
    ] {
        let expected = Facts {
            http: Some(status),
            ..Facts::default()
        };
        assert_eq!(read(text), expected, "{text}");
    }
    assert_eq!(read("3 failed (450 passed)"), Facts::default());
    assert_eq!(read("Broken pipe (os error 32)").os_error, Some(32));
    assert_eq!(read("exit code: Some(-1)").exit, Some(-1));
    assert_eq!(read("SQLSTATE: 42P01").sqlstate.as_deref(), Some("42P01"));
    assert_eq!(read("KeyError: x").exception.as_deref(), Some("KeyError"));
    assert_eq!(read("MyVerySecretError: x").exception, None);
    let both = read("No such file or directory (os error 2)");
    assert_eq!(both.failures, BTreeSet::from([Failure::NoSuchFile]));
    assert_eq!(both.os_error, None);
}

#[test]
fn the_class_says_when_and_a_doubt_is_a_defect() {
    for text in [
        "HTTP 401",
        "HTTP 429",
        "HTTP 500",
        "operation timed out",
        "Failed to load: TypeError: Failed to fetch",
        "Failed to load: TypeError: Load failed",
        "write: No space left on device (os error 28)",
        "could not post\n\nCaused by:\n    0: Connection refused (os error 111)",
    ] {
        assert_eq!(class(text, Os::Linux), Class::Outside, "{text}");
    }
    for text in ["HTTP 400", "HTTP 404", "Permission denied", "nothing known"] {
        assert_eq!(class(text, Os::Linux), Class::Defect, "{text}");
    }
}

#[test]
fn an_error_another_check_has_posted_is_one_entry_per_file() {
    let own = |text: &str| Kind::of("a::b", "a/b.rs", text, Some(About::OwnFinding), Os::Linux);
    assert_eq!(own("worker one is dead").sig, own("HTTP 502").sig);
    assert_ne!(own("x").sig, Kind::more("a::b", "a/b.rs", None).sig);
    assert_eq!(About::parse("own_finding"), Some(About::OwnFinding));
    assert_eq!(About::parse("child"), Some(About::Child));
    assert_eq!(About::parse("something new"), None);
}

#[test]
fn a_secret_across_the_cut_leaves_no_part_behind() {
    // A signed token has no name in front of it: only the whole of it is known
    // as one.
    let token = ["eyJhbGciOiJIUzI1", "SECRETSECRET", "SECRETSECRET"].join(".");
    let text = format!("{} {token}", "x".repeat(TEXT_MAX - 25));
    let short = shortened(&text);
    assert!(!short.contains("eyJ"), "{short}");
    assert!(short.chars().count() <= TEXT_MAX);
    // cut between characters, not inside one
    assert_eq!(
        shortened(&"ä".repeat(TEXT_MAX + 5)).chars().count(),
        TEXT_MAX
    );
}

#[test]
fn a_source_path_is_the_same_on_every_computer() {
    for (raw, path) in [
        ("src-tauri/src/fleet.rs", "src-tauri/src/fleet.rs"),
        (r"src-tauri\src\fleet.rs", "src-tauri/src/fleet.rs"),
        (
            "/home/me/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-util-0.7.1/src/sync/a.rs",
            "tokio-util/src/sync/a.rs",
        ),
        (
            r"C:\Users\me\.cargo\registry\src\index.crates.io-1\tao-0.30.0-rc.1\src\b.rs",
            "tao/src/b.rs",
        ),
        ("/rustc/abc/library/core/src/option.rs", "library/core/src/option.rs"),
        (r"D:\a\b\c\d\e.rs", "b/c/d/e.rs"),
        ("/home/me/lib/src/x.rs", "lib/src/x.rs"),
        ("/Users/me/x.rs", "x.rs"),
        (r"C:\Users\me\a\b\c\d\e.rs", "b/c/d/e.rs"),
    ] {
        assert_eq!(source_path(raw), path);
    }
}
