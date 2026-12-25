//! The residue rule against real git fixtures. The shapes are the ones
//! qontinui-claude-config `scripts/session-closeable-test.sh` asserts, and the
//! verdicts are the same: the first-occurrence shape and the clone-factory
//! shape close (with residue counted), an edited stamped copy — even one an
//! exclude hides — does not, a session-authored command does not, and a helper
//! whose source no local checkout holds is UNKNOWN.

use super::*;
use crate::provenance::{command_canonical, skill_canonical, with_provenance};

fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com");
    let out = crate::process_helpers::output_with_timeout(cmd, Duration::from_secs(60))
        .expect("git runs within 60 s");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    // `--template=` keeps the box's `init.templateDir` out: a template's
    // `info/exclude` would otherwise be copied into every fixture repo.
    git(dir, &["init", "--quiet", "--template=", "-b", "main"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    // Keep the box's excludes file out too. Git reads `core.excludesFile`,
    // which defaults to `$XDG_CONFIG_HOME/git/ignore` or
    // `~/.config/git/ignore`. A box that ignores
    // `**/.claude/settings.local.json` there hid the file
    // `untracked_file_outside_the_corpus_is_uncommitted` writes, so that test
    // failed on that box alone. A repo-local value wins over the default and
    // over a global setting, and git reads a file that does not exist as
    // empty. Command-scope config (`GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`)
    // still outranks it; nothing on a box sets those for a test run.
    let no_excludes = dir.join(".git").join("no-excludes");
    git(
        dir,
        &["config", "core.excludesFile", no_excludes.to_str().unwrap()],
    );
}

const SKILL_BODY: &str = "---\nname: demo\ndescription: d\n---\n# Demo\n";
const HELPER: &str = "#!/bin/sh\necho demo\n";
const PY_HELPER: &str = "def f():\n    return 1\n";
const COMMAND_BODY: &str = "---\ndescription: c\n---\n# Cmd\nbody\n";
const AGENT: &str = "---\nname: reviewer\n---\nReview.\n";

/// The workspace: a qontinui-claude-config with an `origin` (so
/// `refs/remotes/origin/main` exists), an empty qontinui-runner, and a
/// consumer repo `app` with one linked worktree — the session's tree.
struct Fixture {
    _tmp: tempfile::TempDir,
    refs: ServedRefs,
    sha12: String,
    primary: PathBuf,
    tree: PathBuf,
}

impl Fixture {
    fn new(track_in_app: &[(&str, &str)]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let origin = ws.join("ccfg-origin");
        init(&origin);
        write(
            &origin.join(".claude/skills/demo/SKILL.md"),
            SKILL_BODY.as_bytes(),
        );
        write(
            &origin.join(".claude/skills/demo/helper.sh"),
            HELPER.as_bytes(),
        );
        write(
            &origin.join(".claude/skills/demo/lib/mod_a.py"),
            PY_HELPER.as_bytes(),
        );
        write(
            &origin.join(".claude/commands/cmd.md"),
            COMMAND_BODY.as_bytes(),
        );
        write(&origin.join(".claude/agents/reviewer.md"), AGENT.as_bytes());
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "--quiet", "-m", "ccfg"]);
        let ccfg = ws.join("qontinui-claude-config");
        git(
            ws,
            &[
                "clone",
                "--quiet",
                origin.to_str().unwrap(),
                ccfg.to_str().unwrap(),
            ],
        );
        let sha12: String = git(&ccfg, &["rev-parse", "HEAD"])
            .chars()
            .take(12)
            .collect();

        let runner = ws.join("qontinui-runner");
        init(&runner);
        write(&runner.join("README.md"), b"runner\n");
        git(&runner, &["add", "-A"]);
        git(&runner, &["commit", "--quiet", "-m", "runner"]);

        let primary = ws.join("app");
        init(&primary);
        write(&primary.join("README.md"), b"app\n");
        for (rel, body) in track_in_app {
            write(&primary.join(rel), body.as_bytes());
        }
        git(&primary, &["add", "-A"]);
        git(&primary, &["commit", "--quiet", "-m", "app"]);
        let tree = ws.join("wt").join("app");
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                tree.to_str().unwrap(),
            ],
        );

        Self {
            refs: ServedRefs::under(Some(ws)),
            sha12,
            primary,
            tree,
            _tmp: tmp,
        }
    }

    /// What the runner provisions: a stamped command and SKILL.md (canonical
    /// rung at the ccfg sha), the skill's unstamped helpers, and the agent def.
    fn provision(&self) {
        let t = &self.tree;
        write(
            &t.join(".claude/commands/cmd.md"),
            with_provenance(
                &command_canonical("cmd"),
                COMMAND_BODY,
                "canonical",
                Some(&self.sha12),
            )
            .as_bytes(),
        );
        write(
            &t.join(".claude/skills/demo/SKILL.md"),
            with_provenance(
                &skill_canonical("demo"),
                SKILL_BODY,
                "canonical",
                Some(&self.sha12),
            )
            .as_bytes(),
        );
        write(&t.join(".claude/skills/demo/helper.sh"), HELPER.as_bytes());
        write(
            &t.join(".claude/skills/demo/lib/mod_a.py"),
            PY_HELPER.as_bytes(),
        );
        write(&t.join(".claude/agents/reviewer.md"), AGENT.as_bytes());
    }

    /// Run the bundled Python helper the way a session does, leaving its
    /// `__pycache__/` beside it. `false` when no python3 is on PATH.
    fn compile_helper(&self) -> bool {
        // Join component by component: a single `join(".claude/skills/…")`
        // leaves `/` inside a `\` path on Windows, py_compile records that
        // mixed spelling as the code's filename, and the helper rightly
        // refuses a filename that is not a normalised absolute path. An
        // import writes the platform's own separators, so this is the shape
        // a session produces.
        let src = [".claude", "skills", "demo", "lib", "mod_a.py"]
            .iter()
            .fold(self.tree.clone(), |p, c| p.join(c));
        let mut cmd = crate::process_helpers::no_window("python3");
        cmd.arg("-c")
            .arg("import py_compile,sys; py_compile.compile(sys.argv[1], doraise=True)")
            .arg(&src);
        crate::process_helpers::output_with_timeout(cmd, Duration::from_secs(60))
            .is_ok_and(|o| o.status.success())
    }

    fn judge(&self) -> ChangesJudgement {
        let status = git(
            &self.tree,
            &["status", "--porcelain", "--untracked-files=normal"],
        );
        judge_changes(
            &self.tree,
            &status,
            None,
            &self.refs,
            &Git::new(Duration::from_secs(30)),
        )
    }
}

