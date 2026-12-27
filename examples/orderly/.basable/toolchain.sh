# What a build needs from the machine it runs on, in ONE list. Both builds
# run it: the workflow in its Debian container, and the platform's verify
# build in that same container (.basable/verify.sh names the image). A
# package one of them needs is then a package both have. When each had its
# own machine, a crate whose build script wanted a system header built on
# the verify build's and failed on the workflow's, after the merge.
#
# The C toolchain is what rules_rust links with and the crates' build
# scripts compile with (cmake is aws-lc-sys's fallback when its cc build is
# refused); git serves the workflow's checkout history and Bazel's git
# repositories; python3 runs rules_pkg's build_tar (the migrations tarball);
# zstd keeps the cache entries in the format the platform's builder saves
# them in; curl and jq serve the registry login and the digests; bazelisk is
# the `bazel` every step runs. A crate that needs a system library adds its
# -dev package to the list below, and nowhere else.
set -euo pipefail
if [ "$(id -u)" = 0 ] && command -v apt-get >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update
  apt-get install -y --no-install-recommends build-essential ca-certificates cmake curl git jq python3 zstd
fi
if ! command -v bazel >/dev/null 2>&1; then
  if [ "$(id -u)" = 0 ] && command -v curl >/dev/null 2>&1 && [ "$(uname -s)" = Linux ]; then
    case "$(uname -m)" in
      x86_64) arch=amd64 ;;
      aarch64 | arm64) arch=arm64 ;;
      *) echo "no bazelisk for $(uname -m)" >&2; exit 1 ;;
    esac
    curl -fsSL "https://github.com/bazelbuild/bazelisk/releases/download/v1.30.0/bazelisk-linux-${arch}" -o /usr/local/bin/bazel
    chmod +x /usr/local/bin/bazel
  else
    # A machine that is not the container (a runner without Docker, a
    # laptop): bazelisk from npm, which those have.
    npm install -g @bazel/bazelisk
  fi
fi
