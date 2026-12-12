#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# M7 (newspeak/EURASIA_M7_SNAPSHOTS_REPLAY_DESIGN_2026-11-18.md): checkpoints,
# restore and replay.
# 1. The kernel tests, recorded on the command line with checkpoints, replay
#    to the same outputs from the start and from a checkpoint taken in the
#    middle of a turn; recording does not change the outcomes; a log with one
#    printed line altered diverges there (the negative control); a log that
#    keeps only its last two checkpoints is smaller and replays from each.
# 2. The debugger probe, whose broken thread is a chain of detached
#    activations kept across turns: its log replays from every checkpoint,
#    and each checkpoint, run on its own, prints the rest of the output.
# 3. Sessions recorded on wasm (the kernel tests, waiting for timers, and
#    the JS tests, with callbacks) replay on the command line.
# 4. A checkpoint restored into a new host (EurasiaRestoreProbe, on wasm): an
#    Alien in a lazy slot is looked up again, one in an ordinary slot is
#    dead, and the restore handler runs, in a new incarnation whose lineage
#    is the first.
# 5. A saved image (EurasiaSaveImageProbe, on the command line): the program
#    saves its image, its promise is fulfilled with #saved and a second save
#    under way is refused; the image, run on its own, continues from the save
#    and the same promise is fulfilled with #restored instead. The clock
#    goes on across that restore (EurasiaClockProbe): the new process's
#    clock starts near 0, but the program's does not go back past what it
#    read before the save.
# 6. Moments (newspeak/EURASIA_TIME_TRAVEL_DESIGN_2026-11-30.md, tier 1): the
#    kernel tests recorded on wasm, replayed to a top-level event in the
#    middle (a timer's resume) and gone live there, print exactly what the
#    recording printed; so does the moment saved and run on its own, whose
#    clock goes on from the moment's (before snapshot format 10 its pending
#    timers came due in the recording's time, and it printed differently);
#    a log altered before the moment diverges and does not go live (the
#    negative control); a position that is no top-level event's, or the
#    start's, is refused. On wasm (web/replay.mjs, as the browser's
#    timeline does): the same index, a byte-identical moment, which run on
#    its own under Node prints the rest of the recording; the altered log
#    and a bad position are refused there too.
# 7. Stops inside a turn (tier 2, section 7), on EurasiaStopProbe recorded:
#    stopped at the third send of visit: and gone live, its handler of last
#    resort (standing in for the IDE's debugger) gets the stopped thread,
#    visit: with 3, and done is never printed; reverse-continue from the
#    fourth send stops at the third; a stop at an allocation count stops
#    there; a hit beyond the log and a send before none are refused, and so
#    is a log altered before the stop (the negative control). Inside an
#    idle callback (EurasiaCallbackSafepointProbe recorded on wasm): the
#    moment, continued on its own, finishes the callback with the probe's
#    result; going live stopped there is refused, the program having no
#    restore handler. On wasm (as the browser's timeline stops): the same
#    moment at hit 3, byte for byte, and a hit beyond the log refused.
# Needs the images of scripts/kernel-tests.sh, scripts/reflection-tests.sh and
# scripts/web-tests.sh. Outputs go to target/replay/.
set -eu
cd "$(dirname "$0")/.."
EURASIA=$(pwd)
NEWSPEAK=${NEWSPEAK:-$EURASIA/../newspeak}
PRIMORDIALSOUP=${PRIMORDIALSOUP:-$EURASIA/../primordialsoup}
P=$NEWSPEAK  # the library sources (formerly primordialsoup/newspeak; PSOUP_RETIREMENT_PLAN_2026-12-11.md step 1)
OUT=$EURASIA/target/replay
mkdir -p "$OUT"
for image in target/kerneltests/base.eus target/reflection/debugger/base.eus target/web/js/base.eus target/web/cbprobe/base.eus target/web/dropprobe/base.eus target/web/cycleprobe/base.eus; do
  [ -f "$image" ] || { echo "$image is missing: run kernel-tests.sh, reflection-tests.sh and web-tests.sh first"; exit 1; }
