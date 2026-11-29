## Why

Quarry sorted reflected REST lists by the first output column even when clients requested a different order. This scrambled SSR transcript reads and could select the wrong rows for a page.

## What Changes

- Apply validated top-level ordering terms before selecting the requested page.
- Preserve the existing default order and the existing handling of order terms routed to an embed.
- Verify chronological and tie-breaker ordering across adjacent pages against PostgreSQL.

## Capabilities

### New Capabilities

- `quarry-rest-ordering`: Top-level REST list ordering over reflected columns.

### Modified Capabilities

None.

## Impact

The reflected Quarry REST list compiler, its HTTP integration gate, and clients requesting ordered list pages.
