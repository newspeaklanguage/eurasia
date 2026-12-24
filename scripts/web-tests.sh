#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# The web host (M5): builds the wasm32 VM and runs, under Node through the
# browser's loader (web/eurasia.mjs), the images genesis.sh and kernel-tests.sh
# built. The base image must print exactly what the native VM printed, and
# every kernel test must have the same outcome; the kernel tests, which use
# timers, must also have waited for one (the non-blocking path). Compiled:
# the kernel tests with every method compiled must have the same outcomes,
# and compiled code must not go on after a collection
# (EurasiaCompiledGCProbe) nor trap in a callback with a checkpoint pending
# (EurasiaCallbackSafepointProbe), and vm exit: in a callback must end the run
# (EurasiaExitProbe); STRESS=1 adds the kernel tests compiled under GC
# stress.
# Run genesis.sh and kernel-tests.sh first. Also copies the build and the base
# image into target/web/ beside the page, for a browser (web/index.html).
set -eu
cd "$(dirname "$0")/.."
EURASIA=$(pwd)
PACKAGER=$EURASIA/scripts/packager.sh  # the packager, built from the current sources by stage 0 (stage0/README.md)
OUT=$EURASIA/target/web
mkdir -p "$OUT"

cargo build -q --release -p eurasia-web --target wasm32-unknown-unknown
WASM=$EURASIA/target/wasm32-unknown-unknown/release/eurasia_web.wasm
ls -l "$WASM"

echo "== the base image on wasm"
[ -f target/genesis/base.eus ] || { echo "run scripts/genesis.sh first"; exit 1; }
node web/run-node.mjs "$WASM" target/genesis/base.eus > "$OUT/base-output.txt"
cmp "$OUT/base-output.txt" target/genesis/output.txt \
  || { echo "the base image prints differently on wasm"; exit 1; }

echo "== the kernel tests on wasm"
[ -f target/kerneltests/base.eus ] || { echo "run scripts/kernel-tests.sh first"; exit 1; }
target/release/eurasia target/kerneltests/base.eus > "$OUT/kernel-native.txt" 2>&1 || true
EURASIA_WEB_STATS=1 node web/run-node.mjs "$WASM" target/kerneltests/base.eus \
  > "$OUT/kernel-wasm.txt" 2> "$OUT/kernel-wasm-stats.txt" || true
# Outcomes, not raw output: how often a timer test's callback fails depends
# on wall-clock timing, on either VM.
grep '>>' "$OUT/kernel-native.txt" | sort > "$OUT/kernel-native-outcomes.txt"
grep '>>' "$OUT/kernel-wasm.txt" | sort > "$OUT/kernel-wasm-outcomes.txt"
[ "$(wc -l < "$OUT/kernel-wasm-outcomes.txt")" -gt 400 ] || { echo "the kernel tests did not run on wasm"; exit 1; }
cmp "$OUT/kernel-native-outcomes.txt" "$OUT/kernel-wasm-outcomes.txt" \
  || { echo "the kernel tests have different outcomes on wasm"; exit 1; }
tail -1 "$OUT/kernel-wasm.txt" | grep -qx done || { echo "the kernel tests did not finish on wasm"; exit 1; }
cat "$OUT/kernel-wasm-stats.txt"

echo "== the kernel tests on wasm, every method compiled"
# The baseline compiler (newspeak/EURASIA_COMPILER_DESIGN_2026-11-19.md):
# compiled at its first activation, every method the tests run must give the
# interpreter's outcomes; with STRESS=1, also with a collection after every
# 64 allocations.
EURASIA_JIT=1 EURASIA_WEB_STATS=1 node web/run-node.mjs "$WASM" target/kerneltests/base.eus \
  > "$OUT/kernel-jit.txt" 2> "$OUT/kernel-jit-stats.txt" || true
grep '>>' "$OUT/kernel-jit.txt" | sort > "$OUT/kernel-jit-outcomes.txt"
cmp "$OUT/kernel-native-outcomes.txt" "$OUT/kernel-jit-outcomes.txt" \
  || { echo "the kernel tests have different outcomes compiled"; exit 1; }
