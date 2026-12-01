use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn main() {
    println!("cargo:rerun-if-env-changed=BUILDD_BUILD_ID");
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"])
        && Path::new(&head).exists()
    {
        println!("cargo:rerun-if-changed={head}");
        if let Ok(contents) = std::fs::read_to_string(&head)
            && let Some(reference) = contents.trim().strip_prefix("ref:")
            && let Some(path) = git(&["rev-parse", "--git-path", reference.trim()])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let id = std::env::var("BUILDD_BUILD_ID")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| git(&["rev-parse", "--short=10", "HEAD"]))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    println!("cargo:rustc-env=BUILDD_BUILD_ID={id}");
}
