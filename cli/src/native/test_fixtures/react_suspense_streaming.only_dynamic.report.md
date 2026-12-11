# Suspense Boundary Analysis
# 3 dynamic holes (static boundaries hidden; pass without --only-dynamic to see them)

## Summary
- Top actionable hole: ResettableSample - rsc stream (stream)
- Suggested next step: Keep the stream behind Suspense, but extract any static shell content outside the boundary.
- Most common root cause: rsc stream (stream) affecting 1 boundary

## Quick Reference
| Boundary | Type | Primary blocker | Source | Suggested next step |
| --- | --- | --- | --- | --- |
| ResettableSample | component | rsc stream (stream) | about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?14:200 | Keep the stream behind Suspense, but extract any static shell content outside the boundary. |
| StreamingPage | component | rsc stream (stream) | about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?4:285 | Keep the stream behind Suspense, but extract any static shell content outside the boundary. |
| StreamingPage | component | Promise (unknown) | about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?35:323 | No primary blocker was identified. Inspect the boundary source and owner chain directly. |

## Files to Read
- about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?35
- about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?4
- about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?14
- about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?30
- about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?34
- about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?36

## Root Causes
- rsc stream (stream) at about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?14:200 - affects 1 boundary
  next step: A stream is still pending here; extract static siblings outside the boundary and push the stream consumer deeper.
  boundaries: ResettableSample
- rsc stream (stream) at about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?4:285 - affects 1 boundary
  next step: A stream is still pending here; extract static siblings outside the boundary and push the stream consumer deeper.
  boundaries: StreamingPage
- Promise (unknown) at about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?35:323 - affects 1 boundary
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
  - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?30:277:478)`
- Owners, nearest first:
  - StreamingPage (Prerender)

Suspended by 3, in order of completion:

1. io
   - Status: fulfilled
   - Time: 11.6 ms to 46 ms (34.4 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Awaited in Server at:
     - `ServerSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?46:83:345)`
   - Awaited by ServerSample (Prerender), rendered at:
     - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?4:285:492)`
2. wait
   - Status: fulfilled
   - Time: 46.1 ms to 446.9 ms (400.8 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Started at:
     - `wait (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0jn0mzytdyvi3._.js?41:90:12)`
     - `(anonymous) (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?42:84:325)`
     - `measureWork (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0jn0mzytdyvi3._.js?43:94:25)`
     - `ServerSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?44:84:169)`
   - Awaited in Server at:
     - `measureWork (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0jn0mzytdyvi3._.js?43:94:25)`
     - `ServerSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?44:84:169)`
   - Started and awaited by ServerSample (Prerender), rendered at:
     - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?4:285:492)`
3. rsc stream
   - Status: fulfilled
   - Time: 0 ms to 455.7 ms (455.7 ms)
   - Size: 11349 bytes
   - Value: `fulfilled Promise {ReadableStream}`
   - Awaited by ServerSample (Prerender), rendered at:
     - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?4:285:492)`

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
  - `ResettableSample (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?36:198:461)`

Suspended by 3, in order of completion:

1. io
   - Status: fulfilled
   - Time: 11.6 ms to 46 ms (34.4 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Awaited in Server at:
     - `ServerSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?46:83:345)`
   - Awaited by ServerSample (Server), rendered at:
     - `ResettableSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?14:200:468)`
2. wait
   - Status: fulfilled
   - Time: 47 ms to 1847.7 ms (1800.7 ms)
   - Environment: Server
   - Value: `fulfilled Promise {undefined}`
   - Started at:
     - `wait (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0jn0mzytdyvi3._.js?41:90:12)`
     - `(anonymous) (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?42:84:325)`
     - `measureWork (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0jn0mzytdyvi3._.js?43:94:25)`
     - `ServerSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?44:84:169)`
   - Awaited in Server at:
     - `measureWork (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0jn0mzytdyvi3._.js?43:94:25)`
     - `ServerSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?44:84:169)`
   - Started and awaited by ServerSample (Server), rendered at:
     - `ResettableSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?14:200:468)`
3. rsc stream
   - Status: fulfilled
   - Time: 0 ms to 1859.8 ms (1859.8 ms)
   - Size: 11847 bytes
   - Value: `fulfilled Promise {ReadableStream}`
   - Awaited by ServerSample (Server), rendered at:
     - `ResettableSample (about://React/Server/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?14:200:468)`

### StreamingPage (id 180)
- Parent: Initial Paint (id 57)
- State: resolved
- Fallback: `<section />`
- Last suspender finished: 1594.9 ms
- Suspenders not shared with an ancestor: yes
- Rects: x=176 y=602.188 width=928 height=128
- Created at:
  - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?34:315:470)`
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
     - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?35:323:484)`
