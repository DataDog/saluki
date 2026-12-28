import base64
import contextlib
import copy
import hashlib
import http.server
import importlib.util
import io
import json
import re
import sys
import tempfile
import threading
import unittest
import unittest.mock
import urllib.parse
from pathlib import Path


HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
spec = importlib.util.spec_from_file_location("agent_archive", HERE / "agent_archive.py")
subject = importlib.util.module_from_spec(spec)
spec.loader.exec_module(subject)
agent_version = subject.agent_version

from test_agent_version import make_version_file  # noqa: E402

REGISTRY = "registry.example"
STORAGE = "storage.example"
ARCHIVE = "saluki/agent-archive"
SOURCE = subject.SOURCE_REPOSITORY
CREDENTIALS = ("ci-user", "registry-secret-value")
WINDOWS_OS = "10.0.20348.4529"


def digest_of(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


class FakeRegistry:
    """An in-memory OCI registry, with blob storage on another host, and package servers.

    Blob reads redirect to the storage host, as the real registry does. The registry requires the basic credentials;
    every other host fails the test if it gets an `Authorization` header.
    """

    def __init__(self):
        self.blobs = {}
        self.links = {}
        self.manifests = {}
        self.tags = {}
        self.packages = {}
        self.requests = []
        self.uploads = {}
        self.refuse_mounts = False
        # Called with `(method, url)` before each request is served; it can raise to inject a failure.
        self.hook = lambda method, url: None

    def blob(self, repository, data):
        digest = digest_of(data)
        self.blobs[digest] = data
        self.links.setdefault(repository, set()).add(digest)
        return digest

    def manifest(self, repository, document, *tags):
        raw = json.dumps(document).encode()
        digest = digest_of(raw)
        self.manifests.setdefault(repository, {})[digest] = (document["mediaType"], raw)
        for tag in tags:
            self.tags.setdefault(repository, {})[tag] = digest
        return digest

    def image(self, repository, os_name, arch, os_version=None, layers=2, layer_type=None):
        config = {"architecture": arch, "os": os_name}
        if os_version:
            config["os.version"] = os_version
        config_raw = json.dumps(config).encode()
        layer_descriptors = []
        for n in range(layers):
            data = f"{os_name}/{arch} layer {n}".encode()
            layer_descriptors.append({
                "mediaType": layer_type or "application/vnd.docker.image.rootfs.diff.tar.gzip",
                "digest": self.blob(repository, data), "size": len(data),
            })
        return self.manifest(repository, {
            "schemaVersion": 2,
            "mediaType": subject.DOCKER_MANIFEST,
            "config": {
                "mediaType": "application/vnd.docker.container.image.v1+json",
                "digest": self.blob(repository, config_raw), "size": len(config_raw),
            },
            "layers": layer_descriptors,
        })

    def respond(self, status, headers=None, body=b""):
        return status, {key.lower(): value for key, value in (headers or {}).items()}, io.BytesIO(body)

    def transport(self, method, url, headers, body=None):
        data = body.read() if hasattr(body, "read") else body
        self.requests.append((method, url, dict(headers)))
        self.hook(method, url)
        parsed = urllib.parse.urlsplit(url)
        if parsed.netloc != REGISTRY:
            if any(name.lower() == "authorization" for name in headers):
                raise AssertionError(f"{method} {url} carried credentials to {parsed.netloc}")
            if parsed.netloc == STORAGE:
                return self.serve_storage(parsed, headers)
            if url in self.packages:
                return self.respond(200, body=self.packages[url])
            return self.respond(404, body=b"<Error><Code>NoSuchKey</Code></Error>")
        expected = "Basic " + base64.b64encode(":".join(CREDENTIALS).encode()).decode()
        if headers.get("Authorization") != expected:
            return self.respond(401, {"WWW-Authenticate": f'Basic realm="{REGISTRY}"'})
        match = re.fullmatch(r"/v2/(.+)/(manifests|blobs)/(uploads/)?(.*)", parsed.path)
        repository, kind, upload, reference = match.groups()
        query = dict(urllib.parse.parse_qsl(parsed.query))
        if kind == "manifests":
            return self.serve_manifest(method, repository, reference, headers, data)
        if upload:
            return self.serve_upload(method, repository, reference, query, data)
        if reference in self.links.get(repository, ()):
            return self.respond(307, {"Location": f"https://{STORAGE}/{reference}?X-Amz-Signature=signed"})
        return self.respond(404, body=b'{"errors":[{"code":"BLOB_UNKNOWN"}]}')

    def serve_storage(self, parsed, headers):
        data = self.blobs[parsed.path.lstrip("/")]
        if headers.get("Range") == "bytes=0-0":
            return self.respond(206, {"Content-Range": f"bytes 0-0/{len(data)}"}, data[:1])
        return self.respond(200, {"Content-Length": str(len(data))}, data)

    def serve_manifest(self, method, repository, reference, headers, data):
        stored = self.manifests.setdefault(repository, {})
        if method == "PUT":
            json.loads(data)
            digest = digest_of(data)
            stored[digest] = (headers["Content-Type"], data)
            if not reference.startswith("sha256:"):
                self.tags.setdefault(repository, {})[reference] = digest
            elif reference != digest:
                return self.respond(400, body=b'{"errors":[{"code":"DIGEST_INVALID"}]}')
            return self.respond(201, {"Docker-Content-Digest": digest})
        digest = self.tags.get(repository, {}).get(reference, reference)
        if digest not in stored:
            return self.respond(404, body=b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}')
        media_type, raw = stored[digest]
        return self.respond(200, {"Content-Type": media_type, "Docker-Content-Digest": digest}, raw)

    def serve_upload(self, method, repository, reference, query, data):
        if method == "POST":
            mount, source = query.get("mount"), query.get("from")
            if mount and not self.refuse_mounts and mount in self.links.get(source, ()):
                self.links.setdefault(repository, set()).add(mount)
                return self.respond(201)
            session = f"session-{len(self.uploads)}"
            self.uploads[session] = repository
            return self.respond(202, {"Location": f"/v2/{repository}/blobs/uploads/{session}?state=x"})
        if digest_of(data) != query["digest"]:
            return self.respond(400, body=b'{"errors":[{"code":"DIGEST_INVALID"}]}')
        self.blobs[query["digest"]] = data
        self.links.setdefault(self.uploads.pop(reference), set()).add(query["digest"])
        return self.respond(201)

    def writes(self):
        return [(method, url) for method, url, _ in self.requests if method in ("PUT", "POST", "PATCH", "DELETE")]

    def package_downloads(self):
        return [url for method, url, _ in self.requests if method == "GET" and url in self.packages]


def make_pin(fake, kind="nightly"):
    """Publish a nightly's images in the source repository and its packages; return its version file."""
    version_file = make_version_file(kind=kind) if kind == "nightly" else make_version_file(kind, "7.87.0-rc.1")
    integration = version_file["integration"]
    integration["windows"]["os_version"] = WINDOWS_OS
    integration["linux"]["platform_digests"] = {
        arch: fake.image(SOURCE, "linux", arch) for arch in agent_version.LINUX_ARCHITECTURES
    }
    windows = fake.image(SOURCE, "windows", "amd64", os_version=WINDOWS_OS)
    if kind == "nightly":
        integration["windows"]["image"] = f"datadog/agent-dev@{windows}"
    for section, arch, _ in subject.PACKAGES.values():
        urls = agent_version.package_urls(kind, integration["version"], section, arch)
        # The x86_64 DMG and the arm64 deb are pre-gate, so a nightly pin mixes locations.
        url = urls[-1] if (section, arch) in (("macos", "x86_64"), ("antithesis_debug_debs", "arm64")) else urls[0]
        data = f"{section} {arch} package".encode()
        fake.packages[subject.download_url(url)] = data
        integration[section][arch] = {"url": url, "sha256": hashlib.sha256(data).hexdigest()}
    assert agent_version.validate_version_file(version_file) == [], agent_version.validate_version_file(version_file)
    return version_file


class ArchiveTest(unittest.TestCase):
    def setUp(self):
        self.fake = FakeRegistry()
        self.sleeps = []
        stderr = contextlib.redirect_stderr(io.StringIO())
        self.stderr = stderr.__enter__()
        self.addCleanup(stderr.__exit__, None, None, None)
        self.version_file = make_pin(self.fake)
        self.pin = subject.Pin(self.version_file["integration"])
        self.work = tempfile.TemporaryDirectory()
        self.addCleanup(self.work.cleanup)

    def archive(self, credentials=CREDENTIALS):
        client = subject.Client(self.fake.transport, {REGISTRY: credentials} if credentials else None,
                                sleep=self.sleeps.append)
        return subject.Archive(subject.Registry(client, REGISTRY), ARCHIVE)

    def ensure(self, pin=None):
        return self.archive().ensure(pin or self.pin, self.work.name)

    def index(self):
        digest = self.fake.tags[ARCHIVE][self.pin.tag()]
        return json.loads(self.fake.manifests[ARCHIVE][digest][1])

    def assert_no_secret_in_output(self):
        self.assertNotIn(CREDENTIALS[1], self.stderr.getvalue())


class KeyTest(unittest.TestCase):
    def test_matches_the_key_of_the_proven_bundle(self):
        # The content of pipeline 161584503's pin, which the scratch proof archived under this key with
        # `jq -cS ... | sha256sum`.
        integration = {
            "version": "7.88.0-devel+git.946.4e79f22.pipeline.161584503",
            "git_revision": "4e79f22783397e1e21f11a3fd7da54420cec7131",
            "pipeline_id": 161584503,
            "linux": {"platform_digests": {
                "amd64": "sha256:4297af4a3fb43ec658471560bf1c6be6af5f3a2b038028b5dc6dc23b8fb14d0e",
                "arm64": "sha256:ad4a790d1b170c8f56eb7128eb4ab43e891180b3d0bb143bcc45839d3bcc120a",
            }},
            "windows": {
                "image": "datadog/agent-dev@sha256:cd0d35c4ab0583fee5dfc39462527a35ac29f2aec42fe3cb4ce2b09588613d06",
            },
            "macos": {
                "arm64": {"sha256": "db4dbb3483de552f75aacbd24e192e454b7aaffaf456f7c0f50bf22189c254b6"},
                "x86_64": {"sha256": "b022f22101bd060402f5f5fdeedd8f4b99bde2da14e9a98a3d87a1c4fbb55a35"},
            },
            "antithesis_debug_debs": {
                "amd64": {"sha256": "f1c529a063457adb5fdca63a994f0f12f3c77b2a39a4ad00eb92bb39bedee387"},
                "arm64": {"sha256": "9138c7df9ff3d3a53d6a6643951609fc81a0d4d83da00baf2cd5e9a76d8c0e5d"},
            },
        }
        for package in (*integration["macos"].values(), *integration["antithesis_debug_debs"].values()):
            package["url"] = "https://example.com/unused"
        pin = subject.Pin({"kind": "nightly", **integration})
        self.assertEqual(pin.key(), "e888517e969220f56934f5730ae9875e385163a1edf09a6b239fd74e51e6174c")

    def test_key_is_canonical_json_of_the_content(self):
        integration = make_version_file()["integration"]
        content = {
            "git_revision": integration["git_revision"],
            "linux": integration["linux"]["platform_digests"],
            "packages": {
                "deb/amd64": integration["antithesis_debug_debs"]["amd64"]["sha256"],
                "deb/arm64": integration["antithesis_debug_debs"]["arm64"]["sha256"],
                "macos/arm64": integration["macos"]["arm64"]["sha256"],
                "macos/x86_64": integration["macos"]["x86_64"]["sha256"],
            },
            "pipeline_id": integration["pipeline_id"],
            "version": integration["version"],
            "windows": integration["windows"]["image"].split("@")[1],
        }
        text = json.dumps(content, sort_keys=True, separators=(",", ":"))
        self.assertEqual(subject.Pin(integration).key(), hashlib.sha256(text.encode()).hexdigest())

    def test_pins_with_the_same_bytes_share_a_bundle(self):
        pin = make_version_file()["integration"]
        other = copy.deepcopy(pin)
        other["macos"]["arm64"]["url"] = agent_version.pregate_macos_package_url(other["version"], "arm64")
        other["built_at"] = "2026-11-17T00:00:00Z"
        other["linux"]["image"] = "datadog/agent-dev@sha256:" + "f" * 64
        other["windows"]["source_index_digest"] = None
        self.assertEqual(subject.Pin(pin).key(), subject.Pin(other).key())

    def test_any_content_change_changes_the_key(self):
        base = subject.Pin(make_version_file()["integration"]).key()
        changes = (
            lambda p: p["linux"]["platform_digests"].update(arm64="sha256:" + "9" * 64),
            lambda p: p.update(windows={**p["windows"], "image": "datadog/agent-dev@sha256:" + "9" * 64}),
            lambda p: p["antithesis_debug_debs"]["arm64"].update(sha256="9" * 64),
            lambda p: p.update(git_revision="9" * 40),
        )
        for change in changes:
            pin = make_version_file()["integration"]
            change(pin)
            self.assertNotEqual(subject.Pin(pin).key(), base)

    def test_tag_names_the_pipeline_and_the_key(self):
        pin = subject.Pin(make_version_file()["integration"])
        self.assertEqual(pin.tag(), f"nightly-98765-{pin.key()}")
        nine_digits = make_version_file(version="7.88.0-devel+git.946.4e79f22.pipeline.161584503")["integration"]
        nine_digits["pipeline_id"] = 161584503
        self.assertEqual(len(subject.Pin(nine_digits).tag()), 82)


class EnsureTest(ArchiveTest):
    def test_builds_a_complete_bundle_and_pushes_the_index_last(self):
        digest = self.ensure()

        index = self.index()
        self.assertEqual(digest, self.fake.tags[ARCHIVE][self.pin.tag()])
        self.assertEqual(index["mediaType"], subject.OCI_INDEX)
        self.assertEqual(index["annotations"], {
            "org.opencontainers.image.version": self.pin.integration["version"],
            "org.opencontainers.image.revision": self.pin.integration["git_revision"],
            "com.datadoghq.agent.pipeline_id": "98765",
        })
        images = {entry["digest"]: entry for entry in index["manifests"] if "platform" in entry}
        self.assertEqual(
            {digest: entry["platform"] for digest, entry in images.items()},
            {self.pin.image_digest(artifact): self.pin.platform(artifact) for artifact in subject.IMAGES},
        )
        self.assertEqual(self.pin.platform("windows/amd64")["os.version"], WINDOWS_OS)
        for image_digest, entry in images.items():
            self.assertEqual(self.fake.manifests[ARCHIVE][image_digest], self.fake.manifests[SOURCE][image_digest])
            self.assertEqual(entry["mediaType"], subject.DOCKER_MANIFEST)

        [packages] = [entry for entry in index["manifests"] if "artifactType" in entry]
        self.assertNotIn("platform", packages)
        manifest = json.loads(self.fake.manifests[ARCHIVE][packages["digest"]][1])
        self.assertEqual(manifest["artifactType"], subject.PACKAGES_ARTIFACT_TYPE)
        self.assertEqual(manifest["config"]["mediaType"], subject.PACKAGES_CONFIG_TYPE)
        for layer in manifest["layers"]:
            artifact = layer["annotations"][subject.ARTIFACT_ANNOTATION]
            url, sha256 = self.pin.package(artifact)
            self.assertEqual(layer["digest"], f"sha256:{sha256}")
            self.assertEqual(self.fake.blobs[layer["digest"]], self.fake.packages[subject.download_url(url)])
            self.assertEqual(layer["annotations"][subject.TITLE_ANNOTATION], Path(url).name)
        config = json.loads(self.fake.blobs[manifest["config"]["digest"]])
        self.assertEqual([entry["url"] for entry in config["files"]],
                         [self.pin.package(artifact)[0] for artifact in subject.PACKAGES])

        index_url = f"https://{REGISTRY}/v2/{ARCHIVE}/manifests/{self.pin.tag()}"
        self.assertEqual(self.fake.writes()[-1], ("PUT", index_url))
        self.assert_no_secret_in_output()

    def test_mounts_image_blobs_from_the_source(self):
        self.ensure()
        mounts = [url for method, url in self.fake.writes() if method == "POST" and "mount=" in url]
        self.assertEqual(len(mounts), 9)
        self.assertTrue(all(f"from={urllib.parse.quote(SOURCE, safe='')}" in url for url in mounts))

    def test_copies_the_bytes_when_the_registry_does_not_mount(self):
        self.fake.refuse_mounts = True
        self.ensure()
        self.assertEqual(self.archive().verify(self.pin)[0], [])

    def test_downloads_the_debug_packages_through_s3(self):
        self.ensure()
        downloads = self.fake.package_downloads()
        self.assertEqual(len(downloads), 4)
        self.assertTrue(all(urllib.parse.urlsplit(url).netloc == "s3.amazonaws.com" for url in downloads))
        self.assertIn("https://s3.amazonaws.com/apttesting.datad0g.com/datadog-agent/pipeline-98765-a7/", downloads[3])
        self.assertIn("https://s3.amazonaws.com/apt.datad0g.com/pool/d/da/", downloads[2])

    def test_reuses_a_complete_bundle_without_writing(self):
        self.ensure()
        self.fake.requests.clear()
        self.ensure()
        self.assertEqual(self.fake.writes(), [])
        self.assertEqual(self.fake.package_downloads(), [])

    def test_completes_a_partial_bundle_on_a_rerun(self):
        index_url = f"https://{REGISTRY}/v2/{ARCHIVE}/manifests/{self.pin.tag()}"

        def fail_on_the_index(method, url):
            if method == "PUT" and url == index_url:
                raise subject.ArchiveError("the job was cancelled")

        self.fake.hook = fail_on_the_index
        with self.assertRaisesRegex(subject.ArchiveError, "cancelled"):
            self.ensure()
        self.assertIn("doesn't exist", self.archive().verify(self.pin)[0][0])

        self.fake.hook = lambda method, url: None
        self.fake.requests.clear()
        self.ensure()
        self.assertEqual(self.fake.package_downloads(), [])
        self.assertEqual(self.archive().verify(self.pin)[0], [])

    def test_repairs_a_missing_index_without_upstream_artifacts(self):
        digest = self.ensure()
        del self.fake.tags[ARCHIVE][self.pin.tag()]
        del self.fake.manifests[SOURCE]
        self.fake.packages.clear()
        self.fake.requests.clear()

        self.assertEqual(self.ensure(), digest)
        self.assertEqual(self.archive().verify(self.pin), ([], digest))
        self.assertFalse([url for _, url, _ in self.fake.requests if f"/v2/{SOURCE}/" in url])

    def test_restores_a_missing_image_blob_from_the_source(self):
        digest = self.ensure()
        image = self.pin.image_digest("linux/amd64")
        layer = json.loads(self.fake.manifests[ARCHIVE][image][1])["layers"][0]["digest"]
        self.fake.links[ARCHIVE].remove(layer)

        self.assertEqual(self.ensure(), digest)
        self.assertIn(layer, self.fake.links[ARCHIVE])

    def test_repairs_a_tag_that_points_at_other_content(self):
        self.ensure()
        index = self.index()
        index["manifests"] = index["manifests"][:3]
        self.fake.manifest(ARCHIVE, index, self.pin.tag())
        self.assertIn("doesn't have 4 entries", self.archive().verify(self.pin)[0][0])

        self.ensure()
        self.assertEqual(len(self.index()["manifests"]), 4)

    def test_verify_finds_each_kind_of_damage(self):
        self.ensure()
        index = self.index()
        packages = next(entry for entry in index["manifests"] if "artifactType" in entry)
        layers = json.loads(self.fake.manifests[ARCHIVE][packages["digest"]][1])["layers"]
        windows = self.pin.image_digest("windows/amd64")
        windows_layer = json.loads(self.fake.manifests[ARCHIVE][windows][1])["layers"][0]["digest"]

        def other_platform(fake):
            entry = next(entry for entry in index["manifests"] if entry.get("digest") == windows)
            entry["platform"] = {**entry["platform"], "os.version": "10.0.20348.1"}
            fake.manifest(ARCHIVE, index, self.pin.tag())

        cases = (
            (lambda fake: fake.links[ARCHIVE].discard(layers[0]["digest"]), f"blob {layers[0]['digest']} is missing"),
            (lambda fake: fake.links[ARCHIVE].discard(windows_layer), f"windows/amd64 blob {windows_layer} is missing"),
            (lambda fake: fake.manifests[ARCHIVE].pop(windows), f"windows/amd64 manifest {windows} is missing"),
            (other_platform, "lists windows/amd64 with the platform"),
        )
        for damage, message in cases:
            with self.subTest(message=message):
                saved = copy.deepcopy((self.fake.links, self.fake.manifests, self.fake.tags))
                damage(self.fake)
                problems, _ = self.archive().verify(self.pin)
                self.assertTrue(any(message in problem for problem in problems), problems)
                self.fake.links, self.fake.manifests, self.fake.tags = saved

    def test_fails_and_names_a_package_whose_source_is_gone(self):
        url = self.pin.package("deb/arm64")[0]
        del self.fake.packages[subject.download_url(url)]
        with self.assertRaisesRegex(subject.ArchiveError, "deb/arm64: GET https://s3.amazonaws.com/apttesting.* 404"):
            self.ensure()
        self.assertNotIn(self.pin.tag(), self.fake.tags.get(ARCHIVE, {}))

    def test_fails_and_names_a_package_with_other_bytes(self):
        url = self.pin.package("macos/x86_64")[0]
        self.fake.packages[subject.download_url(url)] = b"re-signed by a retried upstream job"
        actual = hashlib.sha256(b"re-signed by a retried upstream job").hexdigest()
        expected = f"macos/x86_64 from {url} has SHA-256 {actual}"
        with self.assertRaisesRegex(subject.ArchiveError, re.escape(expected)):
            self.ensure()
        self.assertNotIn(self.pin.tag(), self.fake.tags.get(ARCHIVE, {}))
        self.assertNotIn("sha256:" + self.pin.package("macos/x86_64")[1], self.fake.links.get(ARCHIVE, set()))

    def test_fails_when_the_source_image_is_gone(self):
        digest = self.pin.image_digest("linux/arm64")
        del self.fake.manifests[SOURCE][digest]
        with self.assertRaisesRegex(subject.ArchiveError, f"linux/arm64: {REGISTRY}/{SOURCE}@{digest} doesn't exist"):
            self.ensure()

    def test_fails_on_an_image_for_another_platform(self):
        self.pin.integration["linux"]["platform_digests"]["amd64"] = self.pin.image_digest("linux/arm64")
        with self.assertRaisesRegex(subject.ArchiveError, "linux/amd64: .* is an image for .*'arm64'"):
            self.ensure()

    def test_fails_on_a_foreign_layer(self):
        foreign = "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip"
        digest = self.fake.image(SOURCE, "windows", "amd64", os_version=WINDOWS_OS, layer_type=foreign)
        self.pin.integration["windows"]["image"] = f"datadog/agent-dev@{digest}"
        with self.assertRaisesRegex(subject.ArchiveError, "windows/amd64: .* has a foreign layer"):
            self.ensure()

    def test_retries_transient_registry_failures(self):
        failures = iter([True, True])

        def flaky(method, url):
            if method == "GET" and url.endswith(f"manifests/{self.pin.tag()}") and next(failures, False):
                raise ConnectionResetError("reset by peer")

        self.fake.hook = flaky
        self.ensure()
        self.assertEqual(self.sleeps[:2], [1, 2])

    def test_fails_without_credentials(self):
        with self.assertRaisesRegex(subject.ArchiveError, "refused .*HTTP 401.* credential helper"):
            self.archive(credentials=None).ensure(self.pin, self.work.name)

    def test_sends_credentials_only_to_the_registry(self):
        self.ensure()
        with tempfile.TemporaryDirectory() as directory:
            subject.fetch(self.archive(), self.pin, "macos/arm64", Path(directory) / "agent.dmg", "archive")
        hosts = {
            urllib.parse.urlsplit(url).netloc for _, url, headers in self.fake.requests if "Authorization" in headers
        }
        self.assertEqual(hosts, {REGISTRY})
        storage = [url for _, url, _ in self.fake.requests if urllib.parse.urlsplit(url).netloc == STORAGE]
        self.assertTrue(storage)


class FetchTest(ArchiveTest):
    def setUp(self):
        super().setUp()
        self.ensure()
        self.fake.requests.clear()
        self.dest = Path(self.work.name) / "out" / "datadog-agent.dmg"

    def test_fetches_a_package_from_the_archive(self):
        subject.fetch(self.archive(), self.pin, "macos/x86_64", self.dest, "archive")
        self.assertEqual(hashlib.sha256(self.dest.read_bytes()).hexdigest(), self.pin.package("macos/x86_64")[1])
        self.assertEqual(self.fake.package_downloads(), [])

    def test_fetches_a_package_from_the_pin_url(self):
        subject.fetch(self.archive(), self.pin, "deb/arm64", self.dest, "pin")
        self.assertEqual(self.fake.package_downloads(), [subject.download_url(self.pin.package("deb/arm64")[0])])
        self.assertFalse([url for _, url, _ in self.fake.requests if REGISTRY in url])

    def interrupt_transfer(self, archive, source, artifact, stream_attempts):
        url, sha256 = self.pin.package(artifact)
        download_host = subject.download_url(url) if source == "pin" else f"https://{STORAGE}/sha256:{sha256}?"
        original = self.fake.transport

        class InterruptedBody(io.BytesIO):
            def read(self, size=-1):
                if self.tell():
                    raise ConnectionResetError("reset mid-download")
                return super().read(1)

        def transport(method, url, headers, body=None):
            status, response_headers, stream = original(method, url, headers, body)
            if method == "GET" and url.startswith(download_host) and next(stream_attempts, False):
                with stream:
                    data = stream.read()
                return status, response_headers, InterruptedBody(data)
            return status, response_headers, stream

        archive.client.transport = archive.registry.client.transport = transport

    def test_restarts_a_package_after_an_interrupted_read(self):
        artifact = "macos/arm64"
        for source in ("archive", "pin"):
            with self.subTest(source=source):
                archive = self.archive()
                self.sleeps.clear()
                self.dest.unlink(missing_ok=True)
                self.interrupt_transfer(archive, source, artifact, iter([True]))

                subject.fetch(archive, self.pin, artifact, self.dest, source)

                self.assertEqual(subject.sha256_file(self.dest), self.pin.package(artifact)[1])
                self.assertEqual(list(self.dest.parent.iterdir()), [self.dest])
                self.assertEqual(self.sleeps, [1])

    def test_names_the_package_if_every_attempt_is_interrupted(self):
        archive = self.archive()
        attempts = iter([True] * subject.PACKAGE_READ_ATTEMPTS)
        self.interrupt_transfer(archive, "archive", "macos/arm64", attempts)
        with self.assertRaisesRegex(subject.ArchiveError, "reading macos/arm64 from the archive failed after 3 attempts"):
            subject.fetch(archive, self.pin, "macos/arm64", self.dest, "archive")
        self.assertEqual(list(self.dest.parent.iterdir()), [])
        self.assertEqual(self.sleeps, [1, 2])

    def test_reuses_a_file_that_has_the_pinned_bytes(self):
        subject.fetch(self.archive(), self.pin, "macos/arm64", self.dest, "archive")
        self.fake.requests.clear()
        subject.fetch(self.archive(), self.pin, "macos/arm64", self.dest, "archive")
        self.assertEqual(self.fake.requests, [])

    def test_writes_nothing_when_the_bytes_do_not_match(self):
        sha256 = self.pin.package("macos/arm64")[1]
        self.fake.blobs[f"sha256:{sha256}"] = b"other bytes"
        with self.assertRaisesRegex(subject.ArchiveError, "macos/arm64 from the archive has SHA-256"):
            subject.fetch(self.archive(), self.pin, "macos/arm64", self.dest, "archive")
        self.assertEqual(list(self.dest.parent.iterdir()), [])

    def test_fails_when_the_archive_lacks_the_package(self):
        self.fake.links[ARCHIVE].discard("sha256:" + self.pin.package("deb/amd64")[1])
        with self.assertRaisesRegex(subject.ArchiveError, "reading blob .* HTTP 404"):
            subject.fetch(self.archive(), self.pin, "deb/amd64", self.dest, "archive")


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        self.fake = FakeRegistry()
        self.version_file = make_pin(self.fake, kind="rc")
        self.pin = subject.Pin(self.version_file["integration"])
        stderr = contextlib.redirect_stderr(io.StringIO())
        stderr.__enter__()
        self.addCleanup(stderr.__exit__, None, None, None)

    def test_uses_the_pin_without_the_registry(self):
        archive = subject.Archive(subject.Registry(subject.Client(self.fake.transport), REGISTRY), ARCHIVE)
        with tempfile.TemporaryDirectory() as directory:
            dotenv = Path(directory) / "agent.env"
            subject.write_dotenv(dotenv, archive, self.pin, None)
            self.assertEqual(dotenv.read_text(), "".join(
                f"{subject.IMAGE_VARIABLES[artifact]}={self.pin.image_reference(artifact)}\n"
                for artifact in subject.IMAGES
            ))
            self.assertEqual(subject.reference(archive, self.pin, "macos/arm64"), self.pin.package("macos/arm64")[0])
            subject.fetch(archive, self.pin, "macos/arm64", Path(directory) / "agent.dmg", "archive")
        self.assertFalse([url for _, url, _ in self.fake.requests if REGISTRY in url])
        self.assertTrue(self.pin.image_reference("linux/amd64").startswith("registry.datadoghq.com/agent@"))


class CommandTest(ArchiveTest):
    def run_command(self, *argv):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "version.json"
            path.write_text(json.dumps(self.version_file), encoding="utf-8")
            stdout = io.StringIO()
            archive = self.archive()
            with unittest.mock.patch.object(subject, "open_archive", return_value=archive):
                with contextlib.redirect_stdout(stdout):
                    code = subject.main(["--file", str(path), *argv])
            return code, stdout.getvalue(), directory

    def test_ensure_writes_the_references_of_the_archive(self):
        with tempfile.TemporaryDirectory() as directory:
            dotenv = Path(directory) / "agent-archive.env"
            code, _, _ = self.run_command("ensure", "--dotenv", str(dotenv))
            self.assertEqual(code, 0)
            lines = dotenv.read_text().splitlines()
        index = self.fake.tags[ARCHIVE][self.pin.tag()]
        self.assertEqual(lines, [
            f"AGENT_IMAGE_LINUX_AMD64={REGISTRY}/{ARCHIVE}@{self.pin.image_digest('linux/amd64')}",
            f"AGENT_IMAGE_LINUX_ARM64={REGISTRY}/{ARCHIVE}@{self.pin.image_digest('linux/arm64')}",
            f"AGENT_IMAGE_WINDOWS={REGISTRY}/{ARCHIVE}@{self.pin.image_digest('windows/amd64')}",
            f"AGENT_ARCHIVE_BUNDLE={REGISTRY}/{ARCHIVE}@{index}",
        ])

    def test_verify_fails_until_the_bundle_exists(self):
        code, _, _ = self.run_command("verify")
        self.assertEqual(code, 1)
        self.assertIn("doesn't exist", self.stderr.getvalue())
        self.ensure()
        self.assertEqual(self.run_command("verify")[0], 0)

    def test_ref_prints_archive_references(self):
        self.assertEqual(self.run_command("ref", "bundle")[1].strip(), f"{REGISTRY}/{ARCHIVE}:{self.pin.tag()}")
        sha256 = self.pin.package("deb/amd64")[1]
        self.assertEqual(self.run_command("ref", "deb/amd64")[1].strip(), f"{REGISTRY}/{ARCHIVE}@sha256:{sha256}")


class CredentialsTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.environ = {"DOCKER_CONFIG": self.directory.name}

    def write_config(self, config):
        (Path(self.directory.name) / "config.json").write_text(json.dumps(config), encoding="utf-8")

    def helper(self, stdout, returncode=0):
        calls = []

        def run(command, **kwargs):
            calls.append((command, kwargs["input"]))
            return unittest.mock.Mock(returncode=returncode, stdout=stdout, stderr="")

        return run, calls

    def test_asks_the_credential_helper_of_the_host(self):
        self.write_config({"credHelpers": {REGISTRY: "ci", "other.example": "other"}, "credsStore": "desktop"})
        run, calls = self.helper(json.dumps({"Username": "Bearer", "Secret": "jwt"}))
        self.assertEqual(subject.docker_credentials(REGISTRY, self.environ, run), ("Bearer", "jwt"))
        self.assertEqual(calls, [(["docker-credential-ci", "get"], REGISTRY)])

    def test_falls_back_to_the_credential_store_then_auths(self):
        self.write_config({"credsStore": "desktop"})
        run, calls = self.helper(json.dumps({"Username": "u", "Secret": "s"}))
        self.assertEqual(subject.docker_credentials(REGISTRY, self.environ, run), ("u", "s"))
        self.assertEqual(calls[0][0], ["docker-credential-desktop", "get"])
        self.write_config({"auths": {f"https://{REGISTRY}": {"auth": base64.b64encode(b"user:pa:ss").decode()}}})
        self.assertEqual(subject.docker_credentials(REGISTRY, self.environ, run), ("user", "pa:ss"))

    def test_has_no_credentials_without_a_configuration(self):
        self.assertIsNone(subject.docker_credentials(REGISTRY, self.environ))
        self.write_config({"credHelpers": {REGISTRY: "ci"}})
        run, _ = self.helper("credentials not found in native keychain\n", returncode=1)
        self.assertIsNone(subject.docker_credentials(REGISTRY, self.environ, run))

    def test_fails_without_showing_what_the_helper_printed(self):
        self.write_config({"credHelpers": {REGISTRY: "ci"}})
        run, _ = self.helper("partial-secret-output", returncode=2)
        with self.assertRaises(subject.ArchiveError) as raised:
            subject.docker_credentials(REGISTRY, self.environ, run)
        self.assertIn("exit code 2", str(raised.exception))
        self.assertNotIn("partial-secret-output", str(raised.exception))

        def missing(command, **kwargs):
            raise FileNotFoundError(command[0])

        with self.assertRaisesRegex(subject.ArchiveError, "docker-credential-ci .* isn't installed"):
            subject.docker_credentials(REGISTRY, self.environ, missing)


class DownloadUrlTest(unittest.TestCase):
    def test_routes_the_apt_hosts_through_s3(self):
        deb = "/pool/d/da/datadog-agent-dbg_7.88.0~devel.git.1-1_amd64.deb"
        self.assertEqual(subject.download_url(f"https://apt.datad0g.com{deb}"),
                         f"https://s3.amazonaws.com/apt.datad0g.com{deb}")
        self.assertEqual(subject.download_url(f"https://apttesting.datad0g.com/datadog-agent/pipeline-1-a7{deb}"),
                         f"https://s3.amazonaws.com/apttesting.datad0g.com/datadog-agent/pipeline-1-a7{deb}")
        for url in (f"https://apt.datadoghq.com{deb}", "https://s3.amazonaws.com/dd-agent-macostesting/a.dmg"):
            self.assertEqual(subject.download_url(url), url)


class WireTest(unittest.TestCase):
    """Runs the client against real HTTP servers: a registry, and storage on another port, so another host."""

    def setUp(self):
        self.seen = []
        blob = b"blob bytes"
        self.digest = digest_of(blob)
        seen = self.seen

        def server(handler_methods):
            handler = type("Handler", (http.server.BaseHTTPRequestHandler,), {
                **handler_methods, "log_message": lambda *args: None,
            })
            httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            self.addCleanup(httpd.server_close)
            self.addCleanup(httpd.shutdown)
            return f"127.0.0.1:{httpd.server_address[1]}"

        def storage_get(handler):
            seen.append(("storage", handler.path, handler.headers.get("Authorization")))
            if handler.headers.get("Range") == "bytes=0-0":
                handler.send_response(206)
                handler.send_header("Content-Range", f"bytes 0-0/{len(blob)}")
                handler.send_header("Content-Length", "1")
                handler.end_headers()
                handler.wfile.write(blob[:1])
            else:
                handler.send_response(200)
                handler.send_header("Content-Length", str(len(blob)))
                handler.end_headers()
                handler.wfile.write(blob)

        storage = server({"do_GET": storage_get})
        expected = "Basic " + base64.b64encode(b"user:secret").decode()

        def registry_get(handler):
            seen.append(("registry", handler.path, handler.headers.get("Authorization")))
            if handler.headers.get("Authorization") != expected:
                handler.send_response(401)
                handler.send_header("WWW-Authenticate", 'Bearer realm="https://auth.example/token"')
                handler.send_header("Content-Length", "0")
                handler.end_headers()
                return
            handler.send_response(307)
            handler.send_header("Location", f"http://{storage}/data/{self.digest}?signature=abc")
            handler.send_header("Content-Length", "0")
            handler.end_headers()

        self.host = server({"do_GET": registry_get})
        stderr = contextlib.redirect_stderr(io.StringIO())
        stderr.__enter__()
        self.addCleanup(stderr.__exit__, None, None, None)

    def registry(self, credentials=("user", "secret")):
        client = subject.Client(credentials={self.host: credentials} if credentials else None, sleep=lambda _: None)
        return subject.Registry(client, self.host, scheme="http")

    def test_follows_the_storage_redirect_without_credentials(self):
        registry = self.registry()
        self.assertEqual(registry.blob_size("saluki/agent-archive", self.digest), len(b"blob bytes"))
        with registry.open_blob("saluki/agent-archive", self.digest) as stream:
            self.assertEqual(stream.read(), b"blob bytes")
        self.assertEqual([(where, auth is not None) for where, _, auth in self.seen],
                         [("registry", True), ("storage", False), ("registry", True), ("storage", False)])

    def test_reports_a_refusal_without_credentials(self):
        with self.assertRaisesRegex(subject.ArchiveError, "refused .*HTTP 401"):
            self.registry(credentials=None).blob_size("saluki/agent-archive", self.digest)

    def test_refuses_a_redirect_from_https_to_http(self):
        def transport(method, url, headers, body=None):
            return 307, {"location": "http://storage.example/blob"}, io.BytesIO()

        client = subject.Client(transport)
        with self.assertRaisesRegex(subject.ArchiveError, "isn't HTTPS"):
            client.request("GET", "https://registry.example/v2/x/blobs/sha256:1")

    def test_upload_location_stays_on_the_registry_origin(self):
        registry = subject.Registry(subject.Client(), "registry.example")
        location = "/v2/x/blobs/uploads/123"
        self.assertEqual(registry.upload_location({"location": location}, "upload"), f"https://registry.example{location}")
        with self.assertRaisesRegex(subject.ArchiveError, "no upload location"):
            registry.upload_location({}, "upload")
        for origin in ("http://registry.example", "https://another.example"):
            with self.subTest(origin=origin), self.assertRaisesRegex(subject.ArchiveError, "outside the registry origin"):
                registry.upload_location({"location": origin + location}, "upload")


if __name__ == "__main__":
    unittest.main()
