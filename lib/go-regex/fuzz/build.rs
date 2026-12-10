use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=go_oracle/oracle.go");
    println!("cargo:rerun-if-changed=go_oracle/go.mod");
    println!("cargo:rerun-if-env-changed=GO_BIN");
    println!("cargo:rerun-if-env-changed=GO_REGEX_GO_VERSION");

    if env::var_os("CARGO_FEATURE_GO_ORACLE").is_none() {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let oracle_dir = manifest_dir.join("go_oracle");
    let archive_path = out_dir.join("libgo_oracle.a");

    let go_bin = env::var("GO_BIN").unwrap_or_else(|_| "go".to_string());
    let version = env::var("GO_REGEX_GO_VERSION").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "1.26.11".into());
    let status = Command::new(&go_bin)
        .current_dir(&oracle_dir)
        .env("GOWORK", "off")
        .env("GOTOOLCHAIN", format!("go{version}"))
        .env("CGO_ENABLED", "1")
        .args(["build", "-buildmode=c-archive", "-o"])
        .arg(&archive_path)
        .arg(".")
        .status()
        .unwrap_or_else(|err| panic!("failed to invoke {go_bin:?} to build Go oracle: {err}"));

    assert!(
        status.success(),
        "{go_bin} build -buildmode=c-archive failed with {status}"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=go_oracle");

    // Go's runtime on macOS requires CoreFoundation/Security/resolv; on Linux pthread/dl/m.
    if cfg!(target_os = "macos") {
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=Security");
        println!("cargo:rustc-link-lib=resolv");
    } else if cfg!(target_os = "linux") {
        println!("cargo:rustc-link-lib=pthread");
        println!("cargo:rustc-link-lib=dl");
        println!("cargo:rustc-link-lib=m");
    }
}
