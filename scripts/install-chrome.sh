#!/usr/bin/env bash
# One-time installer: downloads chrome-headless-shell (Chrome for Testing, linux64) for the X For-you feed.
# Usage:  bash scripts/install-chrome.sh [target-dir]
# Then in .env:  XB_BROWSER_KIND=chromium
#                XB_BROWSER_BIN=<target-dir>/chrome-headless-shell-linux64/chrome-headless-shell
set -euo pipefail
DEST="${1:-/home/container}"
JSON_URL="${CFT_JSON_URL:-https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json}"
PY="$(command -v python3 || command -v python || true)"
[ -n "$PY" ] || { echo "ERROR: python3 not found (run this where the launcher runs, with the uv Python on PATH)"; exit 1; }
mkdir -p "$DEST"; cd "$DEST"

echo "Looking up the current stable chrome-headless-shell ..."
URL="$(curl -fsSL --retry 3 "$JSON_URL" | "$PY" -c '
import json, sys
d = json.load(sys.stdin)
items = d["channels"]["Stable"]["downloads"]["chrome-headless-shell"]
print(next(i["url"] for i in items if i["platform"] == "linux64"))
')"
echo "Downloading $URL"
curl -fSL --retry 3 -o chrome-headless-shell.zip "$URL"
rm -rf chrome-headless-shell-linux64
"$PY" - <<'PYEOF'
import zipfile
with zipfile.ZipFile("chrome-headless-shell.zip") as z:
    z.extractall(".")
PYEOF
rm -f chrome-headless-shell.zip
BIN="$DEST/chrome-headless-shell-linux64/chrome-headless-shell"
chmod +x "$BIN"
echo "Installed: $BIN"

echo "Checking that it can start (missing system libraries show up here) ..."
MISSING="$(ldd "$BIN" 2>/dev/null | grep "not found" || true)"
if [ -n "$MISSING" ]; then
  echo "ERROR: Chrome needs system libraries this server does not have:"; echo "$MISSING"
  echo "A panel without root access cannot install them. Use the RSS option (XB_X_ACCOUNTS) or run the X bot on a machine where you can install packages."
  exit 2
fi
"$BIN" --version || { echo "ERROR: Chrome did not start"; exit 3; }
echo
echo "Done. Put these lines in your .env and restart:"
echo "  XB_BROWSER_KIND=chromium"
echo "  XB_BROWSER_BIN=$BIN"
