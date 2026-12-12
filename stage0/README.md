# Stage 0

Eurasia builds itself. This directory pins the pair that starts every build
(EURASIA_BUILD_AND_DEPLOY_DESIGN_2026-11-21.md, section 3.3; decided by Gilad
2026-11-21, kept in git 2026-12-11):

| File | What it is |
|---|---|
| `eurasia_web.wasm` | Eurasia's VM, the wasm32 build |
| `eurasia.mjs`, `run-node.mjs` | the loader and the Node runner that run it |
| `packager.eus` | an image of the packager, `newspeak/platform/Eurasia/EurasiaPackager.ns`, with the compiler (`scripts/tool-image.py`'s platform) |

Nothing here is built by a script you run every day, and nothing in a build
writes here. `scripts/tool-image.py` (and `scripts/packager.sh`, and every
script that packages) runs the packager **as it is now**: stage 0's packager
packages the current `EurasiaPackager.ns`, genesis runs on stage 0's VM, and
the result is cached in `target/packager/` until one of its sources changes.
That packager runs on stage 0's VM and writes genesis images for the current
one, so a change of the image or kernel format is built by the previous VM.

When stage 0 can no longer build the current packager (the kernel uses a
native the pinned VM lacks, say), or to move it forward, run
`scripts/refresh-stage0.sh`: it builds the current VM and packager with the old
stage 0, checks that the new pair rebuilds its own packager byte for byte, and
only then replaces these files. Commit them, and update the table below.

There is no way to a stage 0 from nothing any more: psoup, which made the
first one, is retired (newspeak's PSOUP_RETIREMENT_PLAN_2026-12-11.md; Gilad
accepted this 2026-12-11). Git history keeps every earlier stage 0.

## This stage 0

Made 2026-12-12 from eurasia 1b6d6d3 (VM sources as of 7d7bd8d) and newspeak
eae6114e, the last time with psoup. psoup's `EurasiaPackager.vfuel` packaged
the packager, and genesis ran on this VM; run on this VM over its own sources,
that packager wrote a genesis image byte-identical to psoup's. Then
`scripts/refresh-stage0.sh` replaced it once (its generated entry's comment no
longer says psoup), and the result rebuilds itself byte for byte.

| File | SHA-256 |
|---|---|
| `eurasia_web.wasm` | `fea00d24ba8a646f0aafc67e63234708c0878220c355d48b4fbe903046a2cc82` |
| `eurasia.mjs` | `994d4d2102d7b6376bf7d5c69391b0bb643bc06fcaee1e03538353293492e3cc` |
| `run-node.mjs` | `ba914d01bbdac815466e4fc32b75f8f42ea43e35b362e09e9f3fead3d9590c75` |
| `packager.eus` | `ae5a34dc9f9e88f52081abee656571349127193d84658218a4e5316ad5fb9961` |
