# .PHONY: $(MAKECMDGOALS) all
.DEFAULT_GOAL := help

mkfile_path := $(abspath $(lastword $(MAKEFILE_LIST)))
mkfile_dir := $(dir $(mkfile_path))

# High-level settings that ultimately get passed down to build-specific targets and other spots.
export TARGET_ARCH := $(shell uname -m | sed s/x86_64/amd64/ | sed s/aarch64/arm64/)
export BUILD_TARGET := $(or $(BUILD_TARGET),default)
export APP_GIT_HASH := $(or $(CI_COMMIT_SHA),$(shell git rev-parse --short HEAD 2>/dev/null || echo not-in-git))
export APP_BUILD_TIME := $(or $(APP_BUILD_TIME),$(CI_PIPELINE_CREATED_AT),0000-00-00T00:00:00-00:00)

# ADP-specific settings used during builds.
export ADP_APP_GIT_HASH := $(APP_GIT_HASH)
export ADP_APP_VERSION_AUTO := $(shell cat bin/agent-data-plane/Cargo.toml | grep -E "^version = \"" | head -n 1 | cut -d '"' -f 2)
export ADP_APP_VERSION := $(or $(ADP_APP_VERSION),$(ADP_APP_VERSION_AUTO))

# SPDX license-list-data tag used by package-adp-host to harvest THIRD-PARTY-* license texts.
# Pinned to match docker/Dockerfile.agent-data-plane so the host-built tarball ships the same
# set of license texts as the linux Docker artifact; bump in lockstep with the Dockerfile.
export ADP_SPDX_LICENSES_VERSION := 3.28.0

# Cargo subcommand used to build ADP on the host. In CI we wrap the build with `cargo auditable`
# so released binaries embed an SBOM (dependency tree); locally it stays plain `cargo build`.
# GitLab sets CI=true. The Linux Docker build gates this independently via the USE_CARGO_AUDITABLE
# build-arg (see docker/scripts/agent-data-plane/build/10-build-adp.sh); only the host build
# (build-adp-host, used by the macOS release tarball jobs) reads this variable.
ADP_CARGO_BUILD_SUBCMD := build
ifeq ($(CI),true)
override ADP_CARGO_BUILD_SUBCMD = auditable build
endif

# ADP-specific settings used when running.
export ADP_STANDALONE_IPC_CERT_FILE := /tmp/adp-ipc-cert.pem

# The Linux Agent image from `.datadog-agent-version.json`. It's expanded where it's used, so only the recipes that use
# it read the file. It isn't exported, because make would then read the file for every recipe.
DD_AGENT_IMAGE = $(or $(shell $(PYTHON) ci/tooling/agent_version.py get integration.linux.image), \
	$(error could not read integration.linux.image from .datadog-agent-version.json))

# macOS integration-test settings. The Agent package comes from `.datadog-agent-version.json`.
MACOS_TEST_AGENT_DMG_DIR ?= /tmp/saluki-dda-dmg-cache
MACOS_TEST_AGENT_INSTALL_DIR ?= /tmp/saluki-dda/datadog-agent

# General build settings used for tooling, etc.
export GO_BUILD_IMAGE ?= golang:1.23-bullseye
export GO_APP_IMAGE ?= ubuntu:24.04
# TODO: move this to test/output when everyone has it in their gitignore
SALUKI_TEST_OUTPUT_DIR ?= $(CURDIR)/target/test-output
export PANORAMIC_LOG_DIR ?= $(SALUKI_TEST_OUTPUT_DIR)/panoramic

# Pinned nightly toolchain shared by the Miri tests and API-doc generation, both of which rely on
# nightly-only features. Keeping it in one variable ensures the two stay in lockstep; bump here to
# move both at once.
export RUST_NIGHTLY_VERSION ?= nightly-2026-04-11

# Pinned nightly toolchain for the AIX cross-check. AIX has no prebuilt standard library, so the check builds it from
# source, which doesn't work on RUST_NIGHTLY_VERSION or our stable toolchain. Fold this into RUST_NIGHTLY_VERSION once
# that's new enough.
export RUST_AIX_NIGHTLY_VERSION ?= nightly-2026-08-25

# Tool configuration.
export AUTOINSTALL ?= true
export CARGO_BIN_DIR := $(shell echo "${HOME}/.cargo/bin")
export CARGO_BINSTALL_STRATEGIES ?= crate-meta-data,compile
ifeq ($(CI),true)
	override CARGO_BINSTALL_STRATEGIES = compile
endif
export CARGO_TOOL_VERSION_cargo-binstall ?= 1.28.0
export CARGO_TOOL_VERSION_dd-rust-license-tool ?= 1.0.7
export CARGO_TOOL_VERSION_cargo-deny ?= 0.22.0
export CARGO_TOOL_VERSION_cargo-hack ?= 0.6.46
export CARGO_TOOL_VERSION_cargo-nextest ?= 0.9.152
export CARGO_TOOL_VERSION_cargo-xwin ?= 0.24.1
export CARGO_TOOL_VERSION_cargo-autoinherit ?= 0.1.6
export CARGO_TOOL_VERSION_cargo-sort ?= 1.0.9
export CARGO_TOOL_VERSION_dummyhttp ?= 1.1.3
export CARGO_TOOL_VERSION_cargo-machete ?= 0.9.2
export CARGO_TOOL_VERSION_rustfilt ?= 0.2.2
export CARGO_TOOL_VERSION_cargo-auditable ?= 0.7.7
# renovate: datasource=github-releases depName=DataDog/ddprof
export DDPROF_VERSION ?= 0.27.1
# renovate: datasource=github-releases depName=DataDog/lading
export LADING_VERSION ?= 0.34.0

# Windows cross-compilation settings. These targets currently assume a local macOS host.
export WINDOWS_CROSS_TARGET ?= x86_64-pc-windows-msvc
export WINDOWS_CROSS_LLVM_BIN ?= /opt/homebrew/opt/llvm/bin
export WINDOWS_CROSS_CARGO_ARGS ?= --package agent-data-plane

# Version of source repositories (Git tag, branch, or full commit SHA) for vendored Protocol Buffers definitions.
#
# The Datadog Agent is pinned to a commit on `main` until a release branch includes DataDog/datadog-agent#58951 (the
# optional `process_instance_id` in remote-agent registration). Move this to that release branch when it exists.
export PROTOBUF_SRC_REPO_DD_AGENT ?= b13554d0c66277f2f30ee190c2540d1d872ce14a
export PROTOBUF_SRC_REPO_AGENT_PAYLOAD ?= v5.0.215
export PROTOBUF_SRC_REPO_CONTAINERD ?= v2.2.0
export PROTOBUF_SRC_REPO_SKETCHES_GO ?= v1.4.7

