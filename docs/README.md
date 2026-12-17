# HRC runtime documentation

The [operations runbook](operations-runbook.md) covers the running service.
The [invariants](../architecture/INVARIANTS.md) are the rules that bind and
that the code does not show.

## Workflows and operations

| Document | Kind | Code | Grader |
| --- | --- | --- | --- |
| [Architecture boundaries](architecture-overview.md) | guide | | |
| [CLI workflows](cli-reference.md) | guide | | |
| [Development workflow](development-workflow.md) | guide | | |
| [Operations runbook](operations-runbook.md) | guide | | |
| [Fleet deployment](fleet-deployment.md) | guide | | |
| [Atomic CLI installs](atomic-install.md) | guide | | |
| [Verdaccio authority](wave-b-registry.md) | guide | | |
| [State retention](state-retention.md) | guide | | |
| [Scope retirement and registry rebuild](federation-binding-registry-rebuild.md) | guide | | |
| [Isolated daemon smoke](isolated-daemon-smoke-recipe.md) | guide | | |
| [Broker admission smoke](urgent-turn-smoke.md) | guide | | |
| [Verify the restart-self callback](../crates/hrc-native/e2e/n2_restart_self.md) | guide | | |
| [Native workflow tests](../crates/hrc-native/e2e/README.md) | guide | | |
| [CLI workflow tests](../crates/hrc-cli/e2e/README.md) | guide | | |
| [Cardo conformance profile](../conformance/hrc/README.md) | guide | | |
| [Native daemon and turn admission](../crates/hrc-native/README.md) | guide | | |
| [Native CLI maintenance](../crates/hrc-cli/README.md) | guide | | |
| [Per-seat PTY lifecycle](../crates/hrc-pty/README.md) | guide | | |
| [Verification traps](verification-traps.md) | guide | | |
| [Rules and their checks](rule-enforcers.md) | guide | | |
| [Test doubles and producer fixtures](test-doubles.md) | guide | | |
| [Lint and type suppressions](suppression-policy.md) | guide | | |

## Decisions and retained citations

| Document | Kind | Code | Grader |
| --- | --- | --- | --- |
| [Invariants](../architecture/INVARIANTS.md) | decisions | | |
| [Agent enablement ledger](agent-enablement-changelog.md) | record | | |

## Diagrams

| Document | Kind | Code | Grader |
| --- | --- | --- | --- |
| [Session runtime diagram guide](../architecture/diagrams/session-runtime-view/README.md) | guide | | |
| [Session runtime view](../architecture/diagrams/session-runtime-view/session-runtime-view.arris.json) | diagram | | |
| [Seat and taxonomy board guide](../diagrams/README.md) | guide | | |
| [Seat data baseline](../diagrams/seat-data-as-is.arris.json) | diagram | | |
| [Seat data proposed ownership](../diagrams/seat-data-to-be.arris.json) | diagram | | |
| [Seat document](../diagrams/seat-data-document.arris.json) | diagram | | |
| [Seat document with questions](../diagrams/seat-data-document-seat-questions.arris.json) | diagram | | |
| [Seat data model](../diagrams/seat-data-model.arris.json) | diagram | | |
| [Seat data model with questions](../diagrams/seat-data-model-seat-questions.arris.json) | diagram | | |
| [Keyed seat questions](../diagrams/seat-data-question-keyed.arris.json) | diagram | | |
| [Taxonomy subjects](../diagrams/taxonomy-subjects.arris.json) | diagram | | |
| [Taxonomy alternate layout](../diagrams/taxonomy-subjects-inside.arris.json) | diagram | | |
