## ADDED Requirements

### Requirement: Reflected REST order applies before pagination

The Quarry reflected REST list endpoint SHALL honor top-level ordering on the reflected columns before applying a requested range. Multiple sort terms SHALL be applied in request order.

#### Scenario: Page through a transcript

- **WHEN** an authenticated client requests adjacent ranges ordered by sequence and a unique tie-breaker
- **THEN** the pages contain the rows from that PostgreSQL ordering in their requested sequence

#### Scenario: Reject an invalid sort

- **WHEN** an authenticated client orders by an unknown column or supplies invalid ordering syntax
- **THEN** the endpoint returns HTTP 400

#### Scenario: Preserve embedded ordering

- **WHEN** the order is scoped to an embedded relation
- **THEN** the embedded order remains effective and the parent list retains its default ordering