FMT_YELLOW = \033[0;33m
FMT_BLUE = \033[0;36m
FMT_SALUKI_LOGO = \033[1m\033[38;5;55m
FMT_END = \033[0m

# "One weird trick!" https://www.gnu.org/software/make/manual/make.html#Syntax-of-Functions
EMPTY:=
SPACE:= ${EMPTY} ${EMPTY}
COMMA:= ,

.PHONY: help
help:
	@printf -- "${FMT_SALUKI_LOGO} .----------------. .----------------. .----------------. .----------------. .----------------. .----------------.${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| .--------------. | .--------------. | .--------------. | .--------------. | .--------------. | .--------------. |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |    _______   | | |      __      | | |   _____      | | | _____  _____ | | |  ___  ____   | | |     _____    | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |   /  ___  |  | | |     /  \     | | |  |_   _|     | | ||_   _||_   _|| | | |_  ||_  _|  | | |    |_   _|   | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |  |  (__ \_|  | | |    / /\ \    | | |    | |       | | |  | |    | |  | | |   | |_/ /    | | |      | |     | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |   '.___\`-.   | | |   / ____ \   | | |    | |   _   | | |  | '    ' |  | | |   |  __'.    | | |      | |     | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |  |\`\____) |  | | | _/ /    \ \_ | | |   _| |__/ |  | | |   \ \`--' /   | | |  _| |  \ \_  | | |     _| |_    | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |  |_______.'  | | ||____|  |____|| | |  |________|  | | |    \`.__.'    | | | |____||____| | | |    |_____|   | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| |              | | |              | | |              | | |              | | |              | | |              | |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO}| '--------------' | '--------------' | '--------------' | '--------------' | '--------------' | '--------------' |${FMT_END}\n"
	@printf -- "${FMT_SALUKI_LOGO} '----------------' '----------------' '----------------' '----------------' '----------------' '----------------'${FMT_END}\n"
	@printf -- "\n"
	@printf -- "                        An experimental toolkit for building telemetry data planes in Rust.\n"
	@printf -- "\n"
	@printf -- "===================================================================================================================\n\n"
	@printf -- "Want to use ${FMT_YELLOW}\`docker\`${FMT_END} or ${FMT_YELLOW}\`podman\`${FMT_END}? Set ${FMT_YELLOW}\`CONTAINER_TOOL\`${FMT_END} environment variable. (Defaults to ${FMT_YELLOW}\`docker\`${FMT_END})\n"
	@printf -- "\n"
	@awk 'BEGIN {FS = ":.*##"; printf "Usage: make ${FMT_BLUE}<target>${FMT_END}\n"} /^[a-zA-Z0-9_-]+:.*?##/ { printf "  ${FMT_BLUE}%-46s${FMT_END} %s\n", $$1, $$2 } /^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } ' $(MAKEFILE_LIST)

##@ Building

.PHONY: build-adp-base
build-adp-base: check-rust-build-tools
build-adp-base:
	@echo "[*] Building ADP locally (profile: $(BUILD_PROFILE))"
	@APP_GIT_HASH="$(ADP_APP_GIT_HASH)" \
	APP_BUILD_TIME="$(APP_BUILD_TIME)" \
	cargo build --profile $(BUILD_PROFILE) --package agent-data-plane

.PHONY: build-adp
build-adp: override BUILD_PROFILE=devel
build-adp: build-adp-base
build-adp: ## Builds the ADP binary in debug mode

.PHONY: build-adp-release
build-adp-release: override BUILD_PROFILE=release
build-adp-release: build-adp-base
build-adp-release: ## Builds the ADP binary in release mode

.PHONY: build-adp-system-alloc
build-adp-system-alloc: ## Builds the ADP binary in debug mode with the system allocator (useful for memory profiling)
	@$(MAKE) --no-print-directory build-adp-base BUILD_PROFILE=devel RUSTFLAGS="--cfg tokio_unstable --cfg system_allocator"

.PHONY: build-adp-release-system-alloc
build-adp-release-system-alloc: ## Builds the ADP binary in release mode with the system allocator (useful for memory profiling)
	@$(MAKE) --no-print-directory build-adp-base BUILD_PROFILE=release RUSTFLAGS="--cfg tokio_unstable --cfg system_allocator"

.PHONY: build-schema-overlay
build-schema-overlay: check-rust-build-tools
build-schema-overlay: ## Builds the config schema overlay packages
	@echo "[*] Building config schema overlay packages..."
	@cargo build --profile devel --package datadog-agent-config --package datadog-agent-config-docs

.PHONY: build-agent-config-corpus
build-agent-config-corpus: ## Regenerates the Agent config corpus (needs Docker)
	@echo "[*] Regenerating the Agent config corpus..."
	@lib/datadog-agent/config-recorder/regenerate.sh

.PHONY: build-adp-image-base
build-adp-image-base:
	@echo "[*] Building ADP image... (target: ${BUILD_TARGET}, profile: ${BUILD_PROFILE}, features: ${BUILD_FEATURES})"
	@docker build \
		--tag saluki-images/agent-data-plane:$(IMAGE_TAG)-$(BUILD_PROFILE) \
		--tag local.dev/saluki-images/agent-data-plane:$(IMAGE_TAG)-$(BUILD_PROFILE) \
		--build-arg "BUILD_TARGET=$(BUILD_TARGET)" \
		--build-arg "BUILD_PROFILE=$(BUILD_PROFILE)" \
		--build-arg "BUILD_FEATURES=$(BUILD_FEATURES)" \
		--build-arg "APP_GIT_HASH=$(ADP_APP_GIT_HASH)" \
		--file ./docker/Dockerfile.agent-data-plane \
		.

.PHONY: build-adp-image
build-adp-image: override BUILD_PROFILE = devel
build-adp-image: override BUILD_FEATURES = default
build-adp-image: override IMAGE_TAG = testing
build-adp-image: build-adp-image-base
build-adp-image: ## Builds the ADP container image in debug mode

.PHONY: build-adp-image-release
build-adp-image-release: override BUILD_PROFILE = release
build-adp-image-release: override BUILD_FEATURES = default
build-adp-image-release: override IMAGE_TAG = testing
build-adp-image-release: build-adp-image-base
build-adp-image-release: ## Builds the ADP container image in release mode

.PHONY: build-adp-image-fips
build-adp-image-fips: override BUILD_PROFILE = devel
build-adp-image-fips: override BUILD_FEATURES = fips
build-adp-image-fips: override IMAGE_TAG = testing-fips
build-adp-image-fips: build-adp-image-base
build-adp-image-fips: ## Builds the ADP container image in debug mode (FIPS enabled)

.PHONY: build-adp-image-fips-release
build-adp-image-fips-release: override BUILD_PROFILE = release
build-adp-image-fips-release: override BUILD_FEATURES = fips
build-adp-image-fips-release: override IMAGE_TAG = testing-fips
build-adp-image-fips-release: build-adp-image-base
build-adp-image-fips-release: ## Builds the ADP container image in release mode (FIPS enabled)

.PHONY: build-datadog-agent-image
build-datadog-agent-image: build-adp-image ## Builds the converged Datadog Agent/ADP container image (debug mode)
	@echo "[*] Building converged Datadog Agent image... (debug mode)"
	@echo "[*] Using the Agent image $(DD_AGENT_IMAGE) from .datadog-agent-version.json"
	@docker build \
		--tag saluki-images/datadog-agent:testing-devel \
		--tag local.dev/saluki-images/datadog-agent:testing-devel \
		--build-arg "DD_AGENT_IMAGE=$(DD_AGENT_IMAGE)" \
		--build-arg ADP_IMAGE=saluki-images/agent-data-plane:testing-devel \
		--file ./docker/Dockerfile.datadog-agent \
		.

.PHONY: build-datadog-agent-image-release
build-datadog-agent-image-release: build-adp-image-release ## Builds the converged Datadog Agent/ADP container image (release mode)
	@echo "[*] Building converged Datadog Agent image... (release mode)"
	@echo "[*] Using the Agent image $(DD_AGENT_IMAGE) from .datadog-agent-version.json"
	@docker build \
		--tag saluki-images/datadog-agent:testing-release \
		--tag local.dev/saluki-images/datadog-agent:testing-release \
		--build-arg "DD_AGENT_IMAGE=$(DD_AGENT_IMAGE)" \
		--build-arg ADP_IMAGE=saluki-images/agent-data-plane:testing-release \
		--file ./docker/Dockerfile.datadog-agent \
		.

.PHONY: build-gen-statsd-image
build-gen-statsd-image: ## Builds the gen-statsd container image ('latest' tag)
	@echo "[*] Building gen-statsd image..."
	@docker build \
		--tag saluki-images/gen-statsd:latest-release \
		--tag local.dev/saluki-images/gen-statsd:testing \
		--build-arg BUILD_IMAGE=$(GO_BUILD_IMAGE) \
		--build-arg APP_IMAGE=$(GO_APP_IMAGE) \
		--file ./docker/Dockerfile.gen-statsd \
		.


# TODO: Use a suite-neutral name now that integration tests also use this image.
.PHONY: build-correctness-tools-image
build-correctness-tools-image: ## Builds the correctness tools suite (datadog-intake + millstone) container image ('latest' tag)
	@echo "[*] Building correctness tools image (datadog-intake + millstone)..."
	@docker build \
		--tag saluki-images/correctness-tools:latest \
		--tag local.dev/saluki-images/correctness-tools:testing \
		--file ./docker/Dockerfile.correctness-tools \
		.

.PHONY: install-windows-cross-tools
install-windows-cross-tools: check-rust-build-tools ## Installs local macOS tools for Windows Rust cross-compilation
ifneq ($(shell uname -s),Darwin)
	$(error "install-windows-cross-tools currently supports local macOS hosts only")
endif
ifeq ($(shell command -v brew >/dev/null || echo not-found), not-found)
	$(error "Please install Homebrew: https://brew.sh/")
endif
	@echo "[*] Installing Rust Windows target ($(WINDOWS_CROSS_TARGET))..."
	@rustup target add $(WINDOWS_CROSS_TARGET)
	@echo "[*] Ensuring cargo-xwin@$(CARGO_TOOL_VERSION_cargo-xwin) is installed..."
	@test -f "$(CARGO_BIN_DIR)/cargo-xwin" || cargo install cargo-xwin --version "$(CARGO_TOOL_VERSION_cargo-xwin)" --locked
	@echo "[*] Ensuring Homebrew LLVM is installed..."
	@brew list llvm >/dev/null 2>&1 || brew install llvm
	@test -x "$(WINDOWS_CROSS_LLVM_BIN)/llvm-lib" || \
		(echo "Missing llvm-lib at $(WINDOWS_CROSS_LLVM_BIN)/llvm-lib. Set WINDOWS_CROSS_LLVM_BIN or install Homebrew LLVM." && exit 1)

.PHONY: build-windows-cross
build-windows-cross: install-windows-cross-tools ## Builds ADP for Windows from a local macOS host (override WINDOWS_CROSS_CARGO_ARGS as needed)
	@echo "[*] Building Windows cross target ($(WINDOWS_CROSS_TARGET)): cargo build $(WINDOWS_CROSS_CARGO_ARGS)"
	@PATH="$(WINDOWS_CROSS_LLVM_BIN):$$PATH" cargo xwin build --target $(WINDOWS_CROSS_TARGET) $(WINDOWS_CROSS_CARGO_ARGS)

.PHONY: build-proxy-dumper-image
build-proxy-dumper-image: check-proxy-dumper-tools ## Builds the proxy-dumper container image ('latest' tag)
ifeq ($(shell test -d test/build/dd-agent-benchmarks || echo not-found), not-found)
	@echo "[*] Cloning Datadog Agent Benchmarks repository..."
	@mkdir -p test/build
	@git -C test/build clone -q --single-branch --branch=tobz/adp-proxy-dumper-improvements \
		git@github.com:DataDog/datadog-agent-benchmarks.git dd-agent-benchmarks
endif
	@echo "[*] Pulling latest changes from Git and updating vendored dependencies..."
	@git -C test/build/dd-agent-benchmarks pull origin
	@cd test/build/dd-agent-benchmarks/docker/proxy-dumper && go mod vendor
	@echo "[*] Building proxy-dumper image..."
	@docker build \
		--tag saluki-images/proxy-dumper:latest \
		--tag local.dev/saluki-images/proxy-dumper:testing \
		--build-arg BUILD_IMAGE=$(GO_BUILD_IMAGE) \
		--build-arg APP_IMAGE=$(GO_APP_IMAGE) \
		--build-context repo=. \
		--file ./docker/Dockerfile.proxy-dumper \
		test/build/dd-agent-benchmarks/docker/proxy-dumper

.PHONY: check-rust-build-tools
check-rust-build-tools:
ifeq ($(shell command -v cargo >/dev/null || echo not-found), not-found)
	$(error "Please install Rust: https://www.rust-lang.org/tools/install")
endif
ifeq ($(shell command -v jq >/dev/null || echo not-found), not-found)
	$(error "Please install jq: https://jqlang.org/download/")
endif
ifeq ($(shell command -v protoc >/dev/null || echo not-found), not-found)
	$(error "Please install protoc: https://protobuf.dev/installation/")
endif
ifeq ($(shell command -v cargo-binstall >/dev/null || echo not-found), not-found)
	@echo "[*] Installing cargo-binstall@$(CARGO_TOOL_VERSION_cargo-binstall)..."
	@set -eu; \
		host_triple=$$(rustc -vV | awk '/^host:/ { print $$2 }'); \
		case "$$host_triple" in \
			*apple-darwin|*windows*) ext=zip ;; \
			*) ext=tgz ;; \
		esac; \
		asset="cargo-binstall-$$host_triple.full.$$ext"; \
		url="https://github.com/cargo-bins/cargo-binstall/releases/download/v$(CARGO_TOOL_VERSION_cargo-binstall)/$$asset"; \
		tmpdir=$$(mktemp -d); \
		trap 'rm -rf "$$tmpdir"' EXIT; \
		echo "[*] Downloading $$url..."; \
		curl -fsSL "$$url" -o "$$tmpdir/$$asset"; \
		case "$$ext" in \
			zip) unzip -q "$$tmpdir/$$asset" -d "$$tmpdir" ;; \
			tgz) tar -xzf "$$tmpdir/$$asset" -C "$$tmpdir" ;; \
		esac; \
		mkdir -p "$(CARGO_BIN_DIR)"; \
		install -m 0755 "$$tmpdir/cargo-binstall" "$(CARGO_BIN_DIR)/cargo-binstall"
endif

##@ Running

.PHONY: create-dummy-agent-config
create-dummy-agent-config:
	@echo "{}" > /tmp/adp-empty-config.yaml

create-dummy-ipc-cert: $(ADP_STANDALONE_IPC_CERT_FILE)
$(ADP_STANDALONE_IPC_CERT_FILE):
ifeq ($(shell command -v openssl >/dev/null || echo not-found), not-found)
	$(error "Please install OpenSSL.")
endif
	@echo "[*] Generating self-signed TLS certificate for privileged API endpoint..."
	@openssl req -x509 -newkey rsa:2048 -keyout $(ADP_STANDALONE_IPC_CERT_FILE) -out $(ADP_STANDALONE_IPC_CERT_FILE) \
		-days 365 -nodes -subj "/CN=localhost" -batch 2>/dev/null

.PHONY: run-adp
run-adp: build-adp
run-adp: ## Runs ADP locally (debug, requires Datadog Agent for tagging)
ifeq ($(shell test -f /etc/datadog-agent/auth_token || echo not-found), not-found)
	$(error "Authentication token not found at /etc/datadog-agent/auth_token. Is the Datadog Agent running? Is the current user in the right group to access it?")
endif
ifeq ($(shell test -n "$(DD_API_KEY)" || echo not-found), not-found)
	$(error "API key not set. Please set the DD_API_KEY environment variable.")
endif
	@echo "[*] Running ADP..."
	@DD_DATA_PLANE_ENABLED=true DD_DATA_PLANE_DOGSTATSD_ENABLED=true \
	DD_DOGSTATSD_PORT=9191 DD_DOGSTATSD_SOCKET=/tmp/adp-dogstatsd-dgram.sock DD_DOGSTATSD_STREAM_SOCKET=/tmp/adp-dogstatsd-stream.sock \
	DD_AUTH_TOKEN_FILE_PATH=/etc/datadog-agent/auth_token \
	target/devel/agent-data-plane run

.PHONY: run-adp-release
run-adp-release: build-adp-release
run-adp-release: ## Runs ADP locally (release, requires Datadog Agent for tagging)
ifeq ($(shell test -f /etc/datadog-agent/auth_token || echo not-found), not-found)
	$(error "Authentication token not found at /etc/datadog-agent/auth_token. Is the Datadog Agent running? Is the current user in the right group to access it?")
endif
ifeq ($(shell test -n "$(DD_API_KEY)" || echo not-found), not-found)
	$(error "API key not set. Please set the DD_API_KEY environment variable.")
endif
	@echo "[*] Running ADP..."
	@DD_DATA_PLANE_ENABLED=true DD_DATA_PLANE_DOGSTATSD_ENABLED=true \
	DD_DOGSTATSD_PORT=9191 DD_DOGSTATSD_SOCKET=/tmp/adp-dogstatsd-dgram.sock DD_DOGSTATSD_STREAM_SOCKET=/tmp/adp-dogstatsd-stream.sock \
	DD_AUTH_TOKEN_FILE_PATH=/etc/datadog-agent/auth_token \
	target/release/agent-data-plane run

.PHONY: run-adp-standalone
run-adp-standalone: build-adp create-dummy-agent-config create-dummy-ipc-cert
run-adp-standalone: ## Runs ADP locally in standalone mode (debug)
	@echo "[*] Running ADP..."
	@DD_DATA_PLANE_STANDALONE_MODE=true DD_DATA_PLANE_DOGSTATSD_ENABLED=true \
	DD_API_KEY=api-key-adp-standalone DD_HOSTNAME=adp-standalone \
	DD_DOGSTATSD_PORT=9191 DD_DOGSTATSD_SOCKET=/tmp/adp-dogstatsd-dgram.sock DD_DOGSTATSD_STREAM_SOCKET=/tmp/adp-dogstatsd-stream.sock \
	DD_IPC_CERT_FILE_PATH=$(ADP_STANDALONE_IPC_CERT_FILE) \
	target/devel/agent-data-plane --config /tmp/adp-empty-config.yaml run

.PHONY: run-adp-standalone-release
run-adp-standalone-release: build-adp-release create-dummy-agent-config create-dummy-ipc-cert
run-adp-standalone-release: ## Runs ADP locally in standalone mode (release)
	@echo "[*] Running ADP..."
	@DD_DATA_PLANE_STANDALONE_MODE=true DD_DATA_PLANE_DOGSTATSD_ENABLED=true \
	DD_API_KEY=api-key-adp-standalone DD_HOSTNAME=adp-standalone \
	DD_DOGSTATSD_PORT=9191 DD_DOGSTATSD_SOCKET=/tmp/adp-dogstatsd-dgram.sock DD_DOGSTATSD_STREAM_SOCKET=/tmp/adp-dogstatsd-stream.sock \
	DD_IPC_CERT_FILE_PATH=$(ADP_STANDALONE_IPC_CERT_FILE) \
	target/release/agent-data-plane --config /tmp/adp-empty-config.yaml run

##@ Kubernetes

.PHONY: k8s-create-cluster
k8s-create-cluster: check-k8s-tools ## Creates a dedicated Kubernetes cluster (minikube)
	@echo "[*] Creating Kubernetes cluster via minikube..."
	@minikube start --profile=adp-local --container-runtime=containerd --keep-context=true

.PHONY: k8s-install-datadog-agent
k8s-install-datadog-agent: check-k8s-tools k8s-ensure-ns-datadog ## Installs the Datadog Agent (minikube)
ifeq ($(shell test -d test/k8s/charts || echo not-found), not-found)
	@echo "[*] Downloading Datadog Agent Helm chart locally..."
	@git -C test/k8s clone https://github.com/DataDog/helm-charts.git charts
	@helm repo add prometheus https://prometheus-community.github.io/helm-charts
endif
	@git -C test/k8s/charts pull origin
	@helm dependency build ./test/k8s/charts/charts/datadog
ifeq ($(shell helm --kube-context adp-local list 2>&1 | grep datadog || echo not-found), not-found)
	@echo "[*] Installing Datadog Agent..."
	@helm upgrade --install --kube-context adp-local datadog ./test/k8s/charts/charts/datadog \
		--namespace datadog \
		--values ./test/k8s/datadog-agent-values.yaml
endif

.PHONY: k8s-set-dd-api-key
k8s-set-dd-api-key: check-k8s-tools k8s-ensure-ns-datadog ## Creates API key secret for ADP and Datadog Agent (minikube)
	@echo "[*] Creating/updating Kubernetes secret(s) for Datadog Agent..."
	@minikube --profile=adp-local kubectl -- --context adp-local -n datadog delete secret datadog-secret --ignore-not-found
	@echo ${DD_API_KEY} | minikube --profile=adp-local kubectl -- --context adp-local -n datadog create secret generic datadog-secret --from-file=api-key=/dev/stdin --from-literal=app-key=fake-app-key

.PHONY: k8s-push-adp-image
k8s-push-adp-image: check-k8s-tools build-adp-image ## Loads the ADP container image (minikube)
	@echo "[*] Pushing ADP image to cluster..."
	@minikube --profile=adp-local image load local.dev/saluki-images/agent-data-plane:testing --overwrite=true

.PHONY: k8s-push-datadog-agent-image
k8s-push-datadog-agent-image: check-k8s-tools build-datadog-agent-image ## Loads the converged Datadog Agent container image (minikube)
	@echo "[*] Pushing converged Datadog Agent image to cluster..."
	@minikube --profile=adp-local image load local.dev/saluki-images/datadog-agent:testing --overwrite=true

.PHONY: k8s-deploy-statsd-generator
k8s-deploy-statsd-generator: check-k8s-tools k8s-ensure-ns-adp-testing build-gen-statsd-image ## Creates the statsd-generator deployment (minikube)
	@echo "[*] Deleting existing statsd-generator deployment..."
	@minikube --profile=adp-local kubectl -- --context adp-local -n adp-testing delete deployment statsd-generator --ignore-not-found=true
	@echo "[*] Pushing gen-statsd image to cluster..."
	@minikube --profile=adp-local image load local.dev/saluki-images/gen-statsd:testing --overwrite=true
	@echo "[*] Creating statsd-generator deployment..."
	@minikube --profile=adp-local kubectl -- --context adp-local -n adp-testing apply -f ./test/k8s/statsd-generator.yaml

.PHONY: k8s-deploy-proxy-dumper
k8s-deploy-proxy-dumper: check-k8s-tools k8s-ensure-ns-adp-testing build-proxy-dumper-image ## Creates the proxy-dumper deployment (minikube)
	@echo "[*] Deleting existing proxy-dumper deployment..."
	@minikube --profile=adp-local kubectl -- --context adp-local -n adp-testing delete deployment proxy-dumper --ignore-not-found=true
	@echo "[*] Pushing proxy-dumper image to cluster..."
	@minikube --profile=adp-local image load local.dev/saluki-images/proxy-dumper:testing --overwrite=true
	@echo "[*] Creating proxy-dumper deployment..."
	@minikube --profile=adp-local kubectl -- --context adp-local -n adp-testing apply -f ./test/k8s/proxy-dumper.yaml

.PHONY: k8s-tail-adp-logs
k8s-tail-adp-logs: check-k8s-tools ## Tails the container logs for ADP
	@minikube --profile=adp-local kubectl -- --context adp-local -n datadog logs -f daemonset/datadog -c agent-data-plane

.PHONY: k8s-tail-proxy-dumper-logs
k8s-tail-proxy-dumper-logs: check-k8s-tools ## Tails the container logs for proxy-dumper
	@minikube --profile=adp-local kubectl -- --context adp-local -n adp-testing logs -f deployment/proxy-dumper

.PHONY: k8s-ensure-ns-%
k8s-ensure-ns-%: override NS = $(@:k8s-ensure-ns-%=%)
k8s-ensure-ns-%: check-k8s-tools
	@minikube --profile=adp-local kubectl -- --context adp-local get ns ${NS} >/dev/null 2>&1 >/dev/null \
		|| (echo "[*] Creating Kubernetes namespace '${NS}'..." && minikube --profile=adp-local kubectl -- --context adp-local create ns ${NS})

.PHONY: check-k8s-tools
check-k8s-tools:
ifeq ($(shell command -v git >/dev/null || echo not-found), not-found)
	$(error "Please install git.")
endif
ifeq ($(shell command -v helm >/dev/null || echo not-found), not-found)
	$(error "Please install Helm: https://helm.sh/docs/intro/install/")
endif
ifeq ($(shell command -v minikube >/dev/null || echo not-found), not-found)
	$(error "Please install minikube: https://minikube.sigs.k8s.io/docs/start/")
endif

##@ Kind (Correctness Testing)

# kind cluster lifecycle (create, load, delete) is managed by panoramic automatically
# when running kind-runtime tests. Use --no-delete-cluster to keep the cluster alive
# between local runs.

.PHONY: check-kind-tools
check-kind-tools:
ifeq ($(shell command -v kind >/dev/null 2>&1 || echo not-found), not-found)
	$(error "Please install kind: https://kind.sigs.k8s.io/docs/user/quick-start/#installation")
endif
ifeq ($(shell command -v kubectl >/dev/null 2>&1 || echo not-found), not-found)
	$(error "Please install kubectl: https://kubernetes.io/docs/tasks/tools/")
endif

.PHONY: check-proxy-dumper-tools
check-proxy-dumper-tools:
	@command -v go >/dev/null || { echo "Please install Go." >&2; exit 1; }
	@timeout 5s git remote show https://github.com/DataDog/dd-source >/dev/null 2>&1 || { \
		echo "Please ensure Git is configured correctly to access private/internal Datadog repositories." >&2; \
		exit 1; \
	}

