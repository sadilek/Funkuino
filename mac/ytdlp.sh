#!/usr/bin/env bash
# Fetch the yt-dlp that ships inside Funkuino.app: the project's own macOS build,
# unpacked (the single-file one unpacks itself at every start).
#
#     mac/ytdlp.sh mac/build/yt-dlp
#
# Pinned, so a build does not change overnight. Bump both together; the digest
# is in the release's SHA2-256SUMS. Do it for every release: sites change, and an
# old yt-dlp stops working.
set -euo pipefail

VERSION=2026.12.12
SHA256=29148ce37b511c90c7df1972b0c42746b20eef22dfc307224a1364ca3b5e1991

OUT="${1:?usage: ytdlp.sh OUT_DIR}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
curl -fL --progress-bar -o "$WORK/yt-dlp.zip" \
    "https://github.com/yt-dlp/yt-dlp/releases/download/$VERSION/yt-dlp_macos.zip"
echo "$SHA256  $WORK/yt-dlp.zip" | shasum -a 256 -c -
mkdir "$WORK/yt-dlp"
ditto -x -k "$WORK/yt-dlp.zip" "$WORK/yt-dlp"
# Copies of _internal/Python, the one it loads. The archive has them where the
# original has links, and codesign rejects a framework without its links.
rm -r "$WORK/yt-dlp/_internal/Python.framework"
# Its binaries are universal; keep this machine's half, like the rest of the app.
find "$WORK/yt-dlp" -type f \( -perm -111 -o -name '*.so' -o -name '*.dylib' \) -print0 |
    while IFS= read -r -d '' file; do
        [[ "$(lipo -archs "$file" 2>/dev/null)" == *" "* ]] || continue
        lipo "$file" -thin "$(uname -m)" -output "$file"
    done
# ytdlp.rs looks for this name next to our program.
mv "$WORK/yt-dlp/yt-dlp_macos" "$WORK/yt-dlp/yt-dlp"
"$WORK/yt-dlp/yt-dlp" --version
mkdir -p "$(dirname "$OUT")"
mv "$WORK/yt-dlp" "$OUT"
touch "$OUT" # make compares it with this script
