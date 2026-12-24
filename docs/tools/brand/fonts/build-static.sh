#!/usr/bin/env bash
# Space Grotesk is distributed variable-only, and its default instance is 300
# (Light), so ImageMagick renders Light unless a static instance is supplied.
# Regenerate the committed statics with:
#
#   python3 -m venv .venv && .venv/bin/pip install fonttools brotli
#   PATH="$PWD/.venv/bin:$PATH" bash build-static.sh
set -euo pipefail
cd "$(dirname "$0")"
python3 - <<'PY'
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer
for w, name in ((700, "Bold"), (500, "Medium")):
    instancer.instantiateVariableFont(TTFont("SpaceGrotesk.ttf", recalcTimestamp=False), {"wght": w}).save(f"SpaceGrotesk-{name}.ttf")
    print("wrote", f"SpaceGrotesk-{name}.ttf")
PY

# The navigation wordmark is the only Space Grotesk text on the site.
python3 -m fontTools.subset SpaceGrotesk-Bold.ttf --text=urx --flavor=woff2 \
  --output-file=../../../static/fonts/space-grotesk-urx.woff2
