use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=go-prog-dump/main.go");
    println!("cargo:rerun-if-changed=go-prog-dump/go.mod");
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=GOROOT");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR")).join("go-prog-dump");
    let status = Command::new("go")
        .current_dir("go-prog-dump")
        .args(["build", "-trimpath", "-o"])
        .arg(output)
        .arg(".")
        .status()
        .expect("start go build (requires the Go toolchain)");
    assert!(status.success(), "go-prog-dump build failed: {status}");
}