##@ Checking

.PHONY: check-lint-tools
check-lint-tools:
ifeq ($(shell command -v vale >/dev/null || echo not-found), not-found)
	$(error "Please install Vale: https://vale.sh/docs/install")
endif

.PHONY: check-all
check-all: ## Check everything
check-all: check-fmt check-clippy check-docs check-review-guidelines check-deny check-fips-module check-licenses check-unused-deps generate-api-docs check-features check-aix-cross

.PHONY: generate-api-docs
generate-api-docs: check-rust-build-tools ensure-rust-nightly
generate-api-docs: ## Check that API documentation builds without errors
	@echo "[*] Checking API documentation build..."
	@RUSTDOCFLAGS="--enable-index-page -Zunstable-options" cargo +$(RUST_NIGHTLY_VERSION) doc --no-deps -Zrustdoc-map --lib

.PHONY: check-clippy
check-clippy: check-rust-build-tools
check-clippy: ## Check Rust source code with Clippy
	@echo "[*] Checking Clippy lints..."
	@cargo clippy --all-targets --workspace -- -D warnings

.PHONY: check-deny
check-deny: check-rust-build-tools cargo-install-cargo-deny
check-deny: ## Check all crate dependencies for outstanding advisories or usage restrictions
	@echo "[*] Checking for dependency advisories, license conflicts, and untrusted dependency sources..."
	@cargo deny check --hide-inclusion-graph --show-stats

