#!/usr/bin/env bash
set -euo pipefail
unset CDPATH

repo=$(cd "$(dirname "$0")/../.." && pwd -P)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/gemcp-test.XXXXXX")
tmp=$(cd "$tmp" && pwd -P)
trap 'rm -rf -- "$tmp"' EXIT
export COPYFILE_DISABLE=1
export GEMCPCTL_ROOT="$tmp/test deployment" STATE="$tmp/state" LOG="$tmp/log"
root=$GEMCPCTL_ROOT
bin=$tmp/bin
output=$tmp/output
mkdir -p "$bin" "$STATE" "$root/images" "$root/data/auth"
cd "$tmp"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

contains() {
  grep -Fq -- "$2" "$1" || fail "expected $2 in $1"
}

excludes() {
  if grep -Fq -- "$2" "$1"; then fail "unexpected match in $1"; fi
}

sequence() {
  local item last=0 line
  for item in "$@"; do
    line=$(grep -nFx -- "$item" "$LOG" | head -n 1) || fail "missing step $item"
    (( ${line%%:*} > last )) || fail "out of order: $item"
    last=${line%%:*}
  done
}

ctl() {
  "$repo/gemcpctl" "$@" > "$output" 2>&1 || {
    echo "unexpected failure: gemcpctl $1" >&2
    if [[ $1 != info ]]; then cat "$output" >&2; fi
    exit 1
  }
  if [[ $1 != info ]]; then excludes "$output" fixture-secret; fi
}

reject() {
  if "$repo/gemcpctl" "$@" > "$output" 2>&1; then fail "$1 should fail"; fi
  excludes "$output" fixture-secret
}

cat > "$bin/docker" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "docker $*" >> "$LOG"
case "$1" in
  info|pull|tag|load) exit 0 ;;
  network|image) [[ $2 == inspect ]]; exit ;;
  compose) shift ;;
  *) exit 99 ;;
esac
if [[ $1 == version ]]; then exit 0; fi
[[ $1 == --project-directory && $2 == "$GEMCPCTL_ROOT" &&
   $3 == -f && $4 == "$GEMCPCTL_ROOT/compose.yaml" &&
   $5 == --env-file && $6 == "$GEMCPCTL_ROOT/.env" ]] || exit 98
shift 6
echo "compose $*" >> "$LOG"
case "$*" in
  create) ;;
  'up -d')
    echo "images $GEMCP_IMAGE $GEMCP_SANDBOX_IMAGE" >> "$LOG"
    touch "$STATE/gateway" "$STATE/worker" ;;
  'ps --status running -q '*)
    if [[ -e $STATE/ps-error ]]; then exit 1; fi
    if [[ -e $STATE/$5 ]]; then echo "$5-id"; fi ;;
  'stop worker') rm -f "$STATE/worker" ;;
  'start worker')
    if [[ -e $STATE/start-error ]]; then rm "$STATE/start-error"; exit 1; fi
    touch "$STATE/worker" ;;
  'exec -T gateway gemcp healthcheck') test -f "$STATE/gateway" ;;
  'exec -T worker gemcp probe-isolation') test -f "$STATE/worker"; echo isolated ;;
  'exec -T gateway gemcp key show') echo https://mcp.example.com/mcp/fixture-secret ;;
  down) rm -f "$STATE/gateway" "$STATE/worker" ;;
  *) exit 97 ;;
esac
EOF

cat > "$bin/id" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == -u ]]
echo "${TEST_UID:-0}"
EOF
cat > "$bin/uname" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$1" in
  -s) echo Linux ;;
  -m) echo x86_64 ;;
  *) exit 1 ;;
esac
EOF
cat > "$bin/install" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == -d && $2 == -o && $3 == 10001 && $4 == -g && $5 == 10001 && $6 == -m ]]
mkdir -p "$8"
chmod "$7" "$8"
EOF
cat > "$bin/chown" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $* == "-R 10001:10001 $GEMCPCTL_ROOT/data/workspace" && ! -e $STATE/chown-error ]]
EOF
cat > "$bin/stat" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == -c && $2 == %a ]]
/usr/bin/stat -c %a "$3" 2>/dev/null || /usr/bin/stat -f %Lp "$3"
EOF
cat > "$bin/iptables" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $* == '-nL DOCKER-USER' ]]
EOF
cat > "$bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
exit 0
EOF
if ! command -v sha256sum >/dev/null; then
  cat > "$bin/sha256sum" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