done
cargo build -q --release -p eurasia-native
cargo build -q --release -p eurasia-web --target wasm32-unknown-unknown
E=$EURASIA/target/release/eurasia
WASM=$EURASIA/target/wasm32-unknown-unknown/release/eurasia_web.wasm
checkpoints() { "$E" --replay "$1" 999999 2>&1 | sed -n 's/.*has \([0-9]*\) checkpoints.*/\1/p'; }
replays() { "$E" --replay "$@" > "$OUT/replayed.txt" 2> "$OUT/replay.err" && grep -q "the replay matched the log" "$OUT/replay.err"; }

echo "== the kernel tests, recorded and replayed on the command line"
"$E" target/kerneltests/base.eus > "$OUT/kernel-plain.txt" 2>&1 || true
"$E" --record "$OUT/kernel.log" --checkpoint-every 500000 target/kerneltests/base.eus > "$OUT/kernel-recorded.txt" 2>&1 || true
# Outcomes only: how often a repeating timer fires depends on the clock.
grep '>>' "$OUT/kernel-plain.txt" | sort > "$OUT/kernel-plain-outcomes.txt"
grep '>>' "$OUT/kernel-recorded.txt" | sort > "$OUT/kernel-recorded-outcomes.txt"
cmp "$OUT/kernel-plain-outcomes.txt" "$OUT/kernel-recorded-outcomes.txt" || { echo "recording changed the outcomes"; exit 1; }
n=$(checkpoints "$OUT/kernel.log")
[ "$n" -ge 3 ] || { echo "too few checkpoints ($n)"; exit 1; }
replays "$OUT/kernel.log" || { cat "$OUT/replay.err"; exit 1; }
cmp "$OUT/kernel-recorded.txt" "$OUT/replayed.txt" || { echo "the replay printed differently"; exit 1; }
replays "$OUT/kernel.log" $((n / 2)) || { cat "$OUT/replay.err"; exit 1; }
echo "replayed from the start and from checkpoint $((n / 2)) of $((n - 1))"
perl -0pe 's/SimulationTests>>testSimulationValue3 success/SimulationTests>>testSimulationValue3 sUccess/' "$OUT/kernel.log" > "$OUT/tampered.log"
if "$E" --replay "$OUT/tampered.log" $((n - 1)) > /dev/null 2> "$OUT/tampered.err"; then
  echo "the tampered log replayed without diverging"; exit 1
fi
grep -q 'recorded: Print("SimulationTests>>testSimulationValue3 sUccess")' "$OUT/tampered.err" \
  || { cat "$OUT/tampered.err"; echo "the tampered log diverged elsewhere"; exit 1; }
echo "the tampered log diverges at the altered line"
"$E" --record "$OUT/kernel-kept.log" --checkpoint-every 500000 --keep-checkpoints 2 target/kerneltests/base.eus > "$OUT/kernel-kept.txt" 2>&1 || true
"$E" --replay "$OUT/kernel-kept.log" 0 > /dev/null 2> "$OUT/kept.err" && { echo "a trimmed log still has its starting image"; exit 1; }
first=$(sed -n 's/.*checkpoints, \([0-9]*\) to .*/\1/p' "$OUT/kept.err")
[ -n "$first" ] && [ "$first" -ge 1 ] && [ "$(checkpoints "$OUT/kernel-kept.log")" = 2 ] \
  || { cat "$OUT/kept.err"; echo "the log did not keep just its last two checkpoints"; exit 1; }
[ "$(wc -c < "$OUT/kernel-kept.log")" -lt "$(wc -c < "$OUT/kernel.log")" ] || { echo "the trimmed log is not smaller"; exit 1; }
for k in "$first" $((first + 1)); do
  replays "$OUT/kernel-kept.log" $k || { echo "trimmed, checkpoint $k:"; cat "$OUT/replay.err"; exit 1; }
  lines=$(wc -l < "$OUT/replayed.txt")
  tail -n "$lines" "$OUT/kernel-kept.txt" | cmp - "$OUT/replayed.txt" \
    || { echo "trimmed, checkpoint $k does not replay the rest of the output"; exit 1; }
