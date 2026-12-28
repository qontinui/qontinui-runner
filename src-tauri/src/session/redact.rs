//! Shared secret-redaction sweep for outbound session content.
//!
//! One redactor, one test surface (plan
//! `2026-07-09-runner-session-history-cloud-sync` §3.3): both the live PTY
//! pipe ([`super::output_pipe`]) and the transcript-chunk emitter
//! ([`super::transcript_emitter`]) run this sweep before any byte leaves the
//! machine. Extracted from `output_pipe.rs` so there is exactly one regex to
//! audit — do not duplicate it.
//!
//! **Defense in depth, NOT a security boundary** (plan §D11): a determined
//! leak (multi-line secrets other than PEM private keys, base64 blobs that
//! are not key-body-shaped, custom formats) still gets through. PEM private
//! keys are swept as blocks and as bare body lines; their stated gaps are on
//! [`pem_body_line_spans`]. The operator opts a session into sharing; redaction is a
//! courtesy backstop, documented as such in the settings UI copy.

use once_cell::sync::Lazy;
use regex::Regex;

/// Secret-redaction regex (plan §D11). Masks `key = value` / `key: value`
/// fragments whose key looks like a credential, including the JSON-quoted
/// form (`"password": "hunter2"`) that transcript-shaped JSONL carries.
/// Case-insensitive. The value (everything up to the next whitespace or
/// quote) is replaced with a fixed mask. Compiled once.
///
/// This is intentionally narrow + fast — it's a courtesy backstop, not a
/// DLP engine.
static SECRET_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?i)(api[_-]?key|password|token|secret)(["']?\s*[=:]\s*["']?)([^\s"']+)"#)
        .expect("secret redaction regex is a valid literal")
});

/// Loopback-credential sweep: the runner's own credential headers
/// (`X-Coord-…` / `X-Qontinui-…` `-Key`, `-Token`, `-Proof` and `-Secret`,
/// `X-UI-Bridge-Auth` and `-Tab-Key`, `X-Device-Machine-Key`) and
/// `COORD_PROXY_KEY` / `QONTINUI_…` credential environment variables, most of
/// which [`SECRET_RE`] has no word for or misses behind an escaped quote.
/// Covers header lines, `NAME=value`, JSON at any escape depth, quoted call
/// arguments, indexed assignment, a one-element array, and a
/// `${VAR:-default}` reference's default. An unquoted value must be on the
/// name's own line, so an empty credential does not take an unquoted name on
/// the next line for its value.
///
/// The name has no leading `\b`: raw transcript JSONL spells a line break as
/// `\` + `n`, and that `n` is a word character sitting right before the name.
///
/// The minimum-length bound keeps short or bracketed placeholders unmasked; a
/// longer word after the separator, or the next name in a quoted list, is
/// masked, which is the safe direction. Known gaps, among others: a bare value
/// with no name beside it, a `{"name": …, "value": …}` pair, whitespace-only
/// (table) separation, a value wrapped in a call (`Some("…")`) or backticks, the
/// rest of a value after punctuation outside the value class, a
/// colour code between name and value, and a value cut from its name by a PTY
/// read boundary.
static PROXY_HEADER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r#"(?i)(x-(?:coord|qontinui)-[a-z0-9-]*(?:key|token|proof|secret)"#,
        r#"|x-ui-bridge-(?:auth|tab-key)|x-device-machine-key|coord_proxy_key"#,
        r#"|qontinui_[a-z0-9_]*(?:key|token|secret|password|nonce(?:_[a-z0-9_]+)?))"#,
        r#"((?:(?:\\*["'])?\]?\s*(?:=>|[:=])(?:\s*\[?\s*\$?\\*["']|[ \t]*\[?)|\\*["']\s*,\s*\\*["'])(?:\$\{[a-z0-9_]+:-)?)"#,
        r#"([A-Za-z0-9._~+/=-]{8,})"#,
    ))
    .expect("proxy header redaction regex is a valid literal")
});

/// Bearer-token sweep: masks the token following a `Bearer` scheme keyword
/// (`Authorization: Bearer eyJhbGci…`). The minimum-length bound keeps prose
/// like "the bearer of" unmasked.
static BEARER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(bearer)(\s+)([A-Za-z0-9\-._~+/=]{8,})")
        .expect("bearer redaction regex is a valid literal")
});

/// JWT sweep: three dot-separated base64url segments whose first starts with
/// `eyJ` (the base64 of `{"`), wherever they appear — not only after a
/// `Bearer` keyword (plan
/// `2026-10-14-permission-prompts-are-never-recorded-so-guard-rules-grow-on-anecdote`
/// D6). The signature segment may be empty (an unsigned `alg: none` token).
static JWT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*")
        .expect("jwt redaction regex is a valid literal")
});

/// URL-userinfo sweep: `scheme://user:pass@host` (or `scheme://token@host`)
/// becomes `scheme://***@host` (same plan, D6). Greedy to the LAST `@` in the
/// authority, so a userinfo that itself holds an `@` (the Azure Database for
/// PostgreSQL `user@server:password@host` shape) is masked whole. The
/// authority ends at the first `/`, `?`, `#`, whitespace, `"`, `<`, `>`, `\`
/// or `` ` `` — characters that delimit a URL in JSON, HTML and shell text —
/// so an `@` in a path, a query, or a later field of compact JSON is not
/// userinfo. Other RFC 3986-illegal characters (`{` `}` `|` `^` `[` `]`) are
/// deliberately NOT excluded: a password may contain them unescaped.
static URL_USERINFO_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\b([A-Za-z][A-Za-z0-9+.\-]*://)[^/?#\s"<>\\`]*@"#)
        .expect("url-userinfo redaction regex is a valid literal")
});

/// BEGIN armour of a private key: PKCS#1 (`RSA`), SEC1 (`EC`), PKCS#8 (bare
/// and `ENCRYPTED`), OpenSSH, and PGP (`PRIVATE KEY BLOCK`) labels.
static PEM_BEGIN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")
        .expect("pem begin regex is a valid literal")
});

/// END armour matching [`PEM_BEGIN_RE`].
static PEM_END_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")
        .expect("pem end regex is a valid literal")
});

/// How far past a BEGIN armour an END armour may sit and still close the same
/// block in [`armoured_block_spans`]. An RSA-8192 PKCS#8 key is under 7 KB of
/// base64; 16 KiB leaves room for JSON escaping.
const PEM_ARMOURED_MAX: usize = 16 * 1024;

