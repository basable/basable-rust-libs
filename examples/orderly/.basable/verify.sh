# The verify build the platform runs on every AI turn (bash .basable/verify.sh
# on the git host's runner, from a fresh checkout of the verify branch).
# It must leave the tree built and tested; whatever it changes — MODULE.bazel.lock,
# Cargo.lock, Cargo.Bazel.lock — is committed and merged.
#
# The line below names the image the platform's runner runs this script in:
# the one the workflow builds in, so a build that verifies here is a build
# that deploys. Keep the two the same image. A runner without Docker, and a
# laptop, run the script as they are.
# basable-container: docker.io/library/debian:13.8@sha256:db311a288aef4e4e0a3c2c1de9a948150774c7a16ac449fc117c899faff8902c
set -euo pipefail
# The container is bare, so the machine's side of the build is installed
# first, from the list the workflow installs from.
command -v bazel >/dev/null 2>&1 || bash .basable/toolchain.sh
# crate_universe repins Cargo.lock and Cargo.Bazel.lock from the Cargo.toml
# files, as the CI does: the scaffold renders no Cargo.Bazel.lock (without
# this the first build cannot read it), and a crate added to a Cargo.toml
# must reach both locks.
export CARGO_BAZEL_REPIN=workspace
# rules_rust resolves the lockfile's path before it repins and stops when
# there is no file; it fills an empty one.
[ -e Cargo.Bazel.lock ] || : > Cargo.Bazel.lock
bazel mod tidy
# Builds every target, the images included (built, not pushed: the deploy
# workflow builds and pushes them with --config=ci), and runs the tests. One
# configuration only: a second one, such as `bazel build --config=ci //:push`
# after this, compiles the whole graph again, every crate included. On the
# platform's runner this builds with --config=ci (the runner's ~/.bazelrc),
# so the verified build's cache serves the deploy; on a laptop, in the faster
# default configuration.
bazel test //...