.PHONY: check-deny-ci
check-deny-ci: check-rust-build-tools cargo-install-cargo-deny
check-deny-ci: ## Like check-deny, but on non-main branches only fails on advisories not already present on main
	@./ci/tooling/check-deny.sh

.PHONY: check-fips-module
check-fips-module: check-rust-build-tools
check-fips-module: ## Check that FIPS builds use a FIPS 140-3 certified AWS-LC FIPS module
	@./ci/tooling/check-fips-module.sh

.PHONY: check-fmt
check-fmt: check-rust-build-tools ensure-rust-nightly cargo-install-cargo-sort
check-fmt: ## Check that all Rust source files are formatted properly
	@echo "[*] Checking Rust source code formatting..."
	@cargo +$(RUST_NIGHTLY_VERSION) fmt -- --check
	@echo "[*] Checking Cargo.toml formatting..."
	@cargo sort --workspace . --check >/dev/null

.PHONY: check-licenses
check-licenses: check-rust-build-tools cargo-install-dd-rust-license-tool
check-licenses: ## Check that the third-party license file is up to date
	@echo "[*] Checking if third-party license file is up-to-date..."
	@$(HOME)/.cargo/bin/dd-rust-license-tool check

.PHONY: check-features
check-features: check-rust-build-tools cargo-install-cargo-hack
check-features: ## Checks that all packages with feature flags can be built with different flag combinations
	@echo "[*] Checking feature flag compatibility matrix..."
	@cargo metadata --no-deps --format-version 1 | \
	jq -r '.packages[] | select(.features | del(.default) | length > 0) | .name' | \
	xargs -I {} -- cargo hack --feature-powerset --package {} check --tests --quiet

.PHONY: check-aix-cross
check-aix-cross: check-rust-build-tools ensure-rust-aix-nightly
check-aix-cross: ## Checks that agent-data-plane compiles for AIX (type-checks only, from a non-AIX host)
	@./ci/tooling/check-aix-cross.sh

.PHONY: check-unused-deps
check-unused-deps: check-rust-build-tools cargo-install-cargo-machete
check-unused-deps: ## Checks for any imported dependencies that are not used in code
	@echo "[*] Checking for unused dependencies..."
	@cargo machete

.PHONY: check-docs
check-docs: check-lint-tools
check-docs: ## Checks prose/code documentation against our style guide
	@echo "[*] Checking prose/code documentation against our style guide..."
	@vale --minAlertLevel=error --glob='!{lib/*/target/*,docs/.vitepress/*,docs/development/plans/*,*datadog_configuration*,*codereview_guideline.md}' docs lib bin

.PHONY: sync-docs-config
sync-docs-config: check-lint-tools
sync-docs-config: ## Synchronizes the Vale configuration, updating configured style packages
	@vale sync

##@ Testing

.PHONY: test
test: check-rust-build-tools cargo-install-cargo-nextest
test: ## Runs all unit tests
	@echo "[*] Running unit tests..."
	cargo nextest run --lib --bins --no-fail-fast -E 'not test(/property_test_*/)'

.PHONY: test-container-daemon
test-container-daemon: check-rust-build-tools cargo-install-cargo-nextest build-courier
test-container-daemon: ## Runs the unit tests that need a Docker daemon
	@echo "[*] Running unit tests against the Docker daemon..."
	cargo nextest run -p airlock -p panoramic --run-ignored ignored-only -E 'not test(/kind_tests/)'

.PHONY: test-kind
test-kind: check-rust-build-tools cargo-install-cargo-nextest check-kind-tools build-courier
test-kind: ## Runs the unit tests that need a kind cluster
	@echo "[*] Running unit tests against a kind cluster..."
	cargo nextest run -p panoramic --run-ignored ignored-only -E 'test(/kind_tests/)'

.PHONY: test-property
test-property: check-rust-build-tools cargo-install-cargo-nextest
test-property: ## Runs all property tests
	@echo "[*] Running property tests..."
	@set -eu; \
		targets=$$(./ci/tooling/property-test-targets.sh); \
		set -x; \
		cargo nextest run --no-fail-fast --release $$targets -E 'test(/property_test_*/)'

# The crates that have FIPS-specific code, or that build TLS configurations and check them for FIPS compliance.
FIPS_TEST_PACKAGES := saluki-tls saluki-io saluki-app saluki-components datadog-agent-commons

.PHONY: test-fips
test-fips: check-rust-build-tools cargo-install-cargo-nextest
test-fips: ## Runs the unit tests of crates with FIPS-specific behavior in a FIPS build (needs Go and CMake)
	@echo "[*] Running unit tests of FIPS-specific crates in a FIPS build..."
	cargo nextest run --lib --no-fail-fast $(addprefix -p ,$(FIPS_TEST_PACKAGES)) \
		--features saluki-tls/fips,saluki-components/fips -E 'not test(/property_test_*/)'

