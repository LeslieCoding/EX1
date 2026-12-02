#!/bin/bash
# 把 Windows 安装包分片写入自建更新通道（KV + Worker: https://upd.leslie-proxy.ccwu.cc）
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(grep -m1 '^version' src-tauri/Cargo.toml | sed 's/.*"\(.*\)".*/\1/')
SETUP="${1:-src-tauri/target/release/bundle/nsis/EX1_${VERSION}_x64-setup.exe}"
[ -f "$SETUP" ] || { echo "installer not found: $SETUP"; exit 1; }

NAMESPACE="0e99b1fd8345474b8f00ccb0f71e9b7a"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
split -b 20M -d -a 1 "$SETUP" "$TMP/chunk_"

python3 - "$SETUP" "$TMP" "$VERSION" <<'PY'
import hashlib, json, os, sys
setup, tmp, ver = sys.argv[1:4]
size = os.path.getsize(setup)
chunks = []
for name in sorted(os.listdir(tmp)):
    if name.startswith("chunk_"):
        chunks.append({"key": f"win:{ver}:{name[6:]}", "size": os.path.getsize(os.path.join(tmp, name))})
open(os.path.join(tmp, "meta.json"), "w").write(json.dumps({"size": size, "chunks": chunks}))
manifest = {"tag_name": f"v{ver}", "body": f"EX1 Windows v{ver}",
            "assets": [{"name": os.path.basename(setup),
                        "browser_download_url": f"https://upd.leslie-proxy.ccwu.cc/win/v{ver}"}]}
open(os.path.join(tmp, "win-latest.json"), "w").write(json.dumps(manifest, ensure_ascii=False))
print(f"chunks={len(chunks)} size={size}")
PY

put() {
  CLOUDFLARE_ACCOUNT_ID="${CLOUDFLARE_ACCOUNT_ID:-310eacdd0915231b05bbc12a788a55da}" \
    npx --yes wrangler@4.170.0 kv key put "$1" --path "$2" --namespace-id "$NAMESPACE" --remote >/dev/null
}
put "win:$VERSION:meta" "$TMP/meta.json"
for f in "$TMP"/chunk_*; do
  name=$(basename "$f")
  put "win:$VERSION:${name#chunk_}" "$f"
done
put "win-latest.json" "$TMP/win-latest.json"
echo "published v$VERSION to https://upd.leslie-proxy.ccwu.cc/win/latest.json"
