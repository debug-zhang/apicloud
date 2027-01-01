use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn resolve_git_dir(dot_git: &Path) -> Option<PathBuf> {
    if dot_git.is_dir() {
        return Some(dot_git.to_path_buf());
    }
    if dot_git.is_file() {
        // Handle git worktrees where `../.git` is a file containing `gitdir: <path>`.
        println!("cargo:rerun-if-changed={}", dot_git.display());
        let txt = fs::read_to_string(dot_git).ok()?;
        let rel = txt.trim().strip_prefix("gitdir:")?.trim();
        let p = Path::new(rel);
        return Some(if p.is_absolute() {
            p.to_path_buf()
        } else {
            dot_git.parent().unwrap_or_else(|| Path::new(".")).join(p)
        });
    }
    None
}

fn main() {
    println!("cargo:rerun-if-env-changed=APICLOUD_EDGE_GIT_SHA");
    // Track git HEAD and active branch ref so local rebuilds after new commits refresh the 7-char SHA.
    if let Some(git_dir) = resolve_git_dir(Path::new("../.git")) {
        let head_path = git_dir.join("HEAD");
        if head_path.exists() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(head_txt) = fs::read_to_string(&head_path)
                && let Some(ref_rel) = head_txt.trim().strip_prefix("ref:")
            {
                let ref_path = git_dir.join(ref_rel.trim());
                if ref_path.exists() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
            let packed_refs = git_dir.join("packed-refs");
            if packed_refs.exists() {
                println!("cargo:rerun-if-changed={}", packed_refs.display());
            }
        }
    }
    let sha = std::env::var("APICLOUD_EDGE_GIT_SHA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=7", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=APICLOUD_EDGE_GIT_SHA={sha}");
}
