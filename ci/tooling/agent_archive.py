#!/usr/bin/env python3
"""Keep Saluki's own copy of the Agent nightly that `.datadog-agent-version.json` pins.

A nightly pin can name pre-gate packages, which the Agent's buckets delete 30 days after the build, and images that the
Agent CI's registry deletes once they're old and unused. So CI copies every artifact of a nightly pin into one bundle in
the archive, and the CI jobs that use the Agent read the copy. Local builds use the pin's public sources, and can read
the archive on request.

A bundle is one OCI image index, under the tag `nightly-<pipeline>-<key>`, with four entries:

- the pin's `linux/amd64`, `linux/arm64` and `windows/amd64` image manifests, copied byte for byte from the Agent CI's
  copy of the nightly, so they keep their digests
- one OCI manifest whose layers are the four package files as they are, so each layer digest is the pin's SHA-256

The key is a SHA-256 over the pin's content: the version, revision and pipeline, and the digest or SHA-256 of each
artifact. Pins with the same bytes share a bundle, whatever package locations they record. Consumers pull by digest,
and the tag only marks a complete bundle, so the index goes last.

Commands:

- `ensure --dotenv <path>`: verify the bundle; build it if it's missing or wrong, and verify it again. Write the image
  references that CI uses to the dotenv file.
- `verify`: check the bundle against the pin, read-only.
- `ref <artifact>`: print the reference of an artifact, such as `linux/amd64` or `macos/arm64`, or of the `bundle`.
- `fetch <package> <dest>`: download a package from the archive, or with `--source pin` from the pin's URL, and check
  its SHA-256.

RC and stable pins aren't archived. For them, `ensure` and `verify` succeed without the registry, `ref` prints the
pin's own reference, and `fetch` downloads the pin's URL.

The registry gets the credentials that the Docker credential helper of its host gives, as basic authentication. Only
that host gets them: blob reads redirect to storage on other hosts, and those requests carry no credentials.
"""

import argparse
import base64
import concurrent.futures
import hashlib
import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import agent_version  # noqa: E402


ARCHIVE = "registry.ddbuild.io/saluki/agent-archive"
# The Agent CI's copy of its nightly images, with the same digests as Docker Hub. The archive must be in the same
# registry, so that the registry mounts the image blobs instead of copying them.
SOURCE_REPOSITORY = "ci/datadog-agent/agent-nightly"

OCI_INDEX = "application/vnd.oci.image.index.v1+json"
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
DOCKER_MANIFEST = "application/vnd.docker.distribution.manifest.v2+json"
DOCKER_MANIFEST_LIST = "application/vnd.docker.distribution.manifest.list.v2+json"
IMAGE_MANIFEST_TYPES = (OCI_MANIFEST, DOCKER_MANIFEST)
PACKAGES_ARTIFACT_TYPE = "application/vnd.datadog.saluki.agent-packages.v1"
PACKAGES_CONFIG_TYPE = "application/vnd.datadog.saluki.agent-packages.config.v1+json"
TITLE_ANNOTATION = "org.opencontainers.image.title"
# Both DMGs have the same file name, so each layer also names its artifact.
ARTIFACT_ANNOTATION = "com.datadoghq.saluki.agent-artifact"
VERSION_ANNOTATION = "org.opencontainers.image.version"
REVISION_ANNOTATION = "org.opencontainers.image.revision"
PIPELINE_ANNOTATION = "com.datadoghq.agent.pipeline_id"

IMAGES = ("linux/amd64", "linux/arm64", "windows/amd64")
# Each package artifact, as `(section, arch, media type)`.
PACKAGES = {
    "macos/arm64": ("macos", "arm64", "application/x-apple-diskimage"),
    "macos/x86_64": ("macos", "x86_64", "application/x-apple-diskimage"),
    "deb/amd64": ("antithesis_debug_debs", "amd64", "application/vnd.debian.binary-package"),
    "deb/arm64": ("antithesis_debug_debs", "arm64", "application/vnd.debian.binary-package"),
}
# The dotenv variable of each image reference that `ensure` writes.
IMAGE_VARIABLES = {
    "linux/amd64": "AGENT_IMAGE_LINUX_AMD64",
    "linux/arm64": "AGENT_IMAGE_LINUX_ARM64",
    "windows/amd64": "AGENT_IMAGE_WINDOWS",
}

# The GitLab CI egress proxy refuses these hosts, but allows s3.amazonaws.com, which serves the same objects
# path-style from the buckets behind them.
S3_ROUTED_HOSTS = ("apt.datad0g.com", "apttesting.datad0g.com")

