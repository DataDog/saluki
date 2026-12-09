#!/usr/bin/env python3
"""Cache the macOS integration harness in the GitLab generic package registry.

The harness is panoramic, datadog-intake and millstone, as `make build-integration-harness-host` builds them into
`target/release/`. The cache stores the three binaries in one `tar.gz` archive, under a key that hashes these inputs:

- each tracked file of the local packages that the three binaries depend on, from the resolved graph of `cargo metadata`
- each tracked file outside those packages that their Rust sources embed with `include_bytes!`, `include_str!` or
  `include!`
- `Cargo.lock`, the root `Cargo.toml`, `rust-toolchain.toml` and `.cargo/config.toml`
- the manifest of each workspace member, because a build that selects binaries with `--bin` unifies features across the
  whole workspace
- the target triple, the profile, the binary names and `SALT`

The key hashes the Git blob of each file in the index, so it ignores changes in the working tree. `publish` refuses to
run when the working tree changes an input. The key doesn't cover environment variables such as `RUSTFLAGS`, which CI
doesn't set.

One key has two versions of the package in the registry:

- `<key>` is for all pipelines. Only a pipeline on the default branch publishes it.
- `<key>-p<pipeline ID>` is for one pipeline. A pipeline on another ref publishes it, and only that pipeline reads it.
  When the build job fails, or can't upload the harness, it publishes `failed.json` there, so that a waiting test job
  stops waiting. The `stage` of the marker is `build` when the job failed, and `publish` when only the upload failed.

A version holds the archive, named after its SHA-256, and `manifest.json`, which records the archive name, size and
SHA-256. `publish` uploads the manifest last, so a manifest always names an archive that is already in the registry.
"""

import argparse
import enum
import hashlib
import json
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import zlib
from pathlib import Path


# Bump SALT to discard every cached harness, for example when the recipe of `build-integration-harness-host` changes.
SALT = "1"
PACKAGE_NAME = "macos-integration-harness"
PROFILE = "release"
BINARIES = ("panoramic", "datadog-intake", "millstone")
ROOT_INPUTS = ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml")
MANIFEST_FILE = "manifest.json"
FAILED_FILE = "failed.json"
BUILD_STAGE = "build"
PUBLISH_STAGE = "publish"
SHA256_RE = re.compile(r"[0-9a-f]{64}")
INCLUDE_RE = re.compile(r'\binclude(?:_bytes|_str)?!\s*\(\s*"([^"\\]+)"\s*\)')
# Normal and build dependencies end up in the binaries. Dev dependencies don't.
LINKED_DEPENDENCY_KINDS = (None, "build")
REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
REFUSED_STATUSES = (401, 403)
REDIRECT_STATUSES = (301, 302, 303, 307, 308)
SMALL_FILE_TIMEOUT = 60
ARCHIVE_TIMEOUT = 300


class CacheError(Exception):
    """The harness key could not be computed, or a cached harness could not be used."""


class Fetched(enum.IntEnum):
    """The outcome of `fetch`, as the exit code of the command. argparse exits with 2 on a usage error."""

    INSTALLED = 0
    MISSING = 1
    BUILD_FAILED = 3


def run(command, cwd):
    """Run `command` in `cwd` and return its standard output."""
    result = subprocess.run(command, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if result.returncode != 0:
        raise CacheError(f"`{' '.join(command)}` failed with exit code {result.returncode}: {result.stderr.strip()}")
    return result.stdout


def warn(message):
    print(f"WARNING: {message}", file=sys.stderr)


def host_target(root, run=run):
    for line in run(["rustc", "-vV"], root).splitlines():
        if line.startswith("host: "):
            return line[len("host: "):].strip()
    raise CacheError("`rustc -vV` printed no host triple")


def load_metadata(root, target, run=run):
    command = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target]
    return json.loads(run(command, root))


def relative_to_workspace(path, metadata):
    root = Path(metadata["workspace_root"]).resolve()
    try:
        relative = Path(path).resolve().relative_to(root)
    except ValueError:
        raise CacheError(f"{path} is outside the workspace root {root}") from None
    return relative.as_posix()


