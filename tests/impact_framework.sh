#!/usr/bin/env bash
# Checks that the Impact Framework computes the same emissions as `watt-sampler carbon`.
# Usage: tests/impact_framework.sh <watt-sampler binary>   (needs if-run, jq and yq)
set -euo pipefail

sampler=$(realpath "$1")
cd "$(dirname "$0")/data"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

compare() {
  "$sampler" carbon --input run.json "$@" --output json > "$tmp/ours.json"
  "$sampler" carbon --input run.json "$@" --output manifest > "$tmp/manifest.yml"
  if-run --manifest "$tmp/manifest.yml" --output "$tmp/result.yaml"
  yq -o json '.tree.children.benchmark.outputs[0]' "$tmp/result.yaml" > "$tmp/theirs.json"
  jq -en --slurpfile a "$tmp/ours.json" --slurpfile b "$tmp/theirs.json" '
    def same($x; $y): if $x == null then $y == null else ($x / $y - 1 | fabs) < 1e-9 end;
    $a[0] as $o | $b[0] as $t
    | [$o.operational_gco2eq, $t["carbon-operational"]],
      [$o.embodied_gco2eq, $t["embodied-carbon"]],
      [$o.sci_gco2eq_per_unit, $t.sci]
    | . + [same(.[0]; .[1])]' > "$tmp/pairs.json"
  jq -c . "$tmp/pairs.json"
  jq -es 'length == 3 and all(.[2])' "$tmp/pairs.json" > /dev/null
}

compare --grid-intensity 400 --embodied 1200000 --lifespan-years 5 --resource-share 0.25 \
  --functional-unit request --units-per-run 100
compare --grid-intensity 56.5