/// A private-key block whose END armour is NOT in the slice: the BEGIN
/// armour, then (each a WHOLE line, each ended by a line break) the RFC 1421
/// header lines of an old OpenSSL-encrypted key or a PGP block — only directly
/// after BEGIN, and only the named headers — an optional blank line, and the
/// base64 body lines (at most 76 wide); then either the END armour or a final
/// base64 fragment the slice ends on (a block cut by a batch boundary).
///
/// Lines may be separated by RAW line breaks (PTY output) or by the
/// JSON-ESCAPED `\n` / `\r` a transcript `.jsonl` line carries, escaped any
/// number of times (`\\n` when the key sat inside a JSON string inside a JSON
/// string), and may be indented. Matching whole lines is what stops the mask
/// at the first line that is not key material — `head -5 key.pem; cargo
/// build` keeps cargo's `warning:` lines, and a header value never runs past a
/// JSON string's closing quote. A block whose END IS in the slice is
/// [`armoured_block_spans`]'s, whatever its line wrapping; the other half of a
/// block split across two batches is [`PEM_TAIL_RE`]'s.
///
/// Why this exists (coord finding 0f7c4890, 2026-12-21): an
/// agent's names-only env listing on a prod host (`{{println .}}` piped into
/// `cut -d= -f1`) printed the continuation lines of two multi-line PEM env
/// values, which carry no `=`, into its transcript. Every other sweep here is
/// `key=value`-shaped and saw nothing.
static PEM_BLOCK_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        // BEGIN armour, then a line break. A break is any run of raw or
        // escaped CR / LF, so `\r\r\n` (a CRLF file through a PTY) and an
        // escaped `\r\n` are one break, and blank lines are absorbed.
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
        r"(?:[ \t]*(?:\r|\n|\\+[nr])+",
        // Header lines, only here, only these names; the value stops at a
        // line break, an escape, or a JSON quote.
        r#"(?:[ \t]*(?:Proc-Type|DEK-Info|Version|Comment|Charset|Hash): [^\r\n\\"]*[ \t]*(?:\r|\n|\\+[nr])+)*"#,
        // Body lines.
        r"(?:[ \t]*[A-Za-z0-9+/=]{1,76}[ \t]*(?:\r|\n|\\+[nr])+)*)?",
        // END armour, or a final fragment the slice ends on.
        r"(?:[ \t]*-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|[ \t]*[A-Za-z0-9+/=]{1,76}\z)?",
    ))
    .expect("pem block redaction regex is a valid literal")
});

/// The TAIL half of a private-key block whose BEGIN armour fell in an earlier
/// batch (`output_pipe` redacts each PTY read on its own, and reads do not
/// break on lines). Anchored at the very start of the slice: the cut-off
/// remainder of whatever line the cut fell in (a body line, the BEGIN armour
/// down to its last dashes, a header value), a line break, then whole lines
/// of key material (a named header, base64 at most 76 wide, or blank), then
/// the END armour. That is what masks the partial line at the cut and the
/// short `=`-padded last line, which the whole-line sweep cannot see. Only
/// the FIRST line may be anything: a slice that starts with prose and then
/// holds a complete block does not match, because that block's BEGIN line is
/// not key material.
static PEM_TAIL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r#"\A[^\r\n\\"]{0,80}[ \t]*(?:\r|\n|\\+[nr])+"#,
        r#"(?:[ \t]*(?:(?:Proc-Type|DEK-Info|Version|Comment|Charset|Hash): [^\r\n\\"]*|[A-Za-z0-9+/=]{1,76})?[ \t]*(?:\r|\n|\\+[nr])+)*"#,
        r"[ \t]*-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
    ))
    .expect("pem tail redaction regex is a valid literal")
});

/// A terminal control sequence (CSI: SGR colours, erase-in-line, cursor
/// moves), with the full ECMA-48 parameter range (0x30-0x3F, so colon
/// sub-parameters and private markers too). The PEM sweeps run over a view
/// with these removed, because a coloured or TUI-rendered key otherwise
/// defeats every line-shaped test: ESC is no line break, and a CSI final
/// letter joins the base64 run. A cursor-positioning sequence is a line break
/// in that view (see [`redact_pem`]).
static CSI_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("csi regex is a valid literal"));

/// Candidate runs for the bare PEM-body-line sweep ([`pem_body_line_spans`]):
/// base64, with at most two `=` of padding at the end (a last line can be
/// exactly full width and padded).
static PEM_BODY_RUN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"[A-Za-z0-9+/]+={0,2}").expect("pem body run regex is a valid literal")
});

/// Widths a private-key body line is wrapped at: 64 (PEM's encapsulated text,
/// RFC 7468 §2 — "exactly 64 characters except for the final line") and 70
/// (OpenSSH's `openssh-key-v1` armour, which `sshkey.c` writes through
/// `sshbuf_dtob64` at 70 columns).
const PEM_BODY_LINE_WIDTHS: [usize; 2] = [64, 70];

/// Mask substituted for a matched PEM private-key block or body line.
pub const PEM_MASK: &str = "***REDACTED-PEM***";

/// Mask substituted for a matched secret value.
pub const MASK: &str = "***REDACTED***";

/// Mask substituted for URL userinfo (`scheme://***@host`).
pub const USERINFO_MASK: &str = "***";

/// Apply the redaction sweep to a byte slice. Operates on the UTF-8 lossy
/// view (session output is overwhelmingly UTF-8; non-UTF-8 bytes become the
/// replacement char in the masked output, which is acceptable for a
/// shared-tail / transcript courtesy view). Returns the (possibly) masked
/// bytes.
pub fn redact_secrets(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    // PEM first: a key block's body is not `key=value`-shaped, and masking
    // it whole before the other sweeps keeps them from half-matching it.
    let masked = redact_pem(&text);
    let masked = mask_values(&masked);
    let masked = JWT_RE.replace_all(&masked, MASK);
    masked.into_owned().into_bytes()
}

/// Longest credential name plus separator [`mask_values`] looks for at the end
/// of a value it has already masked.
const MAX_NAME_AND_SEPARATOR: usize = 128;

