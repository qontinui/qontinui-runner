// `build.rs` is ALSO compiled into the library's test binary, via a
// `#[cfg(test)] #[path = "../build.rs"] mod build_script;` declaration in
// `src/wedge_diagnostics.rs`. That is the only way `cargo test` can execute the
// unit tests below: Cargo compiles a build script as its own crate and never in
// test mode, so a `#[cfg(test)] mod tests` here would otherwise be dead text
// that no CI run ever proves. `main` is gated off that compilation because it is
// the one item that reaches for `tauri_build`, a build-dependency the library
// cannot resolve.
#[cfg(not(test))]
fn main() {
    // Fail FAST and legibly when `debug-tokio-console` is on without the
    // build-wide `--cfg tokio_unstable` rustc flag it requires. Without this
    // guard the failure is a runtime `assert!` deep inside
    // `ConsoleLayer::build` (console-subscriber ships no build script of its
    // own), i.e. a binary that compiles and then panics on startup.
    guard_tokio_console_cfg();

    // Refuse a build whose environment does not carry the bundled PostgreSQL
    // pin from the repo-root `.cargo/config.toml` -- see the function.
    guard_bundled_postgres_pin();

    // `cfg(coord_egress_sibling)`: a sibling qontinui-coord checkout declares
    // `EGRESS_DOMAINS`, so the runner's egress drift test can run (and fail)
    // instead of being reported as an UNKNOWN-ignored test.
    probe_coord_egress_sibling();

    // Pin the main-thread stack reserve HERE, not only in
    // `src-tauri/.cargo/config.toml`. Cargo reads `.cargo/config.toml` from its
    // CWD upward, so any cargo run from the repo ROOT never sees that file's
    // `/STACK` -- `pnpm run build:exe` did exactly that until scripts/build-exe.mjs
    // moved its cargo step into src-tauri, and the exe got MSVC's default 1 MB.
    // An exported `RUSTFLAGS` drops it the same way (it replaces config
    // `rustflags` rather than merging). In a debug build the Tauri
    // invoke-handler closure in `run_app` takes ~916 KB of stack in ONE frame
    // (cdb `kn` on the 2026-09-30 overflow: Child-SP 0x..768aa830 -> 0x..7698a230),
    // so the first webview IPC call overflowed the main thread every boot. A
    // build-script link-arg is the backstop that holds whatever the CWD.
    // The value must equal the `/STACK` in `.cargo/config.toml` (when both
    // apply, the config's comes later on the link line and wins);
    // `stack_reserve_tests` fails `cargo test` when they drift.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg-bins=/STACK:{MAIN_THREAD_STACK_RESERVE}");
    }

    // Self-provision a `../dist/index.html` placeholder on a fresh worktree so a
    // bare `cargo check`/`cargo build` doesn't panic inside
    // `tauri::generate_context!` — `tauri.conf.json` pins
    // `frontendDist: "../dist"`, and a hand-created `git worktree` has no `dist/`
    // until `pnpm run build` runs. This is for local-dev ergonomics: the
    // non-embedding builds (`cargo check`/`clippy`/`test`) need a file there.
    //
    // Touch-if-absent ONLY: we never overwrite a real built `dist/index.html`
    // (a successful `pnpm run build` always produces one before cargo runs, and
    // the `cargo:rerun-if-changed=../dist` below re-embeds it). The placeholder
    // is explicitly marked dev-only so nobody mistakes it for a real bundle if it
    // ever ships by accident.
    //
    // ...and "if it ever ships by accident" happened: a `custom-protocol` build
    // COMPILES `dist/` INTO THE BINARY, so on a fresh checkout whose frontend
    // build failed (dev-start's `-Supervisor` path, 2026-10-05 on dell-2020) the
    // stub became the runner's whole UI while every build step reported
    // success. So the placeholder is for the NON-embedding builds only, and an
    // embedding build refuses outright when the frontend is absent or is the
    // stub — see `refuse_unbuilt_embedded_frontend`.
    println!("cargo:rerun-if-env-changed={ALLOW_PLACEHOLDER_DIST_ENV}");
    if std::env::var_os("CARGO_FEATURE_CUSTOM_PROTOCOL").is_some() {
        refuse_unbuilt_embedded_frontend();
    } else {
        ensure_dist_placeholder();
    }

    // Hide `bundle.externalBin` from `tauri_build::build()`: tauri-build would
    // otherwise demand the sidecars on every cargo-only build AND copy
    // `binaries/` over the real `qontinui-pr` cargo uplifted into the profile
    // dir. Bundling is unaffected (the bundler reads `binaries/` itself). See
    // the function for the full mechanism. Must run before
    // `tauri_build::build()` — it sets `TAURI_CONFIG` for it.
    hide_external_bin_from_tauri_build();
    // Then repair what the old placeholder mechanism already did to this
    // profile dir: remove the ZERO-LENGTH sidecar copies it left there.
    remove_zero_length_sidecar_copies_from_profile_dir();

    // Tell Cargo to re-run this build script (and re-embed the frontend) when
    // the dist directory changes.  Without this, incremental builds silently
    // serve a stale frontend bundle from the compile-time cache.
    println!("cargo:rerun-if-changed=../dist");
    // Re-run when a Tauri capability changes so incremental builds re-embed the
    // updated ACL (e.g. adding a window label); otherwise gen/ stays stale and
    // the new permission silently never takes effect until a clean build.
    println!("cargo:rerun-if-changed=capabilities");
    emit_runner_error_fixes();
    // Re-run when this script itself changes. This does NOT "force a re-run on
    // every cargo build", which is what this comment used to claim: emitting
    // ANY `rerun-if-changed` NARROWS cargo's default ("any file in the
    // package") to exactly the paths listed, so this line watches build.rs and
    // nothing else. `dist/build-id.txt` is re-read because `../dist` is watched
    // above — not because of this line (plan
    // 2026-08-23-build-provenance-assertion, D1).
    println!("cargo:rerun-if-changed=build.rs");

    // Embed the current git SHA so the running binary can report exactly which
    // commit it was built from. Surfaced via the runner /health endpoint and
    // the supervisor's spawn-test response — lets manual-test sessions assert
    // "this temp runner is the commit I'm debugging" without guessing from
    // binary mtime.
    let git_sha_short = build_script_git()
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                String::from_utf8(o.stdout)
                    .ok()
                    .map(|s| s.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=QONTINUI_GIT_SHA={}", git_sha_short);

    // The same commit in full: a report of the runner's own errors names it
    // (`runner_errors`), and coord compares it with others. Empty when unknown.
    let git_commit = build_script_git()
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    println!("cargo:rustc-env=QONTINUI_GIT_COMMIT={}", git_commit.trim());

    // RUNNER_BUILD_ID — compile-time build provenance, surfaced on /health.
    // Vite is the single source of truth: `vite.config.ts` computes the value
    // once (`<git-sha-short>-<unix-ms>`), bakes it into index.html as
    // `<meta name="build-id">`, AND writes it to `dist/build-id.txt`.
    // We read that file here and re-emit the same string as the cargo env, so
    // the binary reports the identity of the dist it actually embedded rather
    // than an unrelated value invented at cargo time.
    //
    // Fallback: if `dist/build-id.txt` is missing (e.g. a bare `cargo build` /
    // `cargo check` with no prior `pnpm run build`), emit the explicit
    // `unstamped-<git-sha>` sentinel plus a cargo warning. The old behaviour
    // — inventing `git sha + SystemTime::now()` — was silently and
    // permanently WRONG: it baked a build-id that matched no dist anywhere,
    // and /health then reported that invention as if it were provenance
    // (plan 2026-07-28-runner-build-id-banner-permanent-false-positive, D1).
    // A sentinel says "this build did not come from a Vite dist" out loud.
    //
    // Deliberately a sentinel and NOT a hard failure: a bare cargo build with
    // no dist is the normal inner dev loop (`cargo check` / `cargo test` /
    // `cargo-guard.sh`), and panicking here would break it. The supervisor's
    // pre-cargo gate is where this fails hard — `verify_frontend_built` /
    // `dist_index_ok` in qontinui-supervisor refuse to hand off to cargo
    // without a non-empty `dist/build-id.txt`. The two cover disjoint entry
    // points: the gate covers supervisor-driven builds, this sentinel covers
    // manual ones the supervisor never sees.
    let git_sha_for_fallback = || {
        build_script_git()
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8(o.stdout)
                        .ok()
                        .map(|s| s.trim().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "unknown".to_string())
    };
    let runner_build_id = std::fs::read_to_string("../dist/build-id.txt")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let sentinel = format!("unstamped-{}", git_sha_for_fallback());
            println!(
                "cargo:warning=dist/build-id.txt missing or empty — stamping \
                 RUNNER_BUILD_ID={}. This binary did not come from a Vite dist; \
                 /health will report it as unstamped. Run `pnpm run build` \
                 before `cargo build` for a real build-id.",
                sentinel
            );
            sentinel
        });
    println!("cargo:rustc-env=RUNNER_BUILD_ID={}", runner_build_id);
    // Re-stamp when Vite writes a new build-id (covered by the broader
    // `../dist` rerun rule above, but keep the explicit hint so a future
    // refactor that narrows the dist watch doesn't silently freeze the id).
    println!("cargo:rerun-if-changed=../dist/build-id.txt");

    // Re-run this script when HEAD moves, so a commit in THIS checkout
    // refreshes QONTINUI_GIT_SHA and the other provenance stamps. The watched
    // files are the exact ones git resolves for this checkout (see
    // `git_watch_paths`): HEAD, logs/HEAD, the checked-out branch's loose ref
    // and, in a reftable repo, reftable/tables.list.
    //
    // Never a directory: cargo scans a `rerun-if-changed` directory
    // recursively, so the former `<common-dir>/refs/heads` watch reran this
    // script — and recompiled the whole crate — on every peer commit to ANY
    // branch in the shared repo. And never a missing path: cargo reruns on
    // EVERY build when a watched path does not exist (the linked-worktree
    // `../.git` is a FILE, which is why the paths are resolved by git rather
    // than spelled `.git/...`). Not a git checkout (source tarball): the list
    // is empty and no watch is emitted — a stable fingerprint beats a
    // nonexistent-path watch that forces a rebuild every run.
    for path in git_watch_paths(std::path::Path::new("..")) {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    // Generate the Rust `VALID_TAB_IDS` gate FROM the TypeScript `MainTabId`
    // union — one source of truth, not two hand-maintained lists (iter-2 R2).
    generate_valid_tab_ids();

    // Generate the Rust `VALID_NAVIGATE_PAGES` gate FROM the TypeScript
    // `PAGE_TO_TAB` map — the only thing that decides whether a
    // `page/navigate` target actually goes anywhere (iter-12 item 3).
    generate_valid_navigate_pages();

    // Stamp tree-state provenance (git dirty bit, tree hash, Rust-source hash,
    // the embedded dist's frontend-source hash) and warn when the embedded dist
    // no longer matches the frontend sources it was built from. Never fatal.
    stamp_provenance();

    // Stamp the build profile (profile dir + opt-level) for `/health`
    // `buildProfile` — the measured knobs, never the profile's name alone.
    stamp_build_profile();

    tauri_build::build()
}

/// One file per fix of an error the runner had reported; its `README` says more
/// (no extension: the schema drift check reads a build script that names markdown
/// as markdown that can reach the schemas).
const RUNNER_ERROR_FIXES: &str = "runner-error-fixes";

/// Emit `$OUT_DIR/runner_error_fixes.rs` for `runner_errors::fixes`. A file that
/// is not a mark stops the build: a runner that misses a mark would ask for the
/// same fix again.
///
/// A source without the folder has no fixes. Worktrees share one target dir, in
/// which cargo can run this very script for a branch that predates the folder;
/// a test in `runner_errors::fixes` notices when it is lost.
fn emit_runner_error_fixes() {
    let dir = std::path::Path::new(RUNNER_ERROR_FIXES);
    let table = if dir.exists() {
        println!("cargo:rerun-if-changed={RUNNER_ERROR_FIXES}");
        runner_error_fixes(dir).unwrap_or_else(|e| panic!("{e}; see {RUNNER_ERROR_FIXES}/README"))
    } else {
        "&[]\n".to_owned()
    };
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is always set for build scripts");
    std::fs::write(
        std::path::Path::new(&out_dir).join("runner_error_fixes.rs"),
        table,
    )
    .expect("OUT_DIR is writable");
}

