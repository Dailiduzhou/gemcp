#!/usr/bin/env bash
# gemcp sandbox egress firewall.
#
# Keeps the sandbox network away from the host, other Docker networks and cloud
# metadata while leaving public internet access intact. Only rules tagged
# "gemcp-sandbox" and the chain GEMCP-SBX are created, checked or removed; no
# other rule on the host is touched.
#
# Usage: firewall.sh show|apply|check|remove|install-unit|uninstall-unit
set -euo pipefail

TAG=gemcp-sandbox
CHAIN=GEMCP-SBX
HERE=$(cd "$(dirname "$0")" && pwd)
ENV_FILE=${GEMCP_ENV_FILE:-$HERE/.env}

# Reads one variable from the .env file without executing the file.
getenv() {
  sed -nE "s/^$1=//p" "$ENV_FILE" | tail -n 1 | tr -d '\r"'
}

die() {
  echo "gemcp-firewall: $*" >&2
  exit 2
}

[ -f "$ENV_FILE" ] || die "$ENV_FILE not found"
NETWORK=$(getenv GEMCP_SANDBOX_NETWORK)
NETWORK=${NETWORK:-gemcp_sandbox}
PUBLIC_IP=$(getenv GEMCP_HOST_PUBLIC_IP)
WORKER=$(getenv GEMCP_WORKER_CONTAINER)
WORKER=${WORKER:-gemcp-worker-1}
PRIVATE_RANGES=10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,100.64.0.0/10,169.254.0.0/16

command_iptables() { command -v iptables >/dev/null || die "iptables is not installed"; iptables "$@"; }
docker_() {
  docker info >/dev/null 2>&1 || die "docker is not reachable"
  docker "$@"
}

network_attr() {
  docker_ network inspect "$NETWORK" --format "$1" 2>/dev/null || die "docker network $NETWORK does not exist; start the sandbox first"
}

subnet() { network_attr '{{range .IPAM.Config}}{{.Subnet}}{{end}}'; }
bridge() { network_attr '{{.Id}}' | cut -c1-12 | sed 's/^/br-/'; }

require_ipv4_subnet() {
  local cidr
  cidr=$(subnet)
  [[ $cidr =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+/[0-9]+$ ]] || die "sandbox network $NETWORK has no IPv4 subnet"
  [[ $(network_attr '{{.EnableIPv6}}') == false ]] || die "sandbox network $NETWORK has IPv6 enabled; gemcp requires IPv6 disabled or equally isolated"
  [[ -n $PUBLIC_IP ]] || die "GEMCP_HOST_PUBLIC_IP is not set in $ENV_FILE"
}

# The rules, as argument lists. Input and forwarded traffic share the source match.
input_rules() {
  echo "-s $SBX -m comment --comment $TAG -j DROP"
}

chain_rules() {
  echo "-i $BRIDGE -o $BRIDGE -j RETURN"
  echo "-d $PRIVATE_RANGES -m comment --comment $TAG -j DROP"
  echo "-d $PUBLIC_IP -m comment --comment $TAG -j DROP"
}

show() {
  require_ipv4_subnet
  local bridge
  bridge=$(bridge)
  SBX=$(subnet)
  echo "sandbox network : $NETWORK"
  echo "sandbox subnet : $SBX"
  echo "bridge         : $bridge"
  echo "host public IP : $PUBLIC_IP"
  echo
  echo "iptables -N $CHAIN"
  echo "-A $CHAIN -i $bridge -o $bridge -j RETURN"
  echo "-A $CHAIN -d $PRIVATE_RANGES -m comment --comment $TAG -j DROP"
  echo "-A $CHAIN -d $PUBLIC_IP -m comment --comment $TAG -j DROP"
  echo "-I INPUT 1 -s $SBX -m comment --comment $TAG -j DROP"
  echo "-I DOCKER-USER 1 -s $SBX -m comment --comment $TAG -j $CHAIN"
}

