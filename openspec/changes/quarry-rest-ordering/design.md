## Context

The REST list compiler already routes orders scoped to embeds and builds an RLS-bound SELECT. Its pagination wrapper always appends `ORDER BY 1`.

## Decisions

- Preserve an unconsumed order parameter as the top-level order.
- Validate each requested column against the reflected table and reuse the existing order grammar for directions and null placement.
- Place the rendered order before the existing limit and offset. Keep the existing default when top-level ordering is omitted.

## Risks / Trade-offs

- Sort keys can tie. Clients can supply an explicit unique final key for deterministic navigation across pages.
- Database collation and sort semantics remain authoritative.
