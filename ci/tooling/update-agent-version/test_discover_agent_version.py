import contextlib
import datetime
import hashlib
import http.client
import importlib.util
import io
import json
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path


HERE = Path(__file__).resolve().parent
# `agent_version` and its tests live one directory up, in `ci/tooling`.
sys.path.insert(0, str(HERE.parent))
spec = importlib.util.spec_from_file_location("discover_agent_version", HERE / "discover_agent_version.py")
subject = importlib.util.module_from_spec(spec)
spec.loader.exec_module(subject)
agent_version = subject.agent_version

from test_agent_version import make_version_file  # noqa: E402

# Test-only commits and versions; none of these identify real Agent builds. The pinned nightly from `make_version_file`
# is older than these pipelines.
OLD_REVISION = "0123456789abcdef0123456789abcdef01234567"
REVISION = "89abcdef0123456789abcdef0123456789abcdef"
VERSION = "7.87.0-devel+git.50.89abcde.pipeline.170000000"
WINDOWS_OS = "10.0.20348.4529"
HUB = "https://registry-1.docker.io/v2/datadog/agent-dev"
DATADOG = "https://registry.datadoghq.com/v2/agent"
GITHUB = "https://api.github.com/repos/DataDog/datadog-agent"


class FakeWeb:
    """An in-memory registry, Docker Hub tag list, package bucket and GitHub API."""

    def __init__(self):
        self.routes = {}
        self.requests = []

    def add(self, method, url, *responses):
        self.routes.setdefault((method, url), []).extend(responses)

    def json(self, url, document):
        self.add("GET", url, (200, {}, json.dumps(document).encode()))

    def blob(self, base, document):
        body = json.dumps(document).encode()
        digest = "sha256:" + hashlib.sha256(body).hexdigest()
        self.add("GET", f"{base}/blobs/{digest}", (200, {}, body))
        return digest

    def manifest(self, base, document, *tags):
        body = json.dumps(document).encode()
        digest = "sha256:" + hashlib.sha256(body).hexdigest()
        for reference in (digest, *tags):
            self.add("GET", f"{base}/manifests/{reference}", (200, {"docker-content-digest": digest}, body))
        return digest

    def image(self, base, os, arch, labels, created="2026-11-16T03:40:12.123456789Z", os_version=None):
        config = {"os": os, "architecture": arch, "created": created, "config": {"Labels": labels}}
        if os_version:
            config["os.version"] = os_version
        config_digest = self.blob(base, config)
        return self.manifest(
            base, {"mediaType": "application/vnd.oci.image.manifest.v1+json", "config": {"digest": config_digest}}
        )

    def index(self, base, entries, *tags):
        manifests = [{"digest": digest, "platform": platform} for digest, platform in entries]
        index = {"mediaType": "application/vnd.oci.image.index.v1+json", "manifests": manifests}
        return self.manifest(base, index, *tags)

    def package(self, url, contents):
        self.add("HEAD", url, (200, {}, b""))
        self.add("GET", url, (200, {}, contents))

    def transport(self, method, url, headers):
        self.requests.append((method, url))
        responses = self.routes.get((method, url))
        if not responses:
            return 404, {}, iter([b""])
        response = responses[0] if len(responses) == 1 else responses.pop(0)
        if isinstance(response, Exception):
            raise response
        status, response_headers, body = response
        return status, response_headers, body() if callable(body) else iter([body])


def labels(version, revision):
    return {subject.VERSION_LABEL: version, subject.REVISION_LABEL: revision}


def hub_page_url(page=1):
    query = {"name": subject.HUB_TAG_FILTER, "ordering": "last_updated", "page_size": subject.HUB_PAGE_SIZE}
    if page > 1:
        query["page"] = page
    return f"{subject.HUB_TAGS_URL}?{subject.urllib.parse.urlencode(query)}"


def list_tags(web, *pages):
    """Serve the Docker Hub tag list, one page for each list of `(name, last_updated)`, newest first."""
    for number, entries in enumerate(pages, start=1):
        document = {
            "next": hub_page_url(number + 1) if number < len(pages) else None,
            "results": [{"name": name, "last_updated": updated} for name, updated in entries],
        }
        web.routes[("GET", hub_page_url(number))] = [(200, {}, json.dumps(document).encode())]


def hub_time(pipeline_id):
    """Return a `last_updated` for the Windows tag of a test pipeline: later pipelines publish later."""
    moment = datetime.datetime(2026, 11, 20, tzinfo=datetime.timezone.utc) + datetime.timedelta(
        minutes=pipeline_id - 170000000
    )
    return moment.strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def tag_entries(*versions, revisions=None):
    """Return the tag list entries of each nightly's per-pipeline Windows tag, newest first."""
    revisions = revisions or {}
    entries = [
        (windows_tag(version, revisions.get(version, REVISION)), hub_time(subject.pipeline_of(version)))
        for version in versions
    ]
    return sorted(entries, key=lambda entry: entry[1], reverse=True)


def hub_requests(web):
    return [url for _, url in web.requests if url.startswith(subject.HUB_TAGS_URL)]


