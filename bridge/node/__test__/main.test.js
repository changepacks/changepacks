const assert = require('node:assert/strict')
const { spawnSync } = require('node:child_process')
const path = require('node:path')
const { test } = require('node:test')

const cliPath = path.resolve(__dirname, '../main.js')

const runCli = (arguments_, nodeFlags = []) =>
  spawnSync(process.execPath, [...nodeFlags, cliPath, ...arguments_], {
    encoding: 'utf8',
    timeout: 120_000,
    windowsHide: true,
  })

test('prints the version and exits successfully', () => {
  // Given the native bridge built by the package test script
  // When the Node entry point receives the version flag
  const result = runCli(['--version'])

  // Then it returns a semantic version on stdout without an error
  assert.equal(result.status, 0)
  assert.equal(result.signal, null)
  assert.equal(result.stderr, '')
  assert.match(result.stdout, /^changepacks \d+\.\d+\.\d+\r?\n$/)
})

test('excludes Node runtime flags from the CLI arguments', () => {
  const result = runCli(['--version'], ['--no-warnings', '--enable-source-maps'])
  assert.equal(result.status, 0)
  assert.equal(result.stderr, '')
  assert.match(result.stdout, /^changepacks \d+\.\d+\.\d+\r?\n$/)
})

test('rejects an unknown command with usage information', () => {
  // Given the native bridge built by the package test script
  // When the Node entry point receives an unknown command
  const result = runCli(['definitely-not-a-command'])

  // Then Clap reports a usage error on stderr
  assert.equal(result.status, 2)
  assert.equal(result.signal, null)
  assert.equal(result.stdout, '')
  assert.match(result.stderr, /^error: [^\r\n]+\r?\n/)
  assert.match(result.stderr, /\r?\nUsage: \S+ \[OPTIONS\] \[COMMAND\]\r?\n/)
})
