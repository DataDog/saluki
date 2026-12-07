# The base of the public ADP image: the Ubuntu mirror plus CA certificates, which the mirror doesn't ship.
#
# The image must stay a pass-through of the mirror, so that the public image keeps the mirror's layers and metadata.
# Don't add a `LABEL`, `ENV`, `USER`, or `ENTRYPOINT`. `verify-layers.sh` checks the pushed image. There is no
# `# syntax=` line, because it pulls a frontend from Docker Hub.
#
# The image pipeline sets `BASE_IMAGE` to the mirror, pinned by digest. The default is for local builds. Keep it on the
# mirror's Ubuntu release.
ARG BASE_IMAGE=ubuntu:24.04

FROM ${BASE_IMAGE}

RUN --mount=type=bind,source=docker/scripts,target=/scripts \
    sh /scripts/run-stage.sh agent-data-plane app
