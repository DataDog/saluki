//! Records the Git revision this binary was built from, for the machine-readable test reports.
//!
//! `vergen-gix` reads the repository through `gix`, so no `git` executable has to exist on the
//! machine doing the build.

use vergen_gix::{Emitter, Gix};

fn main() {
    // Best effort: a build outside a checkout, such as from a source tarball, still has to succeed.
    // The binary reports these fallback values as an unknown revision.
    if let Err(e) = emit_revision() {
        println!("cargo:warning=Could not read the Git revision: {}", e);
        println!("cargo:rustc-env=VERGEN_GIT_SHA=");
        println!("cargo:rustc-env=VERGEN_GIT_DIRTY=false");
    }
}

/// Emits the SHA and dirty state of the repository this crate is being built from.
///
/// Without `fail_on_error`, `vergen` reports success when it cannot read the repository and leaves the
/// variables unset.
fn emit_revision() -> Result<(), Box<dyn std::error::Error>> {
    let gix = Gix::builder().sha(false).dirty(true).build();
    Emitter::default().fail_on_error().add_instructions(&gix)?.emit()?;
    Ok(())
}
