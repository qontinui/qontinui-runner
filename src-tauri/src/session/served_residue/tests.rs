//! The residue rule against real git fixtures. The shapes are the ones
//! qontinui-claude-config `scripts/session-closeable-test.sh` asserts, and the
//! verdicts are the same: all the runner provisions is residue, an edited
//! stamped copy — even one an exclude hides — is not, a session-authored command
//! is not, and a helper whose source no local checkout holds is UNKNOWN.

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
    // Keep the box's excludes file out too: `git add -A` would leave a file it
    // names out of the fixture's commits. Git reads `core.excludesFile`, which
    // defaults to `$XDG_CONFIG_HOME/git/ignore` or `~/.config/git/ignore`. A
    // repo-local value wins over the default and over a global setting, and git
    // reads a file that does not exist as empty. Command-scope config
    // (`GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`) still outranks it; nothing on
    // a box sets those for a test run.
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
            refs: ServedRefs {
                // Nothing of the computer the test runs on.
                mirror: None,
                account: Vec::new(),
                ..ServedRefs::under(Some(ws))
            },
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

    fn judge(&self) -> BTreeMap<String, Verdict> {
        judge_with(&self.tree, &self.refs)
    }
}

/// The verdict on every untracked file under the served roots. None may be
/// missing.
fn judge_with(tree: &Path, refs: &ServedRefs) -> BTreeMap<String, Verdict> {
    let found = served_files(tree, refs, &soon(), Ignored::Judged);
    assert_eq!(found.unjudged, None, "{:?}", found.verdicts);
    found.verdicts
}

fn soon() -> Git {
    Git::until(Instant::now() + Duration::from_secs(120))
}

/// The files that do not read residue.
fn others(verdicts: &BTreeMap<String, Verdict>) -> Vec<&str> {
    let mut paths: Vec<&str> = verdicts.keys().map(String::as_str).collect();
    paths.retain(|path| verdicts[*path] != Verdict::Residue);
    paths
}

/// Why `path` is somebody's work.
fn work<'a>(verdicts: &'a BTreeMap<String, Verdict>, path: &str) -> &'a str {
    match verdicts.get(path) {
        Some(Verdict::Uncommitted(why)) => why,
        other => panic!("{path}: {other:?}"),
    }
}

/// Why nobody can say whose `path` is.
fn unsure<'a>(verdicts: &'a BTreeMap<String, Verdict>, path: &str) -> &'a str {
    match verdicts.get(path) {
        Some(Verdict::Unknown(why)) => why,
        other => panic!("{path}: {other:?}"),
    }
}

/// All the runner provisions: stamped and unstamped files, an agent def, and a
/// session-run helper's bytecode.
#[test]
fn what_the_runner_provisions_is_residue() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let compiled = fx.compile_helper();
    let found = fx.judge();
    assert!(others(&found).is_empty(), "{found:?}");
    assert_eq!(found.len(), 5 + usize::from(compiled), "{found:?}");
}

/// A file the repo tracks beside them is not judged: `git status` tells whether
/// it was changed.
#[test]
fn a_tracked_file_beside_them_is_not_judged() {
    let fx = Fixture::new(&[(".claude/agents/clone-implementer.md", "tracked\n")]);
    fx.provision();
    let found = fx.judge();
    assert!(others(&found).is_empty(), "{found:?}");
    assert_eq!(found.len(), 5, "{found:?}");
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
    let found = fx.judge();
    work(&found, ".claude/commands/cmd.md");
    assert_eq!(others(&found), [".claude/commands/cmd.md"]);
}

/// An exclude hides the edited copy from git; the rule still sees it.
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
    let found = fx.judge();
    let why = work(&found, ".claude/skills/demo/helper.sh");
    assert!(why.contains("differ"), "{why}");
}

/// A command the session wrote itself carries no stamp.
#[test]
fn session_authored_command_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    write(&fx.tree.join(".claude/commands/mine.md"), b"# mine\n");
    let found = fx.judge();
    let why = work(&found, ".claude/commands/mine.md");
    assert!(why.contains("unstamped"), "{why}");
    assert_eq!(others(&found), [".claude/commands/mine.md"]);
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
    let found = fx.judge();
    let helpers = [
        ".claude/skills/demo/helper.sh",
        ".claude/skills/demo/lib/mod_a.py",
    ];
    for helper in helpers {
        let why = unsure(&found, helper);
        assert!(why.contains("source=served"), "{why}");
    }
    assert_eq!(others(&found), helpers);
}

/// A helper of the account's own skill. When it is not as the runner keeps it,
/// nobody can say whether the session or the account changed it.
#[test]
fn an_accounts_helper_is_compared_with_what_the_runner_keeps() {
    let mut fx = Fixture::new(&[]);
    fx.provision();
    write(
        &fx.tree.join(".claude/skills/demo/SKILL.md"),
        with_provenance(&skill_canonical("demo"), SKILL_BODY, "disk_cache", None).as_bytes(),
    );
    fx.refs.account = vec![embedded_demo()];
    let found = fx.judge();
    assert!(others(&found).is_empty(), "{found:?}");

    let [changed, new] = [
        ".claude/skills/demo/helper.sh",
        ".claude/skills/demo/new.sh",
    ];
    for helper in [changed, new] {
        std::fs::write(fx.tree.join(helper), "#!/bin/sh\necho mine\n").unwrap();
    }
    let found = fx.judge();
    for helper in [changed, new] {
        let why = unsure(&found, helper);
        assert!(why.contains("source=disk_cache"), "{why}");
    }
    assert_eq!(others(&found), [changed, new]);
}

