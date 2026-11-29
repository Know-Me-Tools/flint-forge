/**
 * perf/k6/regression.js — Performance regression gate for Flint Forge.
 *
 * Runs a short multi-endpoint load test and FAILS (exit 1) if any P99
 * threshold is exceeded. Designed to run against a live staging stack.
 *
 * Usage:
 *   BASE_URL=https://forge.example.com \
 *   TOKEN=<jwt> \
 *   k6 run perf/k6/regression.js
 *
 * Environment variables:
 *   BASE_URL   fdb-gateway base URL  (default: http://localhost:8080)
 *   TOKEN      JWT bearer token      (required for authenticated endpoints)
 *
 * Thresholds (p15-c004 local Colima baseline):
 *   /healthz              P99 < 55 ms
 *   /a2ui/v1/components   P99 < 135 ms
 *   /mcp/v1/tools         P99 < 95 ms
 *
 * Baselines recorded in docs/performance.md. Re-measure against a production-like
 * staging host and update both files when the environment changes.
 */

import http from 'k6/http';
import { check, group } from 'k6';

const BASE  = __ENV.BASE_URL || 'http://localhost:8080';
const TOKEN = __ENV.TOKEN;
if (!TOKEN) throw new Error('TOKEN is required for the authenticated Forge regression checks');

// ── Baseline metadata ─────────────────────────────────────────────────────────
// BASELINE_DATE: date when thresholds were last measured against a live stack.
// BASELINE_SOURCE: the staging URL used for measurement.
// Update these after running: BASE_URL=<staging> TOKEN=<jwt> k6 run regression.js
// See docs/performance.md for the full baseline table and measurement procedure.
const BASELINE_DATE   = '2026-07-08';
const BASELINE_SOURCE = 'local Docker Compose stack (Colima) — re-measure on staging';

// Threshold update procedure:
//   1. Run individual scripts: health.js, components.js, mcp_tools.js against the target stack
//   2. Record P50/P95/P99 in docs/performance.md baseline table
//   3. Set threshold = ceil(measured_p99 * 1.20) rounded to nearest 5 ms
//   4. Update BASELINE_DATE and BASELINE_SOURCE above
//   5. Commit: "perf: update k6 regression thresholds from <BASELINE_DATE> run"

// ── Test configuration ────────────────────────────────────────────────────────
export const options = {
  // The two catalog requests share the gateway's 100 req/s per-IP
  // limiter. At 30 iterations/s they offer 60 req/s from this runner.
  scenarios: {
    regression: {
      executor: 'ramping-arrival-rate',
      timeUnit: '1s',
      preAllocatedVUs: 10,
      stages: [
        { duration: '10s', target: 30 },
        { duration: '30s', target: 30 },
        { duration: '5s', target: 0 },
      ],
    },
  },

  // ── Per-endpoint P99 thresholds ────────────────────────────────────────────
  // Tags are applied inside the default function; k6 filters thresholds by tag.
  // Format: 'http_req_duration{endpoint:<name>}': ['p(99)<N']
  //
  // Threshold values: target P99 × 1.20 (20% headroom above measured baseline).
  // Replace TBD values with real measurements from the staging run.
  thresholds: {
    // /healthz — unauthenticated, in-memory response. Tight budget.
    'http_req_duration{endpoint:healthz}':    ['p(99)<55'],    // local baseline 42 ms × 1.20

    // /a2ui/v1/components — authenticated, DB-backed component list.
    'http_req_duration{endpoint:components}': ['p(99)<135'],   // local baseline 108 ms × 1.20

    // /mcp/v1/tools — authenticated, in-memory compiled MCP tools document.
    'http_req_duration{endpoint:mcp_tools}':  ['p(99)<95'],    // local baseline 76 ms × 1.20

    // Overall check success rate — no more than 1% of checks should fail.
    checks: ['rate>0.99'],
    // Missing scheduled work cannot satisfy the performance gate.
    dropped_iterations: ['count==0'],
  },
};

const authHeaders = {
  headers: {
    Authorization: `Bearer ${TOKEN}`,
    'Content-Type': 'application/json',
  },
};

// Report at most one failed status per endpoint per VU. Bodies and tokens
// stay out of the CI log.
const reportedFailures = new Set();
function checkStatus(res, endpoint) {
  if (!check(res, { [`${endpoint} status 200`]: (r) => r.status === 200 }) &&
      !reportedFailures.has(endpoint)) {
    reportedFailures.add(endpoint);
    console.warn(`${endpoint} returned HTTP ${res.status}`);
  }
}

export default function () {
  group('GET /healthz', () => {
    const res = http.get(`${BASE}/healthz`, {
      tags: { endpoint: 'healthz' },
    });
    checkStatus(res, '/healthz');
  });

  group('GET /a2ui/v1/components', () => {
    const res = http.get(`${BASE}/a2ui/v1/components`, {
      ...authHeaders,
      tags: { endpoint: 'components' },
    });
    checkStatus(res, '/a2ui/v1/components');
  });

  group('GET /mcp/v1/tools', () => {
    const res = http.get(`${BASE}/mcp/v1/tools`, {
      ...authHeaders,
      tags: { endpoint: 'mcp_tools' },
    });
    checkStatus(res, '/mcp/v1/tools');
  });
}

// ── Summary handler — log threshold results ──────────────────────────────────
export function handleSummary(data) {
  const thresholds = data.metrics;
  const lines = [
    '',
    '─── Regression Gate Summary ──────────────────────────────────────',
  ];
  for (const [name, metric] of Object.entries(thresholds)) {
    if (!name.startsWith('http_req_duration') && !['checks', 'dropped_iterations'].includes(name)) continue;
    const passed = metric.thresholds
      ? Object.values(metric.thresholds).every((t) => !t.ok === false)
      : true;
    lines.push(`  ${passed ? '✓' : '✗'} ${name}`);
  }
  lines.push('─────────────────────────────────────────────────────────────────');
  lines.push('');
  console.log(lines.join('\n'));

  // p16-c008: machine-readable p99s per endpoint, consumed by
  // .github/workflows/ci.yml's `performance` job to auto-update this file's
  // own thresholds/BASELINE_DATE — see the threshold update procedure above.
  const p99 = (tag) => {
    const m = thresholds[`http_req_duration{endpoint:${tag}}`];
    return m && m.values ? m.values['p(99)'] : null;
  };
  const summary = {
    healthz: p99('healthz'),
    components: p99('components'),
    mcp_tools: p99('mcp_tools'),
  };

  return {
    'perf-summary.json': JSON.stringify(summary, null, 2),
  };
}
