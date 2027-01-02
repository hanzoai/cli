#!/usr/bin/env bash
# The release of `hanzo`, in the three steps of .hanzo/workflows/release.yml:
#
#   release.sh check TAG    TAG is Cargo.toml's version and the GitHub mirror has the commit
#   release.sh build        test, then build and package every target into dist/
#   release.sh publish TAG  GitHub release, hanzo.sh/releases, npm, Homebrew tap
#
# The workflow runs publish from the text it read before the build, so nothing
# the build writes to this file runs with the secrets.
#
# build holds no secret. It runs under hanzoai/ci's bin/rust-toolchain, with zig
# and cargo-zigbuild on PATH and MACOS_SDK (a folder). check and publish need
# TOKEN and REPO (github.com); publish also SHA, the commit check ruled on.
set -euo pipefail
cd "$(dirname "$0")/.."
die() { echo "::error::release: $*" >&2; exit 1; }
out=$PWD/dist

# The token goes to curl on stdin, not in its arguments.
github() { printf 'header = "Authorization: Bearer %s"\n' "$TOKEN" | curl -q -sS --retry 3 -K - -H 'Accept: application/vnd.github+json' "$@"; }

# Is version $1 newer than $2? An older release run again moves nothing back.
newer() { [ "$1" != "$2" ] && [ "$(printf '%s\n' "$1" "$2" | sort -V | tail -n1)" = "$1" ]; }

check() {
  local tag=$1 version sha code i
  version=$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"(.*)".*/\1/')
  [ "v$version" = "$tag" ] || die "tag $tag but Cargo.toml is $version"
  # The release points at this commit, so GitHub has to have it.
  # Pushing a tag starts this job alongside the async Factory -> GitHub sync,
  # so wait briefly on 404 for the mirrored ref/commit to land.
  sha=$(git rev-parse 'HEAD^{commit}')
  for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
    code=$(github -o /dev/null -w '%{http_code}' "https://api.github.com/repos/$REPO/commits/$sha")
    if [ "$code" = 200 ] || [ "$code" != 404 ]; then
      break
    fi
    if [ "$i" -lt 12 ]; then
      sleep 5
    fi
  done
  [ "$code" = 200 ] || die "github.com/$REPO answered $code for $sha: merge to main and wait for the mirror"
  echo "sha=$sha" >> "$GITHUB_OUTPUT"
}

build() {
  # Named now, so a test that moves HOME still finds what was fetched here.
  export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"

  # The gate, the drift check included (tests/spec_drift.rs). HANZO_DATA_DIR and
  # the make variables would change what the suite runs.
  env -u HANZO_DATA_DIR -u MAKEFLAGS -u GNUMAKEFLAGS -u MAKEFILES \
    -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy NO_PROXY=127.0.0.1,localhost \
    CARGO_PROFILE_DEV_DEBUG=0 make test

  # The compiler brings the standard library of its own machine; the others are added to a copy of it.
  local root target sum name
  root=$(mktemp -d)
  cp -rs "$(rustc --print sysroot)/." "$root/"
  find "$root" -type d -exec chmod u+w {} +
  while read -r target sum; do
    name="rust-std-1.100.1-$target"
    curl -fsSL --proto '=https' --retry 3 "https://static.rust-lang.org/dist/2026-11-27/$name.tar.xz" -o "$root/std.tar.xz"
    echo "$sum  $root/std.tar.xz" | sha256sum -c -
    tar -xJf "$root/std.tar.xz" -C "$root" --strip-components=2 "$name/rust-std-$target"
  done <<'STD'
aarch64-unknown-linux-gnu 0d3133492cb063e54073458f05dc59d7ec05a944f6942f47854b6aef74b6ec26
x86_64-pc-windows-gnu 3a0f58898d137dd68c8cfc3533989914420d7f4135cde62fbefec2d9a83058d6
x86_64-apple-darwin c3e882195d02fc6af0444a67e2929431f041d867ca1018a853acb61052108c4c
aarch64-apple-darwin 8095a1b29a4ea8cc9233515a47aacc7708c2ff79a5b9b914242ce4dff1627b84
STD
  rm "$root/std.tar.xz"
  export RUSTFLAGS="--sysroot=$root ${RUSTFLAGS:-}"

  compile() { cargo zigbuild --release --locked --bin hanzo "${@/#/--target=}"; }
  compile x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-pc-windows-gnu
  SDKROOT="$MACOS_SDK" compile x86_64-apple-darwin aarch64-apple-darwin

  # install.sh, install.ps1 and `hanzo upgrade` ask for these names, and for a
  # checksum in the form `sha256sum -c` reads.
  rm -rf "$out"
  mkdir "$out"
  pack() {
    tar -C "target/$1/release" -czf "$out/hanzo-$2.tar.gz" "$3"
    (cd "$out" && sha256sum "hanzo-$2.tar.gz" > "hanzo-$2.tar.gz.sha256")
  }
  pack x86_64-unknown-linux-gnu linux-amd64 hanzo
  pack aarch64-unknown-linux-gnu linux-arm64 hanzo
  pack x86_64-apple-darwin darwin-amd64 hanzo
  pack aarch64-apple-darwin darwin-arm64 hanzo
  pack x86_64-pc-windows-gnu windows-amd64 hanzo.exe
  ls -l "$out"
}

