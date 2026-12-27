// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.

// Runs a snapshot on Eurasia's wasm32 build under Node, through the same
// loader the browser uses (eurasia.mjs). Lines the program prints go to
// stdout; the exit status is the program's (0 when the entry returns, 70 when
// the VM fails). With EURASIA_WEB_STATS set, it reports on stderr how many
// times the run waited for a timer and how many host references were live
// when it first returned, and at exit how many expats and host references
// were live (and how many of those were held weakly). With EURASIA_RECORD
// set to a path, it records the session (with a checkpoint after every
// EURASIA_RECORD_EVERY allocations, default none; keeping the last
// EURASIA_RECORD_KEEP of them, default all) and writes the log there when
// Node exits.
// Usage: node run-node.mjs <eurasia_web.wasm> <snapshot> [argument...].

import { readFileSync, writeFileSync } from 'node:fs';
import { run } from './eurasia.mjs';

const [wasmPath, snapshotPath] = process.argv.slice(2);
if (!wasmPath || !snapshotPath) {
  console.error('usage: node run-node.mjs <eurasia_web.wasm> <snapshot>');
  process.exit(2);
}
const logPath = process.env.EURASIA_RECORD;
let controls = null;
// At exit, when nothing more can run: callbacks may continue the session
// after the run first returns.
if (logPath) process.on('exit', () => { if (controls) writeFileSync(logPath, controls.log()); });
// With EURASIA_WEB_STATS, the expats at exit: how many still name an object,
// of the numbers ever given out (expat lifetime design, section 4).
if (process.env.EURASIA_WEB_STATS) {
  process.on('exit', () => {
    const s = controls?.stats();
    if (s) console.error(`eurasia: at exit, ${s.expats} expats live of ${s.expatNumbers} numbers; host references: ${s.references}, ${s.weakReferences} held weakly`);
  });
}
try {
  const result = await run(readFileSync(wasmPath), readFileSync(snapshotPath), {
    record: logPath ? Number(process.env.EURASIA_RECORD_EVERY ?? 0) : undefined,
    keep: Number(process.env.EURASIA_RECORD_KEEP ?? 0),
    // With EURASIA_JIT=n, methods are compiled at their nth activation.
    jit: Number(process.env.EURASIA_JIT ?? 0),
    // With EURASIA_JIT_NAMES=1, compiled methods are named in profiles.
    names: Boolean(process.env.EURASIA_JIT_NAMES),
    // The program's files: this machine's.
    files: { read: (path) => readFileSync(path), write: (path, bytes) => writeFileSync(path, bytes) },
    // With EURASIA_GC_STRESS=n, a collection after every n allocations.
    gcStress: Number(process.env.EURASIA_GC_STRESS ?? 0),
    // With EURASIA_HOST_HELD=off, nokeep or nostrengthen, references only
    // expats reach are never held weakly, or without one of the safeguards
    // (the controls of EurasiaExpatCycleProbe).
    hostHeld: process.env.EURASIA_HOST_HELD ?? 'on',
    // The command line, not a page.
    system: 'Unix',
    // Arguments after the snapshot are the program's.
    args: process.argv.slice(4),
    onStart: (c) => { controls = c; },
  });

  if (process.env.EURASIA_WEB_STATS) console.error(`eurasia: ${result.resumes} timer waits, ${result.compiled} methods compiled, ${result.references} host references live`);
  process.exitCode = result.status === 'exited' ? result.code : 0;
} catch (e) {
  console.error(`eurasia: ${e.message}`);
  process.exitCode = 70;
}
