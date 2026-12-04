use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest
        .parent()
        .and_then(Path::parent)
        .expect("crates/swing is inside the workspace");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let build_dir = out_dir
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))
        .expect("OUT_DIR contains a build directory");
    let profile_dir = build_dir.parent().expect("build directory has a profile");
    let target_dir = profile_dir
        .parent()
        .expect("profile directory has a target");

    for path in [
        "Cargo.toml",
        "Cargo.lock",
        "crates/swing-core",
        "crates/swing-channel",
        "crates/swing-store",
        "crates/swing-supervisor",
        "crates/swing-executor",
        "web/src",
        "web/index.html",
        "web/package.json",
        "web/pnpm-lock.yaml",
        "web/tsconfig.json",
        "web/vite.config.ts",
    ] {
        watch_tree(
            &manifest
                .join("..")
                .join("..")
                .join(path)
                .canonicalize()
                .unwrap_or_else(|_| root.join(path)),
            &root,
        );
    }
    println!("cargo:rerun-if-env-changed=SWING_SKIP_ASSETS");
    println!("cargo:rerun-if-env-changed=SWING_SKIP_GUEST_BUILD");
    println!("cargo:rerun-if-env-changed=SWING_SKIP_WEB_BUILD");

    if std::env::var_os("SWING_SKIP_ASSETS").is_some() {
        println!("cargo:warning=SWING_SKIP_ASSETS set; not rebuilding guest tools or web UI");
        return;
    }

    if std::env::var_os("SWING_SKIP_GUEST_BUILD").is_none() {
        build_guest(root, target_dir, profile_dir);
    }
    if std::env::var_os("SWING_SKIP_WEB_BUILD").is_none() {
        build_web(root);
    }
}

fn watch_tree(path: &Path, root: &Path) {
    if path.is_file() {
        println!(
            "cargo:rerun-if-changed={}",
            path.strip_prefix(root).unwrap_or(path).display()
        );
        return;
    }
    if !path.is_dir() {
        return;
    }
    println!(
        "cargo:rerun-if-changed={}",
        path.strip_prefix(root).unwrap_or(path).display()
    );
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            watch_tree(&entry.path(), root);
        }
    }
}

fn build_guest(root: &Path, target_dir: &Path, profile_dir: &Path) {
    let script = root.join("scripts").join("build-guest-bin.sh");
    let out_dirs = format!(
        "{}:{}",
        target_dir.join("release").join("guest").display(),
        profile_dir.join("guest").display()
    );
    eprintln!("building static guest tools");
    let status = Command::new("bash")
        .arg(&script)
        .current_dir(root)
        .env("PROFILE", "release")
        .env("CARGO_TARGET_DIR", root.join(".guest-target"))
        .env("SWING_GUEST_OUT_DIRS", out_dirs)
        .status()
        .unwrap_or_else(|e| panic!("running {}: {e}", script.display()));
    if !status.success() {
        panic!("guest tools failed to build");
    }
}

fn build_web(root: &Path) {
    let web = root.join("web");
    if !web.join("node_modules").is_dir() {
        println!("cargo:warning=web/node_modules is missing; skipping web build");
        return;
    }
    eprintln!("building web UI");
    let status = match Command::new("pnpm").arg("build").current_dir(&web).status() {
        Ok(status) => status,
        Err(e) => {
            println!("cargo:warning=pnpm not found ({e}); skipping web build");
            return;
        }
    };
    if !status.success() {
        panic!("web build failed");
    }
}
