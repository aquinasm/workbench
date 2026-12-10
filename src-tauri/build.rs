use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let target = env::var("TARGET").unwrap_or_default();
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let ext = if target.contains("windows") { ".exe" } else { "" };

    if !target.is_empty() {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string()));
        let bin_dir = manifest_dir.join("binaries");
        let sidecar = bin_dir.join(format!("workbench-shim-{}{}", target, ext));
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(out_dir) = env::var("OUT_DIR") {
            if let Some(profile_dir) = PathBuf::from(out_dir).ancestors().nth(3) {
                candidates.push(profile_dir.join(format!("workbench-shim{}", ext)));
            }
        }
        candidates.push(
            manifest_dir
                .join("target")
                .join(&target)
                .join(&profile)
                .join(format!("workbench-shim{}", ext)),
        );
        candidates.push(
            manifest_dir
                .join("target")
                .join(&profile)
                .join(format!("workbench-shim{}", ext)),
        );

        let _ = fs::create_dir_all(&bin_dir);

        for cand in &candidates {
            println!("cargo:rerun-if-changed={}", cand.display());
        }

        let source = candidates
            .iter()
            .find(|p| fs::metadata(p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false))
            .cloned();

        if let Some(src) = source {
            let needs_copy = match (fs::metadata(&src), fs::metadata(&sidecar)) {
                (Ok(sm), Ok(dm)) => sm.len() != dm.len() || sm.modified().ok() > dm.modified().ok(),
                (Ok(_), Err(_)) => true,
                _ => false,
            };
            if needs_copy {
                let _ = fs::copy(&src, &sidecar);
            }
        } else if profile == "release" {
            let valid_sidecar = fs::metadata(&sidecar)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false);
            if !valid_sidecar {
                panic!(
                    "Release build requires a compiled non-empty workbench-shim sidecar at {}. Run `cargo build --release -p workbench-shim` first.",
                    sidecar.display()
                );
            }
        } else if !sidecar.is_file() {
            // Allow `cargo check` / `cargo clippy` / `cargo test` without pre-building workbench-shim;
            // release builds must supply the compiled workbench-shim binary.
            let _ = fs::write(&sidecar, b"");
        }

        println!("cargo:rerun-if-changed={}", sidecar.display());
    }

    tauri_build::build()
}
