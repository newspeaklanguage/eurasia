# Building Eurasia and the Newspeak applications on it

What it takes to build the VM, the applications of the build list (the IDE,
the document viewer, the command-line tools) and the site runtime, on a
machine that has none of it yet. Nothing here depends on a particular
machine: every input is a file tracked in one of the three repositories below,
or a tool installed as described.

## Checkouts

Two git checkouts, side by side:

```
eurasia/          https://github.com/newspeaklanguage/eurasia
newspeak/         https://github.com/newspeaklanguage/newspeak
```

Elsewhere, set `NEWSPEAK` to its directory; every script reads it. The
primordialsoup checkout is no longer needed: psoup was retired on 2026-12-12
(`newspeak/PSOUP_RETIREMENT_PLAN_2026-12-11.md`). For the Croquet pages,
`scripts/ide.sh` also reads the Croquet fork's build
(`croquet/packages/croquet/pub/croquet.min.js` beside these, or `CROQUET`).

## Tools

- **Rust**, through [rustup](https://rustup.rs). The toolchain (version, the
  `wasm32-unknown-unknown` target, clippy, rustfmt) is pinned in
  `rust-toolchain.toml`; rustup installs it the first time `cargo` runs here.
- **Node 22** or later: the build runs on the wasm32 VM under Node
  (`web/run-node.mjs`).
- **python3**: the scripts that generate entries and natives tables.
- **git**: the build stamps each image with the checkouts' commits.

### Stage 0

The build's own tool image (EurasiaBuild, which compiles and packages the
applications on Eurasia) is made by `scripts/tool-image.py` with the packager
that `stage0/` holds, a Eurasia image checked into git
(`newspeak/EURASIA_BUILD_AND_DEPLOY_DESIGN_2026-11-21.md`, section 3.3;
`stage0/README.md`). There is no bootstrap from nothing: a new stage 0 is made
by the previous one.

## Building

| Command | Result |
|---|---|
| `scripts/check.sh` | The VM's checks: formatting, clippy, the tests, the wasm32 build. |
| `scripts/build.sh [NAME ...]` | The applications of `newspeak/EurasiaBuildList.ns` (or the named ones), each as `target/build/NAME/base.eus`, with its entry, module list (`NAME.modules.txt`) and image resources (`NAME.images.txt`). |
| `scripts/ide.sh` | The IDE and the viewer, staged for a browser in `target/web` (and in `newspeak/out/`, unless `EURASIA_NO_OUT=1`). |
| `scripts/site-runtime.sh [--with-ide] OUTDIR` | The site runtime: what a site of Newspeak documents serves besides its documents; with `--with-ide`, the IDE as well (`ide/base.eus`, `eurasia-ide.html`, `app.html`). |

The build is deterministic: the same checkouts give the same images, but for
the build stamp (BuildInfo). `eurasia --methods IMAGE` and
`eurasia --census IMAGE` compare two images while ignoring it
(`docs/COMMAND_LINE.md`).

## The site runtime

`scripts/site-runtime.sh OUTDIR` builds the document viewer and writes

| File | What |
|---|---|
| `eurasia.mjs`, `eurasia_web.wasm` | the loader and the VM |
| `images.mjs` | saved images: Save Image keeps the running image in the browser, offered at the next load |
| `viewer/base.eus` | the document viewer (AmpleforthViewer) |
| `eurasia-viewer.html` | its page: `eurasia-viewer.html?docName=<document>` shows `<document>.zip` from the same server |
| `deploy-boot.js` | the boot of every document page, and of `eurasia-viewer.html`, from newspeak |
| `custom-post.js` | page helpers (`safeDownloadBlob`), `web/custom-post.js` (once primordialsoup's) |
| `CodeMirror/`, `jszip.min.js`, `vendor/` | the libraries, from `web/libs` (versions and licences in its README) |
| `*.png` | the images the viewer loads, from the newspeak checkout |

Each image the viewer loads (its `viewer.images.txt`) must be tracked in the
newspeak checkout as `<name>.png`; the script stops and names any that is not.
Nothing comes from `newspeak/out/`, which git ignores.

To try it, put a document's zip beside the runtime and serve the directory:

```sh
scripts/site-runtime.sh /tmp/site
cp Room101.zip /tmp/site/                  # any document's zip, e.g. from the blog's repository
python3 -m http.server -d /tmp/site 8000
# open http://localhost:8000/eurasia-viewer.html?docName=Room101
```