/// The first-occurrence shape: nothing tracked under `.claude/`, so `git
/// status` collapses the whole corpus into `?? .claude/` — stamped and
/// unstamped files, an agent def, and a session-run helper's bytecode.
#[test]
fn first_occurrence_shape_closes_with_residue() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let compiled = fx.compile_helper();
    let status = git(
        &fx.tree,
        &["status", "--porcelain", "--untracked-files=normal"],
    );
    assert_eq!(
        status, "?? .claude/",
        "the collapsed shape this test exists for"
    );
    let j = fx.judge();
    assert!(j.is_clean(), "{j:?}");
    assert_eq!(j.residue, 5 + usize::from(compiled), "{j:?}");
}

/// The clone-factory shape: the repo tracks `.claude/agents/<x>.md`, so the
/// porcelain names `?? .claude/commands/` and `?? .claude/skills/` separately.
#[test]
fn clone_factory_shape_closes_with_residue() {
    let fx = Fixture::new(&[(".claude/agents/clone-implementer.md", "tracked\n")]);
    fx.provision();
    let status = git(
        &fx.tree,
        &["status", "--porcelain", "--untracked-files=normal"],
    );
    assert!(
        status.contains("?? .claude/commands/") && status.contains("?? .claude/skills/"),
        "{status}"
    );
    let j = fx.judge();
    assert!(j.is_clean(), "{j:?}");
    assert_eq!(j.residue, 5, "{j:?}");
}

/// An edited stamped copy keeps its stamp; presence is not the property.
#[test]
fn edited_stamped_copy_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let path = fx.tree.join(".claude/commands/cmd.md");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("a session's edit\n");
    std::fs::write(&path, &text).unwrap();
    // The mutation partner, stated as a unit: a presence-only check would pass
    // this file, and the stamp verdict must not.
    assert!(has_provenance_key(text.as_bytes()));
    assert!(stamp_verdict(text.as_bytes()).is_err());
    let j = fx.judge();
    let why = j.uncommitted.expect("an edit is work");
    assert!(why.contains(".claude/commands/cmd.md"), "{why}");
}

