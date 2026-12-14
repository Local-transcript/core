#!/usr/bin/env bash
# Package the core on its own (no desktop app): ltcd + ltc + the whisper.cpp
# engine (lt-whisper) + the speaker-detection runtime (diarize/), side by side
# as the core expects. Linux: .tar.gz and .deb; Windows: .zip.
#
#   scripts/package.sh <rust-target-triple> <version> [out-dir]
#
# Expects `cargo build --release --target <t> -p ltcd -p ltc`,
# scripts/build-engine.sh <t> and scripts/fetch-diarizer.sh <t> to have run
# (the diarizer is optional). Then starts the packaged core on a temporary
# socket and data folder and checks `ltc status` where the runner can run it.
set -euo pipefail

TARGET="${1:?usage: package.sh <target-triple> <version> [out-dir]}"
VERSION="${2:?usage: package.sh <target-triple> <version> [out-dir]}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if command -v cygpath >/dev/null 2>&1; then ROOT="$(cygpath -u "$ROOT")"; fi
OUT="${3:-$ROOT/target/dist}"

case "$TARGET" in
  x86_64-unknown-linux-gnu)  OS=linux;   ARCH=amd64; DEB_ARCH=amd64; EXT="" ;;
  aarch64-unknown-linux-gnu) OS=linux;   ARCH=arm64; DEB_ARCH=arm64; EXT="" ;;
  x86_64-pc-windows-msvc)    OS=windows; ARCH=x64;   EXT=".exe" ;;
  aarch64-pc-windows-msvc)   OS=windows; ARCH=arm64; EXT=".exe" ;;
  *) echo "unsupported target: $TARGET" >&2; exit 2 ;;
esac

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)" # absolute: the archive steps run from target/package
NAME="local-transcript-core-$VERSION-$OS-$ARCH"
STAGE="$ROOT/target/package/$NAME"
rm -rf "$STAGE"
mkdir -p "$STAGE/licenses"

for bin in ltcd ltc; do
  cp "$ROOT/target/$TARGET/release/$bin$EXT" "$STAGE/$bin$EXT"
done
cp "$ROOT/target/engine/lt-whisper-$TARGET$EXT" "$STAGE/lt-whisper$EXT"
cp "$ROOT/target/engine/whisper.cpp-LICENSE.txt" "$STAGE/licenses/"
cp "$ROOT/LICENSE" "$STAGE/licenses/local-transcript-core-LICENSE.txt"
if [ -d "$ROOT/target/diarize" ]; then
  cp -r "$ROOT/target/diarize" "$STAGE/diarize"
else
  echo "::warning::no speaker-detection runtime (target/diarize): packaging without it"
fi
cat > "$STAGE/README.txt" <<EOF
local-transcript-core $VERSION ($OS $ARCH)

  ltc tui                   interactive terminal UI
  ltc record start --mode dual
  ltc transcribe <id>
  ltc --help · ltc --skill  everything else
  ltc service install       start the core at login

ltc starts ltcd (next to it) when it is not running. Keep the files together:
ltcd finds lt-whisper (transcription) and diarize/ (speaker detection) beside it.
Your recordings and transcripts stay on this computer.
https://github.com/Local-transcript/core
EOF

# Smoke test: the packaged core starts, answers, and finds its own engine.
# PATH holds only the package: the core prefers an engine installed on the
# machine (whisper-cli, voxtype) over the bundled one, and must find this one.
smoke() {
  local tmp ltc="$STAGE/ltc$EXT"
  tmp="$(mktemp -d)"
  local -a env=(LTC_DATA_DIR="$tmp/data" LTC_MIRROR_DIR="$tmp/folders" LT_LEGACY_DATA_DIR="$tmp/legacy"
                LT_LEGACY_CONFIG_DIR="$tmp/legacy-config" LTC_SOCKET="$tmp/core.sock" PATH="$STAGE")
  # Windows: named pipes, not socket files (a unique name per run).
  [ "$OS" = windows ] && env+=(LTC_SOCKET="\\\\.\\pipe\\ltc-package-smoke-$$")
  local ok=1
  env "${env[@]}" "$ltc" --version
  env "${env[@]}" "$ltc" --json models status > "$tmp/models.json" || ok=0
  grep -q '"bundled": true' "$tmp/models.json" || { echo "the packaged core did not find its lt-whisper:" >&2; cat "$tmp/models.json" >&2; ok=0; }
  env "${env[@]}" "$ltc" --json status | grep -q '"busy": false' || { echo "the packaged core is not answering" >&2; ok=0; }
  env "${env[@]}" "$ltc" --no-start stop || true
  rm -rf "$tmp"
  [ "$ok" = 1 ] || exit 1
  echo "smoke test OK"
}
HOST="$(uname -m)"
case "$TARGET" in
  x86_64-*) CAN_RUN=$([[ "$HOST" == x86_64 || "$HOST" == AMD64 ]] && echo 1 || echo 0) ;;
  aarch64-*) CAN_RUN=$([[ "$HOST" == aarch64 || "$HOST" == arm64 ]] && echo 1 || echo 0) ;;
esac
if [ "$CAN_RUN" = 1 ]; then smoke; else echo "cross-built for $TARGET on $HOST: skipping the smoke test"; fi

cd "$ROOT/target/package"
if [ "$OS" = windows ]; then
  7z a -tzip -bd "$OUT/$NAME.zip" "$NAME" >/dev/null
  echo "$OUT/$NAME.zip"
else
  tar -czf "$OUT/$NAME.tar.gz" "$NAME"
  echo "$OUT/$NAME.tar.gz"
  if ! command -v dpkg-deb >/dev/null 2>&1; then
    echo "::warning::dpkg-deb not found: no .deb"
    exit 0
  fi
  # .deb: files in /usr/lib/local-transcript-core, commands in /usr/bin.
  DEB="$ROOT/target/package/deb-$ARCH"
  rm -rf "$DEB"
  mkdir -p "$DEB/DEBIAN" "$DEB/usr/lib/local-transcript-core" "$DEB/usr/bin" "$DEB/usr/share/doc/local-transcript-core"
  cp -r "$NAME"/. "$DEB/usr/lib/local-transcript-core/"
  mv "$DEB/usr/lib/local-transcript-core/licenses" "$DEB/usr/share/doc/local-transcript-core/"
  mv "$DEB/usr/lib/local-transcript-core/README.txt" "$DEB/usr/share/doc/local-transcript-core/"
  ln -s ../lib/local-transcript-core/ltc "$DEB/usr/bin/ltc"
  ln -s ../lib/local-transcript-core/ltcd "$DEB/usr/bin/ltcd"
  cat > "$DEB/DEBIAN/control" <<EOF
Package: local-transcript-core
Version: $VERSION
Architecture: $DEB_ARCH
Maintainer: Local Transcript <noreply@github.com>
Depends: libasound2 | libasound2t64, libpulse0
Section: sound
Priority: optional
Homepage: https://github.com/Local-transcript/core
Description: Record and transcribe meetings locally (service + CLI + terminal UI)
 ltcd records (microphone and system sound) and transcribes with a bundled
 whisper.cpp engine; ltc is its command line and terminal UI. Nothing leaves
 the computer unless you configure an integration.
EOF
  dpkg-deb --root-owner-group --build "$DEB" "$OUT/${NAME}.deb" >/dev/null
  echo "$OUT/${NAME}.deb"
fi