exec shasum -a 256 "$@"
EOF
fi
cat > "$root/firewall.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $PWD == "$GEMCPCTL_ROOT" ]]
echo "firewall.sh $*" >> "$LOG"
EOF
chmod +x "$bin/"* "$root/firewall.sh"
export PATH="$bin:$PATH"
[[ $(command -v docker) == "$bin/docker" ]] || fail "missing Docker stub"

cp "$repo/deploy/compose.yaml" "$root/"
cat > "$root/.env" <<'EOF'
GEMCP_DOMAIN=mcp.example.com
GEMCP_IMAGE=gemcp-gateway:old
GEMCP_SANDBOX_IMAGE=gemcp-sandbox:old
GEMCP_EDGE_NETWORK=edge
GEMCP_SANDBOX_NETWORK=sandbox
GEMCP_SANDBOX_SUBNET=172.31.100.0/24
GEMCP_HOST_PUBLIC_IP=203.0.113.10
GEMCP_FORBIDDEN_TARGETS=172.31.100.1:22,169.254.169.254:80
UNUSED=$(touch "$STATE/sourced")
EOF
cat > "$root/manifest.env" <<'EOF'
GEMCP_VERSION=0.3.0
GEMCP_IMAGE=gemcp-gateway:0.3.0
GEMCP_SANDBOX_IMAGE=gemcp-sandbox:0.3.0
GEMCP_GATEWAY_REF=ghcr.io/dailiduzhou/gemcp-gateway:0.3.0
GEMCP_SANDBOX_REF=ghcr.io/dailiduzhou/gemcp-sandbox:0.3.0
GEMCP_IMAGE_TAR=images/gemcp-images.tar
GEMCP_IMAGE_PLATFORM=linux/amd64
UNUSED=$(touch "$STATE/sourced")
EOF
echo fixture-secret > "$root/data/auth/test-key"
chmod 0600 "$root/data/auth/test-key"
cp "$root/.env" "$tmp/env"
cp "$root/manifest.env" "$tmp/manifest"
cp "$root/data/auth/test-key" "$tmp/key"
echo images > "$root/images/gemcp-images.tar"
(cd "$root" && sha256sum manifest.env images/gemcp-images.tar > SHA256SUMS)

unchanged() {
  cmp "$tmp/env" "$root/.env"
  cmp "$tmp/manifest" "$root/manifest.env"
  cmp "$tmp/key" "$root/data/auth/test-key"
  [[ ! -e $STATE/sourced ]] || fail "configuration executed"
}

ctl --help
ctl --version
contains "$output" 0.3.0
TEST_UID=501 reject install
contains "$output" root
ctl check
TEST_UID=501 reject check
contains "$output" 'FAIL: root'
GEMCPCTL_ROOT='' reject uninstall --purge --yes
printf '%s\n' 'GEMCP_DOMAIN=https://bad/path' 'GEMCP_HOST_PUBLIC_IP=300.0.0.1' \
  'GEMCP_FORBIDDEN_TARGETS=10.0.0.1:65536' 'GEMCP_SANDBOX_SUBNET=10.0.0.0/33' >> "$root/.env"
reject check
for var in DOMAIN HOST_PUBLIC_IP FORBIDDEN_TARGETS SANDBOX_SUBNET; do
  contains "$output" "FAIL: GEMCP_$var"
done
cp "$tmp/env" "$root/.env"
mv "$root/SHA256SUMS" "$tmp/sums"
reject check
(cd "$root" && sha256sum manifest.env > SHA256SUMS)
reject check
mv "$tmp/sums" "$root/SHA256SUMS"
echo tampered >> "$root/images/gemcp-images.tar"
reject check
reject install
excludes "$LOG" 'docker load'
echo images > "$root/images/gemcp-images.tar"

