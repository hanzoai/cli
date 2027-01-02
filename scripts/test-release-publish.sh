#!/usr/bin/env bash
# scripts/release.sh against stubs: what an upload does to a draft and to a
# release that is already public.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v jq >/dev/null || { echo 'release-publish: skipped, no jq'; exit 0; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
sed -n '/# keep:begin/,/# keep:end/p' scripts/release.sh >"$work/keep.sh"
grep -q DELETE "$work/keep.sh"
tar=hanzo-linux-amd64.tar.gz
served=$(printf served | sha256sum | cut -d' ' -f1)
fail() { echo "release-publish: $*"; cat "$work/log"; exit 1; }

# run DRAFT ASSET...: upload to a release holding those assets.
run() {
  local draft=$1; shift
  : >"$work/calls"
  printf built >"$work/$tar"
  : >"$work/$tar.sha256"
  (
    out=$work api=API id=1 REPO=r tag=v1
    files=$(printf '%s\n' "$@" | jq -R 'select(. != "") | {name: ., id: 7}' | jq -s .)
    github() {
      local last=${*: -1}
      case "$*" in
        *DELETE*) echo delete ;;
        *name=*) echo "upload ${last##*name=}" ;;
      esac >>"$work/calls"
    }
    curl() {
      local url= to=
      while [ $# -gt 0 ]; do case "$1" in -o) to=$2; shift ;; https://*) url=$1 ;; esac; shift; done
      case "$url" in *.sha256) echo "$served  $tar" >"$to" ;; *) printf served >"$to" ;; esac
    }
    . "$work/keep.sh"
  ) >"$work/log" 2>&1 || fail 'the upload failed'
}
calls() { [ "$(tr '\n' ';' <"$work/calls")" = "$1" ] || fail "$2: calls were $(tr '\n' ';' <"$work/calls")"; }

run true
calls "upload $tar;upload $tar.sha256;" 'a draft with nothing'
run true "$tar" "$tar.sha256"
calls "delete;upload $tar;delete;upload $tar.sha256;" 'a draft with a leftover'
run false "$tar" "$tar.sha256"
calls '' 'public with both files'
[ "$(cat "$work/$tar")" = served ] || fail 'public with both files: this build was kept, not the published file'
run false "$tar"
calls "delete;upload $tar;upload $tar.sha256;" 'public with one file missing'
echo 'release-publish: ok'