def publish_windows(web, version, revision, tag):
    """Publish a Windows index with an ltsc2022 child under `tag`; return the child digest."""
    windows = web.image(HUB, "windows", "amd64", labels(version, revision), os_version=WINDOWS_OS)
    nanoserver = web.image(HUB, "windows", "amd64", labels(version, revision), os_version="10.0.17763.1")
    web.index(
        HUB,
        [
            (nanoserver, {"os": "windows", "architecture": "amd64", "os.version": "10.0.17763.1"}),
            (windows, {"os": "windows", "architecture": "amd64", "os.version": WINDOWS_OS}),
        ],
        tag,
    )
    return windows


def windows_tag(version, revision):
    return f"nightly-main-{revision[:8]}-{subject.pipeline_of(version)}-py3-jmx-win-servercore"


def publish_nightly(web, version=VERSION, revision=REVISION, linux_version=None, skip=(), pregate=(), on_main=True,
                    base=OLD_REVISION):
    """Publish a nightly's Windows, Linux and package artifacts, and its Agent history; return the Windows child digest.

    `skip` leaves out `windows`, `linux`, or a package, which `package_names` names. `pregate` publishes a package only
    at its pre-gate location, and `both` in it publishes every package at both locations. The tag list is served
    separately by `list_tags`.
    """
    web.json(f"{GITHUB}/compare/{revision}...main", {"status": "ahead" if on_main else "diverged"})
    if base:
        web.json(f"{GITHUB}/compare/{base}...{revision}", {"status": "ahead"})
    windows = None
    if "windows" not in skip:
        tag = windows_tag(version, revision) if "devel" in version else "release-branch-build"
        windows = publish_windows(web, version, revision, tag)
    if "linux" not in skip:
        publish_linux(web, HUB, f"nightly-full-main-{revision[:8]}-jmx", linux_version or version, revision)
    if agent_version.NIGHTLY_VERSION_RE.fullmatch(version):
        publish_packages(web, "nightly", version, skip, pregate)
    return windows


def publish_linux(web, base, tag, version, revision, windows_child=None):
    entries = [
        (web.image(base, "linux", arch, labels(version, revision)), {"os": "linux", "architecture": arch})
        for arch in ("amd64", "arm64")
    ]
    entries.append(("sha256:" + "0" * 64, {"os": "unknown", "architecture": "unknown"}))
    if windows_child:
        entries.append((windows_child, {"os": "windows", "architecture": "amd64", "os.version": WINDOWS_OS}))
    return web.index(base, entries, tag)


def package_name(section, arch):
    return f"dmg-{arch}" if section == "macos" else f"deb-{arch}"


def package_contents(url):
    return f"package at {url}".encode()


def publish_packages(web, kind, version, skip=(), pregate=()):
    """Publish each package at its gated location, or at its pre-gate one if `pregate` names it."""
    for section, arch in subject.PACKAGES:
        name = package_name(section, arch)
        if name in skip:
            continue
        urls = agent_version.package_urls(kind, version, section, arch)
        if "both" in pregate:
            published = urls
        else:
            published = urls[1:] if name in pregate else urls[:1]
        for url in published:
            web.package(url, package_contents(url))


class FakeClock:
    def __init__(self):
        self.now = 0.0

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


class DiscoveryTest(unittest.TestCase):
    def setUp(self):
        self.web = FakeWeb()
        self.clock = FakeClock()
        self.http = subject.Http(self.web.transport, budget_seconds=120, sleep=self.clock.sleep, clock=self.clock)
        self.github = subject.GitHub(self.http)
        stderr = contextlib.redirect_stderr(io.StringIO())
        stdout = contextlib.redirect_stdout(io.StringIO())
        stderr.__enter__()
        stdout.__enter__()
        self.addCleanup(stderr.__exit__, None, None, None)
        self.addCleanup(stdout.__exit__, None, None, None)

    def nightly(self, merged=None, windows_digest=None):
        hub = subject.Registry(self.http, subject.DOCKER_HUB, subject.NIGHTLY_REPOSITORY)
        return subject.discover_nightly(hub, self.http, self.github, merged, windows_digest)

    def release(self, merged):
        registry = subject.Registry(self.http, subject.DATADOG_REGISTRY, subject.RELEASE_REPOSITORY)
        return subject.discover_release(registry, self.http, self.github, merged)


def nightly_version(git, sha7, pipeline_id, minor="7.87"):
    return f"{minor}.0-devel+git.{git}.{sha7}.pipeline.{pipeline_id}"


MORNING_REVISION = "a01f29e0" + "1" * 32
MIDDAY_REVISION = "30c1a0d7" + "2" * 32
MORNING = nightly_version(403, MORNING_REVISION[:7], 170000500)
MIDDAY = nightly_version(415, MIDDAY_REVISION[:7], 170000600)
# Tags that contain the filter substring but aren't per-pipeline tags.
OTHER_TAGS = (
    "main-py3-jmx-win-servercore-ltsc2022",
    "nightly-main-89abcdef-py3-jmx-win-servercore",
    "nightly-py3-jmx-win-servercore",
    "some-feature-branch-py3-jmx-win-servercore-ltsc2025",
)


