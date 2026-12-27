//! **The updater installs only a release whose signature names the version the
//! manifest announces.** Plan
//! 2026-12-08-installed-runners-update-from-whatever-release-a-push-holder-marks-latest,
//! Phase 1.
//!
//! `latest.json` is not signed, so its `version` alone proves nothing: anyone
//! who can publish a release can announce `9.9.9` and point `url` at an OLDER
//! installer that carries a genuine signature. What stops that is
//! `plugins.updater.requireSignedVersion` in `src-tauri/tauri.conf.json`, and
//! the version the Tauri CLI writes into the signature's trusted comment.
//!
//! These tests run the real plugin under the SHIPPED plugin configuration: it
//! is read from `tauri.conf.json`, and only the public key (a test key) and the
//! endpoint (a loopback listener) are replaced. They call `check()` and then
//! `download()`, which is where the plugin verifies; nothing is installed.
//!
//! The loopback endpoint is `http`, which the plugin accepts only in a build
//! with debug assertions, so this test cannot run under `--release`.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use base64::Engine;
use tauri_plugin_updater::{Error, UpdaterExt};

/// The version every manifest here announces.
const ANNOUNCED: &str = "9.9.9";

/// The "installer" the signatures below cover.
const BUNDLE: &[u8] = b"qontinui updater test bundle\n";

// TEST KEY, never used for a release. It was made for this file with
// `tauri signer generate` and its private half was thrown away. To replace the
// fixtures, generate a new pair and sign a file holding `BUNDLE` three times
// with `tauri signer sign` (@tauri-apps/cli >= 2.12): without `--app-version`,
// with `--app-version 1.0.0`, and with `--app-version 9.9.9`. The CLI writes
// base64; these constants are the decoded text.
const TEST_PUBLIC_KEY: &str = concat!(
    "untrusted comment: minisign public key: 034467EAF56B779C\n",
    "RWScd2v16mdEA/xKcP5qSRx/9u2UCL5WJoCT6Jp3fbrqvNCIytkfexmO\n",
);

/// Signed without a version, as every signed release up to v1.0.13 is.
const LEGACY_SIGNATURE: &str = concat!(
    "untrusted comment: signature from tauri secret key\n",
    "RUScd2v16mdEA9YqhJ6FwR/dXp2CIivNBPl0VNmFraKNuovxLWtwhg8yDn/T9F4PNNotPp2s7cjC8YqiTvg10iFnOpKxcQ2Iewg=\n",
    "trusted comment: timestamp:1798375765\tfile:b\n",
    "uFGtJmaUcZmEe8FnTzcQasO4AHsh5z6KtuDMNM2FWp/7272G57Z0W+N4hvUuGLckMmw/JBJBVf3ZPLOiV2G2Dg==\n",
);

/// Signed for an older version than the manifest announces.
const SIGNED_FOR_1_0_0: &str = concat!(
    "untrusted comment: signature from tauri secret key\n",
    "RUScd2v16mdEA3JmMTjlybx0V6Iz/RQD/D/t9HqkPopjHHnjc7+dCHW5gm/7yuw5NhTIJWJlgxGoF/IVMLCiIWsAHzR1aHsuJQA=\n",
    "trusted comment: timestamp:1798375766\tfile:b\tversion:1.0.0\n",
    "zfnJsiuTmUolUmT5RhmToxQTUbzHXbyPhO2tHgHjP33qqVPMZSewV2GH0z1Vx6Ryk1826dLF0kT5gBY2zu4PBw==\n",
);

/// Signed for the announced version.
const SIGNED_FOR_9_9_9: &str = concat!(
    "untrusted comment: signature from tauri secret key\n",
    "RUScd2v16mdEAw/QuZ3Zdn9W/Z1DJyIU7NABrKc4q27tIdXJs7YUOz8c0fGH5EwzSGRatbp8EddWqr6CUv+XeOLaElwj1jZz3Q8=\n",
    "trusted comment: timestamp:1798375766\tfile:b\tversion:9.9.9\n",
    "Bo9FNPJ0VB4KHBAIVby/yPJJY7v9gr4GcNQ0YWZGyWz+F7eoWR2Cc8GzV5su7cqARYLLR7BafLWqYSYCbZ1eAA==\n",
);

