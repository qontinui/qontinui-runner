//! One coord bearer per bound tenant, staged by the ONE credential door the
//! fleet has: qontinui-claude-config's `scripts/lib/coord-tenant-credential.sh`
//! (`ctc_bindings_over`, `ctc_stage_for_tenant`).
//!
//! **Not a re-implementation** (plan Phase 40, Vet 2026-12-14 item 4,
//! Resolved — robustness): a Rust copy of the stage cascade would fork the one
//! door. This module runs that library through a small embedded bash shim
//! ([`SHIM`]) and reads what it staged.
//!
//! Three rules the shim and its reader keep:
//!
//! - **`CTC_NO_ANON_MINT=1`, always.** The lease and C3 doors both refuse the
//!   anonymous `POST /agents/credential` bootstrap token, so the anonymous rung
//!   is never asked, and a token whose source still reads `mint` or
//!   `mint(cached)` is refused here as no credential.
//! - **The bearer is read once, from the 0600 `bearer.hdr` the library wrote,
//!   and that file is deleted at once.** It lives in a 0700 directory this
//!   process created ([`PrivateDir`]), removed on drop. It is never logged:
//!   [`Bearer`]'s `Debug` prints the tenant only, and it has no `Serialize`.
//! - **The bindings are read over the device's own static token**
//!   (`$COORD_DEVICE_JWT`, else `~/.qontinui/coord-device-jwt`) through
//!   `ctc_bindings_over`, because `ctc_bindings`' tenant-less read IS the
//!   anonymous mint. No static token, or an unreadable list, is UNKNOWN: the
//!   caller names its tenants (`--tenant`) or acts under none.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The shim. `$1` the mode (`bindings` | `stage`), `$2` the library path,
/// `$3` the tenant for `stage`. `$CTC_TMP` and `$CTC_COORD_URL` come from the
/// environment this process sets. It prints `key=value` lines only, every
/// served value passed through `ctc_sanitize`, and never a token.
pub const SHIM: &str = r#"set -u
mode="${1:-}"; lib="${2:-}"
[ -r "$lib" ] || { printf 'error=library %s is not readable\n' "$lib"; exit 0; }
# shellcheck source=/dev/null
. "$lib" || { printf 'error=library %s did not load\n' "$lib"; exit 0; }
export CTC_NO_ANON_MINT=1
case "$mode" in
  bindings)
    tok="$(printf '%s' "${COORD_DEVICE_JWT:-}" | tr -d '[:space:]')"
    if [ -z "$tok" ] && [ -r "${HOME:-}/.qontinui/coord-device-jwt" ]; then
      tok="$(tr -d '[:space:]' < "$HOME/.qontinui/coord-device-jwt")"
    fi
    if [ -z "$tok" ]; then
      printf 'note=no static device token ($COORD_DEVICE_JWT, ~/.qontinui/coord-device-jwt) to read the bindings over\n'
      exit 0
    fi
    ( umask 077; printf 'Authorization: Bearer %s\n' "$tok" > "$CTC_TMP/static.hdr" )
    unset tok
    ctc_bindings_over "$CTC_TMP/static.hdr"
    rm -f "$CTC_TMP/static.hdr"
    printf 'bindings=%s\n' "${CTC_BINDINGS:-}"
    printf 'count=%s\n' "${CTC_BINDINGS_COUNT:-}"
    printf 'multi=%s\n' "${CTC_BINDINGS_MULTI:-}"
    printf 'note=%s\n' "$(ctc_sanitize "${CTC_BINDINGS_NOTE:-}")"
    ;;
  stage)
    src="$(ctc_stage_for_tenant "${3:-}")"
    printf 'source=%s\n' "$(ctc_sanitize "$src")"
    ;;
  *) printf 'error=unknown mode %s\n' "$mode" ;;
esac
"#;

/// The shim's whole run, every rung included, is bounded by this.
const SHIM_BUDGET: Duration = Duration::from_secs(150);

