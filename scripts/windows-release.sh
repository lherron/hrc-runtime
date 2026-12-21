#!/usr/bin/env bash
# max3 driver. stdout of build is the absolute path of a verified-source archive.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/hrc-cli-path.sh
fail() { echo "alphawin: $*" >&2; exit 1; }
scratch="${SCRATCH:-$HOME/praesidium/var/scratch/hrc-runtime/primary}"
asp_repo="$HOME/praesidium/agent-spaces"
CONPTY_NUGET_VERSION="1.25.261218001"
conpty_cache="${HRC_CONPTY_CACHE:-$HOME/praesidium/var/cache/hrc-runtime/conpty}"

fetch_conpty() (
  set -euo pipefail
  local dir="$conpty_cache/$CONPTY_NUGET_VERSION"
  local dll="$dir/conpty.dll" exe="$dir/OpenConsole.exe"
  if [[ -s "$dll" && -s "$exe" ]]; then
    printf '%s\n' "$dir"
    return 0
  fi
  mkdir -p "$conpty_cache"
  local tmp pkg url
  tmp="$(mktemp -d "$conpty_cache/.fetch.XXXXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  pkg="$tmp/Microsoft.Windows.Console.ConPTY.$CONPTY_NUGET_VERSION.nupkg"
  url="https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/$CONPTY_NUGET_VERSION/microsoft.windows.console.conpty.$CONPTY_NUGET_VERSION.nupkg"
  curl -fsSL "$url" -o "$pkg" >&2
  unzip -p "$pkg" runtimes/win-x64/native/conpty.dll > "$tmp/conpty.dll"
  unzip -p "$pkg" build/native/runtimes/x64/OpenConsole.exe > "$tmp/OpenConsole.exe"
  [[ -s "$tmp/conpty.dll" && -s "$tmp/OpenConsole.exe" ]] ||
    fail "ConPTY NuGet package $CONPTY_NUGET_VERSION missing x64 binaries"
  mkdir -p "$dir"
  mv -f "$tmp/conpty.dll" "$dll.$$"
  mv -f "$tmp/OpenConsole.exe" "$exe.$$"
  mv -f "$dll.$$" "$dll"
  mv -f "$exe.$$" "$exe"
  printf '%s\n' "$dir"
)

build_windows() (
  set -e
  sha="$1"
  [[ "$sha" =~ ^[a-f0-9]{40}$ ]] || fail "invalid target"
  mkdir -p "$scratch"
  work="$(mktemp -d "$scratch/windows.XXXXXXXX")"
  id="release-$(date -u +%Y%m%dT%H%M%SZ)-${sha:0:12}-${work##*.}"
  out="$work/$id"
  mkdir -p "$work/src" "$out/bin" "$out/keeper"
  remote="$(git remote get-url origin)"
  git archive "$sha" | tar -xf - -C "$work/src"
  cd "$work/src"
  export HRC_SOURCE_COMMIT="$sha" CARGO_TARGET_DIR="$scratch/windows-target"
  # A second build cannot replace one of the three outputs during packaging.
  mkdir "$scratch/windows-build.lock" || fail "Windows build in progress in $scratch"
  trap 'rmdir "$scratch/windows-build.lock"' EXIT
  unset HRC_PTY_BUILD_VT
  conpty_dir="$(fetch_conpty)"
  target=x86_64-pc-windows-msvc
  (cd crates && cargo xwin build --locked --release --target "$target" \
    -p hrc-native -p hrc-pty -p hrc-keeper) >&2
  cp "$CARGO_TARGET_DIR/$target/release/"{rusthrc,hrc-pty,hrc-keeper}.exe "$out/bin/"
  cp "$conpty_dir/"{conpty.dll,OpenConsole.exe} "$out/bin/"
  cp crates/hrc-keeper/{register.ps1,unregister.ps1,control.ps1,logon.xml} "$out/keeper/"
  cp scripts/hrc-owner.ps1 "$out/"
  bun -e '
    import {ASP_CONTRACT_PACKAGE_NAMES} from "./scripts/lib/praesidium-build"
    import {createPraesidiumBuild,timestampVersion} from "./scripts/publish-local-verdaccio"
    const [releaseId, canonicalRemote] = process.argv.slice(1)
    const packages = Bun.JSONC.parse(await Bun.file("bun.lock").text()).packages
    const aspContracts = ASP_CONTRACT_PACKAGE_NAMES.map(name => {
      const spec = packages[name][0]
      if (!spec.startsWith(name+"@")) throw Error("missing pin for "+name)
      return {name,version:spec.slice(name.length+1)}
    })
    const hrcBuild = createPraesidiumBuild({
      canonicalRemote,builtAt:new Date().toISOString(),sourceCommit:process.env.HRC_SOURCE_COMMIT,
      setVersion:timestampVersion(require("./package.json").version,"dev",new Date(),process.env.HRC_SOURCE_COMMIT.slice(0,12))
    })
    console.log(JSON.stringify({schema:1,releaseId,hrcBuild,aspContracts,installedAt:new Date().toISOString()}))
  ' "$id" "$remote" > "$out/praesidium-release.json"
  COPYFILE_DISABLE=1 tar -czf "$work/$id.tar.gz" -C "$out" .
  rm -rf "$work/src" "$out"
  echo "$work/$id.tar.gz"
)

