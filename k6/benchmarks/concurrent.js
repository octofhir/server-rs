/**
 * Concurrent Users Benchmark
 *
 * Tests server performance under various concurrent user loads:
 * - 10 VUs (light load)
 * - 50 VUs (moderate load)
 * - 100 VUs (heavy load)
 * - 300 VUs (stress test)
 *
 * Target metrics:
 * - p95 read latency: <20ms at 100 VUs
 * - p95 write latency: <50ms at 100 VUs
 * - Error rate: <0.1% at 300 VUs
 * - TPS: 500+ writes at 300 VUs
 */

import http from 'k6/http'
import { check, group, sleep } from 'k6'
import { Counter, Trend, Rate } from 'k6/metrics'

import { summaryTrendStats, trendPercentiles } from '../lib/utils.js'
import { headers, generateUUID } from '../util.js'
import patient from '../seed/patient.js'

// Custom metrics
const readLatency = new Trend('read_latency_ms')
const writeLatency = new Trend('write_latency_ms')
const readErrors = new Counter('read_errors')
const writeErrors = new Counter('write_errors')
const successRate = new Rate('success_rate')

export const options = {
  discardResponseBodies: false,
  summaryTrendStats,
  scenarios: {
    // Ramp up test: 10 -> 50 -> 100 -> 300 VUs
    ramp_up: {
      executor: 'ramping-vus',
      startVUs: 0,
      stages: [
        { duration: '30s', target: 10 },   // Warm up
        { duration: '1m', target: 10 },    // Light load
        { duration: '30s', target: 50 },   // Ramp to moderate
        { duration: '1m', target: 50 },    // Moderate load
        { duration: '30s', target: 100 },  // Ramp to heavy
        { duration: '1m', target: 100 },   // Heavy load
        { duration: '30s', target: 300 },  // Ramp to stress
        { duration: '2m', target: 300 },   // Stress test
        { duration: '30s', target: 0 },    // Ramp down
      ],
      gracefulStop: '30s',
    },
  },
  thresholds: {
    'read_latency_ms': ['p(95)<100', 'p(99)<200'],
    'write_latency_ms': ['p(95)<200', 'p(99)<500'],
    'success_rate': ['rate>0.99'],
    'http_req_failed': ['rate<0.01'],
  },
}

// Create patient with unique data
function createPatient(family) {
  const p = JSON.parse(JSON.stringify(patient))
  p.identifier[0].value = generateUUID()
  p.name[0].given[0] = `Load-${Date.now()}`
  p.name[0].family = family
  return p
}

export function setup() {
  const params = { headers: headers() }
  if (__ENV.AUTH_USER && !params.headers.Authorization) {
    throw new Error('Benchmark authentication failed')
  }
  const baseUrl = __ENV.BASE_URL

  // Create a few patients for read tests
  const seedPatients = []
  for (let i = 0; i < 10; i++) {
    const p = createPatient(`Seed-${i}`)
    const res = http.post(`${baseUrl}/Patient`, JSON.stringify(p), params)
    const id = res.status === 201 && res.json('id')
    if (!id) throw new Error('Missing seed patient ID for concurrent reads')
    seedPatients.push(id)
  }

  console.log(`Setup: Created ${seedPatients.length} seed patients`)

  return {
    baseUrl,
    params,
    seedPatients,
  }
}

export default function({ baseUrl, params, seedPatients }) {
  // Mix of read (70%) and write (30%) operations
  const isRead = Math.random() < 0.7

  if (isRead) {
    group('read', () => {
      const patientId = seedPatients[Math.floor(Math.random() * seedPatients.length)]
      const start = Date.now()

      const res = http.get(
        `${baseUrl}/Patient/${patientId}`,
        { ...params, tags: { name: `${baseUrl}/Patient/{id}`, operation: 'read' } }
      )

      readLatency.add(Date.now() - start)

      const success = check(res, {
        'read status 200': (r) => r.status === 200,
        'read returns patient': (r) => {
          try {
            return r.json().resourceType === 'Patient'
          } catch { return false }
        }
      })

      successRate.add(success)
      if (!success) readErrors.add(1)
    })
  } else {
    group('write', () => {
      const p = createPatient(`Test-${__VU}-${__ITER}`)
      const start = Date.now()

      const res = http.post(
        `${baseUrl}/Patient`,
        JSON.stringify(p),
        { ...params, tags: { operation: 'write' } }
      )

      writeLatency.add(Date.now() - start)

      const success = check(res, {
        'write status 201': (r) => r.status === 201,
        'write returns patient': (r) => {
          try {
            return r.json().resourceType === 'Patient'
          } catch { return false }
        }
      })

      successRate.add(success)
      if (!success) writeErrors.add(1)
    })
  }

  // Small think time between operations
  sleep(Math.random() * 0.1)
}

export function teardown(data) {
  // Cleanup: delete seed patients
  const { baseUrl, params, seedPatients } = data
  for (const id of seedPatients) {
    http.del(`${baseUrl}/Patient/${id}`, null, { ...params, tags: { name: `${baseUrl}/Patient/{id}` } })
  }
  console.log(`Teardown: Deleted ${seedPatients.length} seed patients`)
}

export function handleSummary(data) {
  const readSummary = trendPercentiles(data.metrics.read_latency_ms)
  const writeSummary = trendPercentiles(data.metrics.write_latency_ms)
  const summary = {
    timestamp: new Date().toISOString(),
    test: 'concurrent-users',
    metrics: {
      read: {
        ...readSummary,
        errors: data.metrics.read_errors?.values?.count || 0,
      },
      write: {
        ...writeSummary,
        errors: data.metrics.write_errors?.values?.count || 0,
      },
      overall: {
        success_rate: data.metrics.success_rate?.values?.rate || 0,
        total_requests: data.metrics.http_reqs?.values?.count || 0,
        requests_per_second: data.metrics.http_reqs?.values?.rate || 0,
      }
    }
  }

  return {
    'benchmark-results/concurrent.json': JSON.stringify(summary, null, 2),
  }
}
