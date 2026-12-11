# Rule → enforcer

One row per repo rule an agent can break, naming what fails when it does
(docs-are-true §6). `judgment` means nothing fails; the rule is guidance. When a
`judgment` rule is broken again, move it up to a check, type or test rather than
adding prose. Where each gate runs: `pre-commit` (lefthook, blocks the commit),
`pre-push` (lefthook, blocks the push), `check` (`just check`, inside
`just verify-bun`), `test` (`just test`, also inside `just verify-bun`),
`verify` (`just verify`, which also runs after the push on mini, where it
catches but does not block). `just verify` runs no Bun suites (Lance ruling
2026-10-26): it grades architecture records, the Rust crate graph and the
agent-scope fixture copies, and runs the cargo leg only when Rust inputs
changed (`scripts/validation-scope.ts`, `.hookignore-cargo`). The Bun/TS
suites run only by hand, through `just verify-bun`.

## Enforced

| Rule | Enforcer | Runs in |
|---|---|---|
| No secret is committed | `gitleaks protect --staged` | pre-commit |
| A test process never inherits GIT_DIR/GIT_WORK_TREE or a live wrkq locator | `scripts/hermetic-test.ts` + `scripts/lib/hermetic-test-env.ts`; the preload refuses a bypassing run | every test run |
| Every test root registers the preload, runs through the hermetic runner, and sits in one verify tier | `scripts/check-test-hermetic.ts` | check |
| A test double is typed against the production interface it stands in for and type-checks; a new or changed double for a cross-project producer (wrkq ledger, aspd, ghostmux) cites a captured wire fixture | `scripts/check-test-doubles.ts` (ratchet: `scripts/test-double-baseline.json` only goes down); see [test-doubles.md](test-doubles.md) | check |
| HRC source does not import ACP-owned packages | `scripts/check-boundaries.ts` | pre-commit, check |
| Member dependency specifiers match the root `overrides` pin table | `scripts/check-dependency-pins.ts` | pre-commit, check |
| Every bare import is declared in its manifest | `scripts/check-manifest-edges.ts` | pre-commit, check |
| No partial ASP set in bun.lock | `scripts/check-lock-coherence.ts`; `scripts/check-lock-hygiene.ts` | check, install; pre-commit/pre-push (hygiene) |
| `hrc` help/info match the command graph, and each command's flags (scope verbs included) are declared once | architecture: parser, help and info all read the one `crates/hrc-cli/surface.json` (`crates/hrc-cli/src/lib.rs`) | build |
| Public package exports change only with the baseline | `scripts/check-public-surface.ts` | pre-commit, check |
| A lint/type suppression carries `EXCEPTION(T-…)` | `scripts/check-suppressions.ts` | pre-commit, check |
| No credential-class key in an auto-loaded `.env*` | `scripts/check-env-hygiene.ts` | check |
| Test files stay under 1000 lines | `scripts/check-test-source-size.ts --enforce` (`check:test-size`, run by `bun run test`) | test |
| Architecture records are well-formed and projections current | `scripts/check-architecture-records.ts` | pre-commit, pre-push, verify |
| A Rust crate depends only on the crates its layer allows (leaf, library, binary) | `scripts/check-rust-crate-edges.py` | verify |
| The agent-scope conformance fixtures under `conformance/agent-scope/` are byte copies of agent-spaces' canonical files | `scripts/agent-scope-fixtures.py check` (passes with a notice when the sibling checkout is absent) | verify |
| Rust crates are rustfmt- and clippy-clean (`-D warnings`), their tests pass, and the embedded kernel E2Es pass | `just verify` runs `just cargo-check` when a main push touches Rust or shared inputs or the range is ambiguous | post-push verify on mini |
| `just install` refuses tracked modifications | `scripts/install-dirty-guard.ts` | install |
| Only a canonical, pushed release is published | `scripts/publish-local-verdaccio.ts` containment proof | publish |
| A deploy target is contained by origin/main, ahead of the checkout, and reported back by the running process | `_deploy-node` (justfile) | deploy |
| Only authorized seats restart HRC | daemon refusal (T-09861) | runtime |

## Judgment

| Rule | Why no enforcer yet |
|---|---|
| A boundary-moving spec amends every record stating that boundary | `check-architecture-records` grades structure, not shared premises |
| A missing JSON key is not null; name the full path | operator method; `jq -e` tells absent from null |
| Grade a turn from `hrc_events`, not the start response | operator method |
| Snapshot `state.sqlite` with `VACUUM INTO`, never `cp` | operator method |
| Capture `git push`'s own exit status | operator method |
| Read `bun.lock`'s last commit before `just install` | `check-asp-skew --warn` is advisory by design |
| Fleet promotion only through `just deploy-*` | nothing refuses a hand promotion |
| Catalog every maintained page in `docs/README.md` | Fitkit reports uncatalogued pages through `doc-set` |
| Run package tests with `bun run test`, not bare `bun test` | bare `bun test` skips the hermetic runner, but refusing it would break ad-hoc runs (ruling R4, T-10226); revisit if a test writes the live ledger again |
| Run `just doctor` after any `bun install` | no recipe resolves dependencies, so nothing calls the sweep automatically |
