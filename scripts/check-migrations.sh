#!/usr/bin/env bash
set -euo pipefail
last=0
for file in schema/[0-9][0-9][0-9][0-9]_*.sql; do
  [ -e "$file" ] || continue
  base=$(basename "$file")
  num=${base%%_*}
  n=$((10#$num))
  if [ "$n" -ne $((last + 1)) ]; then
    echo "schema migration numbering is not sequential: $base" >&2
    exit 1
  fi
  last=$n
  if ! grep -Fq "schema/$base" src/db.rs; then
    echo "schema/$base is not registered in src/db.rs" >&2
    exit 1
  fi
done
while read -r ref; do
  if [ ! -f "$ref" ]; then
    echo "src/db.rs references missing $ref" >&2
    exit 1
  fi
done < <(grep -oE 'schema/[0-9]{4}_[a-z0-9_]+[.]sql' src/db.rs | sort -u)