: > "$LOG"
ctl install
sequence "docker load -i $root/images/gemcp-images.tar" 'docker image inspect gemcp-gateway:0.3.0' \
  'docker image inspect gemcp-sandbox:0.3.0' 'compose create' 'firewall.sh apply' \
  'compose up -d' 'firewall.sh check' 'firewall.sh install-unit'
contains "$LOG" 'images gemcp-gateway:0.3.0 gemcp-sandbox:0.3.0'
excludes "$LOG" 'docker pull'
for dir in auth run workspace cache; do
  [[ -d $root/data/$dir ]] || fail "missing data/$dir"
  case "$dir" in
    auth|run) mode=700 ;;
    *) mode=755 ;;
  esac
  [[ $(stat -c %a "$root/data/$dir") == "$mode" ]] || fail "wrong mode on $dir"
done
unchanged
ctl install
unchanged

: > "$LOG"
mv "$root/images/gemcp-images.tar" "$tmp/images.tar"
ctl install
for image in gateway sandbox; do
  tag=gemcp-$image:0.3.0
  contains "$LOG" "docker pull ghcr.io/dailiduzhou/$tag"
  contains "$LOG" "docker tag ghcr.io/dailiduzhou/$tag $tag"
done
excludes "$LOG" 'docker load'
unchanged

work=$root/data/workspace
echo original > "$work/file"
: > "$LOG"
ctl upgrade
archives=("$root"/backups/workspace-*.tar.gz)
[[ -f ${archives[0]} ]] || fail "upgrade did not back up workspace"
contains "$output" "${archives[0]}"
sequence 'compose stop worker' 'compose start worker' 'compose up -d' 'firewall.sh check'
excludes "$LOG" 'firewall.sh apply'
excludes "$LOG" 'firewall.sh install-unit'
unchanged
: > "$LOG"
ctl upgrade --no-backup
excludes "$LOG" 'compose stop worker'

ctl doctor
contains "$output" '0 failed'
chmod 0640 "$root/data/auth/test-key"
reject doctor
contains "$output" 'FAIL: private'
chmod 0400 "$root/data/auth/test-key"
rm "$STATE/worker"
reject doctor
contains "$output" 'FAIL: worker running'
TEST_UID=501 ctl info
contains "$output" 'credential'
contains "$output" 'https://mcp.example.com/mcp/fixture-secret'
rm "$STATE/gateway"
ctl info
contains "$output" 'after install'
excludes "$output" fixture-secret
touch "$STATE/gateway"

archive=$tmp/saved/workspace.tar.gz
: > "$LOG"
ctl backup "$archive"
excludes "$LOG" 'compose start worker'
(cd "$tmp/saved" && sha256sum -c workspace.tar.gz.sha256 >/dev/null)
[[ $(tar -tzf "$archive") == $'workspace/\nworkspace/file' ]] || fail "backup scope"
echo changed > "$work/file"
ctl restore "$archive"
[[ ! -e $STATE/worker ]] || fail "restore started a previously stopped worker"
echo changed > "$work/file"
touch "$STATE/worker"
: > "$LOG"
ctl restore "$archive"
sequence 'compose stop worker' 'compose start worker'
contains "$work/file" original
for file in "$root"/data/workspace.prev-*/file; do contains "$file" changed; done
[[ -e $STATE/worker ]] || fail "restore left worker stopped"

# Rejected archives must not even interrupt the worker.
mkdir -p unsafe/workspace
echo evil > unsafe/evil
ln -s ../evil unsafe/workspace/link
(cd unsafe/workspace && tar -czPf "$tmp/parent.tar.gz" ../evil)
tar -czPf "$tmp/absolute.tar.gz" "$tmp/unsafe/evil"
tar -C unsafe -czf "$tmp/link.tar.gz" workspace
rm unsafe/workspace/link
echo file > unsafe/workspace/file
ln unsafe/workspace/file unsafe/workspace/other
tar -C unsafe -czf "$tmp/hardlink.tar.gz" workspace
tar -C unsafe -czPf "$tmp/nested.tar.gz" workspace/../evil
tar -czf "$tmp/empty.tar.gz" -T /dev/null
cp "$archive" corrupt.tar.gz
echo invalid > corrupt.tar.gz.sha256
: > "$LOG"
for name in parent absolute nested link hardlink empty corrupt; do
  reject restore "$tmp/$name.tar.gz"
  contains "$work/file" original
