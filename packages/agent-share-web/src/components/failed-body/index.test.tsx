/**
 * A peer on another version of the mount protocol refuses the handshake, and
 * the client turns that into one sentence about versions. The page must say
 * that sentence as the headline, not under a hint about NATs: updating one side
 * fixes it, and no network change does.
 */

import { test, expect, beforeEach, afterEach } from 'bun:test'
import { readFileSync } from 'node:fs'
import { render, flushSync } from 'visage-dom'
import type { Root } from 'visage-dom'

import { FailedBody } from './index.tsx'
import { isVersionMismatch } from './version.ts'

let host: HTMLElement
let root: Root | null = null

beforeEach(() => {
  document.body.innerHTML = ''
  host = document.createElement('div')
  document.body.appendChild(host)
})

afterEach(() => {
  root?.unmount()
  root = null
})

function mount(reason: string): string {
  root = render(<FailedBody reason={reason} />, host)
  flushSync()
  return host.textContent ?? ''
}

// The sentence agent_share_mount::OTHER_VERSION puts in the error.
const OTHER_VERSION =
  "this share was made by a different version of agent-share, and the two cannot read each other's files; update agent-share on both machines (the web app at agent-share.dev is always the latest)"

test('the version sentence is the headline and the NAT hint is gone', () => {
  const text = mount(OTHER_VERSION)
  expect(text).toContain('Different version')
  expect(text).toContain('update agent-share on both machines')
  expect(text).not.toContain('restrictive NATs')
  expect(text).not.toContain('Could not connect')
})

test('any other failure keeps the connection hint', () => {
  const text = mount('dial the mount ALPN over WebRTC: timed out')
  expect(text).toContain('Could not connect')
  expect(text).toContain('restrictive NATs')
})

test('the marker still matches the sentence the Rust client sends', () => {
  const rust = readFileSync(
    new URL('../../../../../crates/agent-share-mount/src/version.rs', import.meta.url),
    'utf8',
  ).replace(/\\\n\s*/g, '')
  expect(rust).toContain(OTHER_VERSION)
  expect(isVersionMismatch(OTHER_VERSION)).toBe(true)
  expect(isVersionMismatch('timed out')).toBe(false)
})
