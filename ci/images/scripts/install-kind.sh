#!/usr/bin/env bash
#
# Installs kind (Kubernetes in Docker) on the host system.
#
# When you bump KIND_VERSION, update the checksums from https://github.com/kubernetes-sigs/kind/releases.
# Set KIND_NODE_IMAGE in .gitlab-ci.yml to a node image that the release lists and the mirror has.
# The ddoghq/images repository lists the images in the mirror.
#
set -euo pipefail
set -x

KIND_VERSION="v0.32.0"
KIND_SHA256_AMD64="50030de23cf40a18505f20426f6a8506bedf13c6e509244bd1fa9463721b0f54"
KIND_SHA256_ARM64="b92cd615e97585de8ddade28ed5cd7feb4248d717c233eea5b03c37298900f5d"

if version=$(kind version 2>/dev/null) &&
   [[ "${version}" == "kind ${KIND_VERSION}" || "${version}" == "kind ${KIND_VERSION} "* ]]; then
  exit 0
fi

# Determine the architecture suffix and expected checksum.
case "${TARGETARCH:-$(uname -m)}" in
  amd64|x86_64) ARCH="amd64"; KIND_SHA256="${KIND_SHA256_AMD64}" ;;
  arm64|aarch64) ARCH="arm64"; KIND_SHA256="${KIND_SHA256_ARM64}" ;;
  *) echo "Unsupported architecture: ${TARGETARCH:-$(uname -m)}" >&2; exit 1 ;;
esac

curl -sSL --retry 3 --retry-connrefused --max-time 60 -o /tmp/kind \
    "https://github.com/kubernetes-sigs/kind/releases/download/${KIND_VERSION}/kind-linux-${ARCH}"
echo "${KIND_SHA256}  /tmp/kind" | sha256sum --check
install -m 755 /tmp/kind /usr/local/bin/kind
rm /tmp/kind
