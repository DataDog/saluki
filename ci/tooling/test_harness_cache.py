import contextlib
import importlib.util
import io
import json
import os
import subprocess
import tarfile
import tempfile
import unittest
import unittest.mock
from pathlib import Path


TOOLING = Path(__file__).parent
spec = importlib.util.spec_from_file_location("harness_cache", TOOLING / "harness_cache.py")
subject = importlib.util.module_from_spec(spec)
spec.loader.exec_module(subject)

# The CI variables of a pipeline on the default branch, and of one on another branch.
DEFAULT_BRANCH = {"CI_COMMIT_BRANCH": "main", "CI_DEFAULT_BRANCH": "main"}
TOPIC_BRANCH = {"CI_COMMIT_BRANCH": "topic", "CI_DEFAULT_BRANCH": "main"}


TARGET = "aarch64-apple-darwin"
KEY = f"{TARGET}-release-{'0' * 64}"
REGISTRY_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"

# A workspace with each kind of edge that the closure has to follow or skip.
FILES = {
    "Cargo.toml": "[workspace]\n",
    "Cargo.lock": "version = 4\n",
    "rust-toolchain.toml": "[toolchain]\n",
    ".cargo/config.toml": "[build]\n",
    "README.md": "not an input\n",
    "docker/run": "#!/bin/sh\n",
    "docker/unused": "not embedded\n",
    "bin/panoramic/Cargo.toml": "[package]\n",
    "bin/panoramic/src/main.rs": (
        'const RUN: &[u8] = include_bytes!(\n    "../../../docker/run"\n);\n'
        'const LOCAL: &str = include_str!("local.txt");\n'
        '// An example: include_str!("../../../README.md") and include!("missing.rs").\n'
    ),
    "bin/panoramic/src/local.txt": "inside the package\n",
    "bin/intake/Cargo.toml": "[package]\n",
    "bin/intake/src/main.rs": "fn main() {}\n",
    "bin/millstone/Cargo.toml": "[package]\n",
    "bin/millstone/src/main.rs": "fn main() {}\n",
    "lib/common/Cargo.toml": "[package]\n",
    "lib/common/src/lib.rs": "pub fn common() {}\n",
    "lib/build-helper/Cargo.toml": "[package]\n",
    "lib/build-helper/src/lib.rs": "pub fn helper() {}\n",
    "lib/test-util/Cargo.toml": "[package]\n",
    "lib/test-util/src/lib.rs": "pub fn test_util() {}\n",
    "lib/patched/Cargo.toml": "[package]\n",
    "lib/patched/src/lib.rs": "pub fn patched() {}\n",
    "lib/unrelated/Cargo.toml": "[package]\n",
    "lib/unrelated/src/lib.rs": "pub fn unrelated() {}\n",
}


def make_metadata(root):
    """Return `cargo metadata` output for the workspace in FILES, rooted at `root`."""

    def package(name, path, bins=(), source=None):
        targets = [{"name": binary, "kind": ["bin"]} for binary in bins] + [{"name": name, "kind": ["lib"]}]
        manifest = str(Path(root) / path / "Cargo.toml") if path else f"/registry/{name}/Cargo.toml"
        return {"id": f"{name}-id", "name": name, "source": source, "manifest_path": manifest, "targets": targets}

    packages = [
        package("panoramic", "bin/panoramic", ["panoramic"]),
        package("datadog-intake", "bin/intake", ["datadog-intake"]),
        package("millstone", "bin/millstone", ["millstone"]),
        package("common", "lib/common"),
        package("build-helper", "lib/build-helper"),
        package("test-util", "lib/test-util"),
        package("patched", "lib/patched"),
        package("unrelated", "lib/unrelated"),
        package("serde", None, source=REGISTRY_SOURCE),
    ]
    edges = {
        "panoramic": [("common", None), ("test-util", "dev"), ("serde", None)],
        "datadog-intake": [("common", None)],
        "common": [("build-helper", "build")],
        # A `[patch]` entry replaces a registry dependency with a local package.
        "serde": [("patched", None)],
        "unrelated": [("common", None)],
    }
    nodes = [
        {
            "id": f"{name}-id",
            "deps": [
                {"pkg": f"{dependency}-id", "dep_kinds": [{"kind": kind}]} for dependency, kind in edges.get(name, [])
            ],
        }
        for name in [package["name"] for package in packages]
    ]
    members = [package["id"] for package in packages if package["source"] is None]
    return {
        "workspace_root": str(root),
        "workspace_members": members,
        "packages": packages,
        "resolve": {"nodes": nodes},
    }


