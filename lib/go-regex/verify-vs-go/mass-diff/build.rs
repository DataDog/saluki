use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let oracle_dir = manifest_dir.join("../../fuzz/go_oracle");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let archive = out_dir.join("libgo_regex_oracle.a");

    println!("cargo:rerun-if-changed={}", oracle_dir.join("oracle.go").display());

    let status = Command::new("go")
        .args(["build", "-buildmode=c-archive", "-o"])
        .arg(&archive)
        .arg(".")
        .current_dir(&oracle_dir)
        .env("GOWORK", "off")
        .status()
        .expect("run go build -buildmode=c-archive");
    assert!(status.success(), "go build -buildmode=c-archive failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=go_regex_oracle");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=dl");
}
