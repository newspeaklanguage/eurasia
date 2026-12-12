#!/bin/sh
# Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
# code is governed by a BSD-style license that can be found in the LICENSE file.
# Runs the packager (newspeak/platform/Eurasia/EurasiaPackager.ns, as it is now)
# with the arguments given, on Eurasia: what `primordialsoup EurasiaPackager.vfuel
# ARGS` did before psoup was retired. The packager's image is built from the
# current sources by stage 0 and cached (scripts/tool-image.py; stage0/README.md).
#
#   scripts/packager.sh [--entry-in-kernel] KERNEL.ns NATIVES.tsv APP.ns [MODULE.ns ...] OUT.eus
exec python3 "$(dirname "$0")/tool-image.py" --packager "$@"
