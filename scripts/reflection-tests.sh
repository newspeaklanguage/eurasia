#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# Reflection (M6, newspeak/EURASIA_M6_REFLECTION_DESIGN_2026-11-18.md): the
# compiler probe compiles a class from source on Eurasia with psoup's
# compiler, builds it into program objects (Method new, InstanceMixin new,
# ClassMixin new), applies them and runs the class; its output is checked,
# also under GC stress. The debugger probe checks that a broken thread, made
# by the handler of last resort as the IDE makes it, can be inspected after
# its turn has ended. Needs what scripts/genesis.sh needs. Outputs go to
# target/reflection/.
set -eu
cd "$(dirname "$0")/.."
EURASIA=$(pwd)
NEWSPEAK=${NEWSPEAK:-$EURASIA/../newspeak}
PRIMORDIALSOUP=${PRIMORDIALSOUP:-$EURASIA/../primordialsoup}
PSOUP=$PRIMORDIALSOUP/out/ReleaseX64/primordialsoup
P=$NEWSPEAK  # the library sources (formerly primordialsoup/newspeak; PSOUP_RETIREMENT_PLAN_2026-12-11.md step 1)
OUT=$EURASIA/target/reflection
mkdir -p "$OUT"

echo "== building EurasiaPackager.vfuel"
(cd "$PRIMORDIALSOUP" && "$PSOUP" ./out/snapshots/WebCompiler.vfuel \
  ./newspeak/*.ns \
  ./newspeak/platform/PrimordialSoup/*.ns \
  "$NEWSPEAK/Newspeak2V5BytecodeCompilation.ns" \
  "$NEWSPEAK/EurasiaPackager.ns" \
  PrimordialSoup/RuntimeWithMirrors EurasiaPackager "$OUT/EurasiaPackager.vfuel" > "$OUT/build.log" 2>&1) \
  || { echo "building the packager failed; see $OUT/build.log"; exit 1; }

echo "== the compiler probe"
MODULES="$P/Kernel.ns $P/platform/PrimordialSoup/Collections.ns $NEWSPEAK/platform/Eurasia/Actors.ns $NEWSPEAK/platform/Eurasia/Runtime.ns $P/NewspeakASTs.ns $P/NewspeakPredictiveParsing.ns $P/IntermediatesForPrimordialSoup.ns $P/NewspeakCompilation.ns $P/NewspeakBytecodeCompilation.ns $NEWSPEAK/Newspeak2V5BytecodeCompilation.ns"
# shellcheck disable=SC2086
"$PSOUP" "$OUT/EurasiaPackager.vfuel" --entry-in-kernel "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv \
  "$NEWSPEAK/EurasiaCompilerProbe.ns" $MODULES "$OUT/genesis.eus" > "$OUT/package.log"
cargo build -q --release -p eurasia-native
EURASIA_BIN=$EURASIA/target/release/eurasia
(cd "$OUT" && "$EURASIA_BIN" genesis.eus base.eus)
"$EURASIA_BIN" "$OUT/base.eus" | tee "$OUT/output.txt"
expected=$(printf '%s\n' 'compiled Probe' 42 56 'built at run time!' 'class side' done)
[ "$(cat "$OUT/output.txt")" = "$expected" ] || { echo "Unexpected output from the compiler probe."; exit 1; }
EURASIA_GC_STRESS=200 "$EURASIA_BIN" "$OUT/base.eus" > "$OUT/output-stress.txt"
cmp "$OUT/output.txt" "$OUT/output-stress.txt" || { echo "GC stress changed the output"; exit 1; }
echo "== the debugger probe: a broken thread outlives its turn"
REFLECTIVE="$P/Kernel.ns $P/platform/PrimordialSoup/Collections.ns $NEWSPEAK/platform/Eurasia/Actors.ns $NEWSPEAK/platform/Eurasia/Runtime.ns $NEWSPEAK/platform/Eurasia/Mirrors.ns $NEWSPEAK/platform/Eurasia/RuntimeWithMirrors.ns $P/NewspeakASTs.ns $P/NewspeakPredictiveParsing.ns $P/IntermediatesForPrimordialSoup.ns $P/NewspeakCompilation.ns $P/NewspeakBytecodeCompilation.ns $NEWSPEAK/Newspeak2V5BytecodeCompilation.ns $P/MetadataParsing.ns"
mkdir -p "$OUT/debugger"
# shellcheck disable=SC2086
"$PSOUP" "$OUT/EurasiaPackager.vfuel" --entry-in-kernel "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv \
  "$NEWSPEAK/EurasiaDebuggerProbe.ns" $REFLECTIVE "$OUT/debugger/genesis.eus" > "$OUT/debugger/package.log"
(cd "$OUT/debugger" && "$EURASIA_BIN" genesis.eus base.eus)
"$EURASIA_BIN" "$OUT/debugger/base.eus" | tee "$OUT/debugger/output.txt"
expected=$(printf '%s\n' \
  "Exception in turn without resolver: instance of EurasiaDebuggerProbe 'main:args:' -- MessageNotUnderstood: SmallInteger foo" \
  'broken true' \
  'stack doesNotUnderstand: failingMethod: main:args: object:perform:with: sendTo: deliver on:do: deliver drainQueue drainQueue dispatchMessage:port:' \
  'receiver true' done)
[ "$(cat "$OUT/debugger/output.txt")" = "$expected" ] || { echo "Unexpected output from the debugger probe."; exit 1; }
EURASIA_GC_STRESS=200 "$EURASIA_BIN" "$OUT/debugger/base.eus" > "$OUT/debugger/output-stress.txt"
cmp "$OUT/debugger/output.txt" "$OUT/debugger/output-stress.txt" || { echo "GC stress changed the debugger probe's output"; exit 1; }
echo "== reclassifying an object (vm reclassify:as:, changeObjectClass)"
mkdir -p "$OUT/reclassify"
# shellcheck disable=SC2086
"$PSOUP" "$OUT/EurasiaPackager.vfuel" --entry-in-kernel "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv \
  "$NEWSPEAK/EurasiaReclassifyProbe.ns" $REFLECTIVE "$OUT/reclassify/genesis.eus" > "$OUT/reclassify/package.log"
(cd "$OUT/reclassify" && "$EURASIA_BIN" genesis.eus base.eus)
"$EURASIA_BIN" "$OUT/reclassify/base.eus" | tee "$OUT/reclassify/output.txt"
expected=$(printf '%s\n' \
  'up: Point3 112 z nil same true' \
  'down: Point2 12 same true' \
  'across: Other a nil' \
  "nested kept: true 'holder'" \
  'nested dropped: false nil' \
  'not ordinary: wrongKind 1' \
  'not an ordinary class: wrongKind 2' \
  'running activation: wrongKind 2' \
  done)
[ "$(cat "$OUT/reclassify/output.txt")" = "$expected" ] || { echo "Unexpected output from the reclassify probe."; exit 1; }
EURASIA_GC_STRESS=200 "$EURASIA_BIN" "$OUT/reclassify/base.eus" > "$OUT/reclassify/output-stress.txt"
cmp "$OUT/reclassify/output.txt" "$OUT/reclassify/output-stress.txt" || { echo "GC stress changed the reclassify probe's output"; exit 1; }
echo "== changing a class: its subclasses and its mixin's applications follow (one walk per install, vm allClasses)"
mkdir -p "$OUT/class-change"
# shellcheck disable=SC2086
"$PSOUP" "$OUT/EurasiaPackager.vfuel" --entry-in-kernel "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv \
  "$NEWSPEAK/EurasiaClassChangeProbe.ns" $REFLECTIVE "$OUT/class-change/genesis.eus" > "$OUT/class-change/package.log"
(cd "$OUT/class-change" && "$EURASIA_BIN" genesis.eus base.eus)
"$EURASIA_BIN" "$OUT/class-change/base.eus" | tee "$OUT/class-change/output.txt"
expected=$(printf '%s\n' \
  'before: old old old old 3 3 1 1001' \
  'after: new new new new 103 103 101 1101' \
  'new instances: 33 33 31 1031' \
  done)
[ "$(cat "$OUT/class-change/output.txt")" = "$expected" ] || { echo "Unexpected output from the class-change probe."; exit 1; }
EURASIA_GC_STRESS=200 "$EURASIA_BIN" "$OUT/class-change/base.eus" > "$OUT/class-change/output-stress.txt"
cmp "$OUT/class-change/output.txt" "$OUT/class-change/output-stress.txt" || { echo "GC stress changed the class-change probe's output"; exit 1; }
echo "== deploying from what is running: an application writes a genesis image of itself"
# The build and deploy design, section 4.2: platform mirrors
# genesisImageOfApplicationKeepingSources: (the native VmGenesisImage). The
# image it writes must hold the same methods as the one packaged from source
# (eurasia --methods), and run, afresh, as that one does.
DEPLOY=$OUT/deploy
python3 scripts/tool-image.py "$NEWSPEAK/EurasiaDeployProbe.ns" "$DEPLOY" > /dev/null
"$EURASIA_BIN" "$DEPLOY/base.eus" deploy "$DEPLOY/self.genesis.eus" | tee "$DEPLOY/deploying.txt"
grep -q '^deployed [0-9]* bytes$' "$DEPLOY/deploying.txt" || { echo "the probe did not deploy itself"; exit 1; }
"$EURASIA_BIN" --methods "$DEPLOY/genesis.eus" > "$DEPLOY/packaged-methods.txt"
"$EURASIA_BIN" --methods "$DEPLOY/self.genesis.eus" > "$DEPLOY/deployed-methods.txt"
cmp "$DEPLOY/packaged-methods.txt" "$DEPLOY/deployed-methods.txt" \
  || { echo "the deployed image's methods differ from the packaged image's"; exit 1; }
(cd "$DEPLOY" && "$EURASIA_BIN" self.genesis.eus self.base.eus)
[ "$("$EURASIA_BIN" "$DEPLOY/self.base.eus")" = "running, run 1" ] \
  || { echo "the deployed image does not run afresh"; exit 1; }
echo "deployed: $(wc -l < "$DEPLOY/deployed-methods.txt") methods, as packaged; the image runs afresh"
# Without sources (the IDE's deploy without mirrors): the same methods, no
# source strings (so a smaller image), and it runs afresh. Then an image of
# just the kernel, without sources: the program objects only this
# application reaches die in the copy, and nil, after every program object
# in an image, moves; the VM used to strip sources after collecting, writing
# nil's old address, and the image writer panicked.
"$EURASIA_BIN" "$DEPLOY/base.eus" deploy-without-sources "$DEPLOY/bare.genesis.eus" > /dev/null
"$EURASIA_BIN" --methods "$DEPLOY/bare.genesis.eus" > "$DEPLOY/bare-methods.txt"
cmp "$DEPLOY/packaged-methods.txt" "$DEPLOY/bare-methods.txt" \
  || { echo "the image deployed without sources has different methods"; exit 1; }
[ "$(wc -c < "$DEPLOY/bare.genesis.eus")" -lt "$(( $(wc -c < "$DEPLOY/self.genesis.eus") * 2 / 3 ))" ] \
  || { echo "the image deployed without sources still holds them"; ls -l "$DEPLOY"/*.genesis.eus; exit 1; }
(cd "$DEPLOY" && "$EURASIA_BIN" bare.genesis.eus bare.base.eus)
[ "$("$EURASIA_BIN" "$DEPLOY/bare.base.eus")" = "running, run 1" ] \
  || { echo "the image deployed without sources does not run afresh"; exit 1; }
"$EURASIA_BIN" "$DEPLOY/base.eus" deploy-small-without-sources "$DEPLOY/small.genesis.eus" > "$DEPLOY/small.txt" 2>&1 \
  || { cat "$DEPLOY/small.txt"; echo "an image of less than the running program, without sources, failed"; exit 1; }
"$EURASIA_BIN" --methods "$DEPLOY/small.genesis.eus" > /dev/null \
  || { echo "the image of just the kernel does not read back"; exit 1; }
echo "deployed without sources: $(wc -c < "$DEPLOY/bare.genesis.eus") bytes against $(wc -c < "$DEPLOY/self.genesis.eus"), the same methods, runs afresh; an image of just the kernel too"
echo "Reflection: the compiler runs on Eurasia and its classes run; a broken thread outlives its turn; an object is reclassified; a class's change reaches its subclasses and its mixin's applications; an application deploys itself."
