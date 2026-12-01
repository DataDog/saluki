use std::sync::OnceLock;

use serde::{Serialize, Serializer};

const UNKNOWN_GIT_HASH: &str = "unknown";
const UNKNOWN_BUILD_TIME: &str = "0000-00-00 00:00:00";
const TARGET_ARCH: &str = env!("SALUKI_METADATA_TARGET_ARCH");

static APP_DETAILS: OnceLock<AppDetails> = OnceLock::new();

/// Details reported before an application has registered its own.
static UNREGISTERED_APP_DETAILS: AppDetails =
    AppDetails::new("unknown", "unknown", "unknown", Version::new("0.0.0", 0, 0, 0));

/// Gets the details for this application.
///
/// This includes basic information like the application name and semantic version, and information that might otherwise
/// fall under the general umbrella of "build metadata."
///
/// If the application hasn't registered its details through [`set_app_details`], the name and version fields report
/// `"unknown"` and `0.0.0` respectively. The build metadata reports the defaults that [`AppDetails`] lists, except the
/// target architecture, which this crate always knows.
pub fn get_app_details() -> &'static AppDetails {
    APP_DETAILS.get().unwrap_or(&UNREGISTERED_APP_DETAILS)
}

/// Registers the details for this application.
///
/// Binaries declare their details with [`declare_app_details!`] and register them here, which should be the first
/// thing `main` does: anything read through [`get_app_details`] beforehand reports an unknown application.
///
/// # Panics
///
/// Panics if the details have already been registered.
pub fn set_app_details(details: AppDetails) {
    assert!(
        APP_DETAILS.set(details).is_ok(),
        "application details have already been registered"
    );
}

/// Declares the details for the application being compiled.
///
/// The caller supplies the three names that identify the application, as constant expressions. The macro fills in the
/// rest in the calling crate: the version from its Cargo manifest, and the build metadata from the environment
/// variables that [`AppDetails`] lists. When one of these variables changes, Cargo rebuilds only the calling crate.
///
/// When `APP_DEV_BUILD` is `false`, the calling crate fails to compile if `APP_GIT_HASH` or `APP_BUILD_TIME` is unset or
/// holds a placeholder. This keeps a release binary from shipping placeholder metadata. The check also fails `cargo
/// check`.
///
/// # Examples
///
/// <!-- vale off -->
/// ```
/// # use saluki_metadata::{declare_app_details, AppDetails};
/// pub const APP_DETAILS: AppDetails = declare_app_details!(
///     full_name = "Example Application",
///     short_name = "example",
///     identifier = "ex",
/// );
/// ```
/// <!-- vale on -->
#[macro_export]
macro_rules! declare_app_details {
    (full_name = $full_name:expr, short_name = $short_name:expr, identifier = $identifier:expr $(,)?) => {{
        // `cargo check` evaluates a `const` item, but not an inline `const` block in a function body.
        const __DECLARED_APP_DETAILS: $crate::AppDetails = $crate::AppDetails::new(
            $full_name,
            $short_name,
            $identifier,
            $crate::Version::new(
                env!("CARGO_PKG_VERSION"),
                $crate::const_parse_u32(env!("CARGO_PKG_VERSION_MAJOR")),
                $crate::const_parse_u32(env!("CARGO_PKG_VERSION_MINOR")),
                $crate::const_parse_u32(env!("CARGO_PKG_VERSION_PATCH")),
            ),
        )
        .with_build_metadata(
            option_env!("APP_GIT_HASH"),
            option_env!("APP_BUILD_TIME"),
            option_env!("APP_DEV_BUILD"),
        );
        __DECLARED_APP_DETAILS
    }};
}

/// Panics with a message that names the build metadata variables that hold placeholders.
///
/// A `const` panic can't join strings, so each set of names gets its own message.
macro_rules! release_build_placeholder_panic {
    ($names:literal) => {
        panic!(concat!(
            "APP_DEV_BUILD is 'false', marking this a release build, but the following build metadata environment \
             variables are unset or still hold their placeholder defaults: ",
            $names,
            ". Set them in whichever build entry point is being used, or set APP_DEV_BUILD=true if this isn't actually \
             a release build."
        ))
    };
}

/// Parses a `u32` from a string in a `const` context.
///
/// Only intended for the version components that Cargo hands us, which are always plain decimal numbers. Anything else
/// fails the build.
#[doc(hidden)]
pub const fn const_parse_u32(s: &str) -> u32 {
    match u32::from_str_radix(s, 10) {
        Ok(value) => value,
        Err(_) => panic!("version component was not a number"),
    }
}

const fn non_empty_or(value: Option<&'static str>, default: &'static str) -> &'static str {
    match value {
        Some(value) if !value.is_empty() => value,
        _ => default,
    }
}