def other_entries(count, newest="2026-11-21T00:00:00Z"):
    """Return `count` tag list entries that aren't per-pipeline tags, one second apart, from `newest` back."""
    start = agent_version.parse_built_at(newest)
    return [
        (OTHER_TAGS[n % len(OTHER_TAGS)], (start - datetime.timedelta(seconds=n)).strftime("%Y-%m-%dT%H:%M:%S.%fZ"))
        for n in range(count)
    ]


class NightlyDiscoveryTest(DiscoveryTest):
    def assert_packages(self, integration, expected):
        """Check that each package is at its `gated` or `pregate` location, and hashed from there."""
        for section, arch in subject.PACKAGES:
            location = expected.get(package_name(section, arch), "gated")
            urls = agent_version.package_urls("nightly", integration["version"], section, arch)
            url = urls[0] if location == "gated" else urls[1]
            package = integration[section][arch]
            self.assertEqual(package["url"], url, package_name(section, arch))
            self.assertEqual(package["sha256"], hashlib.sha256(package_contents(url)).hexdigest())

    def test_selects_a_complete_promoted_set(self):
        windows_child = publish_nightly(self.web)
        list_tags(self.web, tag_entries(VERSION))

        version_file = self.nightly(make_version_file())

        self.assertEqual(agent_version.validate_version_file(version_file), [])
        integration = version_file["integration"]
        self.assertEqual((integration["version"], integration["git_revision"], integration["pipeline_id"]),
                         (VERSION, REVISION, 170000000))
        self.assertEqual(integration["built_at"], "2026-11-16T03:40:12Z")
        self.assertEqual(integration["windows"]["image"], f"datadog/agent-dev@{windows_child}")
        self.assertEqual(integration["windows"]["os_version"], WINDOWS_OS)
        self.assertIsNotNone(integration["windows"]["source_index_digest"])
        self.assert_packages(integration, {})
        self.assertNotIn("target", version_file)

    def test_selects_a_complete_pregate_set(self):
        names = [package_name(section, arch) for section, arch in subject.PACKAGES]
        publish_nightly(self.web, pregate=names)
        list_tags(self.web, tag_entries(VERSION))

        version_file = self.nightly(make_version_file())

        self.assertEqual(agent_version.validate_version_file(version_file), [])
        self.assert_packages(version_file["integration"], dict.fromkeys(names, "pregate"))
        _, body = subject.describe(version_file, make_version_file(), "main")
        self.assertIn("macOS arm64 (pre-gate): https://s3.amazonaws.com/dd-agent-macostesting/ci/datadog-agent/", body)
        self.assertIn("**Not promoted:** macOS arm64, macOS x86_64, Debug package amd64, Debug package arm64", body)

    def test_mixes_promoted_and_pregate_packages(self):
        publish_nightly(self.web, pregate=("dmg-x86_64", "deb-arm64"))
        list_tags(self.web, tag_entries(VERSION))

        version_file = self.nightly(make_version_file())

        self.assert_packages(version_file["integration"], {"dmg-x86_64": "pregate", "deb-arm64": "pregate"})
        _, body = subject.describe(version_file, make_version_file(), "main")
        self.assertIn("**Not promoted:** macOS x86_64, Debug package arm64 came from", body)

    def test_prefers_the_promoted_package_and_downloads_only_it(self):
        publish_nightly(self.web, pregate=("both",))
        list_tags(self.web, tag_entries(VERSION))

        version_file = self.nightly(make_version_file())

        self.assert_packages(version_file["integration"], {})
        pregate = {urls[1] for urls in (agent_version.package_urls("nightly", VERSION, *p) for p in subject.PACKAGES)}
        self.assertFalse([request for request in self.web.requests if request[1] in pregate])
        _, body = subject.describe(version_file, make_version_file(), "main")
        self.assertNotIn("pre-gate", body)

    def test_skips_a_nightly_missing_a_package_for_an_older_complete_one(self):
        for missing in ("deb-amd64", "dmg-arm64"):
            with self.subTest(missing=missing):
                self.web.routes.clear()
                publish_nightly(self.web, MORNING, MORNING_REVISION, pregate=("dmg-arm64", "deb-amd64"))
                publish_nightly(self.web, MIDDAY, MIDDAY_REVISION, pregate=("dmg-arm64", "deb-amd64"), skip=(missing,))
                revisions = {MORNING: MORNING_REVISION, MIDDAY: MIDDAY_REVISION}
                list_tags(self.web, tag_entries(MORNING, MIDDAY, revisions=revisions))

                self.assertEqual(self.nightly(make_version_file())["integration"]["version"], MORNING)

    def test_replays_a_build_whose_packages_publish_late(self):
        # The midday pipeline publishes its Windows tag before all of its packages are uploaded.
        revisions = {MORNING: MORNING_REVISION, MIDDAY: MIDDAY_REVISION}
        publish_nightly(self.web, MORNING, MORNING_REVISION)
        publish_nightly(self.web, MIDDAY, MIDDAY_REVISION, skip=("dmg-arm64", "deb-amd64", "deb-arm64"))
        list_tags(self.web, tag_entries(MORNING, MIDDAY, revisions=revisions))
        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], MORNING)

        publish_packages(self.web, "nightly", MIDDAY, skip=("deb-amd64", "deb-arm64"), pregate=("dmg-arm64",))
        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], MORNING)

        publish_packages(self.web, "nightly", MIDDAY, skip=("dmg-arm64", "dmg-x86_64"), pregate=("deb-amd64",))
        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], MIDDAY)

    def test_finds_the_pipeline_tags_among_other_tags(self):
        # On 2026-12-21, a page of 100 tags held six per-pipeline tags.
        versions = [nightly_version(60 + n, "89abcde", 170000000 + 10 * n) for n in range(6)]
        for version in versions:
            publish_nightly(self.web, version, skip=("dmg-arm64",))
        publish_nightly(self.web, versions[0])
        entries = sorted(tag_entries(*versions) + other_entries(94), key=lambda entry: entry[1], reverse=True)
        list_tags(self.web, entries, other_entries(100, newest="2026-11-01T00:00:00Z"))

        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], versions[0])
        self.assertEqual(hub_requests(self.web), [hub_page_url(1), hub_page_url(2)])

    def test_reads_later_pages_until_it_reaches_the_current_nightly(self):
        publish_nightly(self.web)
        list_tags(
            self.web, other_entries(100), tag_entries(VERSION) + other_entries(99, newest="2026-11-19T00:00:00Z"),
            other_entries(100, newest="2026-11-14T00:00:00Z"), other_entries(100, newest="2026-11-10T00:00:00Z"),
        )
        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], VERSION)
        self.assertEqual(hub_requests(self.web), [hub_page_url(1), hub_page_url(2), hub_page_url(3)])

    def test_checks_at_most_the_candidate_limit(self):
        versions = [nightly_version(60 + n, "89abcde", 170000000 + n) for n in range(subject.CANDIDATE_LIMIT + 2)]
        for version in versions:
            publish_nightly(self.web, version, skip=("dmg-arm64",))
        list_tags(self.web, tag_entries(*versions), other_entries(100, newest="2026-11-19T00:00:00Z"))

        with self.assertRaises(subject.Skip) as raised:
            self.nightly(make_version_file())
        self.assertEqual(str(raised.exception).count("pipeline 1700000"), subject.CANDIDATE_LIMIT)
        self.assertNotIn(str(170000001), str(raised.exception))
        self.assertEqual(hub_requests(self.web), [hub_page_url(1), hub_page_url(2)])

    def test_prefers_a_newer_pipeline_that_published_earlier(self):
        older = [nightly_version(60 + n, "89abcde", 170000000 + n) for n in range(subject.CANDIDATE_LIMIT)]
        newer = nightly_version(150, "89abcde", 170000100)
        publish_nightly(self.web, newer)
        list_tags(self.web, tag_entries(*older), [(windows_tag(newer, REVISION), "2026-11-19T19:00:00Z")])

        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], newer)
        self.assertEqual(hub_requests(self.web), [hub_page_url(1), hub_page_url(2)])

    def test_uses_the_newest_candidates_when_the_page_limit_ends_the_scan(self):
        publish_nightly(self.web)
        pages = [tag_entries(VERSION) + other_entries(99, newest="2026-11-19T00:00:00Z")]
        pages += [other_entries(100, newest=f"2026-11-{18 - n}T00:00:00Z") for n in range(subject.HUB_PAGE_LIMIT)]
        list_tags(self.web, *pages)

        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], VERSION)
        self.assertEqual(hub_requests(self.web), [hub_page_url(n + 1) for n in range(subject.HUB_PAGE_LIMIT)])

    def test_fails_when_the_page_limit_holds_no_pipeline_tag(self):
        pages = [other_entries(100, newest=f"2026-11-{20 - n}T00:00:00Z") for n in range(subject.HUB_PAGE_LIMIT + 1)]
        list_tags(self.web, *pages)
        expected = "have no per-pipeline Windows tag.*WINDOWS_PIPELINE_TAG_RE"
        with self.assertRaisesRegex(subject.DiscoveryError, expected):
            self.nightly(make_version_file())

    def test_ignores_nightlies_at_or_below_the_current_pipeline(self):
        current = make_version_file()
        older = nightly_version(40, "0123456", 98000)
        entries = [(windows_tag(older, "0123456" + "0" * 33), "2026-11-16T03:50:00Z")]
        list_tags(self.web, other_entries(10) + entries, other_entries(100, newest="2026-11-14T00:00:00Z"))
        with self.assertRaisesRegex(subject.Skip, "no per-pipeline Windows tag has a pipeline newer than 98765"):
            self.nightly(current)
        # The older tag is within the margin of the current nightly, so the scan reads one more page.
        self.assertEqual(hub_requests(self.web), [hub_page_url(1), hub_page_url(2)])

    def test_stops_at_tags_older_than_the_current_nightly(self):
        list_tags(self.web, other_entries(100, newest="2026-11-14T00:00:00Z"), tag_entries(VERSION))
        with self.assertRaisesRegex(subject.Skip, "no per-pipeline Windows tag"):
            self.nightly(make_version_file())
        self.assertEqual(hub_requests(self.web), [hub_page_url(1)])

    def test_fails_on_a_pipeline_tag_it_does_not_understand(self):
        for name in (
            "nightly-main-89abcde-170000000-py3-jmx-win-servercore",
            "nightly-main-89abcdef-pipeline-py3-jmx-win-servercore",
            "nightly-main-89ABCDEF-170000000-py3-jmx-win-servercore",
        ):
            with self.subTest(name=name):
                list_tags(self.web, [(name, "2026-11-20T00:00:00Z")])
                with self.assertRaisesRegex(subject.DiscoveryError, "update WINDOWS_PIPELINE_TAG_RE"):
                    self.nightly(make_version_file())

    def test_parses_a_real_pipeline_tag(self):
        self.assertEqual(
            subject.parse_windows_pipeline_tag("nightly-main-6be280a8-163102713-py3-jmx-win-servercore"),
            ("6be280a8", 163102713),
        )
        for name in OTHER_TAGS:
            self.assertIsNone(subject.parse_windows_pipeline_tag(name))

    def test_rejects_a_malformed_or_unordered_tag_list(self):
        cases = (
            ({"results": None}, "no list of tags"),
            ({"results": [{"last_updated": "2026-11-20T00:00:00Z"}]}, "a tag without a name"),
            ({"results": [{"name": "x", "last_updated": "yesterday"}]}, "malformed last_updated"),
            ({"results": [{"name": "a", "last_updated": "2026-11-20T00:00:00Z"},
                          {"name": "b", "last_updated": "2026-11-21T00:00:00Z"}]}, "out of order"),
            ({"results": [{"name": "a", "last_updated": "2026-11-20T00:00:00Z"}],
              "next": "https://example.com/v2/repositories/datadog/agent-dev/tags?page=2"}, "unexpected next page"),
        )
        for document, message in cases:
            with self.subTest(message=message):
                self.web.routes[("GET", hub_page_url())] = [(200, {}, json.dumps(document).encode())]
                with self.assertRaisesRegex(subject.DiscoveryError, message):
                    self.nightly(make_version_file())

    def test_needs_a_current_nightly_or_a_windows_digest(self):
        with self.assertRaisesRegex(subject.DiscoveryError, "Pass --windows-digest"):
            self.nightly()

    def test_fails_when_the_packages_exist_but_the_linux_image_does_not(self):
        publish_nightly(self.web, skip=("linux",), pregate=("dmg-arm64",))
        list_tags(self.web, tag_entries(VERSION))
        expected = "nightly-full-main-89abcdef-jmx does not exist.*LINUX_NIGHTLY_TAG"
        with self.assertRaisesRegex(subject.DiscoveryError, expected):
            self.nightly(make_version_file())

    def test_skips_a_listed_tag_the_registry_does_not_have(self):
        publish_nightly(self.web, skip=("windows",))
        list_tags(self.web, tag_entries(VERSION))
        with self.assertRaisesRegex(subject.Skip, "but the registry has no such tag"):
            self.nightly(make_version_file())

    def test_skips_a_nightly_from_an_agent_release_branch(self):
        publish_nightly(self.web, on_main=False)
        list_tags(self.web, tag_entries(VERSION))
        with self.assertRaisesRegex(subject.Skip, "is not on Agent main"):
            self.nightly(make_version_file())

    def test_fails_when_the_windows_tag_names_another_build(self):
        cases = (
            (nightly_version(50, "89abcde", 170000001), REVISION, "pipeline.170000001 at"),
            (VERSION, "89abcdee" + "0" * 32, "at 89abcdee0+, not pipeline 170000000 at 89abcdef"),
        )
        for version, revision, message in cases:
            with self.subTest(message=message):
                self.web.routes.clear()
                publish_nightly(self.web, skip=("windows",))
                publish_windows(self.web, version, revision, windows_tag(VERSION, REVISION))
                list_tags(self.web, tag_entries(VERSION))
                with self.assertRaisesRegex(subject.DiscoveryError, message):
                    self.nightly(make_version_file())

    def test_fails_on_a_linux_index_without_both_architectures(self):
        publish_nightly(self.web, skip=("linux",))
        list_tags(self.web, tag_entries(VERSION))
        amd64 = self.web.image(HUB, "linux", "amd64", labels(VERSION, REVISION))
        tag = f"nightly-full-main-{REVISION[:8]}-jmx"
        self.web.index(HUB, [(amd64, {"os": "linux", "architecture": "amd64"})], tag)
        with self.assertRaisesRegex(subject.DiscoveryError, "has no linux/arm64 image; it has linux/amd64"):
            self.nightly(make_version_file())

    def test_fails_on_a_windows_index_without_ltsc2022(self):
        publish_nightly(self.web, skip=("windows",))
        list_tags(self.web, tag_entries(VERSION))
        nanoserver = self.web.image(HUB, "windows", "amd64", labels(VERSION, REVISION), os_version="10.0.17763.1")
        self.web.index(
            HUB, [(nanoserver, {"os": "windows", "architecture": "amd64", "os.version": "10.0.17763.1"})],
            windows_tag(VERSION, REVISION),
        )
        expected = "no windows/amd64 image .* it has windows/amd64 10.0.17763.1"
        with self.assertRaisesRegex(subject.DiscoveryError, expected):
            self.nightly(make_version_file())

    def test_skips_a_windows_tag_whose_linux_image_carries_another_pipeline(self):
        publish_nightly(self.web, linux_version=nightly_version(50, "89abcde", 170000001))
        list_tags(self.web, tag_entries(VERSION))
        with self.assertRaisesRegex(subject.Skip, "Linux amd64 image is .*pipeline.170000001"):
            self.nightly(make_version_file())

    def test_checks_every_package_before_it_downloads_one(self):
        publish_nightly(self.web, skip=("deb-arm64",))
        list_tags(self.web, tag_entries(VERSION))
        with self.assertRaisesRegex(subject.Skip, "datadog-agent-dbg_.*_arm64.deb or https://apttesting.*_arm64.deb"):
            self.nightly(make_version_file())
        self.assertFalse(any(method == "GET" and url.endswith((".dmg", ".deb")) for method, url in self.web.requests))

    def test_fails_on_an_unexpected_package_status(self):
        publish_nightly(self.web)
        list_tags(self.web, tag_entries(VERSION))
        self.web.routes[("HEAD", agent_version.macos_package_url("nightly", VERSION, "arm64"))] = [(401, {}, b"")]
        with self.assertRaisesRegex(subject.DiscoveryError, "returned HTTP 401"):
            self.nightly(make_version_file())

    def test_retries_rate_limits_within_the_budget(self):
        tag_url = f"{HUB}/manifests/{windows_tag(VERSION, REVISION)}"
        self.web.add("GET", tag_url, (429, {"retry-after": "5"}, b""), (503, {}, b""))
        publish_nightly(self.web)
        list_tags(self.web, tag_entries(VERSION))
        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], VERSION)
        self.assertGreaterEqual(self.clock.now, 5)

    def test_fails_when_rate_limits_outlast_the_budget(self):
        self.web.add("GET", hub_page_url(), (503, {}, b""))
        with self.assertRaisesRegex(subject.DiscoveryError, "failed after retries: HTTP 503"):
            self.nightly(make_version_file())

    def test_retries_an_interrupted_download(self):
        publish_nightly(self.web, pregate=("dmg-arm64",))
        list_tags(self.web, tag_entries(VERSION))
        url = agent_version.pregate_macos_package_url(VERSION, "arm64")
        contents = package_contents(url)

        def interrupted():
            yield contents[:3]
            raise http.client.IncompleteRead(contents[:3], len(contents) - 3)

        self.web.routes[("GET", url)] = [(200, {}, interrupted), (200, {}, contents)]
        version_file = self.nightly(make_version_file())
        self.assertEqual(version_file["integration"]["macos"]["arm64"]["sha256"], hashlib.sha256(contents).hexdigest())

    def test_fails_when_downloads_keep_failing(self):
        publish_nightly(self.web)
        list_tags(self.web, tag_entries(VERSION))
        url = agent_version.debug_deb_url("nightly", VERSION, "amd64")
        self.web.routes[("GET", url)] = [ConnectionResetError("reset")]
        with self.assertRaisesRegex(subject.DiscoveryError, "ConnectionResetError"):
            self.nightly(make_version_file())

    def test_rejects_malformed_registry_responses(self):
        publish_nightly(self.web, skip=("windows",))
        list_tags(self.web, tag_entries(VERSION))
        self.web.add("GET", f"{HUB}/manifests/{windows_tag(VERSION, REVISION)}", (200, {}, b"{not json"))
        with self.assertRaisesRegex(subject.DiscoveryError, "malformed JSON"):
            self.nightly(make_version_file())

    def test_rejects_content_that_does_not_match_its_digest(self):
        windows_child = publish_nightly(self.web)
        list_tags(self.web, tag_entries(VERSION))
        self.web.routes[("GET", f"{HUB}/manifests/{windows_child}")] = [(200, {}, b"{}")]
        with self.assertRaisesRegex(subject.DiscoveryError, "returned content with digest"):
            self.nightly(make_version_file())

    def test_skips_a_candidate_that_is_not_ahead_of_the_current_commit(self):
        publish_nightly(self.web, base=None)
        list_tags(self.web, tag_entries(VERSION))
        self.web.json(f"{GITHUB}/compare/{OLD_REVISION}...{REVISION}", {"status": "behind"})
        with self.assertRaisesRegex(subject.Skip, "is not ahead of the current commit"):
            self.nightly(make_version_file())

    def test_authenticates_with_the_registry_token_challenge(self):
        publish_nightly(self.web)
        list_tags(self.web, tag_entries(VERSION))
        tag_url = f"{HUB}/manifests/{windows_tag(VERSION, REVISION)}"
        challenge = 'Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:x:pull"'
        self.web.routes[("GET", tag_url)].insert(0, (401, {"www-authenticate": challenge}, b""))
        self.web.json("https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Ax%3Apull",
                      {"token": "test-token"})
        self.assertEqual(self.nightly(make_version_file())["integration"]["version"], VERSION)