/// The marks in `dir`, by name, as the Rust source of a `&[Mark]`.
fn runner_error_fixes(dir: &std::path::Path) -> Result<String, String> {
    let is_hex = |text: &str, len: usize| {
        text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let mut marks = std::collections::BTreeMap::new();
    let files = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for file in files {
        let path = file.map_err(|e| e.to_string())?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name == "README" {
            continue;
        }
        if !name
            .split_once('-')
            .is_some_and(|(sig, report)| is_hex(sig, 16) && is_hex(report, 8))
        {
            return Err(format!("{name}: not `<16 hex>-<8 hex>`"));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{name}: {e}"))?;
        let source = text.trim_end();
        if source.is_empty() || source.contains(char::is_whitespace) {
            return Err(format!("{name}: not the path of one source file"));
        }
        marks.insert(name.into_owned(), source.to_owned());
    }
    let rows: String = marks
        .iter()
        .map(|(name, file)| format!("    Mark {{ name: {name:?}, file: {file:?} }},\n"))
        .collect();
    Ok(format!("&[\n{rows}]\n"))
}

/// Emit `$OUT_DIR/valid_tab_ids.rs` containing the `VALID_TAB_IDS` slice used
/// by `mcp::ui_bridge::page` to gate `set-tab` / `tab/activate`.
///
/// WHY (manual-test-loop iter 2, R2): the Rust slice used to be a hand-copied
/// mirror of `VALID_TAB_IDS` in `src/components/app/tab-types.ts`, with a
/// comment that said "Kept in sync manually". It wasn't — the two lists had
/// drifted (103 Rust entries vs 106 TS), so ids the frontend advertised via
/// `GET /control/tabs` were rejected as `unknown_tab` by `tab/activate`. Two
/// hand-maintained copies of one truth always drift; the fix is to stop having
/// two. The TS union stays authoritative (it is what actually renders) and the
/// Rust gate is derived from it at build time.
///
/// This is deliberately FATAL on failure. An empty or missing list would make
/// the runner reject every tab id at runtime — far worse than a build error.
fn generate_valid_tab_ids() {
    use std::path::Path;

    const TAB_TYPES_TS: &str = "../src/components/app/tab-types.ts";
    println!("cargo:rerun-if-changed={TAB_TYPES_TS}");

    let source = std::fs::read_to_string(Path::new(TAB_TYPES_TS)).unwrap_or_else(|e| {
        panic!(
            "qontinui-runner build.rs: cannot read {TAB_TYPES_TS} (the source of truth for \
             VALID_TAB_IDS): {e}"
        )
    });

    let ids = parse_ts_valid_tab_ids(&source);
    assert!(
        ids.len() > 50,
        "qontinui-runner build.rs: parsed only {} tab id(s) from {TAB_TYPES_TS} — the \
         `const VALID_TAB_IDS: MainTabId[] = [...]` literal must have changed shape. Fix the \
         parser rather than shipping a gate that rejects valid tabs.",
        ids.len()
    );
    {
        let mut seen = std::collections::BTreeSet::new();
        for id in &ids {
            assert!(
                seen.insert(id.clone()),
                "qontinui-runner build.rs: duplicate tab id {id:?} in {TAB_TYPES_TS}"
            );
        }
    }

    let mut out = String::from(
        "// @generated by src-tauri/build.rs from src/components/app/tab-types.ts — DO NOT EDIT.\n\
         // Add or remove tab ids in the TypeScript `MainTabId` union; this mirror follows.\n\
         const VALID_TAB_IDS: &[&str] = &[\n",
    );
    for id in &ids {
        out.push_str(&format!("    {id:?},\n"));
    }
    out.push_str("];\n");

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is always set for build scripts");
    let dest = Path::new(&out_dir).join("valid_tab_ids.rs");
    std::fs::write(&dest, out).unwrap_or_else(|e| {
        panic!(
            "qontinui-runner build.rs: failed to write {}: {e}",
            dest.display()
        )
    });
}

/// Extract the string literals from the `const VALID_TAB_IDS: MainTabId[] = [ … ];`
/// array in `tab-types.ts`.
///
/// A deliberate 20-line scanner rather than a TS parser dep: the literal is a
/// flat list of double-quoted strings, and `generate_valid_tab_ids` asserts a
/// sane count, so a shape change fails the build loudly instead of silently
/// producing a short list.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn parse_ts_valid_tab_ids(source: &str) -> Vec<String> {
    let Some(decl) = source.find("const VALID_TAB_IDS") else {
        panic!(
            "qontinui-runner build.rs: `const VALID_TAB_IDS` not found in tab-types.ts — the \
             Rust tab-id gate is generated from it"
        );
    };
    let rest = &source[decl..];
    let open = rest
        .find("= [")
        .expect("VALID_TAB_IDS declaration must be an array literal (`= [`)")
        + "= [".len();
    let close = rest[open..]
        .find("];")
        .expect("VALID_TAB_IDS array literal must be terminated by `];`")
        + open;

    let mut ids = Vec::new();
    let mut chars = rest[open..close].chars();
    let mut current: Option<String> = None;
    while let Some(c) = chars.next() {
        match (&mut current, c) {
            (None, '"') => current = Some(String::new()),
            (Some(buf), '\\') => {
                if let Some(escaped) = chars.next() {
                    buf.push(escaped);
                }
            }
            (Some(_), '"') => {
                ids.push(current.take().expect("in-progress literal"));
            }
            (Some(buf), other) => buf.push(other),
            (None, _) => {}
        }
    }
    ids
}

/// Emit `$OUT_DIR/valid_navigate_pages.rs` containing the
/// `VALID_NAVIGATE_PAGES` slice used by `mcp::ui_bridge::page` to gate
/// `POST /control/page/navigate`.
///
/// WHY (manual-test-loop iter 12, item 3): `page/navigate` accepted ANY
/// relative path and answered `success: true`. The runner has no URL router —
/// the frontend turns the path into a page key, looks it up in `PAGE_TO_TAB`,
/// and does nothing when the key is absent — but it had already run
/// `history.pushState(url)`, so the address bar (and therefore the snapshot's
/// `route`) echoed a page the app never navigated to. Every future
/// manual-test run that navigated somewhere unrouted would have read its own
/// echo back as proof it arrived: a false-PASS generator.
///
/// `PAGE_TO_TAB` is authoritative because it is the map the running app
/// actually consults; deriving the gate from it at build time is the same
/// no-second-copy discipline `generate_valid_tab_ids` established, and for the
/// same reason — the hand-copied version of that gate had already drifted.
///
/// Deliberately FATAL on failure: a missing or truncated list would make the
/// runner reject navigation to real pages, which is worse than a build error.
fn generate_valid_navigate_pages() {
    use std::path::Path;

    const NAV_TS: &str = "../src/components/app/useAppNavigation.ts";
    println!("cargo:rerun-if-changed={NAV_TS}");

    let source = std::fs::read_to_string(Path::new(NAV_TS)).unwrap_or_else(|e| {
        panic!(
            "qontinui-runner build.rs: cannot read {NAV_TS} (the source of truth for \
             PAGE_TO_TAB / VALID_NAVIGATE_PAGES): {e}"
        )
    });

    let pages = parse_ts_page_to_tab_keys(&source);
    assert!(
        pages.len() > 50,
        "qontinui-runner build.rs: parsed only {} navigable page key(s) from {NAV_TS} — the \
         `PAGE_TO_TAB` object literal must have changed shape. Fix the parser rather than \
         shipping a gate that rejects real pages.",
        pages.len()
    );
    {
        let mut seen = std::collections::BTreeSet::new();
        for page in &pages {
            assert!(
                seen.insert(page.clone()),
                "qontinui-runner build.rs: duplicate PAGE_TO_TAB key {page:?} in {NAV_TS}"
            );
        }
    }

    let mut out = String::from(
        "// @generated by src-tauri/build.rs from src/components/app/useAppNavigation.ts \
         — DO NOT EDIT.\n\
         // Add or remove navigable pages in the TypeScript `PAGE_TO_TAB` map; this \
         mirror follows.\n\
         const VALID_NAVIGATE_PAGES: &[&str] = &[\n",
    );
    for page in &pages {
        out.push_str(&format!("    {page:?},\n"));
    }
    out.push_str("];\n");

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is always set for build scripts");
    let dest = Path::new(&out_dir).join("valid_navigate_pages.rs");
    std::fs::write(&dest, out).unwrap_or_else(|e| {
        panic!(
            "qontinui-runner build.rs: failed to write {}: {e}",
            dest.display()
        )
    });
}

/// Extract the KEYS of the `PAGE_TO_TAB: Record<string, MainTabId>` object
/// literal in `useAppNavigation.ts`.
///
/// The literal mixes quoted keys (`"prompt-home": "prompt-home",`) with bare
/// identifier keys (`home: "prompt-home",`) and carries `//` section comments,
/// so this is a line scanner rather than the character scanner
/// `parse_ts_valid_tab_ids` uses. Same tradeoff though: a deliberate small
/// parser plus a sanity assert on the count, so a shape change fails the build
/// loudly instead of silently producing a short list.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn parse_ts_page_to_tab_keys(source: &str) -> Vec<String> {
    let Some(decl) = source.find("const PAGE_TO_TAB") else {
        panic!(
            "qontinui-runner build.rs: `const PAGE_TO_TAB` not found in useAppNavigation.ts — \
             the Rust navigate gate is generated from it"
        );
    };
    let rest = &source[decl..];
    let open = rest
        .find("= {")
        .expect("PAGE_TO_TAB declaration must be an object literal (`= {`)")
        + "= {".len();
    let close = rest[open..]
        .find("\n};")
        .expect("PAGE_TO_TAB object literal must be terminated by a line-initial `};`")
        + open;

    let mut keys = Vec::new();
    for raw_line in rest[open..close].lines() {
        // Strip trailing `//` comments, then whitespace. No key contains
        // `//`, so a plain split is sound here.
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let key = line[..colon].trim();
        let key = match key.strip_prefix('"') {
            Some(inner) => inner.strip_suffix('"').unwrap_or_else(|| {
                panic!("qontinui-runner build.rs: unterminated PAGE_TO_TAB key in {line:?}")
            }),
            None => key,
        };
        if key.is_empty() {
            continue;
        }
        keys.push(key.to_string());
    }
    keys
}

/// The dev-only `../dist/index.html` stub `ensure_dist_placeholder` writes.
/// Honest and self-documenting: it marks itself a dev-only build artifact, and
/// [`DIST_PLACEHOLDER_MARKER`] — a line of it — is how an embedding build
/// recognises it (`refuse_unbuilt_embedded_frontend`). A real
/// `pnpm run build` overwrites it.
const DIST_PLACEHOLDER: &str = "<!doctype html>\n<title>qontinui-runner dev placeholder</title>\n<!-- Auto-generated by src-tauri/build.rs on a worktree with no built dist/.\n     This is a DEV-ONLY stub so `cargo check` can run before `pnpm run build`.\n     A real build (`pnpm run build`) overwrites it with the actual bundle. -->\n<p>qontinui-runner frontend not built yet — run `pnpm run build`.</p>\n";

/// The marker comment that identifies [`DIST_PLACEHOLDER`]. Matched as a
/// substring rather than comparing whole files, so a stub written by an older
/// build.rs (same marker, different wording elsewhere) is still recognised.
const DIST_PLACEHOLDER_MARKER: &str =
    "Auto-generated by src-tauri/build.rs on a worktree with no built dist/.";

/// The escape hatch for an embedding build that knowingly has no frontend.
/// Exactly `1` lets a `custom-protocol` build through with an absent or
/// placeholder `dist/` (a placeholder is still written when absent, so
/// `generate_context!` has a file to read), with a `cargo:warning`. Its one
/// fleet user is the supervisor's slot pre-warm, a `cargo check --features
/// custom-protocol` that produces no exe; because this script declares
/// `rerun-if-env-changed` on it, a later real build without it re-runs the
/// refusal rather than reusing the pre-warm's verdict.
///
/// KNOWN GAP: `tauri.conf.json` declares no `devUrl`, so tauri-codegen embeds
/// `frontendDist` in a NON-custom-protocol build too, and a bare
/// `cargo build`/`cargo run` on a fresh tree embeds the placeholder. It is not
/// refused here because a build script cannot tell `cargo check`/`cargo test`
/// (which need the placeholder) from `cargo build`. Every release and
/// supervisor-served path — dev-start, `pnpm run build:exe`, the supervisor's
/// slot build, `tauri build` — passes `custom-protocol`. `tauri dev` does not
/// (and `tauri.conf.json` has no `beforeDevCommand`), so it is outside this
/// refusal like any other bare cargo build.
const ALLOW_PLACEHOLDER_DIST_ENV: &str = "QONTINUI_ALLOW_PLACEHOLDER_DIST";

/// Why an embedding build may not proceed with `../dist/index.html` as found.
/// `None` when the file is a real bundle. Pure, so the tests can drive every
/// arm without a filesystem.
fn unbuilt_embedded_frontend_reason(index_html: Option<&str>) -> Option<&'static str> {
    match index_html {
        None => Some("../dist/index.html is ABSENT — the frontend was never built"),
        Some(body) if body.contains(DIST_PLACEHOLDER_MARKER) => Some(
            "../dist/index.html is the DEV-ONLY PLACEHOLDER build.rs writes for `cargo check` — the frontend was never built",
        ),
        Some(body) if body.trim().is_empty() => {
            Some("../dist/index.html is EMPTY — the frontend build did not finish")
        }
        Some(_) => None,
    }
}

/// What an embedding build does with `../dist/index.html` as found.
#[derive(Debug, PartialEq, Eq)]
enum EmbedVerdict {
    /// A real bundle: embed it.
    Embed,
    /// Refuse the build, for this reason.
    Refuse(String),
    /// [`ALLOW_PLACEHOLDER_DIST_ENV`] is `1`: embed anyway, warning with this
    /// reason. `write_placeholder` when no file exists, so
    /// `generate_context!` has one to read.
    Allow {
        reason: String,
        write_placeholder: bool,
    },
}