.PHONY: test-docs
test-docs: check-rust-build-tools
test-docs: ## Runs all doctests
	@echo "[*] Running doctests..."
	cargo test --workspace --exclude containerd-protos --exclude datadog-protos --exclude otlp-protos --doc

.PHONY: test-miri
test-miri: check-rust-build-tools ensure-rust-miri
test-miri: ## Runs all Miri-specific unit tests
	@echo "[*] Running Miri-specific unit tests..."
	cargo +$(RUST_NIGHTLY_VERSION) miri test -p stringtheory

.PHONY: test-loom
test-loom: check-rust-build-tools cargo-install-cargo-nextest
test-loom: ## Runs all Loom-specific unit tests
	@echo "[*] Running Loom-specific unit tests..."
	cargo nextest run --release --features loom -p stringtheory -p saluki-core -p saluki-metrics loom_tests

# Verification and measurement apparatus for lib/go-regex. The crates under lib/go-regex/verify are standalone (not
# workspace members) and need a Go toolchain; the Lean targets need `lake` (via elan).
GO_REGEX_DIR := lib/go-regex
GO_REGEX_VERIFY_DIR := $(GO_REGEX_DIR)/verify
GO_REGEX_LEAN_DIR := $(GO_REGEX_DIR)/lean
GO_REGEX_LEAN_ORACLE := $(GO_REGEX_LEAN_DIR)/.lake/build/bin/go_regex_oracle
# Extra arguments for diff-verify, e.g. `GO_REGEX_DIFF_ARGS="--tuple-space 100000 --seed 1"`.
GO_REGEX_DIFF_ARGS ?= --tuple-space 20000
# Extra arguments for the adversarial perf & memory fuzzer, e.g. `GO_REGEX_PERF_FUZZ_ARGS="--perf-fuzz 2000 --fuzz-seed 7 --perf-export /tmp/regressions.jsonl"`.
GO_REGEX_PERF_FUZZ_ARGS ?= --perf-fuzz 300 --perf-reps 3

.PHONY: verify-go-regex-diff
verify-go-regex-diff: check-rust-build-tools
verify-go-regex-diff: ## Runs the go-regex vs. Go regexp differential (3-way with Lean when built) and tuple-space check
	@echo "[*] Building go-oracle..."
	@sh $(GO_REGEX_VERIFY_DIR)/go-oracle/build.sh
	@echo "[*] Running go-regex differential verification..."
	@cd $(GO_REGEX_VERIFY_DIR)/diff-verify && cargo run --release --quiet -- ../go-oracle/go-oracle \
		$(if $(wildcard $(GO_REGEX_LEAN_ORACLE)),--lean-oracle $(abspath $(GO_REGEX_LEAN_ORACLE))) \
		$(GO_REGEX_DIFF_ARGS)

.PHONY: verify-go-regex-perf-fuzz
verify-go-regex-perf-fuzz: check-rust-build-tools
verify-go-regex-perf-fuzz: ## Fuzzes go-regex vs. Go for CPU/memory regressions (evolutionary search, shrinking, regression export)
	@echo "[*] Building go-oracle..."
	@sh $(GO_REGEX_VERIFY_DIR)/go-oracle/build.sh
	@echo "[*] Running go-regex adversarial perf & memory fuzzer..."
	@cd $(GO_REGEX_VERIFY_DIR)/diff-verify && cargo run --release --quiet -- ../go-oracle/go-oracle \
		$(if $(wildcard $(GO_REGEX_LEAN_ORACLE)),--lean-oracle $(abspath $(GO_REGEX_LEAN_ORACLE))) \
		$(GO_REGEX_PERF_FUZZ_ARGS)

.PHONY: verify-go-regex-symbolic
verify-go-regex-symbolic: check-rust-build-tools
verify-go-regex-symbolic: ## Runs the go-regex minterm product-DFA and bounded symbolic PikeVM equivalence checks
	@cd $(GO_REGEX_LEAN_DIR) && lake build go_regex_oracle
	@echo "[*] Building go-prog-dump and running go-regex symbolic equivalence checks..."
	@cd $(GO_REGEX_VERIFY_DIR)/symbolic-equiv && cargo run --release --quiet

.PHONY: verify-go-regex-loop
verify-go-regex-loop: check-rust-build-tools
verify-go-regex-loop: ## Runs the closed go-regex defect loop over lib/go-regex/verify/corpus-feedback.jsonl: diff + SmallCheck -> symbolic -> perf fuzz -> cargo test
	@$(MAKE) --no-print-directory verify-go-regex-diff GO_REGEX_DIFF_ARGS="$(filter-out --smallcheck,$(GO_REGEX_DIFF_ARGS)) --smallcheck"
	@$(MAKE) --no-print-directory verify-go-regex-symbolic
	@$(MAKE) --no-print-directory verify-go-regex-perf-fuzz
	@echo "[*] Running go-regex tests, including the feedback corpus regression floor..."
	cargo test -p go-regex --release

.PHONY: verify-go-regex-perf
verify-go-regex-perf: check-rust-build-tools
verify-go-regex-perf: ## Measures go-regex vs. Go: stage breakdown and 1/8-worker VmRSS/VmHWM
	@echo "[*] Building Go benchmark driver..."
	@cd $(GO_REGEX_VERIFY_DIR)/perf-analysis && go build -o go-bench go_bench.go go_rss.go
	@echo "[*] Running go-regex stage breakdown..."
	@cd $(GO_REGEX_VERIFY_DIR)/perf-analysis && cargo run --release --quiet -- ./go-bench
	@for engine in rust go; do for workers in 1 8; do \
		echo "[*] RSS: engine=$$engine workers=$$workers"; \
		(cd $(GO_REGEX_VERIFY_DIR)/perf-analysis && cargo run --release --quiet -- rss $$engine $$workers ./go-bench) || exit 1; \
	done; done

.PHONY: verify-go-regex-go-artifacts
verify-go-regex-go-artifacts: ## Checks all generated Go regexp and Unicode artifacts against the pinned Go toolchain
	@echo "[*] Checking generated Go regexp and Unicode artifacts..."
	@bash $(GO_REGEX_LEAN_DIR)/go-extract/extract.sh --check

.PHONY: verify-go-regex-lean
verify-go-regex-lean: verify-go-regex-go-artifacts ## Builds the go-regex Lean model, universal proofs, and Go 1.26.11 stdlib extraction proofs (needs lake)
	@command -v lake >/dev/null || { echo "lake not found; install elan (https://github.com/leanprover/elan)"; exit 1; }
	@echo "[*] Building go-regex Lean model and universal proofs..."
	@cd $(GO_REGEX_LEAN_DIR) && lake build
	@cd $(GO_REGEX_LEAN_DIR) && lake build GoRegexSpec.Solution GoRegexSpec.Proofs.CostBounds GoRegexSpec.Proofs.ExtendedTheorems GoRegexSpec.GoExtract.GoRefinement
.PHONY: verify-go-regex-aeneas
verify-go-regex-aeneas: verify-go-regex-go-artifacts ## Checks extracted go-regex Rust MIR and audits its Lean refinement proofs (needs lake)
	@command -v lake >/dev/null || { echo "lake not found; install elan (https://github.com/leanprover/elan)"; exit 1; }
	@command -v charon >/dev/null && command -v aeneas >/dev/null || { echo "charon and aeneas are required on PATH" >&2; exit 1; }
	@bash -ec 'file="$$1"; if grep -nwE "axiom|opaque|sorry" "$$file"; then \
		echo "Forbidden proof escape in $$file" >&2; exit 1; else test "$$?" -eq 1; fi' -- \
		$(GO_REGEX_LEAN_DIR)/GoRegexSpec/Aeneas/GoRegex.lean
	@bash $(GO_REGEX_LEAN_DIR)/aeneas-proofs/extract.sh --check
	@cd $(GO_REGEX_LEAN_DIR)/aeneas-proofs && bash -e -o pipefail -c '\
		log=$$(mktemp); trap '\''rm -f -- "$$log"'\'' EXIT; \
		CI=1 lake build 2>&1 | tee "$$log"; \
		if grep -nwE "sorryAx|sorry" "$$log"; then \
			echo "Lean build reported a sorry" >&2; exit 1; else test "$$?" -eq 1; fi; \
		lake env lean --run CheckAxioms.lean'

.PHONY: test-all
test-all: ## Test everything
test-all: test test-property test-docs test-miri test-loom

.PHONY: test-correctness
test-correctness: build-panoramic build-courier build-correctness-tools-image build-datadog-agent-image-release
test-correctness: ## Runs the complete correctness suite (all test cases in parallel)
	@echo "[*] Running correctness test suite..."
	@target/release/panoramic run --subject-os linux -d $(shell pwd)/test/correctness/cases $(if $(PANORAMIC_PARALLELISM),-p $(PANORAMIC_PARALLELISM))

.PHONY: test-correctness-case
test-correctness-case: build-panoramic build-courier build-correctness-tools-image build-datadog-agent-image-release
test-correctness-case: ## Runs a single correctness test case by name (usage: make test-correctness-case CASE=dsd-plain)
	@echo "[*] Running '$(CASE)' correctness test case..."
	@target/release/panoramic run --subject-os linux -d $(shell pwd)/test/correctness/cases -t $(CASE) --no-tui

.PHONY: build-panoramic
build-panoramic: check-rust-build-tools
build-panoramic: ## Builds the panoramic binary (ADP integration test runner)
	@echo "[*] Building panoramic..."
	@cargo build --profile release --package panoramic