/// Application details.
///
/// # Configuration
///
/// The name and version fields identify a specific application, so they're declared by the binary itself through
/// [`declare_app_details!`] and registered with [`set_app_details`]. The version comes from that binary's Cargo
/// manifest.
///
/// The remaining fields describe the build rather than the application. [`declare_app_details!`] captures them when
/// the calling crate compiles, from the following environment variables:
///
/// - `APP_GIT_HASH`: Git hash of the application. If this isn't set, the default value is `"unknown"`.
/// - `APP_BUILD_TIME`: Build time of the application. If this isn't set, the default value is `"0000-00-00 00:00:00"`.
/// - `APP_DEV_BUILD`: Whether the application is a development build. If this isn't set, the default value is `true`.
///
/// The build tooling sets these variables. An empty value counts as unset. Details from [`AppDetails::new`] and the
/// details of an unregistered application report the default values.
///
/// The target architecture comes from the `TARGET` environment variable that Cargo gives to the build script of this
/// crate. If this isn't set, the default value is `"unknown-arch"`.
#[derive(Serialize)]
pub struct AppDetails {
    full_name: &'static str,
    short_name: &'static str,
    identifier: &'static str,
    git_hash: &'static str,
    version: Version,
    build_time: &'static str,
    dev_build: bool,
    target_arch: &'static str,
}

impl AppDetails {
    /// Creates a new `AppDetails` from the given application identity.
    ///
    /// The Git hash, the build time, and the development build flag report their default values. Prefer
    /// [`declare_app_details!`], which captures them, and the version, in the calling crate.
    pub const fn new(
        full_name: &'static str, short_name: &'static str, identifier: &'static str, version: Version,
    ) -> Self {
        Self {
            full_name,
            short_name,
            identifier,
            version,
            git_hash: UNKNOWN_GIT_HASH,
            build_time: UNKNOWN_BUILD_TIME,
            dev_build: true,
            target_arch: TARGET_ARCH,
        }
    }

    /// Sets the build metadata from the raw values of the `APP_*` build environment variables.
    ///
    /// [`declare_app_details!`] calls this with `option_env!` values from the calling crate. A value that is `None` or
    /// empty gives the default value. Only `"false"`, in any letter case, marks a release build.
    ///
    /// # Panics
    ///
    /// Panics if `dev_build` marks a release build and the Git hash or the build time holds a placeholder. In a `const`
    /// item, the panic fails the build.
    #[doc(hidden)]
    pub const fn with_build_metadata(
        self, git_hash: Option<&'static str>, build_time: Option<&'static str>, dev_build: Option<&'static str>,
    ) -> Self {
        let git_hash = non_empty_or(git_hash, UNKNOWN_GIT_HASH);
        let build_time = non_empty_or(build_time, UNKNOWN_BUILD_TIME);
        let dev_build = match dev_build {
            Some(value) => !value.as_bytes().eq_ignore_ascii_case(b"false"),
            None => true,
        };

        if !dev_build {
            let placeholder_git_hash = matches!(git_hash.as_bytes(), b"unknown" | b"not-in-git");
            let placeholder_build_time = matches!(build_time.as_bytes().first_chunk::<10>(), Some(b"0000-00-00"));
            match (placeholder_git_hash, placeholder_build_time) {
                (true, true) => release_build_placeholder_panic!("APP_GIT_HASH, APP_BUILD_TIME"),
                (true, false) => release_build_placeholder_panic!("APP_GIT_HASH"),
                (false, true) => release_build_placeholder_panic!("APP_BUILD_TIME"),
                (false, false) => {}
            }
        }

        Self {
            git_hash,
            build_time,
            dev_build,
            ..self
        }
    }

    /// Returns the application's full name.
    ///
    /// This is typically a human-friendly/"pretty" name of the binary/executable, such as `"Agent Data Plane"`.
    ///
    /// If the application hasn't registered its details, this will return `"unknown"`.
    pub fn full_name(&self) -> &'static str {
        self.full_name
    }

    /// Returns the application's short name.
    ///
    /// This is typically a shorter version of the name of the binary/executable, such as `"Data Plane"` or `"DATAPLANE"`.
    ///
    /// If the application hasn't registered its details, this will return `"unknown"`.
    pub fn short_name(&self) -> &'static str {
        self.short_name
    }

    /// Returns the application's identifier.
    ///
    /// This is typically a very condensed form of the name of the binary/executable, like an acronym, such as `"adp"`
    /// or `"ADP"`.
    ///
    /// If the application hasn't registered its details, this will return `"unknown"`.
    pub fn identifier(&self) -> &'static str {
        self.identifier
    }

    /// Returns the Git hash used to build the application.
    ///
    /// Returns `"unknown"` if `APP_GIT_HASH` was unset at build time, or if the details don't come from
    /// [`declare_app_details!`].
    pub fn git_hash(&self) -> &'static str {
        self.git_hash
    }

    /// Returns the application's version.
    ///
    /// If the application hasn't registered its details, this will return a version equivalent to `"0.0.0"`.
    pub fn version(&self) -> &Version {
        &self.version
    }

    /// Returns the build time of the application.
    ///
    /// Returns `"0000-00-00 00:00:00"` if `APP_BUILD_TIME` was unset at build time, or if the details don't come from
    /// [`declare_app_details!`].
    pub fn build_time(&self) -> &'static str {
        self.build_time
    }

    /// Returns `true` if this application is a development build.
    ///
    /// Development builds generally encompass all local builds, and any CI builds which aren't related to versioned
    /// artifacts intended for public release.
    ///
    /// Returns `false` only if the details come from [`declare_app_details!`] and `APP_DEV_BUILD` was `false` at build
    /// time.
    pub fn is_dev_build(&self) -> bool {
        self.dev_build
    }

    /// Returns the target architecture of the application.
    ///
    /// This returns a _target triple_, which is a string that generally has _four_ components: the processor
    /// architecture (x86-64, ARM64, etc), vendor (`"apple"`, `"pc"`, etc), operating system (`"linux"`, `"windows"`,
    /// `"darwin"`, etc) and environment/ABI (`"gnu"`, `"musl"`, etc).
    ///
    /// The environment/ABI component can sometimes be omitted in scenarios where there are no meaningful distinctions
    /// for the given operating system.
    ///
    /// If the target architecture couldn't be detected, this will return `"unknown-arch"`.
    pub fn target_arch(&self) -> &'static str {
        self.target_arch
    }
}

