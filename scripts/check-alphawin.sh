#!/usr/bin/env bash
# Checks alphawin after a deploy, from max3, for the faults only Windows has had.
# `check-alphawin.sh games` only lists what counts as someone playing.
# `check-alphawin.sh windows <ISO time>` only lists terminal windows opened since.
# Exit 0: everything that ran passed. Exit 1: something is broken; the line says what.
#
#   seat      One test seat starts on alphawin from here and finishes a turn, and
#             no terminal window opens on the desktop. This covers the peer port,
#             the worktree lookup HRC does only for seats named after a task, and
#             the hidden console a seat's broker needs.
#   terminal  A terminal on alphawin opens on a seat on max3, and reconnects, with
#             no key pressed.
#
# Lance allowed one named test seat there, for this check only (2026-12-25). It
# never starts while someone is playing: that half is then skipped, and the last
# line says so. Voxelworld is open there nearly all the time and reports how long
# ago a person last touched it, so it counts only when that is under five minutes
# or missing. Any other program using the GPU counts, except browsers and the
# desktop, which draw all day.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

seat=agent:clod:project:hrc-runtime:task:T-17454
provision='{"model":"haiku","reasoning_effort":"low"}'
not_games='dwm|explorer|msedge|msedgewebview2|chrome|Discord|voxelworld-next'
idle_enough=300
target="${ASP_SCOPE_REF:?run this from a seat on max3}"
target_lane="${HRC_SESSION_REF##*/lane:}"

work="$(mktemp -d "${SCRATCH:-${TMPDIR:-/tmp}}/check-alphawin.XXXXXX")"
remote="praesidium/var/scratch/hrc-runtime/$(basename "$work")"
win() { ssh -n -q -o BatchMode=yes -o ConnectTimeout=10 alphawin "$1" | tr -d '\r'; }
cleanup() {
  win "Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $remote" || true
  rm -rf "$work"
}
trap cleanup EXIT

# pmon's columns: gpu, pid, type, sm, mem, enc, dec, jpg, ofa, command.
games() {
  local load idle
  load="$(win 'nvidia-smi pmon -c 1')" || return 1
  grep -q '^# gpu' <<<"$load" || return 1
  awk -v skip="^(${not_games})([.]|\$)" '$1 !~ /^#/ && $4 + 0 >= 5 && $10 !~ skip { print $10 " at " $4 "% of the GPU" }' <<<"$load"
  # Each running copy is <link>\game\voxelworld-next.exe, and <link> is its root.
  idle="$(win "Get-Process voxelworld-next -ErrorAction SilentlyContinue | ForEach-Object {
    \$window = cardo --root (Split-Path (Split-Path \$_.Path)) voxelworld op world.window '{}' 2>\$null | Out-String
    if (\$window -match '\"idle_seconds\": ?([0-9]+)') { \$Matches[1] } else { 'unknown' } }; exit 0")" || return 1
  awk -v enough="$idle_enough" 'NF && ($1 == "unknown" || $1 + 0 < enough) { print "voxelworld, last touched " $1 " s ago" }' <<<"$idle"
}

# A console program started without a hidden console is handed to Windows
# Terminal, which leaves one of these running for as long as the program lives.
windows() {
  win "Get-CimInstance Win32_Process -Filter \"Name='WindowsTerminal.exe' OR Name='OpenConsole.exe'\" | Where-Object { \$_.CreationDate -ge [datetime]'$1' -and (\$_.Name -eq 'WindowsTerminal.exe' -or \$_.CommandLine -match '-Embedding') } | ForEach-Object { \$_.Name + ' ' + \$_.ProcessId }"
}

seat_row() { prae seat get "$seat" --json | jq -c '.result.payload'; }

check_seat() {
  local playing since row before='' answer opened
  playing="$(games)" || { echo 'could not read what is using the GPU on alphawin'; return 1; }
  if [[ -n "$playing" ]]; then
    echo "someone may be playing: ${playing//$'\n'/, }"
    return 3
  fi
  since="$(win "(Get-Date).ToString('o')")"

  # Retirement ends the seat hours after its last turn. Until then, restart it.
  if row="$(seat_row 2>/dev/null)"; then before="$(jq -r '.runtimeId // ""' <<<"$row")"; fi
  if [[ -n "$before" ]]; then
    answer="$(prae op call seat-restart.cold --json \
      --args "$(jq -nc --arg seat "$seat" --argjson provision "$provision" '{seat:$seat,provision:$provision,force:true}')" 2>&1)" ||
      { echo "restart refused: ${answer}"; return 1; }
  else
    answer="$(prae seat summon "$seat" --node alphawin --no-viewer --provision "$provision" --json \
      -m 'Automatic check after a deploy. Reply with the single word ok, use no tools, and stop.' 2>&1)" ||
      { echo "start refused: ${answer}"; return 1; }
  fi

  # The new runtime has to come up on alphawin and finish its first turn.
  local deadline=$((SECONDS + 90))
  while :; do
    row="$(seat_row 2>/dev/null)" || row='{}'
    if jq -e --arg before "$before" '.node == "alphawin" and .runtimeId != null and .runtimeId != $before
        and .runtimeStatus == "ready" and .contextReading != null' <<<"$row" >/dev/null; then break; fi
    (( SECONDS < deadline )) || { echo "no finished turn in 90 s: $(jq -c '{node,runtimeId,runtimeStatus,contextReading}' <<<"$row")"; return 1; }
    sleep 1
  done

  opened="$(windows "$since")"
  [[ -z "$opened" ]] || { echo "a terminal window opened on the desktop: ${opened//$'\n'/, }"; return 1; }
  jq -r '"started \(.runtimeId), finished a turn, no window opened"' <<<"$row"
}

check_terminal() {
  win "New-Item -ItemType Directory -Force $remote | Out-Null"
  scp -q -o BatchMode=yes scripts/alphawin-attach.ts "alphawin:$remote/"
  win "bun $remote/alphawin-attach.ts praesidium/var/hrc-owner/hrc-runtime-current/bin/hrc-pty.exe '$target' '$target_lane'; exit \$LASTEXITCODE"
}

case "${1:-}" in
  games) games; exit ;;
  windows) windows "$2"; exit ;;
esac

check_seat > "$work/seat" 2>&1 & seat_pid=$!
check_terminal > "$work/terminal" 2>&1 & terminal_pid=$!
seat_rc=0; wait "$seat_pid" || seat_rc=$?
terminal_rc=0; wait "$terminal_pid" || terminal_rc=$?

report() {
  local word=FAILED
  case "$2" in 0) word=ok ;; 3) word=SKIPPED ;; esac
  sed "s/^/[check-alphawin] $1 $word: /" "$work/$1"
}
report seat "$seat_rc"
report terminal "$terminal_rc"
if (( terminal_rc != 0 || (seat_rc != 0 && seat_rc != 3) )); then exit 1; fi
if (( seat_rc == 3 )); then
  echo '[check-alphawin] HALF CHECKED: run `just check-alphawin` again when nobody is playing'
fi