def git(root, *arguments):
    subprocess.run(["git", *arguments], cwd=root, check=True, stdout=subprocess.DEVNULL)


class WorkspaceTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        # A Git hook exports variables such as GIT_INDEX_FILE. Without this, `git add` writes to the caller's index.
        environment = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        environment["GIT_CEILING_DIRECTORIES"] = str(self.root.parent)
        patcher = unittest.mock.patch.dict(os.environ, environment, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)
        for path, contents in FILES.items():
            self.write(path, contents)
        git(self.root, "init", "--quiet")
        git(self.root, "add", "--all")
        self.metadata = make_metadata(self.root)

    def write(self, path, contents):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(contents, encoding="utf-8")

    def stage(self, path, contents):
        self.write(path, contents)
        git(self.root, "add", path)

    def key(self, target=TARGET):
        return subject.compute_key(self.root, self.metadata, target)


class ClosureTest(WorkspaceTest):
    def test_follows_normal_build_and_patched_dependencies(self):
        self.assertEqual(
            subject.harness_package_dirs(self.metadata),
            ["bin/intake", "bin/millstone", "bin/panoramic", "lib/build-helper", "lib/common", "lib/patched"],
        )

    def test_missing_binary_is_an_error(self):
        self.metadata["packages"][2]["targets"] = []
        with self.assertRaisesRegex(subject.CacheError, "millstone"):
            subject.harness_package_dirs(self.metadata)

    def test_embedded_files_are_the_tracked_files_outside_the_packages(self):
        package_dirs = subject.harness_package_dirs(self.metadata)
        tracked = subject.tracked_files(self.root)
        self.assertEqual(subject.embedded_files(self.root, package_dirs, tracked), ["README.md", "docker/run"])

    def test_workspace_manifests_cover_every_member(self):
        manifests = subject.workspace_manifests(self.metadata)
        self.assertIn("lib/unrelated/Cargo.toml", manifests)
        self.assertIn("lib/test-util/Cargo.toml", manifests)
        self.assertEqual(len(manifests), 8)


class KeyTest(WorkspaceTest):
    def test_key_is_stable_and_names_the_target_and_profile(self):
        first, second = self.key(), self.key()
        self.assertEqual(first.value, second.value)
        self.assertRegex(first.value, rf"^{TARGET}-release-[0-9a-f]{{64}}$")
        self.assertEqual(first.changed, [])

    def test_inputs_change_the_key(self):
        for path in [
            "lib/common/src/lib.rs",
            "lib/patched/src/lib.rs",
            "lib/build-helper/src/lib.rs",
            "bin/panoramic/src/local.txt",
            "docker/run",
            "Cargo.lock",
            "Cargo.toml",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "lib/unrelated/Cargo.toml",
        ]:
            with self.subTest(path=path):
                before = self.key().value
                self.stage(path, FILES[path] + "// changed\n")
                self.assertNotEqual(self.key().value, before)

    def test_other_files_leave_the_key_alone(self):
        before = self.key().value
        for path in ["lib/unrelated/src/lib.rs", "lib/test-util/src/lib.rs", "docker/unused", "docs/new.md"]:
            self.stage(path, "// changed\n")
        self.assertEqual(self.key().value, before)

    def test_target_and_salt_change_the_key(self):
        before = self.key().value
        self.assertNotEqual(self.key("x86_64-apple-darwin").value, before)
        with unittest.mock.patch.object(subject, "SALT", "test"):
            self.assertNotEqual(self.key().value, before)

    def test_working_tree_changes_are_reported_and_not_hashed(self):
        before = self.key().value
        self.write("lib/common/src/lib.rs", "// not staged\n")
        self.write("bin/panoramic/src/new.rs", "// untracked\n")
        self.write("lib/unrelated/src/lib.rs", "// not an input\n")
        key = self.key()
        self.assertEqual(key.value, before)
        self.assertEqual(key.changed, ["bin/panoramic/src/new.rs", "lib/common/src/lib.rs"])

    def test_deleted_input_is_reported(self):
        before = self.key().value
        (self.root / "bin/panoramic/src/main.rs").unlink()
        key = self.key()
        self.assertEqual(key.value, before)
        self.assertEqual(key.changed, ["bin/panoramic/src/main.rs"])

    def test_untracked_root_input_is_an_error(self):
        git(self.root, "rm", "--quiet", "--cached", ".cargo/config.toml")
        with self.assertRaisesRegex(subject.CacheError, r"\.cargo/config\.toml"):
            self.key()


