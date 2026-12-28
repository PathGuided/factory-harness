#!/usr/bin/env bash
# Rebuild engine/modulator.mjs from clean Modulator and decision-requests checkouts.
# Usage: scripts/update-engine.sh <modulator checkout> <decision-requests checkout>
set -euo pipefail

[ $# -eq 2 ] || { sed -n '3p' "$0" | cut -c3- >&2; exit 2; }
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Build from committed files, so the recorded commits describe the bundle.
revision=${MODULATOR_REVISION:-HEAD}
modulator=$(git -C "$1" rev-parse "$revision^{commit}")
decisions=$(git -C "$2" rev-parse HEAD)
mkdir -p "$work/node_modules/@modulator" "$work/node_modules/@decision-requests"
git -C "$1" archive "$modulator" src packs schema package.json | tar x -C "$work/node_modules/@modulator"
git -C "$2" archive "$decisions" src | tar x -C "$work/node_modules/@decision-requests"
git -C "$2" show "$decisions:schema/decision-request.schema.json" > "$root/engine/decision-request.schema.json"
cp "$root/engine/entry.mjs" "$work/entry.mjs"

cd "$work"
bun build entry.mjs --target=node --format=esm --external @earendil-works/pi-coding-agent --external @earendil-works/pi-ai --outfile=engine.mjs >/dev/null
# Bun writes the temporary build path into comments.
sed -E "s#^// (\.\./)*[^ ]*node_modules/@#// @#" engine.mjs > "$root/engine/modulator.mjs"

cd "$work/node_modules/@modulator"
# The engine reads its schemas and packs as files. Embed them as one object.
node -e '
  const { readFileSync, readdirSync, writeFileSync } = require("node:fs");
  const files = {};
  for (const top of ["packs", "schema"]) {
    for (const entry of readdirSync(top, { recursive: true, withFileTypes: true })) {
      const path = `${entry.parentPath}/${entry.name}`;
      if (entry.isFile() && path.endsWith(".json")) files[path] = JSON.stringify(JSON.parse(readFileSync(path, "utf8")));
    }
  }
  const sorted = Object.fromEntries(Object.entries(files).sort(([a], [b]) => (a < b ? -1 : 1)));
  writeFileSync(process.argv[1], JSON.stringify(sorted, null, 1) + "\n");
' "$root/engine/assets.json"

cat > "$root/engine/versions.json" <<EOF
{
  "modulator": "$modulator",
  "decision_requests": "$decisions",
  "bun": "$(bun --version)"
}
EOF
