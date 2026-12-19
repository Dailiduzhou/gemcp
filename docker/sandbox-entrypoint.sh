#!/bin/sh
# The cache volume starts empty, so seed the cargo registry mirror config on first start.
set -eu
if [ -n "${GEMCP_CARGO_MIRROR:-}" ] && [ ! -e "${CARGO_HOME}/config.toml" ]; then
  mkdir -p "${CARGO_HOME}"
  cat > "${CARGO_HOME}/config.toml" <<CONFIG
[source.crates-io]
replace-with = "mirror"

[source.mirror]
registry = "${GEMCP_CARGO_MIRROR}"
CONFIG
fi
exec /usr/local/bin/gemcp "$@"