class FakeCurl:
    def __init__(self, returncode=0, stdout="200 ", stderr="", responses=None):
        self.responses = list(responses or [])
        self.result = (returncode, stdout, stderr)
        self.calls = []

    def __call__(self, command, **options):
        self.calls.append((command, options))
        returncode, stdout, stderr = self.responses.pop(0) if self.responses else self.result
        return subprocess.CompletedProcess(command, returncode, stdout, stderr)


class RegistryTest(unittest.TestCase):
    def registry(self, curl, token="glcbt-secret"):
        return subject.Registry("https://gitlab.example.com/api/v4/", "42", token, run=curl)

    def test_token_goes_in_the_job_token_header_through_standard_input(self):
        curl = FakeCurl(stdout="201 ")
        status = self.registry(curl).put("v1", "manifest.json", "/tmp/manifest.json")
        self.assertEqual(status, 201)
        command, options = curl.calls[0]
        self.assertNotIn("glcbt-secret", " ".join(command))
        self.assertEqual(options["input"], 'header = "JOB-TOKEN: glcbt-secret"\n')
        base = "https://gitlab.example.com/api/v4/projects/42/packages/generic/macos-integration-harness"
        self.assertEqual(command[-1], f"{base}/v1/manifest.json")
        self.assertIn("--upload-file", command)
        self.assertNotIn("--location", command)

    def test_token_is_escaped_for_the_curl_config(self):
        curl = FakeCurl()
        self.registry(curl, token='a"b\\c').get("v1", "manifest.json", "/tmp/out")
        self.assertEqual(curl.calls[0][1]["input"], 'header = "JOB-TOKEN: a\\"b\\\\c"\n')

    def test_redirect_target_is_downloaded_without_the_token(self):
        target = "https://objects.example.com/blob?signature=1"
        curl = FakeCurl(responses=[(0, f"302 {target}", ""), (0, "200 ", "")])
        status = self.registry(curl).get("v1", "harness.tar.gz", "/tmp/out")
        self.assertEqual(status, 200)
        self.assertEqual(len(curl.calls), 2)
        self.assertNotIn("--location", curl.calls[0][0])
        command, options = curl.calls[1]
        self.assertEqual(command[-1], target)
        self.assertIn("--location", command)
        self.assertEqual(options["input"], "")

    def test_curl_failure_is_status_zero(self):
        with contextlib.redirect_stderr(io.StringIO()) as stderr:
            curl = FakeCurl(returncode=7, stdout="000", stderr="connection refused")
            status = self.registry(curl).get("v1", "f", "/x")
        self.assertEqual(status, 0)
        self.assertIn("connection refused", stderr.getvalue())

    def test_from_environment_names_missing_variables(self):
        environ = {"CI_API_V4_URL": "https://gitlab.example.com/api/v4", "CI_PROJECT_ID": "1"}
        with self.assertRaisesRegex(subject.CacheError, "CI_JOB_TOKEN"):
            subject.Registry.from_environment(environ)


class FakeClock:
    def __init__(self, on_sleep=None):
        self.now = 0.0
        self.sleeps = []
        self.on_sleep = on_sleep

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds
        if self.on_sleep:
            self.on_sleep(len(self.sleeps))


class RefusingRegistry(subject.DirectoryRegistry):
    def get(self, version, name, destination, timeout=None):
        return 403


class FailingUploadRegistry(subject.DirectoryRegistry):
    def __init__(self, root, fails):
        super().__init__(root)
        self.fails = fails

    def put(self, version, name, source, timeout=None):
        if self.fails(name):
            return 500
        return super().put(version, name, source, timeout)


class CacheTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.registry = subject.DirectoryRegistry(self.root / "registry")
        self.binaries = self.root / "build/target/release"
        self.binaries.mkdir(parents=True)
        for binary in subject.BINARIES:
            (self.binaries / binary).write_bytes(f"binary {binary}\n".encode())
        self.destination = self.root / "checkout"
        self.scratch = self.root / "scratch"
        self.scratch.mkdir()
        self.environ = {"CI_COMMIT_SHA": "abc123", "CI_JOB_URL": "https://gitlab.example.com/jobs/1"}

    def publish(self, version, registry=None):
        archive = subject.create_archive(self.binaries, self.scratch)
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return subject.publish(registry or self.registry, KEY, version, archive, self.scratch, self.environ)

    def fetch(self, pipeline_id=None, wait=0, clock=None, registry=None):
        clock = clock or FakeClock()
        with contextlib.redirect_stdout(io.StringIO()) as stdout, contextlib.redirect_stderr(io.StringIO()) as stderr:
            fetched = subject.fetch(registry or self.registry, KEY, pipeline_id, self.destination, wait, 10,
                                    self.scratch, clock=clock, sleep=clock.sleep)
        self.output = stdout.getvalue() + stderr.getvalue()
        return fetched

    def mark_failed(self, stage):
        environ = {"CI_JOB_STATUS": "failed", "CI_JOB_URL": "https://gitlab.example.com/jobs/2"}
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertTrue(subject.mark_failed(self.registry, KEY, "77", stage, self.scratch, environ))

    def assert_installed(self):
        for binary in subject.BINARIES:
            path = self.destination / "target/release" / binary
            self.assertEqual(path.read_bytes(), f"binary {binary}\n".encode())
            self.assertEqual(path.stat().st_mode & 0o777, 0o755)

    def manifest_path(self, version):
        return Path(self.registry.url(version, subject.MANIFEST_FILE))

    def test_shared_version_round_trip(self):
        self.assertTrue(self.publish(KEY))
        self.assertEqual(self.fetch(), subject.Fetched.INSTALLED)
        self.assert_installed()
        manifest = json.loads(self.manifest_path(KEY).read_text())
        self.assertEqual(manifest["commit"], "abc123")
        self.assertEqual(manifest["archive"], f"harness-{manifest['sha256']}.tar.gz")

    def test_fetch_replaces_existing_binaries(self):
        (self.destination / "target/release").mkdir(parents=True)
        (self.destination / "target/release/panoramic").write_bytes(b"stale")
        self.publish(KEY)
        self.assertEqual(self.fetch(), subject.Fetched.INSTALLED)
        self.assert_installed()

    def test_pipeline_version_is_read_only_by_its_pipeline(self):
        self.publish(subject.pipeline_version(KEY, "77"))
        self.assertEqual(self.fetch(), subject.Fetched.MISSING)
        self.assertEqual(self.fetch(pipeline_id="78"), subject.Fetched.MISSING)
        self.assertEqual(self.fetch(pipeline_id="77"), subject.Fetched.INSTALLED)
        self.assert_installed()

    def test_fetch_waits_for_the_build_job(self):
        def publish_on_second_sleep(sleeps):
            if sleeps == 2:
                self.publish(subject.pipeline_version(KEY, "77"))

        clock = FakeClock(on_sleep=publish_on_second_sleep)
        self.assertEqual(self.fetch(pipeline_id="77", wait=300, clock=clock), subject.Fetched.INSTALLED)
        self.assertEqual(clock.sleeps, [10, 10])
        self.assertIn("after a wait of 20 seconds", self.output)
        self.assert_installed()

    def test_build_failure_marker_stops_the_wait_with_an_error(self):
        self.mark_failed(subject.BUILD_STAGE)
        clock = FakeClock()
        self.assertEqual(self.fetch(pipeline_id="77", wait=300, clock=clock), subject.Fetched.BUILD_FAILED)
        self.assertEqual(clock.sleeps, [])
        self.assertIn("error: the harness build job of this pipeline failed", self.output)
        self.assertIn("https://gitlab.example.com/jobs/2", self.output)

    def test_publish_failure_marker_stops_the_wait_with_a_miss(self):
        self.mark_failed(subject.PUBLISH_STAGE)
        clock = FakeClock()
        self.assertEqual(self.fetch(pipeline_id="77", wait=300, clock=clock), subject.Fetched.MISSING)
        self.assertEqual(clock.sleeps, [])
        self.assertIn("could not publish", self.output)
        self.assertNotIn("error:", self.output)

    def test_unreadable_failure_marker_reports_a_failed_build(self):
        version = subject.pipeline_version(KEY, "77")
        for contents in ["not JSON", '["a list"]']:
            with self.subTest(contents=contents):
                marker = Path(self.registry.url(version, subject.FAILED_FILE))
                marker.parent.mkdir(parents=True, exist_ok=True)
                marker.write_text(contents)
                self.assertEqual(self.fetch(pipeline_id="77", wait=300), subject.Fetched.BUILD_FAILED)
                self.assertIn(str(marker), self.output)

    def test_manifest_wins_over_a_stale_failure_marker(self):
        self.mark_failed(subject.BUILD_STAGE)
        self.publish(subject.pipeline_version(KEY, "77"))
        self.assertEqual(self.fetch(pipeline_id="77"), subject.Fetched.INSTALLED)
        self.assert_installed()

    def test_wait_ends_at_the_deadline(self):
        clock = FakeClock()
        self.assertEqual(self.fetch(pipeline_id="77", wait=25, clock=clock), subject.Fetched.MISSING)
        self.assertEqual(clock.sleeps, [10, 10, 5])

    def test_refused_request_stops_the_wait(self):
        with self.assertRaisesRegex(subject.CacheError, "HTTP status 403"):
            self.fetch(pipeline_id="77", wait=300, registry=RefusingRegistry(self.root / "registry"))

    def test_failed_archive_upload_skips_the_manifest(self):
        registry = FailingUploadRegistry(self.root / "registry", lambda name: name.endswith(".tar.gz"))
        self.assertFalse(self.publish(KEY, registry))
        self.assertFalse(self.manifest_path(KEY).exists())

    def test_failed_manifest_upload_leaves_a_miss(self):
        registry = FailingUploadRegistry(self.root / "registry", lambda name: name == subject.MANIFEST_FILE)
        self.assertFalse(self.publish(KEY, registry))
        self.assertEqual(self.fetch(), subject.Fetched.MISSING)

    def test_manifest_for_another_key_is_ignored(self):
        self.publish(KEY)
        manifest = json.loads(self.manifest_path(KEY).read_text())
        manifest["key"] = "another"
        self.manifest_path(KEY).write_text(json.dumps(manifest))
        self.assertEqual(self.fetch(), subject.Fetched.MISSING)

    def test_archive_that_differs_from_its_manifest_is_rejected(self):
        self.publish(KEY)
        manifest = json.loads(self.manifest_path(KEY).read_text())
        archive = Path(self.registry.url(KEY, manifest["archive"]))

        archive.write_bytes(archive.read_bytes() + b"x")
        with self.assertRaisesRegex(subject.CacheError, "bytes"):
            self.fetch()

        contents = bytearray(archive.read_bytes()[:-1])
        contents[-1] ^= 0xFF
        archive.write_bytes(bytes(contents))
        with self.assertRaisesRegex(subject.CacheError, "SHA-256"):
            self.fetch()
        self.assertFalse((self.destination / "target").exists())

    def test_archive_with_other_members_is_rejected(self):
        archive = self.root / "evil.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            for name in [subject.archive_member(binary) for binary in subject.BINARIES] + ["../outside"]:
                tar.add(self.binaries / "panoramic", arcname=name)
        with self.assertRaisesRegex(subject.CacheError, "outside"):
            subject.extract(archive, self.destination)
        self.assertFalse((self.root / "outside").exists())

    def test_missing_binary_fails_the_archive(self):
        (self.binaries / "millstone").unlink()
        with self.assertRaisesRegex(subject.CacheError, "millstone"):
            subject.create_archive(self.binaries, self.scratch)

    def test_publish_version_depends_on_the_branch(self):
        self.assertEqual(subject.publish_version(KEY, {**DEFAULT_BRANCH, "CI_PIPELINE_ID": "7"}), KEY)
        self.assertEqual(subject.publish_version(KEY, {**TOPIC_BRANCH, "CI_PIPELINE_ID": "7"}),
                         f"{KEY}-p7")
        with self.assertRaisesRegex(subject.CacheError, "CI_PIPELINE_ID"):
            subject.publish_version(KEY, {})