tail -1 "$OUT/kernel-jit.txt" | grep -qx done || { echo "the kernel tests did not finish compiled"; exit 1; }
grep -q "eurasia: .* [1-9][0-9]* methods compiled" "$OUT/kernel-jit-stats.txt" \
  || { echo "no method was compiled"; cat "$OUT/kernel-jit-stats.txt"; exit 1; }
cat "$OUT/kernel-jit-stats.txt"

echo "== the kernel tests on wasm, compiled at the 100th activation or loop iteration"
# As the sites run (newspeak's deploy-boot.js): a method is compiled when its
# activations and its loops' backward jumps reach 100, and a loop already
# running goes on in the compiled code from its next iteration. The outcomes
# must still be the interpreter's.
EURASIA_JIT=100 EURASIA_WEB_STATS=1 node web/run-node.mjs "$WASM" target/kerneltests/base.eus \
  > "$OUT/kernel-jit100.txt" 2> "$OUT/kernel-jit100-stats.txt" || true
grep '>>' "$OUT/kernel-jit100.txt" | sort > "$OUT/kernel-jit100-outcomes.txt"
cmp "$OUT/kernel-native-outcomes.txt" "$OUT/kernel-jit100-outcomes.txt" \
  || { echo "the kernel tests have different outcomes compiled at 100"; exit 1; }
tail -1 "$OUT/kernel-jit100.txt" | grep -qx done || { echo "the kernel tests did not finish compiled at 100"; exit 1; }
grep -q "eurasia: .* [1-9][0-9]* methods compiled" "$OUT/kernel-jit100-stats.txt" \
  || { echo "no method was compiled at 100"; cat "$OUT/kernel-jit100-stats.txt"; exit 1; }
cat "$OUT/kernel-jit100-stats.txt"
if [ "${STRESS:-}" = 1 ]; then
  EURASIA_JIT=1 EURASIA_GC_STRESS=64 node web/run-node.mjs "$WASM" target/kerneltests/base.eus \
    > "$OUT/kernel-jit-stress.txt" 2>&1 || true
  grep '>>' "$OUT/kernel-jit-stress.txt" | sort > "$OUT/kernel-jit-stress-outcomes.txt"
  cmp "$OUT/kernel-native-outcomes.txt" "$OUT/kernel-jit-stress-outcomes.txt" \
    || { echo "the kernel tests have different outcomes compiled, under GC stress"; exit 1; }
  echo "the same outcomes compiled under GC stress"
fi
grep -q "eurasia: [1-9][0-9]* timer waits" "$OUT/kernel-wasm-stats.txt" \
  || { echo "the kernel tests never waited for a timer"; exit 1; }

