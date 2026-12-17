/**
 * `just install` builds and publishes whatever is on disk, not what is committed.
 * An install from a dirty worktree therefore ships work nobody has reviewed and
 * cannot be traced back to a commit. This guard refuses that install before any
 * build step runs, unless the caller asks for it with allow-dirty=1.
 *
 * Untracked files are ignored: the install never packs them, and scratch files
 * in a checkout are normal. Only tracked modifications (worktree or index) count.
 *
 * Of those, only SOURCE modifications refuse. A modified `docs/` page or
 * architecture diagram cannot change a byte of what the install builds, packs, or
 * cuts over, so refusing over one bought nothing and cost the operator either a
 * stash of unrelated work or an `allow-dirty=1` that also switches the guard off
 * for the code. `scripts/lib/install-source-scope.ts` owns the cut and fails
 * closed. The dirty documentation paths are still named, so a pass says what it
 * looked at.
 *
 * No exclusion list is needed beyond that. The install's own generated output is
 * untracked or ignored (`dist/`, `node_modules/`, `asp_modules/`,
 * `asp-lock.json`), it installs with `bun install --frozen-lockfile` so
 * `bun.lock` is never advanced, and the publish step's rewrite of each
 * package.json is restored in a `finally` before the recipe returns. A
 * package.json left modified is a failed publish, which is exactly what the
 * guard should refuse.
 */
import { spawnSync } from 'node:child_process'
import { readFileSync, realpathSync } from 'node:fs'
import { join } from 'node:path'

import { environmentWithoutGitOverrides } from 'hrc-core'

import { parseInstallOptions } from './install-options'
import {
  documentationNoticeLine,
  parsePorcelainPaths,
  partitionInstallScope,
} from './lib/install-source-scope'

/**
 * Paths with tracked modifications, from `git status --porcelain=v1 -uno` output.
 * Rename entries report the destination path; untracked and ignored entries are
 * dropped defensively even though `-uno` already excludes them.
 */
export function dirtyTrackedPaths(porcelain: string): string[] {
  return parsePorcelainPaths(porcelain)
}

export function refusalMessage(paths: string[]): string {
  return [
    `[install] refusing to install from a dirty worktree (${paths.length} tracked source ${
      paths.length === 1 ? 'path' : 'paths'
    } modified):`,
    ...paths.map((path) => `  ${path}`),
    '[install] commit or stash these first, or re-run with: just install allow-dirty=1',
  ].join('\n')
}

// An ambient GIT_DIR/GIT_WORK_TREE (a git hook's environment, say) outranks cwd,
// and would silently report some other repository's state as this one's.
function git(
  sourceRoot: string,
  args: string[]
): { status: number; stdout: string; stderr: string } {
  const result = spawnSync('git', args, {
    cwd: sourceRoot,
    encoding: 'utf8',
    env: environmentWithoutGitOverrides(),
  })
  return { status: result.status ?? -1, stdout: result.stdout ?? '', stderr: result.stderr ?? '' }
}

export function readDirtyTrackedPaths(sourceRoot: string): string[] {
  const result = git(sourceRoot, ['status', '--porcelain=v1', '--untracked-files=no'])
  if (result.status !== 0) {
    throw new Error(`git status failed: ${result.stderr || result.stdout}`)
  }
  return dirtyTrackedPaths(result.stdout)
}

/**
 * A main checkout SHARES `.git/config` with every linked worktree, so a bad
 * `core.bare` or `core.worktree` there takes git down for every seat in the
 * repository at once, with nothing but
 * `fatal: this operation must be run in a work tree` to go on.
 *
 * That is not hypothetical: three shared checkouts went down that way in one
 * afternoon (T-07635). The writer is a `git init` that inherited an ambient
 * GIT_DIR from a git hook — GIT_DIR outranks cwd and the directory argument
 * both, so the init lands on the hook's repository and exits 0. Every git
 * command that means one specific repository now runs with
 * `environmentWithoutGitOverrides()`; this guard is the backstop that names the
 * damage if some other tool writes it again.
 */
export type GitConfigOverrides = {
  bare: string | undefined
  worktree: string | undefined
  configPath: string
}

