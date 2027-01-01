# Atomic HRC CLI installs

`just install` prepares a complete HRC runtime image away from the checkout and
cuts the installed commands over only after dependency installation, build, the
native binary probes and the release shape check succeed. It selects a local release candidate. The
separate `just publish` command later proves and publishes that selected
candidate.

## Dirty-worktree guard

An ordinary main-checkout install builds the committed `HEAD` snapshot, not the
working tree. Before any
policy is computed or anything is built, `just install` runs
`scripts/install-dirty-guard.ts`, which refuses (exit 1, nothing built) when
`git status --porcelain=v1 --untracked-files=no` reports tracked modifications
to SOURCE, listing every refused path. Untracked files are ignored: the install
never packs them and scratch files in a checkout are normal. Pass
`allow-dirty=1` to install the committed `HEAD` while source edits are present;
it does not put those edits in the release (`just install-dev` builds the
working tree):

```bash
just install                 # refuses if tracked source files are modified
just install allow-dirty=1   # bypasses the guard; candidate bytes still come from HEAD
```

### What counts as source

`scripts/lib/install-source-scope.ts` owns the cut, and it is a cut on what the
install can actually consume. Everything is source except the two categories
below, which no build step reads, no package packs, and no installed command
changes with:

- anything under `docs/` or `architecture/` (prose and diagrams, which
  `just install` never reads);
- any file with a documentation extension (`.md`, `.markdown`, `.html`, `.htm`,
  `.txt`) wherever it sits, including beside the code it describes.

The classifier fails closed: a new top-level directory, a plist, a workflow file,
a dotfile at the root are all source until someone decides otherwise. Dirty
documentation paths are still printed on the way past, so a gate that passed says
what it looked at rather than passing silently.

The gates used to refuse over any dirty path at all. That is broader than the
proposition they defend — "the bytes being built and published are bytes someone
committed" — which an edit to `docs/operations-runbook.md` cannot falsify. The
refusal bought nothing and cost the operator either a stash of unrelated writing
or an `allow-dirty=1` that switches the guard off for the code too.

No exclusion list is needed beyond that, because the install churns no tracked
file: its output is untracked or ignored (`dist/`, `node_modules/`,
`asp_modules/`, `asp-lock.json`), and it runs `bun install --frozen-lockfile`
so `bun.lock` is never advanced. Canonical publication stages package copies
outside the selected release and never rewrites a release manifest or package
manifest.

The guard is not the canonical-publication check. `just publish`, not local
installation, freshly proves a clean source and `origin/main` containment
before it can write the registry. The linked-worktree path remains an explicitly
noncanonical worktree-tag publication path.

Install options are `name=value` tokens (`no-sync=1`, `force-sync=1`,
`force-link=1`, `allow-dirty=1`) accepted in any order. `just` recipe arguments
are positional, so the recipe forwards them opaquely and
`scripts/install-options.ts` parses them by name; an unrecognized token is an
error rather than a silently mis-assigned option. The two sync options change
only the policy line the recipe prints: an HRC install never pulls dependencies.

## Installed layout

The active commands use one stable indirection:

```text
~/.bun/bin/{hrc,rusthrc}
  -> ~/.bun/install/hrc-runtime-current/bin/rusthrc
  -> ~/.bun/install/hrc-runtime-releases/release-*/bin/rusthrc
```

Each release directory contains its own source snapshot, workspace packages,
build outputs, `node_modules`, and `praesidium-release.json`. A prepared release
is selected only when it holds `bin/rusthrc`, `bin/hrc-pty` and `node_modules`
(`RELEASE_SHAPE` in `scripts/atomic-install.ts`) plus a valid manifest; no
TypeScript package directory is required. That manifest
records the release ID, the HRC build tuple (`hrcBuild`), the name and installed
version of each ASP contract package (`aspContracts`), and the installation
time. Cutover is refused unless the HRC tuple validates and `aspContracts` lists
exactly the packages in `ASP_CONTRACT_PACKAGE_NAMES`. The
checkout's dependency graph is not removed or rewritten by a main-checkout
install. The final rename of `hrc-runtime-current` changes both CLI names
together. There is no Bun CLI in the release: install no longer links a global
`hrc-cli` package, and removes the one earlier installs created
(`global/node_modules/hrc-cli -> hrc-runtime-current/packages/hrc-cli`). No
install creates or removes `hrcchat`, `hrcmail`, `hrc-desktop-hook` or
`hrc-viewer`; their packages are deleted, so any such link left in `~/.bun/bin`
is dead.

