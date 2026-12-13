//! Type-checks the page's TypeScript and bundles it into one JavaScript file. Needs npm.

use std::{path::Path, process::Command};

fn main() {
    for path in ["static", "package.json", "package-lock.json", "tsconfig.json"] {
        println!("cargo::rerun-if-changed={path}");
    }
    // npm writes this file when it finishes; if it is older than package-lock.json, the
    // dependencies changed
    let modified = |path| Path::new(path).metadata().and_then(|file| file.modified()).ok();
    if modified("node_modules/.package-lock.json") < modified("package-lock.json") {
        npm(&["ci"]);
    }
    let output = format!("--outfile={}/main.js", std::env::var("OUT_DIR").unwrap());
    npm(&["run", "build", "--", &output]);
}

fn npm(args: &[&str]) {
    let status = Command::new("npm").args(args).status().expect("building the page requires Node.js");
    assert!(status.success(), "npm {} failed", args.join(" "));
}