/// A coord bearer for one tenant. Never printed: `Debug` shows the tenant.
pub struct Bearer {
    tenant: String,
    token: String,
    /// The library's source word (`env`, `file`, `runner`, `binding`, ...).
    source: String,
}

impl Bearer {
    pub(crate) fn new(tenant: impl Into<String>, token: impl Into<String>) -> Bearer {
        Bearer {
            tenant: tenant.into(),
            token: token.into(),
            source: String::new(),
        }
    }

    pub(crate) fn with_source(mut self, source: impl Into<String>) -> Bearer {
        self.source = source.into();
        self
    }

    /// Where the library staged it from. A `runner*` token answering 401 is
    /// the one the library contract says to drop and re-stage
    /// (`ctc_drop_runner_token`); this crate reports it instead.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// The `Authorization` header value.
    pub(crate) fn header_value(&self) -> String {
        format!("Bearer {}", self.token)
    }
}

impl fmt::Debug for Bearer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Bearer {{ tenant: {}, source: {}, token: <redacted> }}",
            self.tenant, self.source
        )
    }
}

/// What staging produced: a bearer per tenant that staged, and every tenant
/// that did not, with why. A tenant in `unstaged` is UNKNOWN to every read.
#[derive(Debug, Default)]
pub struct Staged {
    pub bearers: Vec<Bearer>,
    pub unstaged: Vec<(String, String)>,
    /// Where the tenant list came from: `--tenant`, or the bindings read.
    pub tenants_from: String,
    /// The library's `CTC_BINDINGS_COUNT` (dropped, non-uuid entries
    /// included) when the list came from the bindings read; `None` is UNKNOWN.
    pub bindings_count: Option<u64>,
    /// The library's `CTC_BINDINGS_MULTI`; `None` is UNKNOWN.
    pub bindings_multi: Option<bool>,
}

/// One bindings read: the uuid list, and the library's own count and
/// multiplicity (which count entries the list dropped).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bindings {
    pub list: Vec<String>,
    pub count: Option<u64>,
    pub multi: Option<bool>,
}

/// The shim's `bindings` output. An empty list is an error (UNKNOWN); an
/// empty or unparseable count or multi is `None`.
pub fn parse_bindings(out: &str) -> Result<Bindings, String> {
    let list: Vec<String> = field(out, "bindings")
        .unwrap_or("")
        .split_whitespace()
        .filter(|t| is_uuid(t))
        .map(str::to_string)
        .collect();
    if list.is_empty() {
        let note = field(out, "note").unwrap_or("").trim();
        return Err(format!(
            "the device's tenant bindings are UNKNOWN{}",
            if note.is_empty() {
                String::new()
            } else {
                format!(" ({note})")
            }
        ));
    }
    Ok(Bindings {
        list,
        count: field(out, "count").and_then(|c| c.trim().parse().ok()),
        multi: match field(out, "multi").map(str::trim) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        },
    })
}