Main-checkout atomic installs are local release selection. They archive the
committed `HEAD`, mint a seven-field `praesidiumBuild` tuple, and atomically
select the result without contacting Verdaccio. `just publish` acquires the
same lock, captures the selected manifest, proves its tuple's source equals
checkout `HEAD` and is contained by a freshly fetched `origin/main`, stages
package copies outside the release, and reads cache-bypassed registry tarballs
after publication. It refuses name/version replacement and rechecks that the
selected release has not changed. Linked-worktree publication remains explicitly
noncanonical.

Before preparing, every install points `hrc` and `rusthrc` at
`hrc-runtime-current/bin/rusthrc`, whatever they named before (a Bun
`packages/hrc-cli` entrypoint of an older release included). If
`hrc-runtime-current` does not exist yet, it starts at the checkout until the
cutover replaces it. A failure at any point before the final rename leaves the
previous command surface usable.

## Concurrency contract

All HRC installs on the machine serialize through:

```text
~/.bun/install/hrc-runtime-install.lock/
```

A second install or selected-release publication fails immediately with an
`install already in progress`
diagnostic that includes the owner PID, source root, and start time. It never
mutates the release under preparation or the active links. This guarantee also
covers linked-worktree installs, even though their default policy leaves global
wrappers unchanged.

If an installer is killed hard, confirm no `scripts/atomic-install.ts` process
with the recorded PID is running before removing that exact lock directory and
retrying. A stale lock blocks installation but does not affect the selected
release.

## Failure and rollback behavior

- Dependency, build, or smoke failure deletes only the incomplete
  uniquely named release and leaves `hrc-runtime-current` unchanged.
- `bin/rusthrc --help` and `bin/hrc-pty version` run from the prepared image before cutover.
- Old releases are not retained (T-10024). After the cutover, install deletes
  every `release-*` directory except the new current one and the one the
  running daemon reports in `hrc server status`, plus every release held by a
  live process (cwd, open manifest/binary, or argv), found by the generic
  live-holder probe; unavailable evidence prevents pruning. Only install
  prunes: the native daemon has no startup release prune, so when
  `hrc server status` gives no answer the old releases stay until the next
  install. The embedded kernel shares rusthrc's lifetime and release.
  Rollback is a reinstall of a known-good commit.
- Rust staging builds `rusthrc` and `hrc-pty` through `scripts/lib/native-release.ts`.
  The historical T-12019 separate-kernel bootstrap gate retired with T-12141:
  projection and owner now ship in one binary. Startup catch-up is visible in
  `ingest.status`, not an install gate.
- A daemon restart is still required after `just install` when server code has
  changed; the running process does not reload merely because the CLI link moved.
- After the cutover, install reads the store schema through the new release's
  `rusthrc store state` (read-only, no store lock). `pending` prints the armed
  window: the migrations the next boot applies and the direct-open commands
  (`hrc monitor show/watch/wait`) that refuse until `hrc server restart`.
  `current` prints one quiet line; `ahead` says the store came from a newer
  release, which this release's daemon refuses at boot.

## Observable release identity

An atomic daemon reads its colocated `praesidium-release.json` once at startup
and fails closed if the manifest is missing or malformed. `hrc server status`
reports that captured HRC/ASP identity and recomputes
`runningEqualsInstalled` on every read:

- `true` means the running daemon came from the release currently selected by
  `hrc-runtime-current`.
- `false` means a newer release was installed after this process started (or
  the installed link cannot be resolved).
- A daemon started directly from a source checkout reports `mode: unmanaged`
  explicitly and never claims equality with an atomic installed release.

The deterministic concurrency harness is
`scripts/atomic-install-live-harness.test.ts`. It repeatedly invokes the stable
installed CLI while a new release intentionally has no dependencies yet, then
checks failed-preparation, incomplete-release refusal and concurrent-installer
behavior, with fixture releases built from `RELEASE_SHAPE`.