# The courier runs inside images panoramic does not control, so it links statically against musl. rust-lld ships with
# the toolchain and needs no musl C toolchain on the host.
COURIER_TARGET ?= $(shell uname -m | sed s/arm64/aarch64/)-unknown-linux-musl

.PHONY: build-courier
build-courier: check-rust-build-tools
build-courier: ## Builds the static courier binary that panoramic runs inside containers
	@echo "[*] Building courier for $(COURIER_TARGET)..."
	@rustup target add $(COURIER_TARGET)
	@cargo build --profile release --package panoramic-courier --bin courier --target $(COURIER_TARGET) \
		--config 'target.$(COURIER_TARGET).linker="rust-lld"' --config 'profile.release.strip="symbols"'

.PHONY: test-integration
test-integration: build-panoramic build-courier build-datadog-agent-image build-correctness-tools-image
test-integration: ## Runs all ADP integration tests
	@echo "[*] Running ADP integration tests..."
	@target/release/panoramic run -d $(shell pwd)/test/integration/cases $(if $(PANORAMIC_LOG_DIR),-l $(PANORAMIC_LOG_DIR))

.PHONY: test-integration-quick
test-integration-quick: build-panoramic build-courier
test-integration-quick: ## Runs ADP integration tests (assumes images already built)
	@echo "[*] Running ADP integration tests (quick mode)..."
	@target/release/panoramic run -d $(shell pwd)/test/integration/cases $(if $(PANORAMIC_LOG_DIR),-l $(PANORAMIC_LOG_DIR))

.PHONY: list-integration-tests
list-integration-tests: build-panoramic
list-integration-tests: ## Lists available ADP integration tests
	@target/release/panoramic list -d $(shell pwd)/test/integration/cases

.PHONY: build-adp-host
build-adp-host: BUILD_PROFILE ?= release
build-adp-host: check-rust-build-tools
# In CI, install cargo-auditable so the build below can embed an SBOM (ADP_CARGO_BUILD_SUBCMD
# resolves to `auditable build`). Locally this prerequisite is absent and the build stays plain.
build-adp-host: $(if $(filter true,$(CI)),cargo-install-cargo-auditable)
build-adp-host: ## Builds the agent-data-plane binary for the current host (Cargo profile from $$BUILD_PROFILE, default: release)
	@echo "[*] Building agent-data-plane ($(BUILD_PROFILE), host target)..."
	@APP_GIT_HASH="$(ADP_APP_GIT_HASH)" \
		APP_BUILD_TIME="$(APP_BUILD_TIME)" \
		cargo $(ADP_CARGO_BUILD_SUBCMD) --profile $(BUILD_PROFILE) --bin agent-data-plane

.PHONY: build-correctness-tools-host
build-correctness-tools-host: check-rust-build-tools
build-correctness-tools-host: ## Builds datadog-intake and millstone for the current host, where the macOS integration cases run them
	@echo "[*] Building datadog-intake and millstone (release, host target)..."
	@cargo build --profile release --bin datadog-intake --bin millstone

.PHONY: build-adp-aix
build-adp-aix: BUILD_PROFILE ?= aix-optimized-release
build-adp-aix: ## Builds a release agent-data-plane binary natively on AIX (optimized settings without LTO)
	@BUILD_PROFILE="$(BUILD_PROFILE)" $(CURDIR)/ci/tooling/build-adp-aix.sh

.PHONY: package-adp-host
package-adp-host: BUILD_PROFILE ?= release
# Tarball-filename version. Defaults to Cargo.toml; CI overrides with $$ADP_IMAGE_VERSION.
package-adp-host: ADP_PACKAGE_VERSION ?= $(ADP_APP_VERSION)
package-adp-host: build-adp-host
package-adp-host: ## Packages agent-data-plane into a release tarball under target/release-tarball/
	@OUTPUT_DIR="$(CURDIR)/target/release-tarball" \
		BUILD_PROFILE="$(BUILD_PROFILE)" \
		TARGET_OS="$(shell uname -s | tr '[:upper:]' '[:lower:]')" \
		TARGET_ARCH="$(TARGET_ARCH)" \
		ADP_VERSION="$(ADP_PACKAGE_VERSION)" \
		SPDX_LICENSES_VERSION="$(ADP_SPDX_LICENSES_VERSION)" \
		$(CURDIR)/ci/tooling/package-adp-tarball.sh

.PHONY: test-integration-macos-run
# ADP path tracks $$BUILD_PROFILE so a tagged release pipeline (BUILD_PROFILE=optimized-release
# in .gitlab-ci.yml workflow rules) tests the same binary it's about to ship — mirroring how the
# linux flow builds and tests build-adp-image with whatever BUILD_PROFILE the pipeline sets.
# panoramic stays at target/release/ unconditionally because it's the test harness, not the SUT;
# build-panoramic always builds with --profile release, same as linux's build-panoramic-binary.
# Cases take the two binaries with --set.
test-integration-macos-run: BUILD_PROFILE ?= release
test-integration-macos-run: ## Runs the macOS host-process integration tests using already-built binaries (assumes target/$$BUILD_PROFILE/agent-data-plane, target/release/datadog-intake, target/release/millstone and target/release/panoramic exist). Defaults to all macOS integration cases (host processes); narrow with CASE=<name>.
	@echo "[*] Running macOS host-process integration tests..."
	@target/release/panoramic run -d "$(CURDIR)/test/integration/cases" \
		--set "target/release/agent-data-plane=$(CURDIR)/target/$(BUILD_PROFILE)/agent-data-plane" \
		--set "/tmp/saluki-dda/datadog-agent/bin/agent/agent=$(MACOS_TEST_AGENT_INSTALL_DIR)/bin/agent/agent" \
		$(if $(CASE),-t $(CASE)) --no-tui \
		$(if $(PANORAMIC_LOG_DIR),-l $(PANORAMIC_LOG_DIR))

.PHONY: provision-macos-test-env
provision-macos-test-env: ## Installs the macOS Datadog Agent named in .datadog-agent-version.json into $(MACOS_TEST_AGENT_INSTALL_DIR) (a sandbox under /tmp) and bootstraps the IPC cert. Idempotent: re-uses the install if its marker matches the file.
	@echo "[*] Provisioning macOS test environment..."
	@if [ "$(shell uname -s)" != "Darwin" ]; then \
		echo "provision-macos-test-env only runs on macOS hosts" >&2; exit 1; \
	fi
	@$(PYTHON) ci/tooling/install_macos_agent.py \
		--install-dir "$(MACOS_TEST_AGENT_INSTALL_DIR)" --cache-dir "$(MACOS_TEST_AGENT_DMG_DIR)"
	@if [ ! -f $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/ipc_cert.pem ] || [ ! -f $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/auth_token ]; then \
		echo "[*] Bootstrapping IPC cert + auth_token by running the Agent briefly..."; \
		mkdir -p $(MACOS_TEST_AGENT_INSTALL_DIR)/etc $(MACOS_TEST_AGENT_INSTALL_DIR)/run; \
		touch $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/datadog.yaml; \
		DD_API_KEY=bootstrap DD_HOSTNAME=bootstrap \
			DD_RUN_PATH=$(MACOS_TEST_AGENT_INSTALL_DIR)/run \
			DD_AUTH_TOKEN_FILE_PATH=$(MACOS_TEST_AGENT_INSTALL_DIR)/etc/auth_token \
			DD_IPC_CERT_FILE_PATH=$(MACOS_TEST_AGENT_INSTALL_DIR)/etc/ipc_cert.pem \
			DD_CMD_PORT=45001 DD_GUI_PORT=-1 \
			DD_EXPVAR_PORT=45000 DD_APM_RECEIVER_PORT=48126 \
			DD_PROCESS_CONFIG_CMD_PORT=46062 DD_AGENT_IPC_PORT=45004 \
			DD_DOGSTATSD_PORT=48125 \
			$(MACOS_TEST_AGENT_INSTALL_DIR)/bin/agent/agent run -c $(MACOS_TEST_AGENT_INSTALL_DIR)/etc >/tmp/saluki-agent-bootstrap.log 2>&1 & \
		AGENT_PID=$$!; \
		for i in $$(seq 1 30); do \
			sleep 1; \
			if [ -f $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/ipc_cert.pem ] && [ -f $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/auth_token ]; then break; fi; \
		done; \
		kill $$AGENT_PID 2>/dev/null || true; \
		wait $$AGENT_PID 2>/dev/null || true; \
		if [ ! -f $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/ipc_cert.pem ]; then \
			echo "ERROR: bootstrap Agent did not write the IPC cert. Bootstrap log:" >&2; \
			cat /tmp/saluki-agent-bootstrap.log >&2 2>/dev/null || true; \
			exit 1; \
		fi; \
	else \
		echo "[*] IPC cert already present at $(MACOS_TEST_AGENT_INSTALL_DIR)/etc/ipc_cert.pem"; \
	fi
	@echo "[*] macOS test environment ready."
	@echo "[*] Agent binary: $(MACOS_TEST_AGENT_INSTALL_DIR)/bin/agent/agent"

.PHONY: test-integration-macos-ci
test-integration-macos-ci: build-panoramic build-adp-host build-correctness-tools-host provision-macos-test-env test-integration-macos-run ## CI entry point: builds binaries, ensures Agent + cert are provisioned, then runs the macOS integration cases (host processes)

.PHONY: ensure-rust-nightly
ensure-rust-nightly:
ifeq ($(shell command -v rustup >/dev/null || echo not-found), not-found)
	$(error "Rustup must be present to install the nightly toolchain: https://www.rust-lang.org/tools/install")
endif
	@echo "[*] Installing/updating nightly Rust ($(RUST_NIGHTLY_VERSION))..."
	@rustup toolchain install $(RUST_NIGHTLY_VERSION) --profile minimal --component rustfmt