done
echo "a log keeping its last two checkpoints ($first and $((first + 1))) replays from each"

echo "== the debugger probe: detached activations in checkpoints"
"$E" --record "$OUT/debugger.log" --checkpoint-every 5 target/reflection/debugger/base.eus > "$OUT/debugger.txt"
cmp "$OUT/debugger.txt" target/reflection/debugger/output.txt || { echo "recording changed the output"; exit 1; }
n=$(checkpoints "$OUT/debugger.log")
[ "$n" -ge 10 ] || { echo "too few checkpoints ($n)"; exit 1; }
k=0
while [ $k -lt "$n" ]; do
  replays "$OUT/debugger.log" $k || { echo "checkpoint $k:"; cat "$OUT/replay.err"; exit 1; }
  if [ $k -gt 0 ]; then
    "$E" --checkpoint "$OUT/debugger.log" $k "$OUT/checkpoint.eus"
    "$E" "$OUT/checkpoint.eus" > "$OUT/restored.txt"
    lines=$(wc -l < "$OUT/restored.txt")
    tail -n "$lines" "$OUT/debugger.txt" | cmp - "$OUT/restored.txt" \
      || { echo "checkpoint $k, restored, does not print the rest of the output"; exit 1; }
  fi
  k=$((k + 1))
done
echo "replayed from each of $n checkpoints; each restored on its own finishes the run"

echo "== sessions recorded on wasm, replayed on the command line"
EURASIA_RECORD="$OUT/kernel-wasm.log" EURASIA_RECORD_EVERY=500000 \
  node web/run-node.mjs "$WASM" target/kerneltests/base.eus > "$OUT/kernel-wasm.txt" 2>&1 || true
tail -1 "$OUT/kernel-wasm.txt" | grep -qx done || { echo "the kernel tests did not finish on wasm"; exit 1; }
replays "$OUT/kernel-wasm.log" || { cat "$OUT/replay.err"; exit 1; }
n=$(checkpoints "$OUT/kernel-wasm.log")
replays "$OUT/kernel-wasm.log" $((n - 1)) || { cat "$OUT/replay.err"; exit 1; }
grep "replayed" "$OUT/replay.err"
EURASIA_RECORD="$OUT/js.log" node web/run-node.mjs "$WASM" target/web/js/base.eus > "$OUT/js.txt" 2>&1 || true
replays "$OUT/js.log" || { cat "$OUT/replay.err"; exit 1; }
cmp "$OUT/js.txt" "$OUT/replayed.txt" || { echo "the JS tests replay printed differently"; exit 1; }
EURASIA_RECORD="$OUT/drop.log" EURASIA_RECORD_EVERY=1000 node --expose-gc web/run-node.mjs "$WASM" target/web/dropprobe/base.eus > "$OUT/drop.txt" 2>&1 || true
grep -q "^objects kept: 1$" "$OUT/drop.txt" || { cat "$OUT/drop.txt"; echo "the drop probe did not drop while recording"; exit 1; }
replays "$OUT/drop.log" || { cat "$OUT/replay.err"; exit 1; }
cmp "$OUT/drop.txt" "$OUT/replayed.txt" || { echo "the drop probe replay printed differently"; exit 1; }
n=$(checkpoints "$OUT/drop.log")
[ "${n:-0}" -gt 2 ] || { echo "the drop probe recording has too few checkpoints (${n:-0})"; exit 1; }
for c in $(seq 0 $((n - 1))); do
  replays "$OUT/drop.log" "$c" || { cat "$OUT/replay.err"; echo "the drop probe did not replay from checkpoint $c"; exit 1; }