/// Decide an embedding build from the result of reading `../dist/index.html`
/// and the value of [`ALLOW_PLACEHOLDER_DIST_ENV`]. Pure, so the tests drive
/// every arm — the escape hatch included — without a filesystem or env var.
fn embedded_frontend_verdict(read: &std::io::Result<String>, allow: Option<&str>) -> EmbedVerdict {
    let (reason, absent) = match read {
        Ok(body) => match unbuilt_embedded_frontend_reason(Some(body)) {
            None => return EmbedVerdict::Embed,
            Some(reason) => (reason.to_string(), false),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            unbuilt_embedded_frontend_reason(None)
                .unwrap_or_default()
                .to_string(),
            true,
        ),
        // Present but unreadable (permissions, not UTF-8, a directory):
        // nothing trustworthy to embed, but say what was actually found.
        Err(e) => (format!("../dist/index.html could not be read ({e})"), false),
    };
    if allow == Some("1") {
        EmbedVerdict::Allow {
            reason,
            write_placeholder: absent,
        }
    } else {
        EmbedVerdict::Refuse(reason)
    }
}

/// Refuse a `custom-protocol` (frontend-embedding) build whose `../dist/` is
/// absent or is the dev placeholder. Such a build compiles a runnable exe whose
/// whole UI is "frontend not built yet", with every step reporting success —
/// the shape plan 2026-10-05-supervisor-first-start-embeds-placeholder-frontend
/// closes. Exits the build script non-zero (cargo prints the message) unless
/// [`ALLOW_PLACEHOLDER_DIST_ENV`] is exactly `1`.
fn refuse_unbuilt_embedded_frontend() {
    let read = std::fs::read_to_string("../dist/index.html");
    let allow = std::env::var(ALLOW_PLACEHOLDER_DIST_ENV).ok();
    let reason = match embedded_frontend_verdict(&read, allow.as_deref()) {
        EmbedVerdict::Embed => return,
        EmbedVerdict::Allow {
            reason,
            write_placeholder,
        } => {
            println!(
                "cargo:warning=qontinui-runner: {reason}; embedding it anyway because {ALLOW_PLACEHOLDER_DIST_ENV}=1. This binary has NO real UI."
            );
            if write_placeholder {
                ensure_dist_placeholder();
            }
            return;
        }
        EmbedVerdict::Refuse(reason) => reason,
    };
    eprintln!(
        "\nerror: qontinui-runner: refusing a `custom-protocol` build: {reason}.\n\
         A custom-protocol build compiles ../dist into the binary, so this would ship a runner\n\
         whose UI is a placeholder page. Build the frontend first:\n\
         \x20   pnpm install --frozen-lockfile && pnpm run build:exe\n\
         (build:exe = `pnpm run build` + this cargo build). To embed no frontend on purpose,\n\
         set {ALLOW_PLACEHOLDER_DIST_ENV}=1.\n"
    );
    std::process::exit(1);
}

/// Create a minimal `../dist/index.html` placeholder **only if it is absent**,
/// so a fresh `git worktree` (which has no built `dist/`) can `cargo check`
/// without a manual pre-step. Never overwrites an existing file — a real
/// `pnpm run build` always wins because it runs before cargo and produces the
/// genuine bundle, and the `cargo:rerun-if-changed=../dist` rule re-embeds it.
///
/// Best-effort: any IO error is downgraded to a `cargo:warning=` so a
/// permission/race hiccup degrades to the prior behavior (a `generate_context!`
/// panic with a clear cause) rather than failing the build script outright.
fn ensure_dist_placeholder() {
    use std::path::Path;

    let dist_index = Path::new("../dist/index.html");
    if dist_index.exists() {
        // Real (or previously-placeheld) bundle present — leave it untouched.
        return;
    }

    if let Err(e) = std::fs::create_dir_all("../dist") {
        println!(
            "cargo:warning=qontinui-runner: failed to create ../dist for the dev placeholder: {e}"
        );
        return;
    }
    if let Err(e) = std::fs::write(dist_index, DIST_PLACEHOLDER) {
        println!(
            "cargo:warning=qontinui-runner: failed to write the ../dist/index.html dev placeholder: {e}"
        );
    }
}

/// The `bundle.externalBin` sidecars, spelled exactly as `tauri.conf.json`
/// spells them. Keep in sync with it (a test pins that) and with
/// `scripts/bundle-profile-sidecar.mjs` `SIDECAR_BINS`.
///
/// `qontinui-pty-holder` is the per-pane PTY holder (plan
/// 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions, Phase 2):
/// a bin of the `crates/pty-holder` package, not of this crate, which the
/// runner locates beside its own executable.
const EXTERNAL_BIN_SIDECARS: &[&str] = &[
    "binaries/qontinui_profile",
    "binaries/qontinui-pr",
    "binaries/qontinui-pty-holder",
];

/// Hide `bundle.externalBin` from `tauri_build::build()` on EVERY run. Must
/// run before `tauri_build::build()`.
///
/// WHY. tauri-build (2.6.2, `copy_binaries`) runs on every build-script
/// execution, not only at bundle time. For each `externalBin` entry it removes
/// `<target>/<profile>/<name>` and copies `binaries/<name>-<triple>` over it,
/// and before that it refuses to build at all if a listed sidecar is missing.
/// This replaced `ensure_sidecar_placeholders()`, which satisfied that check
/// by writing ZERO-BYTE placeholders into `binaries/`. So every cargo-only
/// build — the supervisor's `--bin qontinui-runner`, CI `cargo test`,
/// `cargo check`, `tauri dev` — deleted the real `qontinui-pr` cargo had
/// uplifted and left the empty placeholder in its place (with the
/// placeholder's mtime; `fs::copy` preserves it on Windows). The identity-shim
/// materializer then published that empty file onto every terminal's PATH,
/// where Git Bash runs it as an empty script: `qontinui-pr create` exited 0
/// having opened no PR (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`).
/// `.github/workflows/ci.yml`'s split-invocation comment also names that
/// function as the "Windows half" of a package that dirties its own
/// fingerprint: it wrote into `binaries/` inside cargo's fingerprint window on
/// every fresh checkout. Nothing here writes into `binaries/` at all.
///
/// HOW. Merge `{"bundle":{"externalBin":null}}` into `TAURI_CONFIG` — which
/// tauri-build reads as a JSON merge-patch before it validates or copies
/// `externalBin` — in THIS process only, keeping any keys the tauri CLI already
/// passed. Unconditional, not "only when a sidecar is missing": even a REAL
/// sidecar in `binaries/` is whatever an earlier `tauri build` left there
/// (built `--release`), and copying it would overwrite a fresh cargo build of
/// `qontinui-pr` with a stale one. Two readers are deliberately unaffected:
/// the `generate_context!` codegen reads `TAURI_CONFIG` from rustc's own
/// environment and never reads `externalBin`, and the bundler copies sidecars
/// from `binaries/` through the config the tauri CLI parsed itself
/// (tauri-bundler 2.9.0 `Settings::copy_binaries`).
///
/// The sidecars a runner needs next to its exe come from cargo building those
/// bins, never from this script: `scripts/bundle-profile-sidecar.mjs` for a
/// bundle, a plain `cargo build --bin qontinui-pr` for a dev build, and for a
/// supervisor-started runner the supervisor's sidecar build (qontinui-supervisor
/// `build_sidecars`, the same plan's Phase 3). A supervisor that predates that
/// change builds only `qontinui-shim`, so a runner it starts has NO
/// `qontinui-pr` beside its exe: `qontinui-pr` is then command-not-found in its
/// terminals, which is the honest failure, not the silent exit 0 it replaced.
fn hide_external_bin_from_tauri_build() {
    match external_bin_patch(std::env::var("TAURI_CONFIG").ok().as_deref()) {
        // Single-threaded build script; nothing else reads the env concurrently.
        Ok(patch) => std::env::set_var("TAURI_CONFIG", patch),
        // tauri-build would fail to parse it anyway; say why here instead.
        Err(e) => panic!(
            "qontinui-runner: cannot hide bundle.externalBin from tauri-build — \
             the TAURI_CONFIG merge-patch in the environment is unusable: {e}"
        ),
    }
}

/// Repair what the old placeholder mechanism already did to this cargo profile
/// dir: remove each ZERO-LENGTH `qontinui-pr` / `qontinui_profile` copy
/// tauri-build left there. Only a zero-length file is removed — no build
/// produces one except that copy chain — and never content. The profile dir is
/// the directory tauri-build's unchecked `.parent()` ×3 reaches on cargo's
/// layout, `OUT_DIR = <target>/<profile>/build/<pkg>-<hash>/out`; on any other
/// shape `profile_dir_from_out_dir` answers `None` and the repair does nothing
/// rather than guess.
fn remove_zero_length_sidecar_copies_from_profile_dir() {
    let Ok(target) = std::env::var("TARGET") else {
        return;
    };
    let Some(profile_dir) = std::env::var_os("OUT_DIR")
        .and_then(|out| profile_dir_from_out_dir(std::path::Path::new(&out)))
    else {
        return;
    };
    let exe_ext = if target.contains("windows") {
        ".exe"
    } else {
        ""
    };
    for removed in remove_zero_length_sidecar_copies(&profile_dir, exe_ext) {
        println!(
            "cargo:warning=qontinui-runner: removed the zero-byte sidecar copy {removed} — \
             a build placeholder, never a binary (the real one comes from building its bin)"
        );
    }
}

/// The cargo PROFILE directory a build script's `OUT_DIR` sits under — the one
/// derivation of it in this file, shared by the sidecar repair above and the
/// build-profile stamp below. Cargo lays a build script's output out as
/// `<target>/<profile-dir>/build/<pkg>-<hash>/out`, or, under
/// `--target <triple>`, `<target>/<triple>/<profile-dir>/build/<pkg>-<hash>/out`;
/// either way the profile dir is the fourth path component up. The `out` and
/// `build` components are CHECKED rather than assumed, so a path of any other
/// shape answers `None` (UNKNOWN) instead of naming some unrelated ancestor.
/// Pure.
fn profile_dir_from_out_dir(out_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut up = out_dir.ancestors();
    let out = up.next()?;
    if out.file_name()? != "out" {
        return None;
    }
    up.next()?.file_name()?; // <pkg>-<hash>
    let build = up.next()?;
    if build.file_name()? != "build" {
        return None;
    }
    let profile = up.next()?;
    profile.file_name()?;
    Some(profile.to_path_buf())
}

/// The profile-dir NAME to stamp as `QONTINUI_BUILD_PROFILE_DIR`: `debug` for
/// cargo's `dev` profile, otherwise the profile's own name (`release`,
/// `release-checked`, …). The literal `unknown` when `OUT_DIR` is absent or not
/// cargo's layout — never a guessed `debug`. Pure.
fn build_profile_dir_stamp(out_dir: Option<&std::ffi::OsStr>) -> String {
    out_dir
        .and_then(|out| profile_dir_from_out_dir(std::path::Path::new(out)))
        .and_then(|dir| dir.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| PROVENANCE_UNKNOWN.to_string())
}

/// The opt-level to stamp as `QONTINUI_BUILD_OPT_LEVEL`, from the `OPT_LEVEL`
/// cargo sets for a build script to the profile being built (`0`..`3`, `s`,
/// `z`). The literal `unknown` when it is absent or blank. Pure.
fn build_opt_level_stamp(opt_level: Option<&str>) -> String {
    opt_level
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| PROVENANCE_UNKNOWN.to_string())
}

/// Stamp the build's MEASURED profile knobs for `/health` `buildProfile` and
/// `provenance.build` (plan
/// `2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it`, Phase 2):
/// the profile directory cargo is building into and the opt-level it passes
/// rustc. A build script re-runs per profile (each has its own `OUT_DIR`), so
/// the stamps cannot carry one profile's values into another's binary.
fn stamp_build_profile() {
    let profile_dir = build_profile_dir_stamp(std::env::var_os("OUT_DIR").as_deref());
    let opt_level = build_opt_level_stamp(std::env::var("OPT_LEVEL").ok().as_deref());
    println!("cargo:rustc-env=QONTINUI_BUILD_PROFILE_DIR={profile_dir}");
    println!("cargo:rustc-env=QONTINUI_BUILD_OPT_LEVEL={opt_level}");
}

/// Remove each `<dir>/<sidecar><exe_ext>` that is a ZERO-LENGTH regular file;
/// return the paths removed. Leaves absent, non-empty and non-file entries
/// alone, and treats an unremovable file as not removed (the materializer
/// refuses to publish it either way).
fn remove_zero_length_sidecar_copies(dir: &std::path::Path, exe_ext: &str) -> Vec<String> {
    let mut removed = Vec::new();
    for entry in EXTERNAL_BIN_SIDECARS {
        let name = entry.trim_start_matches("binaries/");
        let path = dir.join(format!("{name}{exe_ext}"));
        let zero_length_file = std::fs::metadata(&path)
            .map(|md| md.is_file() && md.len() == 0)
            .unwrap_or(false);
        if zero_length_file && std::fs::remove_file(&path).is_ok() {
            removed.push(path.display().to_string());
        }
    }
    removed
}

/// Fold `bundle.externalBin = null` into an existing `TAURI_CONFIG` merge-patch
/// (the tauri CLI passes one during `tauri dev`/`build`), keeping every other
/// key. In a JSON merge-patch `null` DELETES the key, so tauri-build sees no
/// `externalBin` at all. An existing `"bundle": null` already deletes the whole
/// `bundle` section, `externalBin` with it, so that patch is returned as it
/// was: replacing the `null` with an object would turn "delete `bundle`" into
/// "edit `bundle`". Pure.
fn external_bin_patch(existing: Option<&str>) -> Result<String, String> {
    use serde_json::Value;

    let mut root = match existing.map(str::trim).filter(|s| !s.is_empty()) {
        None => Value::Object(serde_json::Map::new()),
        Some(text) => {
            serde_json::from_str::<Value>(text).map_err(|e| format!("not valid JSON: {e}"))?
        }
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| "not a JSON object".to_string())?;
    if obj.get("bundle").is_some_and(Value::is_null) {
        return serde_json::to_string(&root).map_err(|e| e.to_string());
    }
    let bundle = obj
        .entry("bundle")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| "its `bundle` key is not a JSON object".to_string())?;
    bundle.insert("externalBin".to_string(), Value::Null);
    serde_json::to_string(&root).map_err(|e| e.to_string())
}

