use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    );
    let crates = manifest.parent().expect("the editor crate sits in crates/");
    for watched in ["texfork/src", "texfork/Cargo.toml", "model/src"] {
        println!("cargo:rerun-if-changed={}", crates.join(watched).display());
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let target = out.join("texfork");
    let status = Command::new(std::env::var_os("CARGO").expect("cargo sets CARGO"))
        .args([
            "build",
            "--release",
            "--package",
            "texfork",
            "--manifest-path",
        ])
        .arg(crates.join("texfork/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .expect("cargo runs");
    assert!(status.success(), "building libtexfork failed");
    std::fs::copy(
        target.join("release/libtexfork.so"),
        out.join("libtexfork.so"),
    )
    .expect("libtexfork.so is built");
}
