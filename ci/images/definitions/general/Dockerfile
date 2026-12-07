# The `general-ci` image, for the ADP image builds and the release push jobs. `base-ci` has every tool that these jobs
# use, so this image adds nothing. Add a tool here only when a job of this image needs it.
#
# The image pipeline builds this image as a child of `base-ci` (see docs/development/ci-images.md).
ARG BASE_IMAGE=registry.ddbuild.io/saluki/base-ci:latest

FROM ${BASE_IMAGE}