# The GitHub release: a draft until every file is on it. Leaves dist/ holding
# exactly what the release serves.
release() {
  local tag=$1 api="https://api.github.com/repos/$REPO" notes found id draft files
  notes=$(git --no-replace-objects show "$SHA:release-notes/${tag#v}.md" 2>/dev/null || true)
  # A draft does not answer by its tag, so it is looked up in the list.
  found=$(github -f "$api/releases?per_page=100" | jq -c --arg t "$tag" 'first(.[] | select(.tag_name == $t)) // empty')
  if [ -z "$found" ]; then
    found=$(github -f -X POST "$api/releases" -d "$(jq -nc --arg t "$tag" --arg c "$SHA" --arg b "$notes" \
      '{tag_name: $t, target_commitish: $c, name: $t, body: $b, draft: true, generate_release_notes: true}')")
  elif [ "$(jq -r .draft <<<"$found")" = true ]; then
    # A draft left by an earlier attempt may name another commit.
    found=$(github -f -X PATCH "$api/releases/$(jq -r .id <<<"$found")" \
      -d "$(jq -nc --arg t "$tag" --arg c "$SHA" '{tag_name: $t, target_commitish: $c, draft: true}')")
  fi
  id=$(jq -r .id <<<"$found")
  draft=$(jq -r .draft <<<"$found")
  files=$(github -f "$api/releases/$id/assets?per_page=100")

  local path name f
  # keep:begin
  has() { jq -e --arg n "$1" 'any(.[]; .name == $n)' <<<"$files" >/dev/null; }
  upload() {
    local old
    # GitHub refuses a name twice.
    old=$(jq -r --arg n "$1" '.[] | select(.name == $n) | .id' <<<"$files")
    [ -z "$old" ] || github -f -X DELETE "$api/releases/assets/$old"
    github -f -o /dev/null -X POST -H 'Content-Type: application/octet-stream' --data-binary @"$out/$1" \
      "https://uploads.github.com/repos/$REPO/releases/$id/assets?name=$1"
    echo "uploaded $1"
  }
  for path in "$out"/hanzo-*.tar.gz; do
    name=${path##*/}
    # A public release keeps the files it serves: someone is installing them. The
    # copies made after this one are made of those files, not of this build.
    if [ "$draft" = false ] && has "$name" && has "$name.sha256"; then
      for f in "$name" "$name.sha256"; do
        curl -q -fsSL --retry 3 "https://github.com/$REPO/releases/download/$tag/$f" -o "$out/$f"
      done
      (cd "$out" && sha256sum -c "$name.sha256")
      echo "kept the published $name"
    else
      upload "$name"
      upload "$name.sha256"
    fi
  done
  # keep:end

  if [ "$draft" = true ]; then
    github -f -X PATCH "$api/releases/$id" -d '{"draft": false}' | jq -r '"published \(.html_url)"'
  fi
}

# The copy on hanzo.sh/releases, where install.sh and `hanzo upgrade` look first.
mirror() {
  local tag=$1 user base code current f
  if [ -z "${S3_BUCKET:-}" ] || [ -z "${AWS_ACCESS_KEY_ID:-}" ] || [ -z "${AWS_SECRET_ACCESS_KEY:-}" ]; then
    echo "::warning::not mirrored to hanzo.sh/releases: set vars.HANZO_SITES_S3_BUCKET and secrets HANZO_SITES_S3_ACCESS_KEY, HANZO_SITES_S3_SECRET_KEY"
    return 0
  fi
  # curl reads this file as options: a line break would start a new one.
  user="$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY"
  [[ $user != *[$'\r\n']* ]] || die 'an S3 credential holds a line break'
  user=${user//\\/\\\\}
  (umask 077; printf 'user = "%s"\n' "${user//\"/\\\"}" > "$HOME/s3")
  s3() { curl -q -sS --retry 3 -K "$HOME/s3" --aws-sigv4 "aws:amz:$S3_REGION:s3" "$@"; }
  put() { # put FILE KEY [CURL_ARGS...]
    local file=$1 key=$2; shift 2
    s3 -f -o /dev/null -H "x-amz-content-sha256: $(sha256sum "$file" | cut -d' ' -f1)" "$@" -T "$file" "$base/$key"
  }
  base="${S3_ENDPOINT%/}/$S3_BUCKET/$S3_PREFIX/releases/$REPO"

  (cd "$out" && LC_ALL=C sha256sum hanzo-*.tar.gz > SHA256SUMS && sha256sum -c SHA256SUMS)
  for f in "$out"/hanzo-*.tar.gz "$out"/hanzo-*.tar.gz.sha256 "$out/SHA256SUMS"; do
    put "$f" "$tag/${f##*/}"
  done

  # install.sh and latest.txt are shared by every version: never move them back.
  code=$(s3 -H "x-amz-content-sha256: $(sha256sum </dev/null | cut -d' ' -f1)" -o "$HOME/latest" -w '%{http_code}' "$base/latest.txt")
  case "$code" in
    200) current=$(head -n1 "$HOME/latest" | tr -d '\r ') ;;
    404) current= ;;
    *) die "S3 answered $code for latest.txt: it and install.sh were not moved" ;;
  esac
  if newer "$current" "$tag"; then
    echo "the mirror holds $current, newer than $tag: install.sh and latest.txt stay"
    return 0
  fi
  git --no-replace-objects show "$SHA:install.sh" > "$HOME/install.sh"
  put "$HOME/install.sh" install.sh -H 'Content-Type: application/x-sh' -H 'Cache-Control: no-store, no-transform'
  echo "$tag" > "$HOME/latest"
  put "$HOME/latest" latest.txt -H 'Content-Type: text/plain' -H 'Cache-Control: no-store, no-transform'
}