RETRY_STATUSES = {429, 500, 502, 503, 504}
TRANSIENT_ERRORS = (urllib.error.URLError, http.client.HTTPException, socket.timeout, ConnectionError, TimeoutError)
REDIRECT_STATUSES = {301, 302, 303, 307, 308}
CHUNK_SIZE = 1 << 20
CHECK_WORKERS = 8
PACKAGE_READ_ATTEMPTS = 3


class ArchiveError(Exception):
    """The archive or a source can't be used; the command fails."""


def log(message):
    print(f"[agent-archive] {message}", file=sys.stderr)


def sha256_digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def canonical_json(document):
    return json.dumps(document, sort_keys=True, separators=(",", ":")).encode()


class Pin:
    """The archive's view of the `integration` section of a version file."""

    def __init__(self, integration):
        self.integration = integration
        self.kind = integration["kind"]

    @property
    def archived(self):
        return self.kind == "nightly"

    def image_digest(self, artifact):
        if artifact == "windows/amd64":
            return self.integration["windows"]["image"].split("@", 1)[1]
        return self.integration["linux"]["platform_digests"][artifact.split("/")[1]]

    def image_reference(self, artifact):
        """Return the pin's own reference of an image: the Linux index, or the Windows image."""
        return self.integration["windows" if artifact == "windows/amd64" else "linux"]["image"]

    def package(self, artifact):
        """Return `(url, sha256)` of a package."""
        section, arch, _ = PACKAGES[artifact]
        entry = self.integration[section][arch]
        return entry["url"], entry["sha256"]

    def key(self):
        """Return the bundle key: a SHA-256 over the canonical JSON of the pin's content."""
        content = {
            "version": self.integration["version"],
            "git_revision": self.integration["git_revision"],
            "pipeline_id": self.integration["pipeline_id"],
            "linux": self.integration["linux"]["platform_digests"],
            "windows": self.image_digest("windows/amd64"),
            "packages": {artifact: self.package(artifact)[1] for artifact in PACKAGES},
        }
        return hashlib.sha256(canonical_json(content)).hexdigest()

    def tag(self):
        return f"nightly-{self.integration['pipeline_id']}-{self.key()}"

    def platform(self, artifact):
        os_name, arch = artifact.split("/")
        platform = {"architecture": arch, "os": os_name}
        if os_name == "windows":
            platform["os.version"] = self.integration["windows"]["os_version"]
        return platform

    def annotations(self):
        return {
            VERSION_ANNOTATION: self.integration["version"],
            REVISION_ANNOTATION: self.integration["git_revision"],
            PIPELINE_ANNOTATION: str(self.integration["pipeline_id"]),
        }


