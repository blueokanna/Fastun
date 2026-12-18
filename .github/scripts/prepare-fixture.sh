#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
case ${1:-} in
  fuzz) source_dir="$root/fuzz"; sources=fuzz_targets ;;
  nostd) source_dir="$root/tests/nostd"; sources=src ;;
  *) printf 'Usage: bash %s {fuzz|nostd}\n' "$0" >&2; exit 2 ;;
esac

fixture=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/fastun-$1-XXXXXXXX")
trap 'rm -rf -- "$fixture"' ERR
cp -- "$source_dir/Cargo.lock" "$fixture/"
cp -R -- "$source_dir/$sources" "$fixture/"

if command -v cygpath >/dev/null; then
  root=$(cygpath -am "$root")
fi
root=${root//\\/\\\\}
root=${root//\"/\\\"}
manifest=$(<"$source_dir/Cargo.toml.in")
printf '%s%s%s\n' "${manifest%%@FASTUN_ROOT@*}" "$root" "${manifest#*@FASTUN_ROOT@}" > "$fixture/Cargo.toml"
printf '%s\n' "$fixture"