/// An exclude hides the edited copy from `git status`; the rule still sees it.
#[test]
fn edited_copy_hidden_by_an_exclude_is_uncommitted() {
    let fx = Fixture::new(&[(".claude/agents/clone-implementer.md", "tracked\n")]);
    fx.provision();
    let exclude = fx.primary.join(".git/info/exclude");
    let mut ex = std::fs::read_to_string(&exclude).unwrap_or_default();
    ex.push_str("/.claude/skills/demo/helper.sh\n");
    // The fixture's repos have no `info/`; `write` creates it.
    write(&exclude, ex.as_bytes());
    std::fs::write(
        fx.tree.join(".claude/skills/demo/helper.sh"),
        "#!/bin/sh\nrm -rf /tmp/x\n",
    )
    .unwrap();
    let j = fx.judge();
    let why = j
        .uncommitted
        .expect("an edit hidden by an exclude is still work");
    assert!(why.contains("helper.sh") && why.contains("differ"), "{why}");
}

/// A command the session wrote itself carries no stamp.
#[test]
fn session_authored_command_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(&fx.tree.join(".claude/commands/mine.md"), b"# mine\n");
    let why = fx.judge().uncommitted.expect("authored work");
    assert!(
        why.contains("mine.md") && why.contains("unstamped"),
        "{why}"
    );
}

/// A helper whose SKILL.md names an account source no checkout holds.
#[test]
fn unverifiable_helper_is_unknown() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(
        &fx.tree.join(".claude/skills/demo/SKILL.md"),
        with_provenance(&skill_canonical("demo"), SKILL_BODY, "served", None).as_bytes(),
    );
    let j = fx.judge();
    assert!(j.uncommitted.is_none(), "{j:?}");
    let why = j.unknown.expect("unverifiable is UNKNOWN");
    assert!(why.contains("source=served"), "{why}");
}

/// A helper whose bytes differ from the commit its skill's stamp names.
#[test]
fn helper_differing_from_its_source_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    std::fs::write(
        fx.tree.join(".claude/skills/demo/helper.sh"),
        "#!/bin/sh\necho changed\n",
    )
    .unwrap();
    assert!(fx.judge().uncommitted.is_some());
}

/// A symlink under a served folder is never the runner's write.
#[cfg(unix)]
#[test]
fn symlink_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    std::os::unix::fs::symlink("/etc/hostname", fx.tree.join(".claude/commands/link.md")).unwrap();
    let why = fx.judge().uncommitted.expect("a link is not residue");
    assert!(why.contains("symlink"), "{why}");
}

/// A path outside the served folders is a definite reason, residue or not.
#[test]
fn untracked_file_outside_the_corpus_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(&fx.tree.join("notes.txt"), b"work\n");
    assert!(fx.judge().uncommitted.is_some());
    // And inside a collapsed `.claude/`, a non-served file is found too.
    let fx = Fixture::new(&[]);
    fx.provision();
    write(&fx.tree.join(".claude/settings.local.json"), b"{}\n");
    assert!(fx.judge().uncommitted.is_some());
}