/// The MSVC main-thread stack reserve, in bytes, that `main` links into every
/// bin. Every other place that states a `/STACK` for this crate must carry this
/// same value; `stack_reserve_tests` reads each of them.
const MAIN_THREAD_STACK_RESERVE: u64 = 8_388_608;

/// Refuse to build `--features debug-tokio-console` unless the build also
/// carries `--cfg tokio_unstable`.
///
/// `console-subscriber` only functions when the whole dependency graph —
/// tokio included — was compiled with `--cfg tokio_unstable`; without it
/// `ConsoleLayer::build` trips its own `assert!` at *runtime*, so the mistake
/// costs a full build plus a launch before it is visible. That flag is
/// build-wide (a rustc `--cfg`, not a Cargo feature), so Cargo cannot set it
/// for one feature only.
///
/// It is deliberately set NOWHERE in this repository — not in
/// `.cargo/config.toml`, not here — because a `[build] rustflags` entry would
/// apply unconditionally to *every* build of this crate, including the shipped
/// release bundle. The developer passes it at invocation time instead
/// (`scripts/dev-tokio-console.sh` / `.ps1` do it for you), and this guard
/// turns the "forgot it" case into a one-line error.
///
/// The parse itself lives in [`rustflags_carry_tokio_unstable`], which honours
/// Cargo's precedence between `CARGO_ENCODED_RUSTFLAGS` and `RUSTFLAGS` and
/// accepts both `--cfg tokio_unstable` and `--cfg=tokio_unstable`.
fn guard_tokio_console_cfg() {
    // Cargo only re-runs this script when a watched input changes; without
    // these the guard would go stale after a RUSTFLAGS change.
    println!("cargo:rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    println!("cargo:rerun-if-env-changed=RUSTFLAGS");

    if std::env::var_os("CARGO_FEATURE_DEBUG_TOKIO_CONSOLE").is_none() {
        // Feature off — the normal build. Nothing to check, and nothing in
        // this function ever sets a flag.
        return;
    }

    let encoded = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok();
    let raw = std::env::var("RUSTFLAGS").ok();
    if rustflags_carry_tokio_unstable(encoded.as_deref(), raw.as_deref()) {
        return;
    }

    panic!(
        "\n\n\
         qontinui-runner: feature `debug-tokio-console` requires \
         RUSTFLAGS=\"--cfg tokio_unstable\".\n\n\
         Run one of these instead:\n\
         \x20   scripts/dev-tokio-console.sh   run           # bash / WSL\n\
         \x20   scripts/dev-tokio-console.ps1  -Action run   # PowerShell\n\n\
         Or set it by hand (either spelling is accepted):\n\
         \x20   RUSTFLAGS=\"--cfg tokio_unstable\" cargo run --features debug-tokio-console\n\
         \x20   RUSTFLAGS=\"--cfg=tokio_unstable\" cargo run --features debug-tokio-console\n\n\
         This flag is intentionally NOT set in .cargo/config.toml: it is \
         build-wide, so pinning it there would put tokio's unstable API \
         surface into the shipped release build too. Note that changing \
         RUSTFLAGS invalidates the build cache — expect a full rebuild of \
         the dependency graph. See src-tauri/docs/tokio-console.md.\n"
    );
}

/// The repo-root `.cargo/config.toml`, which holds the bundled PostgreSQL pin.
const ROOT_CARGO_CONFIG: &str = include_str!("../.cargo/config.toml");

/// Refuse to build when `POSTGRESQL_VERSION` -- which `postgresql_embedded`'s
/// `bundled` build script reads to choose the release it embeds -- is not the
/// pin in the repo-root `.cargo/config.toml`.
///
/// Cargo applies that file's `[env]` only to runs started inside the repo. A
/// run started elsewhere (`cargo build --manifest-path <repo>/src-tauri/Cargo.toml`)
/// reads no file there, so the variable is unset and the crate embeds upstream's
/// NEWEST release. On 2026-11-24 a primary runner built from outside
/// `src-tauri/` (where the pin then lived) embedded PG 19.0.0, could not start its
/// PG 18 cluster, and booted without a database for over a day. Both build
/// scripts see the same cargo-provided environment, so this proves which release
/// the crate was ASKED for. It does not prove what it embeds: the crate's build
/// script keeps an archive already in its OUT_DIR, so a warm target dir can
/// still embed an older choice. `embedded_pg::bootstrap` compares the embedded
/// release with this pin at runtime, and `scripts/ci/purge-stale-bundled-postgres.mjs`
/// drops such OUT_DIRs.
fn guard_bundled_postgres_pin() {
    println!("cargo:rerun-if-env-changed=POSTGRESQL_VERSION");
    println!("cargo:rerun-if-changed=../.cargo/config.toml");
    let env = std::env::var("POSTGRESQL_VERSION").ok();
    match bundled_postgres_pin_verdict(pinned_postgres_version(ROOT_CARGO_CONFIG), env.as_deref()) {
        Ok(None) => {}
        Ok(Some(warning)) => println!("cargo:warning={warning}"),
        Err(reason) => panic!(
            "\n\nqontinui-runner: {reason}\n\n\
             Start cargo inside the qontinui-runner checkout (its .cargo/config.toml \
             sets the pin), or export the pin yourself, e.g.\n\
             \x20   POSTGRESQL_VERSION='=18.7.0' cargo build --manifest-path ...\n\n\
             A runner that embeds another PostgreSQL major cannot open an existing \
             cluster's data dir.\n"
        ),
    }
}

/// The `"=X.Y.Z"` value of the `POSTGRESQL_VERSION = "..."` line in a cargo
/// config, or `None` when there is no such line.
fn pinned_postgres_version(config_toml: &str) -> Option<&str> {
    config_toml.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix("POSTGRESQL_VERSION")?
            .trim_start()
            .strip_prefix('=')?
            .trim();
        value.strip_prefix('"')?.split('"').next()
    })
}

/// The major of an exact `=X.Y.Z` requirement.
fn exact_requirement_major(req: &str) -> Option<u64> {
    let rest = req.trim().strip_prefix('=')?.trim();
    let mut parts = rest.split('.');
    let major = parts.next()?.parse().ok()?;
    let exact = parts.count() == 2 && rest.split('.').all(|p| p.parse::<u64>().is_ok());
    exact.then_some(major)
}

/// Pure verdict for [`guard_bundled_postgres_pin`]: `Err` refuses the build,
/// `Ok(Some)` builds with a warning, `Ok(None)` is the pinned build.
fn bundled_postgres_pin_verdict(
    pinned: Option<&str>,
    env: Option<&str>,
) -> Result<Option<String>, String> {
    let pinned = pinned.ok_or_else(|| {
        "the repo-root .cargo/config.toml has no POSTGRESQL_VERSION = \"=X.Y.Z\" pin".to_string()
    })?;
    let pinned_major = exact_requirement_major(pinned).ok_or_else(|| {
        format!("the repo-root .cargo/config.toml pins POSTGRESQL_VERSION = {pinned:?}, not an exact =X.Y.Z")
    })?;
    let env = match env.map(str::trim) {
        None | Some("") => {
            return Err(format!(
                "POSTGRESQL_VERSION is not set, so postgresql_embedded would embed upstream's \
                 newest PostgreSQL instead of the pinned {pinned}. Cargo did not read the \
                 repo-root .cargo/config.toml (it was started outside the repo)"
            ))
        }
        Some(v) => v,
    };
    if env == pinned {
        return Ok(None);
    }
    match exact_requirement_major(env) {
        Some(m) if m == pinned_major => Ok(Some(format!(
            "POSTGRESQL_VERSION={env} overrides the pinned {pinned} (same major)"
        ))),
        Some(_) => Err(format!(
            "POSTGRESQL_VERSION={env} is a different major than the pinned {pinned}"
        )),
        None => Err(format!(
            "POSTGRESQL_VERSION={env:?} is not an exact =X.Y.Z requirement (pinned: {pinned})"
        )),
    }
}

/// Does the build actually carry `--cfg tokio_unstable`?
///
/// Pure — a function of the two environment strings alone — so the parsing this
/// guard's whole value rests on is unit-tested instead of only ever exercised by
/// a developer hitting the panic.
///
/// **Cargo's precedence, honoured rather than `||`-ed.** `CARGO_ENCODED_RUSTFLAGS`
/// is the authoritative, `\x1f`-separated list Cargo will hand rustc; it already
/// folds in `RUSTFLAGS`, `.cargo/config.toml`'s `[build] rustflags`, and
/// per-target `rustflags`. So when it is **present** it is the whole truth and
/// `RUSTFLAGS` must be ignored — including when it is present and *empty*, which
/// is exactly the "a stale `RUSTFLAGS` is exported in this shell but Cargo is not
/// forwarding it" case. `||`-ing the two lets that stale value satisfy the guard
/// while rustc never sees the cfg, which reproduces the runtime
/// `ConsoleLayer::build` assert this guard exists to prevent. The raw `RUSTFLAGS`
/// arm is therefore a fallback for the only case it can be right about: a
/// non-Cargo invocation where the encoded variable is absent entirely.
fn rustflags_carry_tokio_unstable(encoded: Option<&str>, raw: Option<&str>) -> bool {
    match encoded {
        // `\x1f`-separated, and Cargo does NOT re-split on whitespace: a field
        // is one flag.
        Some(e) => flags_carry_tokio_unstable(e.split('\x1f')),
        // Absent means "not invoked by a Cargo that sets it". `RUSTFLAGS` is a
        // single string rustc-style, so it whitespace-splits.
        None => raw.is_some_and(|r| flags_carry_tokio_unstable(r.split_whitespace())),
    }
}

/// Scan an already-split flag list for `--cfg tokio_unstable`.
///
/// **Both spellings, because rustc accepts both and developers write both.**
/// `--cfg tokio_unstable` arrives as two tokens; `--cfg=tokio_unstable` arrives
/// as one. The previous guard compared every token against the bare string
/// `"tokio_unstable"`, so the joined spelling — the one
/// `src-tauri/.cargo/config.toml` already uses for `--remap-path-prefix=…`, and
/// therefore the one a developer here would plausibly copy — failed the guard
/// and told them to set a flag they had already set.
///
/// A bare `tokio_unstable` token that is NOT preceded by `--cfg` is deliberately
/// not a match: it is not a cfg, and accepting it would let an unrelated flag
/// value wave the guard through.
fn flags_carry_tokio_unstable<'a, I: IntoIterator<Item = &'a str>>(flags: I) -> bool {
    let mut prev_was_cfg = false;
    for flag in flags {
        let flag = flag.trim();
        if flag.is_empty() {
            continue;
        }
        if prev_was_cfg && flag == "tokio_unstable" {
            return true;
        }
        if let Some(value) = flag.strip_prefix("--cfg=") {
            if value.trim() == "tokio_unstable" {
                return true;
            }
        }
        prev_was_cfg = flag == "--cfg";
    }
    false
}

// ---------------------------------------------------------------------------
// Build provenance (plan 2026-08-23-build-provenance-assertion, Phases 1b + 2)
// ---------------------------------------------------------------------------
//
// The runner is built in two independent steps — Vite writes `dist/`, cargo
// embeds it — and nothing asserted they describe the same tree. These stamps
// record WHAT TREE STATE the binary was built from as content hashes, because
// agents build from dirty worktrees as normal practice and a commit SHA says
// nothing about uncommitted edits. `/health` surfaces them under `provenance`.
//
// This is a Rust PORT of `fold_lines` in `scripts/frontend-provenance.mjs`,
// which is the canonical implementation (vite and the temp-runner launcher use
// it). Both are pinned to `scripts/fixtures/provenance-fold.json` by a test on
// each side — change the format in both or neither. The format:
//   * one line per input, `<repo-relative path> <40-hex oid>`, or
//     `<path> absent` for an input recorded at build time and since deleted;
//   * git's own path spelling verbatim, sorted by UTF-8 byte value;
//   * every line `\n`-terminated, the last included.
// Oids and the fold are hashed with `git hash-object` on both sides, so
// `core.autocrlf` normalization is identical everywhere.
//
// What these stamps can and cannot see (D1): cargo re-runs this script only
// when a WATCHED path moves, so every stamp here is "as of the LAST
// build-script run", not "as of this compile". Neither `src` nor `../src` is
// watched, on purpose: a re-run changes these env values, and changed
// build-script output rebuilds EVERY target of the package -- a bin-only edit
// would recompile the whole lib and all bins, and a `.tsx` edit the whole
// runner, under rust-analyzer too. Instead, `pnpm run build:exe`
// (`scripts/build-exe.mjs`) sets QONTINUI_PROVENANCE_NONCE to a fresh value,
// and this script declares `rerun-if-env-changed` on it: every build:exe
// re-stamps, whether or not its Vite step rewrote `../dist`. Any build that
// rewrites `../dist` (a watched path; `build-id.txt` carries a timestamp) also
// re-stamps. What may NOT re-stamp is a bare `cargo build` after a Rust edit,
// or the supervisor's path that builds on a PRIOR `dist/` after a failed
// `npm run build` (its `frontend_stale_any`): that exe carries the previous
// run's stamps. A launch-time `scripts/frontend-provenance.mjs verify` then
// usually reports the Rust half as a mismatch naming `build:exe` -- but NOT
// always: if the worktree is later returned to the stamped state (a stash, a
// checkout, a revert) the comparison matches an exe built from different code.
// The supervisor setting the nonce too closes its half of that; it is a
// follow-up in qontinui-supervisor.
//
// Recompute failure is `unknown`, never `false` (D3): no git, no repo, an
// unreadable input — the check produced no verdict, and saying "disagree"
// would be a lie about a correct tree.