def harness_package_dirs(metadata):
    """Return the directories of the local packages that the harness binaries depend on, relative to the workspace."""
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

    owners = {}
    for package_id in metadata["workspace_members"]:
        for target in packages[package_id]["targets"]:
            if "bin" in target["kind"] and target["name"] in BINARIES:
                owners[target["name"]] = package_id
    missing = [binary for binary in BINARIES if binary not in owners]
    if missing:
        raise CacheError(f"no workspace member has a binary named {', '.join(missing)}")

    seen = set()
    pending = list(owners.values())
    while pending:
        package_id = pending.pop()
        if package_id in seen:
            continue
        seen.add(package_id)
        for dependency in nodes[package_id]["deps"]:
            if any(kind["kind"] in LINKED_DEPENDENCY_KINDS for kind in dependency["dep_kinds"]):
                pending.append(dependency["pkg"])

    # `Cargo.lock` pins the registry and Git packages. A local package, including a `[patch]` target, has no source.
    return sorted(
        {
            relative_to_workspace(Path(packages[package_id]["manifest_path"]).parent, metadata)
            for package_id in seen
            if packages[package_id]["source"] is None
        }
    )


def workspace_manifests(metadata):
    packages = {package["id"]: package for package in metadata["packages"]}
    return sorted(
        relative_to_workspace(packages[package_id]["manifest_path"], metadata)
        for package_id in metadata["workspace_members"]
    )


def tracked_files(root, run=run):
    """Return the mode and blob hash of each file in the Git index, by path."""
    files = {}
    for entry in run(["git", "ls-files", "--stage", "-z"], root).split("\0"):
        if entry:
            info, path = entry.split("\t", 1)
            mode, blob, _stage = info.split(" ")
            files[path] = (mode, blob)
    return files


def is_under(path, directory):
    return directory == "." or path == directory or path.startswith(directory + "/")


def blob_texts(root, blobs):
    """Return the text of each Git blob in `blobs`, in order."""
    request = "".join(f"{blob}\n" for blob in blobs).encode("ascii")
    result = subprocess.run(["git", "cat-file", "--batch"], cwd=root, input=request, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE)
    if result.returncode != 0:
        raise CacheError(f"`git cat-file --batch` failed with exit code {result.returncode}: {result.stderr.strip()}")
    texts, offset, output = [], 0, result.stdout
    for blob in blobs:
        end = output.index(b"\n", offset)
        header = output[offset:end].split(b" ")
        if len(header) != 3 or header[1] != b"blob":
            raise CacheError(f"Git has no blob {blob}")
        start, size = end + 1, int(header[2])
        texts.append(output[start:start + size].decode("utf-8", errors="replace"))
        offset = start + size + 1
    return texts


def embedded_files(root, package_dirs, tracked):
    """Return the tracked files outside `package_dirs` that the Rust sources in `package_dirs` embed."""
    sources = [
        path for path in sorted(tracked) if path.endswith(".rs") and any(is_under(path, d) for d in package_dirs)
    ]
    embedded = set()
    for path, text in zip(sources, blob_texts(root, [tracked[path][1] for path in sources])):
        for literal in INCLUDE_RE.findall(text):
            included = posixpath.normpath(posixpath.join(posixpath.dirname(path), literal))
            # A path that isn't tracked is generated, or it's an example in a comment.
            if included in tracked and not any(is_under(included, directory) for directory in package_dirs):
                embedded.add(included)
    return sorted(embedded)


def changed_inputs(root, inputs, run=run):
    """Return the inputs that the working tree changes from the Git index, and the untracked files among them."""
    git = ["git", "--literal-pathspecs"]
    changed = run([*git, "diff", "--name-only", "-z", "--", *inputs], root).split("\0")
    untracked = run([*git, "ls-files", "--others", "--exclude-standard", "-z", "--", *inputs], root).split("\0")
    return sorted(path for path in set(changed) | set(untracked) if path)


class Key:
    """The cache key of the harness, with the lines that its digest hashes."""

    def __init__(self, target, lines, changed):
        self.lines = lines
        self.changed = changed
        self.value = f"{target}-{PROFILE}-{hashlib.sha256(''.join(lines).encode('utf-8')).hexdigest()}"


