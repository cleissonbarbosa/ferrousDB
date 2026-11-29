#!/usr/bin/env bash
# Builds gui/target/release/ferrousdb-gui against glibc 2.34, with the Rust of
# the host. Needs Docker.
set -euo pipefail
cd "$(dirname "$0")/../.."
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}

docker build --tag ferrousdb-glibc - <packaging/linux/glibc.Dockerfile
# The folders keep their paths, which rustup and cargo store. `label=disable`
# lets the container read them where SELinux is on.
docker run --rm --user "$(id -u):$(id -g)" --security-opt label=disable \
  --volume "$PWD:$PWD" --workdir "$PWD/gui" \
  --volume "$CARGO_HOME:$CARGO_HOME" --volume "$RUSTUP_HOME:$RUSTUP_HOME" \
  --env CARGO_HOME --env RUSTUP_HOME --env RUSTUP_TOOLCHAIN --env CARGO_PROFILE_RELEASE_STRIP \
  --env CARGO_INCREMENTAL --env CARGO_TERM_COLOR \
  --env "PATH=$CARGO_HOME/bin:/usr/bin:/bin" \
  ferrousdb-glibc cargo build --locked --release --bin ferrousdb-gui
