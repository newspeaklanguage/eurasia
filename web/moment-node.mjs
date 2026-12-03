// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.
//
// Time travel on wasm, under Node (scripts/replay-tests.sh):
//
//   node web/moment-node.mjs WASM LOG --events
//   node web/moment-node.mjs WASM LOG POSITION OUT [CHECKPOINT]
//   node web/moment-node.mjs WASM LOG --stop SELECTOR HIT OUT
//
// lists the log's moments as `eurasia --events` does, or writes the moment
// at POSITION (replayed from CHECKPOINT, by default the last one before it)
// to OUT, or the moment at the HITth send of SELECTOR (time travel, tier
// 2), through replay.mjs, as a page does. A moment that cannot be had (a
// divergence, a position that is no moment) is reported, with status 1; a
// stop the log ends before, with status 3.

import { readFileSync, writeFileSync } from 'node:fs';
import { replayer } from './replay.mjs';

const [wasmPath, logPath, position, out, from] = process.argv.slice(2);
try {
  const r = await replayer(readFileSync(wasmPath), readFileSync(logPath));
  if (position === '--stop') {
    const [selector, hit, file] = process.argv.slice(5);
    const s = r.stop({ selector, hit: Number(hit) });
    if (!s.image) {
      console.error(`eurasia: ${s.why}`);
      process.exit(3);
    }
    console.error(`eurasia: stopped at hit ${s.hit} of ${selector}, allocation ${s.allocation}, log position ${s.position}`);
    writeFileSync(file, s.image);
  } else if (position === '--events') {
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
