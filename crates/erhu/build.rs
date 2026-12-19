use std::env;
use std::path::PathBuf;
use std::process::Command;

const WASM_TARGET: &str = "wasm32-wasip1";

fn main() {
    if env::var_os("CARGO_FEATURE_EMBEDDED_ZELLIJ").is_none() {
        return;
    }

    for path in [
        "../erhu-spc/src",
        "../erhu-protocol/src",
        "../erhu-spc/Cargo.toml",
        "../../Cargo.toml",
        "../../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let target_dir = out.join("plugins");
    let status = Command::new(env::var_os("CARGO").expect("Cargo sets CARGO"))
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            WASM_TARGET,
            "-p",
            "erhu-spc",
            "--features",
            "wasm-plugin",
        ])
        .arg("--target-dir")
        .arg(&target_dir)
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .expect("start Cargo to build the Space menu plugin");
    assert!(
        status.success(),
        "could not build the Space menu plugin for {WASM_TARGET}. Install the target with `rustup target add {WASM_TARGET}`."
    );

    let release = target_dir.join(WASM_TARGET).join("release");
    for (variable, file) in [
        ("ERHU_SPC_WASM", "erhu_spc.wasm"),
        ("ERHU_SPC_LAUNCHER_WASM", "erhu_spc_launcher.wasm"),
    ] {
        println!(
            "cargo:rustc-env={variable}={}",
            release.join(file).display()
        );
    }
}
