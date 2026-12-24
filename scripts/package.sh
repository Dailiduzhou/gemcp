#!/usr/bin/env bash
set -euo pipefail
unset CDPATH

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cargo_version=$(sed -nE 's/^version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)
version=$cargo_version
out=dist
registry=ghcr.io/dailiduzhou
image_tar=
build=1
push=0

die() {
  echo "package.sh: $*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: scripts/package.sh [--version V] [--out DIR] [--registry PREFIX]
                          [--no-build | --image-tar FILE] [--push]

Build linux/amd64 online and offline bundles in dist using the Cargo.toml version.
  --no-build        Only package the online bundle
  --image-tar FILE  Package an existing docker save archive instead of building
  --push            Also publish both images (log in to the registry first)
  --registry PREFIX Registry and namespace (default ghcr.io/dailiduzhou)
EOF
}

while (( $# )); do
  case "$1" in
    --version|--out|--registry|--image-tar)
      [[ -n ${2:-} ]] || die "$1 needs a value"
      case "$1" in
        --version) version=$2 ;;
        --out) out=$2 ;;
        --registry) registry=$(printf '%s' "${2%/}" | tr '[:upper:]' '[:lower:]') ;;
        --image-tar) image_tar=$2 ;;
      esac
      shift 2 ;;
    --no-build) build=0; shift ;;
    --push) push=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option: $1" ;;
  esac
done

[[ -n $version && $version == "$cargo_version" ]] || die "version must match Cargo.toml ($cargo_version)"
[[ $registry =~ ^[[:alnum:]][[:alnum:]._:/-]*$ ]] || die "invalid registry prefix"
if (( ! build )) && [[ -n $image_tar || $push == 1 ]]; then
  die "--no-build cannot be combined with --image-tar or --push"
fi
[[ -z $image_tar || -f $image_tar ]] || die "image tar not found"

checksum() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$@"
  else
    shasum -a 256 "$@"
  fi
}

tmp=$(mktemp -d "${TMPDIR:-/tmp}/gemcp-package.XXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
export COPYFILE_DISABLE=1
gateway=gemcp-gateway:$version
sandbox=gemcp-sandbox:$version
stage=$tmp/gemcp-$version
mkdir -p "$stage" "$out"
out=$(cd "$out" && pwd)

if (( build )) && [[ -z $image_tar ]]; then
  image_tar=$tmp/gemcp-images.tar
  (
    cd "$ROOT"
    docker buildx build --platform linux/amd64 --target gateway -t "$gateway" --load .
    docker buildx build --platform linux/amd64 --target sandbox -t "$sandbox" --load .
    docker save -o "$image_tar" "$gateway" "$sandbox"
  )
elif (( push )); then
  docker load -i "$image_tar"
fi

if (( push )); then
  for tag in "$gateway" "$sandbox"; do
    docker tag "$tag" "$registry/$tag"
    docker push "$registry/$tag"
  done
fi

cp "$ROOT/gemcpctl" "$ROOT/deploy/"{compose.yaml,firewall.sh,Caddyfile.example} "$stage/"
chmod 0755 "$stage/gemcpctl" "$stage/firewall.sh"
sed -e "s/^GEMCP_IMAGE=.*/GEMCP_IMAGE=$gateway/" \
    -e "s/^GEMCP_SANDBOX_IMAGE=.*/GEMCP_SANDBOX_IMAGE=$sandbox/" \
    "$ROOT/deploy/.env.example" > "$stage/.env.example"
cat > "$stage/manifest.env" <<EOF
GEMCP_VERSION=$version
GEMCP_IMAGE=$gateway
GEMCP_SANDBOX_IMAGE=$sandbox
GEMCP_GATEWAY_REF=$registry/$gateway
GEMCP_SANDBOX_REF=$registry/$sandbox
GEMCP_IMAGE_TAR=images/gemcp-images.tar
GEMCP_IMAGE_PLATFORM=linux/amd64
EOF

bundle() {
  local name=gemcp-$version-linux-amd64-$1.tar.gz
  (
    cd "$stage"
    find . -type f ! -name SHA256SUMS | LC_ALL=C sort |
      while IFS= read -r file; do checksum "$file"; done > SHA256SUMS
  )
  tar -C "$stage" -czf "$tmp/$name" .
  (cd "$tmp" && checksum "$name" > "$name.sha256")
  mv "$tmp/$name" "$tmp/$name.sha256" "$out/"
  printf 'Created %s\n' "$out/$name" "$out/$name.sha256"
}

bundle online
if [[ -n $image_tar ]]; then
  mkdir "$stage/images"
  cp "$image_tar" "$stage/images/gemcp-images.tar"
  bundle offline
fi
