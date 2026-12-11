#!/usr/bin/env bash
# Prints package=true when the change between two commits can alter the desktop
# package, and package=false when it cannot.
#
# Every pull request bumps the version in package.json, Cargo.toml, Cargo.lock
# and tauri.conf.json, so a version line on its own does not count.
set -euo pipefail

base=$1
head=$2

always=(
  .github
  index.html
  pnpm-lock.yaml
  src-tauri/build.rs
  src-tauri/capabilities
  src-tauri/icons
  vite.config.ts
)
versioned=(
  package.json
  src-tauri/Cargo.lock
  src-tauri/Cargo.toml
  src-tauri/tauri.conf.json
)

if ! git diff --quiet "$base" "$head" -- "${always[@]}"; then
  echo "package=true"
  exit
fi

other_lines=$(
  git diff --unified=0 "$base" "$head" -- "${versioned[@]}" \
    | grep -E '^[+-]' \
    | grep -vE '^(\+\+\+|---) ' \
    | grep -vE '^[+-][[:space:]]*"?version"?[[:space:]]*[:=][[:space:]]*"[0-9]+\.[0-9]+\.[0-9]+",?[[:space:]]*$' \
    || true
)

if [[ -n "$other_lines" ]]; then
  echo "package=true"
else
  echo "package=false"
fi