apply() {
  [ "$(id -u)" -eq 0 ] || die "apply must run as root"
  require_ipv4_subnet
  local bridge
  bridge=$(bridge)
  SBX=$(subnet)
  BRIDGE=$bridge
  command_iptables -nL DOCKER-USER >/dev/null 2>&1 || die "DOCKER-USER chain is missing; is Docker using the iptables backend?"

  if ! command_iptables -nL "$CHAIN" >/dev/null 2>&1; then
    command_iptables -N "$CHAIN"
  fi
  command_iptables -F "$CHAIN"
  local rule
  while read -r rule; do
    # shellcheck disable=SC2086
    command_iptables -A "$CHAIN" $rule
  done < <(chain_rules)
  command_iptables -C DOCKER-USER -s "$SBX" -m comment --comment "$TAG" -j "$CHAIN" 2>/dev/null \
    || command_iptables -I DOCKER-USER 1 -s "$SBX" -m comment --comment "$TAG" -j "$CHAIN"
  while read -r rule; do
    # shellcheck disable=SC2086
    command_iptables -C INPUT $rule 2>/dev/null || command_iptables -I INPUT 1 $rule
  done < <(input_rules)
  echo "gemcp-firewall: rules applied for $SBX (bridge $bridge)"
}

check() {
  local bridge failed=0
  require_ipv4_subnet
  bridge=$(bridge)
  SBX=$(subnet)
  BRIDGE=$bridge
  local rule
  while read -r rule; do
    # shellcheck disable=SC2086
    command_iptables -C INPUT $rule 2>/dev/null || {
      echo "missing INPUT rule: $rule"
      failed=1
    }
  done < <(input_rules)
  command_iptables -C DOCKER-USER -s "$SBX" -m comment --comment "$TAG" -j "$CHAIN" 2>/dev/null || {
    echo "missing DOCKER-USER jump for $SBX"
    failed=1
  }
  while read -r rule; do
    # shellcheck disable=SC2086
    command_iptables -C "$CHAIN" $rule 2>/dev/null || {
      echo "missing $CHAIN rule: $rule"
      failed=1
    }
  done < <(chain_rules)
  if docker_ inspect "$WORKER" >/dev/null 2>&1; then
    if ! docker_ exec "$WORKER" gemcp probe-isolation; then
      echo "sandbox $WORKER can reach a forbidden target"
      failed=1
    fi
  else
    echo "sandbox container $WORKER is not running"
    failed=1
  fi
  [ "$failed" -eq 0 ] && echo "gemcp-firewall: isolation verified for $SBX"
  return "$failed"
}

remove() {
  [ "$(id -u)" -eq 0 ] || die "remove must run as root"
  docker_ network inspect "$NETWORK" >/dev/null 2>&1 || die "docker network $NETWORK does not exist"
  SBX=$(subnet)
  command_iptables -D DOCKER-USER -s "$SBX" -m comment --comment "$TAG" -j "$CHAIN" 2>/dev/null || true
  local rule
  while read -r rule; do
    # shellcheck disable=SC2086
    command_iptables -D INPUT $rule 2>/dev/null || true
  done < <(input_rules)
  if command_iptables -nL "$CHAIN" >/dev/null 2>&1; then
    command_iptables -F "$CHAIN"
    command_iptables -X "$CHAIN"
  fi
  echo "gemcp-firewall: rules removed for $SBX"
}

UNIT=/etc/systemd/system/gemcp-firewall.service

install_unit() {
  [ "$(id -u)" -eq 0 ] || die "install-unit must run as root"
  command -v systemctl >/dev/null || die "systemctl is not available"
  cat > "$UNIT" <<EOF
[Unit]
Description=gemcp sandbox egress firewall rules
After=docker.service
Requires=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=$HERE/firewall.sh apply
ExecStop=$HERE/firewall.sh remove

[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload
  systemctl enable gemcp-firewall.service >/dev/null
  echo "gemcp-firewall: installed and enabled $UNIT"
}

uninstall_unit() {
  [ "$(id -u)" -eq 0 ] || die "uninstall-unit must run as root"
  systemctl disable gemcp-firewall.service >/dev/null 2>&1 || true
  rm -f "$UNIT"
  systemctl daemon-reload
  echo "gemcp-firewall: removed $UNIT"
}

case "${1:-}" in
  show) show ;;
  apply) apply ;;
  check) check ;;
  remove) remove ;;
  install-unit) install_unit ;;
  uninstall-unit) uninstall_unit ;;
  *)
    echo "Usage: $0 show|apply|check|remove|install-unit|uninstall-unit" >&2
    exit 2
    ;;
esac
