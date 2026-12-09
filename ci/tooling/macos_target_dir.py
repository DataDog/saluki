#!/usr/bin/env python3
"""Keep cargo profile directories between the jobs of a persistent macOS CI host.

The amd64 macOS runners are hosts that keep their disk between jobs. At the start of each job, `git clean` deletes
`target/`, because Git doesn't track it. `link --profile PROFILE` keeps `target/PROFILE/` in a persistent directory, and
puts a link to it in `target/`. `git clean` deletes the link, not the directory that it points to. So cargo builds only
what changed since the last job on the host. The rest of `target/`, such as `target/cargo-timings/`, stays in the
checkout, and each job starts without it.

The persistent directory of a job is `<root>/<slot>/`, and the slot is `CI_CONCURRENT_ID`. It holds:

- `target/PROFILE/`, which `target/PROFILE` in the checkout links to. Its real path also holds `/target/PROFILE/`, so a
  pattern such as `/target/release/agent-data-plane` matches a program that starts from either path.
- `rust-toolchain.toml`, a copy of the file that the last job used.

Before it links, `link` deletes `target/` of the slot in these cases:

- The copy of `rust-toolchain.toml` differs from the file in the checkout. With a new compiler, cargo builds everything
  again.
- `du -sk` reports more than the size limit. Cargo never deletes old artifacts.

`link` does nothing unless `MACOS_PERSISTENT_TARGET` is `true`. It never fails the job. When it can't check or prepare
the persistent directory, it prints a warning and links nothing, so cargo builds in a fresh `target/`.

See "The persistent build directory of the amd64 macOS jobs" in docs/development/panoramic.md.
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
import uuid
from pathlib import Path


ENABLE_VARIABLE = "MACOS_PERSISTENT_TARGET"
SLOT_VARIABLE = "CI_CONCURRENT_ID"
REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
TOOLCHAIN_FILE = "rust-toolchain.toml"
TARGET_DIR = "target"
STALE_PREFIX = "stale-target-"
DEFAULT_MAX_GIB = 40
KIB_PER_GIB = 1024 * 1024
DU_TIMEOUT = 120
NAME_RE = re.compile(r"[A-Za-z0-9_-]+")


class TargetDirError(Exception):
    """The persistent directory could not be checked or prepared."""


def info(message):
    # Flush, so that the message comes before the output of the next command in the job log.
    print(f"[*] {message}", flush=True)


def warn(message):
    print(f"WARNING: {message}", file=sys.stderr, flush=True)


def gib(kib):
    return f"{kib / KIB_PER_GIB:.1f} GiB"


def checked_name(kind, value):
    """Return `value` if it can name a directory, and raise `TargetDirError` otherwise."""
    if not value or not NAME_RE.fullmatch(value):
        raise TargetDirError(f"{value!r} isn't a valid {kind}")
    return value


def disk_usage_kib(path, run=subprocess.run):
    """Return the KiB that `du -sk` reports for `path`."""
    command = ["du", "-sk", str(path)]
    try:
        result = run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=DU_TIMEOUT)
    except subprocess.TimeoutExpired:
        raise TargetDirError(f"`du -sk {path}` ran for more than {DU_TIMEOUT} seconds") from None
    fields = result.stdout.split()
    if result.returncode != 0 or not fields or not fields[0].isdigit():
        raise TargetDirError(f"`du -sk {path}` failed with exit code {result.returncode}: {result.stderr.strip()}")
    return int(fields[0])


def remove_stale(slot_dir):
    """Delete what an interrupted purge left in `slot_dir`."""
    for stale in sorted(slot_dir.glob(f"{STALE_PREFIX}*")):
        try:
            shutil.rmtree(stale)
        except OSError as error:
            warn(f"could not delete {stale}: {error}")


def purge(target):
    """Delete `target`.

    The rename comes first, so that an interrupted delete leaves no partial `target` for the next build. The next run
    deletes what it leaves.
    """
    stale = target.with_name(f"{STALE_PREFIX}{uuid.uuid4().hex}")
    os.rename(target, stale)
    try:
        shutil.rmtree(stale)
    except OSError as error:
        warn(f"could not delete {stale}, which the next job deletes: {error}")


def purge_reason(target, marker, toolchain, max_kib, run=subprocess.run):
    """Return why `target` must go before a build with `toolchain`, or `None` when the build can use it."""
    if not marker.is_file():
        return f"it has no copy of the {TOOLCHAIN_FILE} that built it"
    if marker.read_bytes() != toolchain:
        return f"another {TOOLCHAIN_FILE} built it"
    size = disk_usage_kib(target, run)
    if size > max_kib:
        return f"it holds {gib(size)}, more than the limit of {gib(max_kib)}"
    info(f"Keeping {target}, which holds {gib(size)} of the limit of {gib(max_kib)}")
    return None


def prepare(slot_dir, toolchain, max_kib, run=subprocess.run):
    """Make `target/` of `slot_dir` ready for a build with `toolchain`, the content of `rust-toolchain.toml`.

    Returns the path of `target/` of `slot_dir`.
    """
    slot_dir.mkdir(parents=True, exist_ok=True)
    remove_stale(slot_dir)
    target = slot_dir / TARGET_DIR
    marker = slot_dir / TOOLCHAIN_FILE
    if not target.exists():
        info(f"{target} doesn't exist, so cargo builds everything")
    else:
        reason = purge_reason(target, marker, toolchain, max_kib, run)
        if reason is not None:
            info(f"Deleting {target}, because {reason}")
            purge(target)
    target.mkdir(exist_ok=True)
    partial = marker.with_name(f".{marker.name}.{os.getpid()}")
    partial.write_bytes(toolchain)
    os.replace(partial, marker)
    return target


def link_profile(checkout_target, persistent_target, profile):
    """Link `checkout_target/profile` to `persistent_target/profile`. Return whether the link is in place."""
    persistent = persistent_target / profile
    persistent.mkdir(exist_ok=True)
    link = checkout_target / profile
    if link.is_symlink():
        if Path(os.readlink(link)) == persistent:
            return True
        link.unlink()
    elif link.exists():
        warn(f"{link} isn't a link, so this job keeps it, and builds the {profile} profile in it")
        return False
    checkout_target.mkdir(exist_ok=True)
    link.symlink_to(persistent, target_is_directory=True)
    return True


def link(checkout, root, slot, profiles, max_kib, run=subprocess.run):
    """Link each profile directory of `checkout` into the persistent directory `root/slot`. Return the linked ones."""
    slot = checked_name("slot", slot)
    profiles = [checked_name("profile", profile) for profile in profiles]
    toolchain_file = checkout / TOOLCHAIN_FILE
    try:
        toolchain = toolchain_file.read_bytes()
    except OSError as error:
        raise TargetDirError(f"could not read {toolchain_file}: {error}") from error

    persistent_target = prepare(root / slot, toolchain, max_kib, run)
    linked = []
    for profile in profiles:
        try:
            if link_profile(checkout / TARGET_DIR, persistent_target, profile):
                linked.append(profile)
        except OSError as error:
            warn(f"could not link the {profile} profile: {error}")
    for profile in linked:
        info(f"{checkout / TARGET_DIR / profile} links to {persistent_target / profile}")
    return linked


def default_root():
    return Path.home() / ".cache" / "saluki-ci" / "target"


def command_link(arguments, environ):
    if environ.get(ENABLE_VARIABLE) != "true":
        info(f"{ENABLE_VARIABLE} isn't true, so the build uses the target directory of the checkout")
        return 0
    try:
        slot = arguments.slot or environ.get(SLOT_VARIABLE)
        if slot is None:
            raise TargetDirError(f"{SLOT_VARIABLE} isn't set; pass --slot")
        root = Path(os.path.abspath(arguments.root or default_root()))
        link(arguments.checkout, root, slot, arguments.profile, arguments.max_gib * KIB_PER_GIB)
    # The persistent directory only saves time: any error, including a bug in this script, means a fresh build.
    except Exception as error:
        warn(f"could not prepare the persistent target directory: {error}")
        warn("the build uses the target directory of the checkout")
    return 0


def parse_arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    link_parser = commands.add_parser(
        "link",
        help="link target/PROFILE to a persistent directory, when MACOS_PERSISTENT_TARGET is true",
    )
    link_parser.add_argument("--profile", action="append", required=True,
                             help="a cargo profile whose directory persists; repeat it for more profiles")
    link_parser.add_argument("--root", type=Path,
                             help="the directory that holds the slots (default: ~/.cache/saluki-ci/target)")
    link_parser.add_argument("--slot", help=f"the slot of this job (default: ${SLOT_VARIABLE})")
    link_parser.add_argument("--max-gib", type=int, default=DEFAULT_MAX_GIB,
                             help=f"delete the persistent directory when it holds more (default: {DEFAULT_MAX_GIB})")
    link_parser.add_argument("--checkout", type=Path, default=REPOSITORY_ROOT,
                             help="the checkout whose target/ gets the links (default: this repository)")
    return parser.parse_args(argv)


def main(argv=None, environ=None):
    environ = os.environ if environ is None else environ
    arguments = parse_arguments(argv)
    return command_link(arguments, environ)


if __name__ == "__main__":
    raise SystemExit(main())