export function readGitConfigOverrides(sourceRoot: string): GitConfigOverrides {
  const read = (key: string): string | undefined => {
    const result = git(sourceRoot, ['config', '--get', key])
    return result.status === 0 ? result.stdout.trim() : undefined
  }
  const commonDir = git(sourceRoot, ['rev-parse', '--path-format=absolute', '--git-common-dir'])
  return {
    bare: read('core.bare'),
    worktree: read('core.worktree'),
    configPath:
      commonDir.status === 0 && commonDir.stdout.trim()
        ? `${commonDir.stdout.trim()}/config`
        : `${sourceRoot}/.git/config`,
  }
}

function realpathOrSelf(path: string): string {
  try {
    return realpathSync(path)
  } catch {
    return path
  }
}

/**
 * The message to refuse with, or undefined when the config is sound. Pure over
 * its inputs so the refusal text is testable without a poisoned repository.
 */
export function gitConfigPoisonMessage(
  overrides: GitConfigOverrides,
  sourceRoot: string
): string | undefined {
  const gitDirFlag = `git --git-dir='${overrides.configPath.replace(/\/config$/, '')}'`
  if (overrides.bare === 'true') {
    return poisonMessage(
      'core.bare = true',
      overrides.configPath,
      `${gitDirFlag} config --unset core.bare`
    )
  }
  // core.worktree is unset in a normal checkout. Set to anything but this
  // checkout's own root, it redirects every seat to a directory that is usually
  // gone by the time anyone notices.
  if (overrides.worktree && realpathOrSelf(overrides.worktree) !== realpathOrSelf(sourceRoot)) {
    return poisonMessage(
      `core.worktree = ${overrides.worktree}`,
      overrides.configPath,
      `${gitDirFlag} config --unset core.worktree`
    )
  }
  return undefined
}

function poisonMessage(setting: string, configPath: string, fix: string): string {
  return [
    "[install] refusing to install: this repository's git config is poisoned.",
    `[install]   ${setting}`,
    `[install]   in ${configPath}`,
    '[install] A main checkout shares that file with every linked worktree, so git is',
    '[install] broken for every seat in this repository ("fatal: this operation must be',
    '[install] run in a work tree").',
    '[install] Cause: a `git init` that inherited an ambient GIT_DIR — a git hook exports',
    '[install] one — re-initialized this repository instead of its own directory (T-07635).',
    `[install] Fix: ${fix}`,
  ].join('\n')
}

/**
 * An install builds and publishes the tree on disk into a shared release lane,
 * so it has to be certain WHICH tree it is grading.
 *
 * `git` answers about the nearest enclosing repository, not about the directory
 * you asked it about. An export lane — `var/install/hrc-dev/tree` is one, made
 * by `git archive` and carrying no `.git` of its own — therefore has every git
 * probe in this guard walk up and answer for an ancestor. Measured: from that
 * tree, `git rev-parse --show-toplevel` reports `~/praesidium`, the praesidium
 * ROOT repo, and `git status --porcelain -uno` reports it clean. The dirty guard
 * and the poison guard both pass on a repository that has nothing to do with the
 * code about to be published.
 *
 * The package.json in that export says `"name": "hrc-runtime"`, exactly like the
 * real checkout, so the tree cannot identify itself. Only the git toplevel
 * separates them.
 *
 * Not gated on allow-dirty: this is misdirection about which tree is being
 * installed, not a decision to install uncommitted work.
 */
export type TreeIdentity = {
  /** `git rev-parse --show-toplevel`; undefined when the tree is in no repository. */
  toplevel: string | undefined
  originUrl: string | undefined
  /** `name` from the tree's OWN root package.json, not from any enclosing repo. */
  packageName: string | undefined
}

export function readTreeIdentity(sourceRoot: string): TreeIdentity {
  const toplevel = git(sourceRoot, ['rev-parse', '--path-format=absolute', '--show-toplevel'])
  const origin = git(sourceRoot, ['config', '--get', 'remote.origin.url'])
  let packageName: string | undefined
  try {
    const parsed: unknown = JSON.parse(readFileSync(join(sourceRoot, 'package.json'), 'utf8'))
    const name =
      parsed !== null && typeof parsed === 'object'
        ? (parsed as Record<string, unknown>)['name']
        : undefined
    if (typeof name === 'string' && name !== '') packageName = name
  } catch {}
  return {
    toplevel: toplevel.status === 0 && toplevel.stdout.trim() ? toplevel.stdout.trim() : undefined,
    originUrl: origin.status === 0 && origin.stdout.trim() ? origin.stdout.trim() : undefined,
    packageName,
  }
}