class SuppliedWindowsDigestTest(DiscoveryTest):
    def test_accepts_a_supplied_windows_child_digest(self):
        windows_child = publish_nightly(self.web, pregate=("deb-amd64",))
        version_file = self.nightly(make_version_file(), windows_digest=windows_child)
        self.assertIsNone(version_file["integration"]["windows"]["source_index_digest"])
        self.assertEqual(version_file["integration"]["windows"]["image"], f"datadog/agent-dev@{windows_child}")
        self.assertEqual(
            version_file["integration"]["antithesis_debug_debs"]["amd64"]["url"],
            agent_version.pregate_debug_deb_url(VERSION, "amd64"),
        )
        self.assertEqual(hub_requests(self.web), [])

    def test_bootstraps_without_a_version_file(self):
        windows_child = publish_nightly(self.web)
        self.assertEqual(self.nightly(windows_digest=windows_child)["integration"]["version"], VERSION)

    def test_recovers_a_nightly_without_a_per_pipeline_tag(self):
        old = nightly_version(45, "89abcde", 160000000)
        windows_child = publish_nightly(self.web, old)
        self.assertEqual(self.nightly(make_version_file(), windows_digest=windows_child)["integration"]["version"], old)

    def test_skips_older_candidates(self):
        windows_child = publish_nightly(self.web)
        merged = make_version_file(version="7.87.0-devel+git.42.0123456.pipeline.170000000")
        merged["integration"]["pipeline_id"] = 170000000
        with self.assertRaisesRegex(subject.Skip, "not newer than the current pipeline 170000000"):
            self.nightly(merged, windows_child)

    def test_skips_a_windows_image_from_a_release_branch(self):
        windows_child = publish_nightly(self.web, version="7.86.2-rc.1", skip=("linux",))
        with self.assertRaisesRegex(subject.Skip, "not an Agent main nightly"):
            self.nightly(make_version_file(), windows_child)

    def test_fails_on_a_windows_version_it_does_not_understand(self):
        windows_child = publish_nightly(self.web, version="7.87.0-nightly.20261116", skip=("linux",))
        with self.assertRaisesRegex(subject.DiscoveryError, "update NIGHTLY_VERSION_RE"):
            self.nightly(make_version_file(), windows_child)