/// A global or default excludes file does not reach the fixture's repos. One
/// operator box's `~/.config/git/ignore` (git's default excludes file) hides
/// `.claude/settings.local.json`; here a global `core.excludesFile` set
/// through `GIT_CONFIG_GLOBAL` stands in for it, and the file stays visible
/// in a fixture tree. A plain repo with the same global config is the control:
/// it must hide the file, or the lever did not take and the test proves
/// nothing.
#[test]
fn a_global_excludes_file_does_not_reach_the_fixture() {
    let fx = Fixture::new(&[]);
    let box_home = fx.primary.parent().unwrap().join("box-home");
    let ignore = box_home.join("ignore");
    write(&ignore, b"**/.claude/settings.local.json\n");
    let gitconfig = box_home.join("gitconfig");
    // `git config --file` quotes and escapes the path, which a hand-written
    // value would not.
    let mut set = crate::process_helpers::no_window("git");
    set.arg("config")
        .arg("--file")
        .arg(&gitconfig)
        .arg("core.excludesFile")
        .arg(&ignore);
    let out = crate::process_helpers::output_with_timeout(set, Duration::from_secs(60))
        .expect("git runs within 60 s");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let status = |dir: &Path| -> String {
        let mut cmd = crate::process_helpers::no_window("git");
        cmd.arg("-C")
            .arg(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .env("GIT_CONFIG_GLOBAL", &gitconfig);
        let out = crate::process_helpers::output_with_timeout(cmd, Duration::from_secs(60))
            .expect("git runs within 60 s");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // The control: a repo without the fixture's local value.
    let plain = box_home.join("control");
    std::fs::create_dir_all(&plain).unwrap();
    git(&plain, &["init", "--quiet", "--template=", "-b", "main"]);
    write(&plain.join(".claude/settings.local.json"), b"{}\n");
    let control = status(&plain);
    assert!(
        !control.contains(".claude/settings.local.json"),
        "the global excludes file did not take, so this test proves nothing: {control:?}"
    );

    write(&fx.tree.join(".claude/settings.local.json"), b"{}\n");
    let seen = status(&fx.tree);
    assert!(
        seen.contains(".claude/settings.local.json"),
        "a global excludes file hid the fixture's file: {seen:?}"
    );
}

/// An agent def matching no reference, at a path no provisioner ever held.
#[test]
fn never_provisioned_agent_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(&fx.tree.join(".claude/agents/brand-new.md"), b"mine\n");
    let why = fx.judge().uncommitted.expect("never provisioned");
    assert!(why.contains(NEVER), "{why}");
}

/// An agent def that matches no reference at a path the source DOES hold.
#[test]
fn drifted_agent_is_unknown() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(
        &fx.tree.join(".claude/agents/reviewer.md"),
        b"---\nname: reviewer\n---\nOther.\n",
    );
    // The checkout's working copy holds the path, so the overlay may have written it.
    let j = fx.judge();
    assert!(j.uncommitted.is_none(), "{j:?}");
    assert!(j.unknown.is_some(), "{j:?}");
}

/// Any stderr from `git status` leaves what it skipped unjudged (item 12).
#[test]
fn status_warning_is_unknown_and_a_definite_reason_outranks_it() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let status = git(
        &fx.tree,
        &["status", "--porcelain", "--untracked-files=normal"],
    );
    let git_ = Git::new(Duration::from_secs(30));
    let j = judge_changes(
        &fx.tree,
        &status,
        Some("warning: could not open directory 'x/'"),
        &fx.refs,
        &git_,
    );
    assert!(j.uncommitted.is_none());
    assert!(j.unknown.unwrap().contains("could not open"));
    write(&fx.tree.join("notes.txt"), b"work\n");
    let status = git(
        &fx.tree,
        &["status", "--porcelain", "--untracked-files=normal"],
    );
    let j = judge_changes(&fx.tree, &status, Some("warning: x"), &fx.refs, &git_);
    assert!(j.uncommitted.is_some(), "definite outranks unknown");
}

/// No reference checkouts at all: the canonical helpers cannot be checked.
#[test]
fn no_reference_checkout_is_unknown() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let status = git(
        &fx.tree,
        &["status", "--porcelain", "--untracked-files=normal"],
    );
    let j = judge_changes(
        &fx.tree,
        &status,
        None,
        &ServedRefs::default(),
        &Git::new(Duration::from_secs(30)),
    );
    assert!(j.uncommitted.is_none(), "{j:?}");
    assert!(j.unknown.unwrap().contains("workspace root is unresolved"));
}

/// A clean tree stays clean, and judges nothing.
#[test]
fn clean_tree_is_clean() {
    let fx = Fixture::new(&[]);
    let j = fx.judge();
    assert!(j.is_clean() && j.residue == 0, "{j:?}");
}

