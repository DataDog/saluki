fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=TARGET");

    // Cargo sets `TARGET` only for build scripts, so we pass it on to the crate.
    //
    // Don't read the `APP_*` variables here. Some change on each commit, and every crate that depends on this one would
    // then rebuild. `declare_app_details!` reads them in the calling crate.
    let target_arch = std::env::var("TARGET")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-arch".to_string());
    println!("cargo:rustc-env=SALUKI_METADATA_TARGET_ARCH={target_arch}");
}
