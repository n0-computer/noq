#!/bin/bash
# Installs the x64 Fuchsia SDK to $FUCHSIA_PREFIX/sdk and its minimal.x64
# product bundle to $FUCHSIA_PREFIX/product.
set -euo pipefail

version=${FUCHSIA_SDK_VERSION:?}
prefix=${FUCHSIA_PREFIX:-/opt/fuchsia}
mkdir -p "$prefix"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -sSfL --retry 3 -o "$tmp/sdk.zip" \
    "https://chrome-infra-packages.appspot.com/dl/fuchsia/sdk/core/linux-amd64/+/version:$version"
unzip -q "$tmp/sdk.zip" -d "$prefix/sdk" \
    -x 'obj/*' 'packages/*' 'arch/arm64/*' 'arch/riscv64/*' 'tools/arm64/*' 'tools/x64/qemu_internal/*'

export HOME="$tmp/home" FFX_ISOLATE_DIR="$tmp/isolate"
mkdir -p "$FFX_ISOLATE_DIR" "$HOME"
ffx() { "$prefix/sdk/tools/x64/ffx" "$@"; }
json() { python3 -c "import json, sys; print(json.load(sys.stdin)$1)"; }
ffx config analytics disable >/dev/null
url=$(ffx --machine json product lookup minimal.x64 "$version" \
    --base-url "gs://fuchsia/development/$version" | json '["transfer_manifest_url"]')
ffx product download "$url" "$prefix/product"

chmod -R a+rX "$prefix"
echo "$version" >"$prefix/version"