def download_url(url):
    """Return the URL to download a package from; it serves the same object as `url`."""
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme == "https" and parsed.netloc in S3_ROUTED_HOSTS:
        return f"https://s3.amazonaws.com/{parsed.netloc}{parsed.path}"
    return url


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Return redirects to the caller, which decides where credentials go."""

    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def urllib_transport(method, url, headers, body=None):
    """Send one request; return `(status, headers, stream)`, where `headers` has lowercase names."""
    request = urllib.request.Request(url, data=body, method=method, headers=headers)
    try:
        response = OPENER.open(request, timeout=120)
    except urllib.error.HTTPError as error:
        return error.code, {key.lower(): value for key, value in error.headers.items()}, error
    return response.status, {key.lower(): value for key, value in response.headers.items()}, response


class Client:
    """HTTP client that retries transient failures, and sends credentials only to the host they belong to."""

    def __init__(self, transport=urllib_transport, credentials=None, attempts=5, sleep=time.sleep):
        self.transport = transport
        # `{host: (username, secret)}`.
        self.credentials = credentials or {}
        self.attempts = attempts
        self.sleep = sleep

    def headers_for(self, url, headers):
        headers = dict(headers or {})
        credentials = self.credentials.get(urllib.parse.urlsplit(url).netloc)
        if credentials:
            token = base64.b64encode(f"{credentials[0]}:{credentials[1]}".encode()).decode()
            headers["Authorization"] = f"Basic {token}"
        return headers

    def send(self, method, url, headers=None, body=None):
        """Send a request, retrying 429, 5xx and network errors; return `(status, headers, stream)`.

        `body` is bytes, or a function that opens a new stream for each attempt.
        """
        delay = 1
        for attempt in range(1, self.attempts + 1):
            stream = None
            try:
                data = body() if callable(body) else body
                try:
                    status, response_headers, stream = self.transport(method, url, self.headers_for(url, headers), data)
                finally:
                    if callable(body) and hasattr(data, "close"):
                        data.close()
                if status not in RETRY_STATUSES:
                    return status, response_headers, stream
                problem = f"HTTP {status}"
                stream.close()
            except TRANSIENT_ERRORS as error:
                problem = f"{type(error).__name__}: {error}"
            if attempt == self.attempts:
                raise ArchiveError(f"{method} {redact(url)} failed after {attempt} attempts: {problem}")
            log(f"{method} {redact(url)}: {problem}; retrying in {delay}s")
            self.sleep(delay)
            delay *= 2
        raise AssertionError("unreachable")

    def request(self, method, url, headers=None, body=None):
        """Send a request and follow redirects of GET and HEAD; return `(status, headers, stream, final URL)`.

        A redirect can't downgrade from HTTPS. Credentials go only to their own host, by `headers_for`.
        """
        for _ in range(5):
            status, response_headers, stream = self.send(method, url, headers, body)
            if method not in ("GET", "HEAD") or status not in REDIRECT_STATUSES:
                return status, response_headers, stream, url
            stream.close()
            location = response_headers.get("location")
            if not location:
                raise ArchiveError(f"{method} {redact(url)} redirected without a location")
            target = urllib.parse.urljoin(url, location)
            if urllib.parse.urlsplit(url).scheme == "https" and urllib.parse.urlsplit(target).scheme != "https":
                raise ArchiveError(f"{method} {redact(url)} redirected to {redact(target)}, which isn't HTTPS")
            url = target
        raise ArchiveError(f"{method} {redact(url)} redirected too many times")


def redact(url):
    """Return a URL without its query, which can hold a storage signature."""
    parsed = urllib.parse.urlsplit(url)
    return urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, parsed.path, "", ""))


def read_error(stream):
    """Return the start of an error response body, for an error message."""
    try:
        return stream.read(300).decode("utf-8", "replace").strip()
    finally:
        stream.close()


class Manifest:
    def __init__(self, digest, media_type, raw):
        self.digest = digest
        self.raw = raw
        try:
            self.document = json.loads(raw)
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise ArchiveError(f"manifest {digest} isn't JSON: {error}") from error
        if not isinstance(self.document, dict):
            raise ArchiveError(f"manifest {digest} isn't a JSON object")
        self.media_type = self.document.get("mediaType") or media_type

    def blobs(self):
        """Return the config and layer descriptors of an image manifest."""
        layers = self.document.get("layers")
        config = self.document.get("config")
        if not isinstance(config, dict) or not isinstance(layers, list):
            raise ArchiveError(f"manifest {self.digest} isn't a single-platform image manifest")
        return [config, *layers]


class Registry:
    """Client for the OCI distribution API of one registry host."""

    def __init__(self, client, host, scheme="https"):
        self.client = client
        self.host = host
        self.scheme = scheme

    def url(self, repository, path):
        return f"{self.scheme}://{self.host}/v2/{repository}/{path}"

    def check_status(self, status, stream, what, expected):
        if status == 401:
            stream.close()
            raise ArchiveError(
                f"{self.host} refused {what} (HTTP 401). Give the Docker client credentials for {self.host}: CI images "
                "have a credential helper, and Datadog engineers can use the ddtool credential helper."
            )
        if status not in expected:
            raise ArchiveError(f"{what} returned HTTP {status}: {read_error(stream)}")

    def manifest(self, repository, reference):
        """Return the manifest of a tag or digest, or `None` if it doesn't exist."""
        accept = ", ".join((OCI_INDEX, DOCKER_MANIFEST_LIST, OCI_MANIFEST, DOCKER_MANIFEST))
        what = f"{self.host}/{repository}:{reference}"
        status, headers, stream, _ = self.client.request(
            "GET", self.url(repository, f"manifests/{reference}"), {"Accept": accept}
        )
        if status == 404:
            stream.close()
            return None
        self.check_status(status, stream, f"reading manifest {what}", (200,))
        with stream:
            raw = stream.read()
        digest = sha256_digest(raw)
        if reference.startswith("sha256:") and digest != reference:
            raise ArchiveError(f"{what} returned a manifest with digest {digest}")
        if headers.get("docker-content-digest", digest) != digest:
            raise ArchiveError(f"{what} returned a manifest that doesn't match its Docker-Content-Digest")
        return Manifest(digest, headers.get("content-type", "").split(";")[0], raw)

    def blob_size(self, repository, digest):
        """Return the size of a blob, or `None` if it doesn't exist.

        Blob reads redirect to storage URLs that are signed for GET, so the size comes from a one-byte range read.
        """
        what = f"reading blob {self.host}/{repository}@{digest}"
        status, headers, stream, _ = self.client.request(
            "GET", self.url(repository, f"blobs/{digest}"), {"Range": "bytes=0-0"}
        )
        if status == 404:
            stream.close()
            return None
        self.check_status(status, stream, what, (200, 206))
        # A server that ignores the range sends the whole blob; don't read it.
        stream.close()
        if status == 206:
            total = headers.get("content-range", "").rpartition("/")[2]
        else:
            total = headers.get("content-length", "")
        if not total.isdigit():
            raise ArchiveError(f"{what} returned no size")
        return int(total)

    def open_blob(self, repository, digest):
        """Return a stream of a blob's bytes."""
        status, _, stream, _ = self.client.request("GET", self.url(repository, f"blobs/{digest}"))
        self.check_status(status, stream, f"reading blob {self.host}/{repository}@{digest}", (200,))
        return stream

    def read_blob(self, repository, digest, limit=1 << 20):
        """Return the bytes of a small blob, such as an image config, after checking its digest."""
        with self.open_blob(repository, digest) as stream:
            data = stream.read(limit + 1)
        if len(data) > limit or sha256_digest(data) != digest:
            raise ArchiveError(f"blob {self.host}/{repository}@{digest} doesn't match its digest")
        return data

    def upload_location(self, headers, what):
        target = headers.get("location")
        if not target:
            raise ArchiveError(f"{what} returned no upload location")
        location = urllib.parse.urljoin(f"{self.scheme}://{self.host}/", target)
        origin = urllib.parse.urlsplit(location)
        if (origin.scheme, origin.netloc) != (self.scheme, self.host):
            raise ArchiveError(f"{what} returned an upload location outside the registry origin, {redact(location)}")
        return location

    def start_upload(self, repository, digest, mount_from=None):
        """Start a blob upload; return `None` if the registry mounted the blob from `mount_from` instead."""
        query = {"mount": digest, "from": mount_from} if mount_from else {}
        url = self.url(repository, "blobs/uploads/") + (f"?{urllib.parse.urlencode(query)}" if query else "")
        what = f"starting an upload of {digest} to {self.host}/{repository}"
        status, headers, stream = self.client.send("POST", url)
        if status == 201 and mount_from:
            stream.close()
            return None
        self.check_status(status, stream, what, (202,))
        stream.close()
        return self.upload_location(headers, what)

    def finish_upload(self, location, digest, size, open_body):
        separator = "&" if "?" in location else "?"
        url = f"{location}{separator}{urllib.parse.urlencode({'digest': digest})}"
        headers = {"Content-Type": "application/octet-stream", "Content-Length": str(size)}
        status, _, stream = self.client.send("PUT", url, headers, open_body)
        self.check_status(status, stream, f"uploading {digest} to {self.host}", (201,))
        stream.close()

    def push_blob(self, repository, digest, size, open_body, mount_from=None):
        """Mount or upload a blob. `open_body` opens a new stream of its bytes for each attempt."""
        for attempt in range(1, 4):
            location = self.start_upload(repository, digest, mount_from)
            if location is None:
                return
            if mount_from:
                log(f"the registry didn't mount {digest} from {mount_from}; copying its bytes")
            try:
                self.finish_upload(location, digest, size, open_body)
                return
            except ArchiveError:
                if attempt == 3:
                    raise
                log(f"uploading {digest} failed; starting the upload again")

    def put_manifest(self, repository, reference, media_type, raw):
        what = f"pushing manifest {self.host}/{repository}:{reference}"
        status, headers, stream = self.client.send(
            "PUT", self.url(repository, f"manifests/{reference}"), {"Content-Type": media_type}, raw
        )
        self.check_status(status, stream, what, (201,))
        stream.close()
        if headers.get("docker-content-digest", sha256_digest(raw)) != sha256_digest(raw):
            raise ArchiveError(f"{what} stored another digest, {headers.get('docker-content-digest')}")


