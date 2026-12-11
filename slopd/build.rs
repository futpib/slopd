use std::path::Path;
use std::process::Command;

fn git_path(arg: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-path", arg])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!path.is_empty() && Path::new(&path).exists()).then_some(path)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let output = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output();
    let hash = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => "unknown".to_string(),
    };
    println!("cargo:rustc-env=GIT_COMMIT={hash}");

    if let Some(head_path) = git_path("HEAD") {
        println!("cargo:rerun-if-changed={head_path}");
        if let Ok(head) = std::fs::read_to_string(&head_path)
            && let Some(reference) = head.trim().strip_prefix("ref: ")
            // Packed branches acquire a loose ref on their next commit.
            && let Some(ref_path) = git_path(reference).or_else(|| git_path("refs"))
        {
            println!("cargo:rerun-if-changed={ref_path}");
        }
    }
    if let Some(packed_refs) = git_path("packed-refs") {
        println!("cargo:rerun-if-changed={packed_refs}");
    }
}