done
EURASIA_RECORD="$OUT/cycle.log" EURASIA_RECORD_EVERY=1000 node --expose-gc web/run-node.mjs "$WASM" target/web/cycleprobe/base.eus > "$OUT/cycle.txt" 2>&1 || true
grep -q "^markers kept: 1$" "$OUT/cycle.txt" || { cat "$OUT/cycle.txt"; echo "the cycle probe did not collect while recording"; exit 1; }
replays "$OUT/cycle.log" || { cat "$OUT/replay.err"; exit 1; }
cmp "$OUT/cycle.txt" "$OUT/replayed.txt" || { echo "the cycle probe replay printed differently"; exit 1; }
m=$(checkpoints "$OUT/cycle.log")
for c in $(seq 0 $((m - 1))); do
  replays "$OUT/cycle.log" "$c" || { cat "$OUT/replay.err"; echo "the cycle probe did not replay from checkpoint $c"; exit 1; }
done
echo "the kernel tests (with checkpoints), the JS tests, the expat drops (from the start and from each of $n checkpoints) and the cycles through the host (from each of $m) replay"

echo "== a checkpoint restored into a new host"
mkdir -p "$OUT/restore"
"$PRIMORDIALSOUP/out/ReleaseX64/primordialsoup" target/kerneltests/EurasiaPackager.vfuel --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaRestoreProbe.ns" \
  "$P/Kernel.ns" "$P/platform/PrimordialSoup/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/restore/genesis.eus" > "$OUT/restore/package.log"
(cd "$OUT/restore" && "$E" genesis.eus base.eus)
EURASIA_RECORD="$OUT/restore/session.log" node web/run-node.mjs "$WASM" "$OUT/restore/base.eus" > "$OUT/restore/recorded.txt"
expected=$(printf '%s\n' 'incarnation of 16 bytes, no lineage' 'before lazy 2 ordinary 4' 'after lazy 2 ordinary 4')
[ "$(cat "$OUT/restore/recorded.txt")" = "$expected" ] || { cat "$OUT/restore/recorded.txt"; echo "unexpected output before the restore"; exit 1; }
"$E" --checkpoint "$OUT/restore/session.log" 1 "$OUT/restore/checkpoint.eus"
node web/run-node.mjs "$WASM" "$OUT/restore/checkpoint.eus" > "$OUT/restore/restored.txt"
expected=$(printf '%s\n' 'after lazy 2 ordinary failed' 'restored lazy 2 ordinary failed' 'restored: a new incarnation, whose lineage is the first')
[ "$(cat "$OUT/restore/restored.txt")" = "$expected" ] || { cat "$OUT/restore/restored.txt"; echo "unexpected output after the restore"; exit 1; }
cat "$OUT/restore/restored.txt"

echo "== a saved image"
rm -rf "$OUT/save"
mkdir -p "$OUT/save"
"$PRIMORDIALSOUP/out/ReleaseX64/primordialsoup" target/kerneltests/EurasiaPackager.vfuel --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaSaveImageProbe.ns" \
  "$P/Kernel.ns" "$P/platform/PrimordialSoup/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/save/genesis.eus" > "$OUT/save/package.log"
(cd "$OUT/save" && "$E" genesis.eus base.eus && "$E" base.eus > saving.txt && [ -f saved.eus ] && "$E" saved.eus > restored.txt) \
  || { echo "the saved image was not saved, or does not run"; exit 1; }
expected=$(printf '%s\n' 'asked for the image to be saved' 'a second save: refused' "saveImage: answered 'saved'")
[ "$(cat "$OUT/save/saving.txt")" = "$expected" ] || { cat "$OUT/save/saving.txt"; echo "unexpected output while saving"; exit 1; }
expected=$(printf '%s\n' 'asked for the image to be saved' 'a second save: refused' 'restored: the restore action ran' "saveImage: answered 'restored'")
[ "$(cat "$OUT/save/restored.txt")" = "$expected" ] || { cat "$OUT/save/restored.txt"; echo "unexpected output from the saved image"; exit 1; }
cat "$OUT/save/restored.txt"
rm -rf "$OUT/clock"
mkdir -p "$OUT/clock"
"$PRIMORDIALSOUP/out/ReleaseX64/primordialsoup" target/kerneltests/EurasiaPackager.vfuel --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaClockProbe.ns" \
  "$P/Kernel.ns" "$P/platform/PrimordialSoup/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/clock/genesis.eus" > "$OUT/clock/package.log"