def split_reference(repository):
    """Return `(host, repository)` of a repository such as `registry.ddbuild.io/saluki/agent-archive`."""
    host, _, path = repository.partition("/")
    if not path or ("." not in host and ":" not in host):
        raise ArchiveError(f"{repository} doesn't name a registry host and a repository")
    return host, path


class Archive:
    """The bundles in one archive repository, and the source that they're copied from."""

    def __init__(self, registry, repository, source_repository=SOURCE_REPOSITORY, client=None):
        self.registry = registry
        self.repository = repository
        self.source_repository = source_repository
        # Downloads of the pin's packages carry no registry credentials.
        self.client = client or Client(registry.client.transport, sleep=registry.client.sleep)

    def reference(self, digest):
        return f"{self.registry.host}/{self.repository}@{digest}"

    def check_blobs(self, descriptors, what):
        """Return a problem for each descriptor whose blob is missing or has another size."""

        def check(descriptor):
            digest, size = descriptor.get("digest"), descriptor.get("size")
            found = self.registry.blob_size(self.repository, digest)
            if found is None:
                return f"{what} blob {digest} is missing"
            if found != size:
                return f"{what} blob {digest} has {found} bytes, not {size}"
            return None

        with concurrent.futures.ThreadPoolExecutor(CHECK_WORKERS) as pool:
            return [problem for problem in pool.map(check, descriptors) if problem]

    def verify(self, pin):
        """Return `(problems, index digest)` for the pin's bundle. No problems means that it's complete."""
        tag = pin.tag()
        index = self.registry.manifest(self.repository, tag)
        if index is None:
            return [f"{self.registry.host}/{self.repository}:{tag} doesn't exist"], None
        problems = []
        document = index.document
        if index.media_type != OCI_INDEX:
            return [f"{tag} is a {index.media_type}, not an OCI index"], index.digest
        if document.get("annotations") != pin.annotations():
            problems.append(f"{tag} has the annotations {document.get('annotations')}, not {pin.annotations()}")
        entries = document.get("manifests")
        if not isinstance(entries, list) or len(entries) != len(IMAGES) + 1:
            return problems + [f"{tag} doesn't have {len(IMAGES) + 1} entries"], index.digest

        for artifact in IMAGES:
            digest = pin.image_digest(artifact)
            matches = [entry for entry in entries if isinstance(entry, dict) and entry.get("digest") == digest]
            if len(matches) != 1:
                problems.append(f"{tag} doesn't list {artifact} {digest} once")
                continue
            if matches[0].get("platform") != pin.platform(artifact):
                problems.append(f"{tag} lists {artifact} with the platform {matches[0].get('platform')}")
            problems += self.verify_manifest(matches[0], artifact, self.verify_image)

        packages = [entry for entry in entries if isinstance(entry, dict) and entry.get("artifactType")]
        if len(packages) != 1 or packages[0].get("artifactType") != PACKAGES_ARTIFACT_TYPE:
            problems.append(f"{tag} doesn't list one {PACKAGES_ARTIFACT_TYPE} manifest")
        else:
            problems += self.verify_manifest(
                packages[0], "packages", lambda manifest, _: self.verify_packages(manifest, pin)
            )
        return problems, index.digest

    def verify_manifest(self, descriptor, what, check):
        manifest = self.registry.manifest(self.repository, descriptor.get("digest"))
        if manifest is None:
            return [f"the {what} manifest {descriptor.get('digest')} is missing"]
        if len(manifest.raw) != descriptor.get("size") or manifest.media_type != descriptor.get("mediaType"):
            return [f"the {what} manifest doesn't match its size or media type in the index"]
        return check(manifest, what)

    def verify_image(self, manifest, artifact):
        if manifest.media_type not in IMAGE_MANIFEST_TYPES:
            return [f"the {artifact} manifest is a {manifest.media_type}"]
        return self.check_blobs(manifest.blobs(), artifact)

    def verify_packages(self, manifest, pin):
        document = manifest.document
        if document.get("artifactType") != PACKAGES_ARTIFACT_TYPE or manifest.media_type != OCI_MANIFEST:
            return ["the packages manifest has another type"]
        config = document.get("config")
        if not isinstance(config, dict) or config.get("mediaType") != PACKAGES_CONFIG_TYPE:
            return ["the packages manifest has another config type"]
        layers = manifest.blobs()[1:]
        by_artifact = {
            (layer.get("annotations") or {}).get(ARTIFACT_ANNOTATION): layer
            for layer in layers
            if isinstance(layer, dict)
        }
        if len(layers) != len(PACKAGES) or set(by_artifact) != set(PACKAGES):
            return [f"the packages manifest doesn't have one layer for each of {', '.join(PACKAGES)}"]
        problems = []
        for artifact, (_, _, media_type) in PACKAGES.items():
            layer = by_artifact[artifact]
            sha256 = pin.package(artifact)[1]
            if layer.get("digest") != f"sha256:{sha256}" or layer.get("mediaType") != media_type:
                problems.append(f"the {artifact} layer is {layer.get('digest')}, not the pinned sha256:{sha256}")
        return problems + self.check_blobs([config, *layers], "packages")

    def build(self, pin, work_dir):
        """Push the pin's images and packages, then publish the index under its tag."""
        index_entries = [self.copy_image(pin, artifact) for artifact in IMAGES]
        index_entries.append(self.push_packages(pin, work_dir))
        index = {
            "schemaVersion": 2,
            "mediaType": OCI_INDEX,
            "manifests": index_entries,
            "annotations": pin.annotations(),
        }
        self.registry.put_manifest(self.repository, pin.tag(), OCI_INDEX, canonical_json(index))
        log(f"pushed {self.registry.host}/{self.repository}:{pin.tag()}")

    def copy_image(self, pin, artifact):
        """Reuse or copy one image by digest and return its index descriptor."""
        digest = pin.image_digest(artifact)
        source_repository = self.repository
        manifest = self.registry.manifest(source_repository, digest)
        if manifest is None or self.verify_image(manifest, artifact):
            source_repository = self.source_repository
            manifest = self.registry.manifest(source_repository, digest)
        source = f"{self.registry.host}/{source_repository}@{digest}"
        if manifest is None:
            raise ArchiveError(
                f"{artifact}: {source} doesn't exist, so the archive can't copy it. The Agent CI deletes old nightly "
                "images; move the pin to a newer nightly."
            )
        if manifest.media_type not in IMAGE_MANIFEST_TYPES:
            raise ArchiveError(f"{artifact}: {source} is a {manifest.media_type}, not a single-platform image")
        blobs = manifest.blobs()
        try:
            config = json.loads(self.registry.read_blob(source_repository, blobs[0]["digest"]))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise ArchiveError(f"{artifact}: the image config of {source} isn't JSON") from error
        found = {"architecture": config.get("architecture"), "os": config.get("os")}
        if artifact == "windows/amd64":
            found["os.version"] = config.get("os.version")
        if found != pin.platform(artifact):
            raise ArchiveError(f"{artifact}: {source} is an image for {found}")
        if any(blob.get("urls") or "foreign" in blob.get("mediaType", "") for blob in blobs):
            raise ArchiveError(f"{artifact}: {source} has a foreign layer, which the archive can't hold")
        if source_repository != self.repository:
            log(f"copying {artifact} from {source}")
            for descriptor in blobs:
                blob_digest, size = descriptor["digest"], descriptor["size"]
                if self.registry.blob_size(self.repository, blob_digest) != size:
                    self.registry.push_blob(
                        self.repository, blob_digest, size,
                        lambda d=blob_digest: self.registry.open_blob(source_repository, d),
                        mount_from=source_repository,
                    )
            self.registry.put_manifest(self.repository, digest, manifest.media_type, manifest.raw)
        return {
            "mediaType": manifest.media_type, "digest": digest, "size": len(manifest.raw),
            "platform": pin.platform(artifact),
        }

    def push_packages(self, pin, work_dir):
        """Upload the four packages and their manifest; return its index descriptor."""
        layers, files = [], []
        for artifact, (_, _, media_type) in PACKAGES.items():
            url, sha256 = pin.package(artifact)
            digest = f"sha256:{sha256}"
            size = self.registry.blob_size(self.repository, digest)
            if size is None:
                path = Path(work_dir) / artifact.replace("/", "-")
                download(self.client, url, sha256, path, artifact)
                size = path.stat().st_size
                self.registry.push_blob(self.repository, digest, size, lambda p=path: p.open("rb"))
                path.unlink()
                log(f"pushed {artifact} ({size} bytes)")
            title = Path(urllib.parse.urlsplit(url).path).name
            layers.append({
                "mediaType": media_type, "digest": digest, "size": size,
                "annotations": {TITLE_ANNOTATION: title, ARTIFACT_ANNOTATION: artifact},
            })
            files.append({"artifact": artifact, "url": url, "sha256": sha256})

        config = canonical_json({
            "version": pin.integration["version"], "git_revision": pin.integration["git_revision"],
            "pipeline_id": pin.integration["pipeline_id"], "files": files,
        })
        config_digest = sha256_digest(config)
        if self.registry.blob_size(self.repository, config_digest) != len(config):
            self.registry.push_blob(self.repository, config_digest, len(config), lambda: config)
        manifest = canonical_json({
            "schemaVersion": 2, "mediaType": OCI_MANIFEST, "artifactType": PACKAGES_ARTIFACT_TYPE,
            "config": {"mediaType": PACKAGES_CONFIG_TYPE, "digest": config_digest, "size": len(config)},
            "layers": layers,
        })
        digest = sha256_digest(manifest)
        self.registry.put_manifest(self.repository, digest, OCI_MANIFEST, manifest)
        return {
            "mediaType": OCI_MANIFEST, "artifactType": PACKAGES_ARTIFACT_TYPE, "digest": digest, "size": len(manifest),
        }

    def ensure(self, pin, work_dir):
        """Make the pin's bundle complete; return the index digest."""
        log(f"pin {pin.integration['version']}, bundle {self.registry.host}/{self.repository}:{pin.tag()}")
        problems, digest = self.verify(pin)
        if not problems:
            log(f"verified {self.reference(digest)}")
            return digest
        for problem in problems:
            log(problem)
        log("building the bundle")
        self.build(pin, work_dir)
        problems, digest = self.verify(pin)
        if problems:
            raise ArchiveError("the bundle doesn't verify after the push: " + "; ".join(problems))
        log(f"verified {self.reference(digest)}")
        return digest

    def references(self, pin):
        """Return the reference that CI uses for each image."""
        if not pin.archived:
            return {artifact: pin.image_reference(artifact) for artifact in IMAGES}
        return {artifact: self.reference(pin.image_digest(artifact)) for artifact in IMAGES}


