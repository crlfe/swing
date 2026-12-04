use std::path::{Path, PathBuf};
use std::process::Command;

const GUEST_TARGET: &str = "x86_64-unknown-linux-gnu";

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
    // Keep the guest build in its own target directory. Building underneath
    // `target/` can contend on Cargo's target-directory lock while the parent
    // build holds it.
    let guest_target = root.join(".guest-target");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut flags = std::env::var("RUSTFLAGS").unwrap_or_default();
    if !flags.is_empty() {
        flags.push(' ');
    }
    flags.push_str("-C target-feature=+crt-static");

    eprintln!("building static guest tools");
    let status = Command::new(cargo)
        .current_dir(root)
        // Cargo exports its own encoded rustflags to build scripts. Letting
        // that win would silently drop +crt-static from the child build.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env("RUSTFLAGS", flags)
        .args([
            "build",
            "--release",
            "--target",
            GUEST_TARGET,
            "--target-dir",
            guest_target.to_str().unwrap(),
            "-p",
            "swing-supervisor",
            "-p",
            "swing-executor",
        ])
        .status()
        .expect("running cargo for the guest tools");
    if !status.success() {
        panic!("guest tools failed to build; is the {GUEST_TARGET} target installed?");
    }

    let built = guest_target.join(GUEST_TARGET).join("release");
    for guest_dir in [
        target_dir.join("release").join("guest"),
        profile_dir.join("guest"),
    ] {
        if let Err(e) = std::fs::create_dir_all(&guest_dir) {
            panic!("creating {}: {e}", guest_dir.display());
        }
        for name in ["swing-supervisor", "swing-executor"] {
            let from = built.join(name);
            let to = guest_dir.join(name);
            install(&from, &to);
        }
    }
}

fn install(from: &Path, to: &Path) {
    // Replace atomically: a running supervisor may still hold the old inode.
    let tmp = to.with_extension(format!("tmp-{}", std::process::id()));
    if let Err(e) = std::fs::copy(from, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        panic!("copying {} to {}: {e}", from.display(), tmp.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    if let Err(e) = std::fs::rename(&tmp, to) {
        let _ = std::fs::remove_file(&tmp);
        panic!("installing {}: {e}", to.display());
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
