# The `base-ci` image: the parent of the CI images that drive Docker. `general-ci` and `smp-ci` build on it. The image
# pipeline builds them on the candidate of this image after it passes its checks (see docs/development/ci-images.md).
#
# The parent image supplies the Docker CLI, the Datadog fork of buildx, crane, ddsign, dd-package, and the Docker
# credential helpers. This image adds the AWS CLI.
#
# The Kubernetes executor ignores `ENTRYPOINT`, so set the environment of this image and its children with `ENV`.
ARG BASE_IMAGE=registry.ddbuild.io/docker:29.4.0-noble

# The install scripts, which `RUN` steps bind-mount, so that they don't go into a layer.
FROM scratch AS ci-scripts
COPY --chmod=+x ci/images/scripts/*.sh /

FROM ${BASE_IMAGE}

USER 0

RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-awscli.sh && \
    /scripts/clean-temporary-caches.sh