(cd "$OUT/clock" && "$E" genesis.eus base.eus && "$E" base.eus > saving.txt && [ -f clock.eus ] && "$E" clock.eus > restored.txt) \
  || { echo "the clock probe's image was not saved, or does not run"; exit 1; }
expected=$(printf '%s\n' "saveImage: answered 'saved'" 'the pending timer fired at its time')
[ "$(cat "$OUT/clock/saving.txt")" = "$expected" ] || { cat "$OUT/clock/saving.txt"; echo "unexpected output from the clock probe"; exit 1; }
expected=$(printf '%s\n' 'restored: the clock went on from the save' 'the pending timer fired at its time')
[ "$(cat "$OUT/clock/restored.txt")" = "$expected" ] || { cat "$OUT/clock/restored.txt"; echo "the clock did not go on across the restore"; exit 1; }
cat "$OUT/clock/restored.txt"
echo "== moments: replay to a top-level event, then go live"
L=$OUT/kernel-wasm.log
"$E" --events "$L" > "$OUT/events.txt"
resumes=$(awk -F'\t' '$3 == "resume"' "$OUT/events.txt" | wc -l)
[ "$resumes" -ge 10 ] || { cat "$OUT/events.txt"; echo "too few resumes to stop among ($resumes)"; exit 1; }
to=$(awk -F'\t' '$3 == "resume" { n++; if (n == '$((resumes / 2))') print $1 }' "$OUT/events.txt")
"$E" --replay "$L" --to "$to" --live > "$OUT/live.txt" 2> "$OUT/live.err" \
  || { cat "$OUT/live.err"; echo "going live at $to failed"; exit 1; }
grep -q "going live at log position $to" "$OUT/live.err" || { cat "$OUT/live.err"; echo "did not go live"; exit 1; }
tail -n "$(wc -l < "$OUT/live.txt")" "$OUT/kernel-wasm.txt" | cmp - "$OUT/live.txt" \
  || { echo "live from $to printed differently from the recording"; exit 1; }
"$E" --replay "$L" --to "$to" --save "$OUT/moment.eus" > "$OUT/moment-upto.txt" 2> "$OUT/moment.err" \
  || { cat "$OUT/moment.err"; exit 1; }
"$E" "$OUT/moment.eus" > "$OUT/moment-run.txt" 2>&1 || true
cat "$OUT/moment-upto.txt" "$OUT/moment-run.txt" | cmp - "$OUT/live.txt" \
  || { echo "the saved moment, run on its own, printed differently from going live"; exit 1; }
perl -0pe 's/TimerTests>>testCoTimers success/TimerTests>>testCoTimers sUccess/' "$L" > "$OUT/moment-tampered.log"
if "$E" --replay "$OUT/moment-tampered.log" 0 --to "$to" --live > "$OUT/tampered-live.txt" 2> "$OUT/tampered-live.err"; then
  echo "a log altered before the moment went live"; exit 1
fi
grep -q 'recorded: Print("TimerTests>>testCoTimers sUccess")' "$OUT/tampered-live.err" \
  && ! grep -q "going live" "$OUT/tampered-live.err" \
  || { cat "$OUT/tampered-live.err"; echo "the altered log did not diverge at the altered line, or went live"; exit 1; }
start=$(awk -F'\t' '$3 ~ /^start/ { print $1; exit }' "$OUT/events.txt")
for bad in $((to + 1)) "$start"; do
  if "$E" --replay "$L" --to "$bad" --live > /dev/null 2>&1; then echo "a stop at $bad was accepted"; exit 1; fi
