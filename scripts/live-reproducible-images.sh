#!/bin/sh
# Publishing an unchanged module from a fresh Buildx builder and mm home, as a
# CI runner does, keeps its digest. Needs Docker with Buildx and Docker Hub.
# Usage: MM_BIN=path/to/mm scripts/live-reproducible-images.sh
set -eu

MM_BIN=${MM_BIN:-target/debug/mm}
case "$MM_BIN" in
  /*) ;;
  *) MM_BIN=$PWD/$MM_BIN ;;
esac
REGISTRY_IMAGE=${MM_LIVE_REGISTRY_IMAGE:-registry:3}
BASE_IMAGE=docker.io/library/busybox@sha256:fd8d9aa63ba2f0982b5304e1ee8d3b90a210bc1ffb5314d980eb6962f1a9715d
run=mm-reproducible-$$
work=$(mktemp -d "${TMPDIR:-/tmp}/mm-reproducible-images.XXXXXX")
project=$work/project
builders=

cleanup() {
  for builder in $builders; do
    HOME=$work/$builder docker buildx rm --force "$builder" >/dev/null 2>&1 || true
  done
  docker rm --force "$run-registry" >/dev/null 2>&1 || true
  rm -rf -- "$work"
}
trap cleanup EXIT HUP INT TERM

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

docker run --detach --name "$run-registry" --cpus=0.5 --memory=256m \
  --publish 127.0.0.1::5000 "$REGISTRY_IMAGE" >/dev/null
address=$(docker port "$run-registry" 5000/tcp | head -n 1)
repository=$address/reproducible/app

mkdir -p "$project/.config" "$project/app"
cat >"$project/.config/mm.yaml" <<YAML
schema-version: 1
project:
  id: 7b1d2f4e-1280-4c1a-9a6f-0e5d3c2b1a28
  name: reproducible-images-live
default-environment: local
target: local
build:
  platforms: [linux/amd64]
stacks:
  app:
    files: [compose.yaml]
modules:
  app:
    path: app
    services:
      web:
        stack: app
    build:
      image: $repository
environments:
  local: {}
YAML
printf 'services:\n  web:\n    image: %s:unused\n' "$repository" >"$project/compose.yaml"
cat >"$project/app/Dockerfile" <<DOCKERFILE
FROM $BASE_IMAGE
RUN mkdir /built && echo built >/built/marker
COPY content.txt /built/content.txt
DOCKERFILE
printf 'first\n' >"$project/app/content.txt"
git -C "$project" init --quiet
git -C "$project" add .
git -C "$project" -c user.name=mm -c user.email=mm@example.invalid commit --quiet -m first

publish() {
  builder=$run-$1
  home=$work/$builder
  mkdir -p "$home"
  chmod 700 "$home"
  builders="$builders $builder"
  HOME=$home docker buildx create --name "$builder" --driver docker-container \
    --driver-opt network=host --driver-opt memory=512m \
    --driver-opt cpu-quota=100000 --use >/dev/null
  shift
  HOME=$home MM_KEY_VAULT=file \
    "$MM_BIN" --root "$project" --mm-home "$home/mm" "$@" build --publish --yes
}

publish first --output json >"$work/first.json" || fail "the first publish failed"
first=$(jq -r '.images[0].digest' "$work/first.json")
case "$first" in
  sha256:*) ;;
  *) fail "the first publish printed no digest" ;;
esac
[ "$(jq -r '.images[0].reused // false' "$work/first.json")" = false ] ||
  fail "the first publish of a new image reported it unchanged"

publish second >"$work/second.txt" || fail "the second publish failed"
grep -F "app:default -> $repository@$first (unchanged)" "$work/second.txt" >/dev/null || {
  cat "$work/second.txt" >&2
  fail "the second publish of the unchanged commit did not keep $first"
}

printf 'second\n' >"$project/app/content.txt"
git -C "$project" -c user.name=mm -c user.email=mm@example.invalid commit --quiet -am second
publish third --output json >"$work/third.json" || fail "the third publish failed"
third=$(jq -r '.images[0].digest' "$work/third.json")
[ "$third" != "$first" ] || fail "a changed module kept the earlier digest"
[ "$(jq -r '.images[0].reused // false' "$work/third.json")" = false ] ||
  fail "a changed module was reported unchanged"

printf 'Unchanged publish kept %s; the changed one published %s.\n' "$first" "$third"
