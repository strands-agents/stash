import { execFileSync } from 'node:child_process'
import { mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const output = mkdtempSync(join(tmpdir(), 'stash-strands-ts-'))

try {
  writeFileSync(join(output, 'package.json'), '{"type":"module"}\n')
  symlinkSync(join(process.cwd(), 'node_modules'), join(output, 'node_modules'), 'dir')
  execFileSync('tsc', ['--project', 'tsconfig.test.json', '--outDir', output], {
    stdio: 'inherit',
  })
  const tests = ['memory-manager.test.js', 'memory-store.test.js', 'smoke.test.js'].map((file) =>
    join(output, 'test', file)
  )
  execFileSync(process.execPath, ['--test', ...tests], {
    stdio: 'inherit',
  })
} finally {
  rmSync(output, { recursive: true, force: true })
}