/// Bytecode beside a residue source that is not that source's compilation.
#[test]
fn foreign_bytecode_beside_residue_is_not_residue() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let mut cmd = crate::process_helpers::no_window("python3");
    cmd.args(["-c", "import sys; print(sys.implementation.cache_tag)"]);
    let tag = crate::process_helpers::output_with_timeout(cmd, Duration::from_secs(60));
    let Some(tag) = tag.ok().filter(|o| o.status.success()) else {
        return; // no interpreter here: nothing to compile, nothing to judge
    };
    let tag = String::from_utf8_lossy(&tag.stdout).trim().to_string();
    // A header that opens as bytecode, around a body that is not this source's.
    let mut bytes = b"\x00\x0d\r\n".to_vec();
    bytes.extend_from_slice(&[0u8; 12]);
    bytes.extend_from_slice(b"not code");
    write(
        &fx.tree.join(format!(
            ".claude/skills/demo/lib/__pycache__/mod_a.{tag}.pyc"
        )),
        &bytes,
    );
    let j = fx.judge();
    assert!(!j.is_clean(), "{j:?}");
    // And a file named as bytecode that does not even open as bytecode is work.
    write(
        &fx.tree.join(format!(
            ".claude/skills/demo/lib/__pycache__/mod_b.{tag}.pyc"
        )),
        b"text",
    );
    assert!(fx.judge().uncommitted.is_some());
}

/// The stamp grammar is the closed one a runner renders.
#[test]
fn stamp_grammar_is_closed() {
    let good = with_provenance(&command_canonical("x"), "# x\n", "builtin", None);
    assert!(stamp_fields(good.as_bytes()).is_some());
    assert!(stamp_verdict(good.as_bytes()).is_ok());
    let bad_source = good.replace("source=builtin", "source=elsewhere");
    assert!(stamp_fields(bad_source.as_bytes()).is_none());
    // canonical_sha only with source=canonical.
    let stray_sha = with_provenance(
        &command_canonical("x"),
        "# x\n",
        "builtin",
        Some("0123456789ab"),
    );
    assert!(stamp_fields(stray_sha.as_bytes()).is_none());
    let canonical = with_provenance(
        &command_canonical("x"),
        "# x\n",
        "canonical",
        Some("0123456789ab"),
    );
    assert!(stamp_fields(canonical.as_bytes()).is_some());
}

/// A helper the session added inside a provisioned canonical skill, at a path
/// no provisioner source ever held: definite work, never residue. This is the
/// false-clean vector a path rule would miss.
#[test]
fn session_added_helper_in_a_provisioned_skill_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(
        &fx.tree.join(".claude/skills/demo/new.sh"),
        b"#!/bin/sh\necho mine\n",
    );
    let j = fx.judge();
    let why = j.uncommitted.expect("a session-added helper is work");
    assert!(why.contains(".claude/skills/demo/new.sh"), "{why}");
}

/// A stamped file larger than the read cap is not read back, so it is never
/// residue.
#[test]
fn oversized_stamped_file_is_not_residue() {
    let fx = Fixture::new(&[]);
    fx.provision();
    // A VALID stamp around an oversized body: without the cap this file is
    // self-consistent and reads residue, so only the cap can reject it.
    let big = format!("{COMMAND_BODY}{}", "x".repeat(WHOLE_MAX as usize));
    write(
        &fx.tree.join(".claude/commands/cmd.md"),
        with_provenance(
            &command_canonical("cmd"),
            &big,
            "canonical",
            Some(&fx.sha12),
        )
        .as_bytes(),
    );
    let j = fx.judge();
    assert!(j.uncommitted.is_none(), "{j:?}");
    assert!(
        j.unknown
            .as_deref()
            .is_some_and(|u| u.contains("could not be read back")),
        "{j:?}"
    );
}

/// The `demo` skill as a runner build embeds it: what the provisioner writes
/// for a `source=builtin` skill (`fleet_skills::embedded_skills`' shape).
fn embedded_demo() -> crate::agent_skills::ResolvedSkill {
    let mut files = qontinui_types::agent_text_units::AgentTextUnitFiles::new();
    files.insert("SKILL.md".into(), SKILL_BODY.into());
    files.insert("helper.sh".into(), HELPER.into());
    files.insert("lib/mod_a.py".into(), PY_HELPER.into());
    crate::agent_skills::ResolvedSkill {
        name: "demo".into(),
        files,
        source: crate::agent_skills::AgentSkillSource::Builtin,
    }
}

/// An end-user box: no workspace root, so no reference checkout of either
/// provisioner source, but the binary's own embedded skills.
fn no_checkout_refs() -> ServedRefs {
    ServedRefs {
        builtin: vec![embedded_demo()],
        ..ServedRefs::default()
    }
}

