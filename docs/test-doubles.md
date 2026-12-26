# Test doubles

Ruling R2 (T-10231). A test double that is not checked against the interface it
stands in for can agree with its author's mistake: T-10226 found 16 SHAs where
one did. `scripts/check-test-doubles.ts` enforces two rules in `just check`. The
script's header comment is the authoritative definition; this page is the
operator summary.

## 1. Doubles are typed against production

The checker scans tracked `.ts` and `.tsx` files in `packages/` and `scripts/`
under `__tests__/` or with a `.test` or `.fixture` suffix before the extension.
It skips `.d.ts` files.

**A double** has a name matching `/^(fake|stub|mock|Fake|Stub|Mock)([A-Z0-9_$]|$)|[a-z0-9]Double$/`.
For example, `fakeClient`, `FakeClock`, `stub_x`, `mock` and `tmuxManagerDouble`
match. The lowercase continuation in `fakeout` prevents a match.

The declaration must define a shape, such as a class, a
function, or a variable initialized with an object literal, arrow function or
function expression. `const fake = new FakeClock()` and `const stubServer =
Bun.serve(...)` derive their types from their initializers and fall outside
the rule. The checker skips a function explicitly returning `void` or `Promise<void>`.

**Typed** means `implements X` on a class, a return type on a function, or a
type annotation or trailing `satisfies X` on an object literal, where `X` names
a type imported from production (a package, or a relative path that is not a
test source). `as X` is a cast and does not count. A type declared in test code
does not count. Neither does `any`, `unknown`, `object`, `{}`, `Function` or
`Record<K, unknown>`.

**Conforming** means typed and with no type error inside the declaration.
Package tsconfigs exclude `*.test.ts` by default. The checker type-checks
files containing typed doubles and counts only errors that start inside a double.

Prefer `satisfies`:

```ts
import type { HrcClient } from 'hrc-sdk'

const fakeClient = {
  listTargets: async () => [],
} satisfies Partial<HrcClient>
```

The baseline (`scripts/test-double-baseline.json`, key `nonconforming`) holds
the doubles that predate the rule, counted per file. A file above its count
fails. A file below its count also fails until you lower the baseline with
`bun scripts/check-test-doubles.ts --update-baseline`, which refuses to raise
any entry.

## 2. Cross-project producers need a captured fixture

A double is a **producer double** when its declared type names an identifier
imported from a module in `PRODUCER_MODULES`: aspd (`spaces-aspc-protocol`)
or ghostmux. Those types describe another project's wire, so typing alone
proves little.

A producer double that predates the rule is listed in the baseline (key
`uncaptured`) by a hash of its text. Adding a producer double, or changing a
listed one, requires a captured fixture. There is no big-bang recapture.

### Capturing a fixture

1. Make one real call against the real producer: the running aspd socket or
   `ghostmux`.
2. Save it verbatim under the package's `src/__tests__/fixtures/captured/` as
   JSON:

   ```json
   {
     "producer": "aspd",
     "producerVersion": "<the aspd or ghostmux build>",
     "capturedAt": "2026-10-04T12:00:00Z",
     "request": "<the exact command or JSON-RPC request sent>",
     "response": <the response, unedited>
   }
   ```

3. Tag the double's leading comment with `@captured <path relative to the
   double's file>`:

   ```ts
   /** @captured ./captured/aspd-execution-release.json */
   const fakeRelease = { … } satisfies AspcExecutionRelease
   ```

4. Validate the double against it: a test in the same package must read the
   fixture (the check requires its file name to appear in a test file outside
   the `@captured` tag) and assert the double's output has the captured shape.

The check fails if the fixture is missing, is not under `__tests__/fixtures/captured/`,
names the wrong producer, lacks `producerVersion`, `capturedAt`, `request` or
`response`, or has no filename reference outside the tag.