/** The repository name an `origin` URL points at, sans `.git` suffix. */
export function repoNameFromRemote(url: string): string | undefined {
  const trimmed = url.trim().replace(/\/+$/, '')
  const lastSegment = trimmed.split(/[/:]/).pop()
  if (lastSegment === undefined || lastSegment === '') return undefined
  return lastSegment.replace(/\.git$/, '')
}

/**
 * The message to refuse with, or undefined when the tree is what it claims.
 * Pure over its inputs so every refusal is testable without building an export
 * lane on disk.
 */
export function treeIdentityMessage(
  identity: TreeIdentity,
  sourceRoot: string
): string | undefined {
  if (identity.toplevel === undefined) {
    return identityMessage(
      `${sourceRoot} is not inside any git repository`,
      'An install publishes into a shared release lane and must be traceable to a commit.'
    )
  }
  if (realpathOrSelf(identity.toplevel) !== realpathOrSelf(sourceRoot)) {
    return identityMessage(
      `${sourceRoot} has no .git of its own`,
      `Every git probe in this guard answered for ${identity.toplevel} instead, so the dirty and poison checks graded that repository, not this tree. This is what an export lane (git archive, no .git) looks like — install from the checkout the code is committed in.`
    )
  }
  const remoteRepo =
    identity.originUrl === undefined ? undefined : repoNameFromRemote(identity.originUrl)
  if (remoteRepo === undefined) {
    return identityMessage(
      `${sourceRoot} has no origin remote`,
      'Without one the tree cannot be identified as the repository it claims to be.'
    )
  }
  if (identity.packageName !== undefined && remoteRepo !== identity.packageName) {
    return identityMessage(
      `${sourceRoot} declares package "${identity.packageName}" but sits in repository "${remoteRepo}"`,
      `origin is ${identity.originUrl}. A tree whose package and repository disagree is the wrong tree for this install.`
    )
  }
  return undefined
}

function identityMessage(finding: string, detail: string): string {
  return [
    '[install] refusing to install: cannot establish which tree is being installed.',
    `[install]   ${finding}`,
    `[install] ${detail}`,
  ].join('\n')
}

function parseCli(argv: string[]): { allowDirty: boolean; sourceRoot: string } {
  let sourceRoot = process.cwd()
  const tokens: string[] = []
  for (const arg of argv) {
    if (arg.startsWith('--source-root=')) sourceRoot = arg.slice('--source-root='.length)
    else tokens.push(arg)
  }
  // The other install options belong to the policy step; parsing them here only
  // rejects a typo in the same breath as the guard rather than one step later.
  return { allowDirty: parseInstallOptions(tokens).allowDirty, sourceRoot }
}

if (import.meta.main) {
  const options = parseCli(process.argv.slice(2))
  // Before the dirty check, which would otherwise fail on a poisoned config with
  // git's bare "must be run in a work tree" and no idea what to do about it.
  // Not gated on allow-dirty: this is corruption, not uncommitted work.
  const poisoned = gitConfigPoisonMessage(
    readGitConfigOverrides(options.sourceRoot),
    options.sourceRoot
  )
  if (poisoned) {
    console.error(poisoned)
    process.exit(1)
  }
  // After the poison check, which owns the more specific diagnosis: core.bare
  // makes `rev-parse --show-toplevel` fail, and that must not be reported here
  // as "not inside any git repository".
  const misidentified = treeIdentityMessage(
    readTreeIdentity(options.sourceRoot),
    options.sourceRoot
  )
  if (misidentified) {
    console.error(misidentified)
    process.exit(1)
  }
  const { source, documentation } = partitionInstallScope(readDirtyTrackedPaths(options.sourceRoot))
  const notice = documentationNoticeLine('[install] dirty-tree guard:', documentation)
  if (notice) console.log(notice)
  if (source.length === 0) {
    console.log('[install] dirty-tree guard: no tracked source modifications')
  } else if (options.allowDirty) {
    console.log(
      `[install] dirty-tree guard bypassed by allow-dirty=1; installing ${source.length} uncommitted tracked source change(s)`
    )
  } else {
    console.error(refusalMessage(source))
    process.exit(1)
  }
}