/// Repo-root-relative pathspecs of the Rust half's binary-affecting inputs:
/// the crate, its in-repo path dependencies, the vendored `[patch]`, and what
/// `generate_context!` / `include_str!` embed. Must equal `RUST_SRC_PATHSPECS`
/// in `scripts/frontend-provenance.mjs`. The `../qontinui-schemas` sibling is
/// out of scope on purpose (sibling-pin-check.sh owns sibling drift).
const RUST_SRC_PATHSPECS: &[&str] = &[
    "src-tauri/src",
    "src-tauri/build.rs",
    "src-tauri/Cargo.toml",
    "src-tauri/capabilities",
    "src-tauri/runner-error-fixes",
    "src-tauri/tauri.conf.json",
    "src-tauri/resources",
    "src-tauri/icons",
    "src-tauri/clorinde",
    "crates/spec-check",
    "crates/runner-stats",
    "crates/runner-win32",
    "crates/pty-holder",
    "crates/session-lifecycle",
    "vendor/tao-0.37.2",
    "vendor/portable-pty-0.8.1",
    "Cargo.toml",
    "Cargo.lock",
];

const PROVENANCE_UNKNOWN: &str = "unknown";

/// One fold input: a repo-relative path and its git blob oid, `None` when the
/// input is absent.
type PathOid = (String, Option<String>);

/// The fold text for `(path, oid)` entries; `None` is an absent input.
fn fold_lines(entries: &[PathOid]) -> String {
    let mut rows: Vec<(String, &Option<String>)> = entries
        .iter()
        .map(|(p, o)| (p.replace('\\', "/"), o))
        .collect();
    // `str`'s `Ord` is byte-lexicographic over UTF-8 — LC_ALL=C order.
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (path, oid) in rows {
        out.push_str(&path);
        out.push(' ');
        out.push_str(oid.as_deref().unwrap_or("absent"));
        out.push('\n');
    }
    out
}

// The build script's git spawns — the embedded `QONTINUI_GIT_SHA`, the
// `unstamped-<sha>` fallback build id, and every provenance stamp below —
// inherit the environment cargo was started in. A cargo build launched from
// inside a git hook carries that hook's GIT_DIR / GIT_INDEX_FILE, and `-C`
// does not override an inherited GIT_DIR, so those gits would answer about
// the hook's repository and the binary would embed ITS sha. This is the
// crate's own list (`git_posture::REPO_LOCAL_GIT_ENV`), included rather than
// copied so the two cannot drift (plan
// 2026-11-16-runner-build-script-git-spawns-inherit-a-hooks-repo-local-git-env).
include!("src/git_posture/repo_local_git_env.rs");

/// The build script's ONE git constructor: `git` with every
/// [`REPO_LOCAL_GIT_ENV`] name removed. A build script is its own crate and
/// cannot reach `process_helpers::no_window`, so this mirrors only
/// `git_posture::scrub_repo_local_git_env` — no prompt posture, which a
/// local `rev-parse` / `ls-files` / `hash-object` never needs. Deliberately
/// not named `scrubbed_git`: `process_helpers::scrubbed_git` exists and also
/// forces the locale and the credential-prompt settings. The raw-git guard
/// (`process_helpers::raw_git_guard`) allows exactly one marked spawn in this
/// file — this one.
fn build_script_git() -> std::process::Command {
    // git-env-ok: a build script is its own crate and cannot reach process_helpers::no_window; this is build.rs's only git constructor and it scrubs git_posture's REPO_LOCAL_GIT_ENV
    let mut cmd = std::process::Command::new("git");
    for var in REPO_LOCAL_GIT_ENV {
        cmd.env_remove(var);
    }
    cmd
}

fn git_output(
    root: &std::path::Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = build_script_git()
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if let Some(bytes) = stdin {
        // Feed stdin from a thread so a large stdout cannot deadlock the pipe.
        let mut pipe = child.stdin.take().ok_or("git stdin unavailable")?;
        let bytes = bytes.to_vec();
        let writer = std::thread::spawn(move || pipe.write_all(&bytes));
        let out = child
            .wait_with_output()
            .map_err(|e| format!("git {args:?} failed: {e}"))?;
        let wrote = writer.join();
        // Git's own exit status first: a git that failed early surfaces to the
        // writer as a broken pipe, and its stderr is the useful half.
        let stdout = finish_git(args, out)?;
        wrote
            .map_err(|_| "git stdin writer panicked".to_string())?
            .map_err(|e| format!("git {args:?} stdin: {e}"))?;
        return Ok(stdout);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("git {args:?} failed: {e}"))?;
    finish_git(args, out)
}

fn finish_git(args: &[&str], out: std::process::Output) -> Result<Vec<u8>, String> {
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {args:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The files whose change can move `HEAD` for the checkout containing `dir`,
/// resolved by git itself (`rev-parse --git-path`) so a primary checkout and a
/// linked worktree both work: `HEAD` and `logs/HEAD`
/// (per-worktree; the reflog moves on every commit, reset or checkout in THIS
/// worktree, even when the branch ref is packed and has no loose file), the
/// checked-out branch's loose ref (from `symbolic-ref -q HEAD`; it resolves into
/// the COMMON dir, so a linked worktree watches the shared ref file for its own
/// branch only), and `reftable/tables.list` in a reftable repository.
///
/// Never a directory and never `packed-refs`: cargo watches a directory
/// recursively, so `refs/heads` reran the build script on every peer commit to
/// any branch; `packed-refs` is shared by every worktree and rewritten by ref
/// deletions, `fetch --prune` and `gc`, none of which move this checkout's
/// `HEAD`. Only paths that EXIST are returned — cargo treats a missing
/// `rerun-if-changed` path as "always rerun". Git failing or `dir` not being in
/// a repository (a source tarball) yields an empty list.
///
/// Accepted costs and gaps:
/// - (a) A `git gc` costs one rerun per worktree: it rewrites `logs/HEAD` and
///   packs the loose branch ref, whose vanished path forces one rerun that
///   re-resolves this list. Once per gc, not once per build.
/// - (b) With `core.logAllRefUpdates=false` AND the branch packed, a commit
///   touches none of these files, so the stamp stays stale until the next
///   rerun for another reason. Known, accepted stale gap (the reflog is off by
///   default only in bare repositories, which never build).
/// - (c) In a reftable PRIMARY checkout `tables.list` is the shared table list,
///   so there the script reruns on any ref activity in the repo — extra reruns,
///   never a stale stamp. A linked worktree's list is per-worktree.
/// - (d) On an UNBORN branch only `HEAD` exists, and the first commit creates
///   `logs/HEAD` and the branch ref without rewriting `HEAD`, so the stamp
///   reads the pre-commit value until the next rerun for another reason. The
///   runner repo is never unborn; accepted.
fn git_watch_paths(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let stdout = |args: &[&str]| -> Option<String> {
        let out = git_output(dir, args, None).ok()?;
        let s = String::from_utf8(out).ok()?.trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let mut names: Vec<String> = ["HEAD", "logs/HEAD", "reftable/tables.list"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    // Detached HEAD has no symbolic ref; HEAD and logs/HEAD cover it.
    if let Some(branch) = stdout(&["symbolic-ref", "-q", "HEAD"]) {
        names.push(branch);
    }
    let mut paths = Vec::new();
    for name in names {
        // No `--path-format=absolute`: a git older than 2.31 echoes the unknown
        // option to stdout and exits 0, which would silently drop every watch.
        // `--git-path` answers relative to the directory git ran in (`dir`), or
        // absolute (a linked worktree); `join` handles both.
        let Some(p) = stdout(&["rev-parse", "--git-path", &name]) else {
            continue;
        };
        let p = dir.join(p);
        if p.is_file() && !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

/// `git_watch_paths` against hermetic fixture repositories. Placed here rather
/// than at the end of the file to keep it hunk-disjoint from edits there.
#[cfg(test)]
mod git_watch_tests {
    use super::git_watch_paths;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Run a fixture git command isolated from the developer's config and
    /// environment: no global/system config, no injected `GIT_CONFIG_*`, no
    /// env that relocates the repository or changes its ref format.
    fn git(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_DEFAULT_REF_FORMAT")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // `GIT_CONFIG_GLOBAL` is git >= 2.32; an older git reads
            // `$HOME/.gitconfig`, so point HOME somewhere empty as well.
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .status()
            .expect("git runs");
        assert!(st.success(), "git {args:?} failed in {}", dir.display());
    }

    /// `<tmp>/main`: one commit on branch `main`, with a nested `src-tauri`
    /// dir mirroring where the build script runs.
    fn repo(tmp: &Path) -> PathBuf {
        let main = tmp.join("main");
        std::fs::create_dir_all(main.join("src-tauri")).unwrap();
        git(&main, &["init", "-q", "--template=", "-b", "main"]);
        git(&main, &["config", "user.name", "t"]);
        git(&main, &["config", "user.email", "t@example.invalid"]);
        git(&main, &["config", "core.logAllRefUpdates", "true"]);
        git(&main, &["config", "commit.gpgsign", "false"]);
        std::fs::write(main.join("src-tauri/f"), "x").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "init"]);
        main
    }

    /// Every returned path is an existing regular file; returned canonical
    /// and `/`-separated for suffix matching (the production paths may carry a
    /// `..` segment from the `src-tauri/..` spelling, which cargo accepts).
    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| {
                assert!(p.is_file(), "{} is not an existing file", p.display());
                std::fs::canonicalize(p)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    /// The branch-checkout layout is not the files ref backend (a git whose
    /// default became reftable): the loose-ref assertions do not apply.
    fn files_backend(main: &Path) -> bool {
        main.join(".git/refs/heads/main").is_file()
    }

    fn no_dirs_no_packed_refs(n: &[String]) {
        assert!(
            !n.iter()
                .any(|p| p.ends_with("/refs") || p.ends_with("/refs/heads")),
            "a directory watch fires on every peer ref: {n:?}"
        );
        assert!(
            !n.iter().any(|p| p.ends_with("packed-refs")),
            "packed-refs is shared and moves on peer ref deletions: {n:?}"
        );
    }

    #[test]
    fn branch_checkout_watches_head_reflog_and_loose_branch_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        if !files_backend(&main) {
            return;
        }
        let n = names(&git_watch_paths(&main.join("src-tauri").join("..")));
        assert!(n.iter().any(|p| p.ends_with("main/.git/HEAD")), "{n:?}");
        assert!(
            n.iter().any(|p| p.ends_with("main/.git/logs/HEAD")),
            "{n:?}"
        );
        assert!(
            n.iter().any(|p| p.ends_with("main/.git/refs/heads/main")),
            "{n:?}"
        );
        assert_eq!(n.len(), 3, "{n:?}");
        no_dirs_no_packed_refs(&n);
    }

    #[test]
    fn linked_worktree_head_is_per_worktree_and_branch_ref_is_in_common_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        if !files_backend(&main) {
            return;
        }
        let wt = tmp.path().join("wt");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        assert!(
            wt.join(".git").is_file(),
            "a linked worktree's .git is a file"
        );
        let n = names(&git_watch_paths(&wt.join("src-tauri").join("..")));
        assert!(
            n.iter().any(|p| p.ends_with("main/.git/worktrees/wt/HEAD")),
            "{n:?}"
        );
        assert!(
            n.iter()
                .any(|p| p.ends_with("main/.git/worktrees/wt/logs/HEAD")),
            "{n:?}"
        );
        assert!(
            n.iter()
                .any(|p| p.ends_with("main/.git/refs/heads/feature")),
            "the branch ref resolves into the common dir: {n:?}"
        );
        assert!(
            !n.iter().any(|p| p.ends_with("refs/heads/main")),
            "a peer branch's ref is not watched: {n:?}"
        );
        assert!(
            !n.iter().any(|p| p.ends_with("main/.git/HEAD")),
            "the primary checkout's HEAD is not this worktree's: {n:?}"
        );
        no_dirs_no_packed_refs(&n);
    }

    #[test]
    fn detached_head_watches_only_head_and_reflog() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        git(&main, &["checkout", "-q", "--detach"]);
        let n = names(&git_watch_paths(&main));
        assert_eq!(n.len(), 2, "{n:?}");
        assert!(n.iter().any(|p| p.ends_with(".git/HEAD")), "{n:?}");
        assert!(n.iter().any(|p| p.ends_with(".git/logs/HEAD")), "{n:?}");
        no_dirs_no_packed_refs(&n);
    }

    #[test]
    fn packed_branch_ref_is_not_emitted_but_the_reflog_still_is() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        if !files_backend(&main) {
            return;
        }
        git(&main, &["pack-refs", "--all"]);
        assert!(!main.join(".git/refs/heads/main").exists());
        assert!(main.join(".git/packed-refs").is_file());
        let n = names(&git_watch_paths(&main));
        assert!(!n.iter().any(|p| p.ends_with("refs/heads/main")), "{n:?}");
        assert!(n.iter().any(|p| p.ends_with(".git/HEAD")), "{n:?}");
        assert!(n.iter().any(|p| p.ends_with(".git/logs/HEAD")), "{n:?}");
        assert_eq!(n.len(), 2, "{n:?}");
        no_dirs_no_packed_refs(&n);
    }

    /// `main()` passes the RELATIVE `..`; the answer must name the same files
    /// as an absolute spelling of the same directory.
    #[test]
    fn relative_dir_resolves_the_same_files_as_absolute() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        let cwd = std::env::current_dir().unwrap();
        // Relative path from the test's cwd to the fixture: `..` up to the
        // root, then down. Not expressible across drives (Windows) — skip.
        let Ok(down) = main.strip_prefix(main.ancestors().last().unwrap()) else {
            return;
        };
        if cwd.ancestors().last() != main.ancestors().last() {
            return;
        }
        let mut rel = PathBuf::new();
        for _ in cwd.components().skip(1) {
            rel.push("..");
        }
        let rel = rel.join(down).join("src-tauri").join("..");
        assert!(rel.is_relative());
        let mut a = names(&git_watch_paths(&rel));
        let mut b = names(&git_watch_paths(&main));
        a.sort();
        b.sort();
        assert!(!a.is_empty());
        assert_eq!(a, b);
    }

    #[test]
    fn non_repository_watches_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        // A broken `.git` file stops git's upward discovery at the tempdir,
        // which may sit inside a checkout on a developer box.
        let dir = tmp.path().join("plain");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "gitdir: /nonexistent/for-test\n").unwrap();
        assert!(git_watch_paths(&dir).is_empty());
    }
}

