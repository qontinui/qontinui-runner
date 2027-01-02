//! Keep what the fleet provisioners WROTE out of `git status`.
//!
//! [`crate::fleet_commands`], [`crate::fleet_skills`] and the subagent
//! definitions pass (`agent_runtime::provision_agent_definitions_layers`, over
//! [`crate::fleet_agents`] and the checkout overlay) write
//! `.claude/commands/<name>.md`, `.claude/skills/<name>/…` and
//! `.claude/agents/<name>.md` into a spawned session's cwd. When that cwd is a
//! git checkout, every path they create reads
//! as untracked, so the checkout looks dirty: a "fast-forward only if the tree
//! is clean" step skips it, and the runner's own pull executor parks it as
//! `wip_on_default`. Measured 2026-11-14 on a primary `qontinui-studio`: 12
//! untracked entries, all provisioned, and a scheduled fast-forward that had
//! skipped for weeks.
//!
//! The fix is NOT a blanket `.claude/commands/` / `.claude/skills/` /
//! `.claude/agents/` entry in `fleet::MANAGED_REPO_EXCLUDES`: in
//! `qontinui-claude-config` (and any repo with repo-local skills or agents, such
//! as qontinui-forge's `clone-implementer.md`) those directories are AUTHORED,
//! and a blanket exclude would hide a human's new untracked skill or agent from
//! `git status`. Instead each provisioning pass appends exactly the paths it
//! wrote to the repository's `info/exclude`:
//!
//! - one anchored line per written command file (`/<prefix>.claude/commands/<name>.md`)
//!   and per written subagent definition (`/<prefix>.claude/agents/<name>.md`);
//! - one anchored line per written skill DIRECTORY (`/<prefix>.claude/skills/<name>/`),
//!   unless git tracks anything under that directory — then each written,
//!   untracked file of it is excluded individually instead, so a tracked skill
//!   directory never hides a human's new file beside its tracked ones;
//! - never a path git tracks (exclusion would not affect it, but the line would
//!   misstate what the runner owns);
//! - nothing at all unless the tracked-file probe ANSWERED
//!   ([`TrackedPaths::is_answered`]): outside a work tree there is no exclude
//!   file, and an unanswered probe inside one cannot say which paths are tracked.
//!
//! **Stale lines are pruned.** Each pass removes, from the lines in its OWN
//! marker block anchored under its provisioned root, every line this pass did
//! not produce AND has positive evidence is stale: the path it names is now
//! tracked (a file git tracks, or a directory with anything tracked beneath
//! it), or the path is absent from disk. That covers a path the repository
//! started tracking (a pull vendors the skill, or a person commits the command)
//! — where a stale DIRECTORY line would otherwise hide a person's new file
//! beside the now-tracked ones, because git does not look inside an excluded
//! directory — and a command or skill the provisioner now HOLDS BACK
//! (`RootVersioned`, once the repository versions the provisioned tree; such a
//! path is absent by construction), whose stale line would hide a file a person
//! later creates at that path. A line for a runner-written file that is still
//! on disk and untracked is KEPT even when this pass did not write it (another
//! account's override-only command, a skill this pass refused, a failed write),
//! so that file never reads dirty again and alternating passes do not
//! flip-flop the file — unless the pass DISOWNS that path: a file at a
//! provisioned name that the pass held back as somebody else's (the agents
//! pass's operator-authored, edited or symlinked keep). A line for a disowned
//! path is pruned although the file is present and untracked, because the file
//! is no longer the runner's and a person's edit must show in `git status`.
//!
//! **Files with a mark are asked.** Commands and skills say themselves whether
//! they are still what the runner wrote ([`Owner`]), so their passes also prune
//! the line of a file no pass looks at any more (a retired command) once somebody
//! edited it. Agent definitions carry no mark, so for them only the disowned
//! paths count.
//!
//! **Linked worktrees share one `info/exclude`**, and one line cannot hold an
//! answer per worktree. So a pass over marked files looks at the same paths in
//! the repository's other worktrees ([`kept_elsewhere`]): a path that somebody
//! owns in any of them gets no line, and loses the one it has. Showing one of the
//! runner's files is better than hiding one of the user's, so a look that gave no
//! answer adds no line either; it takes none away. Two costs are accepted. A path
//! absent in one worktree and present in another can lose its line until the next
//! pass in the other worktree re-adds it. And for agent definitions the disowned
//! guarantee holds per PASS: a sibling worktree's pass re-adds the line of a
//! definition somebody edited here, until this worktree's next pass prunes it.
//!
//! "The block" is every line from this module's marker up to the next comment
//! line, which is its own end line ([`PROVISIONED_EXCLUDE_END`]), so a line a
//! person appends to the file falls outside it and is never touched. The blocks of
//! older builds have no end: a line appended after one reads as part of it. In
//! such a block the line of a file that is not the runner's goes only when the
//! runner bundles or once bundled that name, or the file has one of its marks.
//!
//! The exclude file is resolved with `git rev-parse --git-path info/exclude`,
//! so a linked worktree writes to its COMMON dir's `info/exclude` (the one git
//! actually reads for it), and `--show-prefix` anchors entries correctly when
//! the session cwd is a subdirectory of the checkout. Lines are matched whole
//! and trimmed, so a second pass appends nothing.
//!
//! Best-effort by contract: a spawn never fails because of this module. A
//! failure to resolve or to read/write the exclude file is logged at `warn!` and
//! swallowed — a missed exclude only means the tree reads dirty, which is the
//! state before this module existed.
//!
//! **Workdir artifacts** ([`exclude_workdir_artifacts`]) are the second entry
//! point, under their own marker ([`WORKDIR_ARTIFACT_EXCLUDE_MARKER`]): the
//! fixed runner-owned files `coord_mcp` writes at a session workdir's root —
//! the `.coord-mcp-status` breadcrumb, its atomic-replace temp file, and
//! `.mcp.json`. `fleet::ensure_repo_info_exclude` already lists them for the
//! primary checkouts the tree publisher walks, but that walk skips every repo
//! whose name does not start with `qontinui-` and every linked worktree, so a
//! breadcrumb there read as untracked and a session's closeout answered
//! `NOT_CLOSEABLE uncommitted` on a tree holding no session work. Excluding the
//! names where they are WRITTEN reaches every repository the runner writes
//! into. Those lines are never pruned (the names are fixed, so none goes
//! stale), and outside a work tree this entry point is silent: a breadcrumb in a
//! non-repo directory is normal, so it logs at `debug!` and writes nothing.

use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::provision_guard::TrackedPaths;

/// Header line written once above the provisioned-path entries in a repo's
/// `info/exclude`, so an operator can see who added them. Distinct from
/// `fleet::MANAGED_EXCLUDE_MARKER`, which brackets the fixed machine-local roster.
///
/// One block serves every provisioner — commands, skills AND subagent
/// definitions (`.claude/agents`) — although the text names only the first two.
/// The text is NOT updated to match: a block is found by exact string match on
/// this marker ([`in_blocks`], [`update_exclude`]), so a renamed marker would
/// strand every block already written on every box, its lines never pruned.
pub(crate) const PROVISIONED_EXCLUDE_MARKER: &str =
    "# qontinui-runner: provisioned .claude commands/skills (auto-excluded, per path)";

/// Header line written once above the runner-owned workdir artifacts
/// [`exclude_workdir_artifacts`] excludes (the coord-mcp breadcrumb, its temp
/// file, `.mcp.json`). Distinct from [`PROVISIONED_EXCLUDE_MARKER`], whose
/// blocks a provisioning pass prunes, so that prune can never reach these
/// lines; and from `fleet::MANAGED_EXCLUDE_MARKER`, which brackets the
/// unanchored roster the tree publisher writes into the primaries it walks.
pub(crate) const WORKDIR_ARTIFACT_EXCLUDE_MARKER: &str =
    "# qontinui-runner: coord-mcp workdir artifacts (auto-excluded where written)";

/// The end line of each block under [`PROVISIONED_EXCLUDE_MARKER`]. A block of an
/// older build has none.
pub(crate) const PROVISIONED_EXCLUDE_END: &str = "# qontinui-runner: end of provisioned paths";

/// How files that carry a mark say whose they are. Each question is about a file or
/// folder (the second path) under a provisioned root (the first).
#[derive(Clone, Copy)]
pub(crate) struct Owner {
    /// Is it still exactly what the runner wrote there? `false` also when that
    /// cannot be told. The third path is the root of this pass's own copy, when
    /// another worktree is asked about: the same bytes as there need no more look.
    pub(crate) is_ours: fn(&Path, &Path, Option<&Path>) -> bool,
    /// Did the runner ever write something there, whoever's it is now?
    pub(crate) was_ours: fn(&Path, &Path) -> bool,
}

/// True when both paths are regular files with the same bytes. Two sizes that
/// differ answer that without a read.
pub(crate) fn same_bytes(a: &Path, b: &Path) -> bool {
    let size = |path: &Path| {
        let meta = std::fs::symlink_metadata(path).ok()?;
        meta.is_file().then(|| meta.len())
    };
    size(a).is_some_and(|n| size(b) == Some(n))
        && std::fs::read(a).is_ok_and(|bytes| std::fs::read(b).is_ok_and(|other| bytes == other))
}

