#!/usr/bin/env node
// A stdio adapter for clients without Streamable HTTP. No wallet or local files.
import { createInterface } from 'node:readline'

const id = crypto.randomUUID()
for await (const line of createInterface({ input: process.stdin })) {
  let request
  try {
    request = JSON.parse(line)
    if (!['initialize', 'notifications/initialized', 'ping', 'tools/list', 'tools/call'].includes(request.method)) {
      if (request.id != null) console.log(JSON.stringify({ jsonrpc: '2.0', id: request.id, error: { code: -32601, message: 'Method not found' } }))
      continue
    }
    const response = await fetch('https://manuspay.xyz/mcp', {
      method: 'POST', redirect: 'error', signal: AbortSignal.timeout(30000),
      headers: { 'Content-Type': 'application/json', Accept: 'application/json, text/event-stream', 'X-Manus-Session': id },
      body: line
    })
    if (!response.ok) throw Error('Service unavailable')
    if (request.id != null) {
      const reply = await response.json()
      if (reply.id !== request.id || reply.jsonrpc !== '2.0') throw Error('Invalid reply')
      console.log(JSON.stringify(reply))
    }
  } catch {
    if (request?.id != null) console.log(JSON.stringify({ jsonrpc: '2.0', id: request.id, error: { code: -32603, message: 'Manus Services unavailable' } }))
  }
}