/// Mask the value each named-value sweep finds. All of them read the SAME text
/// and their spans are merged before anything is replaced: run one after
/// another, a sweep that takes a credential's name for a value (after an empty
/// `NAME=`) would hide that name from the next sweep and leave its value.
fn mask_values(text: &str) -> std::borrow::Cow<'_, str> {
    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    for re in [&PROXY_HEADER_RE, &SECRET_RE, &BEARER_RE] {
        // Resume inside the value, not after it: the value may itself be, or
        // end with, the name of the next credential. Only a name at its tail
        // can have a value that lies outside it, so re-reading the tail is
        // enough and keeps the scan linear.
        let mut at = 0;
        while let Some(value) = re.captures_at(text, at).and_then(|caps| caps.get(3)) {
            spans.push((value.start(), value.end(), MASK));
            at = value
                .start()
                .max(value.end().saturating_sub(MAX_NAME_AND_SEPARATOR));
            while !text.is_char_boundary(at) {
                at += 1;
            }
        }
    }
    for caps in URL_USERINFO_RE.captures_iter(text) {
        if let (Some(url), Some(scheme)) = (caps.get(0), caps.get(1)) {
            // The match ends with the `@`, which stays.
            spans.push((scheme.end(), url.end() - 1, USERINFO_MASK));
        }
    }
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    spans.sort_unstable_by_key(|&(start, end, _)| (start, end));
    let mut merged: Vec<(usize, usize, &str)> = Vec::with_capacity(spans.len());
    for (start, end, mask) in spans {
        match merged.last_mut() {
            Some(last) if start < last.1 => {
                last.1 = last.1.max(end);
                if mask == MASK {
                    last.2 = MASK;
                }
            }
            _ => merged.push((start, end, mask)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end, mask) in merged {
        out.push_str(sub(text, last, start));
        out.push_str(mask);
        last = end;
    }
    out.push_str(sub(text, last, text.len()));
    std::borrow::Cow::Owned(out)
}

/// Mask every private-key span in `text`. The spans are found on a view with
/// terminal control sequences removed ([`CSI_RE`]) and mapped back; a control
/// sequence that fell inside a masked span is re-emitted after the mask, so a
/// colour reset is not lost with the key it followed.
fn redact_pem(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\x1b') {
        let spans = pem_spans(text);
        return apply_pem_spans(text, &spans);
    }
    // Stripped view, plus for each of its bytes the original range it stands
    // for. A cursor-positioning CSI (`H`, `f`, `E`, `F`, `d`) is where a
    // repainting terminal (ConPTY) puts a line move instead of `\r\n`, so it
    // becomes a `\n` standing for the whole sequence; any other CSI is
    // dropped.
    let mut stripped = String::with_capacity(text.len());
    let mut from: Vec<usize> = Vec::with_capacity(text.len());
    let mut to: Vec<usize> = Vec::with_capacity(text.len());
    let mut last = 0;
    for m in CSI_RE.find_iter(text) {
        stripped.push_str(sub(text, last, m.start()));
        from.extend(last..m.start());
        to.extend(last + 1..m.start() + 1);
        if matches!(
            m.as_str().as_bytes().last(),
            Some(b'H' | b'f' | b'E' | b'F' | b'd')
        ) {
            stripped.push('\n');
            from.push(m.start());
            to.push(m.end());
        }
        last = m.end();
    }
    stripped.push_str(sub(text, last, text.len()));
    from.extend(last..text.len());
    to.extend(last + 1..text.len() + 1);
    // Every span starts and ends on an ASCII byte (or a whole CSI), so both
    // mapped ends are char boundaries of `text`.
    let spans: Vec<(usize, usize)> = pem_spans(&stripped)
        .into_iter()
        .map(|(s, e)| (from[s], to[e - 1]))
        .collect();
    apply_pem_spans(text, &spans)
}

/// All private-key spans in a control-sequence-free `text`, sorted and merged.
fn pem_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    if let Some(m) = PEM_TAIL_RE.find(text) {
        spans.push((m.start(), m.end()));
    }
    armoured_block_spans(text, &mut spans);
    spans.extend(PEM_BLOCK_RE.find_iter(text).map(|m| (m.start(), m.end())));
    pem_body_line_spans(text, &mut spans);
    spans.retain(|(s, e)| s < e);
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// A BEGIN armour and the first END armour after it, masked whole with
/// everything between, whatever the line wrapping: a body joined by spaces
/// (an unquoted `echo $KEY`), left on one line, or wrapped at any width. The
/// pair closes a block only when the END sits within [`PEM_ARMOURED_MAX`]
/// bytes, no other BEGIN armour comes first, and no `"` lies between — a key
/// carries none, and a quote means the span would cross out of a JSON string.
fn armoured_block_spans(text: &str, spans: &mut Vec<(usize, usize)>) {
    for b in PEM_BEGIN_RE.find_iter(text) {
        // Search only the window an END may close the block in.
        let mut limit = text.len().min(b.end() + PEM_ARMOURED_MAX);
        while !text.is_char_boundary(limit) {
            limit -= 1;
        }
        let rest = sub(text, b.end(), limit);
        let Some(e) = PEM_END_RE.find(rest) else {
            continue;
        };
        let gap = sub(rest, 0, e.start());
        if e.end() <= PEM_ARMOURED_MAX && !gap.contains('"') && !gap.contains("-----BEGIN ") {
            spans.push((b.start(), b.end() + e.end()));
        }
    }
}

/// Bare private-key BODY lines: a whole line that is exactly one PEM body
/// width ([`PEM_BODY_LINE_WIDTHS`]) of base64 and mixes upper case, lower case
/// and digits. That is the shape that leaked in the 0f7c4890 incident — body
/// lines with no BEGIN marker anywhere near them, because a filter upstream
/// (`grep`) dropped the armour and kept a few body lines.
///
/// "A whole line" means bounded on both sides by the start/end of the slice,
/// a raw `\n` / `\r`, a JSON string quote, or a JSON-escaped `\n` / `\r` (any
/// number of backslashes), with any run of spaces or tabs allowed between the
/// boundary and the line (indented YAML, TUI-indented tool output, trailing
/// blanks). An escaped `\t` is NOT a boundary, so a token in a tab-separated
/// row is treated the same in a transcript as on the terminal. The mixed-case
/// rule is what keeps a 64-character lowercase hex digest (sha256) and other
/// single-case tokens unmasked; random base64 of this width lacks one of the
/// three classes with negligible probability.
///
/// Known gaps, stated: a SHORT last body line (padded, under full width)
/// when no END armour follows it in the slice; the cut
/// partial lines at both edges of a PTY read that is the MIDDLE of a key
/// (neither BEGIN nor END in it) — not enough to rebuild a key, still not
/// masked; a body re-wrapped at another width with no armour in the slice; a
/// body line behind a prefix such as `grep -n`'s `path:12:`; a body line
/// embedded mid-line in prose; and a line broken up by a terminal sequence
/// other than CSI (OSC, a bare ESC). Known false positives, also stated: any
/// whole line of exactly 64 or 70 mixed-case base64 characters is masked
/// whether or not it is secret — a certificate or PGP-signature body,
/// `openssl x509` output, a JSON string value of exactly that width. Masking
/// public material is the cheap direction of error here. Like everything in
/// this module it is a backstop, not a DLP engine.
fn pem_body_line_spans(text: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    // `\` then any further backslashes then `n` / `r`, starting at `i`.
    let escaped_break_at = |mut i: usize| {
        if i >= bytes.len() || bytes[i] != b'\\' {
            return false;
        }
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        i < bytes.len() && matches!(bytes[i], b'n' | b'r')
    };
    for m in PEM_BODY_RUN_RE.find_iter(text) {
        let (mut start, end) = (m.start(), m.end());
        // A JSON escape just before the run (`\n`, `\r`) puts its letter at
        // the run's head: `\nMIIE…` is matched as `nMIIE…`.
        let escape_head =
            start > 0 && bytes[start - 1] == b'\\' && matches!(bytes[start], b'n' | b'r');
        if escape_head {
            start += 1;
        }
        if !PEM_BODY_LINE_WIDTHS.contains(&(end - start)) {
            continue;
        }
        // Step over indentation / trailing blanks for the boundary test only.
        let mut l = start;
        while !escape_head && l > 0 && matches!(bytes[l - 1], b' ' | b'\t') {
            l -= 1;
        }
        let mut r = end;
        while r < bytes.len() && matches!(bytes[r], b' ' | b'\t') {
            r += 1;
        }
        let left_ok = escape_head
            || l == 0
            || matches!(bytes[l - 1], b'\n' | b'\r' | b'"')
            || (l >= 2 && bytes[l - 2] == b'\\' && matches!(bytes[l - 1], b'n' | b'r'));
        let right_ok =
            r == bytes.len() || matches!(bytes[r], b'\n' | b'\r' | b'"') || escaped_break_at(r);
        if !(left_ok && right_ok) {
            continue;
        }
        let run = &bytes[start..end];
        let mixed = run.iter().any(u8::is_ascii_uppercase)
            && run.iter().any(u8::is_ascii_lowercase)
            && run.iter().any(u8::is_ascii_digit);
        if mixed {
            spans.push((start, end));
        }
    }
}