fn hash_text(root: &std::path::Path, text: &str) -> Result<String, String> {
    let out = git_output(root, &["hash-object", "--stdin"], Some(text.as_bytes()))?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// One `git hash-object --stdin-paths` over the paths that exist; a missing
/// path is `None` (the `absent` marker).
fn hash_paths(root: &std::path::Path, paths: &[String]) -> Result<Vec<PathOid>, String> {
    // A directory (e.g. an untracked symlink to one, which `ls-files` lists as a
    // file) cannot be hash-object'ed: it is `absent`, the same rule the Node
    // side applies. `is_dir` follows symlinks, like Node's `statSync`.
    let present: Vec<&String> = paths
        .iter()
        .filter(|p| {
            let q = root.join(p);
            q.exists() && !q.is_dir()
        })
        .collect();
    let mut oids: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    if !present.is_empty() {
        let mut input = String::new();
        for p in &present {
            input.push_str(p);
            input.push('\n');
        }
        let out = git_output(
            root,
            &["hash-object", "--stdin-paths"],
            Some(input.as_bytes()),
        )?;
        let text = String::from_utf8_lossy(&out);
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() != present.len() {
            return Err(format!(
                "git hash-object returned {} oids for {} paths",
                lines.len(),
                present.len()
            ));
        }
        for (p, oid) in present.iter().zip(lines) {
            oids.insert(p.as_str(), oid.trim().to_string());
        }
    }
    Ok(paths
        .iter()
        .map(|p| (p.clone(), oids.get(p.as_str()).cloned()))
        .collect())
}

fn unignored_paths(root: &std::path::Path, pathspecs: &[&str]) -> Result<Vec<String>, String> {
    let mut args = vec![
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
    ];
    args.extend_from_slice(pathspecs);
    let out = git_output(root, &args, None)?;
    let mut paths: Vec<String> = out
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).replace('\\', "/"))
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn rust_src_hash(root: &std::path::Path) -> Result<String, String> {
    let inputs = unignored_paths(root, RUST_SRC_PATHSPECS)?;
    hash_text(root, &fold_lines(&hash_paths(root, &inputs)?))
}

/// Paths `git status --porcelain -z` reports, rename/copy sources included.
fn porcelain_paths(z: &[u8]) -> Vec<String> {
    let fields: Vec<&[u8]> = z.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();
    let mut paths = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let f = fields[i];
        i += 1;
        if f.len() < 4 {
            continue;
        }
        let (x, y) = (f[0], f[1]);
        paths.push(String::from_utf8_lossy(&f[3..]).replace('\\', "/"));
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            if let Some(orig) = fields.get(i) {
                paths.push(String::from_utf8_lossy(orig).replace('\\', "/"));
                i += 1;
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// `(dirty, tree_hash)`. A clean tree's hash IS `HEAD^{tree}`, checkable with
/// one `git rev-parse`; a dirty tree folds `tree <HEAD^{tree}>` with every
/// changed path's current oid. `--no-optional-locks` keeps `status` from
/// taking the index lock a concurrent git command may hold. Nothing is written
/// to the object store (`hash-object` without `-w`).
fn tree_state(root: &std::path::Path) -> Result<(bool, String), String> {
    let head_tree =
        String::from_utf8_lossy(&git_output(root, &["rev-parse", "HEAD^{tree}"], None)?)
            .trim()
            .to_string();
    let status = git_output(
        root,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
        ],
        None,
    )?;
    let changed = porcelain_paths(&status);
    if changed.is_empty() {
        return Ok((false, head_tree));
    }
    let fold = format!(
        "tree {head_tree}\n{}",
        fold_lines(&hash_paths(root, &changed)?)
    );
    Ok((true, hash_text(root, &fold)?))
}

/// Whether the embedded dist's recorded frontend inputs still hash to the
/// `frontendSrcHash` recorded in `dist/provenance.json`.
#[derive(Debug, PartialEq)]
enum HalvesAgree {
    Yes,
    No {
        recomputed: String,
        differing: Vec<String>,
    },
    Unknown(String),
}

impl HalvesAgree {
    fn wire(&self) -> &'static str {
        match self {
            HalvesAgree::Yes => "true",
            HalvesAgree::No { .. } => "false",
            HalvesAgree::Unknown(_) => PROVENANCE_UNKNOWN,
        }
    }
}

/// `(recorded frontendSrcHash, recorded inputs)` out of `provenance.json`.
fn parse_provenance(json: &str) -> Result<(String, Vec<PathOid>), String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("dist/provenance.json unparseable: {e}"))?;
    let recorded = v
        .get("frontendSrcHash")
        .and_then(|h| h.as_str())
        .filter(|h| !h.is_empty())
        .unwrap_or(PROVENANCE_UNKNOWN)
        .to_string();
    let inputs = v
        .get("inputs")
        .and_then(|i| i.as_array())
        .ok_or("dist/provenance.json has no inputs list")?
        .iter()
        .map(|e| {
            let path = e
                .get("path")
                .and_then(|p| p.as_str())
                .ok_or("an input has no path")?;
            let oid = e.get("oid").and_then(|o| o.as_str()).map(str::to_string);
            Ok((path.to_string(), oid))
        })
        .collect::<Result<Vec<_>, &str>>()?;
    Ok((recorded, inputs))
}

fn check_halves(root: &std::path::Path, recorded: &str, inputs: &[PathOid]) -> HalvesAgree {
    if recorded == PROVENANCE_UNKNOWN {
        return HalvesAgree::Unknown("the frontend build could not measure its inputs".into());
    }
    if inputs.is_empty() {
        // A fold over nothing would "match" any edit.
        return HalvesAgree::Unknown("dist/provenance.json records no inputs".into());
    }
    let paths: Vec<String> = inputs.iter().map(|(p, _)| p.clone()).collect();
    let now = match hash_paths(root, &paths) {
        Ok(n) => n,
        Err(e) => return HalvesAgree::Unknown(e),
    };
    let recomputed = match hash_text(root, &fold_lines(&now)) {
        Ok(h) => h,
        Err(e) => return HalvesAgree::Unknown(e),
    };
    if recomputed == recorded {
        return HalvesAgree::Yes;
    }
    let before: std::collections::HashMap<&str, &Option<String>> =
        inputs.iter().map(|(p, o)| (p.as_str(), o)).collect();
    let differing = now
        .iter()
        .filter(|(p, o)| before.get(p.as_str()).copied() != Some(o))
        .map(|(p, _)| p.clone())
        .collect();
    HalvesAgree::No {
        recomputed,
        differing,
    }
}

fn stamp_provenance() {
    // Manifest and lock only: an edit there rebuilds every target anyway, so
    // re-running this script costs nothing extra. `src` / `../src` are NOT
    // watched -- see the section comment for the cost and what keeps the
    // stamps exact without them.
    for p in ["Cargo.toml", "../Cargo.toml", "../Cargo.lock"] {
        println!("cargo:rerun-if-changed={p}");
    }
    // Set to a fresh value by `pnpm run build:exe` so a sanctioned build always
    // re-stamps (see the section comment).
    println!("cargo:rerun-if-env-changed=QONTINUI_PROVENANCE_NONCE");

    let root = git_output(
        std::path::Path::new("."),
        &["rev-parse", "--show-toplevel"],
        None,
    )
    .map(|o| std::path::PathBuf::from(String::from_utf8_lossy(&o).trim()));

    let (dirty, tree_hash, rust_hash) = match &root {
        Ok(root) => {
            let (dirty, tree) = match tree_state(root) {
                Ok((d, t)) => (d.to_string(), t),
                Err(_) => (
                    PROVENANCE_UNKNOWN.to_string(),
                    PROVENANCE_UNKNOWN.to_string(),
                ),
            };
            let rust = rust_src_hash(root).unwrap_or_else(|_| PROVENANCE_UNKNOWN.to_string());
            (dirty, tree, rust)
        }
        Err(_) => (
            PROVENANCE_UNKNOWN.to_string(),
            PROVENANCE_UNKNOWN.to_string(),
            PROVENANCE_UNKNOWN.to_string(),
        ),
    };
    println!("cargo:rustc-env=QONTINUI_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=QONTINUI_TREE_HASH={tree_hash}");
    println!("cargo:rustc-env=QONTINUI_RUST_SRC_HASH={rust_hash}");

    // The embedded dist's own record. Absent is the normal state of a bare
    // `cargo check` and of a dist built before Phase 1 — `unknown`, and a
    // warning only when a real (build-id-stamped) dist lacks it.
    let (frontend_hash, agree) = match std::fs::read_to_string("../dist/provenance.json") {
        Err(_) => {
            if std::path::Path::new("../dist/build-id.txt").exists() {
                println!(
                    "cargo:warning=dist/provenance.json is missing — this dist predates \
                     provenance stamping, so /health cannot say which frontend sources the \
                     binary embeds. Run `pnpm run build` (or `pnpm run build:exe`)."
                );
            }
            (
                PROVENANCE_UNKNOWN.to_string(),
                HalvesAgree::Unknown("dist/provenance.json absent".into()),
            )
        }
        Ok(json) => match (parse_provenance(&json), &root) {
            (Err(e), _) => (PROVENANCE_UNKNOWN.to_string(), HalvesAgree::Unknown(e)),
            (Ok((recorded, _)), Err(e)) => (recorded, HalvesAgree::Unknown(e.clone())),
            (Ok((recorded, inputs)), Ok(root)) => {
                let agree = check_halves(root, &recorded, &inputs);
                (recorded, agree)
            }
        },
    };
    match &agree {
        HalvesAgree::No {
            recomputed,
            differing,
        } => {
            let shown: Vec<&str> = differing.iter().take(5).map(String::as_str).collect();
            println!(
                "cargo:warning=the embedded dist is STALE: its frontend sources changed since \
                 `pnpm run build` (recorded frontendSrcHash {frontend_hash}, now {recomputed}; \
                 {} file(s) differ, e.g. {}). /health will report halvesAgree=false. Fix: \
                 `pnpm run build:exe`.",
                differing.len(),
                shown.join(", ")
            );
        }
        HalvesAgree::Unknown(why) if frontend_hash != PROVENANCE_UNKNOWN => {
            println!(
                "cargo:warning=could not verify the embedded dist against its frontend \
                 sources ({why}); /health will report halvesAgree=null."
            );
        }
        _ => {}
    }
    println!("cargo:rustc-env=QONTINUI_FRONTEND_SRC_HASH={frontend_hash}");
    println!("cargo:rustc-env=QONTINUI_HALVES_AGREE={}", agree.wire());
}

/// Unit tests for the build script's pure helpers.
///
/// These run under `cargo test --lib` because `src/wedge_diagnostics.rs` pulls
/// this file into the library's test binary with `#[path]`; see the comment on
/// `main` above for why that indirection exists.
#[cfg(test)]
mod tests {
    use super::{flags_carry_tokio_unstable, rustflags_carry_tokio_unstable};

    /// `RUSTFLAGS="--cfg tokio_unstable"` — two whitespace-separated tokens.
    #[test]
    fn the_two_field_spelling_is_accepted() {
        assert!(rustflags_carry_tokio_unstable(
            None,
            Some("--cfg tokio_unstable")
        ));
    }

    /// `RUSTFLAGS="--cfg=tokio_unstable"` — one token. rustc accepts it, and the
    /// old guard rejected it, telling the developer to set a flag they had set.
    #[test]
    fn the_joined_spelling_is_accepted() {
        assert!(rustflags_carry_tokio_unstable(
            None,
            Some("--cfg=tokio_unstable")
        ));
        // And the same spelling arriving through the encoded variable, which is
        // what a `.cargo/config.toml` `rustflags = ["--cfg=tokio_unstable"]`
        // produces.
        assert!(rustflags_carry_tokio_unstable(
            Some("--cfg=tokio_unstable"),
            None
        ));
    }

