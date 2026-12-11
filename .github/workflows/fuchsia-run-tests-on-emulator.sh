#!/bin/bash
# Runs test executables on a Fuchsia emulator, each as a test component of its
# own through `ffx test run`.
#
# Usage: fuchsia-run-tests-on-emulator.sh TEST_EXECUTABLE...
#
# FUCHSIA_SDK is an unpacked Fuchsia core SDK. The emulator runs the minimal
# product of the same version, downloaded here. FUCHSIA_WORK is where the
# product, the package repository and ffx's state go; keep it short, as qemu
# takes sockets under it.
set -euo pipefail

sdk=${FUCHSIA_SDK:?set FUCHSIA_SDK to an unpacked Fuchsia core SDK}
work=${FUCHSIA_WORK:-/tmp/fx}
if [[ $# -eq 0 ]]; then
    echo "no test executables given" >&2
    exit 1
fi

mkdir -p "$work/home" "$work/isolate" "$work/pkg"
export HOME="$work/home" FFX_ISOLATE_DIR="$work/isolate"
ffx() { "$sdk/tools/x64/ffx" "$@"; }
json() { python3 -c "import json, sys; print(json.load(sys.stdin)$1)"; }

ffx config analytics disable >/dev/null
ffx config set log.dir "$work/log"

version=$(json '["id"]' <"$sdk/meta/manifest.json")
url=$(ffx --machine json product lookup minimal.x64 "$version" \
    --base-url "gs://fuchsia/development/$version" | json '["transfer_manifest_url"]')
ffx product download "$url" "$work/product"

ffx emu start "$work/product" --headless --net user --accel auto --log "$work/emulator.log"
trap 'ffx emu stop --all || true; ffx repository server stop --all || true' EXIT

repo=noq-tests
ffx repository create "$work/repo"
ffx repository server start --background --address '[::]:0' --repo-path "$work/repo" --repository "$repo"
ffx target repository register --repository "$repo"
api_level=$(ffx --machine json version | json '["tool_version"]["api_level"]')

any_failures=0
for test in "$@"; do
    # Package names take lowercase letters, digits, `-`, `_` and `.`: drop
    # cargo's hash suffix, the rest of a crate's name fits.
    name=$(basename "$test" | sed 's/-[0-9a-f]*$//' | tr '[:upper:]' '[:lower:]')
    pkg="$work/pkg/$name"
    mkdir -p "$pkg/meta"
    printf '{"name": "%s", "version": "0"}\n' "$name" >"$pkg/meta/package"
    # elf_test_runner passes the suite when the binary exits with 0. A system
    # test may use the system's netstack, which the tests' sockets need.
    cat >"$pkg/$name.cml" <<EOF
{
    program: {
        runner: "elf_test_runner",
        binary: "bin/$name",
        args: [ "--test-threads=1" ],
        environ: [ "RUST_BACKTRACE=1" ],
    },
    capabilities: [
        { protocol: "fuchsia.test.Suite" },
    ],
    expose: [
        { protocol: "fuchsia.test.Suite", from: "self" },
    ],
    use: [
        { protocol: [ "fuchsia.posix.socket.Provider", "fuchsia.process.Launcher" ] },
    ],
    facets: {
        "fuchsia.test": { type: "system" },
    },
}
EOF
    "$sdk/tools/x64/cmc" compile "$pkg/$name.cml" --includepath "$pkg" -o "$pkg/meta/$name.cm"
    cat >"$pkg/manifest" <<EOF
bin/$name=$test
lib/ld.so.1=$sdk/arch/x64/sysroot/dist/lib/ld.so.1
lib/libfdio.so=$sdk/arch/x64/dist/libfdio.so
meta/package=$pkg/meta/package
meta/$name.cm=$pkg/meta/$name.cm
EOF
    ffx package build "$pkg/manifest" -o "$pkg/out" --api-level "$api_level"
    ffx repository publish --package "$pkg/out/package_manifest.json" "$work/repo"
    ffx test run "fuchsia-pkg://$repo/$name#meta/$name.cm" || any_failures=1
done

exit $any_failures
