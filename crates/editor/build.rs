use std::path::PathBuf;
use std::process::Command;

fn main() {
    let var = |name: &str| std::env::var_os(name).unwrap_or_else(|| panic!("cargo sets {name}"));
    let manifest = PathBuf::from(var("CARGO_MANIFEST_DIR"));
    let crates = manifest.parent().expect("the editor crate sits in crates/");
    for watched in [
        "texfork/src",
        "texfork/Cargo.toml",
        "model/src",
        "../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={}", crates.join(watched).display());
    }
    let out = PathBuf::from(var("OUT_DIR"));
    let target_dir = out.join("texfork");
    let triple = var("TARGET");
    let status = Command::new(var("CARGO"))
        .args(["build", "--release", "--package", "texfork", "--target"])
        .arg(&triple)
        .arg("--manifest-path")
        .arg(crates.join("texfork/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .expect("cargo runs");
    assert!(status.success(), "building libtexfork failed");
    let built = target_dir.join(&triple).join("release/libtexfork.so");
    std::fs::copy(&built, out.join("libtexfork.so"))
        .unwrap_or_else(|error| panic!("{}: {error}", built.display()));
}