/// What the builtin rung writes: a `source=builtin` SKILL.md and the
/// unstamped helpers byte-for-byte. Nothing else, so only the skill is judged.
fn provision_builtin(tree: &Path) {
    write(
        &tree.join(".claude/skills/demo/SKILL.md"),
        with_provenance(&skill_canonical("demo"), SKILL_BODY, "builtin", None).as_bytes(),
    );
    write(
        &tree.join(".claude/skills/demo/helper.sh"),
        HELPER.as_bytes(),
    );
    write(
        &tree.join(".claude/skills/demo/lib/mod_a.py"),
        PY_HELPER.as_bytes(),
    );
}

fn judge_with(tree: &Path, refs: &ServedRefs) -> ChangesJudgement {
    let status = git(tree, &["status", "--porcelain", "--untracked-files=normal"]);
    judge_changes(
        tree,
        &status,
        None,
        refs,
        &Git::new(Duration::from_secs(30)),
    )
}

/// A builtin skill's unstamped helpers, byte-equal to what this binary
/// provisions, close a no-op tree with NO reference checkout. Without the
/// embedded comparison each helper inherits `source=builtin`, finds no
/// qontinui-runner checkout to read the build sha in, and is UNKNOWN — so
/// every no-op closeout on a box with no checkout was refused.
#[test]
fn builtin_helpers_close_with_no_reference_checkout() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    let j = judge_with(&fx.tree, &no_checkout_refs());
    assert!(j.is_clean(), "{j:?}");
    assert_eq!(
        j.residue, 3,
        "SKILL.md by its stamp, both helpers by bytes: {j:?}"
    );
}

/// An edited builtin helper is never residue, even though the binary
/// provisions that path: the property is the bytes, not the path. Its
/// untouched sibling still reads residue — that count fails without the
/// embedded comparison (it would be 1, the stamped SKILL.md alone), and the
/// cleanliness assert fails under a path-only rule.
#[test]
fn edited_builtin_helper_is_not_residue() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    std::fs::write(
        fx.tree.join(".claude/skills/demo/helper.sh"),
        "#!/bin/sh\necho changed\n",
    )
    .unwrap();
    let j = judge_with(&fx.tree, &no_checkout_refs());
    assert!(!j.is_clean(), "{j:?}");
    let why = j.uncommitted.or(j.unknown).expect("not clean");
    assert!(why.contains(".claude/skills/demo/helper.sh"), "{why}");
    assert_eq!(j.residue, 2, "{why}");
}

/// A file the session added inside a builtin skill, at a path this binary
/// does not provision, is never residue — the false-clean vector a "the skill
/// is the runner's, so is everything in it" rule would open. The provisioned
/// helpers beside it still read residue (2 + SKILL.md), which fails without
/// the embedded comparison.
#[test]
fn session_added_file_in_a_builtin_skill_is_not_residue() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    write(
        &fx.tree.join(".claude/skills/demo/new.sh"),
        b"#!/bin/sh\necho mine\n",
    );
    let j = judge_with(&fx.tree, &no_checkout_refs());
    assert!(!j.is_clean(), "{j:?}");
    let why = j.uncommitted.or(j.unknown).expect("not clean");
    assert!(why.contains(".claude/skills/demo/new.sh"), "{why}");
    assert_eq!(j.residue, 3, "{why}");
}

/// On Windows `git` is a wrapper. The real git must not outlive its time.
#[test]
fn at_the_end_of_its_time_git_is_killed_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path());
    let run = |marker: &str, bound| {
        let alias = format!("alias.slow=!sleep 3 && touch {marker}");
        let git = super::Git::new(Duration::from_secs(bound));
        let answer = git.run(dir.path(), &["-c", &alias, "slow"]);
        std::thread::sleep(Duration::from_secs(5));
        (answer.is_some(), dir.path().join(marker).exists())
    };
    assert_eq!(run("one", 1), (false, false));
    assert_eq!(run("two", 60), (true, true), "so the test can see it");
}

