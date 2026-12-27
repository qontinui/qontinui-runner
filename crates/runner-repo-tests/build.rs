//! Links this package's Windows test binaries against version 6 of the common
//! controls library.
//!
//! `updater_version_binding` builds a Tauri app on the mock runtime, which pulls
//! in menu code that imports `TaskDialogIndirect`. Only version 6 of
//! `comctl32.dll` exports it, and Windows loads version 6 only for a program
//! whose manifest asks for it. `tauri-build` adds that manifest to the runner's
//! own bins; without one a test binary fails to load with
//! `0xC0000139 STATUS_ENTRYPOINT_NOT_FOUND`.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-tests=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
