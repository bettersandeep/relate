#!/usr/bin/env bash
# Seed corpora for the pre-auth fuzz targets: the committed messages in
# seeds/ (Bolt payloads as hex text, MCP bodies as JSON), expanded into one
# corpus directory per target under OUT.
#   seeds.sh [OUT]   (default: ./corpus)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$here/corpus}
for t in packstream_decode packstream_roundtrip mcp_message; do mkdir -p "$out/$t"; done
for f in "$here"/seeds/packstream/*.hex; do
  b=$(basename "$f" .hex).bin
  python3 -c 'import sys; sys.stdout.buffer.write(bytes.fromhex(sys.stdin.read()))' < "$f" > "$out/packstream_decode/$b"
  cp "$out/packstream_decode/$b" "$out/packstream_roundtrip/$b"
done
cp "$here"/seeds/mcp_message/* "$out/mcp_message/"
for t in "$out"/*; do printf '%-20s %s files\n' "$(basename "$t")" "$(find "$t" -type f | wc -l | tr -d ' ')"; done
