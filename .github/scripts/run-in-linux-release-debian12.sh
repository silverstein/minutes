#!/usr/bin/env bash
# Run a release-build command inside Debian 12. cpal's PipeWire bindings need a
# newer PipeWire than Ubuntu 22.04 ships, while building on Ubuntu 24.04 makes
# the resulting CLI require glibc 2.38/2.39. Debian 12 is the oldest supported
# baseline that satisfies both constraints.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: $0 <command> [argument...]" >&2
  exit 2
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
workspace=${GITHUB_WORKSPACE:-$(cd "$script_dir/../.." && pwd)}
image=minutes-linux-release-debian12:local
container_workdir=/workspace
host_pwd=$(pwd -P)
case $host_pwd in
  "$workspace"/*)
    container_workdir=/workspace/${host_pwd#$workspace/}
    ;;
esac
rust_toolchain=$(awk -F '"' '/^channel = / { print $2; exit }' "$workspace/rust-toolchain.toml")

if [ -z "$rust_toolchain" ]; then
  echo "could not read the pinned Rust toolchain from rust-toolchain.toml" >&2
  exit 1
fi

mkdir -p "$HOME/.cargo"

docker build --quiet \
  --build-arg "RUST_TOOLCHAIN=$rust_toolchain" \
  -t "$image" \
  -f "$workspace/.github/docker/linux-release-debian12/Dockerfile" \
  "$workspace/.github/docker/linux-release-debian12" >/dev/null

exec docker run --rm \
  --user "$(id -u):$(id -g)" \
  --volume "$workspace:/workspace" \
  --volume "$HOME/.cargo:/cargo-home" \
  --workdir "$container_workdir" \
  --env HOME=/tmp \
  --env RUSTUP_HOME=/usr/local/rustup \
  --env CARGO_HOME=/cargo-home \
  --env PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
  --env GGML_NATIVE --env GGML_AVX --env GGML_AVX2 \
  --env GGML_AVX512 --env GGML_AVX512_VBMI --env GGML_AVX512_VNNI \
  --env GGML_AVX512_BF16 --env GGML_SSE42 --env GGML_BMI2 \
  --env GGML_FMA --env GGML_F16C --env GGML_AVX_VNNI \
  --env GGML_AMX_TILE --env GGML_AMX_INT8 --env GGML_AMX_BF16 \
  --env TRANSCRIBE_CMAKE_ARGS --env CMAKE_ARGS \
  "$image" "$@"