done
echo "live from position $to (of $(tail -1 "$OUT/events.txt" | cut -f1)) prints what the recording printed; an altered log diverges first"
node web/moment-node.mjs "$WASM" "$L" --events | cmp - "$OUT/events.txt" || { echo "the wasm index differs"; exit 1; }
node web/moment-node.mjs "$WASM" "$L" "$to" "$OUT/moment-wasm.eus" || { echo "no moment on wasm"; exit 1; }
cmp "$OUT/moment-wasm.eus" "$OUT/moment.eus" || { echo "the wasm moment differs from the native one"; exit 1; }
node web/run-node.mjs "$WASM" "$OUT/moment-wasm.eus" > "$OUT/moment-wasm-run.txt" 2>&1 || true
[ "$(wc -l < "$OUT/moment-wasm-run.txt")" -gt 10 ] && tail -1 "$OUT/moment-wasm-run.txt" | grep -qx done \
  || { tail -5 "$OUT/moment-wasm-run.txt"; echo "the wasm moment did not run to its end"; exit 1; }
tail -n "$(wc -l < "$OUT/moment-wasm-run.txt")" "$OUT/kernel-wasm.txt" | cmp - "$OUT/moment-wasm-run.txt" \
  || { echo "the wasm moment, run on wasm, printed differently from the recording"; exit 1; }
if node web/moment-node.mjs "$WASM" "$OUT/moment-tampered.log" "$to" "$OUT/moment-tampered.eus" 0 2> "$OUT/tampered-wasm.err"; then
  echo "an altered log gave a moment on wasm"; exit 1
fi
grep -q 'recorded: Print("TimerTests>>testCoTimers sUccess")' "$OUT/tampered-wasm.err" \
  || { cat "$OUT/tampered-wasm.err"; echo "the altered log did not diverge at the altered line on wasm"; exit 1; }
if node web/moment-node.mjs "$WASM" "$L" $((to + 1)) "$OUT/bad.eus" 2> /dev/null; then echo "a bad position gave a moment on wasm"; exit 1; fi
echo "on wasm: the same index and moment, which runs on to the recording's end; an altered log is refused"

echo "== stops inside a turn"
rm -rf "$OUT/stop"
mkdir -p "$OUT/stop"
"$PRIMORDIALSOUP/out/ReleaseX64/primordialsoup" target/kerneltests/EurasiaPackager.vfuel --entry-in-kernel \
  "$NEWSPEAK/platform/Eurasia/InternalKernel.ns" kernel/natives.tsv "$NEWSPEAK/EurasiaStopProbe.ns" \
  "$P/Kernel.ns" "$P/platform/PrimordialSoup/Collections.ns" "$NEWSPEAK/platform/Eurasia/Actors.ns" "$NEWSPEAK/platform/Eurasia/Runtime.ns" \
  "$OUT/stop/genesis.eus" > "$OUT/stop/package.log"
S=$OUT/stop
(cd "$S" && "$E" genesis.eus base.eus && "$E" --record stop.log base.eus > recorded.txt) || { echo "the stop probe did not record"; exit 1; }
[ "$(cat "$S/recorded.txt")" = "$(printf 'visited %s\n' 1 2 3 4 5; echo done)" ] || { cat "$S/recorded.txt"; echo "unexpected output from the stop probe"; exit 1; }
stopped=$(printf '%s\n' 'visited 1' 'visited 2' 'restored' 'debugger: Stopped at a moment of a recorded session, in visit: with 3')
"$E" --stop "$S/stop.log" --at-send visit: --hit 3 --live > "$S/hit3.txt" 2> "$S/hit3.err" || { cat "$S/hit3.err"; echo "the stop at hit 3 failed"; exit 1; }
[ "$(cat "$S/hit3.txt")" = "$stopped" ] || { cat "$S/hit3.txt"; echo "the stop at hit 3 did not hand visit: 3 to the debugger"; exit 1; }
a4=$("$E" --stop "$S/stop.log" --at-send visit: --hit 4 2>&1 > /dev/null | sed -n 's/.*hit 4 of visit:, allocation \([0-9]*\),.*/\1/p')
[ -n "$a4" ] || { echo "no allocation for hit 4"; exit 1; }
"$E" --stop "$S/stop.log" --at-send visit: --last-before "$a4" --live > "$S/back.txt" 2> "$S/back.err" || { cat "$S/back.err"; exit 1; }
[ "$(cat "$S/back.txt")" = "$stopped" ] && grep -q 'is hit 3' "$S/back.err" \
  || { cat "$S/back.txt" "$S/back.err"; echo "reverse-continue from hit 4 did not stop at hit 3"; exit 1; }
