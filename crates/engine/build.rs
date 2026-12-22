//! Sets `GRIDCRAFT_ENGINE_ID`, the name of this engine build in a live join: a room admits only
//! editors naming the same one, so that all of them compute alike. It is `GRIDCRAFT_BUILD_SHA`
//! when set, else the source commit, else `unknown`.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GRIDCRAFT_BUILD_SHA");
    let given = std::env::var("GRIDCRAFT_BUILD_SHA").ok().map(|sha| sha.trim().to_string()).filter(|sha| !sha.is_empty());
    let id = match given {
        Some(sha) => sha,
        None => {
            watch_commit();
            git(&["rev-parse", "HEAD"]).unwrap_or_else(|| {
                println!("cargo:warning=git could not name the source commit: the live engine id is \"unknown\"; set GRIDCRAFT_BUILD_SHA");
                "unknown".to_string()
            })
        }
    };
    // A server refuses any other name as an incompatible editor: fail here instead.
    if id.len() > 64 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')) {
        println!("cargo::error=GRIDCRAFT_BUILD_SHA must be 1 to 64 of the characters 0-9 A-Z a-z . _ -");
        return;
    }
    println!("cargo:rustc-env=GRIDCRAFT_ENGINE_ID={id}");
}

/// The first line of a git command's output; `None` without git or a repository.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok().filter(|output| output.status.success())?;
    let text = String::from_utf8(output.stdout).ok()?;
    text.lines().next().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string)
}

/// Runs this script again when the checked-out commit changes. A branch whose ref is only in
/// `packed-refs` has no ref file until its next commit, so `logs/HEAD`, appended on every commit,
/// checkout and reset, is watched too. Only files that exist are named: a missing one would make
/// every build run it.
fn watch_commit() {
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    for name in ["HEAD", "logs/HEAD", "packed-refs"].into_iter().chain(branch.as_deref()) {
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && std::path::Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