class MainTest(unittest.TestCase):
    """Exit codes of the commands, which the CI jobs depend on."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.registry_dir = self.root / "registry"
        self.changed = []
        patches = [
            unittest.mock.patch.object(subject, "host_target", return_value=TARGET),
            unittest.mock.patch.object(subject, "load_metadata", return_value={"workspace_root": str(self.root)}),
            unittest.mock.patch.object(subject, "compute_key", side_effect=self.key),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        release = self.root / "target/release"
        release.mkdir(parents=True)
        for binary in subject.BINARIES:
            (release / binary).write_bytes(b"binary")

    def key(self, *_):
        return subject.Key(TARGET, [], self.changed)

    def main(self, *argv, environ=None, registry=True):
        prefix = ["--registry-dir", str(self.registry_dir)] if registry else []
        with contextlib.redirect_stdout(io.StringIO()) as stdout, contextlib.redirect_stderr(io.StringIO()) as stderr:
            code = subject.main(prefix + list(argv), environ if environ is not None else {})
        self.stdout, self.stderr = stdout.getvalue(), stderr.getvalue()
        return code

    def test_publish_then_exists_and_fetch(self):
        environ = dict(DEFAULT_BRANCH)
        self.assertEqual(self.main("exists", environ=environ), 1)
        self.assertEqual(self.main("publish", environ=environ), 0)
        self.assertEqual(self.main("exists", environ=environ), 0)
        self.assertEqual(self.main("fetch", environ=environ), 0)

    def test_publish_off_the_default_branch_is_not_shared(self):
        environ = {**TOPIC_BRANCH, "CI_PIPELINE_ID": "9"}
        self.assertEqual(self.main("publish", environ=environ), 0)
        self.assertEqual(self.main("exists", environ=environ), 1)
        self.assertEqual(self.main("fetch", environ={}), 1)
        self.assertEqual(self.main("fetch", environ=environ), 0)

    def test_publish_without_registry_is_a_warning(self):
        self.assertEqual(self.main("publish", environ={"CI_PIPELINE_ID": "9"}, registry=False), 0)
        self.assertIn("WARNING: could not publish the harness", self.stderr)
        self.assertNotIn("Traceback", self.stderr)

    def marker(self, pipeline_id):
        version = subject.pipeline_version(subject.Key(TARGET, [], []).value, pipeline_id)
        path = Path(subject.DirectoryRegistry(self.registry_dir).url(version, subject.FAILED_FILE))
        return json.loads(path.read_text())

    def test_failed_upload_lets_the_test_job_build_the_harness(self):
        environ = {"CI_PIPELINE_ID": "9"}
        with unittest.mock.patch.object(subject, "publish", return_value=False):
            self.assertEqual(self.main("publish", environ=environ), 0)
        self.assertEqual(self.marker("9")["stage"], subject.PUBLISH_STAGE)
        self.assertEqual(self.main("fetch", "--wait", "300", environ=environ), 1)

    def test_failed_build_fails_the_fetch(self):
        environ = {"CI_PIPELINE_ID": "9", "CI_JOB_STATUS": "failed"}
        self.assertEqual(self.main("mark-failed", environ=environ), 0)
        self.assertEqual(self.marker("9")["stage"], subject.BUILD_STAGE)
        self.assertEqual(self.main("fetch", "--wait", "300", environ=environ), 3)
        self.assertIn("error: the harness build job of this pipeline failed", self.stderr)

    def test_publish_refuses_changed_inputs(self):
        self.changed = ["lib/common/src/lib.rs"]
        self.assertEqual(self.main("publish", environ={"CI_PIPELINE_ID": "9"}), 1)
        self.assertIn("error:", self.stderr)

    def test_publish_without_binaries_is_an_error(self):
        (self.root / "target/release/panoramic").unlink()
        self.assertEqual(self.main("publish", environ={"CI_PIPELINE_ID": "9"}), 1)

    def test_fetch_without_registry_is_a_miss(self):
        self.assertEqual(self.main("fetch", environ={}, registry=False), 1)
        self.assertIn("CI_JOB_TOKEN", self.stderr)

    def test_mark_failed_never_fails_the_job(self):
        self.assertEqual(self.main("mark-failed", environ={}), 0)
        self.assertEqual(self.main("mark-failed", environ={"CI_PIPELINE_ID": "9"}, registry=False), 0)
        with unittest.mock.patch.object(subject, "load_metadata", side_effect=subject.CacheError("no cargo")):
            self.assertEqual(self.main("mark-failed", environ={"CI_PIPELINE_ID": "9"}), 0)
        self.assertIn("no cargo", self.stderr)

    def test_key_errors_fail(self):
        with unittest.mock.patch.object(subject, "load_metadata", side_effect=subject.CacheError("no cargo")):
            self.assertEqual(self.main("key"), 1)


# A stand-in `python3` that records its arguments, and exits with the code in `FAKE_<SUBCOMMAND>_CODE`.
FAKE_PYTHON = """#!/bin/sh
printf '%s\\n' "$*" >> "$FAKE_LOG"
case "$2" in
    fetch) exit "${FAKE_FETCH_CODE:-0}" ;;
    publish) exit "${FAKE_PUBLISH_CODE:-0}" ;;
