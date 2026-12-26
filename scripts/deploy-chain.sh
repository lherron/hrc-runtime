#!/usr/bin/env bash
# Deploys svc, max3, alphawin. Order "migration", for a release that
# carries a store migration, also runs schema-compare.py against each node's
# store before moving to the next. hrcdev is not in the chain while its VM is
# off (Lance, 2026-12-23); when it is back it goes first for a migration and
# after max3 for a code release. delta is not in the chain until its power
# controller is reset (Lance, 2026-12-24); when it is, it goes after max3.
# This runs under macOS /bin/bash 3.2: no ${x^^}, no associative arrays.
set -euo pipefail

if (( $# < 1 || $# > 3 )) || [[ ! "$1" =~ ^[0-9a-f]{40}$ ]] || [[ ! "${3:-code}" =~ ^(code|migration)$ ]]; then
  echo "usage: just deploy-chain <full HRC SHA> [<satellite aspd SHA>|current] [code|migration]" >&2
  exit 2
fi
sha="$1"
satellite_aspd="${2:-current}"
order="${3:-code}"
schema_compare="$HOME/praesidium/var/wrkq-artifacts/T-13059/schema-compare.py"
short="${sha:0:8}"
cd "$(dirname "${BASH_SOURCE[0]}")/.."
export PATH="$HOME/.local/bin:$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

scratch_base="${SCRATCH:-$HOME/praesidium/var/scratch/hrc-runtime/primary}"
lock="$HOME/praesidium/var/run/hrc-runtime-deploy.lock"
mkdir -p "$scratch_base" "$(dirname "$lock")"
logs="$(mktemp -d "$scratch_base/deploy-chain-$short.XXXXXX")"
log="$logs/deploy-chain-$short.log"
echo "deploy-chain logs: $logs"

say() { printf '%s\n' "$*" >> "$log"; }

stop() {
  say "CHAIN_EXIT=$1"
  exit 1
}

aspd_for() {
  if [[ "$satellite_aspd" != current ]]; then
    printf '%s\n' "$satellite_aspd"
    return
  fi
  # Resolve each satellite just before deploying: ASP can move between nodes.
  local short_aspd aspd_repo="$HOME/praesidium/agent-spaces"
  short_aspd="$(just fleet-status 2>/dev/null | awk -v node="$1" '$1 == node && NF >= 8 {print $4; exit}')"
  [[ -n "$short_aspd" ]] || return 1
  git -C "$aspd_repo" fetch -q origin 2>/dev/null
  git -C "$aspd_repo" rev-parse --verify "${short_aspd}^{commit}"
}

locked_deploy() (
  local node="$1" aspd="$2"
  until mkdir "$lock" 2>/dev/null; do sleep 30; done
  trap 'rm -f "$lock/owner"; rmdir "$lock"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  printf 'mable@hrc-runtime:primary %s deploy-%s\n' "$(date -u +%FT%TZ)" "$node" > "$lock/owner" || return 1
  just "deploy-$node" "$sha" "$aspd" force
)

verify=''
for ((attempt=0; attempt<240; attempt++)); do
  # Match headSha in the recent run list: GitHub's --commit filter can lag the
  # listing by ten minutes or more for a run that has already completed.
  verify="$(gh run list --workflow post-push-verify.yml --limit 30 \
    --json headSha,status,conclusion \
    --jq "[.[] | select(.headSha == \"$sha\")][0] | select(. != null) | .status + \":\" + .conclusion" \
    2>/dev/null)" || verify=''
  case "$verify" in
    completed:success) say "VERIFY green $(date -u +%TZ)"; break ;;
    completed:*) say "VERIFY $verify"; stop verify-red ;;
  esac
  sleep 30
done
[[ "$verify" == completed:success ]] || stop verify-timeout

ssh_target() { case "$1" in svc) echo mini ;; *) echo "$1" ;; esac; }

compare_schema() {
  local node="$1" target store='$HOME/praesidium/var/state/hrc/state.sqlite' bin='$HOME/praesidium/var/hrc-owner/bin/rusthrc'
  target="$(ssh_target "$node")"
  if [[ "$node" == delta ]]; then
    bin='$HOME/praesidium/var/hrc-owner/hrc-runtime-current/bin/rusthrc'
  fi
  if [[ "$node" == max3 ]]; then
    python3 "$schema_compare" "$HOME/praesidium/var/state/hrc/state.sqlite" --rusthrc "$HOME/praesidium/var/hrc-owner/bin/rusthrc"
  elif [[ "$node" == alphawin ]]; then
    # pwsh over ssh, starting in the profile folder.
    scp -q -o BatchMode=yes "$schema_compare" "$target:schema-compare-$short.py" || return 2
    ssh -n -o BatchMode=yes "$target" "python schema-compare-$short.py $store --rusthrc \$HOME/praesidium/var/hrc-owner/hrc-runtime-current/bin/rusthrc.exe; \$rc=\$LASTEXITCODE; Remove-Item schema-compare-$short.py; exit \$rc"
  else
    scp -q -o BatchMode=yes "$schema_compare" "$target:/tmp/schema-compare-$short.py" || return 2
    ssh -n -o BatchMode=yes "$target" "python3 /tmp/schema-compare-$short.py $store --rusthrc $bin; rc=\$?; rm -f /tmp/schema-compare-$short.py; exit \$rc"
  fi
}

deploy_node() {
  local node="$1" label aspd rc=0
  label="$(printf '%s' "$node" | tr '[:lower:]' '[:upper:]')"
  if [[ "$node" == max3 ]]; then
    locked_deploy max3 @max3 > "$logs/deploy-max3-$short.log" 2>&1 || rc=$?
  else
    aspd="$(aspd_for "$node")" || stop "$node-aspd-unresolved"
    if [[ "$node" == svc ]]; then
      just deploy-svc "$sha" "$aspd" force > "$logs/deploy-svc-$short.log" 2>&1 || rc=$?
    else
      locked_deploy "$node" "$aspd" > "$logs/deploy-$node-$short.log" 2>&1 || rc=$?
    fi
  fi
  say "${label}_EXIT=$rc"
  if [[ "$node" == alphawin ]]; then
    grep -F '[check-alphawin]' "$logs/deploy-alphawin-$short.log" >> "$log" || true
  fi
  (( rc == 0 )) || stop "$node-failed"
  if [[ "$order" == migration ]]; then
    rc=0
    compare_schema "$node" > "$logs/schema-$node-$short.txt" 2>&1 || rc=$?
    say "${label}_SCHEMA=$rc"
    (( rc == 0 )) || stop "$node-schema-differs"
  fi
}

# alphawin goes last: it is a desktop that may be off, and must not hold up the rest.
for node in svc max3 alphawin; do deploy_node "$node"; done
say "CHAIN_EXIT=done"
