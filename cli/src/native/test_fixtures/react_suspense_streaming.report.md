# Suspense Boundary Analysis
# 6 boundaries: 3 dynamic holes, 3 static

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

## Static (not suspended)
  Next.Metadata
  StreamingPage at about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?33:297:478
  Next.MetadataOutlet

## Boundaries
Every boundary in tree order. Times are milliseconds since the page started loading. Stack frames are innermost first.

### Initial Paint (id 57)
- Parent: none, this is the root boundary (the shell)
- State: resolved
- Last suspender finished: 90.8 ms
- Suspenders not shared with an ancestor: yes
- Rects: x=0 y=0 width=1280 height=802

Suspended by 4, in order of completion:

1. stylesheet
   - Status: fulfilled
   - Time: 52.4 ms to 61.7 ms (9.3 ms)
   - Size: 2807 bytes
   - Value: `fulfilled Promise {CSSStyleSheet}`
   - Started and awaited by link
2. script
   - Status: fulfilled
   - Time: 52.8 ms to 85.8 ms (33 ms)
   - Size: 631 bytes
   - Value: `fulfilled Promise {"http://localhost:3000/_next/static/chunks/_06cijp…}`
   - Started at:
     - `Client Component Bundle (http://localhost:3000/_next/static/chunks/_06cijpqguwd9g._.js:1:1)`
   - Awaited by __next_viewport_boundary__
3. script
   - Status: fulfilled
   - Time: 52.8 ms to 90.7 ms (37.9 ms)
   - Size: 5542 bytes
   - Value: `fulfilled Promise {"http://localhost:3000/_next/static/chunks/_11wwpy…}`
   - Started at:
     - `Client Component Bundle (http://localhost:3000/_next/static/chunks/_11wwpy8pr30zh._.js:1:1)`
   - Awaited by ActionForm, rendered at:
     - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?27:259:478)`
4. script
   - Status: fulfilled
   - Time: 52.8 ms to 90.8 ms (38 ms)
   - Size: 21341 bytes
   - Value: `fulfilled Promise {"http://localhost:3000/_next/static/chunks/0a07_ne…}`
   - Started at:
     - `Client Component Bundle (http://localhost:3000/_next/static/chunks/0a07_next_dist_1gzlt89ux8prm._.js:1:1)`
   - Awaited by __next_viewport_boundary__

### Next.Metadata (id 92)
- Parent: Initial Paint (id 57)
- State: resolved
- Last suspender finished: 90.8 ms
- Suspenders not shared with an ancestor: no
- Rects: none
- Owners, nearest first:
  - MetadataWrapper (Prerender)
- Suspended by: nothing recorded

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

### StreamingPage (id 179)
- Parent: Initial Paint (id 57)
- State: resolved
- Fallback: `<section />`
- Suspenders not shared with an ancestor: no
- Rects: x=648 y=456.188 width=456 height=130
- Created at:
  - `StreamingPage (about://React/Prerender/file:///app/.next/dev/server/chunks/ssr/%5Broot-of-the-server%5D__0fokeas66ye96._.js?33:297:478)`
- Owners, nearest first:
  - StreamingPage (Prerender)
- Suspended by: nothing recorded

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

### Next.MetadataOutlet (id 184)
- Parent: Initial Paint (id 57)
- State: resolved
- Suspenders not shared with an ancestor: no
- Rects: not measured
- Owners, nearest first:
  - Next.MetadataOutlet (Prerender)
- Suspended by: nothing recorded
