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

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let commondir_file = git_dir.join("commondir");
    if commondir_file.is_file() {
        println!("cargo:rerun-if-changed={}", commondir_file.display());
        if let Ok(txt) = fs::read_to_string(&commondir_file) {
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                let p = Path::new(trimmed);
                return if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    git_dir.join(p)
                };
            }
        }
    }
    git_dir.to_path_buf()
}

fn main() {
    println!("cargo:rerun-if-env-changed=APICLOUD_EDGE_GIT_SHA");
    // Track git HEAD and active branch ref (supporting both standard repos and git worktrees via commondir)
    // so local rebuilds after new commits refresh the 7-char SHA.
    if let Some(git_dir) = resolve_git_dir(Path::new("../.git")) {
        let common_dir = resolve_common_dir(&git_dir);
        let head_path = git_dir.join("HEAD");
        if head_path.exists() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(head_txt) = fs::read_to_string(&head_path)
                && let Some(ref_rel) = head_txt.trim().strip_prefix("ref:")
            {
                let ref_rel = ref_rel.trim();
                let common_ref = common_dir.join(ref_rel);
                if common_ref.exists() {
                    println!("cargo:rerun-if-changed={}", common_ref.display());
                }
                let local_ref = git_dir.join(ref_rel);
                if local_ref != common_ref && local_ref.exists() {
                    println!("cargo:rerun-if-changed={}", local_ref.display());
                }
            }
            let packed_refs = common_dir.join("packed-refs");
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