    /// The authoritative variable is `\x1f`-separated, never whitespace-split.
    #[test]
    fn the_encoded_variable_is_split_on_the_unit_separator() {
        assert!(rustflags_carry_tokio_unstable(
            Some("--cfg\u{1f}tokio_unstable"),
            None
        ));
        assert!(rustflags_carry_tokio_unstable(
            Some("-C\u{1f}target-cpu=native\u{1f}--cfg\u{1f}tokio_unstable"),
            None
        ));
        // A field is ONE flag: `"--cfg tokio_unstable"` as a single `\x1f`
        // field is not two flags, and rustc would reject it too.
        assert!(!rustflags_carry_tokio_unstable(
            Some("--cfg tokio_unstable"),
            None
        ));
    }

    /// Nothing set at all — the case the guard exists for.
    #[test]
    fn an_absent_flag_is_rejected() {
        assert!(!rustflags_carry_tokio_unstable(None, None));
        assert!(!rustflags_carry_tokio_unstable(Some(""), None));
        assert!(!rustflags_carry_tokio_unstable(
            Some("-C\u{1f}debuginfo=2"),
            Some("-C debuginfo=2")
        ));
    }

    /// **Cargo's precedence.** `CARGO_ENCODED_RUSTFLAGS` present — even empty —
    /// is the whole truth; a stale `RUSTFLAGS` inherited from the shell must not
    /// wave the guard through, because rustc will never see the cfg and the
    /// build would panic inside `ConsoleLayer::build` at startup instead.
    #[test]
    fn a_stale_rustflags_cannot_satisfy_the_guard_when_cargo_encoded_is_present() {
        assert!(!rustflags_carry_tokio_unstable(
            Some(""),
            Some("--cfg tokio_unstable")
        ));
        assert!(!rustflags_carry_tokio_unstable(
            Some("-C\u{1f}debuginfo=2"),
            Some("--cfg=tokio_unstable")
        ));
    }

    /// A bare `tokio_unstable` with no `--cfg` in front of it is a value, not a
    /// cfg, and must not satisfy the guard.
    #[test]
    fn a_bare_token_is_not_a_cfg() {
        assert!(!flags_carry_tokio_unstable(["tokio_unstable"]));
        assert!(!flags_carry_tokio_unstable([
            "--allow",
            "tokio_unstable",
            "-C",
            "opt-level=0"
        ]));
        // ...but the flag directly after `--cfg` is.
        assert!(flags_carry_tokio_unstable([
            "--allow",
            "unused",
            "--cfg",
            "tokio_unstable"
        ]));
    }

    /// Empty fields (a trailing separator, a double space) must not break the
    /// two-token pairing.
    #[test]
    fn empty_fields_do_not_break_the_pairing() {
        assert!(rustflags_carry_tokio_unstable(
            Some("--cfg\u{1f}\u{1f}tokio_unstable\u{1f}"),
            None
        ));
        assert!(rustflags_carry_tokio_unstable(
            None,
            Some("  --cfg   tokio_unstable  ")
        ));
    }
}

#[cfg(test)]
mod bundled_postgres_pin_tests {
    use super::*;

    #[test]
    fn the_root_config_carries_an_exact_pin() {
        let pin = pinned_postgres_version(ROOT_CARGO_CONFIG).expect("pin line");
        assert!(exact_requirement_major(pin).is_some(), "{pin}");
    }

    #[test]
    fn an_unset_or_blank_pin_is_refused() {
        for env in [None, Some(""), Some("  ")] {
            let err = bundled_postgres_pin_verdict(Some("=18.6.0"), env).unwrap_err();
            assert!(err.contains("not set"), "{err}");
        }
    }

    #[test]
    fn the_pinned_value_builds_silently() {
        assert_eq!(
            bundled_postgres_pin_verdict(Some("=18.6.0"), Some("=18.6.0")),
            Ok(None)
        );
    }

    #[test]
    fn a_same_major_override_warns_and_a_major_change_or_float_refuses() {
        assert!(matches!(
            bundled_postgres_pin_verdict(Some("=18.6.0"), Some("=18.5.0")),
            Ok(Some(_))
        ));
        assert!(bundled_postgres_pin_verdict(Some("=18.6.0"), Some("=19.0.0")).is_err());
        assert!(bundled_postgres_pin_verdict(Some("=18.6.0"), Some("*")).is_err());
        assert!(bundled_postgres_pin_verdict(Some("=18.6.0"), Some("18")).is_err());
    }

    #[test]
    fn a_missing_or_inexact_pin_is_refused() {
        assert!(bundled_postgres_pin_verdict(None, Some("=18.6.0")).is_err());
        assert!(bundled_postgres_pin_verdict(Some("18.6"), Some("=18.6.0")).is_err());
    }
}

/// The provenance fold is a byte contract shared with
/// `scripts/frontend-provenance.mjs`; the fixture pins both sides.
#[cfg(test)]
mod provenance_tests {
    use super::{fold_lines, parse_provenance, porcelain_paths, PathOid};

    #[test]
    fn fold_matches_the_shared_fixture() {
        let fx: serde_json::Value =
            serde_json::from_str(include_str!("../scripts/fixtures/provenance-fold.json")).unwrap();
        let entries: Vec<PathOid> = fx["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["path"].as_str().unwrap().to_string(),
                    e["oid"].as_str().map(str::to_string),
                )
            })
            .collect();
        assert_eq!(fold_lines(&entries), fx["expected_fold"].as_str().unwrap());
    }

    #[test]
    fn porcelain_parsing_keeps_rename_sources() {
        let z = b" M src/a.rs\0R  src/new.rs\0src/old.rs\0?? untracked.txt\0";
        assert_eq!(
            porcelain_paths(z),
            vec!["src/a.rs", "src/new.rs", "src/old.rs", "untracked.txt"]
        );
    }

    #[test]
    fn provenance_json_round_trips_and_absent_oids_are_none() {
        let (h, inputs) = parse_provenance(
            r#"{"frontendSrcHash":"abc","inputs":[{"path":"a","oid":"1"},{"path":"b","oid":null}]}"#,
        )
        .unwrap();
        assert_eq!(h, "abc");
        assert_eq!(
            inputs,
            vec![
                ("a".to_string(), Some("1".to_string())),
                ("b".to_string(), None)
            ]
        );
        assert!(parse_provenance("{").is_err());
        // A missing or empty hash is UNKNOWN, never "an empty hash to compare".
        assert_eq!(
            parse_provenance(r#"{"frontendSrcHash":"","inputs":[]}"#)
                .unwrap()
                .0,
            "unknown"
        );
        assert!(parse_provenance(r#"{"frontendSrcHash":"h"}"#).is_err());
    }
}

/// `hide_external_bin_from_tauri_build`'s pure and file-level halves. The
/// env-setting shell around them runs on every build.
#[cfg(test)]
mod sidecar_scope_tests {
    use super::{external_bin_patch, remove_zero_length_sidecar_copies, EXTERNAL_BIN_SIDECARS};

    /// The list this script repairs must be the list tauri-build would copy,
    /// or a sidecar added to `tauri.conf.json` would be missed.
    #[test]
    fn the_sidecar_list_is_tauri_conf_external_bin() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("tauri.conf.json")).unwrap();
        let external_bin: Vec<&str> = conf["bundle"]["externalBin"]
            .as_array()
            .expect("tauri.conf.json bundle.externalBin is an array")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(external_bin, EXTERNAL_BIN_SIDECARS);
        assert_eq!(
            EXTERNAL_BIN_SIDECARS,
            &[
                "binaries/qontinui_profile",
                "binaries/qontinui-pr",
                "binaries/qontinui-pty-holder"
            ]
        );
    }

    #[test]
    fn the_patch_alone_deletes_external_bin() {
        assert_eq!(
            external_bin_patch(None).unwrap(),
            r#"{"bundle":{"externalBin":null}}"#
        );
        assert_eq!(
            external_bin_patch(Some("  ")).unwrap(),
            r#"{"bundle":{"externalBin":null}}"#
        );
    }

    #[test]
    fn the_patch_keeps_every_key_the_tauri_cli_passed() {
        // `tauri dev`/`tauri build` pass their own merge-patch; ours must not
        // drop it, and must override an externalBin the CLI passed too.
        let cli = r#"{"build":{"devUrl":"http://localhost:1420"},"bundle":{"active":false,"externalBin":["binaries/qontinui_profile","binaries/qontinui-pr"]}}"#;
        let patched: serde_json::Value =
            serde_json::from_str(&external_bin_patch(Some(cli)).unwrap()).unwrap();
        assert_eq!(patched["build"]["devUrl"], "http://localhost:1420");
        assert_eq!(patched["bundle"]["active"], false);
        assert_eq!(patched["bundle"]["externalBin"], serde_json::Value::Null);
    }

    #[test]
    fn an_unusable_existing_patch_is_refused_not_overwritten() {
        assert!(external_bin_patch(Some("not json"))
            .unwrap_err()
            .contains("not valid JSON"));
        assert_eq!(
            external_bin_patch(Some("[1,2]")).unwrap_err(),
            "not a JSON object"
        );
        assert_eq!(
            external_bin_patch(Some(r#"{"bundle":7}"#)).unwrap_err(),
            "its `bundle` key is not a JSON object"
        );
    }

    #[test]
    fn a_patch_that_already_deletes_bundle_is_kept_as_it_was() {
        // `"bundle": null` deletes the whole section, externalBin included.
        // Overwriting the null with `{"externalBin":null}` would turn that
        // delete into an edit and bring the rest of `bundle` back.
        let patched: serde_json::Value = serde_json::from_str(
            &external_bin_patch(Some(r#"{"bundle":null,"build":{"devUrl":"x"}}"#)).unwrap(),
        )
        .unwrap();
        assert!(patched.as_object().unwrap().contains_key("bundle"));
        assert_eq!(patched["bundle"], serde_json::Value::Null);
        assert_eq!(patched["build"]["devUrl"], "x");
    }

    /// `scripts/bundle-profile-sidecar.mjs` builds and validates the files the
    /// bundler ships; its list must be this one, or a sidecar would be shipped
    /// that nothing built.
    #[test]
    fn the_bundle_script_builds_every_external_bin_sidecar() {
        let script = include_str!("../scripts/bundle-profile-sidecar.mjs");
        let line = script
            .lines()
            .find(|l| l.trim_start().starts_with("const SIDECAR_BINS"))
            .expect("bundle-profile-sidecar.mjs declares SIDECAR_BINS");
        let quoted: Vec<String> = EXTERNAL_BIN_SIDECARS
            .iter()
            .map(|e| format!("\"{}\"", e.trim_start_matches("binaries/")))
            .collect();
        assert_eq!(
            line.trim(),
            format!("const SIDECAR_BINS = [{}];", quoted.join(", "))
        );
    }

    #[test]
    fn only_zero_length_sidecar_copies_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // The defect's residue: the placeholder copy beside a real sibling.
        std::fs::write(dir.join("qontinui-pr.exe"), b"").unwrap();
        std::fs::write(dir.join("qontinui_profile.exe"), b"MZ\x90\x00real").unwrap();
        // Same names without the platform suffix are not this build's copies.
        std::fs::write(dir.join("qontinui-pr"), b"").unwrap();

        let removed = remove_zero_length_sidecar_copies(dir, ".exe");
        assert_eq!(removed.len(), 1, "{removed:?}");
        assert!(removed[0].ends_with("qontinui-pr.exe"));
        assert!(!dir.join("qontinui-pr.exe").exists());
        assert_eq!(
            std::fs::read(dir.join("qontinui_profile.exe")).unwrap(),
            b"MZ\x90\x00real",
            "a non-empty sidecar is content and must never be touched"
        );
        assert!(dir.join("qontinui-pr").exists());

        // Nothing left to remove: a second pass is a no-op.
        assert!(remove_zero_length_sidecar_copies(dir, ".exe").is_empty());
    }

    #[test]
    fn a_directory_at_a_sidecar_path_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("qontinui-pr")).unwrap();
        assert!(remove_zero_length_sidecar_copies(tmp.path(), "").is_empty());
        assert!(tmp.path().join("qontinui-pr").is_dir());
    }
}

/// The build-profile stamps behind `/health` `buildProfile` (plan
/// `2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it`, Phase 2).
/// Every expected value is a literal: the profile dir cargo would lay out, never
/// a constant re-exported from the code under test.
#[cfg(test)]
mod build_profile_stamp_tests {
    use super::{build_opt_level_stamp, build_profile_dir_stamp, profile_dir_from_out_dir};
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    fn stamp(out_dir: &str) -> String {
        build_profile_dir_stamp(Some(OsStr::new(out_dir)))
    }

    /// cargo's `dev` profile builds into `debug/` — the dir, not the name.
    #[test]
    fn the_dev_profile_stamps_debug() {
        assert_eq!(
            stamp("D:/r/target-agent/debug/build/qontinui-runner-0a1b2c3d/out"),
            "debug"
        );
    }

    #[test]
    fn release_and_release_checked_stamp_their_own_dir() {
        assert_eq!(
            stamp("/r/target/release/build/qontinui-runner-ff00/out"),
            "release"
        );
        assert_eq!(
            stamp("/r/target/release-checked/build/qontinui-runner-ff00/out"),
            "release-checked"
        );
    }

    /// A custom profile name passes through as cargo lays it out.
    #[test]
    fn a_custom_profile_stamps_its_name() {
        assert_eq!(stamp("/r/target/perf-probe/build/pkg-1/out"), "perf-probe");
    }

    /// `--target <triple>` inserts a component ABOVE the profile dir; the
    /// profile dir is still four components up from `out`.
    #[test]
    fn a_target_triple_layout_still_finds_the_profile_dir() {
        let out = "D:/r/target/x86_64-pc-windows-msvc/release-checked/build/qontinui-runner-9/out";
        assert_eq!(stamp(out), "release-checked");
        assert_eq!(
            profile_dir_from_out_dir(Path::new(out)),
            Some(PathBuf::from(
                "D:/r/target/x86_64-pc-windows-msvc/release-checked"
            ))
        );
    }

    /// The shape cargo actually hands a build script on Windows: backslashes,
    /// optionally under a `\\?\` verbatim prefix.
    #[cfg(windows)]
    #[test]
    fn a_windows_backslash_out_dir_stamps_its_profile_dir() {
        assert_eq!(
            stamp(r"D:\r\target-agent\debug\build\qontinui-runner-0a1b\out"),
            "debug"
        );
        assert_eq!(
            stamp(r"\\?\D:\r\target-agent\release-checked\build\qontinui-runner-0a1b\out"),
            "release-checked"
        );
        assert_eq!(stamp(r"D:\r\target\debug\build\pkg-1\not-out"), "unknown");
    }

    /// Anything that is not cargo's layout is UNKNOWN — never a guessed
    /// `debug`, and never some unrelated ancestor's name.
    #[test]
    fn a_malformed_out_dir_stamps_unknown() {
        assert_eq!(stamp("/r/target/debug/build/pkg-1/not-out"), "unknown");
        assert_eq!(stamp("/r/target/debug/elsewhere/pkg-1/out"), "unknown");
        assert_eq!(stamp("pkg-1/out"), "unknown");
        assert_eq!(stamp(""), "unknown");
        assert_eq!(build_profile_dir_stamp(None), "unknown");
    }

    #[test]
    fn the_opt_level_passes_through_or_is_unknown() {
        assert_eq!(build_opt_level_stamp(Some("0")), "0");
        assert_eq!(build_opt_level_stamp(Some("2")), "2");
        assert_eq!(build_opt_level_stamp(Some("s")), "s");
        assert_eq!(build_opt_level_stamp(Some("  ")), "unknown");
        assert_eq!(build_opt_level_stamp(None), "unknown");
    }
}

/// The `/STACK` reserve is stated in four places: `main` above (the backstop
/// that holds whatever cargo's CWD), `.cargo/config.toml` (which wins when it
/// is read), and the two `scripts/dev-tokio-console.{ps1,sh}` twins (which
/// re-state the config's rustflags because their `CARGO_ENCODED_RUSTFLAGS`
/// replaces them). A value
/// changed in one place only would leave the exe's reserve depending on which
/// build path produced it.
#[cfg(test)]
mod stack_reserve_tests {
    use super::MAIN_THREAD_STACK_RESERVE;

    /// Every `/STACK:<n>` value in `text`, in order.
    fn stack_values(text: &str) -> Vec<u64> {
        text.split("/STACK:")
            .skip(1)
            .enumerate()
            .map(|(n, rest)| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits
                    .parse()
                    .unwrap_or_else(|_| panic!("`/STACK:` occurrence {n} has no number"))
            })
            .collect()
    }

    fn assert_matches_build_script(name: &str, text: &str) {
        let values = stack_values(text);
        assert!(!values.is_empty(), "{name} states no `/STACK:` value");
        for v in values {
            assert_eq!(
                v, MAIN_THREAD_STACK_RESERVE,
                "{name} says /STACK:{v} but build.rs links /STACK:{MAIN_THREAD_STACK_RESERVE}"
            );
        }
    }

    #[test]
    fn cargo_config_stack_equals_the_build_script_backstop() {
        assert_matches_build_script(".cargo/config.toml", include_str!(".cargo/config.toml"));
    }

    #[test]
    fn tokio_console_ps1_script_stack_equals_the_build_script_backstop() {
        assert_matches_build_script(
            "scripts/dev-tokio-console.ps1",
            include_str!("../scripts/dev-tokio-console.ps1"),
        );
    }

    #[test]
    fn tokio_console_bash_script_stack_equals_the_build_script_backstop() {
        assert_matches_build_script(
            "scripts/dev-tokio-console.sh",
            include_str!("../scripts/dev-tokio-console.sh"),
        );
    }

    #[test]
    fn stack_values_reads_every_occurrence() {
        assert_eq!(stack_values("a /STACK:1 b /STACK:22 /Brepro"), vec![1, 22]);
        assert!(stack_values("no reserve here").is_empty());
    }
}

