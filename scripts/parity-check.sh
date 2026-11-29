#!/usr/bin/env bash
# Runs the Java image and the Rust image side by side (Compose project payment-rs-check,
# ports 17004 = Java, 17005 = Rust, 17432 = Postgres) against one backend stub, sends both the
# same requests (parity/parity.py) and diffs status, headers, bodies and database rows.
#   scripts/parity-check.sh                  # builds payment-service-rs:local first
#   PARITY_KEEP=1 scripts/parity-check.sh    # leave the stack running afterwards
set -euo pipefail
cd "$(dirname "$0")/.."
export PARITY_WORK="${PARITY_WORK:-$(mktemp -d)}"
compose=(docker compose -f parity/compose.yml -p payment-rs-check)
cleanup() {
  status=$?
  if [[ "${PARITY_KEEP:-0}" != 1 ]]; then
    "${compose[@]}" down -v >/dev/null 2>&1 || true
    rm -rf "$PARITY_WORK"
  fi
  exit $status
}
trap cleanup EXIT
[[ "${PARITY_SKIP_BUILD:-0}" == 1 ]] || docker build -q -t payment-service-rs:local . >/dev/null
"${compose[@]}" down -v >/dev/null 2>&1 || true
scripts/parity-env.sh
"${compose[@]}" up -d --wait >/dev/null 2>&1
set -a; source "$PARITY_WORK/tokens.env"; set +a
python3 -I parity/parity.py "$@"