done
excludes "$LOG" 'compose stop worker'

echo retained > "$work/file"
for error in chown start; do
  touch "$STATE/$error-error"
  reject restore "$archive"
  rm -f "$STATE/$error-error"
  contains "$work/file" retained
  [[ -e $STATE/worker ]] || fail "$error failure left worker stopped"
done
touch "$STATE/ps-error"
reject backup "$tmp/unconfirmed.tar.gz"
rm "$STATE/ps-error"
[[ ! -e $tmp/unconfirmed.tar.gz ]] || fail "backup with unknown worker state"
cat > "$bin/tar" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
exit 1
EOF
chmod +x "$bin/tar"
reject backup "$tmp/failed.tar.gz"
rm "$bin/tar"
[[ -e $STATE/worker && ! -e $tmp/failed.tar.gz ]] || fail "backup failure cleanup"

mv "$work" "$tmp/saved-workspace"
: > "$LOG"
ctl upgrade
[[ -d $work ]] || fail "missing workspace after upgrade"
excludes "$LOG" 'compose stop worker'
rmdir "$work"
mv "$tmp/saved-workspace" "$work"

: > "$LOG"
reject uninstall --purge
excludes "$LOG" 'compose down'
unchanged
ctl uninstall
sequence 'docker network inspect sandbox' 'firewall.sh remove' 'firewall.sh uninstall-unit' 'compose down'
unchanged
contains "$work/file" retained
ctl uninstall --purge --yes
[[ ! -e $root/data && -f ${archives[0]} ]] || fail "incorrect purge scope"
cmp "$tmp/env" "$root/.env"
cmp "$tmp/manifest" "$root/manifest.env"

version=$(sed -nE 's/^version = "([^"]+)".*/\1/p' "$repo/Cargo.toml" | head -n 1)
package=$repo/scripts/package.sh
: > "$LOG"
if "$package" --no-build --version wrong --out dist > "$output" 2>&1; then fail "version mismatch"; fi
"$package" --no-build --out dist > "$output"
[[ ! -e dist/gemcp-$version-linux-amd64-offline.tar.gz ]] || fail "unexpected offline archive"
for mode in online offline; do
  if [[ $mode == offline ]]; then
    "$package" --version "$version" --registry example.com/test --image-tar "$tmp/images.tar" --out dist > "$output"
  fi
  name=gemcp-$version-linux-amd64-$mode.tar.gz
  (cd dist && sha256sum -c "$name.sha256" >/dev/null)
  mkdir "$mode"
  tar -xzf "dist/$name" -C "$mode"
  (cd "$mode" && sha256sum -c SHA256SUMS >/dev/null)
  [[ -x $mode/gemcpctl && -x $mode/firewall.sh && -f $mode/compose.yaml &&
     -f $mode/Caddyfile.example && ! -e $mode/.env ]] || fail "bundle layout"
  contains "$mode/manifest.env" "GEMCP_VERSION=$version"
  contains "$mode/.env.example" "GEMCP_IMAGE=gemcp-gateway:$version"
  contains "$mode/.env.example" "GEMCP_SANDBOX_IMAGE=gemcp-sandbox:$version"
done
[[ ! -e online/images ]] || fail "images in online bundle"
cmp "$tmp/images.tar" offline/images/gemcp-images.tar
contains offline/SHA256SUMS images/gemcp-images.tar
contains offline/manifest.env "GEMCP_GATEWAY_REF=example.com/test/gemcp-gateway:$version"
excludes "$LOG" docker
for mode in online offline; do
  cp "$mode/.env.example" "$mode/.env"
  (unset GEMCPCTL_ROOT; "$mode/gemcpctl" check) > "$output" || { cat "$output" >&2; fail "$mode preflight"; }
done
echo "PASS: preflight, install, upgrade, doctor, info, backup, restore, uninstall and both bundles"
