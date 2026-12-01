use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=csrc/re2_shim.cc");
    println!("cargo:rerun-if-env-changed=RE2_INCLUDE_DIR");
    println!("cargo:rerun-if-env-changed=RE2_LIB_DIR");
    println!("cargo:rerun-if-env-changed=RE2_LIBS");
    println!("cargo:rerun-if-env-changed=RE2_STATIC");

    let explicit_include = env::var_os("RE2_INCLUDE_DIR");
    let explicit_lib = env::var_os("RE2_LIB_DIR");

    let mut build = cc::Build::new();
    build.cpp(true).std("c++17").file("csrc/re2_shim.cc");

    if explicit_include.is_some() || explicit_lib.is_some() {
        if let Some(dirs) = explicit_include {
            for dir in env::split_paths(&dirs) {
                build.include(dir);
            }
        }

        // Compile the shim archive before emitting downstream library link flags so static linkers resolve symbols
        // from saluki_re2_shim against libre2 and Abseil in the required order.
        build.compile("saluki_re2_shim");

        if let Some(dirs) = explicit_lib {
            for dir in env::split_paths(&dirs) {
                emit_link_search(dir);
            }
        }

        let is_static = env::var("RE2_STATIC")
            .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);
        let libs = env::var("RE2_LIBS").unwrap_or_else(|_| "re2".to_string());
        for lib in libs.split(|ch: char| ch == ',' || ch.is_ascii_whitespace()) {
            let lib = lib.trim();
            if lib.is_empty() {
                continue;
            }
            if is_static {
                println!("cargo:rustc-link-lib=static={lib}");
            } else {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
        return;
    }

    // Probe headers first without emitting link metadata, compile the C++ shim, then emit pkg-config link flags so
    // saluki_re2_shim precedes libre2 and Abseil on the linker command line. Note that Saluki's Docker/CI build images
    // do not currently preinstall libre2-dev or Abseil, so unprovisioned environments must either install them or set
    // RE2_INCLUDE_DIR and RE2_LIB_DIR.
    let headers = pkg_config::Config::new().cargo_metadata(false).probe("re2").expect(
        "failed to locate system re2 via pkg-config; install re2 (and abseil) or set RE2_INCLUDE_DIR and RE2_LIB_DIR          (Saluki Docker/CI build images do not currently preinstall libre2-dev/abseil)",
    );

    for path in &headers.include_paths {
        build.include(path);
    }
    for (key, value) in &headers.defines {
        build.define(key, value.as_deref());
    }

    build.compile("saluki_re2_shim");

    pkg_config::Config::new()
        .probe("re2")
        .expect("pkg-config probe for re2 succeeded for headers but failed when emitting link metadata");
}

fn emit_link_search(dir: PathBuf) {
    println!("cargo:rustc-link-search=native={}", dir.display());
}
