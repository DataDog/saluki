import contextlib
import importlib.util
import io
import os
import subprocess
import tempfile
import unittest
import unittest.mock
from pathlib import Path


TOOLING = Path(__file__).parent
spec = importlib.util.spec_from_file_location("macos_target_dir", TOOLING / "macos_target_dir.py")
subject = importlib.util.module_from_spec(spec)
spec.loader.exec_module(subject)


TOOLCHAIN = b'[toolchain]\nchannel = "1.96.0"\n'
NEW_TOOLCHAIN = b'[toolchain]\nchannel = "1.97.0"\n'
LIMIT_KIB = 40 * subject.KIB_PER_GIB


def quiet(function, *args, **kwargs):
    """Call `function` and return its result and everything that it printed."""
    with contextlib.redirect_stdout(io.StringIO()) as stdout, contextlib.redirect_stderr(io.StringIO()) as stderr:
        result = function(*args, **kwargs)
    return result, stdout.getvalue() + stderr.getvalue()


def failing_du(command, **options):
    return subprocess.CompletedProcess(command, 1, "", "du: target: Permission denied")


def slow_du(command, **options):
    raise subprocess.TimeoutExpired(command, options["timeout"])


class Checkout(unittest.TestCase):
    """A checkout with `rust-toolchain.toml`, and an empty root for the persistent directories."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        base = Path(directory.name).resolve()
        self.checkout = base / "builds" / "runner" / "0" / "saluki"
        self.checkout.mkdir(parents=True)
        (self.checkout / "rust-toolchain.toml").write_bytes(TOOLCHAIN)
        self.root = base / "cache"
        self.slot_dir = self.root / "0"
        self.persistent = self.slot_dir / "target"

    def link(self, profiles=("release",), max_kib=LIMIT_KIB, run=subprocess.run, slot="0"):
        linked, self.output = quiet(subject.link, self.checkout, self.root, slot, list(profiles), max_kib, run)
        return linked

    def build(self, profile="release", name="agent-data-plane", content=b"binary\n"):
        """Write a file the way cargo does, through `target/` of the checkout."""
        path = self.checkout / "target" / profile / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        return path

    def git_clean(self):
        """Delete `target/` of the checkout, as `git clean -ffdx` does at the start of a job."""
        subject.shutil.rmtree(self.checkout / "target")


class LinkTest(Checkout):
    def test_first_link_creates_the_persistent_directory(self):
        self.assertEqual(self.link(), ["release"])
        link = self.checkout / "target" / "release"
        self.assertTrue(link.is_symlink())
        self.assertEqual(Path(os.readlink(link)), self.persistent / "release")
        self.assertEqual((self.slot_dir / "rust-toolchain.toml").read_bytes(), TOOLCHAIN)
        self.assertIn("so cargo builds everything", self.output)

    def test_build_output_outlives_the_checkout(self):
        self.link()
        self.build()
        self.git_clean()
        self.assertEqual(self.link(), ["release"])
        self.assertEqual((self.checkout / "target" / "release" / "agent-data-plane").read_bytes(), b"binary\n")
        self.assertIn("Keeping", self.output)

    def test_only_the_named_profiles_persist(self):
        self.link(profiles=["release"])
        self.build(profile="optimized-release")
        self.build(profile="release")
        self.assertFalse((self.checkout / "target" / "optimized-release").is_symlink())
        self.assertEqual(sorted(path.name for path in self.persistent.iterdir()), ["release"])

    def test_several_profiles_persist(self):
        self.assertEqual(self.link(profiles=["release", "optimized-release"]), ["release", "optimized-release"])
        self.assertTrue((self.checkout / "target" / "optimized-release").is_symlink())

    def test_programs_match_the_cleanup_patterns_through_either_path(self):
        self.link()
        program = self.build()
        # before_script stops leftover programs with `pkill -f /target/release/agent-data-plane`.
        pattern = "/target/release/agent-data-plane"
        self.assertIn(pattern, str(program))
        self.assertIn(pattern, str(program.resolve()))
        self.assertNotEqual(program.resolve(), program)

    def test_new_toolchain_deletes_the_persistent_directory(self):
        self.link()
        self.build()
        (self.checkout / "rust-toolchain.toml").write_bytes(NEW_TOOLCHAIN)
        self.git_clean()
        self.assertEqual(self.link(), ["release"])
        self.assertIn("another rust-toolchain.toml built it", self.output)
        self.assertFalse((self.persistent / "release" / "agent-data-plane").exists())
        self.assertEqual((self.slot_dir / "rust-toolchain.toml").read_bytes(), NEW_TOOLCHAIN)

    def test_missing_toolchain_copy_deletes_the_persistent_directory(self):
        (self.persistent / "release").mkdir(parents=True)
        (self.persistent / "release" / "old").write_bytes(b"old\n")
        self.link()
        self.assertIn("it has no copy of the rust-toolchain.toml", self.output)
        self.assertFalse((self.persistent / "release" / "old").exists())

    def test_directory_over_the_limit_is_deleted(self):
        self.link()
        self.build(content=os.urandom(64 * 1024))
        self.git_clean()
        self.assertEqual(self.link(max_kib=16), ["release"])
        self.assertIn("more than the limit", self.output)
        self.assertEqual(list((self.persistent / "release").iterdir()), [])

    def test_directory_under_the_limit_is_kept(self):
        self.link()
        self.build(content=os.urandom(64 * 1024))
        self.git_clean()
        self.link(max_kib=1024)
        self.assertTrue((self.persistent / "release" / "agent-data-plane").exists())

    def test_failed_size_check_links_nothing(self):
        self.link()
        self.git_clean()
        for run in (failing_du, slow_du):
            with self.subTest(run=run.__name__):
                with self.assertRaises(subject.TargetDirError):
                    self.link(run=run)
                self.assertFalse((self.checkout / "target").exists())

    def test_interrupted_purge_is_cleaned_up(self):
        stale = self.slot_dir / f"{subject.STALE_PREFIX}leftover"
        (stale / "release").mkdir(parents=True)
        (stale / "release" / "old").write_bytes(b"old\n")
        self.link()
        self.assertFalse(stale.exists())

    def test_failed_delete_of_a_purge_is_a_warning(self):
        self.link()
        self.build()
        (self.checkout / "rust-toolchain.toml").write_bytes(NEW_TOOLCHAIN)
        self.git_clean()
        with unittest.mock.patch.object(subject.shutil, "rmtree", side_effect=PermissionError("denied")):
            self.assertEqual(self.link(), ["release"])
        self.assertIn("which the next job deletes", self.output)
        # The rename still gives the build an empty directory.
        self.assertEqual(list((self.persistent / "release").iterdir()), [])

    def test_real_directory_in_the_checkout_is_kept(self):
        self.build()
        self.assertEqual(self.link(), [])
        self.assertIn("isn't a link, so this job keeps it", self.output)
        self.assertEqual((self.checkout / "target" / "release" / "agent-data-plane").read_bytes(), b"binary\n")

    def test_link_to_another_directory_is_replaced(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir(parents=True)
        (self.checkout / "target").mkdir()
        (self.checkout / "target" / "release").symlink_to(elsewhere)
        self.assertEqual(self.link(), ["release"])
        self.assertEqual(Path(os.readlink(self.checkout / "target" / "release")), self.persistent / "release")
        self.assertTrue(elsewhere.is_dir())

    def test_existing_link_is_kept(self):
        self.link()
        self.assertEqual(self.link(), ["release"])

    def test_invalid_names_are_errors(self):
        for slot, profile in (("../0", "release"), ("", "release"), ("0", "../release"), ("0", "release/x")):
            with self.subTest(slot=slot, profile=profile):
                with self.assertRaises(subject.TargetDirError):
                    self.link(profiles=[profile], slot=slot)

    def test_missing_toolchain_file_is_an_error(self):
        (self.checkout / "rust-toolchain.toml").unlink()
        with self.assertRaises(subject.TargetDirError):
            self.link()


class GitCleanTest(Checkout):
    """`git clean -ffdx` deletes the links in `target/`, and leaves the directories that they point to."""

    def test_git_clean_keeps_the_persistent_directory(self):
        # A Git hook exports variables such as GIT_INDEX_FILE. Without this, Git works on the caller's repository.
        environment = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        environment["GIT_CEILING_DIRECTORIES"] = str(self.checkout.parent)

        def git(*arguments):
            subprocess.run(["git", *arguments], cwd=self.checkout, env=environment, check=True,
                           stdout=subprocess.DEVNULL)

        (self.checkout / ".gitignore").write_text("target/\n", encoding="utf-8")
        git("init", "--quiet")
        self.link()
        self.build()
        status = subprocess.run(["git", "status", "--porcelain", "--untracked-files=all"], cwd=self.checkout,
                                env=environment, check=True, stdout=subprocess.PIPE, text=True).stdout
        self.assertNotIn("target", status)
        git("clean", "-ffdx", "--quiet")
        self.assertFalse((self.checkout / "target").exists())
        self.assertEqual((self.persistent / "release" / "agent-data-plane").read_bytes(), b"binary\n")


class CommandTest(Checkout):
    def main(self, environ, *argv):
        argv = ["link", "--profile", "release", "--root", str(self.root), "--checkout", str(self.checkout), *argv]
        code, self.output = quiet(subject.main, argv, environ)
        return code

    def test_disabled_links_nothing(self):
        self.assertEqual(self.main({"CI_CONCURRENT_ID": "0"}), 0)
        self.assertIn("MACOS_PERSISTENT_TARGET isn't true", self.output)
        self.assertFalse(self.root.exists())
        self.assertFalse((self.checkout / "target").exists())

    def test_enabled_links_the_slot_of_the_job(self):
        self.assertEqual(self.main({"MACOS_PERSISTENT_TARGET": "true", "CI_CONCURRENT_ID": "3"}), 0)
        link = self.checkout / "target" / "release"
        self.assertEqual(Path(os.readlink(link)), self.root / "3" / "target" / "release")

    def test_slot_option_overrides_the_variable(self):
        self.assertEqual(self.main({"MACOS_PERSISTENT_TARGET": "true", "CI_CONCURRENT_ID": "3"}, "--slot", "7"), 0)
        self.assertTrue((self.root / "7" / "target" / "release").is_dir())

    def test_size_limit_is_in_gib(self):
        captured = {}

        def link(checkout, root, slot, profiles, max_kib, run=subprocess.run):
            captured["max_kib"] = max_kib
            return profiles

        with unittest.mock.patch.object(subject, "link", side_effect=link):
            self.main({"MACOS_PERSISTENT_TARGET": "true", "CI_CONCURRENT_ID": "0"}, "--max-gib", "2")
        self.assertEqual(captured["max_kib"], 2 * 1024 * 1024)

    def test_missing_slot_is_a_warning(self):
        self.assertEqual(self.main({"MACOS_PERSISTENT_TARGET": "true"}), 0)
        self.assertIn("CI_CONCURRENT_ID isn't set", self.output)
        self.assertFalse((self.checkout / "target").exists())

    def test_any_error_is_a_warning(self):
        with unittest.mock.patch.object(subject, "prepare", side_effect=KeyError("HOME")):
            self.assertEqual(self.main({"MACOS_PERSISTENT_TARGET": "true", "CI_CONCURRENT_ID": "0"}), 0)
        self.assertIn("the build uses the target directory of the checkout", self.output)
        self.assertFalse((self.checkout / "target").exists())

    def test_profile_is_required(self):
        with self.assertRaises(SystemExit) as raised:
            quiet(subject.main, ["link"], {})
        self.assertEqual(raised.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