def compute_key(root, metadata, target, run=run):
    tracked = tracked_files(root, run)
    package_dirs = harness_package_dirs(metadata)
    embedded = embedded_files(root, package_dirs, tracked)
    files = set(ROOT_INPUTS) | set(workspace_manifests(metadata)) | set(embedded)
    for path in sorted(files):
        if path not in tracked:
            raise CacheError(f"the harness input {path} isn't tracked by Git")

    selected = sorted(path for path in tracked if path in files or any(is_under(path, d) for d in package_dirs))
    lines = [f"salt {SALT}\n", f"target {target}\n", f"profile {PROFILE}\n", f"binaries {' '.join(BINARIES)}\n"]
    lines += [f"{tracked[path][0]} {tracked[path][1]} {path}\n" for path in selected]
    return Key(target, lines, changed_inputs(root, package_dirs + sorted(files), run))


class Registry:
    """A package in the generic package registry of a GitLab project, which `curl` reads and writes."""

    def __init__(self, api_url, project_id, token, run=subprocess.run):
        self.base = f"{api_url.rstrip('/')}/projects/{project_id}/packages/generic/{PACKAGE_NAME}"
        self.token = token
        self.run = run

    @classmethod
    def from_environment(cls, environ):
        missing = [name for name in ("CI_API_V4_URL", "CI_PROJECT_ID", "CI_JOB_TOKEN") if not environ.get(name)]
        if missing:
            raise CacheError(f"the package registry needs {', '.join(missing)}, which isn't set")
        return cls(environ["CI_API_V4_URL"], environ["CI_PROJECT_ID"], environ["CI_JOB_TOKEN"])

    def url(self, version, name):
        return f"{self.base}/{version}/{name}"

    def get(self, version, name, destination, timeout=SMALL_FILE_TIMEOUT):
        """Download a file to `destination`. Return the HTTP status, or 0 when the request fails.

        The registry can answer with a redirect to object storage. The token goes only to the registry, so the
        download from the redirect target is a second request without it.
        """
        status, location = self.curl(["--output", str(destination), self.url(version, name)], timeout)
        if status not in REDIRECT_STATUSES or not location:
            return status
        status, _location = self.curl(["--location", "--output", str(destination), location], timeout,
                                      authenticate=False)
        return status

    def put(self, version, name, source, timeout=SMALL_FILE_TIMEOUT):
        """Upload `source` as a file. Return the HTTP status, or 0 when the request fails."""
        status, _location = self.curl(["--upload-file", str(source), "--output", os.devnull,
                                       self.url(version, name)], timeout)
        return status

    def curl(self, arguments, timeout, authenticate=True):
        """Run curl, and return the HTTP status (0 when the request fails) and the target of a redirect."""
        # The generic package registry takes a CI job token only in the `JOB-TOKEN` header. The header goes in
        # through standard input, so the token stays out of the process list.
        escaped = self.token.replace("\\", "\\\\").replace('"', '\\"')
        config = f'header = "JOB-TOKEN: {escaped}"\n' if authenticate else ""
        # A transfer that stalls fails after 30 seconds, and no retry starts after `timeout`, so a slow registry costs
        # a bounded time and the caller falls back to a local build.
        command = [
            "curl", "--silent", "--show-error", "--connect-timeout", "15", "--max-time", str(timeout),
            "--speed-limit", "65536", "--speed-time", "30", "--retry", "3", "--retry-delay", "2",
            "--retry-max-time", str(timeout), "--retry-connrefused", "--config", "-",
            "--write-out", "%{http_code} %{redirect_url}", *arguments,
        ]
        result = self.run(command, input=config, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if result.returncode != 0:
            warn(f"curl failed with exit code {result.returncode} for {arguments[-1]}: {result.stderr.strip()}")
            return 0, ""
        code, _, location = result.stdout.strip().partition(" ")
        try:
            return int(code), location.strip()
        except ValueError:
            return 0, ""


class DirectoryRegistry:
    """A local directory that stands in for the package registry, to run the cache without GitLab."""

    def __init__(self, root):
        self.root = Path(root)

    def url(self, version, name):
        return str(self.root / PACKAGE_NAME / version / name)

    def get(self, version, name, destination, timeout=None):
        source = Path(self.url(version, name))
        if not source.is_file():
            return 404
        shutil.copyfile(source, destination)
        return 200

    def put(self, version, name, source, timeout=None):
        destination = Path(self.url(version, name))
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        return 201


def pipeline_version(key, pipeline_id):
    return f"{key}-p{pipeline_id}"


def archive_member(binary):
    return f"target/{PROFILE}/{binary}"


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as file:
        for chunk in iter(lambda: file.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_manifest(text, key):
    """Return the manifest in `text` if it describes an archive for `key`, and `None` otherwise."""
    try:
        manifest = json.loads(text)
    except ValueError:
        return None
    if not isinstance(manifest, dict) or manifest.get("key") != key:
        return None
    sha256, size = manifest.get("sha256"), manifest.get("size")
    if not isinstance(sha256, str) or not SHA256_RE.fullmatch(sha256):
        return None
    if not isinstance(size, int) or isinstance(size, bool) or size <= 0:
        return None
    if manifest.get("archive") != f"harness-{sha256}.tar.gz":
        return None
    return manifest


def read_manifest(registry, version, key, scratch):
    """Return the HTTP status of the manifest of `version`, and the manifest if it is valid."""
    path = Path(scratch) / f"{version}.{MANIFEST_FILE}"
    status = registry.get(version, MANIFEST_FILE, path)
    if status != 200:
        return status, None
    manifest = parse_manifest(path.read_text(encoding="utf-8", errors="replace"), key)
    if manifest is None:
        warn(f"{registry.url(version, MANIFEST_FILE)} isn't a valid manifest for key {key}; ignoring it")
    return status, manifest


def download_archive(registry, version, manifest, scratch):
    path = Path(scratch) / manifest["archive"]
    url = registry.url(version, manifest["archive"])
    status = registry.get(version, manifest["archive"], path, ARCHIVE_TIMEOUT)
    if status != 200:
        raise CacheError(f"could not download {url} (HTTP status {status})")
    size = path.stat().st_size
    if size != manifest["size"]:
        raise CacheError(f"{url} has {size} bytes, but its manifest records {manifest['size']}")
    actual = sha256_file(path)
    if actual != manifest["sha256"]:
        raise CacheError(f"{url} has SHA-256 {actual}, but its manifest records {manifest['sha256']}")
    return path


def extract(archive, destination):
    """Write the binaries in `archive` under `destination`. Replace each file atomically."""
    expected = sorted(archive_member(binary) for binary in BINARIES)
    try:
        with tarfile.open(archive, "r:gz") as tar:
            members = tar.getmembers()
            names = sorted(member.name for member in members)
            if names != expected or not all(member.isfile() for member in members):
                raise CacheError(f"{archive} holds {names}, but a harness archive holds the files {expected}")
            for member in members:
                path = Path(destination) / member.name
                path.parent.mkdir(parents=True, exist_ok=True)
                descriptor, partial = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
                try:
                    with os.fdopen(descriptor, "wb") as output:
                        shutil.copyfileobj(tar.extractfile(member), output)
                    os.chmod(partial, 0o755)
                    os.replace(partial, path)
                finally:
                    Path(partial).unlink(missing_ok=True)
    except (tarfile.TarError, EOFError, zlib.error) as error:
        raise CacheError(f"could not read {archive}: {error}") from error


def fetch(registry, key, pipeline_id, destination, wait, poll_interval, scratch, clock=time.monotonic,
          sleep=time.sleep):
    """Install a cached harness under `destination`, and return what happened.

    Polls for up to `wait` seconds, until a version of `key` has a manifest or the build job of the pipeline publishes
    a failure marker.
    """
    versions = [key] + ([pipeline_version(key, pipeline_id)] if pipeline_id else [])
    start = clock()
    deadline = start + wait
    while True:
        for version in versions:
            status, manifest = read_manifest(registry, version, key, scratch)
            if manifest is not None:
                waited = clock() - start
                archive = download_archive(registry, version, manifest, scratch)
                extract(archive, destination)
                url = registry.url(version, manifest["archive"])
                print(f"[*] Installed the harness from {url}, after a wait of {waited:.0f} seconds")
                return Fetched.INSTALLED
            if status in REFUSED_STATUSES:
                raise CacheError(f"the registry refused {registry.url(version, MANIFEST_FILE)} (HTTP status {status})")
        if pipeline_id:
            version = pipeline_version(key, pipeline_id)
            path = Path(scratch) / FAILED_FILE
            if registry.get(version, FAILED_FILE, path) == 200:
                return report_failure(path, registry.url(version, FAILED_FILE))
        remaining = deadline - clock()
        if remaining <= 0:
            print(f"[*] The registry has no harness for key {key}, after a wait of {clock() - start:.0f} seconds")
            return Fetched.MISSING
        sleep(min(poll_interval, remaining))


def report_failure(path, url):
    """Print what the failure marker at `path` reports, and return the outcome of the fetch."""
    try:
        marker = json.loads(path.read_text(encoding="utf-8", errors="replace"))
    except ValueError:
        marker = None
    # The marker reports a failed build unless it says that only the upload failed.
    details = marker if isinstance(marker, dict) else {}
    job = details.get("job_url") or url
    if details.get("stage") == PUBLISH_STAGE:
        print(f"[*] The harness build job built the harness, but could not publish it: {job}")
        return Fetched.MISSING
    print(f"error: the harness build job of this pipeline failed, so this job has no harness: {job}", file=sys.stderr)
    print("error: fix or retry that job, and retry this job after that job passes", file=sys.stderr)
    return Fetched.BUILD_FAILED


def create_archive(binary_dir, scratch):
    """Write the harness binaries in `binary_dir` to an archive. Return its path, SHA-256 and size."""
    path = Path(scratch) / "harness.tar.gz"
    with tarfile.open(path, "w:gz", compresslevel=6) as tar:
        for binary in BINARIES:
            source = Path(binary_dir) / binary
            if not source.is_file():
                raise CacheError(f"{source} doesn't exist; run `make build-integration-harness-host` first")
            info = tar.gettarinfo(str(source), arcname=archive_member(binary))
            info.mode, info.uid, info.gid, info.uname, info.gname = 0o755, 0, 0, "", ""
            with source.open("rb") as file:
                tar.addfile(info, file)
    return path, sha256_file(path), path.stat().st_size


def publish(registry, key, version, archive, scratch, environ):
    """Upload `archive` and its manifest as `version`. Return whether both uploads succeeded."""
    path, sha256, size = archive
    name = f"harness-{sha256}.tar.gz"
    status = registry.put(version, name, path, ARCHIVE_TIMEOUT)
    if status not in (200, 201):
        warn(f"could not upload {registry.url(version, name)} (HTTP status {status})")
        return False

    manifest = {
        "key": key,
        "archive": name,
        "size": size,
        "sha256": sha256,
        "commit": environ.get("CI_COMMIT_SHA"),
        "job_url": environ.get("CI_JOB_URL"),
    }
    manifest_path = Path(scratch) / MANIFEST_FILE
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    status = registry.put(version, MANIFEST_FILE, manifest_path)
    if status not in (200, 201):
        warn(f"could not upload {registry.url(version, MANIFEST_FILE)} (HTTP status {status})")
        return False
    print(f"[*] Published the harness ({size} bytes) to {registry.url(version, name)}")
    return True


def mark_failed(registry, key, pipeline_id, stage, scratch, environ):
    """Tell a waiting test job that the harness build job of this pipeline publishes no harness.

    `stage` is `BUILD_STAGE` when the job failed, and `PUBLISH_STAGE` when only the upload failed. Returns whether the
    upload of the marker succeeded.
    """
    version = pipeline_version(key, pipeline_id)
    marker = {
        "key": key,
        "stage": stage,
        "job_url": environ.get("CI_JOB_URL"),
        "job_status": environ.get("CI_JOB_STATUS"),
    }
    path = Path(scratch) / FAILED_FILE
    path.write_text(json.dumps(marker, indent=2) + "\n", encoding="utf-8")
    status = registry.put(version, FAILED_FILE, path)
    if status not in (200, 201):
        warn(f"could not upload {registry.url(version, FAILED_FILE)} (HTTP status {status})")
        return False
    print(f"[*] Published a failure marker for the {stage} stage at {registry.url(version, FAILED_FILE)}")
    return True


def on_default_branch(environ):
    """Return whether the pipeline runs for a commit on the default branch.

    Every branch of the project is protected, so `CI_COMMIT_REF_PROTECTED` can't tell the default branch apart.
    """
    branch = environ.get("CI_COMMIT_BRANCH")
    return bool(branch) and branch == environ.get("CI_DEFAULT_BRANCH")


def publish_version(key, environ):
    """Return the version that this job publishes: the shared one on the default branch, and its own one otherwise."""
    if on_default_branch(environ):
        return key
    if not environ.get("CI_PIPELINE_ID"):
        raise CacheError("CI_PIPELINE_ID isn't set, so a job off the default branch has no version to publish")
    return pipeline_version(key, environ["CI_PIPELINE_ID"])


def open_registry(arguments, environ):
    if arguments.registry_dir:
        return DirectoryRegistry(arguments.registry_dir)
    return Registry.from_environment(environ)


def command_key(arguments, root, key, environ, scratch):
    if arguments.explain:
        sys.stderr.write("".join(key.lines))
    print(key.value)
    return 0


def command_exists(arguments, root, key, environ, scratch):
    registry = open_registry(arguments, environ)
    status, manifest = read_manifest(registry, key.value, key.value, scratch)
    if status in REFUSED_STATUSES:
        warn(f"the registry refused {registry.url(key.value, MANIFEST_FILE)} (HTTP status {status})")
    if manifest is None:
        print(f"[*] The registry has no shared harness for key {key.value}")
        return 1
    print(f"[*] The registry has a shared harness for key {key.value}")
    return 0


def command_fetch(arguments, root, key, environ, scratch):
    registry = open_registry(arguments, environ)
    pipeline_id = environ.get("CI_PIPELINE_ID")
    return int(fetch(registry, key.value, pipeline_id, root, arguments.wait, arguments.poll_interval, scratch))


def command_publish(arguments, root, key, environ, scratch):
    if key.changed:
        raise CacheError("the working tree changes the harness inputs, so the key doesn't describe the binaries")
    version = publish_version(key.value, environ)
    archive = create_archive(Path(environ.get("CARGO_TARGET_DIR") or root / "target") / PROFILE, scratch)
    try:
        registry = open_registry(arguments, environ)
    except CacheError as error:
        warn(f"could not publish the harness: {error}")
        return 0
    if not publish(registry, key.value, version, archive, scratch, environ) and environ.get("CI_PIPELINE_ID"):
        mark_failed(registry, key.value, environ["CI_PIPELINE_ID"], PUBLISH_STAGE, scratch, environ)
    return 0


def command_mark_failed(arguments, root, key, environ, scratch):
    if not environ.get("CI_PIPELINE_ID"):
        raise CacheError("CI_PIPELINE_ID isn't set, so there is no version for the failure marker")
    registry = open_registry(arguments, environ)
    mark_failed(registry, key.value, environ["CI_PIPELINE_ID"], BUILD_STAGE, scratch, environ)
    return 0


COMMANDS = {
    "key": command_key,
    "exists": command_exists,
    "fetch": command_fetch,
    "publish": command_publish,
    "mark-failed": command_mark_failed,
}


def parse_arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--registry-dir", type=Path,
                        help="use this directory as the package registry, instead of the GitLab project of the job")
    commands = parser.add_subparsers(dest="command", required=True)
    key_parser = commands.add_parser("key", help="print the cache key")
    key_parser.add_argument("--target", help="the target triple (default: the host triple of rustc)")
    key_parser.add_argument("--explain", action="store_true", help="print the lines that the key hashes to stderr")
    commands.add_parser("exists", help="exit with 0 if the registry has the shared version of the key")
    fetch_parser = commands.add_parser(
        "fetch",
        help="install a cached harness into target/release/",
        description="Install a cached harness into target/release/. Exit with 0 when it does, with 3 when the "
        "harness build job of the pipeline failed, and with 1 otherwise.",
    )
    fetch_parser.add_argument("--wait", type=float, default=0, help="seconds to wait for the build job (default: 0)")
    fetch_parser.add_argument("--poll-interval", type=float, default=10, help="seconds between polls (default: 10)")
    commands.add_parser("publish", help="upload the harness in target/release/")
    commands.add_parser("mark-failed", help="tell the test job that the harness build job failed")
    return parser.parse_args(argv)


def main(argv=None, environ=None):
    environ = os.environ if environ is None else environ
    arguments = parse_arguments(argv)
    try:
        target = getattr(arguments, "target", None) or host_target(REPOSITORY_ROOT)
        metadata = load_metadata(REPOSITORY_ROOT, target)
        root = Path(metadata["workspace_root"])
        key = compute_key(root, metadata, target)
        if key.changed and arguments.command != "mark-failed":
            warn(f"the working tree changes these harness inputs, which the key ignores: {', '.join(key.changed)}")
        with tempfile.TemporaryDirectory(prefix="harness-cache-") as scratch:
            return COMMANDS[arguments.command](arguments, root, key, environ, Path(scratch))
    except (CacheError, OSError, ValueError, KeyError) as error:
        if arguments.command == "mark-failed":
            warn(f"could not mark the harness build as failed: {error}")
            return 0
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
