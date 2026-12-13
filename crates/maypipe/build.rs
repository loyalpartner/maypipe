//! Homebrew's library directory is not on the default link path, so help find libxkbcommon there.
use std::process::Command;

fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let dir = output("pkg-config", &["--variable=libdir", "xkbcommon"])
        .or_else(|| output("brew", &["--prefix", "libxkbcommon"]).map(|p| p + "/lib"));
    match dir {
        Some(dir) => println!("cargo:rustc-link-search=native={dir}"),
        None => println!("cargo:warning=libxkbcommon not found; run: brew install libxkbcommon"),
    }
}
