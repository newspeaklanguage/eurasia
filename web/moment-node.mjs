// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.
//
// Time travel on wasm, under Node (scripts/replay-tests.sh):
//
//   node web/moment-node.mjs WASM LOG --events
//   node web/moment-node.mjs WASM LOG POSITION OUT [CHECKPOINT]
//
// lists the log's moments as `eurasia --events` does, or writes the moment
// at POSITION (replayed from CHECKPOINT, by default the last one before it)
// to OUT, through replay.mjs, as a page does. A moment that cannot be had
// (a divergence, a position that is no moment) is reported, with status 1.

import { readFileSync, writeFileSync } from 'node:fs';
import { replayer } from './replay.mjs';

const [wasmPath, logPath, position, out, from] = process.argv.slice(2);
try {
  const r = await replayer(readFileSync(wasmPath), readFileSync(logPath));
  if (position === '--events') {
    for (const m of r.index) {
      const what = m.kind === 'end' ? 'end' : `${m.kind} ${m.number}`;
      console.log(m.label === '' ? `${m.position}\t${what}` : `${m.position}\t${what}\t${m.label}`);
    }
  } else {
    writeFileSync(out, r.moment(Number(position), from === undefined ? -1 : Number(from)));
  }
} catch (e) {
  console.error(`eurasia: ${e.message}`);
  process.exit(1);
}
