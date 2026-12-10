use std::{env, path::PathBuf, process::Command};

fn main() {
    for path in [
        "go-prog-dump/main.go",
        "go-prog-dump/go.mod",
        "../go-oracle/build.sh",
        "../go-oracle/go.mod",
        "../go-oracle/main.go",
        "../go-oracle/category_aliases_go125.go",
        "../go-oracle/category_aliases_pre125.go",
        "../../src/unicode_tables.rs",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    for var in ["PATH", "GOROOT", "GO_REGEX_GO_VERSION"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let version = env::var("GO_REGEX_GO_VERSION").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "1.26.11".into());
    let toolchain = format!("go{version}");
    println!("cargo:rustc-env=GO_REGEX_VERIFIER_GO={toolchain}");
    let tables = std::fs::read_to_string("../../src/unicode_tables.rs").expect("read compiled Rust Unicode tables");
    let unicode = tables.lines().next()
        .and_then(|line| line.split_once(", Unicode "))
        .and_then(|(_, tail)| tail.split_once(". DO NOT EDIT."))
        .map(|(version, _)| version)
        .expect("generated Rust Unicode table version header");
    println!("cargo:rustc-env=GO_REGEX_RUST_UNICODE={unicode}");

    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let status = Command::new("go")
        .current_dir("go-prog-dump")
        .env("GOWORK", "off")
        .env("GOTOOLCHAIN", toolchain)
        .args(["build", "-trimpath", "-o"])
        .arg(output.join("go-prog-dump"))
        .arg(".")
        .status()
        .expect("start go build (requires the Go toolchain)");
    assert!(status.success(), "go-prog-dump build failed: {status}");
    let status = Command::new("sh")
        .arg("../go-oracle/build.sh")
        .arg(output.join("go-oracle"))
        .status()
        .expect("start go-oracle build");
    assert!(status.success(), "go-oracle build failed: {status}");
}