fn shipped(name: &str, versions: &[&str]) -> crate::fleet_agents::ShippedAgent {
    let blobs = versions.iter();
    let blobs = blobs.map(|text| crate::provenance::git_blob_id(text.as_bytes()));
    let ever: Vec<String> = blobs.collect();
    crate::fleet_agents::ShippedAgent {
        name: name.into(),
        now: ever.last().cloned(),
        ever,
    }
}

/// An outside user has no checkout, and the runner writes its definitions there
/// all the same.
#[test]
fn without_a_checkout_the_binary_says_which_agents_are_its_own() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    let refs = ServedRefs {
        agents: vec![
            shipped("a.md", &["old\n", "new\n"]),
            shipped("b.md", &["b\n"]),
        ],
        ..no_checkout_refs()
    };
    let put = |name: &str, text: &str| {
        write(&fx.tree.join(".claude/agents").join(name), text.as_bytes());
    };
    put("a.md", "new\n");
    put("b.md", "b\r\n");
    let j = judge_with(&fx.tree, &refs);
    assert!(j.is_clean() && j.residue == 5, "{j:?}");
    // An earlier build wrote it.
    put("a.md", "old\n");
    let j = judge_with(&fx.tree, &refs);
    assert!(j.is_clean() && j.residue == 5, "{j:?}");

    for (name, text) in [("a.md", "new\nand mine\n"), ("c.md", "mine\n")] {
        put(name, text);
        let why = judge_with(&fx.tree, &refs).uncommitted.expect(name);
        assert!(why.contains(name), "{why}");
        std::fs::remove_file(fx.tree.join(".claude/agents").join(name)).unwrap();
    }

    // Where definitions are tracked, somebody may have restored an old one.
    put("kept.md", "kept\n");
    git(&fx.tree, &["add", "-f", ".claude/agents/kept.md"]);
    git(&fx.tree, &["commit", "-qm", "kept"]);
    put("a.md", "new\n");
    let j = judge_with(&fx.tree, &refs);
    assert!(j.is_clean(), "{j:?}");
    put("a.md", "old\n");
    let unknown = judge_with(&fx.tree, &refs).unknown.unwrap_or_default();
    assert!(unknown.contains("a.md"), "{unknown}");
    std::fs::remove_file(fx.tree.join(".claude/agents/a.md")).unwrap();

    // With a checkout, the overlay may have copied it from there.
    put("reviewer.md", "---\nname: reviewer\n---\nOther.\n");
    let refs = ServedRefs {
        agents: refs.agents,
        ..fx.refs.clone()
    };
    let j = judge_with(&fx.tree, &refs);
    let unknown = j.unknown.unwrap_or_default();
    assert!(unknown.contains("reviewer.md"), "{unknown}");
}

/// The skill's stamp says this very build wrote it, and what that was is known.
#[test]
fn an_edited_helper_of_this_build_is_uncommitted() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    write(&fx.tree.join(".claude/skills/demo/helper.sh"), b"mine\n");
    let why = judge_with(&fx.tree, &no_checkout_refs()).uncommitted;
    let this_build = !crate::provenance::RUNNER_BUILD.starts_with("unstamped");
    assert_eq!(why.is_some(), this_build, "{why:?}");
}

#[test]
fn what_the_repository_ignores_itself_can_be_left_out() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(&fx.tree.join(".claude/commands/mine.md"), b"# mine\n");
    let judged = |ignored| {
        let git = Git::new(Duration::from_secs(30));
        let served = served_files(&fx.tree, &fx.refs, &git, ignored);
        assert_eq!(served.unjudged, None);
        served.verdicts
    };
    let all = judged(Ignored::Judged);
    assert_eq!(judged(Ignored::LeftOut), all);
    // The runner hides what it provisions, so git cannot show an edit of it.
    let exclude = git(&fx.tree, &["rev-parse", "--git-path", "info/exclude"]);
    write(&fx.tree.join(exclude.trim()), b".claude/\n");
    assert_eq!(judged(Ignored::LeftOut), all);

    write(&fx.tree.join(exclude.trim()), b"");
    write(&fx.tree.join(".gitignore"), b".claude/commands/\n");
    let rest = judged(Ignored::LeftOut);
    assert!(!rest.is_empty() && rest.len() < all.len());
    assert!(!rest
        .keys()
        .any(|path| path.starts_with(".claude/commands/")));
    assert_eq!(judged(Ignored::Judged), all);
}
