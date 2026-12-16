// build.rs — WinFsp delay-load linking, only when the TARGET is windows.
// this script compiles on the host (which may be linux when cross-building),
// so we check the TARGET triple ourselves instead of #[cfg(windows)].
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") {
        winfsp::build::winfsp_link_delayload();
    }
}