/// The runner serves from its own mirror. The checkout may be behind that one,
/// or not there.
#[test]
fn a_commit_the_checkout_does_not_hold_is_read_in_the_runners_mirror() {
    let mut fx = Fixture::new(&[]);
    fx.provision();
    let workspace = fx.primary.parent().unwrap();
    let origin = workspace.join("ccfg-origin");
    let helper = ".claude/skills/demo/helper.sh";
    let newer = "#!/bin/sh\necho newer\n";
    write(&origin.join(helper), newer.as_bytes());
    git(&origin, &["commit", "--quiet", "-am", "newer"]);
    let sha12 = git(&origin, &["rev-parse", "--short=12", "HEAD"]);
    let manifest = with_provenance(
        &skill_canonical("demo"),
        SKILL_BODY,
        "canonical",
        Some(&sha12),
    );
    write(
        &fx.tree.join(".claude/skills/demo/SKILL.md"),
        manifest.as_bytes(),
    );
    write(&fx.tree.join(helper), newer.as_bytes());
    let why = unsure(&fx.judge(), helper).to_string();
    assert!(why.contains("is not a commit in"), "{why}");

    let mirror = workspace.join("mirror.git");
    git(workspace, &["init", "--bare", "--quiet", "mirror.git"]);
    let newest = ["fetch", "--quiet", "--depth=1", "../ccfg-origin", "main"];
    git(&mirror, &newest);
    fx.refs.mirror = Some(mirror);
    let found = fx.judge();
    assert!(others(&found).is_empty(), "{found:?}");
    let checkout = fx.refs.ccfg.take();
    assert_eq!(fx.judge()[helper], Verdict::Residue);
    fx.refs.ccfg = checkout;
    write(&fx.tree.join(helper), HELPER.as_bytes());
    let found = fx.judge();
    work(&found, helper);
    assert_eq!(others(&found), [helper]);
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
    let found = fx.judge();
    work(&found, ".claude/skills/demo/helper.sh");
    assert_eq!(others(&found), [".claude/skills/demo/helper.sh"]);
}

/// A symlink under a served folder is never the runner's write.
#[cfg(unix)]
#[test]
fn symlink_is_uncommitted() {
    let fx = Fixture::new(&[]);
    fx.provision();
    std::os::unix::fs::symlink("/etc/hostname", fx.tree.join(".claude/commands/link.md")).unwrap();
    let found = fx.judge();
    let why = work(&found, ".claude/commands/link.md");
    assert!(why.contains("symlink"), "{why}");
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
    let found = fx.judge();
    let why = work(&found, ".claude/agents/brand-new.md");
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
    let found = fx.judge();
    unsure(&found, ".claude/agents/reviewer.md");
    assert_eq!(others(&found), [".claude/agents/reviewer.md"]);
}

/// A listing git had no time for, or could not make, is not an empty one.
#[test]
fn files_that_could_not_be_listed_are_unjudged() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let too_late = served_files(
        &fx.tree,
        &fx.refs,
        &Git::until(Instant::now()),
        Ignored::Judged,
    );
    assert_eq!(too_late.verdicts, BTreeMap::new());
    let why = too_late.unjudged.expect("nothing was listed");
    assert!(why.contains("did not answer"), "{why}");

    let git_dir = git(&fx.tree, &["rev-parse", "--absolute-git-dir"]);
    std::fs::write(Path::new(&git_dir).join("index"), "not an index at all").unwrap();
    let failed = served_files(&fx.tree, &fx.refs, &soon(), Ignored::Judged);
    assert_eq!(failed.verdicts, BTreeMap::new());
    let why = failed.unjudged.expect("nothing was listed");
    assert!(why.contains("it exited"), "{why}");
}

/// No reference checkouts at all: the canonical helpers cannot be checked.
#[test]
fn no_reference_checkout_is_unknown() {
    let fx = Fixture::new(&[]);
    fx.provision();
    let found = judge_with(&fx.tree, &ServedRefs::default());
    let unstamped = [
        ".claude/agents/reviewer.md",
        ".claude/skills/demo/helper.sh",
        ".claude/skills/demo/lib/mod_a.py",
    ];
    for path in unstamped {
        let why = unsure(&found, path);
        assert!(why.contains("workspace root is unresolved"), "{why}");
    }
    assert_eq!(others(&found), unstamped);
}