.PHONY: ensure-rust-aix-nightly
ensure-rust-aix-nightly:
ifeq ($(shell command -v rustup >/dev/null || echo not-found), not-found)
	$(error "Rustup must be present to install the nightly toolchain: https://www.rust-lang.org/tools/install")
endif
	@echo "[*] Installing/updating nightly Rust for AIX cross-checks ($(RUST_AIX_NIGHTLY_VERSION))..."
# Build scripts run under this toolchain too, and some format the code they generate with `rustfmt`. Without it,
# they'd fall back to writing unformatted code over checked-in files.
	@rustup toolchain install $(RUST_AIX_NIGHTLY_VERSION) --profile minimal --component rust-src --component rustfmt

.PHONY: ensure-rust-miri
ensure-rust-miri: ensure-rust-nightly
	@echo "[*] Installing/updating Miri component..."
	@rustup component add miri --toolchain $(RUST_NIGHTLY_VERSION)
	@echo "[*] Ensuring Miri is setup..."
	@cargo +$(RUST_NIGHTLY_VERSION) miri setup

##@ Antithesis

ANTITHESIS_CONFIG_DIR := test/antithesis/scenarios/general
ANTITHESIS_COMPOSE_FILE := $(ANTITHESIS_CONFIG_DIR)/docker-compose.yaml
ANTITHESIS_DIFFERENTIAL_CONFIG_DIR := test/antithesis/scenarios/differential
ANTITHESIS_DIFFERENTIAL_COMPOSE_FILE := $(ANTITHESIS_DIFFERENTIAL_CONFIG_DIR)/docker-compose.yaml

.PHONY: check-antithesis-tools
check-antithesis-tools:
ifeq ($(shell command -v snouty >/dev/null || echo not-found), not-found)
	$(error "snouty must be present to validate the Antithesis harness, see https://github.com/antithesishq/snouty")
endif

# Compose builds the scenarios for linux/amd64, so they take the amd64 debug package from .datadog-agent-version.json. Every recipe
# that interpolates the Compose files needs these.
ANTITHESIS_AGENT_DEBUG_DEB_ENV = \
	AGENT_DEBUG_DEB_URL=$$($(PYTHON) ci/tooling/agent_version.py get integration.antithesis_debug_debs.amd64.url) && \
	AGENT_DEBUG_DEB_SHA256=$$($(PYTHON) ci/tooling/agent_version.py get integration.antithesis_debug_debs.amd64.sha256) && \
	export AGENT_DEBUG_DEB_URL AGENT_DEBUG_DEB_SHA256 && \
	echo "[*] Using the Agent debug package $$AGENT_DEBUG_DEB_URL"

.PHONY: antithesis-build
antithesis-build: build-datadog-agent-image-release ## Builds the Antithesis harness container images
	@echo "[*] Building Antithesis harness images..."
	@$(ANTITHESIS_AGENT_DEBUG_DEB_ENV) && docker compose -f $(ANTITHESIS_COMPOSE_FILE) build

.PHONY: antithesis-build-differential
antithesis-build-differential: build-datadog-agent-image-release ## Builds the differential Antithesis harness images
	@echo "[*] Building differential Antithesis harness images..."
	@$(ANTITHESIS_AGENT_DEBUG_DEB_ENV) && docker compose -f $(ANTITHESIS_DIFFERENTIAL_COMPOSE_FILE) build

.PHONY: antithesis-validate-general
antithesis-validate-general: check-antithesis-tools antithesis-build
antithesis-validate-general: ## Validates the general Antithesis harness: builds images, runs 'snouty validate'
	@echo "[*] Validating general Antithesis harness with snouty..."
	@$(ANTITHESIS_AGENT_DEBUG_DEB_ENV) && snouty validate $(ANTITHESIS_CONFIG_DIR)

.PHONY: antithesis-validate-differential
antithesis-validate-differential: check-antithesis-tools antithesis-build-differential
antithesis-validate-differential: ## Validates the differential Antithesis harness
	@echo "[*] Validating differential Antithesis harness with snouty..."
	@$(ANTITHESIS_AGENT_DEBUG_DEB_ENV) && snouty validate $(ANTITHESIS_DIFFERENTIAL_CONFIG_DIR)

.PHONY: antithesis-validate
antithesis-validate: antithesis-validate-general antithesis-validate-differential ## Validates both Antithesis harnesses (general + differential)

##@ Profiling

.PHONY: profile-run-blackhole
profile-run-blackhole: cargo-install-dummyhttp
profile-run-blackhole: ## Runs a blackhole HTTP server for use by ADP
	@echo "[*] Running blackhole HTTP server at localhost:9095..."
	@dummyhttp -v -c 202 -p 9095

.PHONY: profile-run-adp
profile-run-adp: ensure-ddprof build-adp-release
profile-run-adp: ## Runs ADP locally for profiling (via ddprof)
ifeq ($(shell test -S /var/run/datadog/apm.socket || echo not-found), not-found)
	$(error "APM socket at /var/run/datadog/apm.socket not found. Is the Datadog Agent running?")
endif
	@echo "[*] Running ADP under ddprof (service: adp, environment: local, version: $(GIT_COMMIT))..."
	@DD_API_KEY=api-key-adp-profiling DD_HOSTNAME=adp-profiling DD_DD_URL=http://127.0.0.1:9095 \
	DD_DATA_PLANE_STANDALONE_MODE=true \
	DD_DOGSTATSD_PORT=9191 DD_DOGSTATSD_SOCKET=/tmp/adp-dogstatsd-dgram.sock DD_DOGSTATSD_STREAM_SOCKET=/tmp/adp-dogstatsd-stream.sock \
	DD_DATA_PLANE_OTLP_ENABLED=true DD_OTLP_CONFIG="{}" \
	./test/ddprof/bin/ddprof --service adp --environment local --service-version $(GIT_COMMIT) \
	--url unix:///var/run/datadog/apm.socket \
	--inlined-functions true --timeline --upload-period 10 --preset cpu_live_heap \
	target/release/agent-data-plane run

.PHONY: generate-correctness-fixtures
generate-correctness-fixtures: check-rust-build-tools
generate-correctness-fixtures: ## Regenerates the static payloads of the OTLP correctness cases
	@echo "[*] Regenerating correctness case fixtures..."
	@cargo run --profile devel --package otlp-fixtures

SMP_GENERATOR := test/smp/regression/adp/generate_experiments.py

.PHONY: generate-smp-experiments
generate-smp-experiments: ## Generates SMP experiment configs from experiments.yaml
	@echo "[*] Generating SMP experiment configurations..."
	@$(PYTHON) $(SMP_GENERATOR)

.PHONY: check-smp-experiments
check-smp-experiments: ## Verifies SMP experiment configs are up-to-date (CI)
	@echo "[*] Checking SMP experiment configurations..."
	@$(PYTHON) $(SMP_GENERATOR) --check

.PHONY: profile-run-smp-experiment
profile-run-smp-experiment: ## Runs a specific SMP experiment for Saluki
ifeq ($(shell test -f test/smp/regression/adp/full/cases/$(EXPERIMENT)/lading/lading.yaml || echo not-found), not-found)
	$(error "Lading configuration for '$(EXPERIMENT)' not found. (test/smp/regression/adp/full/cases/$(EXPERIMENT)/lading/lading.yaml) ")
endif
	@echo "[*] Running '$(EXPERIMENT)' experiment (15 minutes)..."
	@docker run --rm --network host \
	    --mount type=bind,source=./test/smp/regression/adp/full/cases/$(EXPERIMENT)/lading/lading.yaml,target=/tmp/lading.yaml \
		--mount type=bind,source=/tmp/adp-dogstatsd-dgram.sock,target=/tmp/adp-dogstatsd-dgram.sock \
		--mount type=bind,source=/tmp/adp-dogstatsd-stream.sock,target=/tmp/adp-dogstatsd-stream.sock \
		ghcr.io/datadog/lading:$(LADING_VERSION) \
		--config-path /tmp/lading.yaml --no-target --warmup-duration-seconds 1 --experiment-duration-seconds 900 --prometheus-addr 127.0.0.1:9229

.PHONY: ensure-ddprof
ensure-ddprof:
ifeq ($(shell test -f test/ddprof/bin/ddprof || echo not-found), not-found)
	@echo "[*] Downloading ddprof v$(DDPROF_VERSION)..."
	@curl -q -L -o /tmp/ddprof.tar.xz https://github.com/DataDog/ddprof/releases/download/v$(DDPROF_VERSION)/ddprof-$(DDPROF_VERSION)-$(TARGET_ARCH)-linux.tar.xz
	@tar -C test -xf /tmp/ddprof.tar.xz
	@rm -f /tmp/ddprof.tar.xz
endif

##@ Development

.PHONY: fast-edit-test
fast-edit-test: fmt sync-licenses check-clippy check-deny check-licenses test-all
fast-edit-test: ## Runs a lightweight format/lint/test pass

##@ CI

.PHONY: emit-adp-build-metadata
emit-adp-build-metadata: ## Emits ADP build metadata shell variables suitable for use during image builds
	@echo "APP_GIT_HASH=${ADP_APP_GIT_HASH}"
	@echo "APP_BUILD_TIME=${APP_BUILD_TIME}"