echo "== compiled code across collections (EurasiaCompiledGCProbe)"
NEWSPEAK=${NEWSPEAK:-$EURASIA/../newspeak}
P=$NEWSPEAK  # the library sources (formerly primordialsoup/newspeak; PSOUP_RETIREMENT_PLAN_2026-12-11.md step 1)
mkdir -p "$OUT/gcprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaCompiledGCProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/gcprobe/genesis.eus" > "$OUT/gcprobe/package.log"
(cd "$OUT/gcprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
EURASIA_JIT=1 node web/run-node.mjs "$WASM" "$OUT/gcprobe/base.eus" > "$OUT/gcprobe/output.txt"
cat "$OUT/gcprobe/output.txt"
grep -qx "compiled code across collections: 0 of 20 rounds failed" "$OUT/gcprobe/output.txt" \
  || { echo "compiled code went on after a collection"; exit 1; }

echo "== compiled code in a callback with a checkpoint pending (EurasiaCallbackSafepointProbe)"
# Save Image from a DOM event used to trap: see the probe's comment. A host
# timer's callback asks for a checkpoint and makes three million sends,
# compiled; it must run to its end.
mkdir -p "$OUT/cbprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaCallbackSafepointProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/cbprobe/genesis.eus" > "$OUT/cbprobe/package.log"
(cd "$OUT/cbprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
EURASIA_JIT=1 node web/run-node.mjs "$WASM" "$OUT/cbprobe/base.eus" > "$OUT/cbprobe/output.txt" 2>&1 || true
cat "$OUT/cbprobe/output.txt"
grep -qx "sends in a callback with a checkpoint pending: 3000000 sends, sum 9000003" "$OUT/cbprobe/output.txt" \
  || { echo "compiled code in a callback with a checkpoint pending did not run to its end"; exit 1; }

echo "== vm exit: in a callback (EurasiaExitProbe)"
# An exit inside a block the host calls ends the run with its code, as on
# Eastasia: a host timer's block with the VM idle exits with 4; a block a
# host operation calls within a turn exits with 5, and the turn does not go
# on. Pending timers, Newspeak's and the host's, must not run after it.
# Before, the exit failed with "a callback exited" and the program went on.
mkdir -p "$OUT/exitprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaExitProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/exitprobe/genesis.eus" > "$OUT/exitprobe/package.log"
(cd "$OUT/exitprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
for jit in 0 1; do
  for case in callback:4 nested:5; do
    kind=${case%:*}; code=${case#*:}
    status=0
    EURASIA_JIT=$jit node web/run-node.mjs "$WASM" "$OUT/exitprobe/base.eus" "$kind" > "$OUT/exitprobe/$kind-$jit.txt" 2>&1 || status=$?
    cat "$OUT/exitprobe/$kind-$jit.txt"
    [ "$status" = "$code" ] && [ "$(cat "$OUT/exitprobe/$kind-$jit.txt")" = "exiting with $code" ] \
      || { echo "vm exit: in a callback ($kind, EURASIA_JIT=$jit) did not end the run with $code (status $status)"; exit 1; }
  done
done

echo "== bytes in bulk between ByteArrays and the host (EurasiaByteCopyProbe)"
# Native 185: a ByteArray crosses to the host as a new Uint8Array with a
# copy of its bytes, and Alien>>asByteArray copies an ArrayBuffer's, a typed
# array's or a DataView's bytes back into a new ByteArray; both copy, and
# asByteArray fails for anything else. Before, a ByteArray could not cross
# (#wrongKind) and reading one back took a host call per byte.
mkdir -p "$OUT/bytesprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaByteCopyProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/bytesprobe/genesis.eus" > "$OUT/bytesprobe/package.log"
(cd "$OUT/bytesprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
node web/run-node.mjs "$WASM" "$OUT/bytesprobe/base.eus" > "$OUT/bytesprobe/output.txt" 2>&1 || true
cat "$OUT/bytesprobe/output.txt"
grep -v '^out and back took' "$OUT/bytesprobe/output.txt" > "$OUT/bytesprobe/lines.txt"
cat > "$OUT/bytesprobe/expected.txt" <<'EXPECTED'
out: Uint8Array true, length 3, elements 0 255 7
out is a copy: true
in from a Uint8Array: 3 bytes, 0 255 7
in is a copy: true
in from an ArrayBuffer: 0 255 7
in from a DataView of bytes 2 to 3: 255 7
in from an Object fails: true
a ByteArray answered by a callback: true 9 255 7
3000000 bytes out and back, equal: true
done
EXPECTED
cmp -s "$OUT/bytesprobe/lines.txt" "$OUT/bytesprobe/expected.txt" \
  || { echo "bytes did not cross as they should"; diff "$OUT/bytesprobe/expected.txt" "$OUT/bytesprobe/lines.txt"; exit 1; }

echo "== a host call's values across a collection in a callback (EurasiaInFlightGCProbe)"
# The interpreter takes a host call's receiver, arguments and fixed answer
# off the stack; while the host runs they are roots (Vm::in_flight), so a
# callback that collects cannot leave them stale. Without that, at:put:
# through a JavaScript setter that collects answered a stale value, 20 of 20.
mkdir -p "$OUT/inflightprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaInFlightGCProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/inflightprobe/genesis.eus" > "$OUT/inflightprobe/package.log"
(cd "$OUT/inflightprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
node web/run-node.mjs "$WASM" "$OUT/inflightprobe/base.eus" > "$OUT/inflightprobe/output.txt" 2>&1 || true
cat "$OUT/inflightprobe/output.txt"
grep -qx "answers across a collection in a host call: 0 of 20 stale" "$OUT/inflightprobe/output.txt" \
  || { echo "a host call's values went stale across a collection"; exit 1; }

echo "== memory exhausted, cleanly (EurasiaExpatRetentionProbe)"
# Expats the VM never releases keep 300 Arrays of a million elements, more
# than wasm32's arena may hold: the VM must stop with its memory exhausted
# (VmError::OutOfMemory), not panic with a capacity overflow, as it did
# while an IDE re-rendered a document (2026-12-02).
mkdir -p "$OUT/oomprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaExpatRetentionProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/oomprobe/genesis.eus" > "$OUT/oomprobe/package.log"
(cd "$OUT/oomprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
EURASIA_JIT=1 node web/run-node.mjs "$WASM" "$OUT/oomprobe/base.eus" > "$OUT/oomprobe/output.txt" 2>&1 || true
tail -2 "$OUT/oomprobe/output.txt"
grep -q "^eurasia: out of memory: [0-9]* words live after a full collection, of a limit of 134217728$" "$OUT/oomprobe/output.txt" \
  || { echo "the VM did not stop cleanly with its memory exhausted"; exit 1; }
if grep -q "panic" "$OUT/oomprobe/output.txt"; then echo "the VM panicked"; exit 1; fi

echo "== host objects released (EurasiaHostReleaseProbe)"
# At a clearing point after a full collection the VM tells the host which
# references no Alien holds (Host::released), and the loader lets go of their
# objects and reuses their slots: of 101010 host objects made, the 10 kept
# (and a few of the platform's) stay live, and the kept and the new ones,
# in freed slots, answer as they should. Without releases, all stay live.
mkdir -p "$OUT/releaseprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaHostReleaseProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/releaseprobe/genesis.eus" > "$OUT/releaseprobe/package.log"
(cd "$OUT/releaseprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
EURASIA_WEB_STATS=1 node web/run-node.mjs "$WASM" "$OUT/releaseprobe/base.eus" > "$OUT/releaseprobe/output.txt" 2>&1 || true
cat "$OUT/releaseprobe/output.txt"
printf 'kept objects answer 55\nnew objects answer 1500500\nkept objects answer 55\nkept objects answer 55\n' > "$OUT/releaseprobe/expected.txt"
grep -v '^eurasia:' "$OUT/releaseprobe/output.txt" | cmp - "$OUT/releaseprobe/expected.txt" \
  || { echo "host objects answered wrongly around releases"; exit 1; }
LIVE=$(sed -n 's/^eurasia: .*, \([0-9]*\) host references live$/\1/p' "$OUT/releaseprobe/output.txt")
[ -n "$LIVE" ] && [ "$LIVE" -lt 100 ] \
  || { echo "host references were not released (${LIVE:-?} live)"; exit 1; }

echo "== released expats let go (EurasiaExpatReleaseProbe)"
# vm releaseExpat: makes an expat a tombstone, so it no longer keeps its
# object alive (EURASIA_EXPAT_LIFETIME_DESIGN_2026-12-02.md, section 3): of
# two objects held weakly and by closures the host keeps, the one whose
# closure was released is collected, and the other stays, its closure still
# callable. Without the release, both stay.
mkdir -p "$OUT/expatprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaExpatReleaseProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/expatprobe/genesis.eus" > "$OUT/expatprobe/package.log"
(cd "$OUT/expatprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
node web/run-node.mjs "$WASM" "$OUT/expatprobe/base.eus" > "$OUT/expatprobe/output.txt" 2>&1 || true
cat "$OUT/expatprobe/output.txt"
printf 'kept by the host: true\nkept after release: false\nthe host calls the kept one: 3\n' \
  | cmp - "$OUT/expatprobe/output.txt" || { echo "a released expat did not let go"; exit 1; }

echo "== dropped expats let go (EurasiaExpatDropProbe)"
# An expat whose wrapper JavaScript collected is dropped at the next clearing
# point (Host::dropped_expats; EURASIA_EXPAT_LIFETIME_DESIGN_2026-12-02.md,
# section 4): of 1000 closures handed in turn to one JavaScript property, only
# the last one's object stays, and a second 1000 take the freed numbers. The
# control, without a JavaScript collection (nogc), keeps all of them.
mkdir -p "$OUT/dropprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaExpatDropProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/dropprobe/genesis.eus" > "$OUT/dropprobe/package.log"
(cd "$OUT/dropprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
for jit in 0 1; do
  EURASIA_JIT=$jit EURASIA_WEB_STATS=1 node --expose-gc web/run-node.mjs "$WASM" "$OUT/dropprobe/base.eus" > "$OUT/dropprobe/output.txt" 2> "$OUT/dropprobe/stats.txt" || true
  cat "$OUT/dropprobe/output.txt" "$OUT/dropprobe/stats.txt"
  printf 'objects kept: 1\nthe kept closure answers: 10\nthe kept closure answers: 10\n' \
    | cmp - "$OUT/dropprobe/output.txt" || { echo "dropped expats did not let go"; exit 1; }
  NUMBERS=$(sed -n 's/^eurasia: at exit, [0-9]* expats live of \([0-9]*\) numbers.*/\1/p' "$OUT/dropprobe/stats.txt")
  [ -n "$NUMBERS" ] && [ "$NUMBERS" -lt 1100 ] || { echo "dropped expat numbers were not given out again (${NUMBERS:-?})"; exit 1; }
done
node --expose-gc web/run-node.mjs "$WASM" "$OUT/dropprobe/base.eus" nogc > "$OUT/dropprobe/control.txt" 2>&1 || true
grep -q "^objects kept: 1000$" "$OUT/dropprobe/control.txt" || { cat "$OUT/dropprobe/control.txt"; echo "the control let go without a JavaScript collection"; exit 1; }

echo "== cycles through the host are collected (EurasiaExpatCycleProbe)"
# A full clearing point tells the host which references only expats it holds
# reach (Host::host_held; EURASIA_EXPAT_LIFETIME_DESIGN_2026-12-02.md, section
# 5), which it then holds weakly, kept alive by those expats' wrappers and held
# strongly again on entry: of 1000 objects each in a cycle with its own
# listener, only the one kept in a slot stays, and an object only a closure
# JavaScript holds survives being stored by that closure. Each control goes
# red: never weakly (off) keeps all 1000, and without the wrappers keeping
# (nokeep) or entry strengthening (nostrengthen) the stored Alien is dead.
mkdir -p "$OUT/cycleprobe"
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaExpatCycleProbe.ns" \
  "$P/Kernel.ns" "$P/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/cycleprobe/genesis.eus" > "$OUT/cycleprobe/package.log"
(cd "$OUT/cycleprobe" && "$EURASIA/target/release/eurasia" genesis.eus base.eus > /dev/null)
CYCLED='markers kept: 1
the kept object'"'"'s closure answers: 10
entering the held closure: entered
resurrected: kept
after a collection: kept'
for jit in 0 1; do
  EURASIA_JIT=$jit EURASIA_WEB_STATS=1 node --expose-gc web/run-node.mjs "$WASM" "$OUT/cycleprobe/base.eus" > "$OUT/cycleprobe/output.txt" 2> "$OUT/cycleprobe/stats.txt" || true
  cat "$OUT/cycleprobe/output.txt" "$OUT/cycleprobe/stats.txt"
  [ "$(cat "$OUT/cycleprobe/output.txt")" = "$CYCLED" ] || { echo "a cycle through the host was not collected"; exit 1; }
  REFS=$(sed -n 's/^eurasia: at exit, .*; host references: \([0-9]*\),.*/\1/p' "$OUT/cycleprobe/stats.txt")
  [ -n "$REFS" ] && [ "$REFS" -lt 10 ] || { echo "host references in cycles were not released (${REFS:-?})"; exit 1; }
done
EURASIA_HOST_HELD=off node --expose-gc web/run-node.mjs "$WASM" "$OUT/cycleprobe/base.eus" > "$OUT/cycleprobe/control.txt" 2>&1 || true
grep -q "^markers kept: 1000$" "$OUT/cycleprobe/control.txt" || { cat "$OUT/cycleprobe/control.txt"; echo "the control collected cycles without holding weakly"; exit 1; }
for mode in nokeep nostrengthen; do
  EURASIA_HOST_HELD=$mode node --expose-gc web/run-node.mjs "$WASM" "$OUT/cycleprobe/base.eus" > "$OUT/cycleprobe/control.txt" 2>&1 || true
  grep -q "^resurrected: kept$" "$OUT/cycleprobe/control.txt" && { cat "$OUT/cycleprobe/control.txt"; echo "the $mode control kept the stored object: the probe does not test it"; exit 1; }
  grep -q "AlienAt failed: dead" "$OUT/cycleprobe/control.txt" || { cat "$OUT/cycleprobe/control.txt"; echo "the $mode control failed otherwise"; exit 1; }
done

echo "== the JS FFI and callbacks: JSTesting and EurasiaHostTesting on wasm"
# psoup's native VM cannot run these (a failing JS primitive halts it), so
# they are not in the differential kernel tests: the kernel test runner is
# packaged with JSTesting and EurasiaHostTesting (callbacks), and every JS test must succeed on wasm except
# those docs/EXPECTED_DIFFERENCES.md lists under "JS tests on wasm".
JSMODULES="$P/Kernel.ns $P/Collections.ns $NEWSPEAK/platform/Eurasia/Actors.ns $NEWSPEAK/platform/Eurasia/Runtime.ns $EURASIA/kernel/tests/Minitest.ns $P/JSTesting.ns $NEWSPEAK/EurasiaHostTesting.ns"
mkdir -p "$OUT/js"
# shellcheck disable=SC2086
"$PACKAGER" --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaKernelTestRunner.ns" \
  $JSMODULES "$OUT/js/genesis.eus" > "$OUT/js/package.log"
(cd "$OUT/js" && "$EURASIA/target/release/eurasia" genesis.eus base.eus)
node web/run-node.mjs "$WASM" "$OUT/js/base.eus" > "$OUT/js/output.txt" || true
cat "$OUT/js/output.txt"
tail -1 "$OUT/js/output.txt" | grep -qx done || { echo "the JS tests did not finish on wasm"; exit 1; }
grep -E '^(JSTests|CallbackTests)>>' "$OUT/js/output.txt" | grep -v ' success$' | awk '{ print $1 }' | sort > "$OUT/js/failing.txt" || true
sed -n '/^## JS tests on wasm/,/^## /p' docs/EXPECTED_DIFFERENCES.md | grep -o '^- `[^`]*`' | tr -d '`-' | tr -d ' ' | sort > "$OUT/js/expected.txt" || true
[ "$(grep -cE '^(JSTests|CallbackTests)>>' "$OUT/js/output.txt")" -ge 16 ] || { echo "the JS tests did not run"; exit 1; }
if ! cmp -s "$OUT/js/failing.txt" "$OUT/js/expected.txt"; then
  echo "JS tests not succeeding, against those expected:"; diff "$OUT/js/failing.txt" "$OUT/js/expected.txt" || true; exit 1
fi

echo "== CounterApp: packaged with Hopscotch, genesis on the command line"
# Hopscotch needs a DOM, so CounterApp runs only in a browser: open
# index.html?snapshot=counter/base.eus from a server for target/web.
COUNTERMODULES="$P/Kernel.ns $P/Collections.ns $NEWSPEAK/platform/Eurasia/Actors.ns $NEWSPEAK/platform/Eurasia/Runtime.ns $NEWSPEAK/Ducts.ns $NEWSPEAK/GraphicsForHTML5.ns $NEWSPEAK/FontsForHTML5.ns $NEWSPEAK/TextModule.ns $NEWSPEAK/HopscotchForHTML5.ns $NEWSPEAK/VoiceController.ns $NEWSPEAK/AIAccess.ns $P/JSON.ns $NEWSPEAK/EmmanuelHTMLPresenters.ns $NEWSPEAK/AmpleforthEditor.ns $NEWSPEAK/platform/Eurasia/WebRuntime.ns $NEWSPEAK/CounterUI.ns"
mkdir -p "$OUT/counter"
# shellcheck disable=SC2086
"$PACKAGER" \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaCounterApp.ns" \
  $COUNTERMODULES "$OUT/counter/genesis.eus" > "$OUT/counter/package.log"
(cd "$OUT/counter" && "$EURASIA/target/release/eurasia" genesis.eus base.eus)
ls -l "$OUT/counter/base.eus"
cp "$NEWSPEAK"/*.png "$OUT/"

cp web/index.html web/eurasia.mjs "$WASM" target/genesis/base.eus "$OUT/"
# The page helpers (safeDownloadBlob): web/custom-post.js.
cp "$EURASIA/web/custom-post.js" "$OUT/"
echo "Web host: wasm32 output matches native. For a browser, serve $OUT and open index.html (?snapshot=counter/base.eus for CounterApp)."