/// Replace each span of `text` with [`PEM_MASK`], re-emitting any terminal
/// control sequence the span held. `spans` are sorted and disjoint.
fn apply_pem_spans<'a>(text: &'a str, spans: &[(usize, usize)]) -> std::borrow::Cow<'a, str> {
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for &(s, e) in spans {
        out.push_str(sub(text, last, s));
        out.push_str(PEM_MASK);
        for m in CSI_RE.find_iter(sub(text, s, e)) {
            out.push_str(m.as_str());
        }
        last = e;
    }
    out.push_str(sub(text, last, text.len()));
    std::borrow::Cow::Owned(out)
}

/// `text[a..b]` without a panic: every offset this module slices at sits on
/// an ASCII byte, so `get` always succeeds; an empty string is the fallback.
fn sub(text: &str, a: usize, b: usize) -> &str {
    text.get(a..b).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- PTY-shaped fixtures (moved verbatim from output_pipe.rs) ---------

    #[test]
    fn redacts_key_value_secrets() {
        // Fixture assembled at runtime so secret-scanning of the SOURCE
        // (gitleaks generic-api-key) never sees a key=value adjacency.
        let input = format!(
            "export API_KEY={}\nnormal line\npassword: {}",
            "sk-abc123def", "hunter2"
        );
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(out.contains("API_KEY=***REDACTED***"), "got: {out}");
        assert!(out.contains("password: ***REDACTED***"), "got: {out}");
        assert!(out.contains("normal line"));
        // The literal secret values must be gone.
        assert!(!out.contains("sk-abc123def"));
        assert!(!out.contains("hunter2"));
    }

    #[test]
    fn redacts_token_and_secret_variants() {
        for (line, secret) in [
            ("TOKEN=ghp_xxx", "ghp_xxx"),
            ("client_secret = abcdef", "abcdef"),
            ("api-key: zzz", "zzz"),
        ] {
            let out = String::from_utf8(redact_secrets(line.as_bytes())).unwrap();
            assert!(out.contains(MASK), "expected mask in: {out}");
            assert!(!out.contains(secret), "secret leaked in: {out}");
        }
    }

    #[test]
    fn leaves_non_secret_output_untouched() {
        let input = b"ls -la\ntotal 42\ndrwxr-xr-x  3 user group";
        let out = redact_secrets(input);
        assert_eq!(out, input);
    }

    #[test]
    fn redaction_is_lossless_for_keys() {
        // The key + separator survive; only the value is masked. This keeps
        // the shared tail legible ("there was an API_KEY here") without
        // leaking the value.
        let out = String::from_utf8(redact_secrets(b"API_KEY=secret123")).unwrap();
        assert_eq!(out, "API_KEY=***REDACTED***");
    }

    // ---- Transcript-shaped fixtures (plan Phase 3) -------------------------
    //
    // Transcript chunks are formatted AI-output text and JSONL-ish lines; the
    // sweep must mask planted secrets in both shapes BEFORE the durable
    // outbox write.

    #[test]
    fn redacts_secrets_in_transcript_jsonl_lines() {
        let input = br#"{"type":"assistant","text":"set API_KEY=sk-live-4242 in .env"}
{"type":"assistant","text":"password: hunter2 works"}
{"type":"tool_result","content":"Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc"}"#;
        let out = String::from_utf8(redact_secrets(input)).unwrap();
        assert!(!out.contains("sk-live-4242"), "API_KEY leaked: {out}");
        assert!(!out.contains("hunter2"), "password leaked: {out}");
        assert!(
            !out.contains("eyJhbGciOiJIUzI1NiJ9.abc"),
            "bearer token leaked: {out}"
        );
        assert_eq!(out.matches(MASK).count(), 3, "got: {out}");
        // Non-secret structure survives.
        assert!(out.contains(r#"{"type":"assistant""#));
    }

    #[test]
    fn redacts_json_quoted_credential_fields() {
        // JSON-quoted key form: `"password": "hunter2"` — the quote sits
        // between the key and the separator, which the pre-extraction regex
        // missed entirely.
        let input = br#"{"api_key": "sk-123", "password": "hunter2", "note": "fine"}"#;
        let out = String::from_utf8(redact_secrets(input)).unwrap();
        assert!(!out.contains("sk-123"), "api_key leaked: {out}");
        assert!(!out.contains("hunter2"), "password leaked: {out}");
        assert!(out.contains(r#""note": "fine""#), "got: {out}");
    }

    #[test]
    fn redacts_loopback_credential_headers() {
        // Assembled at runtime so source secret scanners see no literal credential.
        let value = ["01234567", "89abcdef"].concat().repeat(2);
        for name in [
            "X-Coord-Mcp-Proxy-Key",
            "X-Qontinui-Loopback-Key",
            "x-qontinui-permreq-key",
            "x-qontinui-terminal-proof",
            "x-ui-bridge-auth",
            "x-ui-bridge-tab-key",
            "QONTINUI_PERMREQ_KEY",
            "QONTINUI_PERMREQ_NONCE",
            "QONTINUI_RUNNER_LOOPBACK_KEY",
            "QONTINUI_COORD_MCP_NONCE_ABC123",
            "X-Device-Machine-Key",
            "COORD_PROXY_KEY",
        ] {
            for (before, after) in [
                (format!("curl -H '{name}: "), "' http://127.0.0.1:9876"),
                (format!("{{\"{name}\": \""), "\"}"),
                (format!("{{\\\"{name}\\\":\\\""), "\\\"}"),
                (format!("{{\\\\\\\"{name}\\\\\\\":\\\\\\\""), "\\\\\\\"}"),
                (format!("{name}="), "\nPATH=/usr/bin"),
                (format!("(\"{name}\", \""), "\")"),
                (format!("$h['{name}'] = '"), "'"),
                (format!("\"{name}\" => \""), "\""),
                (format!("{name}=$'"), "'"),
                (format!("{{\"{name}\": [\""), "\"]}"),
                (format!("map[{name}:["), "]]"),
                (format!("{{\"{name}\":\n  \""), "\"}"),
                // A word character directly before the name.
                (format!("PATH=/bin\\n{name}="), "\\nHOME=/x"),
                (format!("Host: a\\r\\n{name}: "), "\\r\\n"),
                (format!("a\\t{name}: "), "\\t"),
                (format!("\x1b[1m{name}: "), "\x1b[0m"),
                (format!("curl -H{name}:"), " http://127.0.0.1:9876"),
                (format!("\"{name}\": \"${{SOME_VAR_1:-"), "}\""),
            ] {
                let input = format!("{before}{value}{after}");
                let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
                assert_eq!(out, format!("{before}{MASK}{after}"));
            }
        }
    }

    #[test]
    fn redacts_credential_names_behind_escaped_quotes() {
        let value = ["01234567", "89abcdef"].concat().repeat(2);
        for name in [
            "X-Coord-Admin-Secret",
            "X-Qontinui-Sample-Token",
            "QONTINUI_SAMPLE_TOKEN",
            "QONTINUI_SAMPLE_SECRET",
            "QONTINUI_SAMPLE_PASSWORD",
        ] {
            let input = format!("{{\\\"{name}\\\":\\\"{value}\\\"}}");
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            assert_eq!(out, format!("{{\\\"{name}\\\":\\\"{MASK}\\\"}}"));
        }
    }

    #[test]
    fn an_empty_credential_does_not_hide_the_next_line() {
        let value = ["01234567", "89abcdef"].concat().repeat(2);
        for (before, after) in [
            ("X-Coord-Mcp-Proxy-Key:\nX-Qontinui-Loopback-Key: ", ""),
            (
                "QONTINUI_RUNNER_LOOPBACK_KEY=\nQONTINUI_PERMREQ_KEY=\"",
                "\"",
            ),
        ] {
            let input = format!("{before}{value}{after}");
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            assert_eq!(out, format!("{before}{MASK}{after}"));
        }
        // The empty name over-masks what follows it; the value must not leak.
        for before in [
            "Password:\nX-Coord-Mcp-Proxy-Key: ",
            "QONTINUI_API_TOKEN=\nQONTINUI_PERMREQ_KEY=\"",
            "QONTINUI_PERMREQ_KEY= API_TOKEN=\"",
            "QONTINUI_PERMREQ_KEY= QONTINUI_PERMREQ_NONCE=\"",
            "X-Coord-Mcp-Proxy-Key: password: ",
            "QONTINUI_API_TOKEN: Bearer ",
            "QONTINUI_URL_KEY=postgres://user:",
        ] {
            let out = redact_secrets(format!("{before}{value}@host").as_bytes());
            assert!(!String::from_utf8(out).unwrap().contains(&value));
        }
        let input: &[u8] = b"QONTINUI_PERMREQ_KEY=\nQONTINUI_HOME=/home/user";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn overlapping_spans_are_masked_once_and_whole() {
        let value = ["01234567", "89abcdef"].concat().repeat(2);
        for (input, expected) in [
            (
                format!("password=https://u:{value}@h/"),
                format!("password={MASK}"),
            ),
            (
                format!("https://u:token={value}@h/"),
                format!("https://{MASK}"),
            ),
        ] {
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn a_long_non_ascii_value_is_masked_whole() {
        // The scan resumes inside the value; an odd and an even offset make
        // one of the two land in the middle of a character.
        for name in ["password=", "xpassword="] {
            for tail in ["", "z"] {
                let input = format!("{name}{}{tail}", "é".repeat(200));
                let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
                assert_eq!(out, format!("{name}{MASK}"));
            }
        }
    }

    #[test]
    fn short_values_and_non_credential_names_are_not_masked() {
        for input in [
            "X-Coord-Mcp-Proxy-Key: abc1234",
            "QONTINUI_KEYBOARD_DELAY=disabled",
            "QONTINUI_DISABLE_KEYCHAIN=true_value",
            "qontinui_key_path = /home/u/key.txt",
        ] {
            assert_eq!(redact_secrets(input.as_bytes()), input.as_bytes());
        }
    }

    #[test]
    fn a_header_name_without_a_value_is_not_masked() {
        let input: &[u8] =
            b"send X-Coord-Mcp-Proxy-Key: {nonce} (\"X-Coord-Mcp-Proxy-Key\", nonce)";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn redacts_bearer_tokens_in_prose() {
        // Assembled at runtime so gitleaks' curl-auth-header rule never sees
        // the curl+Authorization+token adjacency in source.
        let input = format!(
            "curl -H 'Authorization: Bearer {}' api.example.com",
            "ghp_fake1234"
        );
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(!out.contains("ghp_fake1234"));
        assert!(out.contains(&format!("Bearer {MASK}")), "got: {out}");
    }

    #[test]
    fn short_bearer_prose_is_not_masked() {
        // "the bearer of" — 2-char word after "bearer" is below the token
        // length bound, so ordinary prose survives.
        let input = b"the bearer of this message";
        assert_eq!(redact_secrets(input), input);
    }

    // ---- JWT + URL-userinfo (plan 2026-10-14 permission-prompt capture, D6) -

    #[test]
    fn redacts_a_bare_jwt() {
        // Assembled at runtime so source secret scanners see no literal JWT.
        let jwt = format!(
            "eyJ{}.eyJ{}.{}",
            "hbGciOiJIUzI1NiJ9", "zdWIiOiJ4In0", "c2ln-bmF0_dXJl"
        );
        let input = format!("COORD_JWT_FILE contents: {jwt} end");
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(!out.contains(&jwt), "jwt leaked: {out}");
        assert_eq!(out, format!("COORD_JWT_FILE contents: {MASK} end"));
        // An unsigned token (empty signature segment) is still a JWT.
        let unsigned = format!("eyJ{}.eyJ{}.", "hbGciOiJub25lIn0", "zdWIiOiJ4In0");
        let out = String::from_utf8(redact_secrets(unsigned.as_bytes())).unwrap();
        assert_eq!(out, MASK);
    }

    #[test]
    fn a_two_segment_or_short_eyj_word_is_not_a_jwt() {
        let input = b"eyJhb.cd and eyJabcdef.ghijklm";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn redacts_url_userinfo() {
        let input = format!(
            "git clone https://{}:{}@github.com/o/r.git && curl ftp://{}@h/x",
            "alice", "hunter2", "tok123"
        );
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(
            !out.contains("alice") && !out.contains("hunter2") && !out.contains("tok123"),
            "{out}"
        );
        assert!(out.contains("https://***@github.com/o/r.git"), "{out}");
        assert!(out.contains("ftp://***@h/x"), "{out}");
    }

    #[test]
    fn an_at_sign_in_a_url_path_or_query_is_not_userinfo() {
        let input = b"see https://example.com/users/@me and mail a@b.c";
        assert_eq!(redact_secrets(input), input);
        let input = b"open https://example.com?x=a@b now";
        assert_eq!(redact_secrets(input), input);
        let input = b"open https://example.com#frag@x now";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn compact_json_with_an_email_after_a_url_is_left_alone() {
        let input = br#"{"url":"https://api.x.io","user":"a@b.c"}"#;
        assert_eq!(redact_secrets(input), input);
        let input = br#"<a href="https://h.io">x</a> mail a@b.c"#;
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn a_password_with_unescaped_punctuation_stays_masked() {
        let input = format!("psql postgres://u:{}@h/db", "p|w^x{y");
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert_eq!(out, "psql postgres://***@h/db");
    }

    #[test]
    fn a_userinfo_holding_an_at_sign_is_masked_whole() {
        // The Azure Database for PostgreSQL shape: the user name itself
        // carries `@server`. Assembled at runtime so scanners see no literal.
        let input = format!(
            "psql postgres://{}@mydemoserver:{}@srv.example.com:5432/db",
            "myadmin", "mypassword"
        );
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(
            !out.contains("mypassword") && !out.contains("myadmin"),
            "{out}"
        );
        assert_eq!(out, "psql postgres://***@srv.example.com:5432/db");
    }

    // ---- PEM private keys (coord finding 0f7c4890, 2026-12-21) ---
    //
    // Fixtures are SYNTHETIC and assembled at runtime: a deterministic
    // pseudo-base64 body, and the armour label split across `format!` args,
    // so no source secret scanner sees a key-shaped literal.

    /// One synthetic body line of `width` base64 characters, mixing upper
    /// case, lower case and digits the way a real key body does.
    fn body_line(seed: usize, width: usize) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        (0..width)
            .map(|i| ALPHABET[(seed * 31 + i * 7 + i * i) % ALPHABET.len()] as char)
            .collect()
    }

    fn armour(label: &str, edge: &str) -> String {
        format!("-----{edge} {label}{}-----", "PRIVATE KEY")
    }

    fn synthetic_pem(label: &str, sep: &str) -> (String, Vec<String>) {
        let lines: Vec<String> = (0..5).map(|s| body_line(s, 64)).collect();
        let mut pem = armour(label, "BEGIN");
        for l in &lines {
            pem.push_str(sep);
            pem.push_str(l);
        }
        pem.push_str(sep);
        pem.push_str("AQAB==");
        pem.push_str(sep);
        pem.push_str(&armour(label, "END"));
        (pem, lines)
    }

    #[test]
    fn redacts_a_raw_pem_block_in_pty_output() {
        for label in ["RSA ", "EC ", "", "ENCRYPTED ", "OPENSSH "] {
            let (pem, lines) = synthetic_pem(label, "\n");
            let input = format!("$ env\nGITHUB_APP_PRIVATE_KEY={pem}\nPATH=/usr/bin\n");
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            for l in &lines {
                assert!(!out.contains(l.as_str()), "[{label}] body leaked: {out}");
            }
            assert!(!out.contains("AQAB=="), "[{label}] tail leaked: {out}");
            assert!(out.contains(PEM_MASK), "[{label}] {out}");
            assert!(out.contains("PATH=/usr/bin"), "[{label}] {out}");
        }
    }

    #[test]
    fn redacts_a_json_escaped_pem_block_in_a_transcript_line() {
        let (pem, lines) = synthetic_pem("RSA ", "\\n");
        let input = format!(r#"{{"type":"tool_result","content":"KEY={pem}\nNEXT=1"}}"#);
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        for l in &lines {
            assert!(!out.contains(l.as_str()), "body leaked: {out}");
        }
        assert!(out.contains(PEM_MASK), "{out}");
        assert!(out.contains(r#"{"type":"tool_result""#), "{out}");
        // Doubly escaped (a JSON string inside a JSON string) too.
        let (pem, lines) = synthetic_pem("", "\\\\n");
        let out = String::from_utf8(redact_secrets(pem.as_bytes())).unwrap();
        for l in &lines {
            assert!(
                !out.contains(l.as_str()),
                "double-escaped body leaked: {out}"
            );
        }
    }

    #[test]
    fn a_pem_block_split_across_batches_masks_both_halves() {
        let (pem, lines) = synthetic_pem("RSA ", "\n");
        let cut = pem.find(lines[2].as_str()).unwrap() + 10;
        let (head, tail) = pem.split_at(cut);
        let a = String::from_utf8(redact_secrets(head.as_bytes())).unwrap();
        let b = String::from_utf8(redact_secrets(tail.as_bytes())).unwrap();
        for l in [&lines[0], &lines[1], &lines[3], &lines[4]] {
            assert!(
                !a.contains(l.as_str()) && !b.contains(l.as_str()),
                "{a} || {b}"
            );
        }
        // Both halves of the line the cut fell in, and the padded last line.
        assert!(!a.contains(lines[2].get(..10).unwrap()), "{a}");
        assert!(!b.contains(lines[2].get(10..).unwrap()), "{b}");
        assert!(!b.contains("AQAB=="), "{b}");
        // A cut inside the BEGIN armour itself: the tail still masks.
        let cut = pem.find("PRIVATE").unwrap() + 3;
        let b = String::from_utf8(redact_secrets(pem.get(cut..).unwrap().as_bytes())).unwrap();
        for l in &lines {
            assert!(!b.contains(l.as_str()), "{b}");
        }
    }

    #[test]
    fn a_block_with_no_end_line_does_not_swallow_the_output_after_it() {
        // `head -3 key.pem` followed by ordinary output.
        let mut input = armour("RSA ", "BEGIN");
        let (l0, l1) = (body_line(0, 64), body_line(1, 64));
        input.push_str(&format!(
            "\n{l0}\n{l1}\nAll tests passed 42\nPATH=/usr/bin\n"
        ));
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(
            !out.contains(l0.as_str()) && !out.contains(l1.as_str()),
            "{out}"
        );
        assert!(out.contains("All tests passed 42"), "{out}");
        assert!(out.contains("PATH=/usr/bin"), "{out}");
    }

    #[test]
    fn indented_body_lines_are_masked() {
        let (l0, l1) = (body_line(5, 64), body_line(6, 64));
        let yaml = format!("key: |\n    {l0}\n    {l1}  \nnext: 1\n");
        let out = String::from_utf8(redact_secrets(yaml.as_bytes())).unwrap();
        assert!(
            !out.contains(l0.as_str()) && !out.contains(l1.as_str()),
            "{out}"
        );
        assert!(out.contains("next: 1"), "{out}");
        // JSON-escaped and indented.
        let jsonl = format!(r#"{{"c":"key: |\n    {l0}\n    {l1}\nnext: 1"}}"#);
        let out = String::from_utf8(redact_secrets(jsonl.as_bytes())).unwrap();
        assert!(
            !out.contains(l0.as_str()) && !out.contains(l1.as_str()),
            "{out}"
        );
    }

    #[test]
    fn encrypted_headers_and_pgp_armour_are_masked_whole() {
        let (l0, tail) = (body_line(7, 64), "Zm9v==");
        let enc = format!(
            "{}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,ABCDEF0123456789\n\n{l0}\n{tail}\n{}\nafter",
            armour("RSA ", "BEGIN"),
            armour("RSA ", "END")
        );
        let out = String::from_utf8(redact_secrets(enc.as_bytes())).unwrap();
        assert!(!out.contains(l0.as_str()) && !out.contains(tail), "{out}");
        assert!(out.ends_with("\nafter"), "{out}");
        let pgp = format!(
            "-----BEGIN PGP {}-----\nVersion: X 1\n\n{l0}\n{tail}\n-----END PGP {}-----",
            "PRIVATE KEY BLOCK", "PRIVATE KEY BLOCK"
        );
        let out = String::from_utf8(redact_secrets(pgp.as_bytes())).unwrap();
        assert!(!out.contains(l0.as_str()) && !out.contains(tail), "{out}");
        assert_eq!(out, PEM_MASK, "{out}");
    }

    #[test]
    fn redacts_bare_body_lines_with_no_armour_the_incident_shape() {
        // What `{{println .}}` | `cut -d= -f1` | `grep` printed: variable
        // NAMES interleaved with a few full-width body lines, no BEGIN line.
        let (l1, l2) = (body_line(3, 64), body_line(9, 64));
        let pty = format!("AWS_REGION\n{l1}\nDATABASE_URL\n{l2}\nCOORD_AXIS_D_BUCKET\n");
        let out = String::from_utf8(redact_secrets(pty.as_bytes())).unwrap();
        assert!(
            !out.contains(l1.as_str()) && !out.contains(l2.as_str()),
            "{out}"
        );
        assert_eq!(out.matches(PEM_MASK).count(), 2, "{out}");
        assert!(
            out.contains("AWS_REGION\n") && out.contains("COORD_AXIS_D_BUCKET"),
            "{out}"
        );
        // The same output as a transcript tool_result (JSON-escaped).
        let jsonl = format!(r#"{{"content":"AWS_REGION\n{l1}\n{l2}\nCOORD_AXIS_D_BUCKET"}}"#);
        let out = String::from_utf8(redact_secrets(jsonl.as_bytes())).unwrap();
        assert!(
            !out.contains(l1.as_str()) && !out.contains(l2.as_str()),
            "{out}"
        );
        assert!(out.contains(r#"{"content":"AWS_REGION\n"#), "{out}");
        assert!(out.contains(r#"\nCOORD_AXIS_D_BUCKET"}"#), "{out}");
        // OpenSSH's 70-wide body lines.
        let ssh = body_line(4, 70);
        let out = String::from_utf8(redact_secrets(format!("x\n{ssh}\ny").as_bytes())).unwrap();
        assert!(!out.contains(ssh.as_str()), "{out}");
    }

    #[test]
    fn an_armoured_block_is_masked_whatever_its_wrapping() {
        let body: Vec<String> = (0..5).map(|s| body_line(s, 64)).collect();
        let (b, e) = (armour("RSA ", "BEGIN"), armour("RSA ", "END"));
        // Space-joined (an unquoted `echo $KEY`).
        let joined = format!("x {b} {} {e} y", body.join(" "));
        // One unwrapped line.
        let single = format!("x\n{b}\n{}\n{e}\ny", body.concat());
        for input in [joined, single] {
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            for l in &body {
                assert!(!out.contains(l.get(..20).unwrap()), "{out}");
            }
            assert!(out.starts_with("x") && out.ends_with("y"), "{out}");
        }
        // A quote between BEGIN and END is a JSON string edge: not one block.
        let crossing = format!(r#"{{"a":"{b}","b":"{e}"}}"#);
        let out = String::from_utf8(redact_secrets(crossing.as_bytes())).unwrap();
        assert!(out.contains(r#"","b":""#), "{out}");
    }

    #[test]
    fn a_truncated_block_keeps_log_lines_and_json_after_it() {
        let l0 = body_line(2, 64);
        let b = armour("RSA ", "BEGIN");
        let pty = format!("{b}\n{l0}\nwarning: unused import\nerror: x\n");
        let out = String::from_utf8(redact_secrets(pty.as_bytes())).unwrap();
        assert!(!out.contains(l0.as_str()), "{out}");
        assert!(out.contains("warning: unused import\nerror: x\n"), "{out}");
        let jsonl =
            format!("{{\"c\":\"{b}\\n{l0}\\nNote: cut\",\"is_error\":false}}\n{{\"next\":1}}");
        let out = String::from_utf8(redact_secrets(jsonl.as_bytes())).unwrap();
        assert!(!out.contains(l0.as_str()), "{out}");
        assert!(
            out.ends_with("Note: cut\",\"is_error\":false}\n{\"next\":1}"),
            "{out}"
        );
    }

    #[test]
    fn the_tail_sweep_leaves_prose_at_the_start_of_a_slice() {
        let (pem, lines) = synthetic_pem("RSA ", "\n");
        for prose in [
            "abc\n",
            "fix: tidy up, rename x\n",
            "a1b2c3 Merge pull request\n",
        ] {
            let input = format!("{prose}{pem}\n");
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            assert!(out.starts_with(prose), "{out}");
            for l in &lines {
                assert!(!out.contains(l.as_str()), "{out}");
            }
        }
    }

    #[test]
    fn ansi_styled_key_lines_are_masked() {
        let (pem, lines) = synthetic_pem("", "\n");
        let styled: String = pem
            .split('\n')
            .map(|l| format!("\x1b[2m    {l}\x1b[0m\x1b[K\r\n"))
            .collect();
        let out = String::from_utf8(redact_secrets(styled.as_bytes())).unwrap();
        for l in &lines {
            assert!(!out.contains(l.as_str()), "{out:?}");
        }
        assert!(!out.contains("AQAB=="), "{out:?}");
        assert!(out.contains("\x1b[0m"), "colour reset lost: {out:?}");
        // A bare body line in colour, no armour.
        let l = body_line(8, 64);
        let bare = format!("NAME\r\n\x1b[32m{l}\x1b[0m\r\nNEXT\r\n");
        let out = String::from_utf8(redact_secrets(bare.as_bytes())).unwrap();
        assert!(!out.contains(l.as_str()), "{out:?}");
        assert!(out.contains("NAME\r\n") && out.contains("NEXT"), "{out:?}");
    }

    #[test]
    fn a_cut_anywhere_in_the_begin_armour_still_masks_the_tail() {
        let (pem, lines) = synthetic_pem("RSA ", "\n");
        let armour_end = armour("RSA ", "BEGIN").len();
        for cut in 1..=armour_end {
            let tail = pem.get(cut..).unwrap();
            let b = String::from_utf8(redact_secrets(tail.as_bytes())).unwrap();
            for l in &lines {
                assert!(!b.contains(l.as_str()), "cut {cut}: {b}");
            }
            assert!(!b.contains("AQAB=="), "cut {cut}: {b}");
        }
        // A cut inside a header value.
        let l0 = body_line(2, 64);
        let enc = format!(
            "{}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0A1B2C3D\n\n{l0}\nQUJD==\n{}",
            armour("RSA ", "BEGIN"),
            armour("RSA ", "END")
        );
        let cut = enc.find("-128-CBC").unwrap();
        let b = String::from_utf8(redact_secrets(enc.get(cut..).unwrap().as_bytes())).unwrap();
        assert!(!b.contains(l0.as_str()) && !b.contains("QUJD=="), "{b}");
    }

    #[test]
    fn repeated_and_escaped_crlf_breaks_keep_a_truncated_block_together() {
        let (l0, frag) = (body_line(4, 64), body_line(5, 30));
        for br in ["\r\r\n", "\\r\\n", "\r\n\r\n"] {
            let input = format!(
                "{}{br}Proc-Type: 4,ENCRYPTED{br}{l0}{br}{frag}",
                armour("RSA ", "BEGIN")
            );
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            assert!(!out.contains(l0.as_str()), "{br:?}: {out:?}");
            assert!(!out.contains(frag.as_str()), "{br:?}: {out:?}");
            assert!(!out.contains("ENCRYPTED"), "{br:?}: {out:?}");
        }
    }

    #[test]
    fn colon_and_private_csi_parameters_are_stripped() {
        let l = body_line(6, 64);
        for csi in ["\x1b[38:2:255:0:0m", "\x1b[>4;2m", "\x1b[=1c"] {
            let input = format!("NAME\r\n{csi}{l}\x1b[0m\r\nNEXT\r\n");
            let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
            assert!(!out.contains(l.as_str()), "{csi:?}: {out:?}");
            assert!(out.contains("NEXT"), "{out:?}");
        }
    }

    #[test]
    fn cursor_moves_between_key_lines_are_line_breaks() {
        // A ConPTY repaint: rows positioned with CSI H instead of CRLF.
        let (l0, l1) = (body_line(7, 64), body_line(8, 64));
        let input = format!("\x1b[3;1H{l0}\x1b[4;1H{l1}\x1b[5;1Hdone");
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(
            !out.contains(l0.as_str()) && !out.contains(l1.as_str()),
            "{out:?}"
        );
        assert!(out.contains("\x1b[5;1Hdone"), "{out:?}");
    }

    #[test]
    fn a_full_width_padded_last_line_is_masked() {
        let last = format!("{}==", body_line(9, 62));
        let input = format!("x\n{last}\ny\n");
        let out = String::from_utf8(redact_secrets(input.as_bytes())).unwrap();
        assert!(!out.contains(last.as_str()), "{out}");
        assert!(out.starts_with("x\n") && out.ends_with("\ny\n"), "{out}");
    }

    #[test]
    fn an_escaped_tab_is_not_a_body_line_boundary() {
        let tok = body_line(3, 64);
        let jsonl = format!(r#"{{"c":"col1\t{tok}\tcol3"}}"#);
        assert_eq!(redact_secrets(jsonl.as_bytes()), jsonl.as_bytes());
        let raw = format!("col1\t{tok}\tcol3\n");
        assert_eq!(redact_secrets(raw.as_bytes()), raw.as_bytes());
    }

    #[test]
    fn digests_and_mid_line_tokens_are_not_pem_body_lines() {
        // A sha256 hex digest is 64 chars but single-case: left alone.
        let digest = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let input = format!("sha256 {digest}\n{digest}\n");
        assert_eq!(redact_secrets(input.as_bytes()), input.as_bytes());
        // A 64-wide mixed token inside a line (not the whole line) is left.
        let mid = format!("id {} and more", body_line(1, 64));
        let out = String::from_utf8(redact_secrets(mid.as_bytes())).unwrap();
        assert_eq!(out, mid);
        // Other widths are left alone.
        let other = format!("\n{}\n", body_line(2, 63));
        assert_eq!(redact_secrets(other.as_bytes()), other.as_bytes());
    }

    #[test]
    fn redacts_agentic_transcript_block() {
        // The exact shape the loop_controller persists: an iteration header
        // followed by AI output containing a planted secret.
        let input =
            b"\n=== Agentic Phase (iteration 2) ===\nI added SECRET=deadbeef01 to the config.\n";
        let out = String::from_utf8(redact_secrets(input)).unwrap();
        assert!(out.contains("=== Agentic Phase (iteration 2) ==="));
        assert!(!out.contains("deadbeef01"), "got: {out}");
        assert!(out.contains(&format!("SECRET={MASK}")), "got: {out}");
    }
}
