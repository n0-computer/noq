#!/bin/bash
# Cargo's runner for x86_64-unknown-fuchsia: runs a test executable as a test
# component on the emulator fuchsia-with-emulator.sh started, with the
# arguments given, and exits with 0 when it passed.
#
# Usage: fuchsia-test-runner.sh TEST_EXECUTABLE [ARG...]
#
# nextest calls this once per test executable to list its tests and once per
# test to run it. The executable is packaged and published on the first call.
# `ffx test run` wraps the executable's stdout in its own report, so this writes
# out the stdout and stderr ffx stored in its output directory instead: nextest
# parses the test list from stdout.
set -euo pipefail

sdk=${FUCHSIA_SDK:?run this under fuchsia-with-emulator.sh}
work=${FUCHSIA_WORK:?run this under fuchsia-with-emulator.sh}
repo=${FUCHSIA_REPOSITORY:?run this under fuchsia-with-emulator.sh}
api_level=${FUCHSIA_API_LEVEL:?run this under fuchsia-with-emulator.sh}
test=$(realpath "$1")
shift

ffx() { HOME="$work/home" FFX_ISOLATE_DIR="$work/isolate" "$sdk/tools/x64/ffx" "$@"; }

# Package names take lowercase letters, digits, `-`, `_` and `.`. cargo's hash
# suffix is kept, so that each executable gets a package of its own.
name=$(basename "$test" | tr '[:upper:]' '[:lower:]')
pkg="$work/pkg/$name"

# nextest runs tests in parallel; one lock serialises packaging and publishing,
# as all packages go to the same repository.
exec 9>"$work/pkg/lock"
flock 9
if [[ ! -e $pkg/published || $test -nt $pkg/published ]]; then
    rm -rf "$pkg"
    mkdir -p "$pkg/meta"
    printf '{"name": "%s", "version": "0"}\n' "$name" >"$pkg/meta/package"
    # elf_test_runner passes the suite when the executable exits with 0, and
    # appends the arguments `ffx test run` gets after `--`. A system test may
    # use the system's netstack, which the tests' sockets need.
    cat >"$pkg/$name.cml" <<EOF
{
    program: {
        runner: "elf_test_runner",
        binary: "bin/$name",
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
    ffx package build "$pkg/manifest" -o "$pkg/out" --api-level "$api_level" >&2
    ffx repository publish --package "$pkg/out/package_manifest.json" "$work/repo" >&2
    touch "$pkg/published"
fi
flock -u 9

out=$(mktemp -d "$work/out.XXXXXX")
trap 'rm -rf "$out"' EXIT
status=0
ffx test run --output-directory "$out/results" "fuchsia-pkg://$repo/$name#meta/$name.cm" -- "$@" \
    >"$out/ffx.log" 2>&1 || status=$?

# Writes the artifacts of the given types, run_summary.json's artifact_type,
# from the suite and its one case, `main`.
artifacts() {
    python3 - "$out/results" "$@" <<'EOF'
import json, os, shutil, sys

results, types = sys.argv[1], set(sys.argv[2:])
with open(os.path.join(results, "run_summary.json")) as f:
    summary = json.load(f)
for suite in summary["data"]["suites"]:
    for entry in [suite, *suite["cases"]]:
        for name, artifact in entry["artifacts"].items():
            if artifact["artifact_type"] in types:
                with open(os.path.join(results, entry["artifact_dir"], name), "rb") as f:
                    shutil.copyfileobj(f, sys.stdout.buffer)
EOF
}

if [[ ! -e $out/results/run_summary.json ]]; then
    cat "$out/ffx.log" >&2
    exit $((status ? status : 1))
fi
artifacts STDOUT
artifacts STDERR >&2
if [[ $status -ne 0 ]]; then
    {
        echo "---- ffx test run exited with $status; the test's syslog:"
        artifacts SYSLOG
    } >&2
fi
exit $status