/// A 0700 directory under the system temp dir, removed on drop.
pub struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    pub fn new() -> Result<PrivateDir, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "qontinui-lifecycle-ctc-{}-{nanos}",
            std::process::id()
        ));
        // `mut` is used only by the unix-only mode below.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(&path)
            .map_err(|e| format!("private dir {}: {e}", path.display()))?;
        Ok(PrivateDir { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The credential library, driven through [`SHIM`].
pub struct CtcShim {
    pub lib: PathBuf,
    pub coord_base: String,
}

/// Parse the shim's `key=value` lines.
fn field<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    out.lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

/// A tenant id is a UUID; anything else is refused before it reaches a shell
/// argument or a path.
pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

impl CtcShim {
    fn run(&self, dir: &PrivateDir, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new("bash");
        // Its own process group, so a timeout kills the library's curl
        // children with it rather than orphaning them.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .arg("-c")
            .arg(SHIM)
            .arg("ctc-shim")
            .args(args)
            .env("CTC_TMP", dir.path())
            .env("CTC_COORD_URL", &self.coord_base)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("bash could not start: {e}"))?;
        let deadline = Instant::now() + SHIM_BUDGET;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() >= deadline => {
                    #[cfg(unix)]
                    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
                        // SAFETY: kill(2) on our own child's process group.
                        unsafe {
                            libc::kill(-pgid, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "the credential shim ran past {}s and was killed",
                        SHIM_BUDGET.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(format!("waiting on the credential shim: {e}")),
            }
        }
        let mut out = String::new();
        if let Some(mut s) = child.stdout.take() {
            s.read_to_string(&mut out)
                .map_err(|e| format!("the credential shim's output: {e}"))?;
        }
        if let Some(e) = field(&out, "error") {
            return Err(e.to_string());
        }
        Ok(out)
    }

    /// The tenants this device is bound to, read over its static token.
    pub fn bindings(&self, dir: &PrivateDir) -> Result<Bindings, String> {
        let out = self.run(dir, &["bindings", &self.lib.to_string_lossy()])?;
        parse_bindings(&out)
    }

    /// Stage `tenant`'s bearer and read it once. A `mint*` or `rejected(..)`
    /// source is no credential.
    pub fn stage(&self, dir: &PrivateDir, tenant: &str) -> Result<Bearer, String> {
        if !is_uuid(tenant) {
            return Err(format!("tenant {tenant:?} is not a uuid"));
        }
        let hdr = dir.path().join("bearer.hdr");
        let _ = std::fs::remove_file(&hdr);
        let out = self.run(dir, &["stage", &self.lib.to_string_lossy(), tenant])?;
        let source = field(&out, "source").unwrap_or("").trim().to_string();
        let read = read_bearer_file(&hdr);
        let _ = std::fs::remove_file(&hdr);
        if source.starts_with("rejected") || source.is_empty() {
            return Err(format!("no credential for tenant {tenant}: {source}"));
        }
        if source.starts_with("mint") {
            return Err(format!(
                "tenant {tenant}'s only credential is the anonymous mint ({source}); the lease and C3 doors refuse it"
            ));
        }
        let token = read?;
        Ok(Bearer::new(tenant, token).with_source(source))
    }
}

/// The token out of an `Authorization: Bearer <t>` header file.
fn read_bearer_file(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("the staged bearer {} is unreadable: {e}", path.display()))?;
    let token = text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("Authorization: Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.contains(char::is_whitespace))
        .ok_or_else(|| "the staged bearer file is not an Authorization header".to_string())?;
    Ok(token.to_string())
}

/// Stage a bearer for each tenant: `explicit` when given, else every binding.
pub fn stage_all(shim: &CtcShim, explicit: &[String]) -> Result<Staged, String> {
    let dir = PrivateDir::new()?;
    let (tenants, from, count, multi) = if explicit.is_empty() {
        let b = shim.bindings(&dir)?;
        (b.list, "bindings".to_string(), b.count, b.multi)
    } else {
        if let Some(bad) = explicit.iter().find(|t| !is_uuid(t)) {
            return Err(format!("--tenant {bad:?} is not a uuid"));
        }
        (explicit.to_vec(), "--tenant".to_string(), None, None)
    };
    let mut staged = Staged {
        tenants_from: from,
        bindings_count: count,
        bindings_multi: multi,
        ..Staged::default()
    };
    for t in tenants {
        match shim.stage(&dir, &t) {
            Ok(b) => staged.bearers.push(b),
            Err(why) => staged.unstaged.push((t, why)),
        }
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T1: &str = "c231d9da-0ca8-4fe4-bd81-0e3d6c20339a";

    #[test]
    fn a_bearer_never_prints_its_token() {
        let b = Bearer::new(T1, "eyJsecret").with_source("file");
        let shown = format!("{b:?}");
        assert!(!shown.contains("eyJsecret"), "{shown}");
        assert!(shown.contains(T1));
        assert_eq!(b.header_value(), "Bearer eyJsecret");
    }

    #[test]
    fn uuids_are_checked_before_any_shell_sees_them() {
        assert!(is_uuid(T1));
        for bad in [
            "",
            "x",
            "c231d9da-0ca8-4fe4-bd81-0e3d6c20339",
            "c231d9da;rm -rf /-0e3d6c20339a",
        ] {
            assert!(!is_uuid(bad), "{bad}");
        }
    }

    #[test]
    fn the_header_file_yields_only_a_bearer() {
        let d = PrivateDir::new().unwrap();
        let p = d.path().join("h");
        std::fs::write(&p, "Authorization: Bearer abc.def\n").unwrap();
        assert_eq!(read_bearer_file(&p).unwrap(), "abc.def");
        std::fs::write(&p, "X-Other: abc\n").unwrap();
        assert!(read_bearer_file(&p).is_err());
        std::fs::write(&p, "Authorization: Bearer \n").unwrap();
        assert!(read_bearer_file(&p).is_err());
    }

    /// A stub of the ccfg library: the shim's real bash runs against it.
    #[cfg(unix)]
    fn stub_lib(dir: &Path, source: &str, bindings: &str) -> PathBuf {
        stub_lib_counted(dir, source, bindings, "", "0")
    }

    /// [`stub_lib`], whose bindings read also sets the library's
    /// `CTC_BINDINGS_COUNT` and `CTC_BINDINGS_MULTI`.
    #[cfg(unix)]
    fn stub_lib_counted(
        dir: &Path,
        source: &str,
        bindings: &str,
        count: &str,
        multi: &str,
    ) -> PathBuf {
        let lib = dir.join("stub-ctc.sh");
        std::fs::write(
            &lib,
            format!(
                r#"ctc_sanitize() {{ printf '%s' "$*"; }}
ctc_bindings_over() {{ [ -s "$1" ] && {{ CTC_BINDINGS='{bindings}'; CTC_BINDINGS_COUNT='{count}'; CTC_BINDINGS_MULTI='{multi}'; }}; CTC_BINDINGS_NOTE='stub note'; }}
ctc_stage_for_tenant() {{
  [ "${{CTC_NO_ANON_MINT:-}}" = 1 ] || {{ printf 'rejected(anon flag missing)'; return 0; }}
  ( umask 077; printf 'Authorization: Bearer tok-%s\n' "$1" > "$CTC_TMP/bearer.hdr" )
  printf '{source}'
}}
"#
            ),
        )
        .unwrap();
        lib
    }

    #[cfg(unix)]
    #[test]
    fn the_shim_stages_with_the_anonymous_mint_off_and_deletes_the_file() {
        let d = PrivateDir::new().unwrap();
        let lib = stub_lib(d.path(), "binding", "");
        let shim = CtcShim {
            lib,
            coord_base: "https://coord.example".into(),
        };
        let dir = PrivateDir::new().unwrap();
        let b = shim.stage(&dir, T1).unwrap();
        assert_eq!(b.tenant(), T1);
        assert_eq!(b.source(), "binding");
        assert_eq!(b.header_value(), format!("Bearer tok-{T1}"));
        assert!(
            !dir.path().join("bearer.hdr").exists(),
            "read once, then deleted"
        );
        // The directory is private.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_mint_source_is_no_credential() {
        let d = PrivateDir::new().unwrap();
        for src in ["mint", "mint(cached)"] {
            let shim = CtcShim {
                lib: stub_lib(d.path(), src, ""),
                coord_base: "https://coord.example".into(),
            };
            let dir = PrivateDir::new().unwrap();
            let e = shim.stage(&dir, T1).unwrap_err();
            assert!(e.contains("anonymous mint"), "{e}");
            assert!(!dir.path().join("bearer.hdr").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn bindings_need_a_static_token_and_unreadable_is_unknown() {
        let d = PrivateDir::new().unwrap();
        let shim = CtcShim {
            lib: stub_lib(d.path(), "binding", T1),
            coord_base: "https://coord.example".into(),
        };
        // No static token at all: the list is UNKNOWN, never empty-and-fine.
        let dir = PrivateDir::new().unwrap();
        let out = Command::new("bash")
            .arg("-c")
            .arg(SHIM)
            .arg("x")
            .arg("bindings")
            .arg(&shim.lib)
            .env("CTC_TMP", dir.path())
            .env("COORD_DEVICE_JWT", "")
            .env("HOME", dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("no static device token"), "{text}");
        // With one, the stub's list is read and the static header removed.
        let out = Command::new("bash")
            .arg("-c")
            .arg(SHIM)
            .arg("x")
            .arg("bindings")
            .arg(&shim.lib)
            .env("CTC_TMP", dir.path())
            .env("COORD_DEVICE_JWT", "static.tok")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(field(&text, "bindings"), Some(T1));
        assert!(!dir.path().join("static.hdr").exists());
    }

    /// The library's own count and multiplicity ride the shim: one uuid beside
    /// one dropped (non-uuid) entry is COUNT=2, MULTI=1, never "single".
    #[cfg(unix)]
    #[test]
    fn the_shim_carries_the_librarys_count_and_multi() {
        let d = PrivateDir::new().unwrap();
        let read = |count: &str, multi: &str| {
            let lib = stub_lib_counted(d.path(), "binding", T1, count, multi);
            let dir = PrivateDir::new().unwrap();
            let out = Command::new("bash")
                .arg("-c")
                .arg(SHIM)
                .arg("x")
                .arg("bindings")
                .arg(&lib)
                .env("CTC_TMP", dir.path())
                .env("COORD_DEVICE_JWT", "static.tok")
                .output()
                .unwrap();
            parse_bindings(&String::from_utf8_lossy(&out.stdout)).unwrap()
        };
        let b = read("2", "1");
        assert_eq!(b.list, vec![T1.to_string()]);
        assert_eq!(b.count, Some(2));
        assert_eq!(b.multi, Some(true));
        let staged = Staged {
            bearers: vec![Bearer::new(T1, "x")],
            tenants_from: "bindings".into(),
            bindings_count: b.count,
            bindings_multi: b.multi,
            ..Staged::default()
        };
        assert!(!crate::verdict::drain::proven_single_tenant(&staged));
        let b = read("1", "0");
        assert_eq!((b.count, b.multi), (Some(1), Some(false)));
    }

    #[test]
    fn bindings_parse_the_count_and_multi_and_unknown_stays_none() {
        let b = parse_bindings(&format!("bindings={T1} junk\ncount=2\nmulti=1\n")).unwrap();
        assert_eq!(b.list, vec![T1.to_string()]);
        assert_eq!((b.count, b.multi), (Some(2), Some(true)));
        let b = parse_bindings(&format!("bindings={T1}\ncount=\nmulti=x\n")).unwrap();
        assert_eq!((b.count, b.multi), (None, None));
        let b = parse_bindings(&format!("bindings={T1}\n")).unwrap();
        assert_eq!((b.count, b.multi), (None, None));
        assert!(parse_bindings("bindings=\nnote=none\n").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_library_is_an_error_not_an_empty_list() {
        let shim = CtcShim {
            lib: PathBuf::from("/nonexistent/ctc.sh"),
            coord_base: "https://coord.example".into(),
        };
        let dir = PrivateDir::new().unwrap();
        let e = shim.bindings(&dir).unwrap_err();
        assert!(e.contains("not readable"), "{e}");
        let e = shim
            .stage(&dir, T1)
            .expect_err("an unreadable library stages nothing");
        assert!(e.contains("not readable"), "{e}");
    }
}