/// A tree nothing was provisioned into has nothing to judge.
#[test]
fn a_tree_without_the_corpus_has_nothing_to_judge() {
    let fx = Fixture::new(&[]);
    assert_eq!(fx.judge(), BTreeMap::new());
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
    let foreign = format!(".claude/skills/demo/lib/__pycache__/mod_a.{tag}.pyc");
    write(&fx.tree.join(&foreign), &bytes);
    let found = fx.judge();
    assert_eq!(others(&found), [foreign.as_str()], "{found:?}");
    // And a file named as bytecode that does not even open as bytecode is work.
    let text = format!(".claude/skills/demo/lib/__pycache__/mod_b.{tag}.pyc");
    write(&fx.tree.join(&text), b"text");
    work(&fx.judge(), &text);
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
    let found = fx.judge();
    work(&found, ".claude/skills/demo/new.sh");
    assert_eq!(others(&found), [".claude/skills/demo/new.sh"]);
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
    let found = fx.judge();
    let why = unsure(&found, ".claude/commands/cmd.md");
    assert!(why.contains("could not be read back"), "{why}");
    assert_eq!(others(&found), [".claude/commands/cmd.md"]);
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

/// A builtin skill's unstamped helpers, byte-equal to what this binary
/// provisions, are residue with NO reference checkout. Without the embedded
/// comparison each helper inherits `source=builtin`, finds no qontinui-runner
/// checkout to read the build sha in, and is UNKNOWN — so every tab of a box
/// with no checkout would be held.
#[test]
fn builtin_helpers_are_residue_with_no_reference_checkout() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    let found = judge_with(&fx.tree, &no_checkout_refs());
    assert!(others(&found).is_empty(), "{found:?}");
    assert_eq!(found.len(), 3, "SKILL.md and both helpers: {found:?}");
}

/// An edited builtin helper is never residue, even though the binary
/// provisions that path: the property is the bytes, not the path. Its
/// untouched sibling still reads residue, which it does not without the
/// embedded comparison.
#[test]
fn edited_builtin_helper_is_not_residue() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    std::fs::write(
        fx.tree.join(".claude/skills/demo/helper.sh"),
        "#!/bin/sh\necho changed\n",
    )
    .unwrap();
    let found = judge_with(&fx.tree, &no_checkout_refs());
    assert_eq!(others(&found), [".claude/skills/demo/helper.sh"]);
}

/// A file the session added inside a builtin skill, at a path this binary
/// does not provision, is never residue — the false-clean vector a "the skill
/// is the runner's, so is everything in it" rule would open. The provisioned
/// helpers beside it still read residue, which they do not without the embedded
/// comparison.
#[test]
fn session_added_file_in_a_builtin_skill_is_not_residue() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    write(
        &fx.tree.join(".claude/skills/demo/new.sh"),
        b"#!/bin/sh\necho mine\n",
    );
    let found = judge_with(&fx.tree, &no_checkout_refs());
    assert_eq!(others(&found), [".claude/skills/demo/new.sh"]);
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
    let all_its_own = || {
        let found = judge_with(&fx.tree, &refs);
        assert!(others(&found).is_empty(), "{found:?}");
        assert_eq!(found.len(), 5, "{found:?}");
    };
    put("a.md", "new\n");
    put("b.md", "b\r\n");
    all_its_own();
    // An earlier build wrote it.
    put("a.md", "old\n");
    all_its_own();

    for (name, text) in [("a.md", "new\nand mine\n"), ("c.md", "mine\n")] {
        put(name, text);
        let path = format!(".claude/agents/{name}");
        let found = judge_with(&fx.tree, &refs);
        work(&found, &path);
        assert_eq!(others(&found), [path]);
        std::fs::remove_file(fx.tree.join(".claude/agents").join(name)).unwrap();
    }

    // Where definitions are tracked, somebody may have restored an old one.
    put("kept.md", "kept\n");
    git(&fx.tree, &["add", "-f", ".claude/agents/kept.md"]);
    git(&fx.tree, &["commit", "-qm", "kept"]);
    put("a.md", "new\n");
    let found = judge_with(&fx.tree, &refs);
    assert!(others(&found).is_empty(), "{found:?}");
    put("a.md", "old\n");
    unsure(&judge_with(&fx.tree, &refs), ".claude/agents/a.md");
    std::fs::remove_file(fx.tree.join(".claude/agents/a.md")).unwrap();

    // With a checkout, the overlay may have copied it from there.
    put("reviewer.md", "---\nname: reviewer\n---\nOther.\n");
    let refs = ServedRefs {
        agents: refs.agents,
        ..fx.refs.clone()
    };
    unsure(&judge_with(&fx.tree, &refs), ".claude/agents/reviewer.md");
}

/// The skill's stamp says this very build wrote it, and what that was is known.
#[test]
fn an_edited_helper_of_this_build_is_uncommitted() {
    let fx = Fixture::new(&[]);
    provision_builtin(&fx.tree);
    write(&fx.tree.join(".claude/skills/demo/helper.sh"), b"mine\n");
    let found = judge_with(&fx.tree, &no_checkout_refs());
    let verdict = &found[".claude/skills/demo/helper.sh"];
    let edited = matches!(verdict, Verdict::Uncommitted(_));
    let this_build = !crate::provenance::RUNNER_BUILD.starts_with("unstamped");
    assert_eq!(edited, this_build, "{verdict:?}");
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