fn encode(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// `tauri.conf.json`, parsed.
fn shipped_config() -> serde_json::Value {
    let path = common::runner_src_tauri().join("tauri.conf.json");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Serve `/latest.json` and `/bundle` on loopback until the test process ends.
fn serve_release(signature: &str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("listener address");
    let target = tauri_plugin_updater::target().expect("the updater supports this platform");
    let manifest = serde_json::json!({
        "version": ANNOUNCED,
        "platforms": {
            target: {
                "url": format!("http://{addr}/bundle"),
                "signature": encode(signature),
            },
        },
    })
    .to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            answer(stream, manifest.as_bytes());
        }
    });
    addr
}

fn answer(mut stream: TcpStream, manifest: &[u8]) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend(chunk.iter().take(n)),
        }
    }
    let (status, body) = if request.starts_with(b"GET /latest.json ") {
        ("200 OK", manifest)
    } else if request.starts_with(b"GET /bundle ") {
        ("200 OK", BUNDLE)
    } else {
        ("404 Not Found", &b""[..])
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

/// What the shipped updater does with a release signed by `signature` and
/// announced as [`ANNOUNCED`]: the downloaded bytes, or the refusal.
async fn download_release(signature: &str) -> Result<Vec<u8>, Error> {
    let config = shipped_config();
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().plugins =
        serde_json::from_value(config["plugins"].clone()).expect("tauri.conf.json plugins");
    context.config_mut().version = config["version"].as_str().map(str::to_string);
    let app = tauri::test::mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .build(context)
        .expect("build the mock app");

    let endpoint = format!("http://{}/latest.json", serve_release(signature));
    let update = app
        .updater_builder()
        .pubkey(encode(TEST_PUBLIC_KEY))
        .endpoints(vec![endpoint.parse().expect("endpoint url")])
        .expect("loopback http is accepted in a debug build")
        .build()
        .expect("build the updater")
        .check()
        .await
        .expect("the check itself does not verify, so it succeeds")
        .expect("9.9.9 is newer than the shipped version");
    assert_eq!(update.version, ANNOUNCED);
    update.download(|_, _| {}, || {}).await
}

#[tokio::test]
async fn a_signature_that_names_no_version_is_refused() {
    match download_release(LEGACY_SIGNATURE).await {
        Err(Error::MissingSignedVersion) => {}
        Err(other) => panic!("refused for the wrong reason: {other:?}"),
        Ok(_) => panic!(
            "the updater accepted a bundle announced as {ANNOUNCED} whose signature names no \
             version, so any older signed installer can be served as a newer one. \
             `plugins.updater.requireSignedVersion` must be true in src-tauri/tauri.conf.json"
        ),
    }
}

#[tokio::test]
async fn a_signature_for_another_version_is_refused() {
    match download_release(SIGNED_FOR_1_0_0).await {
        Err(Error::SignedVersionMismatch { signed, announced }) => {
            assert_eq!((signed.as_str(), announced.as_str()), ("1.0.0", ANNOUNCED));
        }
        Err(other) => panic!("refused for the wrong reason: {other:?}"),
        Ok(_) => panic!("the updater accepted a bundle signed for 1.0.0 as {ANNOUNCED}"),
    }
}

/// The trusted comment is itself signed, so writing the announced version into
/// an old signature does not help.
#[tokio::test]
async fn a_version_written_into_an_old_signature_is_refused() {
    let forged = LEGACY_SIGNATURE.replace("\tfile:b\n", "\tfile:b\tversion:9.9.9\n");
    assert_ne!(forged, LEGACY_SIGNATURE);
    match download_release(&forged).await {
        Err(Error::Minisign(_)) => {}
        Err(other) => panic!("refused for the wrong reason: {other:?}"),
        Ok(_) => panic!("the updater accepted a signature with an edited version"),
    }
}

#[tokio::test]
async fn a_signature_for_the_announced_version_is_accepted() {
    let bytes = download_release(SIGNED_FOR_9_9_9)
        .await
        .expect("a bundle signed for the announced version is accepted");
    assert_eq!(bytes, BUNDLE);
}