/// A simple representation of a semantic version.
pub struct Version {
    raw: &'static str,
    major: u32,
    minor: u32,
    patch: u32,
}

impl Version {
    /// Creates a new `Version` from the given raw string and its component numbers.
    pub const fn new(raw: &'static str, major: u32, minor: u32, patch: u32) -> Self {
        Self {
            raw,
            major,
            minor,
            patch,
        }
    }

    /// Returns the raw version string.
    pub fn raw(&self) -> &'static str {
        self.raw
    }

    /// Returns the major version number.
    ///
    /// If the major version number isn't present in the version string, this will return `0`.
    pub fn major(&self) -> u32 {
        self.major
    }

    /// Returns the minor version number.
    ///
    /// If the minor version number isn't present in the version string, this will return `0`.
    pub fn minor(&self) -> u32 {
        self.minor
    }

    /// Returns the patch version number.
    ///
    /// If the patch version number isn't present in the version string, this will return `0`.
    pub fn patch(&self) -> u32 {
        self.patch
    }
}

impl Serialize for Version {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Redirect serialization entirely to the 'raw' string slice
        serializer.serialize_str(self.raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_GIT_HASH: Option<&str> = Some("abc1234");
    const REAL_BUILD_TIME: Option<&str> = Some("2026-12-01T00:00:00Z");

    fn details() -> AppDetails {
        AppDetails::new("Test Application", "test", "ta", Version::new("1.2.3", 1, 2, 3))
    }

    #[test]
    fn new_reports_default_build_metadata() {
        let details = details();
        assert_eq!(details.git_hash(), "unknown");
        assert_eq!(details.build_time(), "0000-00-00 00:00:00");
        assert!(details.is_dev_build());
        assert_eq!(details.target_arch(), env!("SALUKI_METADATA_TARGET_ARCH"));
    }

    #[test]
    fn unset_or_empty_build_metadata_gives_defaults() {
        for value in [None, Some("")] {
            let details = details().with_build_metadata(value, value, value);
            assert_eq!(details.git_hash(), "unknown");
            assert_eq!(details.build_time(), "0000-00-00 00:00:00");
            assert!(details.is_dev_build());
        }
    }

    #[test]
    fn build_metadata_comes_from_the_given_values() {
        let details = details().with_build_metadata(REAL_GIT_HASH, REAL_BUILD_TIME, Some("true"));
        assert_eq!(details.git_hash(), "abc1234");
        assert_eq!(details.build_time(), "2026-12-01T00:00:00Z");
        assert!(details.is_dev_build());
    }

    #[test]
    fn only_false_marks_a_release_build() {
        for (value, dev_build) in [
            ("false", false),
            ("FALSE", false),
            ("False", false),
            ("true", true),
            ("0", true),
        ] {
            let details = details().with_build_metadata(REAL_GIT_HASH, REAL_BUILD_TIME, Some(value));
            assert_eq!(details.is_dev_build(), dev_build, "APP_DEV_BUILD={value}");
        }
    }

    #[test]
    #[should_panic(expected = "placeholder defaults: APP_GIT_HASH, APP_BUILD_TIME.")]
    fn release_build_rejects_unset_metadata() {
        details().with_build_metadata(None, None, Some("false"));
    }

    #[test]
    #[should_panic(expected = "placeholder defaults: APP_GIT_HASH.")]
    fn release_build_rejects_a_git_hash_from_outside_git() {
        details().with_build_metadata(Some("not-in-git"), REAL_BUILD_TIME, Some("false"));
    }

    #[test]
    #[should_panic(expected = "placeholder defaults: APP_BUILD_TIME.")]
    fn release_build_rejects_the_makefile_build_time_placeholder() {
        details().with_build_metadata(REAL_GIT_HASH, Some("0000-00-00T00:00:00-00:00"), Some("false"));
    }
}
