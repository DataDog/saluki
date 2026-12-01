#!/usr/bin/env sh
#
# Makes apt tolerate an outage of the default Ubuntu or Debian package mirror.
#
# By default, an Ubuntu or Debian image gets packages from one mirror. When that mirror is down,
# `apt-get update` fails. When that mirror is slow, apt waits until the CI job times out. This script
# does two things to prevent this:
#
# - It sets a short per-request timeout. A slow mirror then gives a fast error, and apt moves to the
#   next mirror.
# - It adds a second, independent mirror to each apt source:
#   - Ubuntu (amd64): archive.ubuntu.com, then mirror.leaseweb.net/ubuntu.
#   - Ubuntu (ports architectures, such as arm64): ports.ubuntu.com, then mirror.leaseweb.net/ubuntu-ports.
#   - Debian: cdn-aws.deb.debian.org (CloudFront), then deb.debian.org (Fastly).
#
# The script also sends security.ubuntu.com traffic to the mirrors above, because they also carry the
# security pocket. apt verifies the signature of each index, so a third-party mirror cannot change what
# gets installed.
#
# The script supports both apt source formats:
#
# - deb822 (`*.sources`, Ubuntu 24.04+ and Debian 12+): the `URIs:` field lists all mirrors in order.
# - one-line (`sources.list`, Ubuntu 22.04 and earlier): the format allows only one URI per line, so
#   each line gets a copy that uses the fallback mirror.
#
# The script changes nothing unless `CI` is `true`, so local builds and shipped images keep the stock
# apt configuration. It is safe to run more than once. It must run as root, before `apt-get update`.
#
# This approach comes from the Datadog Agent's Dockerfiles (see `Dockerfiles/agent/Dockerfile` in
# DataDog/datadog-agent), except for the one-line format, as described below.

set -eu

if [ "${CI:-}" != "true" ]; then
    exit 0
fi

if [ ! -d /etc/apt ]; then
    echo "[*] No apt configuration found; skipping apt mirror hardening."
    exit 0
fi

echo "[*] Hardening apt against package mirror outages..."

ubuntu_main_mirrors="http://archive.ubuntu.com/ubuntu http://mirror.leaseweb.net/ubuntu"
ubuntu_ports_mirrors="http://ports.ubuntu.com/ubuntu-ports http://mirror.leaseweb.net/ubuntu-ports"
debian_main_mirrors="http://cdn-aws.deb.debian.org/debian http://deb.debian.org/debian"
debian_security_mirrors="http://cdn-aws.deb.debian.org/debian-security http://deb.debian.org/debian-security"

# Fail fast on a slow or unreachable mirror. `Acquire::http::Timeout` is a per-connection idle timeout,
# so a mirror that stalls gives an error after 10 seconds. Keep the default `Acquire::Retries` (3, with
# backoff, since apt 2.3) so that a transient error still gets retried. Against a stalled mirror, the
# retries add only a few seconds.
mkdir -p /etc/apt/apt.conf.d
printf 'Acquire::http::Timeout "10";\nAcquire::https::Timeout "10";\n' \
    > /etc/apt/apt.conf.d/99saluki-mirror-resilience

# deb822 sources: replace a single default URI with an ordered list of mirrors. The patterns match only
# a line with exactly one URI, so a second run changes nothing.
for sources in /etc/apt/sources.list.d/ubuntu.sources /etc/apt/sources.list.d/debian.sources; do
    if [ -f "${sources}" ]; then
        sed -i -E \
            -e "s#^(URIs:[[:space:]]+)https?://([a-z0-9.-]*\\.)?archive\\.ubuntu\\.com/ubuntu/?[[:space:]]*\$#\\1${ubuntu_main_mirrors}#" \
            -e "s#^(URIs:[[:space:]]+)https?://security\\.ubuntu\\.com/ubuntu/?[[:space:]]*\$#\\1${ubuntu_main_mirrors}#" \
            -e "s#^(URIs:[[:space:]]+)https?://([a-z0-9.-]*\\.)?ports\\.ubuntu\\.com/ubuntu-ports/?[[:space:]]*\$#\\1${ubuntu_ports_mirrors}#" \
            -e "s#^(URIs:[[:space:]]+)https?://deb\\.debian\\.org/debian/?[[:space:]]*\$#\\1${debian_main_mirrors}#" \
            -e "s#^(URIs:[[:space:]]+)https?://deb\\.debian\\.org/debian-security/?[[:space:]]*\$#\\1${debian_security_mirrors}#" \
            "${sources}"
        echo "[*] Added fallback mirrors to ${sources}."
    fi
done

# One-line sources: normalize each default URI to the primary mirror, then add a copy of the line that
# uses the fallback mirror. apt treats the two lines as two sources of the same packages, as it does for
# a deb822 `URIs:` list. Do not use the `mirror+file:` method here: on apt 2.4 (Ubuntu 22.04), it waits
# indefinitely when the first mirror is unreachable. The fallback mirror marks a file that this script
# already changed, so a second run changes nothing.
if [ -f /etc/apt/sources.list ] && ! grep -q 'mirror\.leaseweb\.net' /etc/apt/sources.list; then
    sed -i -E \
        -e 's#https?://security\.ubuntu\.com/ubuntu/?([[:space:]])#http://archive.ubuntu.com/ubuntu/\1#' \
        -e 's#https?://([a-z0-9.-]*\.)?archive\.ubuntu\.com/ubuntu/?([[:space:]])#http://archive.ubuntu.com/ubuntu/\2#' \
        -e 's#https?://([a-z0-9.-]*\.)?ports\.ubuntu\.com/ubuntu-ports/?([[:space:]])#http://ports.ubuntu.com/ubuntu-ports/\2#' \
        -e '/^[[:space:]]*deb(-src)?[[:space:]].*http:\/\/archive\.ubuntu\.com\/ubuntu\//{p;s#http://archive\.ubuntu\.com/ubuntu/#http://mirror.leaseweb.net/ubuntu/#;}' \
        -e '/^[[:space:]]*deb(-src)?[[:space:]].*http:\/\/ports\.ubuntu\.com\/ubuntu-ports\//{p;s#http://ports\.ubuntu\.com/ubuntu-ports/#http://mirror.leaseweb.net/ubuntu-ports/#;}' \
        /etc/apt/sources.list
    if grep -q 'mirror\.leaseweb\.net' /etc/apt/sources.list; then
        echo "[*] Added fallback mirrors to /etc/apt/sources.list."
    fi
fi
