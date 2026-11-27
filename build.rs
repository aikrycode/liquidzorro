//! Stamps the build with its commit, so Zorro's log says which plugin ran.

use std::process::Command;

fn main() {
    let run = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let mut stamp = run(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
    if run(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty()) {
        stamp.push_str("+changes");
    }
    println!("cargo:rustc-env=LIQUIDZORRO_BUILD={stamp}");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
}
