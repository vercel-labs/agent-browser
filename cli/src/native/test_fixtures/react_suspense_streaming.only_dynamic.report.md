# Suspense Boundary Analysis
# 3 dynamic holes (static boundaries hidden; pass without --only-dynamic to see them)

## Summary
- Top actionable hole: ResettableSample - rsc stream (stream)
- Suggested next step: Keep the stream behind Suspense, but extract any static shell content outside the boundary.
- Most common root cause: rsc stream (stream) affecting 1 boundary

## Quick Reference
| Boundary | Type | Primary blocker | Source | Suggested next step |
| --- | --- | --- | --- | --- |
| ResettableSample | component | rsc stream (stream) | /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:200 | Keep the stream behind Suspense, but extract any static shell content outside the boundary. |
| StreamingPage | component | rsc stream (stream) | /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:285 | Keep the stream behind Suspense, but extract any static shell content outside the boundary. |
| StreamingPage | component | Promise (unknown) | /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:323 | No primary blocker was identified. Inspect the boundary source and owner chain directly. |

## Files to Read
- /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js

## Root Causes
- rsc stream (stream) at /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:200 - affects 1 boundary
  next step: A stream is still pending here; extract static siblings outside the boundary and push the stream consumer deeper.
  boundaries: ResettableSample
- rsc stream (stream) at /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:285 - affects 1 boundary
  next step: A stream is still pending here; extract static siblings outside the boundary and push the stream consumer deeper.
  boundaries: StreamingPage
- Promise (unknown) at /app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:323 - affects 1 boundary
  next step: Inspect the nearest user-owned owner/awaiter frame and verify whether this suspender really belongs at this boundary.
  boundaries: StreamingPage

## Boundaries
Dynamic holes in tree order. Times are milliseconds since the page started loading. Stack frames are innermost first.

### StreamingPage (id 178)
- Parent: Initial Paint (id 57)
- State: resolved
- Environments: Server
- Fallback: `<section />`
- Last suspender finished: 455.7 ms
- Suspenders not shared with an ancestor: yes
- Rects: x=176 y=456.188 width=456 height=130
- Created at:
  - `StreamingPage (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:277:478)`
- Owners, nearest first:
  - StreamingPage (Prerender)

Suspended by 3, in order of completion:

1. io
   - Status: fulfilled
   - Time: 11.6 ms to 46 ms (34.4 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Awaited in Server at:
     - `ServerSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:83:345)`
   - Awaited by ServerSample (Prerender), rendered at:
     - `StreamingPage (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:285:492)`
2. wait
   - Status: fulfilled
   - Time: 46.1 ms to 446.9 ms (400.8 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Started at:
     - `wait (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0jn0mzytdyvi3._.js:90:12)`
     - `(anonymous) (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:84:325)`
     - `measureWork (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0jn0mzytdyvi3._.js:94:25)`
     - `ServerSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:84:169)`
   - Awaited in Server at:
     - `measureWork (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0jn0mzytdyvi3._.js:94:25)`
     - `ServerSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:84:169)`
   - Started and awaited by ServerSample (Prerender), rendered at:
     - `StreamingPage (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:285:492)`
3. rsc stream
   - Status: fulfilled
   - Time: 0 ms to 455.7 ms (455.7 ms)
   - Size: 11349 bytes
   - Value: `fulfilled Promise {ReadableStream}`
   - Awaited by ServerSample (Prerender), rendered at:
     - `StreamingPage (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:285:492)`

### ResettableSample (id 187)
- Parent: StreamingPage (id 179)
- State: resolved
- Environments: Server
- Key: `d6e9646b-029f-4351-a811-0722fac9302c`
- Fallback: `<section />`
- Last suspender finished: 1859.8 ms
- Suspenders not shared with an ancestor: yes
- Rects: x=648 y=456.188 width=456 height=130
- Created at:
  - `ResettableSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:198:461)`

Suspended by 3, in order of completion:

1. io
   - Status: fulfilled
   - Time: 11.6 ms to 46 ms (34.4 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Awaited in Server at:
     - `ServerSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:83:345)`
   - Awaited by ServerSample (Server), rendered at:
     - `ResettableSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:200:468)`
2. wait
   - Status: fulfilled
   - Time: 47 ms to 1847.7 ms (1800.7 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Started at:
     - `wait (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0jn0mzytdyvi3._.js:90:12)`
     - `(anonymous) (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:84:325)`
     - `measureWork (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0jn0mzytdyvi3._.js:94:25)`
     - `ServerSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:84:169)`
   - Awaited in Server at:
     - `measureWork (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0jn0mzytdyvi3._.js:94:25)`
     - `ServerSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:84:169)`
   - Started and awaited by ServerSample (Server), rendered at:
     - `ResettableSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:200:468)`
3. rsc stream
   - Status: fulfilled
   - Time: 0 ms to 1859.8 ms (1859.8 ms)
   - Size: 11847 bytes
   - Value: `fulfilled Promise {ReadableStream}`
   - Awaited by ServerSample (Server), rendered at:
     - `ResettableSample (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:200:468)`

### StreamingPage (id 180)
- Parent: Initial Paint (id 57)
- State: resolved
- Fallback: `<section />`
- Last suspender finished: 1594.9 ms
- Suspenders not shared with an ancestor: yes
- Rects: x=176 y=602.188 width=928 height=128
- Created at:
  - `StreamingPage (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:315:470)`
- Owners, nearest first:
  - StreamingPage (Prerender)

Suspended by 1, in order of completion:

1. Promise
   - Status: fulfilled
   - Time: 594.5 ms to 1594.9 ms (1000.4 ms)
   - Value: `fulfilled Promise {undefined}`
   - Awaited at:
     - `EffectSample (http://localhost:3000/_next/static/chunks/_11wwpy8pr30zh._.js:145:376)`
   - Awaited by EffectSample, rendered at:
     - `StreamingPage (/app/.next/dev/server/chunks/ssr/[root-of-the-server]__0fokeas66ye96._.js:323:484)`
