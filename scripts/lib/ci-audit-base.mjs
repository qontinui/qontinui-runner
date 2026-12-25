/**
 * ci-audit-base.mjs — what ci.yml `security`'s two dependency-audit gates
 * share, so they cannot disagree about which commit a change is compared with:
 *
 *   - resolveBase(): BASE for a CI run (a PR's merge-base, a trunk push's
 *     `before`, a merge-candidate's merge-base with origin/main, never its own
 *     parent alone), fetching and unshallowing on demand, and GateUsageError
 *     when no BASE can be determined (UNKNOWN, never a pass);
 *   - the git primitives it and the gates read through (every git call bounded
 *     by GIT_SPAWN_OPTIONS' timeout; a git that did not run THROWS rather than
 *     answering "no");
 *   - the log-line guards (printable, logLine, escapeAnnotation) both gates
 *     print every line through.
 *
 * Consumers: scripts/ci-pnpm-audit-gate.mjs (which re-exports all of this, so
 * its own tests read it through that module) and scripts/ci-cargo-audit-gate.mjs.
 * Neither gate imports the other. Extracted from the pnpm gate with no
 * behaviour change; the only addition is resolveBase's `label` argument, which
 * names the gate in its log lines.
 *
 * Plan: 2026-12-05-a-newly-published-rustsec-advisory-reds-every-runner-merge-candidate-so-cargo-audit-on-candidates-must-gate-only-what-the-change-introduces (Phase 2).
 *
 * Imports Node built-ins only, so CI runs it with no install step.
 */

import { spawnSync } from "node:child_process";

/** A usage-class failure: bad rev, unresolvable BASE. A gate maps it to exit 2. */
export class GateUsageError extends Error {}

export const TRUNK_BRANCHES = new Set(["main", "develop"]);
export const MAIN_REFSPEC = "+refs/heads/main:refs/remotes/origin/main";
export const MAIN_REF = "refs/remotes/origin/main";

// ------------------------------------------------------------ printing

