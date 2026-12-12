#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# BenchmarkRunner's benchmarks on Eurasia (newspeak/EurasiaBenchmarkApp.ns),
# measured as BenchmarkRunner>>report does, in runs per second (psoup's own
# numbers, for comparison, are in the results document). Arguments name the
# benchmarks to run (all when none). Results: newspeak/
# EURASIA_PERFORMANCE_2026-11-19.md. Needs what scripts/genesis.sh needs.
# Outputs go to target/benchmarks/.
set -eu
cd "$(dirname "$0")/.."
EURASIA=$(pwd)
NEWSPEAK=${NEWSPEAK:-$EURASIA/../newspeak}
P=$NEWSPEAK  # the library sources (formerly primordialsoup/newspeak; PSOUP_RETIREMENT_PLAN_2026-12-11.md step 1)
OUT=$EURASIA/target/benchmarks
mkdir -p "$OUT"

PACKAGER=$EURASIA/scripts/packager.sh  # the packager, built from the current sources by stage 0 (stage0/README.md)
echo "== packaging and genesis"
MODULES="$P/Kernel.ns $P/platform/PrimordialSoup/Collections.ns $NEWSPEAK/platform/Eurasia/Actors.ns $NEWSPEAK/platform/Eurasia/Runtime.ns"
for b in ClosureDefFibonacci ClosureFibonacci DeltaBlue MethodFibonacci NLRImmediate NLRLoop ParserCombinators Richards SlotRead SlotWrite Splay; do
  MODULES="$MODULES $P/$b.ns"
done
# shellcheck disable=SC2086
"$PACKAGER" --entry-in-kernel "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv \
  "$NEWSPEAK/EurasiaBenchmarkApp.ns" $MODULES "$OUT/genesis.eus" > "$OUT/package.log"
cargo build -q --release -p eurasia-native
(cd "$OUT" && "$EURASIA/target/release/eurasia" genesis.eus base.eus)
echo "== Eurasia (native)"
"$EURASIA/target/release/eurasia" "$OUT/base.eus" "$@" | tee "$OUT/eurasia.txt"
