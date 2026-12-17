## hrc-runtime

HRC owns harness runtime lifecycle, event normalization, session and run state,
and the `hrc` CLI. Use Bun and the repo's `just` recipes.
Start with the [docs index](docs/README.md). Read the
[invariants](architecture/INVARIANTS.md) before changing behavior.

## Build & deploy

Read `~/praesidium/build_deploy_guide.md` before building, installing, or
promoting anything in agent-spaces, hrc-runtime, or agent-control-plane. It is
the agent digest of the published references `/a/hrc-build-deploy-guide` and
`/a/asp-hrc-acp-dev-guide` on the taskboard.

- Push before canonical `just publish`. Record build, publish, install, and
  activation separately. [Atomic install](docs/atomic-install.md)
- Ask `mable@<project>:primary` to restart if you lack restart authority. To
  activate a daemon change on max3, push it and ask Mable for `just deploy-max3`.
  After activation, use `prae node get --json` on the owner node to verify
  `result.status.release.runningEqualsInstalled` and the expected
  `result.status.release.hrcBuild.sourceCommit`.
  [Restart doctrine](docs/operations-runbook.md#restart-doctrine)
- Published ASP changes reach an HRC release through `just pull-deps`. Before
  installing, verify the intended ASP tuple in `bun.lock` and read
  `git log -1 -- bun.lock`. Do not hand-edit synced package manifests or
  publish individual packages.
- Never "fix" an ACP lag from this repo.
- Fleet promotion is `just deploy-max3` / `just deploy-fleet` /
  `just fleet-status`, never by hand; parity is measured in sourceCommit, never setVersion
  ([docs/fleet-deployment.md](docs/fleet-deployment.md)).

## Validation

- Run `just verify` before landing. Run `just verify-bun` only when your change
  touches Bun or TypeScript code.
- `bun run build` before `bun run typecheck` (TypeScript project references).
- Tests must not assert the other repo's behavior
  ([repo boundaries](docs/development-workflow.md#repo-boundaries)).
- Before citing any verification, ask what it would print if the thing checked
  were absent. Known commands that answer confidently while checking nothing
  (missing JSON keys, SQL `LIKE` wildcards, piped `git push`, torn `cp` of the
  WAL state DB, heartbeat columns, start responses):
  [docs/verification-traps.md](docs/verification-traps.md).

## Inspecting live HRC through the kernel

Read seats, runtimes and annotations through `prae seat`, `prae runtime` and
`prae ext list` in `praesidium:praesidium`.
[Kernel inspection contract](docs/operations-runbook.md#kernel-inspection-contract)

`hrc runtime list`, `/v1/status`, `/v1/runtimes` and `runtimes/inspect` scan the
whole daemon table under the store mutex. Use the Praesidium document for
routine observation to avoid delaying mail and turns.

## Runtime gotchas

- Grade a turn from `hrc_events` (`turn.message`, `turn.completed`), never
  from the start response or the kernel projection.
- This is a shared worktree with several agents landing at once: capture
  `git push` status unpiped and confirm `git status -sb` shows no `ahead`.