/// How long [`kept_elsewhere`] may look at files before it gives no answer. The
/// pass runs while a session starts. Comparing some thousand small files takes
/// well under a second; a slow mount must not hold the start up.
const ELSEWHERE_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Compute the exclude entries for one provisioning pass, relative to the
/// provisioned root (`.claude/commands`, `.claude/skills` or `.claude/agents`).
/// A trailing `/` marks a directory entry.
///
/// `written` are the paths the pass wrote, relative to that root (as the
/// provisioners compute them). A single-component path is a file entry; a
/// deeper path contributes its top-level directory, unless git tracks anything
/// under that directory, in which case the file itself is the entry.
fn entries_for(written: &[PathBuf], tracked: &TrackedPaths) -> Vec<String> {
    if !tracked.is_answered() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    for rel in written {
        if tracked.contains(rel) {
            continue;
        }
        let mut comps = rel.components();
        let Some(first) = comps.next() else { continue };
        let Some(first) = first.as_os_str().to_str() else {
            continue;
        };
        let file_entry = || rel.to_str().map(|s| s.replace('\\', "/"));
        if comps.next().is_none() {
            if let Some(s) = file_entry() {
                push(s);
            }
        } else if !tracked.tracks_any_under(Path::new(first)) {
            push(format!("{first}/"));
        } else if let Some(s) = file_entry() {
            push(s);
        }
    }
    out
}

/// Escape a repo-relative path for use as a literal, anchored gitignore
/// pattern: the glob metacharacters and the escape character itself. A path
/// holding a newline or carriage return cannot be written as one line at all
/// and yields `None`.
fn escape_pattern(path: &str) -> Option<String> {
    if path.contains('\n') || path.contains('\r') {
        return None;
    }
    let mut out = String::with_capacity(path.len() + 1);
    out.push('/');
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            out.push('\\');
        }
        out.push(c);
    }
    // A trailing space is stripped by git unless escaped.
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    Some(out)
}

/// Inverse of [`escape_pattern`] for the part after the anchor: drop each
/// escaping backslash.
fn unescape(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// True iff `line` (trimmed) is an anchored pattern under `root_pattern` (the
/// escaped, anchored provisioned root, ending in `/`) that this pass did NOT
/// produce and that is provably stale: the path it names, relative to `base`,
/// is tracked (a tracked file, or a directory with anything tracked beneath
/// it), absent from disk — which is also every path held back as
/// `RootVersioned` — or one of `disowned`: a path, relative to `base`, that
/// this pass held back as somebody else's file, so its line must not keep
/// hiding it although the file is present and untracked — or one that
/// `is_somebodys`. Only ever asked about lines inside this module's own marker
/// block (see [`update_exclude`]).
fn is_stale(
    line: &str,
    root_pattern: &str,
    current: &std::collections::HashSet<&str>,
    base: &Path,
    disowned: &[PathBuf],
    tracked: &TrackedPaths,
    is_somebodys: impl Fn(&Path) -> bool,
) -> bool {
    let Some(rest) = line.strip_prefix(root_pattern) else {
        return false;
    };
    if rest.is_empty() || current.contains(line) {
        return false;
    }
    // The runner only writes literal paths; a line with an unescaped glob
    // metacharacter is a person's pattern, never pruned.
    let mut escaped = false;
    for c in rest.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if matches!(c, '*' | '?' | '[') {
            return false;
        }
    }
    let rel = unescape(rest);
    let (rel_path, is_tracked) = match rel.strip_suffix('/') {
        Some(dir) => (Path::new(dir), tracked.tracks_any_under(Path::new(dir))),
        None => (Path::new(rel.as_str()), tracked.contains(Path::new(&rel))),
    };
    is_tracked
        || disowned.iter().any(|d| d == rel_path)
        || !base.join(rel_path).exists()
        || is_somebodys(rel_path)
}

/// Which of `entries` (as [`entries_for`] gives them, under `base`) somebody owns
/// at the same place in another worktree of this repository, and how many of the
/// entries were looked at in every worktree within `limit`. `prefix` is `base`
/// relative to its work tree.
///
/// A file is somebody's there when it exists and `owner` does not say it is the
/// runner's. That includes one a branch of another worktree tracks, if it has no
/// mark: then this worktree shows the runner's file as untracked.
fn kept_elsewhere(
    base: &Path,
    prefix: &str,
    entries: &[String],
    owner: Owner,
    limit: std::time::Duration,
) -> (Vec<PathBuf>, usize) {
    let deadline = std::time::Instant::now() + limit;
    let mut kept: Vec<PathBuf> = Vec::new();
    let listed =
        crate::provision_guard::run_bounded_git(base, &["worktree", "list", "--porcelain"])
            .map_err(|cause| cause.to_string())
            .and_then(|out| String::from_utf8(out).map_err(|e| e.to_string()));
    let listed = match listed {
        Ok(listed) => listed,
        Err(cause) => {
            warn!(
                base = %base.display(),
                %cause,
                "the repository's other worktrees could not be listed; no exclude line is added"
            );
            return (kept, 0);
        }
    };
    let here = base.canonicalize().ok();
    let others: Vec<PathBuf> = listed
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|worktree| Path::new(worktree).join(prefix))
        // Most worktrees never had a session, so they have no such folder.
        .filter(|there| there.is_dir() && there.canonicalize().ok() != here)
        .collect();
    for (looked_at, entry) in entries.iter().enumerate() {
        let relative = Path::new(entry.trim_end_matches('/'));
        for there in &others {
            if std::time::Instant::now() >= deadline {
                warn!(
                    base = %base.display(),
                    "looking at the repository's other worktrees took longer than {limit:?}; \
                     {looked_at} of {} path(s) get an exclude line",
                    entries.len()
                );
                // MUTANT E2: says that it looked everywhere.
                return (kept, entries.len());
            }
            let absent = matches!(
                std::fs::symlink_metadata(there.join(relative)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            if !absent && !(owner.is_ours)(there, relative, Some(base)) {
                kept.push(relative.to_path_buf());
                break;
            }
        }
    }
    (kept, entries.len())
}

/// Where `base`'s repository keeps its `info/exclude`, and `base`'s path
/// relative to the work tree root (`""` at the root, else ending in `/`).
/// `None` (logged at `warn!`, naming `writer`) when git could not answer —
/// callers only ask from inside a work tree, so any failure here is worth
/// seeing.
fn resolve_exclude(writer: &str, base: &Path) -> Option<(PathBuf, String)> {
    let stdout = match crate::provision_guard::run_bounded_git(
        base,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
            "--show-prefix",
        ],
    ) {
        Ok(stdout) => stdout,
        Err(cause) => {
            warn!(
                base = %base.display(),
                %cause,
                "{writer}: could not resolve the repository's info/exclude; \
                 nothing is excluded this pass"
            );
            return None;
        }
    };
    let Ok(text) = String::from_utf8(stdout) else {
        warn!(
            base = %base.display(),
            "{writer}: git rev-parse printed non-UTF-8 output; nothing excluded"
        );
        return None;
    };
    parse_git_path_answer(writer, base, &mut text.split('\n'))
}

/// Parse the `--git-path info/exclude` and `--show-prefix` lines of a
/// `git rev-parse --path-format=absolute` answer (the next two of `lines`)
/// into the exclude file and the prefix. The one parser for both entry points
/// ([`resolve_exclude`] and [`exclude_workdir_artifacts`]'s combined probe).
/// `None`, logged at `warn!` naming `writer`, when the path is not what the
/// flag promises.
fn parse_git_path_answer<'a>(
    writer: &str,
    base: &Path,
    lines: &mut impl Iterator<Item = &'a str>,
) -> Option<(PathBuf, String)> {
    let exclude = PathBuf::from(lines.next().map(str::trim_end).unwrap_or_default());
    let prefix = lines.next().map(str::trim_end).unwrap_or_default();
    // A git older than 2.31 does not know `--path-format` and ECHOES it on the
    // line where the path belongs, while still exiting 0. Accept only what the flag promises —
    // an absolute path ending in `info/exclude` — so such a git can never make
    // this write a relative file into the runner's own working directory.
    if !exclude.is_absolute() || !exclude.ends_with("info/exclude") {
        warn!(
            base = %base.display(),
            answer = %exclude.display(),
            "{writer}: git rev-parse did not return an absolute info/exclude \
             path (git older than 2.31?); nothing excluded"
        );
        return None;
    }
    Some((exclude, prefix.to_string()))
}

/// For each line of `text`: `None` outside `marker`'s blocks, otherwise whether its
/// block has an end line. A block goes from a `marker` line to the next comment
/// line. Only lines inside are candidates for pruning, so a person's own line
/// naming the same path, and another writer's block (including this module's other
/// marker), are never removed.
fn in_blocks(text: &str, marker: &str) -> Vec<Option<bool>> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut block = None;
    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with('#') {
            let end = lines.iter().skip(i + 1).find(|l| l.starts_with('#'));
            block = (*line == marker).then(|| end == Some(&PROVISIONED_EXCLUDE_END));
            out.push(None);
        } else {
            out.push(block);
        }
    }
    out
}