/** A control character or a backtick: never printed raw (workflow commands, the summary's code fence). */
const UNPRINTABLE_RE = /[\u0000-\u001f\u007f`]/g;

/**
 * A PR-controlled value as it may be printed (a waiver field, a package.json
 * value, an advisory path built from lockfile names): one line, no backticks,
 * at most `max` characters, and a cut is marked with a trailing `…`.
 */
export function printable(v, max = 120) {
  const s = String(v).replace(UNPRINTABLE_RE, "?");
  return s.length > max ? `${s.slice(0, max)}…` : s;
}

const CONTROL_RE = /[\u0000-\u001f\u007f]/g;

/**
 * One log line as it may reach the runner. actions/runner reads a workflow
 * command in two forms: `::cmd::data`, which must begin its (trimmed) line,
 * and the legacy `##[cmd]data`, which it finds ANYWHERE in a line. So:
 *   - every control character (CR and LF above all) becomes `?`, and no value
 *     inside the line can start a physical line of its own;
 *   - every `##[` becomes `##?[`, and no value inside the line can carry a
 *     legacy command. The gates themselves never print `##[`.
 * A gate's main() prints every stdout line through this; printable() is the
 * per-value guard. Neither covers what an EARLIER step writes to $GITHUB_ENV or
 * $GITHUB_PATH, which is outside these scripts.
 */
export function logLine(l) {
  let s = String(l).replace(CONTROL_RE, "?");
  while (s.includes("##[")) s = s.replaceAll("##[", "##?[");
  return s;
}

/**
 * Escape the message part of a workflow command (`::cmd props::message`) so a
 * `%`, CR or LF inside it (git stderr, for example) is not cut short or
 * garbled in the annotation. Lines that are not workflow commands pass through.
 */
export function escapeAnnotation(line) {
  const m = /^(::[a-z-]+(?: [^:]*)?::)([\s\S]*)$/.exec(line);
  if (!m) return line;
  return m[1] + m[2].replace(/%/g, "%25").replace(/\r/g, "%0D").replace(/\n/g, "%0A");
}

/** Block the (single-threaded, synchronous) gate for `ms`. */
export function sleepMs(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

// ---------------------------------------------------------------- BASE

const ZERO_SHA = /^0+$/;

/**
 * Decide BASE for a CI run, with git injected:
 *   git.revParse(rev)             -> sha | null
 *   git.fetch(refspecs, {depth, refetch?}) -> boolean  (depth: number | "unshallow")
 *   git.isShallow()               -> boolean
 *   git.mergeBase(a, b)           -> sha | null
 *   git.isAncestor(a, b)          -> boolean
 * ctx = { eventName, ref, prBaseSha, before }. `label` names the calling gate
 * in log lines: { name: "pnpm-audit-gate", title: "pnpm audit gate" }.
 * Returns { base, how }; throws GateUsageError when no BASE can be determined.
 */
export function resolveBase(ctx, git, log = () => {}, label = { name: "audit-gate", title: "audit gate" }) {
  const head = git.revParse("HEAD");
  if (!head) throw new GateUsageError("HEAD does not resolve");
  // HEAD and its parents: enough for a PR merge commit, whose first parent IS
  // the base tip, and for a single-commit push. `refetch`: HEAD is already
  // present (at depth 1), and this fetch exists to deepen it.
  git.fetch([head], { depth: 2, refetch: true });

  let deepened = false;
  const deepen = (refspecs) => {
    if (deepened || !git.isShallow()) return;
    deepened = true;
    log(`${label.name}: shallow history does not reach the comparison point; unshallowing.`);
    git.fetch([head, ...refspecs], { depth: "unshallow" });
  };
  const mergeBaseDeep = (other, refspecs) => {
    let m = git.mergeBase(head, other);
    if (!m) {
      deepen(refspecs);
      m = git.mergeBase(head, other);
    }
    return m;
  };

  if (ctx.eventName === "pull_request") {
    if (!ctx.prBaseSha) throw new GateUsageError("pull_request event without a base sha");
    git.fetch([ctx.prBaseSha], { depth: 1 });
    const m = mergeBaseDeep(ctx.prBaseSha, [ctx.prBaseSha]);
    if (!m) throw new GateUsageError(`no merge-base between HEAD and PR base ${ctx.prBaseSha}`);
    return { base: m, how: `merge-base of HEAD with PR base ${ctx.prBaseSha}` };
  }

  const branch = (ctx.ref ?? "").replace(/^refs\/heads\//, "");
  const trunk = TRUNK_BRANCHES.has(branch);
  const before = ctx.before ?? "";
  if (ctx.eventName === "push" && trunk && before && !ZERO_SHA.test(before)) {
    if (git.fetch([before], { depth: 1 })) {
      let anc = git.isAncestor(before, head);
      if (!anc) {
        deepen([before]);
        anc = git.isAncestor(before, head);
      }
      if (anc) return { base: before, how: `push 'before' ${before}` };
      log(`${label.name}: push 'before' ${before} is not an ancestor of HEAD (force push?); using merge-base with main.`);
    } else {
      log(`${label.name}: push 'before' ${before} could not be fetched; using merge-base with main.`);
    }
  }

  const fetchedMain = git.fetch([MAIN_REFSPEC], { depth: 2 });
  const m = fetchedMain ? mergeBaseDeep(MAIN_REF, [MAIN_REFSPEC]) : null;
  if (!trunk) {
    // A non-trunk ref (merge-candidate*) may carry several commits, so HEAD^
    // would compare only the last one: no fallback, the BASE is UNKNOWN.
    if (!fetchedMain) throw new GateUsageError(`UNKNOWN BASE for ${ctx.ref ?? "this ref"}: could not fetch origin/main`);
    if (!m) throw new GateUsageError(`UNKNOWN BASE for ${ctx.ref ?? "this ref"}: no merge-base between HEAD and origin/main (even after unshallowing)`);
    return { base: m, how: "merge-base of HEAD with origin/main" };
  }
  if (m && m !== head) return { base: m, how: "merge-base of HEAD with origin/main" };

  let parent = git.revParse("HEAD^");
  if (!parent) {
    deepen([]);
    parent = git.revParse("HEAD^");
  }
  if (!parent) throw new GateUsageError("UNKNOWN BASE: no usable before, no merge-base with main, no HEAD^");
  if (ctx.eventName !== "push") {
    // A workflow_dispatch (or schedule) run on a trunk branch: HEAD is that
    // branch's tip, so its merge-base with main is HEAD itself, and HEAD^ is
    // the expected comparison point rather than a fallback.
    log(`${label.name}: ${ctx.eventName ?? "this"} run on ${branch}; BASE is HEAD^ (the diff arm compares the tip commit only).`);
    return { base: parent, how: `HEAD^ (${ctx.eventName ?? "non-push"} run on trunk)` };
  }
  log(
    `::warning title=${label.title}::BASE fell back to HEAD^ (no usable push 'before' and no merge-base with main below HEAD). ` +
      "Only the LAST commit's dependency changes are compared by the diff arm.",
  );
  return { base: parent, how: "HEAD^ (LAST RESORT)" };
}

// ---------------------------------------------------------------- git

/**
 * Each git call is bounded at GIT_TIMEOUT_MS, so a hang ends the gate's own run
 * with no verdict (never a pass). A git call killed at its bound throws,
 * whichever git operation it was.
 */
const GIT_TIMEOUT_MS = 3 * 60 * 1000;

export const GIT_SPAWN_OPTIONS = Object.freeze({ encoding: "utf8", maxBuffer: 256 * 1024 * 1024, timeout: GIT_TIMEOUT_MS, killSignal: "SIGKILL" });

/** Run git under GIT_SPAWN_OPTIONS. `spawn` is injectable for tests. */
export function gitRun(args, opts = {}, spawn = spawnSync) {
  return spawn("git", args, { ...GIT_SPAWN_OPTIONS, ...opts });
}

function gitFailure(r) {
  if (r.error) return String(r.error.message ?? r.error);
  if (r.signal) return `killed by ${r.signal}`;
  return `exit ${r.status}: ${printable(String(r.stderr ?? "").trim(), 400)}`;
}

/** The commit `rev` names, or null when it names none. `spawn` is injectable for tests. */
export function gitResolveRev(rev, spawn = spawnSync) {
  const r = gitRun(["rev-parse", "--verify", "--quiet", `${rev}^{commit}`], {}, spawn);
  // A git that did not run, or was killed (a timeout, say), is not "no such revision".
  if (r.error || r.signal) throw new Error(`git rev-parse ${rev} failed: ${gitFailure(r)}`);
  return r.status === 0 ? r.stdout.trim() : null;
}

/**
 * `path` at `rev`, or null when `rev` has no such path. Absence is read from
 * `git ls-tree` (exit 0 with no output), so any other git failure throws:
 * an error is UNKNOWN, never "no lockfile at BASE".
 */
export function gitReadFile(rev, path, spawn = spawnSync) {
  const ls = gitRun(["ls-tree", "--full-tree", "-z", rev, "--", path], {}, spawn);
  if (ls.error || ls.status !== 0) throw new Error(`git ls-tree ${rev} -- ${path} failed: ${gitFailure(ls)}`);
  if (!ls.stdout) return null;
  const show = gitRun(["show", `${rev}:${path}`], {}, spawn);
  if (show.error || show.status !== 0) throw new Error(`git show ${rev}:${path} failed: ${gitFailure(show)}`);
  return show.stdout;
}

/** resolveBase's git operations, every one through gitRun. `spawn` is injectable for tests. */
export function makeRealGit(spawn = spawnSync) {
  // A git that did not run or was killed (at its timeout, or by any other
  // signal) is not a negative answer: it throws, so the run ends with no
  // verdict instead of falling back to a weaker BASE.
  const run = (args, opts = {}) => {
    const r = gitRun(args, opts, spawn);
    if (r.error || r.signal) throw new Error(`git ${args[0]} failed: ${gitFailure(r)}`);
    return r;
  };
  const git = {
    revParse: (rev) => gitResolveRev(rev, spawn),
    isShallow: () => run(["rev-parse", "--is-shallow-repository"]).stdout.trim() === "true",
    fetch(refspecs, { depth, refetch = false }) {
      // A --depth fetch of a commit that is already present RE-TRUNCATES its
      // history (measured: fetching main == HEAD at depth 1 dropped HEAD^), so a
      // sha we already hold is never re-fetched with a depth.
      if (depth !== "unshallow" && !refetch) {
        refspecs = refspecs.filter((r) => !/^[0-9a-f]{40}$/.test(r) || run(["cat-file", "-e", `${r}^{commit}`]).status !== 0);
        if (!refspecs.length) return true;
      }
      const args = ["fetch", "--no-tags", "--quiet"];
      // Depth flags only on an already-shallow clone: --depth on a full clone
      // would MAKE it shallow.
      if (git.isShallow()) args.push(depth === "unshallow" ? "--unshallow" : `--depth=${depth}`);
      else if (depth === "unshallow") return true;
      return run([...args, "origin", ...refspecs], { stdio: ["ignore", "inherit", "inherit"] }).status === 0;
    },
    mergeBase(a, b) {
      const r = run(["merge-base", a, b]);
      return r.status === 0 ? r.stdout.trim() : null;
    },
    isAncestor: (a, b) => run(["merge-base", "--is-ancestor", a, b]).status === 0,
  };
  return git;
}
