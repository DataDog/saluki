//! Resolves the revision that a run reports.
//!
//! `panoramic run` reads the revision when it starts, so a binary that another commit built still reports the code
//! that the run tests. The first source that is set gives the revision:
//!
//! 1. `--revision`, or `PANORAMIC_REVISION`
//! 2. `--ci-commit-sha`, or `CI_COMMIT_SHA`
//! 3. the Git checkout that holds the first test directory
//!
//! A setting that is not a commit SHA gives [`UNKNOWN_REVISION`], and the sources after it stay unused.

use std::path::Path;

use saluki_error::{generic_error, ErrorContext as _, GenericError};
use tokio::process::Command;
use tracing::warn;

/// Reported when panoramic cannot tell the revision.
pub const UNKNOWN_REVISION: &str = "unknown";

/// Marks a revision whose checkout has changes that are not committed.
const DIRTY_SUFFIX: &str = "-dirty";

/// Resolves the revision of the run: a commit SHA, `-dirty` suffixed when the checkout has changes that are not
/// committed, or [`UNKNOWN_REVISION`].
///
/// An empty setting counts as unset.
pub async fn resolve(revision: Option<&str>, ci_commit_sha: Option<&str>, checkout: &Path) -> String {
    if let Some(value) = revision.filter(|value| !value.is_empty()) {
        return from_setting("--revision (PANORAMIC_REVISION)", value);
    }
    if let Some(value) = ci_commit_sha.filter(|value| !value.is_empty()) {
        return from_setting("--ci-commit-sha (CI_COMMIT_SHA)", value);
    }

    match checkout_revision(checkout).await {
        Ok(revision) => revision,
        Err(e) => {
            let error = format!("{:#}", e);
            warn!(
                checkout = %checkout.display(),
                %error,
                "Failed to read the revision of the Git checkout. Reporting an unknown revision. Set `--revision` to \
                 report a known one."
            );
            UNKNOWN_REVISION.to_string()
        }
    }
}

/// Checks a revision that a setting gives: a commit SHA, with an optional `-dirty` suffix.
fn from_setting(setting: &'static str, value: &str) -> String {
    if is_sha(value.strip_suffix(DIRTY_SUFFIX).unwrap_or(value)) {
        return value.to_string();
    }

    warn!(
        setting,
        value, "Revision setting is not a commit SHA. Reporting an unknown revision."
    );
    UNKNOWN_REVISION.to_string()
}

fn is_sha(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Reads the commit and the state of the Git checkout that holds `dir`.
///
/// A file that Git does not track makes the checkout dirty, unless Git ignores it.
async fn checkout_revision(dir: &Path) -> Result<String, GenericError> {
    let output = git(dir, &["rev-parse", "--verify", "HEAD"]).await?;
    let output = String::from_utf8_lossy(&output);
    let sha = output.trim();
    if !is_sha(sha) {
        return Err(generic_error!(
            "`git rev-parse` printed '{}', which is not a commit SHA",
            sha
        ));
    }

    // `--no-optional-locks` stops `git status` from writing the index, which another Git process can have locked.
    // `--untracked-files=normal` overrides a `status.showUntrackedFiles` setting that hides new files.
    let status = git(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
        ],
    )
    .await?;
    if status.trim_ascii().is_empty() {
        Ok(sha.to_string())
    } else {
        Ok(format!("{}{}", sha, DIRTY_SUFFIX))
    }
}