/// Bring `exclude_path` up to date: drop every line `stale` flags inside
/// `marker`'s blocks, and append every pattern of `patterns` not already
/// present as a whole (trimmed) line, under `marker`. Returns
/// `(appended, pruned)`. `marker` is [`PROVISIONED_EXCLUDE_MARKER`] for the
/// provisioners and [`WORKDIR_ARTIFACT_EXCLUDE_MARKER`] for the workdir
/// artifacts; each pass prunes only inside its own marker's blocks. `stale` is told
/// whether the line's block has an end line.
///
/// Holds [`crate::fleet::info_exclude_lock`] across the whole
/// read-modify-write, like every other in-process writer of an
/// `info/exclude` (the machine-local roster heal and the shared-branch
/// allocation block), so neither this pass nor theirs loses the other's edit.
/// The file is read through [`crate::fleet::read_info_exclude`]: one that
/// exists but cannot be read, or is not UTF-8, is an `Err` and is never
/// rewritten.
///
/// `stale` stats paths under the session cwd, which can sit on a slow mount,
/// so the whole block is judged from an unlocked read first and the locked
/// pass considers only the lines judged stale there (usually none). Each of
/// those is judged AGAIN under the lock before it is pruned, so a path a
/// concurrent pass re-created between the two reads keeps its line. A line
/// that appeared between the two reads was not judged and is kept; the next
/// pass judges it.
fn update_exclude(
    exclude_path: &Path,
    marker: &str,
    patterns: &[String],
    stale: impl Fn(&str, bool) -> bool,
) -> std::io::Result<(usize, usize)> {
    let judged_stale: std::collections::HashSet<String> = {
        let unlocked =
            crate::fleet::read_info_exclude(exclude_path).map_err(std::io::Error::other)?;
        unlocked
            .lines()
            .map(str::trim)
            .zip(in_blocks(&unlocked, marker))
            .filter(|(t, block)| block.is_some_and(|ended| stale(t, ended)))
            .map(|(t, _)| t.to_string())
            .collect()
    };
    let _excl = crate::fleet::info_exclude_lock();
    let existing = crate::fleet::read_info_exclude(exclude_path).map_err(std::io::Error::other)?;
    let mut kept: Vec<&str> = Vec::new();
    let mut pruned = 0usize;
    for (line, block) in existing.lines().zip(in_blocks(&existing, marker)) {
        let t = line.trim();
        if block.is_some_and(|ended| judged_stale.contains(t) && stale(t, ended)) {
            pruned += 1;
            continue;
        }
        kept.push(line);
    }
    let present: std::collections::HashSet<&str> = kept.iter().map(|l| l.trim()).collect();
    let missing: Vec<&String> = patterns
        .iter()
        .filter(|p| !present.contains(p.trim()))
        .collect();
    if missing.is_empty() && pruned == 0 {
        return Ok((0, 0));
    }
    let mut chunk = String::new();
    // Appended lines land at the END of the file, so they belong to this
    // module's block only if the last comment header there is its marker;
    // otherwise (no block yet, or another writer's block follows it) open a
    // new one, so later passes can still prune what they appended. A block of
    // provisioned paths is always a new one with its own end, so that what a
    // person appends next is no part of it.
    let ends = marker == PROVISIONED_EXCLUDE_MARKER && !missing.is_empty();
    let last_header = kept
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|t| t.starts_with('#'));
    if ends || (last_header != Some(marker) && !missing.is_empty()) {
        chunk.push_str(marker);
        chunk.push('\n');
    }
    for p in &missing {
        chunk.push_str(p);
        chunk.push('\n');
    }
    // MUTANT E1: a block has no end line.
    if let Some(parent) = exclude_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if pruned > 0 {
        // Rare: a whole-file rewrite, only when something went stale. The
        // exclude lock keeps every in-process writer out between the read and
        // the write; a writer in ANOTHER runner process can still append in
        // that window and lose it. The roster heal and this module re-add
        // their lines on their next pass. A shared-branch allocation block is
        // added once and is NOT re-added: its restore then reads the checkout
        // as Dirty and keeps it, which is the safe side.
        // A marker left with no entry under it (every line of its block was
        // pruned) is dropped too, with its end line, so repeated prunes do not pile
        // up headers.
        let mut lines: Vec<&str> = Vec::with_capacity(kept.len());
        let mut marker_dropped = false;
        for (i, line) in kept.iter().enumerate() {
            let is_empty_marker = line.trim() == marker
                && kept[i + 1..]
                    .iter()
                    .map(|l| l.trim())
                    .find(|t| !t.is_empty())
                    .is_none_or(|t| t.starts_with('#'));
            let is_its_end = marker_dropped && line.trim() == PROVISIONED_EXCLUDE_END;
            if line.trim().starts_with('#') {
                marker_dropped = is_empty_marker;
            }
            if !is_empty_marker && !is_its_end {
                lines.push(line);
            }
        }
        let mut out = lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        // Re-derive the marker decision against what is actually written.
        let last_header = lines
            .iter()
            .rev()
            .map(|l| l.trim())
            .find(|t| t.starts_with('#'));
        if !missing.is_empty() && last_header != Some(marker) && !chunk.starts_with(marker) {
            out.push_str(marker);
            out.push('\n');
        }
        out.push_str(&chunk);
        // Atomic replace: a concurrent `git status` never reads a truncated
        // file, and a crash mid-write cannot lose a person's lines.
        let tmp =
            exclude_path.with_file_name(format!("exclude.qontinui-tmp.{}", std::process::id()));
        std::fs::write(&tmp, out)?;
        if let Err(e) = std::fs::rename(&tmp, exclude_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    } else {
        // The common path appends, so it never drops another writer's lines.
        // Under the exclude lock no in-process whole-file rewrite (the roster
        // heal, the shared-branch block's add / remove / sweep, or a pruning
        // pass) can interleave with it; one in another runner process can
        // still drop it, and the next spawn re-adds it. Two concurrent appends
        // across processes can at worst repeat a line, which git ignores.
        if !existing.is_empty() && !existing.ends_with('\n') {
            chunk.insert(0, '\n');
        }
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(exclude_path)?;
        f.write_all(chunk.as_bytes())?;
    }
    Ok((missing.len(), pruned))
}

/// Exclude what one provisioning pass wrote under `base` (the provisioned root,
/// e.g. `<cwd>/.claude/skills`) from `git status` of the enclosing repository,
/// and prune lines under that root that this pass did not produce and that
/// name a now-tracked, absent or disowned path.
///
/// `written` are paths relative to `base`; `disowned` are paths relative to
/// `base` the pass held back because a person owns the file there (it kept an
/// operator-authored, edited or symlinked destination rather than overwrite
/// it), so a line an earlier pass wrote for one is pruned. A path in both is
/// treated as written. `owner` is how a file under `base` says whose it is, for the
/// kinds of file that can (see the module doc).
/// `tracked` is the probe the pass already ran over `base` BEFORE writing.
/// Best-effort: never panics, never propagates — see the module doc.
pub(crate) fn exclude_written_paths(
    provisioner: &str,
    base: &Path,
    written: &[PathBuf],
    disowned: &[PathBuf],
    tracked: &TrackedPaths,
    owner: Option<Owner>,
) {
    // Not answered: outside a work tree (nothing to exclude in), or an
    // unanswered probe inside one (nothing says what is tracked). The guard
    // already logged the latter.
    if !tracked.is_answered() {
        return;
    }
    let Some((exclude_path, prefix)) = resolve_exclude(provisioner, base) else {
        return;
    };
    // `base` is always a provisioned root below the work tree root, so the
    // prefix is never empty; refuse to prune against the bare `/` anchor if it
    // ever is.
    if prefix.is_empty() {
        return;
    }
    let Some(root_pattern) = escape_pattern(&prefix) else {
        return;
    };
    let mut entries = entries_for(written, tracked);
    let (elsewhere, looked_at) = match owner {
        Some(owner) if !entries.is_empty() => {
            kept_elsewhere(base, &prefix, &entries, owner, ELSEWHERE_LIMIT)
        }
        _ => (Vec::new(), entries.len()),
    };
    entries.truncate(looked_at);
    entries.retain(|e| {
        let relative = Path::new(e.trim_end_matches('/'));
        !elsewhere.iter().any(|k| k == relative)
    });
    let disowned = [disowned, &elsewhere].concat();
    let patterns: Vec<String> = entries
        .iter()
        .filter_map(|e| escape_pattern(&format!("{prefix}{e}")))
        .collect();
    // Trimmed, because `update_exclude` asks about trimmed lines; a pattern
    // ending in an escaped space would otherwise never match itself.
    let current: std::collections::HashSet<&str> = patterns.iter().map(|p| p.trim()).collect();
    match update_exclude(
        &exclude_path,
        PROVISIONED_EXCLUDE_MARKER,
        &patterns,
        |line, ended| {
            is_stale(
                line,
                &root_pattern,
                &current,
                base,
                &disowned,
                tracked,
                |path| {
                    owner.is_some_and(|o| {
                        !(o.is_ours)(base, path, None) && (ended || (o.was_ours)(base, path))
                    })
                },
            )
        },
    ) {
        Ok((0, 0)) => {}
        Ok((added, pruned)) => info!(
            "{provisioner}: excluded {added} provisioned path(s) from git status, pruned \
             {pruned} line(s) this pass no longer writes, in {}",
            exclude_path.display()
        ),
        Err(e) => warn!(
            "{provisioner}: could not record provisioned paths in {} ({e}) — \
             continuing; the checkout may read dirty with untracked .claude paths",
            exclude_path.display()
        ),
    }
}

