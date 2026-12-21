//! Visual check of the macOS integration; see `macos.rs` for the options.
//! On other platforms it only builds (so `cargo test --workspace` works on
//! Linux CI) and says so.

#[cfg(target_os = "macos")]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::main();
    #[cfg(not(target_os = "macos"))]
    eprintln!("platform_demo runs on macOS only");
}