"$E" --stop "$S/stop.log" --at-allocation $((a4 - 1)) --live > "$S/alloc.txt" 2> "$S/alloc.err" || { cat "$S/alloc.err"; exit 1; }
grep -q "stopped at allocation $((a4 - 1))" "$S/alloc.err" && grep -q '^debugger: Stopped' "$S/alloc.txt" && ! grep -q 'visited 3' "$S/alloc.txt" \
  || { cat "$S/alloc.txt" "$S/alloc.err"; echo "the stop at an allocation count did not stop there"; exit 1; }
set +e
"$E" --stop "$S/stop.log" --at-send visit: --hit 9 > /dev/null 2>&1; [ $? = 3 ] || { echo "a hit beyond the log was not refused"; exit 1; }
"$E" --stop "$S/stop.log" --at-send visit: --last-before 1 > /dev/null 2>&1; [ $? = 3 ] || { echo "a send before none was not refused"; exit 1; }
perl -0pe 's/visited 2/visited Z/' "$S/stop.log" > "$S/tampered.log"
"$E" --stop "$S/tampered.log" --at-send visit: --hit 3 --live > "$S/tampered.txt" 2> "$S/tampered.err"; status=$?
set -e
[ $status = 1 ] && grep -q 'recorded: Print("visited Z")' "$S/tampered.err" && ! grep -q 'debugger' "$S/tampered.txt" \
  || { cat "$S/tampered.err"; echo "a log altered before the stop did not diverge there, or went live"; exit 1; }
EURASIA_RECORD="$S/cb.log" node web/run-node.mjs "$WASM" target/web/cbprobe/base.eus > "$S/cb.txt" 2>&1
"$E" --stop "$S/cb.log" --at-send step: --hit 1000 --save "$S/cb-moment.eus" 2> "$S/cb.err" > /dev/null || { cat "$S/cb.err"; exit 1; }
"$E" "$S/cb-moment.eus" > "$S/cb-moment.txt" 2>&1 || { cat "$S/cb-moment.txt"; echo "the moment in an idle callback did not continue"; exit 1; }
cmp "$S/cb.txt" "$S/cb-moment.txt" || { echo "the moment in an idle callback finished differently"; exit 1; }
if "$E" --stop "$S/cb.log" --at-send step: --hit 1000 --live > /dev/null 2> "$S/cb-live.err"; then
  echo "going live stopped without a restore handler was not refused"; exit 1
fi
grep -q 'no restore handler' "$S/cb-live.err" || { cat "$S/cb-live.err"; exit 1; }
"$E" --stop "$S/stop.log" --at-send visit: --hit 3 --save "$S/hit3.eus" 2> /dev/null > /dev/null
node web/moment-node.mjs "$WASM" "$S/stop.log" --stop visit: 3 "$S/hit3-wasm.eus" 2> "$S/hit3-wasm.err" || { cat "$S/hit3-wasm.err"; exit 1; }
cmp "$S/hit3.eus" "$S/hit3-wasm.eus" || { echo "the wasm stop differs from the native one"; exit 1; }
set +e; node web/moment-node.mjs "$WASM" "$S/stop.log" --stop visit: 9 "$S/hit9-wasm.eus" 2> /dev/null; status=$?; set -e
[ $status = 3 ] || { echo "a hit beyond the log was not refused on wasm"; exit 1; }
echo "stops: hit 3 goes to the debugger, reverse-continue from hit 4 stops there too, allocation stops; inside an idle callback the moment continues"

echo "Replay: logs replay to the same outputs, from the start and from checkpoints, across wasm and native; checkpoints restore into a new host; a saved image continues from its save; a replay stops at a moment and goes live."