# @hanzo/cli downloads the release of its own version, so it is published after it.
npm_publish() {
  local version=${1#v} registry=https://registry.npmjs.org name dist=latest
  [ -n "${KMS_CLIENT_ID:-}" ] && [ -n "${KMS_CLIENT_SECRET:-}" ] || die 'npm needs the secrets KMS_CLIENT_ID and KMS_CLIENT_SECRET'
  git init -q "$HOME/ci"
  git -C "$HOME/ci" fetch -q --depth 1 https://git.hanzo.ai/hanzoai/ci.git "$CI_KMS_PIN"
  git -C "$HOME/ci" cat-file blob "$CI_KMS_PIN:bin/kms" > "$HOME/kms"
  echo "$CI_KMS_SHA256  $HOME/kms" | sha256sum -c -
  NODE_AUTH_TOKEN=$(bash "$HOME/kms" NPM_TOKEN prod)
  [ -n "$NODE_AUTH_TOKEN" ] || die 'KMS returned an empty NPM_TOKEN'
  echo "::add-mask::$NODE_AUTH_TOKEN"
  export NODE_AUTH_TOKEN
  # The file holds the variable's name, so the token is never written down.
  printf '//registry.npmjs.org/:_authToken=${NODE_AUTH_TOKEN}\n' > "$HOME/.npmrc"

  # The package as committed, at the tag's version.
  git --no-replace-objects archive "$SHA" npm | tar -x -C "$HOME"
  cd "$HOME/npm"
  jq --arg v "$version" '.version = $v' package.json > package.tmp
  mv package.tmp package.json
  name=$(jq -r .name package.json)
  if [ "$(npm view "$name@$version" version --registry $registry 2>/dev/null)" = "$version" ]; then
    echo "npm already has $name@$version"
  else
    if newer "$(npm view "$name" version --registry $registry 2>/dev/null)" "$version"; then dist=previous; fi
    # postinstall fetches a binary: it runs where the package is installed, not here.
    npm publish --access public --tag $dist --ignore-scripts --no-provenance --registry $registry
  fi
}

# brew reads hanzoai/homebrew-tap: the version line and one checksum per target.
tap() {
  local tag=$1 auth url t sum current f=$HOME/tap/Formula/hanzo.rb
  url="${FACTORY_SERVER_URL%/}/hanzoai/homebrew-tap"
  auth="Authorization: Basic $(printf 'x-access-token:%s' "$TAP_TOKEN" | base64 -w0)"
  git -c http.extraheader="$auth" clone -q --depth 1 "$url" "$HOME/tap"
  current=$(sed -n 's/^  version "\(.*\)"$/\1/p' "$f")
  if newer "$current" "${tag#v}"; then echo "the formula holds $current, newer than $tag"; return 0; fi
  sed -i "s/^  version \".*\"$/  version \"${tag#v}\"/" "$f"
  grep -q "^  version \"${tag#v}\"$" "$f" || die 'the formula kept its old version'
  for t in darwin-arm64 darwin-amd64 linux-arm64 linux-amd64; do
    sum=$(cut -d' ' -f1 "$out/hanzo-$t.tar.gz.sha256")
    perl -0pi -e "s{(hanzo-$t\.tar\.gz\"\s+sha256 \")[0-9a-f]{64}}{\${1}$sum}" "$f"
    # Read back: an anchor that stops matching leaves the old checksum and says nothing.
    grep -q "\"$sum\"" "$f" || die "the hanzo-$t checksum is not in the formula"
  done
  if git -C "$HOME/tap" diff --quiet; then echo "the formula is already at ${tag#v}"; return 0; fi
  git -C "$HOME/tap" -c user.name="Zach Kelling" -c user.email=z@zeekay.io commit -qam "hanzo ${tag#v}"
  git -C "$HOME/tap" -c http.extraheader="$auth" push -q origin HEAD:main
}

publish() {
  local tag=$1 mirrored npmed tapped
  # The programs of the image only, and no rc file a build could have left.
  export PATH=/bin:/usr/bin
  HOME=$(mktemp -d)
  export HOME
  unset XDG_CONFIG_HOME
  export NPM_CONFIG_USERCONFIG=$HOME/.npmrc
  release "$tag"
  # The release is public by now, so each copy of it is tried whatever became of
  # the others. (A subshell keeps errexit; `||` would not.)
  set +e
  (set -e; mirror "$tag")
  mirrored=$?
  (set -e; npm_publish "$tag")
  npmed=$?
  (set -e; tap "$tag")
  tapped=$?
  set -e
  [ "$mirrored" = 0 ] || echo "::warning::hanzo.sh/releases mirror FAILED for $tag; run the release again to finish it"
  [ "$npmed$tapped" = 00 ] || die "$tag is public, but npm exited $npmed and the Homebrew tap $tapped"
}

case "${1:-}" in
  check) check "$2" ;;
  build) build ;;
  publish) publish "$2" ;;
  *) die 'usage: release.sh check TAG | build | publish TAG' ;;
esac
