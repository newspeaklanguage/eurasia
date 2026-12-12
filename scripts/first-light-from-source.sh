#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# M1b end to end: compile EurasiaFirstLight.ns with the V5 compiler and
# package it with EurasiaPackager (on stage 0, scripts/packager.sh; it was
# psoup), run the image on Eurasia, and check the output. Needs the newspeak
# checkout beside this one (override with NEWSPEAK) and Node. Outputs go to
# target/first-light/.
set -eu
cd "$(dirname "$0")/.."
EURASIA=$(pwd)
NEWSPEAK=${NEWSPEAK:-$EURASIA/../newspeak}
OUT=$EURASIA/target/first-light
mkdir -p "$OUT"

PACKAGER=$EURASIA/scripts/packager.sh  # the packager, built from the current sources by stage 0 (stage0/README.md)

echo "== packaging EurasiaFirstLight.ns"
"$PACKAGER" \
  "$NEWSPEAK/EurasiaFirstLight.ns" Main "$OUT/first-light.eus"

echo "== running on Eurasia"
cargo run -q -p eurasia-native -- "$OUT/first-light.eus" > "$OUT/output.txt"
expected=$(printf '7\nwrongKind\naddFromInteger:\n20')
if [ "$(cat "$OUT/output.txt")" = "$expected" ]; then
  cat "$OUT/output.txt"
  echo "First light from source: output as expected."
else
  echo "Unexpected output:"; cat "$OUT/output.txt"; exit 1
fi