def stream_to_file(stream, sha256, path, what):
    """Write a stream to `path` if its SHA-256 matches; the file is complete or absent."""
    digest = hashlib.sha256()
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, partial = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(descriptor, "wb") as file:
            while chunk := stream.read(CHUNK_SIZE):
                digest.update(chunk)
                file.write(chunk)
            if getattr(stream, "length", None):
                raise http.client.IncompleteRead(b"", stream.length)
        if digest.hexdigest() != sha256:
            raise ArchiveError(f"{what} has SHA-256 {digest.hexdigest()}, not the pinned {sha256}")
        os.chmod(partial, 0o644)
        os.replace(partial, path)
    finally:
        Path(partial).unlink(missing_ok=True)


def transfer_package(open_stream, sha256, path, what, sleep):
    """Retry interrupted package reads from the start without reusing partial files."""
    for attempt in range(1, PACKAGE_READ_ATTEMPTS + 1):
        try:
            with open_stream() as stream:
                stream_to_file(stream, sha256, path, what)
            return
        except TRANSIENT_ERRORS as error:
            if attempt == PACKAGE_READ_ATTEMPTS:
                raise ArchiveError(f"reading {what} failed after {attempt} attempts: {error}") from error
            delay = 2 ** (attempt - 1)
            log(f"reading {what} failed: {error}; retrying in {delay}s")
            sleep(delay)


