#!/bin/bash
# Boots a Fuchsia emulator with a package repository, runs a command, and stops
# them again. The command finds fuchsia-test-runner.sh set as cargo's runner
# for x86_64-unknown-fuchsia, so it can be a `cargo nextest run --target
# x86_64-unknown-fuchsia` that runs each test on the emulator.
#
# Usage: fuchsia-with-emulator.sh COMMAND [ARG...]
#
# FUCHSIA_SDK is an unpacked Fuchsia core SDK and FUCHSIA_PRODUCT the
# minimal.x64 product bundle of the same version, which the emulator runs.
# FUCHSIA_WORK is where the packages, the package repository and ffx's state
# go; keep it short, as qemu takes sockets under it.
set -euo pipefail

sdk=${FUCHSIA_SDK:?set FUCHSIA_SDK to an unpacked Fuchsia core SDK}
product=${FUCHSIA_PRODUCT:?set FUCHSIA_PRODUCT to the minimal.x64 product bundle of the SDK}
work=${FUCHSIA_WORK:-/tmp/fx}
if [[ $# -eq 0 ]]; then
    echo "no command given" >&2
    exit 1
fi

mkdir -p "$work/home" "$work/isolate" "$work/pkg"
# Only ffx gets the isolated HOME: the command still needs the real one.
ffx() { HOME="$work/home" FFX_ISOLATE_DIR="$work/isolate" "$sdk/tools/x64/ffx" "$@"; }
json() { python3 -c "import json, sys; print(json.load(sys.stdin)$1)"; }

ffx config analytics disable >/dev/null
ffx config set log.dir "$work/log"

# Set before starting: a start that times out leaves the emulator running.
trap 'ffx emu stop --all || true; ffx repository server stop --all || true' EXIT
ffx emu start "$product" --headless --net user --accel auto --log "$work/emulator.log"

repo=noq-tests
ffx repository create "$work/repo"
ffx repository server start --background --address '[::]:0' --repo-path "$work/repo" --repository "$repo"
ffx target repository register --repository "$repo"

export FUCHSIA_SDK="$sdk" FUCHSIA_WORK="$work" FUCHSIA_REPOSITORY="$repo"
FUCHSIA_API_LEVEL=$(ffx --machine json version | json '["tool_version"]["api_level"]')
export FUCHSIA_API_LEVEL
export CARGO_TARGET_X86_64_UNKNOWN_FUCHSIA_RUNNER="$(dirname "$(realpath "$0")")/fuchsia-test-runner.sh"

"$@"