/// Runs `git` in `dir`, and returns what it prints to stdout.
///
/// The output stays in bytes, because `git status` can print file names that are not UTF-8.
async fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, GenericError> {
    let command = format!("git {}", args.join(" "));
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .with_error_context(|| format!("Failed to run `{}`", command))?;

    if !output.status.success() {
        return Err(generic_error!(
            "`{}` failed ({}): {}",
            command,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A checkout path that does not exist, so a test that reaches the checkout gets an unknown revision.
    fn missing_checkout(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("missing")
    }

    #[tokio::test]
    async fn revision_setting_outranks_the_ci_commit_and_the_checkout() {
        let dir = tempfile::tempdir().expect("temp dir should be creatable");
        let checkout = missing_checkout(&dir);

        assert_eq!(resolve(Some("abc123"), Some("def456"), &checkout).await, "abc123");
        assert_eq!(resolve(Some("abc123-dirty"), None, &checkout).await, "abc123-dirty");
    }

    #[tokio::test]
    async fn ci_commit_outranks_the_checkout() {
        let dir = tempfile::tempdir().expect("temp dir should be creatable");
        let checkout = missing_checkout(&dir);

        assert_eq!(resolve(None, Some("def456"), &checkout).await, "def456");
    }

    #[tokio::test]
    async fn empty_settings_count_as_unset() {
        let dir = tempfile::tempdir().expect("temp dir should be creatable");
        let checkout = missing_checkout(&dir);

        assert_eq!(resolve(Some(""), Some("def456"), &checkout).await, "def456");
        assert_eq!(resolve(Some(""), Some(""), &checkout).await, UNKNOWN_REVISION);
    }

    #[tokio::test]
    async fn setting_that_is_not_a_sha_reports_unknown() {
        let dir = tempfile::tempdir().expect("temp dir should be creatable");
        let checkout = missing_checkout(&dir);

        // A setting that is set decides the revision, so a bad value does not fall through to the next source.
        for value in [
            "main",
            "v1.2.3",
            " abc123",
            "-dirty",
            "main-dirty",
            "abc123-dirty-dirty",
        ] {
            assert_eq!(
                resolve(Some(value), Some("def456"), &checkout).await,
                UNKNOWN_REVISION,
                "value was: {:?}",
                value
            );
        }
        assert_eq!(resolve(None, Some("main"), &checkout).await, UNKNOWN_REVISION);
    }

    #[tokio::test]
    async fn checkout_that_git_cannot_read_reports_unknown() {
        let dir = tempfile::tempdir().expect("temp dir should be creatable");

        assert_eq!(resolve(None, None, &missing_checkout(&dir)).await, UNKNOWN_REVISION);
    }

    // The Windows CI image is not certain to have Git.
    #[cfg(unix)]
    #[tokio::test]
    async fn checkout_reports_its_commit_and_its_changes() {
        fn git_in(dir: &Path, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .expect("git should be installed");
            assert!(output.status.success(), "git {:?} failed: {:?}", args, output);
            String::from_utf8(output.stdout).expect("git output should be UTF-8")
        }

        let dir = tempfile::tempdir().expect("temp dir should be creatable");
        let repo = dir.path();
        let cases = repo.join("cases");
        std::fs::create_dir(&cases).expect("cases dir should be creatable");

        git_in(repo, &["init", "-q"]);
        assert_eq!(
            resolve(None, None, repo).await,
            UNKNOWN_REVISION,
            "a repository with no commit"
        );

        std::fs::write(repo.join(".gitignore"), "ignored.txt\n").expect(".gitignore should be writable");
        std::fs::write(cases.join("config.yaml"), "name: a\n").expect("case file should be writable");
        git_in(repo, &["add", "."]);
        git_in(
            repo,
            &[
                "-c",
                "user.name=panoramic",
                "-c",
                "user.email=panoramic@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--no-verify",
                "-m",
                "initial",
            ],
        );
        let head = git_in(repo, &["rev-parse", "HEAD"]).trim().to_string();

        assert_eq!(resolve(None, None, repo).await, head);
        assert_eq!(
            resolve(None, None, &cases).await,
            head,
            "a test directory inside the checkout"
        );

        // The settings outrank a checkout that Git can read, and a bad setting does not fall through to it.
        assert_eq!(resolve(Some("abc123"), Some("def456"), &cases).await, "abc123");
        assert_eq!(resolve(None, Some("def456"), &cases).await, "def456");
        assert_eq!(resolve(None, Some("main"), &cases).await, UNKNOWN_REVISION);

        std::fs::write(repo.join("ignored.txt"), "").expect("ignored file should be writable");
        assert_eq!(resolve(None, None, &cases).await, head, "an ignored file");

        // This Git setting hides new files from `git status`, but not from the dirty check.
        git_in(repo, &["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(repo.join("untracked.txt"), "").expect("untracked file should be writable");
        assert_eq!(
            resolve(None, None, &cases).await,
            format!("{}-dirty", head),
            "an untracked file"
        );
        std::fs::remove_file(repo.join("untracked.txt")).expect("untracked file should be removable");

        // With `core.quotePath` off, `git status` prints this file name as bytes that are not UTF-8.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;

            git_in(repo, &["config", "core.quotePath", "false"]);
            let name = repo.join(std::ffi::OsStr::from_bytes(b"latin-1-\xe9.txt"));
            std::fs::write(&name, "").expect("file with a Latin-1 name should be writable");
            assert_eq!(
                resolve(None, None, &cases).await,
                format!("{}-dirty", head),
                "a file name that is not UTF-8"
            );
            std::fs::remove_file(&name).expect("file with a Latin-1 name should be removable");
        }

        std::fs::write(cases.join("config.yaml"), "name: b\n").expect("case file should be writable");
        assert_eq!(
            resolve(None, None, &cases).await,
            format!("{}-dirty", head),
            "a modified file"
        );
    }
}