esac
exit 99
"""
# A stand-in `make` that records its arguments, and exits with the code in `FAKE_BUILD_CODE`.
FAKE_MAKE = """#!/bin/sh
printf 'make %s\\n' "$*" >> "$FAKE_LOG"
exit "${FAKE_BUILD_CODE:-0}"
"""
FETCH = "ci/tooling/harness_cache.py fetch --wait {wait}"
BUILD = "make build-integration-harness-host"
PUBLISH = "ci/tooling/harness_cache.py publish"


class GetHarnessScriptTest(unittest.TestCase):
    """The commands that get-macos-harness.sh runs for each job configuration, and its exit code."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "bin").mkdir()
        python = self.root / "bin" / "python3"
        python.write_text(FAKE_PYTHON, encoding="utf-8")
        python.chmod(0o755)
        make = self.root / "bin" / "make"
        make.write_text(FAKE_MAKE, encoding="utf-8")
        make.chmod(0o755)
        self.log = self.root / "calls"

    def run_script(self, variables, codes):
        self.log.write_text("", encoding="utf-8")
        environ = {"PATH": f"{self.root / 'bin'}{os.pathsep}{os.environ['PATH']}", "FAKE_LOG": str(self.log)}
        environ.update(variables)
        environ.update({f"FAKE_{name.upper()}_CODE": str(code) for name, code in codes.items()})
        result = subprocess.run(["bash", str(TOOLING / "get-macos-harness.sh")], cwd=self.root, env=environ,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        return result.returncode, self.log.read_text(encoding="utf-8").splitlines(), result.stderr

    def test_commands_and_exit_codes(self):
        arm64 = {"HARNESS_CACHE_WAIT": "480"}
        amd64 = {"HARNESS_CACHE_WAIT": "0", "HARNESS_CACHE_PUBLISH": "true", **DEFAULT_BRANCH}
        amd64_topic = {**amd64, **TOPIC_BRANCH}
        fetch_480, fetch_0 = FETCH.format(wait=480), FETCH.format(wait=0)
        cases = [
            ("no cache", {}, {}, 0, [BUILD]),
            ("arm64 hit", arm64, {"fetch": 0}, 0, [fetch_480]),
            ("arm64 failed build job", arm64, {"fetch": 3}, 1, [fetch_480]),
            ("arm64 miss", arm64, {"fetch": 1}, 0, [fetch_480, BUILD]),
            ("arm64 failed local build", arm64, {"fetch": 1, "build": 2}, 2, [fetch_480, BUILD]),
            ("amd64 hit", amd64, {"fetch": 0}, 0, [fetch_0]),
            ("amd64 miss publishes", amd64, {"fetch": 1}, 0, [fetch_0, BUILD, PUBLISH]),
            ("amd64 failed publish", amd64, {"fetch": 1, "publish": 1}, 0, [fetch_0, BUILD, PUBLISH]),
            ("amd64 failed local build", amd64, {"fetch": 1, "build": 2}, 2, [fetch_0, BUILD]),
            ("amd64 topic branch miss", amd64_topic, {"fetch": 1}, 0, [fetch_0, BUILD]),
        ]
        for name, variables, codes, expected_code, expected_calls in cases:
            with self.subTest(name):
                code, calls, stderr = self.run_script(variables, codes)
                self.assertEqual((code, calls), (expected_code, expected_calls), stderr)
                if codes.get("publish"):
                    self.assertIn("WARNING: could not publish the harness", stderr)


if __name__ == "__main__":
    unittest.main()