/// Keep the temporary files of an atomic write
/// ([`crate::fleet_agents::temp_file_beside`]) under `base` out of `git status`.
/// A pass removes its own; one that a crash leaves behind stays on disk.
///
/// The provisioners call this BEFORE their first write, so the line is there when
/// the crash comes. It is a pattern of its own rather than one path per file: it
/// also holds inside a skill folder that loses its line because the user edited
/// the skill. [`is_stale`] never prunes a pattern. Best-effort, like
/// [`exclude_written_paths`].
pub(crate) fn hide_temp_files(provisioner: &str, base: &Path, tracked: &TrackedPaths) {
    if !tracked.is_answered() {
        return;
    }
    let Some((exclude_path, prefix)) = resolve_exclude(provisioner, base) else {
        return;
    };
    let Some(root) = escape_pattern(&prefix).filter(|_| !prefix.is_empty()) else {
        return;
    };
    let random = "?".repeat(crate::fleet_agents::TEMP_RANDOM_LEN);
    let pattern = format!("{root}**/.*.{random}.tmp");
    if let Err(e) = update_exclude(
        &exclude_path,
        PROVISIONED_EXCLUDE_MARKER,
        &[pattern],
        |_, _| false,
    ) {
        warn!(
            "{provisioner}: could not exclude temporary files in {} ({e}); continuing",
            exclude_path.display()
        );
    }
}

/// What one [`exclude_workdir_artifacts`] call did. Callers ignore it (the
/// entry point is best-effort and has already logged); it exists so tests can
/// tell a refusal from a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkdirExclude {
    /// Nothing was written, for the reason given.
    Skipped(WorkdirExcludeSkip),
    /// The exclude file holds every wanted line; `n` of them were appended by
    /// this call (`0` when all were already present).
    Excluded(usize),
    /// Inside a work tree, but the exclude file could not be resolved, read or
    /// written (logged at `warn!`).
    Failed,
}

/// Why [`exclude_workdir_artifacts`] wrote nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkdirExcludeSkip {
    /// `workdir` is empty, which `git -C` would read as the RUNNER's own cwd.
    EmptyWorkdir,
    /// No pattern was a usable literal root entry name.
    NoUsablePattern,
    /// `workdir` is in no work tree (a plain directory, a bare repository, a
    /// `.git` directory), or git did not answer which.
    NotAWorkTree,
    /// Every name is tracked (or every glob's base is), so no line is owed.
    AllTracked,
}

/// True iff `pattern` holds a gitignore glob metacharacter.
fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// May `name` be written raw after the anchor as one exclude line naming an
/// entry at the workdir root? Not empty, one path component, no escape
/// character, no line break, and no trailing space (git strips one).
fn is_root_entry_pattern(name: &str) -> bool {
    !name.is_empty() && !name.ends_with(' ') && !name.contains(['/', '\\', '\n', '\r'])
}

