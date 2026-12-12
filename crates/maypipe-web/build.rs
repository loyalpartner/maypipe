//! 检查网页的 TypeScript，并打包成一个 JavaScript 文件，需要 npm。

use std::{path::Path, process::Command};

fn main() {
    for path in ["static", "package.json", "package-lock.json", "tsconfig.json"] {
        println!("cargo::rerun-if-changed={path}");
    }
    // npm 装完后会写下这个文件；比 package-lock.json 旧，说明依赖变了
    let modified = |path| Path::new(path).metadata().and_then(|file| file.modified()).ok();
    if modified("node_modules/.package-lock.json") < modified("package-lock.json") {
        npm(&["ci"]);
    }
    let output = format!("--outfile={}/main.js", std::env::var("OUT_DIR").unwrap());
    npm(&["run", "build", "--", &output]);
}

fn npm(args: &[&str]) {
    let status = Command::new("npm").args(args).status().expect("构建网页需要 Node.js");
    assert!(status.success(), "npm {} 失败", args.join(" "));
}
