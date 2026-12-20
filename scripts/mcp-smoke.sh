#!/usr/bin/env bash
set -euo pipefail

if [[ -z ${1:-} ]]; then
    echo 'Usage: mcp-smoke.sh ENDPOINT [curl options...]' >&2
    exit 2
fi
command -v jq >/dev/null || { echo 'mcp-smoke requires jq' >&2; exit 2; }
endpoint=$1
shift
curl_args=("$@" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream')
body=$(mktemp)
trap 'rm -f "$body"' EXIT

fail() {
    printf '%s failed (HTTP %s)\n' "$step" "$status" >&2
    exit 1
}

post() {
    local step=$1 expected=$2 url=$3 payload=$4 check=$5
    local metadata status=000
    # Keep curl diagnostics and response data out of logs, even with verbose flags.
    metadata=$(curl -q -sS --max-time 20 "${curl_args[@]}" \
        --data "$payload" -o "$body" -w '%{http_code} %{content_type}' \
        -- "$url" 2>/dev/null) || {
        [[ $metadata =~ ^[0-9]{3} ]] && status=${metadata:0:3}
        fail
    }
    [[ $metadata =~ ^[0-9]{3} ]] || fail
    status=${metadata:0:3}
    [[ $status == "$expected" ]] || fail
    case "$check" in
        empty) [[ ! -s $body ]] || fail ;;
        status-only) ;;
        *)
            if [[ $step == initialize ]]; then
                [[ $metadata == *application/json* ]] || fail
            fi
            jq -se "length == 1 and (.[0] | $check)" "$body" >/dev/null 2>&1 || fail
            ;;
    esac
    printf '%s OK (HTTP %s)\n' "$step" "$status"
}

post initialize 200 "$endpoint" \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"gemcp-smoke","version":"0.1"},"capabilities":{}}}' \
    '.result.serverInfo.name == "gemcp" and (.result.protocolVersion | type == "string" and length > 0)'
version=$(jq -r '.result.protocolVersion' "$body")
curl_args+=(-H "MCP-Protocol-Version: $version")

post notifications/initialized 202 "$endpoint" \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' empty
list='{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
post tools/list 200 "$endpoint" "$list" \
    '.result.tools | type == "array" and (map(.name) | sort) == ([
        "ping", "workspace_snapshot", "list_files", "search_code", "read_files",
        "write_file", "edit_file", "exec_command", "job_status", "job_cancel", "web_fetch"
    ] | sort)'
post tools/call 200 "$endpoint" \
    '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ping","arguments":{}}}' \
    '.result.content[0].text == "pong" and .result.isError != true'
post tools/call-list-files 200 "$endpoint" \
    '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_files","arguments":{"limit":1}}}' \
    '.result.isError != true and (.result.content | type == "array")'
post invalid-key 401 "${endpoint%/*}/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" "$list" status-only