def publish_release(web, version, revision=REVISION, skip=()):
    windows = web.image(DATADOG, "windows", "amd64", labels(version, revision), os_version=WINDOWS_OS)
    if "windows" not in skip:
        web.index(DATADOG, [(windows, {"os": "windows", "architecture": "amd64", "os.version": WINDOWS_OS})],
                  f"{version}-servercore-ltsc2022-jmx")
    publish_linux(web, DATADOG, f"{version}-full", version, revision, windows_child=windows)
    publish_packages(web, "rc" if "-rc." in version else "release", version)


class ReleaseDiscoveryTest(DiscoveryTest):
    def tags(self, *versions, annotated=()):
        refs = []
        for version in versions:
            if version in annotated:
                tag_sha = hashlib.sha1(version.encode()).hexdigest()
                self.web.json(f"{GITHUB}/git/tags/{tag_sha}", {"object": {"type": "commit", "sha": REVISION}})
                refs.append({"ref": f"refs/tags/{version}", "object": {"type": "tag", "sha": tag_sha}})
            else:
                refs.append({"ref": f"refs/tags/{version}", "object": {"type": "commit", "sha": REVISION}})
        self.web.json(f"{GITHUB}/git/matching-refs/tags/7.87.", refs)

    def test_orders_release_candidates_numerically(self):
        versions = ["7.87.0-rc.2", "7.87.0-rc.10", "7.87.0", "7.87.1", "7.87.1-rc.1"]
        self.assertEqual(
            subject.eligible_versions(versions, "nightly", "x"), ["7.87.1", "7.87.0", "7.87.0-rc.10", "7.87.0-rc.2"]
        )
        self.assertEqual(subject.eligible_versions(versions, "rc", "7.87.0-rc.2"), ["7.87.1", "7.87.0", "7.87.0-rc.10"])
        self.assertEqual(subject.eligible_versions(versions, "release", "7.87.0"), ["7.87.1"])
        self.assertEqual(subject.eligible_versions(["7.87.0-rc.2"], "rc", "7.87.0-rc.10"), [])

    def test_first_complete_release_candidate_replaces_the_inherited_nightly(self):
        self.tags("7.87.0-rc.1", "7.87.0-installer-0.1", "7.87.0-devel", annotated=("7.87.0-rc.1",))
        publish_release(self.web, "7.87.0-rc.1")

        version_file = self.release(make_version_file(target="7.87"))

        self.assertEqual(agent_version.validate_version_file(version_file), [])
        self.assertEqual(version_file["target"], "7.87")
        integration = version_file["integration"]
        self.assertEqual((integration["kind"], integration["version"]), ("rc", "7.87.0-rc.1"))
        self.assertIsNone(integration["pipeline_id"])
        self.assertTrue(integration["linux"]["image"].startswith("registry.datadoghq.com/agent@sha256:"))

    def test_skips_a_release_candidate_with_missing_artifacts(self):
        self.tags("7.87.0-rc.2", "7.87.0-rc.10")
        publish_release(self.web, "7.87.0-rc.2")
        publish_release(self.web, "7.87.0-rc.10", skip=("windows",))
        self.assertEqual(self.release(make_version_file(target="7.87"))["integration"]["version"], "7.87.0-rc.2")

    def test_moves_from_stable_to_stable_patches_only(self):
        self.tags("7.87.0", "7.87.1-rc.1", "7.87.1")
        publish_release(self.web, "7.87.1")
        current = make_version_file("release", "7.87.0", target="7.87")
        self.assertEqual(self.release(current)["integration"]["version"], "7.87.1")

    def test_never_moves_backwards(self):
        self.tags("7.87.0-rc.2", "7.87.0-rc.10")
        with self.assertRaisesRegex(subject.Skip, "no Agent 7.87 release is newer than 7.87.0-rc.10"):
            self.release(make_version_file("rc", "7.87.0-rc.10", target="7.87"))

    def test_keeps_the_current_version_when_every_newer_version_is_incomplete(self):
        self.tags("7.87.0-rc.1")
        publish_release(self.web, "7.87.0-rc.1", skip=("windows",))
        with self.assertRaisesRegex(subject.Skip, "no newer complete release"):
            self.release(make_version_file(target="7.87"))

    def test_a_release_cut_can_replace_a_nightly_from_another_minor(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "version.json"
            other_minor = make_version_file(version="7.88.0-devel+git.1.0123456.pipeline.98765")
            path.write_text(json.dumps(other_minor), encoding="utf-8")
            merged = subject.load_merged_version_file(path, "7.87")
            with self.assertRaisesRegex(agent_version.VersionFileError, "different target"):
                path.write_text(json.dumps(make_version_file(target="7.87")), encoding="utf-8")
                subject.load_merged_version_file(path, "7.86")
        self.tags("7.87.0-rc.3")
        publish_release(self.web, "7.87.0-rc.3")
        self.assertEqual(self.release(merged)["integration"]["version"], "7.87.0-rc.3")

    def test_refuses_to_cross_minors_from_a_release(self):
        merged = make_version_file("rc", "7.86.0-rc.1", target="7.86")
        merged["target"] = "7.87"
        with self.assertRaisesRegex(subject.DiscoveryError, "outside target 7.87"):
            self.release(merged)

    def test_rejects_images_whose_revision_differs_from_the_tag(self):
        self.tags("7.87.0-rc.1")
        publish_release(self.web, "7.87.0-rc.1", revision="e" * 40)
        with self.assertRaisesRegex(subject.Skip, "Linux amd64 image is 7.87.0-rc.1 at e+"):
            self.release(make_version_file(target="7.87"))


class CommandTest(unittest.TestCase):
    def setUp(self):
        environment = unittest.mock.patch.dict(subject.os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        subject.os.environ.pop("GITHUB_OUTPUT", None)
        subject.os.environ.pop("GITHUB_TOKEN", None)

    def test_a_skip_writes_only_the_summary(self):
        web = FakeWeb()
        with tempfile.TemporaryDirectory() as directory:
            merged = Path(directory) / "version.json"
            merged.write_text(json.dumps(make_version_file()), encoding="utf-8")
            output = Path(directory) / "out"
            arguments = subject.argparse.Namespace(
                mode="nightly", merged_file=str(merged), base_branch="main",
                windows_digest=None, target=None, output_dir=output, budget_seconds=1,
            )
            publish_nightly(web, skip=("linux", "deb-arm64"))
            list_tags(web, tag_entries(VERSION))
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(subject.run(arguments, subject.Http(web.transport)), 0)
            self.assertEqual(sorted(path.name for path in output.iterdir()), ["summary.json"])
            self.assertEqual(json.loads((output / "summary.json").read_text())["status"], "skipped")

    def test_a_failed_discovery_says_why_and_writes_no_version_file(self):
        web = FakeWeb()
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "out"
            arguments = subject.argparse.Namespace(
                mode="nightly", merged_file=str(Path(directory) / "missing.json"), base_branch="main",
                windows_digest=None, target=None, output_dir=output, budget_seconds=1,
            )
            stderr = io.StringIO()
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr):
                with unittest.mock.patch.dict(subject.os.environ, {"GITHUB_ACTIONS": "true"}):
                    self.assertEqual(subject.run(arguments, subject.Http(web.transport)), 1)
            self.assertEqual(sorted(path.name for path in output.iterdir()), ["summary.json"])
            summary = json.loads((output / "summary.json").read_text())
            self.assertEqual(summary["status"], "error")
            self.assertIn("Pass --windows-digest", summary["reason"])
            self.assertIn("was not changed", stderr.getvalue())

    def test_a_candidate_writes_the_version_file_and_pull_request_text(self):
        web = FakeWeb()
        publish_nightly(web)
        list_tags(web, tag_entries(VERSION))
        with tempfile.TemporaryDirectory() as directory:
            merged = Path(directory) / "version.json"
            merged.write_text(json.dumps(make_version_file()), encoding="utf-8")
            output = Path(directory) / "out"
            arguments = subject.argparse.Namespace(
                mode="nightly", merged_file=str(merged), base_branch="main", windows_digest=None, target=None,
                output_dir=output, budget_seconds=1,
            )
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(subject.run(arguments, subject.Http(web.transport)), 0)
            candidate = agent_version.load_version_file(output / "datadog-agent-version.json")
            self.assertEqual(candidate["integration"]["version"], VERSION)
            body = (output / "pr-body.md").read_text()
            self.assertIn(f"compare/{OLD_REVISION}...{REVISION}", body)
            self.assertIn("/-/pipelines/170000000", body)
            self.assertIn(VERSION, (output / "pr-title.txt").read_text())
            self.assertEqual((output / "merged-datadog-agent-version.json").read_text(), merged.read_text())


if __name__ == "__main__":
    unittest.main()