/// Exclude the runner-owned files `writer` puts at `workdir`'s root from the
/// enclosing repository's `git status`.
///
/// `patterns` are entry names at `workdir`'s root, written RAW after the
/// anchor: a literal file name (`.coord-mcp-status`, `.mcp.json`), or a glob
/// companion of one (`.coord-mcp-status.tmp-*`). A glob's BASE is the longest
/// literal in the same call that it starts with, and the glob follows that
/// base's tracked answer; a glob with no base in the call gets no line, since
/// nothing says whether what it matches is tracked.
///
/// In order:
///
/// 1. **Work-tree check and resolve, in one spawn.** One bounded
///    `git rev-parse --is-inside-work-tree --path-format=absolute --git-path
///    info/exclude --show-prefix`. Its first line must be `true`: `ls-files`
///    alone answers a bare repository or a `.git` directory with an empty,
///    successful listing, which would read as "nothing tracked" and write a
///    line into a repository with no work tree. Anything else is
///    [`WorkdirExcludeSkip::NotAWorkTree`], logged at `debug!`. The next two
///    lines are the exclude file and the prefix, parsed as in
///    [`resolve_exclude`] (same git-older-than-2.31 echo guard): a linked
///    worktree writes its COMMON dir's `info/exclude`. An empty prefix is
///    allowed here, unlike [`exclude_written_paths`]: these files sit at the
///    session cwd by construction, which is often the work-tree root.
/// 2. **Tracked check, path-limited.** One bounded
///    `git --literal-pathspecs ls-files -z -- <literals>` under `workdir`. It
///    costs only as much as the names asked about, rather than listing the
///    whole index as [`TrackedPaths::probe`] does, because it runs on every
///    breadcrumb write and every 5-minute breadcrumb refresh. If git does not
///    answer — `workdir` is in no work tree, or git timed out — nothing is
///    written and the miss is logged at `debug!`, never `warn!`: a breadcrumb
///    in a non-repo directory is normal, and would otherwise warn every refresh.
///    A name git tracks (or tracks anything beneath) gets no line.
/// 3. **Anchor without escaping the pattern.** Only the prefix goes through
///    [`escape_pattern`] (`/` for an empty prefix); the pattern is appended
///    raw, because escaping `.coord-mcp-status.tmp-*` would write a line that
///    matches no temp file.
/// 4. **Append** under [`WORKDIR_ARTIFACT_EXCLUDE_MARKER`] with no prune: these
///    are fixed runner names, so no line of this block ever goes stale.
///
/// Best-effort: never panics, never propagates, never fails its caller. The
/// returned [`WorkdirExclude`] says what happened; callers may ignore it.
pub(crate) fn exclude_workdir_artifacts(
    writer: &str,
    workdir: &Path,
    patterns: &[&str],
) -> WorkdirExclude {
    use WorkdirExcludeSkip::*;
    // `git -C ""` would run in the RUNNER's own working directory.
    if workdir.as_os_str().is_empty() {
        return WorkdirExclude::Skipped(EmptyWorkdir);
    }
    let usable: Vec<&str> = patterns
        .iter()
        .copied()
        .filter(|p| is_root_entry_pattern(p))
        .collect();
    let literals: Vec<&str> = usable.iter().copied().filter(|p| !is_glob(p)).collect();
    if literals.is_empty() {
        return WorkdirExclude::Skipped(NoUsablePattern);
    }
    // ONE rev-parse answers both "is this a work tree?" and "where is its
    // exclude file, and what is the prefix?". An error can never read `true`,
    // so one comparison covers both the refusal and the no-repo arm.
    let answer = match crate::provision_guard::run_bounded_git(
        workdir,
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
            "--show-prefix",
        ],
    ) {
        // Not lossy: a replacement character in the path would still pass the
        // absolute-path guard and send the write somewhere that is not the
        // repository's exclude file.
        Ok(out) => match String::from_utf8(out) {
            Ok(text) => text,
            Err(_) => {
                warn!(
                    workdir = %workdir.display(),
                    "{writer}: git rev-parse printed non-UTF-8 output; nothing excluded"
                );
                return WorkdirExclude::Failed;
            }
        },
        Err(cause) => cause.to_string(),
    };
    let mut lines = answer.split('\n');
    let in_work_tree = lines.next().map(str::trim).unwrap_or_default();
    if in_work_tree != "true" {
        debug!(
            workdir = %workdir.display(),
            answer = %in_work_tree,
            "{writer}: not inside a work tree (or git did not answer); nothing excluded"
        );
        return WorkdirExclude::Skipped(NotAWorkTree);
    }
    let Some((exclude_path, prefix)) = parse_git_path_answer(writer, workdir, &mut lines) else {
        return WorkdirExclude::Failed;
    };
    let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--"];
    args.extend(literals.iter().copied());
    let listed = match crate::provision_guard::run_bounded_git(workdir, &args) {
        Ok(stdout) => stdout,
        Err(cause) => {
            debug!(
                workdir = %workdir.display(),
                %cause,
                "{writer}: git did not answer which workdir artifacts are tracked \
                 (no work tree here, or git timed out); nothing excluded"
            );
            return WorkdirExclude::Skipped(NotAWorkTree);
        }
    };
    let listed = String::from_utf8_lossy(&listed);
    let tracked: Vec<&str> = listed.split('\0').filter(|e| !e.is_empty()).collect();
    let is_tracked = |name: &str| {
        tracked
            .iter()
            .any(|e| *e == name || e.strip_prefix(name).is_some_and(|r| r.starts_with('/')))
    };
    let base_of = |glob: &str| {
        literals
            .iter()
            .copied()
            .filter(|l| glob.len() > l.len() && glob.starts_with(l))
            .max_by_key(|l| l.len())
    };
    let wanted: Vec<&str> = usable
        .iter()
        .copied()
        .filter(|p| {
            if is_glob(p) {
                base_of(p).is_some_and(|base| !is_tracked(base))
            } else {
                !is_tracked(p)
            }
        })
        .collect();
    if wanted.is_empty() {
        return WorkdirExclude::Skipped(AllTracked);
    }
    let Some(anchor) = escape_pattern(&prefix) else {
        debug!(
            workdir = %workdir.display(),
            "{writer}: the work-tree prefix cannot be written as one exclude line; \
             nothing excluded"
        );
        return WorkdirExclude::Failed;
    };
    let lines: Vec<String> = wanted.iter().map(|p| format!("{anchor}{p}")).collect();
    match update_exclude(
        &exclude_path,
        WORKDIR_ARTIFACT_EXCLUDE_MARKER,
        &lines,
        |_, _| false,
    ) {
        Ok((0, _)) => WorkdirExclude::Excluded(0),
        Ok((added, _)) => {
            info!(
                "{writer}: excluded {added} runner-written workdir artifact(s) from git \
                 status in {}",
                exclude_path.display()
            );
            WorkdirExclude::Excluded(added)
        }
        Err(e) => {
            warn!(
                "{writer}: could not record runner-written workdir artifacts in {} ({e}) — \
                 continuing; the checkout may read dirty with them",
                exclude_path.display()
            );
            WorkdirExclude::Failed
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Linked-worktree fixtures shared by this module's tests and by the tests
    //! that enter through `coord_mcp`'s writers, so both build the same shape.

    use std::path::{Path, PathBuf};

    use crate::provision_guard::test_support::{git_add, git_commit, git_init};

    /// `<root>/main`, a repo with one commit, and `<root>/wt`, a detached
    /// linked worktree of it whose `.git` is a FILE. Returns `(main, wt)`.
    pub(crate) fn linked_worktree(root: &Path) -> (PathBuf, PathBuf) {
        let main = root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git_init(&main);
        let readme = main.join("README");
        std::fs::write(&readme, "x\n").unwrap();
        git_add(&main, &readme);
        git_commit(&main, "init");
        let wt = root.join("wt");
        let ok = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(&main)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&wt)
            .output()
            .expect("run git worktree add")
            .status
            .success();
        assert!(ok, "git worktree add should succeed");
        assert!(
            wt.join(".git").is_file(),
            "a linked worktree's .git is a file"
        );
        (main, wt)
    }

    /// `git status --porcelain --untracked-files=all` in `dir`.
    pub(crate) fn porcelain(dir: &Path) -> String {
        let out = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .expect("run git status");
        assert!(
            out.status.success(),
            "git status failed in {}",
            dir.display()
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// The lines of `repo`'s own `.git/info/exclude` (the common dir's, for a
    /// primary checkout), or none when it does not exist.
    pub(crate) fn exclude_lines(repo: &Path) -> Vec<String> {
        std::fs::read_to_string(repo.join(".git").join("info").join("exclude"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The entries of the `marker` blocks among `lines`: every line after a
    /// `marker` line up to the next comment line.
    pub(crate) fn block_entries(lines: &[String], marker: &str) -> Vec<String> {
        let mut in_block = false;
        let mut out = Vec::new();
        for l in lines {
            if l.starts_with('#') {
                in_block = l == marker;
            } else if in_block {
                out.push(l.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{block_entries, linked_worktree};
    use super::*;
    use crate::provision_guard::test_support::{assert_not_in_any_repo, git_add, git_init};

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn untracked(dir: &Path) -> String {
        super::test_support::porcelain(dir)
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn exclude_lines(repo: &Path) -> Vec<String> {
        super::test_support::exclude_lines(repo)
    }

    /// Provision-shaped fixture: write `files` (relative to `base`), probe as
    /// the provisioners do BEFORE writing, then exclude what was written.
    fn provision(base: &Path, files: &[&str]) {
        let tracked = TrackedPaths::probe(base);
        let mut written = Vec::new();
        for f in files {
            write(&base.join(f), "x\n");
            written.push(PathBuf::from(f));
        }
        exclude_written_paths("test", base, &written, &[], &tracked, None);
    }

    #[test]
    fn a_written_path_is_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let commands = tmp.path().join(".claude").join("commands");
        let skills = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::create_dir_all(&skills).unwrap();

        provision(&commands, &["gate.md"]);
        provision(&skills, &["preflight/SKILL.md", "preflight/run.sh"]);

        let lines = exclude_lines(tmp.path());
        assert!(
            lines.contains(&"/.claude/commands/gate.md".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/skills/preflight/".to_string()),
            "{lines:?}"
        );
        assert!(lines.contains(&PROVISIONED_EXCLUDE_MARKER.to_string()));
        assert_eq!(
            untracked(tmp.path()),
            "",
            "the provisioned paths no longer read dirty"
        );
    }

    #[test]
    fn a_second_provision_adds_no_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let commands = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();

        provision(&commands, &["gate.md", "policy.md"]);
        let first = exclude_lines(tmp.path());
        provision(&commands, &["gate.md", "policy.md"]);
        assert_eq!(
            exclude_lines(tmp.path()),
            first,
            "a second pass appends nothing"
        );
        let marker_count = first
            .iter()
            .filter(|l| *l == PROVISIONED_EXCLUDE_MARKER)
            .count();
        assert_eq!(marker_count, 1);
    }

    #[test]
    fn a_tracked_path_is_never_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let commands = tmp.path().join(".claude").join("commands");
        let skills = tmp.path().join(".claude").join("skills");
        // A tracked command, and a skill directory holding one tracked file.
        let tracked_cmd = commands.join("gate.md");
        write(&tracked_cmd, "repo's own\n");
        git_add(tmp.path(), &tracked_cmd);
        let tracked_skill_file = skills.join("launch-kit").join("SKILL.md");
        write(&tracked_skill_file, "repo's own\n");
        git_add(tmp.path(), &tracked_skill_file);

        // Even if a pass reports them written (a tracked-but-deleted path is
        // rewritten by the provisioners), no line may name them.
        provision(&commands, &["gate.md", "policy.md"]);
        provision(&skills, &["launch-kit/SKILL.md", "launch-kit/helper.sh"]);

        let lines = exclude_lines(tmp.path());
        assert!(
            !lines.contains(&"/.claude/commands/gate.md".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/commands/policy.md".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l == "/.claude/skills/launch-kit/"),
            "a directory holding a tracked file is never excluded whole: {lines:?}"
        );
        assert!(!lines.contains(&"/.claude/skills/launch-kit/SKILL.md".to_string()));
        assert!(lines.contains(&"/.claude/skills/launch-kit/helper.sh".to_string()));

        // A human's new file beside the tracked skill still shows.
        write(&skills.join("launch-kit").join("notes.md"), "mine\n");
        assert!(untracked(tmp.path()).contains("notes.md"));
    }

    #[test]
    fn a_line_that_went_stale_is_pruned_and_a_persons_own_line_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let skills = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        provision(&skills, &["preflight/SKILL.md"]);
        assert!(exclude_lines(tmp.path()).contains(&"/.claude/skills/preflight/".to_string()));

        // Another writer's block follows ours, then a person's own line.
        let exclude = tmp.path().join(".git").join("info").join("exclude");
        let mut text = std::fs::read_to_string(&exclude).unwrap();
        text.push_str("# someone else\n/.claude/skills/preflight/\n");
        std::fs::write(&exclude, text).unwrap();

        // The repo starts tracking the skill (a pull vendored it).
        // `-f`: the path is currently excluded, which is the point.
        git(
            tmp.path(),
            &["add", "-f", ".claude/skills/preflight/SKILL.md"],
        );
        provision(&skills, &["preflight/SKILL.md", "preflight/run.sh"]);

        let lines = exclude_lines(tmp.path());
        let dir_lines = lines
            .iter()
            .filter(|l| *l == "/.claude/skills/preflight/")
            .count();
        assert_eq!(
            dir_lines, 1,
            "ours is pruned, the person's is kept: {lines:?}"
        );
        let pos = |needle: &str| lines.iter().position(|l| l == needle).unwrap();
        assert!(
            pos("/.claude/skills/preflight/") > pos("# someone else"),
            "the surviving directory line is the person's: {lines:?}"
        );
        // The untracked helper is now excluded per file, inside a block of ours.
        let helper = pos("/.claude/skills/preflight/run.sh");
        assert_eq!(lines[helper - 1], PROVISIONED_EXCLUDE_MARKER, "{lines:?}");
        // The emptied first block's marker is dropped, not left as an orphan.
        let markers = lines
            .iter()
            .filter(|l| *l == PROVISIONED_EXCLUDE_MARKER)
            .count();
        assert_eq!(markers, 1, "{lines:?}");
        assert!(
            !exclude
                .with_file_name(format!("exclude.qontinui-tmp.{}", std::process::id()))
                .exists(),
            "the atomic-replace temp file is renamed away"
        );
    }

    /// A commands pass prunes only under its own root, and only on positive
    /// evidence: a line for a command it did not write this pass is dropped
    /// when that file is ABSENT, kept when the file is still on disk untracked
    /// (another account's override-only command), and the skills lines in the
    /// same marker block are never touched.
    #[test]
    fn a_pass_prunes_only_absent_or_tracked_paths_under_its_own_root() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let commands = tmp.path().join(".claude").join("commands");
        let skills = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        provision(&commands, &["gate.md", "acct-only.md", "gone.md"]);
        provision(&skills, &["preflight/SKILL.md"]);

        // Next pass writes only gate.md: acct-only.md stays on disk (another
        // account's command), gone.md is absent (held back).
        std::fs::remove_file(commands.join("gone.md")).unwrap();
        // A person's glob appended at the end of the file lands inside the
        // runner's block; it names no literal path and is never pruned.
        let exclude = tmp.path().join(".git").join("info").join("exclude");
        let mut text = std::fs::read_to_string(&exclude).unwrap();
        text.push_str("/.claude/commands/*.tmp\n");
        std::fs::write(&exclude, text).unwrap();
        provision(&commands, &["gate.md"]);

        let lines = exclude_lines(tmp.path());
        assert!(
            lines.contains(&"/.claude/commands/gate.md".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/commands/acct-only.md".to_string()),
            "an untracked file still on disk keeps its line: {lines:?}"
        );
        assert!(
            !lines.contains(&"/.claude/commands/gone.md".to_string()),
            "an absent path loses its line: {lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/skills/preflight/".to_string()),
            "a commands pass never touches skills lines: {lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/commands/*.tmp".to_string()),
            "a person's glob line is kept: {lines:?}"
        );
        assert_eq!(untracked(tmp.path()), "");
    }

    /// A DISOWNED path loses its line although the file is still present and
    /// untracked: the pass kept a person's file at a provisioned name rather
    /// than overwrite it, so the line an earlier pass wrote must stop hiding
    /// it. Only under the pass's own root: the same name under another root
    /// keeps its line. A present, untracked file this pass did not write and
    /// did not disown keeps its line as before, and a path both written and
    /// disowned keeps its line (written wins).
    #[test]
    fn a_disowned_path_loses_its_line_while_present() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let agents = tmp.path().join(".claude").join("agents");
        let commands = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::create_dir_all(&commands).unwrap();
        provision(&agents, &["edited.md", "untouched.md", "rewritten.md"]);
        provision(&commands, &["edited.md"]);
        let first = exclude_lines(tmp.path());
        for line in [
            "/.claude/agents/edited.md",
            "/.claude/agents/untouched.md",
            "/.claude/agents/rewritten.md",
            "/.claude/commands/edited.md",
        ] {
            assert!(first.contains(&line.to_string()), "{line}: {first:?}");
        }

        // A person edits edited.md; the next pass keeps and disowns it,
        // rewrites rewritten.md, and leaves untouched.md alone.
        std::fs::write(agents.join("edited.md"), "mine\n").unwrap();
        let tracked = TrackedPaths::probe(&agents);
        exclude_written_paths(
            "test",
            &agents,
            &[PathBuf::from("rewritten.md")],
            &[PathBuf::from("edited.md"), PathBuf::from("rewritten.md")],
            &tracked,
            None,
        );

        let lines = exclude_lines(tmp.path());
        assert!(
            !lines.contains(&"/.claude/agents/edited.md".to_string()),
            "a disowned path loses its line: {lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/agents/untouched.md".to_string()),
            "an undisowned runner file still on disk keeps its line: {lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/agents/rewritten.md".to_string()),
            "a path this pass wrote keeps its line even if also disowned: {lines:?}"
        );
        assert!(
            lines.contains(&"/.claude/commands/edited.md".to_string()),
            "disowning is confined to the pass's own root: {lines:?}"
        );
        assert_eq!(
            untracked(tmp.path()),
            "?? .claude/agents/edited.md\n",
            "the person's edit is visible again"
        );
    }

    /// The look at the other worktrees finds the file somebody changed there, and
    /// says so when it did not get through or git did not answer: then the pass
    /// adds no line and takes none away.
    #[test]
    fn an_unfinished_look_at_other_worktrees_adds_no_line() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, linked) = linked_worktree(tmp.path());
        let prefix = ".claude/commands/";
        let [here, there] = [&main, &linked].map(|w| w.join(prefix));
        for name in ["a.md", "b.md"] {
            write(&here.join(name), "runner\n");
            write(&there.join(name), "runner\n");
        }
        write(&there.join("b.md"), "mine\n");
        let owner = Owner {
            is_ours: |root, rel, _| {
                std::fs::read_to_string(root.join(rel)).is_ok_and(|t| t == "runner\n")
            },
            was_ours: |_, _| true,
        };
        let entries = ["a.md", "b.md", "c.md"].map(str::to_string);
        let look = |base: &Path, limit| kept_elsewhere(base, prefix, &entries, owner, limit);

        assert_eq!(
            look(&here, ELSEWHERE_LIMIT),
            (vec![PathBuf::from("b.md")], 3)
        );
        assert_eq!(look(&here, std::time::Duration::ZERO), (vec![], 0));
        let no_repo = tmp.path().join("plain");
        std::fs::create_dir_all(&no_repo).unwrap();
        assert_not_in_any_repo(&no_repo);
        assert_eq!(look(&no_repo, ELSEWHERE_LIMIT), (vec![], 0));

        // The whole pass: a line for what is the runner's in both, none otherwise.
        let tracked = TrackedPaths::probe(&here);
        let a = [PathBuf::from("a.md")];
        exclude_written_paths("test", &here, &a, &[], &tracked, Some(owner));
        let line = format!("/{prefix}a.md");
        assert!(exclude_lines(&main).contains(&line));
        write(&there.join("a.md"), "mine\n");
        exclude_written_paths("test", &here, &a, &[], &tracked, Some(owner));
        assert!(!exclude_lines(&main).contains(&line));
    }

    /// What a person appends to the file falls outside the runner's block: no pass
    /// takes their line away, although the file it names is not the runner's. Their
    /// line in a block of an older build, which has no end, goes only for a name the
    /// runner once wrote.
    #[test]
    fn a_line_a_person_appends_stays() {
        let owner = Owner {
            is_ours: |_, rel, _| rel == Path::new("a.md"),
            was_ours: |_, rel| rel == Path::new("once.md"),
        };
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let commands = tmp.path().join(".claude").join("commands");
        for name in ["a.md", "private.md", "once.md"] {
            write(&commands.join(name), "x\n");
        }
        let exclude = tmp.path().join(".git").join("info").join("exclude");
        let tracked = TrackedPaths::probe(&commands);
        let pass = || {
            let a = [PathBuf::from("a.md")];
            exclude_written_paths("test", &commands, &a, &[], &tracked, Some(owner));
            exclude_lines(tmp.path())
        };
        let [private, once] = ["private.md", "once.md"].map(|n| format!("/.claude/commands/{n}"));

        pass();
        let mut text = std::fs::read_to_string(&exclude).unwrap();
        text.push_str(&format!("{private}\n{once}\n"));
        write(&exclude, &text);
        let lines = pass();
        assert!(
            lines.contains(&private) && lines.contains(&once),
            "{lines:?}"
        );

        let old_block = format!("{PROVISIONED_EXCLUDE_MARKER}\n{once}\n{private}\n");
        write(&exclude, &old_block);
        let lines = pass();
        assert!(
            lines.contains(&private) && !lines.contains(&once),
            "{lines:?}"
        );
        assert_eq!(pass(), lines, "a second pass changes nothing");
    }

    #[test]
    fn a_human_authored_sibling_skill_still_shows_in_status() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let skills = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        provision(&skills, &["preflight/SKILL.md"]);
        write(&skills.join("my-new-skill").join("SKILL.md"), "mine\n");
        let status = untracked(tmp.path());
        assert!(status.contains("my-new-skill"), "{status}");
        assert!(!status.contains("preflight"), "{status}");
    }

    #[test]
    fn a_non_git_cwd_is_a_no_op() {
        let tmp = tempfile::tempdir().unwrap();
        assert_not_in_any_repo(tmp.path());
        let commands = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        provision(&commands, &["gate.md"]);
        assert!(
            !tmp.path().join(".git").exists(),
            "nothing git-shaped is created"
        );
        assert!(commands.join("gate.md").exists());
    }

    #[test]
    fn a_subdirectory_cwd_is_anchored_at_its_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let commands = tmp.path().join("sub").join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        provision(&commands, &["gate.md"]);
        assert!(exclude_lines(tmp.path()).contains(&"/sub/.claude/commands/gate.md".to_string()));
        assert_eq!(untracked(tmp.path()), "");
    }

    #[test]
    fn a_linked_worktree_writes_the_common_exclude() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, wt) = linked_worktree(tmp.path());

        let commands = wt.join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        provision(&commands, &["gate.md"]);

        assert!(exclude_lines(&main).contains(&"/.claude/commands/gate.md".to_string()));
        assert_eq!(untracked(&wt), "", "the linked worktree reads clean");
    }

    #[test]
    fn an_unknown_probe_excludes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert_not_in_any_repo(tmp.path());
        // A broken `.git` file: the probe fails INSIDE a repository.
        std::fs::write(
            tmp.path().join(".git"),
            b"gitdir: /nonexistent/qontinui-provision-exclude-test\n",
        )
        .unwrap();
        let commands = tmp.path().join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        let tracked = TrackedPaths::probe(&commands);
        assert!(tracked.is_unknown_in_repo());
        assert!(entries_for(&[PathBuf::from("a.md")], &tracked).is_empty());

        // The default (never probed) is unanswered too.
        assert!(entries_for(&[PathBuf::from("a.md")], &TrackedPaths::default()).is_empty());

        // An answered, empty probe does produce entries.
        let repo = tempfile::tempdir().unwrap();
        git_init(repo.path());
        let answered = TrackedPaths::probe(repo.path());
        assert!(answered.is_answered());
        assert_eq!(
            entries_for(
                &[
                    PathBuf::from("a.md"),
                    PathBuf::from("s/SKILL.md"),
                    PathBuf::from("s/x.sh")
                ],
                &answered
            ),
            vec!["a.md".to_string(), "s/".to_string()]
        );
    }

    #[test]
    fn patterns_are_anchored_and_escaped() {
        assert_eq!(
            escape_pattern(".claude/commands/a.md").unwrap(),
            "/.claude/commands/a.md"
        );
        assert_eq!(
            escape_pattern("x/a*b?[c]\\").unwrap(),
            "/x/a\\*b\\?\\[c]\\\\"
        );
        assert_eq!(escape_pattern("a ").unwrap(), "/a\\ ");
        assert!(escape_pattern("a\nb").is_none());
    }

    /// The update's read-modify-write runs under
    /// [`crate::fleet::info_exclude_lock`]: a line another writer appends while
    /// holding the lock survives this update's whole-file prune rewrite. A
    /// writer that read the file before taking the lock would rewrite from
    /// that stale read and drop the appended line. (The 300 ms hold lets the
    /// writer thread reach the lock; on a box too loaded to schedule it in
    /// that window a lock-free regression could pass one run, but correct
    /// code never fails.)
    #[test]
    fn a_line_appended_under_the_lock_survives_a_prune_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let exclude = tmp.path().join("info").join("exclude");
        let seeded = format!("# a person's own line\n{PROVISIONED_EXCLUDE_MARKER}\n/gone\n");
        write(&exclude, &seeded);

        let held = crate::fleet::info_exclude_lock();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let writer = {
            let exclude = exclude.clone();
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                update_exclude(&exclude, PROVISIONED_EXCLUDE_MARKER, &[], |line, _| {
                    line == "/gone"
                })
            })
        };
        started_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            seeded,
            "nothing is written while another writer holds the exclude lock"
        );
        // Another writer's edit, made under the lock.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&exclude)
                .unwrap();
            f.write_all(b"# another writer\n/foreign\n").unwrap();
        }
        drop(held);

        assert_eq!(writer.join().unwrap().unwrap(), (0, 1));
        let lines: Vec<String> = std::fs::read_to_string(&exclude)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            lines,
            vec![
                "# a person's own line".to_string(),
                "# another writer".to_string(),
                "/foreign".to_string(),
            ],
            "the stale line is pruned (and its empty marker with it) and the line \
             appended under the lock survives"
        );
    }

    /// A file that cannot be read faithfully is refused, never rewritten:
    /// content that is not UTF-8 is left byte-identical. (It was refused before
    /// `read_info_exclude` too; this guards against a lossy or empty-string
    /// fallback, under which the prune would rewrite the file.)
    #[test]
    fn a_non_utf8_exclude_is_left_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let exclude = tmp.path().join("info").join("exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        let bytes = b"# mine\n/keep\xff\n".to_vec();
        std::fs::write(&exclude, &bytes).unwrap();
        let res = update_exclude(
            &exclude,
            PROVISIONED_EXCLUDE_MARKER,
            &["/.claude/commands/gate.md".to_string()],
            |_, _| true,
        );
        assert!(res.is_err(), "{res:?}");
        assert_eq!(std::fs::read(&exclude).unwrap(), bytes);
    }

    /// A line judged stale from the unlocked read is judged again under the
    /// lock: if its path came back in between (a concurrent pass re-wrote the
    /// file and found the line already present), the line is kept.
    #[test]
    fn a_line_whose_path_came_back_before_the_lock_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let exclude = tmp.path().join("info").join("exclude");
        let seeded = format!("{PROVISIONED_EXCLUDE_MARKER}\n/back\n");
        write(&exclude, &seeded);
        // Stale at the unlocked judgement, present again by the locked one.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let res = update_exclude(&exclude, PROVISIONED_EXCLUDE_MARKER, &[], |line, _| {
            line == "/back" && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        });
        assert_eq!(res.unwrap(), (0, 0));
        assert_eq!(std::fs::read_to_string(&exclude).unwrap(), seeded);
    }

    /// The cross-module contract with the shared-branch allocation block
    /// (`agent_worktree::shared_branch_restore`): this module's prune rewrite
    /// (which also turns CRLF into LF) keeps that block intact, and that
    /// block's byte-exact removal leaves this module's lines alone.
    #[test]
    fn a_prune_keeps_a_shared_branch_block_and_its_removal_keeps_these_lines() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let exclude = tmp.path().join(".git").join("info").join("exclude");
        write(&exclude, "# mine\r\n/keep\r\n");
        let commands = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();

        provision(&commands, &["a.md", "b.md"]);
        crate::agent_worktree::shared_branch_restore::add_allocation_excludes_for_test(
            tmp.path(),
            "agent/x",
        );
        let with_block = std::fs::read_to_string(&exclude).unwrap();
        assert!(with_block.contains("agent/x"), "{with_block:?}");

        // b.md goes away, so the next pass prunes its line: a whole-file rewrite.
        std::fs::remove_file(commands.join("b.md")).unwrap();
        let tracked = TrackedPaths::probe(&commands);
        exclude_written_paths(
            "test",
            &commands,
            &[PathBuf::from("a.md")],
            &[],
            &tracked,
            None,
        );
        let pruned = std::fs::read_to_string(&exclude).unwrap();
        assert!(!pruned.contains("/.claude/commands/b.md"), "{pruned:?}");
        assert!(pruned.contains("/.claude/commands/a.md"), "{pruned:?}");
        // The shared-branch block came through the rewrite whole: both its
        // bracketing lines and every entry, now LF-terminated.
        let pruned_lines: Vec<&str> = pruned.lines().collect();
        assert_eq!(
            pruned_lines
                .iter()
                .filter(|l| l.contains("agent/x"))
                .count(),
            2,
            "begin and end lines survive the prune: {pruned:?}"
        );
        for entry in [".claude/commands/", ".claude/skills/", ".claude/agents/"] {
            assert!(
                pruned_lines.contains(&entry),
                "{entry} survives: {pruned:?}"
            );
        }
        assert!(
            !pruned.contains('\r'),
            "the prune rewrite is LF: {pruned:?}"
        );

        crate::agent_worktree::shared_branch_restore::remove_allocation_excludes(
            tmp.path(),
            "agent/x",
        );
        let lines = exclude_lines(tmp.path());
        assert!(
            !lines.iter().any(|l| l.contains("agent/x")),
            "the block is removed whole: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l == ".claude/commands/"),
            "the block's entries leave with it: {lines:?}"
        );
        assert_eq!(
            lines,
            vec![
                "# mine".to_string(),
                "/keep".to_string(),
                PROVISIONED_EXCLUDE_MARKER.to_string(),
                "/.claude/commands/a.md".to_string(),
                PROVISIONED_EXCLUDE_END.to_string(),
            ]
        );
    }

    // -----------------------------------------------------------------------
    // `exclude_workdir_artifacts`: the coord-mcp files at a workdir's root.
    // The call-site tests (the breadcrumb and `.mcp.json` writers) live in
    // `coord_mcp::workdir_artifact_exclude_tests`, entered through those
    // writers; these pin the helper's own rules.
    // -----------------------------------------------------------------------

    const CRUMB: &str = crate::coord_mcp::COORD_MCP_STATUS_FILE;
    const CRUMB_TMP: &str = crate::coord_mcp::COORD_MCP_STATUS_TMP_GLOB;
    const MCP_JSON: &str = crate::coord_mcp::MCP_JSON_FILE;

    /// The glob is written RAW after the anchor, and is a line git actually
    /// matches a crash-left temp file with. Escaping it (as `escape_pattern`
    /// would) writes `/.coord-mcp-status.tmp-\*`, which matches nothing.
    #[test]
    fn a_workdir_glob_is_anchored_raw_and_matches_a_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        write(&tmp.path().join(CRUMB), "x\n");
        write(&tmp.path().join(".coord-mcp-status.tmp-1-x"), "x\n");

        exclude_workdir_artifacts("test", tmp.path(), &[CRUMB, CRUMB_TMP]);

        let lines = exclude_lines(tmp.path());
        assert_eq!(
            block_entries(&lines, WORKDIR_ARTIFACT_EXCLUDE_MARKER),
            vec![
                "/.coord-mcp-status".to_string(),
                "/.coord-mcp-status.tmp-*".to_string()
            ],
            "{lines:?}"
        );
        assert_eq!(untracked(tmp.path()), "");
    }

    /// Plan test 4: a name the repository TRACKS gets no line, and the temp
    /// glob follows its base file's answer, so a tracked breadcrumb takes its
    /// glob with it. An untracked sibling name in the same call is still
    /// excluded, and a glob with no base in the call is never written.
    #[test]
    fn a_tracked_workdir_name_gets_no_line_and_its_glob_follows_it() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let tracked = tmp.path().join(MCP_JSON);
        write(&tracked, "{}\n");
        git_add(tmp.path(), &tracked);
        exclude_workdir_artifacts("test", tmp.path(), &[MCP_JSON, CRUMB, CRUMB_TMP]);
        let lines = exclude_lines(tmp.path());
        assert!(!lines.iter().any(|l| l.contains(MCP_JSON)), "{lines:?}");
        assert_eq!(
            block_entries(&lines, WORKDIR_ARTIFACT_EXCLUDE_MARKER),
            vec![format!("/{CRUMB}"), format!("/{CRUMB_TMP}")]
        );

        let other = tempfile::tempdir().unwrap();
        git_init(other.path());
        let crumb = other.path().join(CRUMB);
        write(&crumb, "x\n");
        git_add(other.path(), &crumb);
        exclude_workdir_artifacts("test", other.path(), &[CRUMB, CRUMB_TMP]);
        assert!(
            exclude_lines(other.path())
                .iter()
                .all(|l| !l.contains(CRUMB)),
            "a tracked breadcrumb takes its temp glob with it: {:?}",
            exclude_lines(other.path())
        );
        // A glob alone has no base to follow: no line. (`git init`'s stock
        // template seeds info/exclude with comment lines, so only those may be
        // there.)
        assert_eq!(
            exclude_workdir_artifacts("test", other.path(), &["orphan.tmp-*"]),
            WorkdirExclude::Skipped(WorkdirExcludeSkip::NoUsablePattern)
        );
        let lines = exclude_lines(other.path());
        assert!(lines.iter().all(|l| l.starts_with('#')), "{lines:?}");
    }

    /// Plan test 5: a workdir in a subdirectory of the work tree anchors its
    /// lines under that prefix, with the prefix escaped and the pattern raw.
    #[test]
    fn a_subdirectory_workdir_anchors_under_its_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let sub = tmp.path().join("sub dir[1]");
        std::fs::create_dir_all(&sub).unwrap();
        write(&sub.join(CRUMB), "x\n");
        write(&sub.join(".coord-mcp-status.tmp-9-y"), "x\n");
        exclude_workdir_artifacts("test", &sub, &[CRUMB, CRUMB_TMP]);
        assert_eq!(
            block_entries(&exclude_lines(tmp.path()), WORKDIR_ARTIFACT_EXCLUDE_MARKER),
            vec![
                "/sub dir\\[1]/.coord-mcp-status".to_string(),
                "/sub dir\\[1]/.coord-mcp-status.tmp-*".to_string()
            ]
        );
        assert_eq!(untracked(tmp.path()), "");
    }

    /// A non-repo workdir writes nothing and creates nothing git-shaped.
    #[test]
    fn a_non_repo_workdir_excludes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert_not_in_any_repo(tmp.path());
        assert_eq!(
            exclude_workdir_artifacts("test", tmp.path(), &[CRUMB, CRUMB_TMP, MCP_JSON]),
            WorkdirExclude::Skipped(WorkdirExcludeSkip::NotAWorkTree)
        );
        assert!(!tmp.path().join(".git").exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
        // An empty workdir would be `git -C ""`, the runner's own cwd, which
        // under `cargo test` is this checkout: refused before any git runs.
        assert_eq!(
            exclude_workdir_artifacts("test", Path::new(""), &[CRUMB]),
            WorkdirExclude::Skipped(WorkdirExcludeSkip::EmptyWorkdir)
        );
    }

    /// A bare repository and a checkout's `.git` directory answer `ls-files`
    /// with an empty, successful listing; the work-tree check refuses both, so
    /// no line lands in a repository that has no work tree there.
    #[test]
    fn a_bare_repo_or_a_git_dir_is_not_a_work_tree() {
        let tmp = tempfile::tempdir().unwrap();
        assert_not_in_any_repo(tmp.path());
        let bare = tmp.path().join("bare.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare"]);
        let before = std::fs::read_to_string(bare.join("info").join("exclude")).ok();
        assert_eq!(
            exclude_workdir_artifacts("test", &bare, &[CRUMB, CRUMB_TMP]),
            WorkdirExclude::Skipped(WorkdirExcludeSkip::NotAWorkTree)
        );
        assert_eq!(
            std::fs::read_to_string(bare.join("info").join("exclude")).ok(),
            before
        );

        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo);
        assert_eq!(
            exclude_workdir_artifacts("test", &repo.join(".git"), &[CRUMB, CRUMB_TMP]),
            WorkdirExclude::Skipped(WorkdirExcludeSkip::NotAWorkTree)
        );
        assert!(block_entries(&exclude_lines(&repo), WORKDIR_ARTIFACT_EXCLUDE_MARKER).is_empty());
        // ...while the work tree itself is excluded, and a repeat appends none.
        assert_eq!(
            exclude_workdir_artifacts("test", &repo, &[CRUMB, CRUMB_TMP]),
            WorkdirExclude::Excluded(2)
        );
        assert_eq!(
            exclude_workdir_artifacts("test", &repo, &[CRUMB, CRUMB_TMP]),
            WorkdirExclude::Excluded(0)
        );
    }

    /// A5: pruning is scoped to the marker it is asked about. A provisioned
    /// pass that judges EVERY line stale removes nothing from a workdir block.
    #[test]
    fn a_provisioned_prune_leaves_a_workdir_block_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let exclude = tmp.path().join("info").join("exclude");
        write(
            &exclude,
            &format!(
                "{PROVISIONED_EXCLUDE_MARKER}\n/.claude/commands/gone.md\n\
                 {WORKDIR_ARTIFACT_EXCLUDE_MARKER}\n/{CRUMB}\n/{CRUMB_TMP}\n"
            ),
        );
        let res = update_exclude(&exclude, PROVISIONED_EXCLUDE_MARKER, &[], |_, _| true);
        assert_eq!(res.unwrap(), (0, 1));
        let lines: Vec<String> = std::fs::read_to_string(&exclude)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            lines,
            vec![
                WORKDIR_ARTIFACT_EXCLUDE_MARKER.to_string(),
                format!("/{CRUMB}"),
                format!("/{CRUMB_TMP}"),
            ],
            "the provisioned line and its emptied marker go; the workdir block stays"
        );
    }

    /// Plan test 7: the two marker blocks do not interact. A pruning
    /// provisioning pass removes its own stale line and leaves the workdir
    /// block whole, and a later workdir call appends nothing.
    #[test]
    fn a_provisioning_prune_never_touches_the_workdir_block() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let exclude = tmp.path().join(".git").join("info").join("exclude");
        write(
            &exclude,
            &format!("{PROVISIONED_EXCLUDE_MARKER}\n/.claude/skills/gone/\n"),
        );
        exclude_workdir_artifacts("test", tmp.path(), &[CRUMB, CRUMB_TMP]);
        let skills = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        provision(&skills, &["keep/SKILL.md"]);

        let lines = exclude_lines(tmp.path());
        assert!(
            !lines.contains(&"/.claude/skills/gone/".to_string()),
            "the stale provisioned line is pruned: {lines:?}"
        );
        assert_eq!(
            block_entries(&lines, PROVISIONED_EXCLUDE_MARKER),
            vec!["/.claude/skills/keep/".to_string()],
            "{lines:?}"
        );
        assert_eq!(
            block_entries(&lines, WORKDIR_ARTIFACT_EXCLUDE_MARKER),
            vec![format!("/{CRUMB}"), format!("/{CRUMB_TMP}")],
            "the workdir block survives the prune rewrite whole: {lines:?}"
        );
        let before = std::fs::read_to_string(&exclude).unwrap();
        exclude_workdir_artifacts("test", tmp.path(), &[CRUMB, CRUMB_TMP]);
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            before,
            "a second workdir call appends nothing"
        );
    }
}