# The transfer has its own directory. Nothing writes into a selected release.
copy_windows() {
  local archive="$1" sha="$2" previous="$3" namespace="$4" dir digest
  [[ "$namespace" == praesidium || "$namespace" =~ ^praesidium-work/hrc-runtime/T-[0-9]+$ ]] ||
    fail "invalid namespace"
  dir="$namespace/var/hrc-owner/incoming/$(basename "$archive" .tar.gz)"
  digest="$(shasum -a 256 "$archive" | cut -d' ' -f1)"
  ssh -o BatchMode=yes alphawin "pwsh.exe -NoProfile -Command \"New-Item -ErrorAction Stop -ItemType Directory $dir | Out-Null\""
  scp -q "$archive" "alphawin:$dir/release.tar.gz"
  scp -q scripts/hrc-owner.ps1 "alphawin:$dir/"
  ssh -o BatchMode=yes alphawin "pwsh.exe -NoProfile -File $dir/hrc-owner.ps1 stage -Namespace $namespace -Archive $dir/release.tar.gz -Digest $digest -Commit $sha $previous"
  ssh -o BatchMode=yes alphawin "pwsh.exe -NoProfile -Command \"Remove-Item -LiteralPath $dir -Recurse -Force\""
}

owner() {
  if [[ "$1" == boot-check ]]; then
    set -- boot-check -Mark "$2"
  fi
  ssh -o BatchMode=yes -o ConnectTimeout=10 alphawin \
    "pwsh.exe -NoProfile -File praesidium/var/hrc-owner/hrc-runtime-current/hrc-owner.ps1 $*" | tr -d '\r'
}

check_conpty() {
  local out
  out="$(ssh -o BatchMode=yes -o ConnectTimeout=10 alphawin \
    'pwsh.exe -NoProfile -Command "Test-Path -LiteralPath praesidium\var\hrc-owner\hrc-runtime-current\bin\conpty.dll -PathType Leaf; Test-Path -LiteralPath praesidium\var\hrc-owner\hrc-runtime-current\bin\OpenConsole.exe -PathType Leaf"' | tr -d '\r')" ||
    fail "could not inspect bundled ConPTY files on alphawin"
  [[ "$out" == $'True\nTrue' ]] ||
    fail "selected alphawin release is missing conpty.dll or OpenConsole.exe (got: ${out//$'\n'/, })"
}

# ASP is a sole service. Only agent-spaces deploys it.
check_aspd() {
  local sha="$1" snapshot="$2" observed
  observed="$(cd "$asp_repo" && just aspd-status-windows alphawin)" ||
    fail 'agent-spaces: just aspd-status-windows alphawin failed'
  if ! jq -e --arg sha "$sha" '.ok == true and .runningEqualsSelected == true and
    .keeperOwned == true and .stopped == false and .sourceCommit == $sha' <<<"$observed" >/dev/null ||
    ! jq -e --arg sha "$sha" '.status.api.aspd | .reachable == true and .release.sourceCommit == $sha' <<<"$snapshot" >/dev/null; then
    fail "ask a Mable primary in agent-spaces for: just aspd-deploy-windows alphawin $sha"
  fi
}

prepare_windows() {
  local sha asp snapshot running installed archive again old namespace="${3:-praesidium}"
  sha="$(set -e; resolve_target . "$1" hrc)"
  snapshot="$(owner status)"
  running="$(jq -er '.status.release.hrcBuild.sourceCommit' <<<"$snapshot")"
  installed="$(jq -er .installed <<<"$snapshot")"
  for old in "$running" "$installed"; do
    if [[ ! "$old" =~ ^[a-f0-9]{40}$ ]] || ! git merge-base --is-ancestor "$old" "$sha"; then
      fail "running or selected revision $old is unknown, ahead or diverged from $sha"
    fi
  done
  asp="$2"
  if [[ "$asp" == current ]]; then
    asp="$(jq -er '.status.api.aspd.release.sourceCommit' <<<"$snapshot")"
  fi
  asp="$(set -e; resolve_target "$asp_repo" "$asp" agent-spaces)"
  check_aspd "$asp" "$snapshot"
  if [[ "$installed" != "$sha" ]]; then
    archive="$(build_windows "$sha")"
    again="$(owner status)"
    jq -e --arg running "$running" --arg installed "$installed" \
      '.status.release.hrcBuild.sourceCommit == $running and .installed == $installed' <<<"$again" >/dev/null ||
      fail 'owner changed while building'
    check_aspd "$asp" "$again"
    copy_windows "$archive" "$sha" "-Previous $installed" "$namespace"
    echo DEPLOY_RESTART_NEEDED=1
  elif [[ "$running" != "$sha" ]] || ! jq -e '.status.release.runningEqualsInstalled == true' <<<"$snapshot" >/dev/null; then
    echo DEPLOY_RESTART_NEEDED=1
  fi
  echo "DEPLOY_TARGET_SHA=$sha"
  echo "DEPLOY_ASPD_SHA=$asp"
}

[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0
case "$1" in
  build) sha="$(set -e; resolve_target . "$2" hrc)"; build_windows "$sha" ;;
  initial)
    sha="$(set -e; resolve_target . "$2" hrc)"
    archive="$(build_windows "$sha")"
    copy_windows "$archive" "$sha" -Initial "${3:-praesidium}" ;;
  prepare) prepare_windows "$2" "$3" ;;
  owner) shift; owner "$@" ;;
  readback)
    owner readback -Commit "$2"
    check_conpty
    check_aspd "$3" "$(owner status)" ;;
  *) fail 'expected build, initial, prepare, owner or readback' ;;
esac
