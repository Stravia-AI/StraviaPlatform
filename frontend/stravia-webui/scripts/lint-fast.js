import { spawnSync } from 'node:child_process'
import process from 'node:process'
import { program } from '@rsvelte/cli/bin/program.js'

const loader = process.env.STRAVIA_RSVELTE_LOADER
const binary = program()
const args = ['lint', '.', ...process.argv.slice(2)]
if (loader) args.unshift(binary)
const result = spawnSync(loader || binary, args, { stdio: 'inherit' })
if (result.error) throw result.error
process.exit(result.status ?? 1)
