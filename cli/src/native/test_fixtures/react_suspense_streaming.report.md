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
