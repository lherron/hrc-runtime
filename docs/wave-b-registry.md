# Verdaccio single-authority contract

Mini is the sole authority for shared releases. The hrcdev guest has a
separate loopback registry for isolated work.

## Authority and topology

Praesidium repositories exchange ASP, HRC, ACP, and wrkq boundary packages as
immutable versions through one canonical registry:

```text
http://mini:4873/
```

Mini hosts the shared Verdaccio service and writable package store. The service
is operationally owned by `svc`. Every consumer and publisher on `svc`,
`max3` and `delta` uses the canonical mini endpoint; no independent registry is an
authorized source or publish target.

Physical co-hosting does not change logical-node identity. Never infer HRC node
identity from the registry hostname, URL, or network address.

Uplinks remain disabled for Praesidium boundary packages. Missing boundary
packages fail closed instead of silently resolving different content from the
public npm registry.

## Publication and consumption

Publisher repositories create coherent timestamped development snapshots:

- agent-spaces publishes one version across the complete ASP package set;
- hrc-runtime publishes one version across its HRC package set;
- wrkq publishes the corresponding immutable `@wrkq/client` version;
- agent-control-plane publishes its ACP package set.

Publish each coherent set once to mini. HRC’s checkout-local `.npmrc`,
publisher default, and sync default select `http://mini:4873/`. Publication
credentials remain in user configuration and must never be committed.

There is no exact-store mirroring, cross-store reconciliation, or historical
equivalence gate. A pushed lock is satisfiable when its immutable package
versions exist in the canonical mini store. Do not rerun a
timestamp-generating producer install merely to create a second copy on
another node.

For HRC fleet deployment, push the producer commit first. The max3 lane
installs the selected release, restarts the daemon, and checks the running
source commit and `runningEqualsInstalled` before publishing. Consumers then
pin the exact versions in their locks, push those changes, install from the
pushed locks and verify their own services after activation. See the
[fleet deployment guide](fleet-deployment.md).

The repository-owned publication commands enforce package-set coherence and
safe packed manifests:

```bash
just install
just publish dry-run=1
just publish
```

For HRC, `just install` selects a local atomic release and does not write the
registry. Only max3's `just publish` may advance the canonical HRC `latest`
tuple; its selected release must be pushed and contained by `origin/main`.
Linked worktrees retain their isolated `worktree` channel. The svc, hrcdev,
alphawin and delta deployment lanes (`just _deploy-node … no-publish`) consume
explicit HRC targets and do not publish the shared tuple.

## Publish containment: hrcdev

`hrcdev` — the Tart macOS guest hosted on max3 — is NOT an authorized publisher
to mini. It is a disposable node that gets rebuilt and broken deliberately, so
nothing it mints may become a version the rest of the fleet installs. Its
publishes go to its own Verdaccio at `http://127.0.0.1:4873/`.

Containment is enforced at the publish boundary, not by environment. The guest's
supervisor plist declares `VERDACCIO_REGISTRY=http://127.0.0.1:4873/`, but that
value stops at the harness broker and never reaches an agent shell, so every
seat on the guest published straight to mini (T-07959; the T-07958 verification
deploy minted 11 guest-built packages as `0.1.0-dev.20260903203541 --tag latest`
on mini before this was found). `scripts/lib/publish-containment.ts` therefore
resolves the local `nodeId` — running daemon, else the declared `nodeId` in the
federation config, else the hostname — and refuses a non-loopback publish from a
contained node before anything touches the registry.

There is no override flag. `just deploy-hrcdev` names the loopback registry
explicitly for the guest-side install. An agent or operator publishing a
noncanonical worktree package set on the guest passes it the same way:

```bash
VERDACCIO_REGISTRY=http://127.0.0.1:4873/ just publish-worktree
```

Only an operator can change the guest’s role. A change to the declared
`nodeId` in the federation config requires an authorized restart because
the running daemon takes precedence over the file.

## Canonical service supervision

The canonical source for mini's logout- and reboot-durable service is:

```text
launchd/com.praesidium.verdaccio.plist
```

It is a system-domain LaunchDaemon with label
`com.praesidium.verdaccio`, running as `lherron:staff`. The installed path is:

```text
/Library/LaunchDaemons/com.praesidium.verdaccio.plist
```

The service uses mini's existing config, auth, and storage:

```text
/Users/lherron/.config/verdaccio/config.yaml
/Users/lherron/.config/verdaccio/htpasswd
/Users/lherron/.local/share/verdaccio/storage
```

The plist sets `VERDACCIO_PUBLIC_URL=http://mini:4873`, so package metadata and
tarball URLs advertise the canonical network endpoint instead of loopback.

The system job replaced the earlier GUI LaunchAgent
`gui/501/com.lherron.verdaccio`; that agent and its plist are gone. Installing
or modifying the system-domain LaunchDaemon requires root and is an operator
action on mini: validate the edited source with `plutil -lint` before installing
it, and confirm health with the checks below afterwards.

## Verification

Verify the canonical endpoint from `svc`, `max3` and `delta`:

```bash
curl -fsS http://mini:4873/-/ping
npm view <package>@<exact-version> version \
  --registry http://mini:4873/
# In an isolated checkout outside the shared development workspace
bun install --frozen-lockfile
```

For existing packages, verify metadata and tarball URLs name `mini:4873` and
never loopback. Preserve and compare the complete pre-cutover and post-cutover
dist-tag maps. An authenticated throwaway publish/view/unpublish round-trip is
the publish-authority proof; use user-scoped credentials without printing them.

For runtime-affecting dependency changes, follow installation with the owning
service restart and real status readback. A successful registry query or build
does not prove the daemon is running the selected package release.

## Max3 retirement and recovery

The max3 Verdaccio service and global installation were retired on 2026-07-23.
Its cold recovery archive (`var/backups/verdaccio-retired/20260723T201530Z/`)
is no longer present on max3 or mini (checked 2026-11-25). The archive was
recovery evidence only: it was never imported into mini, compared for
historical equivalence, or used as an automatic fallback registry.

TrueNAS backup is explicitly deferred. Until that work lands, the live
canonical store exists only on mini's local disk. Lance accepts the temporary
risk that loss of that disk loses it. Do not claim remote backup durability
that has not been implemented and verified.
