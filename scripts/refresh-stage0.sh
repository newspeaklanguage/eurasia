#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# Replaces stage 0 (stage0/README.md) with the current VM and the current
# packager: an explicit step, run when the pinned pair can no longer build the
# current packager (a kernel or natives change the pinned VM does not have), or
# to move it forward. The new pair must rebuild its own packager byte for byte
# (a fixpoint) before it replaces the old one; otherwise nothing changes.
# Commit stage0/ afterwards.
set -eu
cd "$(dirname "$0")/.."
EURASIA=$(pwd)
NEW=$EURASIA/target/stage0-new
rm -rf "$NEW"
mkdir -p "$NEW"

echo "== the current VM"
cargo build -q --release -p eurasia-native
cargo build -q --release -p eurasia-web --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/eurasia_web.wasm web/eurasia.mjs web/run-node.mjs "$NEW/"

echo "== the current packager, for the current VM (built with the old stage 0)"
python3 scripts/tool-image.py "${NEWSPEAK:-$EURASIA/../newspeak}/platform/Eurasia/EurasiaPackager.ns" "$NEW/build" > /dev/null
cp "$NEW/build/base.eus" "$NEW/packager.eus"

echo "== the fixpoint: the new stage 0 rebuilds its packager"
rm -rf "$NEW/cache"
EURASIA_STAGE0=$NEW EURASIA_PACKAGER_CACHE=$NEW/cache python3 -c "
import importlib.util, sys
spec = importlib.util.spec_from_file_location('t', 'scripts/tool-image.py')
t = importlib.util.module_from_spec(spec); spec.loader.exec_module(t)
print(t.packager())" > /dev/null
cmp "$NEW/packager.eus" "$NEW/cache/base.eus" \
  || { echo "the new stage 0 does not rebuild its own packager; stage 0 is unchanged"; exit 1; }

for f in eurasia_web.wasm eurasia.mjs run-node.mjs packager.eus; do cp "$NEW/$f" stage0/; done
rm -rf "$NEW"
echo "stage 0 replaced:"
shasum -a 256 stage0/eurasia_web.wasm stage0/eurasia.mjs stage0/run-node.mjs stage0/packager.eus
echo "Record the new hashes and sources in stage0/README.md, then commit stage0/."
