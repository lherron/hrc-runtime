// Runs on alphawin, sent there by check-alphawin.sh. Does a terminal open on a
// seat that lives on max3 when nobody presses a key?
// usage: bun alphawin-attach.ts <hrc-pty.exe> <seat scopeRef> <lane>
//
// start:     attach with a silent piped stdin, as Loggia does.
// reconnect: the runtime directory is missing for the first second, so the client
//            has to try again while its stdin read is already blocked. This hung
//            8 of 8 times before 386d9f51, and a plain start 8 of 40.
import { mkdirSync, rmdirSync, symlinkSync } from 'node:fs'
import { homedir } from 'node:os'
import { join } from 'node:path'

const [exe, seat, lane] = process.argv.slice(2)
if (!exe || !seat || !lane) throw new Error('usage: alphawin-attach.ts <hrc-pty.exe> <seat> <lane>')
const real = process.env.HRC_RUNTIME_DIR ?? join(homedir(), 'praesidium', 'var', 'run', 'hrc')
const links = join(import.meta.dir, 'links')
mkdirSync(links, { recursive: true })

async function attach(kind: 'start' | 'reconnect', index: number) {
  const link = join(links, String(index))
  const env = kind === 'reconnect' ? { ...process.env, HRC_RUNTIME_DIR: link } : process.env
  const client = Bun.spawn([exe, 'attach', '--seat', seat, '--lane', lane, '--read-only'], {
    stdin: 'pipe',
    stdout: 'pipe',
    stderr: 'pipe',
    env,
  })
  let bytes = 0
  const reading = (async () => {
    for await (const chunk of client.stdout) bytes += chunk.length
  })()
  const errors = new Response(client.stderr).text()
  if (kind === 'reconnect') {
    await Bun.sleep(1000)
    symlinkSync(real, link, 'junction')
  }
  const deadline = performance.now() + 15_000
  while (!bytes && client.exitCode === null && performance.now() < deadline) await Bun.sleep(20)
  const exit = client.exitCode
  client.kill()
  await client.exited
  await reading
  if (kind === 'reconnect') rmdirSync(link)
  return { kind, ok: bytes > 0, exit, stderr: (await errors).trim() }
}

const results = await Promise.all([
  ...Array.from({ length: 4 }, (_, index) => attach('start', index)),
  ...Array.from({ length: 4 }, (_, index) => attach('reconnect', index)),
])
const failed = results.filter((result) => !result.ok)
for (const result of failed) {
  const why = result.exit === null ? 'no output in 15 s' : `exit ${result.exit}: ${result.stderr}`
  console.log(`${result.kind}: ${why}`)
}
console.log(`${results.length - failed.length} of ${results.length} terminals opened`)
process.exit(failed.length ? 1 : 0)
