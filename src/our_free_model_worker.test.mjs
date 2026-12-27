import assert from 'node:assert/strict'
import test from 'node:test'

import { resolveHandoffPath } from './our_free_model_worker.mjs'

test('Windows worker hand-offs use absolute named paths', () => {
  const path = 'C:\\Users\\example\\runtime\\lease.tmp'
  assert.equal(resolveHandoffPath(path, 'win32'), path)
  assert.throws(() => resolveHandoffPath('runtime\\lease.tmp', 'win32'), /absolute/)
})

test('Unix worker hand-offs require a numeric inherited descriptor', () => {
  assert.match(resolveHandoffPath('37', 'linux'), /^\/(?:proc|dev)\/(?:self\/)?fd\/37$/)
  assert.throws(() => resolveHandoffPath('/tmp/lease', 'linux'), /descriptor/)
})