.PHONY: bump-adp-version
bump-adp-version: ## Creates a PR branch that bumps the ADP patch version
	$(eval CURRENT_VERSION := $(shell grep -E '^version = "' bin/agent-data-plane/Cargo.toml | head -n 1 | cut -d '"' -f 2))
	$(eval MAJOR := $(shell echo $(CURRENT_VERSION) | cut -d '.' -f 1))
	$(eval MINOR := $(shell echo $(CURRENT_VERSION) | cut -d '.' -f 2))
	$(eval PATCH := $(shell echo $(CURRENT_VERSION) | cut -d '.' -f 3))
	$(eval NEW_PATCH := $(shell echo $$(($(PATCH) + 1))))
	$(eval NEW_VERSION := $(MAJOR).$(MINOR).$(NEW_PATCH))
	@echo "[*] Bumping ADP from $(CURRENT_VERSION) to $(NEW_VERSION)"
	@git fetch origin main
	@git checkout -b bump-adp-version-$(NEW_VERSION) origin/main
	@sed -i 's/^version = "$(CURRENT_VERSION)"/version = "$(NEW_VERSION)"/' bin/agent-data-plane/Cargo.toml
	@cargo update -p agent-data-plane --quiet
	@git add bin/agent-data-plane/Cargo.toml Cargo.lock
	@git commit -m "chore(agent-data-plane): bump version to $(NEW_VERSION)"
	@echo "[*] Created branch 'bump-adp-version-$(NEW_VERSION)' with version bump commit."

##@ Docs

.PHONY: check-js-build-tools
check-js-build-tools:
ifeq ($(shell command -v bun >/dev/null || echo not-found), not-found)
	$(error "Please install Bun: https://bun.sh/docs/installation")
endif

.PHONY: run-docs
run-docs: check-js-build-tools
run-docs: ## Runs a local development server for documentation
	@echo "[*] Running local development server for documentation..."
	@bun install
	@bun run docs:dev

##@ Utility

# Interpreter used by targets that run our Python tooling: the local virtualenv when there is one,
# otherwise whatever `python3` resolves to. That keeps local development on the pinned versions in
# requirements.txt -- some of these scripts generate committed files that CI compares
# byte-for-byte -- without making the virtualenv mandatory, since CI's build image pre-installs
# the same requirements system-wide.
#
# Deliberately recursive (`=`, not `:=`) so the choice is made when a recipe runs rather than when
# the makefile is parsed, and `make ensure-python-venv generate-smp-experiments` works in one go.
# There is no separate "activate the virtualenv" target because make gives every recipe line its
# own shell; naming the interpreter is the equivalent, and activation does nothing more than put
# this same binary first on PATH.
VENV_DIR := .venv
VENV_PYTHON := $(VENV_DIR)/bin/python
PYTHON_REQUIREMENTS := requirements.txt
PYTHON = $(if $(wildcard $(VENV_PYTHON)),$(VENV_PYTHON),python3)

.PHONY: test-release-notes
test-release-notes: ## Runs unit tests for release-note tooling
	@$(PYTHON) -m unittest ci/tooling/test_release_notes.py -v

.PHONY: generate-review-guidelines
generate-review-guidelines: ## Generates the codereview_guideline.md files from docs/development
	@$(PYTHON) ci/tooling/review_guidelines.py generate

.PHONY: check-review-guidelines
check-review-guidelines: ## Checks that the codereview_guideline.md files match docs/development
	@$(PYTHON) ci/tooling/review_guidelines.py check

.PHONY: test-review-guidelines
test-review-guidelines: ## Runs unit tests for the review guideline generator
	@$(PYTHON) -m unittest ci/tooling/test_review_guidelines.py -v

.PHONY: check-release-notes
check-release-notes: ## Validates committed Reno release-note files
	@$(PYTHON) ci/tooling/release_notes.py check $$(find releasenotes/notes -type f -name '*.yaml' 2>/dev/null)

.PHONY: render-release-notes
render-release-notes: ## Renders VERSION=X.Y.Z Reno notes as GitHub-flavored Markdown
	@test -n "$(VERSION)" || { echo "Set VERSION=X.Y.Z" >&2; exit 2; }
	@$(PYTHON) ci/tooling/release_notes.py render --version "$(VERSION)" --output -

.PHONY: test-agent-version
test-agent-version: ## Runs unit tests for the Agent version tooling
	@$(PYTHON) -m unittest ci/tooling/test_agent_version.py ci/tooling/update-agent-version/test_discover_agent_version.py \
		ci/tooling/update-agent-version/test_propose_agent_version.py ci/tooling/test_install_macos_agent.py

.PHONY: check-agent-version
check-agent-version: ## Validates .datadog-agent-version.json and .datadog-agent-release-lines.jsonl
	@$(PYTHON) ci/tooling/agent_version.py validate

.PHONY: ensure-python-venv
ensure-python-venv: ## Creates the virtualenv that Python tooling prefers, or updates an existing one
	@echo "[*] Installing Python tooling dependencies into $(VENV_DIR)..."
	@python3 -m venv $(VENV_DIR)
	@$(VENV_PYTHON) -m pip install --quiet --disable-pip-version-check --requirement $(PYTHON_REQUIREMENTS)

.PHONY: update-protos
update-protos: ## Updates all vendored Protocol Buffers definitions from their source repositories
	@DD_AGENT_GIT_TAG=$(PROTOBUF_SRC_REPO_DD_AGENT) \
	AGENT_PAYLOAD_GIT_TAG=$(PROTOBUF_SRC_REPO_AGENT_PAYLOAD) \
	CONTAINERD_GIT_TAG=$(PROTOBUF_SRC_REPO_CONTAINERD) \
	SKETCHES_GO_GIT_TAG=$(PROTOBUF_SRC_REPO_SKETCHES_GO) \
	./ci/tooling/update-protos.sh

.PHONY: update-apm-semantics
update-apm-semantics: ## Refreshes the vendored APM semantic mappings from the Agent and commits them (REF=<ref>, default main)
	@./ci/tooling/update-apm-semantics.sh "$(REF)"

.PHONY: clean
clean: check-rust-build-tools clean-test-logs
clean: ## Clean all build artifacts (debug/release)
	@echo "[*] Cleaning Rust build artifacts..."
	@cargo clean

.PHONY: clean-test-logs
clean-test-logs: ## Deletes Panoramic test logs
	@echo "[*] Cleaning Panoramic test logs..."
	@rm -rf "$(SALUKI_TEST_OUTPUT_DIR)/panoramic"

.PHONY: clean-docker
clean-docker: ## Cleans up Docker build cache
	@echo "[*] Cleaning Docker cache..."
	@docker builder prune --filter type=exec.cachemount --force

.PHONY: clean-airlock
clean-airlock: ## Cleans up Airlock-related resources in Docker (used for correctness tests)
	@echo "[*] Cleaning Airlock-related resources..."
	@docker container ls --filter label=created_by=airlock -q | xargs -r docker container rm -f
	@docker volume ls --filter label=created_by=airlock -q | xargs -r docker volume rm -f
	@docker network ls --filter label=created_by=airlock -q | xargs -r docker network rm -f

.PHONY: clean-kind
clean-kind: check-kind-tools ## Cleans up orphaned panoramic namespaces in the kind cluster (used for correctness tests)
	@echo "[*] Cleaning panoramic-kind namespaces..."
	@kubectl get namespace -l created-by=panoramic-kind -o name | xargs -r kubectl delete

.PHONY: clean-correctness
clean-correctness: clean-airlock clean-kind ## Cleans up all orphaned correctness test resources (Docker + kind)

.PHONY: fmt
fmt: check-rust-build-tools ensure-rust-nightly cargo-install-cargo-autoinherit cargo-install-cargo-sort
fmt: ## Format Rust source code
	@echo "[*] Formatting Rust source code..."
	@cargo +$(RUST_NIGHTLY_VERSION) fmt
	@echo "[*] Ensuring workspace dependencies are autoinherited..."
	@cargo autoinherit 2>/dev/null
	@echo "[*] Formatting Cargo.toml files..."
	@cargo sort --workspace . >/dev/null

.PHONY: sync-licenses
sync-licenses: check-rust-build-tools cargo-install-dd-rust-license-tool
sync-licenses: ## Synchronizes the third-party license file with the current crate dependencies
	@echo "[*] Synchronizing third-party license file to current dependencies..."
	@$(HOME)/.cargo/bin/dd-rust-license-tool write

.PHONY: setup-hooks
setup-hooks: ## Configure Git to use the committed hooks in .githooks/
	@git config core.hooksPath .githooks
	@echo "[*] Git hooks configured. Pre-commit checks will run on each commit."
	@echo "[*] To skip hooks on a specific commit, use: git commit --no-verify"

.PHONY: cargo-preinstall
cargo-preinstall: cargo-install-dd-rust-license-tool cargo-install-cargo-deny cargo-install-cargo-hack
cargo-preinstall: cargo-install-cargo-nextest cargo-install-cargo-autoinherit cargo-install-cargo-sort
cargo-preinstall: cargo-install-dummyhttp cargo-install-cargo-machete cargo-install-rustfilt
cargo-preinstall: cargo-install-cargo-auditable
cargo-preinstall: ## Pre-installs all necessary Cargo tools (used for CI)
	@echo "[*] Pre-installed all necessary Cargo tools!"

# Outside CI, a tool that is already installed is kept, whatever its version. In CI, a tool that cargo doesn't list at
# its pinned version is installed again. This lets a version bump reach runners and images that keep their tools between
# jobs.
.PHONY: cargo-install-%
cargo-install-%: override TOOL = $(@:cargo-install-%=%)
cargo-install-%: override VERSIONED_TOOL = ${TOOL}@$(CARGO_TOOL_VERSION_$(TOOL))
cargo-install-%: override TOOL_INSTALLED = $(if $(findstring true,$(CI)),cargo install --list | grep -qxF "${TOOL} v$(CARGO_TOOL_VERSION_$(TOOL)):",test -f ${CARGO_BIN_DIR}/${TOOL})
cargo-install-%: check-rust-build-tools
	@$(if $(findstring true,$(AUTOINSTALL)),${TOOL_INSTALLED} || (echo "[*] Installing ${VERSIONED_TOOL}..." && cargo binstall --locked --strategies ${CARGO_BINSTALL_STRATEGIES} ${VERSIONED_TOOL} --force --quiet -y),)