def download(client, url, sha256, path, artifact):
    """Download a package from its pin URL to `path`, and check its SHA-256."""
    source = download_url(url)
    log(f"downloading {artifact} from {source}")

    def open_stream():
        status, _, stream, _ = client.request("GET", source)
        if status != 200:
            raise ArchiveError(f"{artifact}: GET {redact(source)} returned HTTP {status}: {read_error(stream)}")
        return stream

    transfer_package(open_stream, sha256, path, f"{artifact} from {redact(source)}", client.sleep)


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as file:
        for chunk in iter(lambda: file.read(CHUNK_SIZE), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch(archive, pin, artifact, dest, source):
    """Put a package at `dest`, from the archive or the pin's URL, unless `dest` already has the pinned bytes."""
    url, sha256 = pin.package(artifact)
    dest = Path(dest)
    if dest.is_file() and sha256_file(dest) == sha256:
        log(f"{dest} already has {artifact} (SHA-256 verified)")
        return
    if source == "pin" or not pin.archived:
        download(archive.client, url, sha256, dest, artifact)
    else:
        digest = f"sha256:{sha256}"
        log(f"fetching {artifact} from {archive.reference(digest)}")
        transfer_package(
            lambda: archive.registry.open_blob(archive.repository, digest),
            sha256, dest, f"{artifact} from the archive", archive.registry.client.sleep,
        )
    log(f"fetched {artifact} to {dest} (SHA-256 verified)")


def docker_credentials(host, environ=None, run=subprocess.run):
    """Return `(username, secret)` for a registry host from the Docker client configuration, or `None`.

    The lookup follows the Docker client: the host's credential helper, then the default credential store, then a
    stored `auths` entry.
    """
    environ = os.environ if environ is None else environ
    config_path = Path(environ.get("DOCKER_CONFIG") or Path.home() / ".docker") / "config.json"
    try:
        config = json.loads(config_path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return None
    except (OSError, json.JSONDecodeError) as error:
        raise ArchiveError(f"can't read the Docker configuration {config_path}: {error}") from error
    helper = (config.get("credHelpers") or {}).get(host) or config.get("credsStore")
    if helper:
        command = f"docker-credential-{helper}"
        try:
            result = run([command, "get"], input=host, capture_output=True, text=True, timeout=60)
        except FileNotFoundError as error:
            raise ArchiveError(
                f"{config_path} names the credential helper {command} for {host}, but it isn't installed"
            ) from error
        if result.returncode != 0:
            if "credentials not found" in result.stdout.lower():
                return None
            raise ArchiveError(f"{command} failed for {host} with exit code {result.returncode}")
        try:
            credentials = json.loads(result.stdout)
            return credentials["Username"], credentials["Secret"]
        except (json.JSONDecodeError, KeyError, TypeError) as error:
            raise ArchiveError(f"{command} returned no username and secret for {host}") from error
    auths = config.get("auths") or {}
    entry = auths.get(host) or auths.get(f"https://{host}") or {}
    if entry.get("auth"):
        try:
            username, _, secret = base64.b64decode(entry["auth"]).decode().partition(":")
        except (ValueError, UnicodeDecodeError) as error:
            raise ArchiveError(f"{config_path} has a malformed auth entry for {host}") from error
        return username, secret
    return None


def open_archive(repository, uses_registry):
    host, path = split_reference(repository)
    credentials = docker_credentials(host) if uses_registry else None
    client = Client(credentials={host: credentials} if credentials else None)
    return Archive(Registry(client, host), path)


def write_dotenv(path, archive, pin, index_digest):
    lines = [f"{IMAGE_VARIABLES[artifact]}={reference}" for artifact, reference in archive.references(pin).items()]
    if index_digest:
        lines.append(f"AGENT_ARCHIVE_BUNDLE={archive.reference(index_digest)}")
    Path(path).write_text("".join(f"{line}\n" for line in lines), encoding="utf-8")
    for line in lines:
        log(line)


def run(arguments):
    pin = Pin(agent_version.load_version_file(arguments.file)["integration"])
    uses_registry = pin.archived and arguments.command != "ref" and getattr(arguments, "source", None) != "pin"
    archive = open_archive(arguments.archive, uses_registry)
    if arguments.command == "ensure":
        index_digest = None
        if pin.archived:
            with tempfile.TemporaryDirectory(prefix="agent-archive-") as work_dir:
                index_digest = archive.ensure(pin, work_dir)
        else:
            log(f"{pin.kind} {pin.integration['version']} isn't archived; CI uses its own references")
        write_dotenv(arguments.dotenv, archive, pin, index_digest)
    elif arguments.command == "verify":
        if pin.archived:
            problems, digest = archive.verify(pin)
            if problems:
                raise ArchiveError("; ".join(problems))
            log(f"verified {archive.reference(digest)}")
        else:
            log(f"{pin.kind} {pin.integration['version']} isn't archived")
    elif arguments.command == "ref":
        print(reference(archive, pin, arguments.artifact))
    else:
        fetch(archive, pin, arguments.artifact, arguments.dest, arguments.source)
    return 0


def reference(archive, pin, artifact):
    if artifact == "bundle":
        if not pin.archived:
            raise ArchiveError(f"{pin.kind} {pin.integration['version']} isn't archived")
        return f"{archive.registry.host}/{archive.repository}:{pin.tag()}"
    if artifact in IMAGES:
        return archive.references(pin)[artifact]
    url, sha256 = pin.package(artifact)
    return archive.reference(f"sha256:{sha256}") if pin.archived else url


def parse_arguments(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--file", default=agent_version.VERSION_FILE)
    parser.add_argument("--archive", default=ARCHIVE, help="Archive repository, such as a scratch one for tests")
    commands = parser.add_subparsers(dest="command", required=True)
    ensure = commands.add_parser("ensure", help="Verify the bundle, and build it if it isn't complete")
    ensure.add_argument("--dotenv", required=True, help="Where to write the image references that CI uses")
    commands.add_parser("verify", help="Check the bundle against the pin, read-only")
    ref = commands.add_parser("ref", help="Print the reference of an artifact or of the bundle")
    ref.add_argument("artifact", choices=(*IMAGES, *PACKAGES, "bundle"))
    fetch_parser = commands.add_parser("fetch", help="Download a package and check its SHA-256")
    fetch_parser.add_argument("artifact", choices=tuple(PACKAGES))
    fetch_parser.add_argument("dest")
    fetch_parser.add_argument(
        "--source", choices=("archive", "pin"), default="archive",
        help="Read a nightly's package from the archive (the default) or from the pin's URL",
    )
    return parser.parse_args(argv)


def main(argv=None):
    arguments = parse_arguments(argv)
    try:
        return run(arguments)
    except (ArchiveError, agent_version.VersionFileError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