/// Set `cfg(coord_egress_sibling)` when a sibling `qontinui-coord` checkout —
/// beside this repo in the workspace, or beside it in an agent worktree —
/// declares `EGRESS_DOMAINS` in `crates/coord/src/fleet_policy.rs` (plan
/// 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7). Without it the
/// runner's `egress::tests::vendored_domains_match_coord` is `#[ignore]`d with
/// an UNKNOWN reason rather than passing vacuously.
///
/// Only files that exist are watched (`rerun-if-changed` on a missing path
/// would rerun this script on every build), so a sibling that appears later is
/// noticed on the next build-script rerun.
fn probe_coord_egress_sibling() {
    println!("cargo::rustc-check-cfg=cfg(coord_egress_sibling)");
    let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let rel = std::path::Path::new("qontinui-coord/crates/coord/src/fleet_policy.rs");
    for dir in std::path::Path::new(&manifest).ancestors().skip(2).take(3) {
        let candidate = dir.join(rel);
        let Ok(src) = std::fs::read_to_string(&candidate) else {
            continue;
        };
        println!("cargo:rerun-if-changed={}", candidate.display());
        if src.contains("const EGRESS_DOMAINS") {
            println!("cargo:rustc-cfg=coord_egress_sibling");
            return;
        }
    }
}

/// The embedding-build refusal (plan
/// 2026-10-05-supervisor-first-start-embeds-placeholder-frontend). The fresh
/// checkout — no `dist/` at all — and a tree where an earlier `cargo check`
/// left the stub behind are the two cases that shipped a placeholder UI.
#[cfg(test)]
mod embedded_frontend_tests {
    use super::{
        embedded_frontend_verdict, unbuilt_embedded_frontend_reason, EmbedVerdict,
        DIST_PLACEHOLDER, DIST_PLACEHOLDER_MARKER,
    };

    /// Fresh checkout: no `dist/index.html`. Must refuse.
    #[test]
    fn an_absent_frontend_is_refused() {
        let reason = unbuilt_embedded_frontend_reason(None).expect("absent dist must refuse");
        assert!(reason.contains("ABSENT"), "{reason}");
    }

    /// The exact bytes the placeholder writer emits must be recognised, or a
    /// tree that ran `cargo check` first embeds the stub — the 2026-10-05 shape.
    #[test]
    fn the_stub_this_script_writes_is_refused() {
        let reason = unbuilt_embedded_frontend_reason(Some(DIST_PLACEHOLDER))
            .expect("the dev placeholder must refuse");
        assert!(reason.contains("PLACEHOLDER"), "{reason}");
    }

    /// The stub as already written into existing trees (the 370-byte file
    /// measured on dell-2020), spelled out literally so a change to the
    /// constants or the marker cannot make this test agree with itself.
    #[test]
    fn the_stub_already_on_disk_is_refused() {
        let older = "<!doctype html>\n<title>qontinui-runner dev placeholder</title>\n<!-- Auto-generated by src-tauri/build.rs on a worktree with no built dist/.\n     This is a DEV-ONLY stub so `cargo check` can run before `pnpm run build`.\n     A real build (`pnpm run build`) overwrites it with the actual bundle. -->\n<p>qontinui-runner frontend not built yet — run `pnpm run build`.</p>\n";
        assert!(unbuilt_embedded_frontend_reason(Some(older)).is_some());
        assert!(DIST_PLACEHOLDER.contains(DIST_PLACEHOLDER_MARKER));
    }

    #[test]
    fn an_empty_index_is_refused() {
        assert!(unbuilt_embedded_frontend_reason(Some("")).is_some());
        assert!(unbuilt_embedded_frontend_reason(Some(" \n")).is_some());
    }

    /// A real Vite bundle passes untouched.
    #[test]
    fn a_built_frontend_is_embedded() {
        let vite = "<!doctype html>\n<html lang=\"en\"><head><meta name=\"build-id\" content=\"b58a81dce-1\"><script type=\"module\" crossorigin src=\"/assets/index-AbC123.js\"></script></head><body><div id=\"root\"></div></body></html>\n";
        assert_eq!(unbuilt_embedded_frontend_reason(Some(vite)), None);
    }

    fn not_found() -> std::io::Result<String> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }

    /// The escape hatch: only exactly `1` opens it, and it writes the
    /// placeholder only when there is no file at all.
    #[test]
    fn the_escape_hatch_is_exactly_one() {
        assert_eq!(
            embedded_frontend_verdict(&not_found(), Some("1")),
            EmbedVerdict::Allow {
                reason: unbuilt_embedded_frontend_reason(None).unwrap().to_string(),
                write_placeholder: true,
            }
        );
        let stub = Ok(DIST_PLACEHOLDER.to_string());
        assert!(matches!(
            embedded_frontend_verdict(&stub, Some("1")),
            EmbedVerdict::Allow {
                write_placeholder: false,
                ..
            }
        ));
        for other in [None, Some("0"), Some("true"), Some(" 1"), Some("")] {
            assert!(
                matches!(
                    embedded_frontend_verdict(&stub, other),
                    EmbedVerdict::Refuse(_)
                ),
                "{other:?} must not open the escape hatch"
            );
            assert!(matches!(
                embedded_frontend_verdict(&not_found(), other),
                EmbedVerdict::Refuse(_)
            ));
        }
    }

    /// Present but unreadable: refused, naming the read error rather than
    /// calling the file absent, and never overwritten by the placeholder.
    #[test]
    fn an_unreadable_index_is_refused_with_its_error() {
        let unreadable = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied for the test",
        ));
        match embedded_frontend_verdict(&unreadable, None) {
            EmbedVerdict::Refuse(reason) => {
                assert!(reason.contains("denied for the test"), "{reason}");
                assert!(!reason.contains("ABSENT"), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(matches!(
            embedded_frontend_verdict(&unreadable, Some("1")),
            EmbedVerdict::Allow {
                write_placeholder: false,
                ..
            }
        ));
    }

    /// A real bundle embeds whatever the escape hatch says.
    #[test]
    fn a_built_frontend_embeds_regardless_of_the_escape_hatch() {
        let vite = Ok("<!doctype html><div id=\"root\"></div>".to_string());
        assert_eq!(embedded_frontend_verdict(&vite, None), EmbedVerdict::Embed);
        assert_eq!(
            embedded_frontend_verdict(&vite, Some("1")),
            EmbedVerdict::Embed
        );
    }
}

#[cfg(test)]
mod build_script_git_tests {
    use super::build_script_git;
    use std::ffi::OsStr;

    /// Every name on the CRATE's list is removed on the build script's git
    /// (`get_envs` reports a removal as `None`), so a cargo build started from
    /// inside a git hook stamps this checkout's sha, not the hook repo's.
    /// Compared against `crate::git_posture` rather than build.rs's own
    /// included copy, so a build.rs list that drops a crate name fails here (a
    /// shrunken crate list fails `repo_local_git_env_covers_gits_own_list`).
    #[test]
    fn build_script_git_removes_every_repo_local_git_env_name() {
        let cmd = build_script_git();
        assert_eq!(cmd.get_program(), "git");
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        let list = crate::git_posture::REPO_LOCAL_GIT_ENV;
        assert!(
            list.contains(&"GIT_DIR"),
            "the crate list lost GIT_DIR: {list:?}"
        );
        for var in list {
            assert!(
                envs.iter()
                    .any(|(k, v)| *k == OsStr::new(var) && v.is_none()),
                "{var} must be removed on build_script_git so an inherited value never \
                 reaches the build script's git; envs: {envs:?}"
            );
        }
    }
}

#[cfg(test)]
mod runner_error_fixes_tests {
    use super::*;

    fn table(files: &[(&str, &str)]) -> Result<String, String> {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        runner_error_fixes(dir.path())
    }

    const NAME: &str = "8cde81e045eae6b2-498fa38c";

    #[test]
    fn every_file_but_the_readme_is_a_row() {
        let two = [
            ("README", "words"),
            ("d0eed7943de34f32-8a2ac33b", "src-tauri/src/b.rs"),
            (NAME, "src-tauri/src/a.rs\n"),
        ];
        assert_eq!(
            table(&two).unwrap(),
            "&[\n    Mark { name: \"8cde81e045eae6b2-498fa38c\", file: \"src-tauri/src/a.rs\" },\n    \
             Mark { name: \"d0eed7943de34f32-8a2ac33b\", file: \"src-tauri/src/b.rs\" },\n]\n"
        );
        assert_eq!(table(&[("README", "words")]).unwrap(), "&[\n]\n");
    }

    #[test]
    fn a_file_that_is_no_mark_is_refused() {
        for name in [
            "8cde81e045eae6b2",
            "8cde81e045eae6b2-498fa38",
            "8cde81e045eae6b-498fa38c1",
            "8CDE81E045EAE6B2-498fa38c",
            "8cde81e045eae6b2-498fa38c.txt",
        ] {
            assert!(table(&[(name, "a.rs")]).is_err(), "{name}");
        }
        for text in ["", "\n", "a.rs\nb.rs", "it is fixed"] {
            assert!(table(&[(NAME, text)]).is_err(), "{text:?}");
        }
    }
}
