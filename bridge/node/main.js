#!/usr/bin/env node
const { main } = require('./index.js')
;(async () => {
  try {
    await main(process.argv.slice(1))
  } catch (error) {
    console.error(error)
    process.exitCode = 1
  }
})()
