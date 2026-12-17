import type { DeploymentSnapshot, HintedAction, ObservedState } from './types';
import type { EngineRow, LatencyReport, LatencySeries, LoadDeployment, MemoryDomain } from './reads';

// ADR 0040, owner decision 2026-11-13: display-only calculations; the role
// remains the authority for actions, reservations and readings.
export function primaryAction(state: ObservedState): HintedAction | null {
  if (state === 'ready') return 'park';
  if (['parked', 'stopped', 'failed'].includes(state)) return 'start';
  return null;
}

export function gib(bytes: number): string {
  bytes = Math.max(0, bytes);
  for (const [unit, scale] of [['GiB', 1024 ** 3], ['MiB', 1024 ** 2], ['KiB', 1024]] as const) {
    if (bytes >= scale || (scale > 1024 && Number((bytes / (scale / 1024)).toFixed(1)) >= 1024)) {
      if (unit !== 'GiB' && bytes % scale === 0) return `${bytes / scale} ${unit}`;
      return `${(bytes / scale).toFixed(1)} ${unit}`;
    }
  }
  return `${bytes} B`;
}

// SPEC R10, R15: a GPU's own memory (VRAM) and host RAM are separate pools, and
// only GPU memory decides whether a model fits on a discrete GPU, so they are
// never added together. A host with no GPU domain (a unified-memory machine
// such as a GB10) has one pool that serves the GPU and the CPU alike.
export type MemoryPool = 'gpu' | 'ram' | 'unified';
export function memoryPool(domain: MemoryDomain, hostDomains: MemoryDomain[]): MemoryPool {
  if (domain.kind === 'device') return 'gpu';
  return hostDomains.some((d) => d.kind === 'device') ? 'ram' : 'unified';
}
export function memoryLabel(domain: MemoryDomain, hostDomains: MemoryDomain[]): string {
  const pool = memoryPool(domain, hostDomains);
  return pool === 'gpu' ? `GPU ${domain.device_id ?? domain.domain_id}` : pool === 'ram' ? 'Host RAM' : 'Unified memory (GPU and CPU)';
}
export interface MemoryTotals { gpuFree: number; gpuCapacity: number; ramFree: number; ramCapacity: number }
// Per host, then summed: unified memory counts as GPU memory, since that is
// the pool a model loads into there.
export function memoryTotals(hosts: MemoryDomain[][]): MemoryTotals {
  const totals: MemoryTotals = { gpuFree: 0, gpuCapacity: 0, ramFree: 0, ramCapacity: 0 };
  for (const domains of hosts) {
    for (const domain of domains) {
      if (domain.capacity_bytes <= 0 || domain.available_bytes < 0) continue;
      if (memoryPool(domain, domains) === 'ram') {
        totals.ramFree += domain.available_bytes;
        totals.ramCapacity += domain.capacity_bytes;
      } else {
        totals.gpuFree += domain.available_bytes;
        totals.gpuCapacity += domain.capacity_bytes;
      }
    }
  }
  return totals;
}
export function duration(seconds: number | null | undefined): string {
  if (seconds == null) return '–';
  return seconds >= 1 ? `${seconds.toFixed(1)} s` : `${(seconds * 1000).toFixed(0)} ms`;
}
export function relative(ms: number, now = Date.now()): string {
  const seconds = Math.max(0, Math.floor((now - ms) / 1000));
  return seconds < 60 ? `${seconds}s` : seconds < 3600 ? `${Math.floor(seconds / 60)}m` : seconds < 86400 ? `${Math.floor(seconds / 3600)}h` : `${Math.floor(seconds / 86400)}d`;
}
export function engineName(d: DeploymentSnapshot, engines: EngineRow[] = []): string {
  return engines.find((e) => e.deployments.includes(d.id) || e.deployments.includes(d.name))?.engine
    ?? d.development_controls.engine ?? d.instances.find((i) => i.engine)?.engine ?? '–';
}
export function reservation(d: DeploymentSnapshot): number {
  return d.instances.reduce((sum, i) => sum + (['stopped', 'failed'].includes(i.observed_state) ? 0
    : i.observed_state === 'parked' ? (d.parked?.bytes ?? 0) : (i.startup?.bytes ?? d.startup?.bytes ?? 0)), 0);
}
export interface MemorySegment { id: string; name: string; bytes: number; parked: boolean; colour: number }
// The pool comes from `memoryPool`: the server sends `device` and `system`
// kinds only, never `host` or `unified`, so matching those strings drew a
// model's whole footprint in host RAM and no parked memory on unified hosts.
export function memorySegments(deployments: DeploymentSnapshot[], host: string, domain: MemoryDomain, pool: MemoryPool): MemorySegment[] {
  return deployments.flatMap((d, colour) => [false, true].flatMap((parked) => {
    let bytes = 0;
    for (const i of d.instances) {
      if (i.host_id !== host || ['stopped', 'failed'].includes(i.observed_state) || (i.observed_state === 'parked') !== parked) continue;
      // ADR 0019 / SPEC R10: a device budget belongs only to the
      // instance's assigned GPUs, split evenly across that assignment.
      const devices = Array.isArray(i.devices) ? i.devices.flatMap((device) =>
        typeof device === 'string' ? [device] : device && typeof device.id === 'string' ? [device.id] : []) : [];
      if (pool === 'gpu' && !devices.includes(domain.device_id ?? domain.domain_id)) continue;
      const measured = parked ? d.parked?.measured?.find((m) => m.host_id === host && m.domain === domain.domain_id) : undefined;
      const startup = i.startup ?? d.startup;
      // A total parked reservation is not evidence of residence in RAM.
      bytes += parked ? measured?.bytes ?? (pool === 'unified' ? d.parked?.bytes ?? 0 : 0)
        : pool === 'gpu' ? (startup?.device_bytes ?? startup?.bytes ?? 0) / devices.length
        : pool === 'ram' ? startup?.host_bytes ?? (startup?.device_bytes ? 0 : startup?.bytes) ?? 0
        : startup?.bytes ?? 0;
    }
    return bytes > 0 ? [{ id: `${d.id}:${parked ? 'parked' : 'active'}`, name: d.name, bytes, parked, colour: colour % 6 }] : [];
  }));
}
export function kvPercent(load: LoadDeployment | null | undefined): number | null {
  const samples = (load?.instances ?? []).flatMap((i) => i.sample?.fresh && i.sample.engine?.kv_usage_ppm != null ? [i.sample.engine.kv_usage_ppm] : []);
  return samples.length ? samples.reduce((a, b) => a + b, 0) / samples.length / 10000 : null;
}
export function currentSeries(report: LatencyReport, deployment: DeploymentSnapshot): LatencySeries[] {
  // SPEC §17 / R13: retained histograms from another launch are not current.
  return report.deployments.find((d) => d.deployment_id === deployment.id)?.instances
    .filter((scope) => scope.generation != null
      && deployment.instances.some((i) => (scope.instance === null || i.index === scope.instance)
        && i.generation != null && i.generation === String(scope.generation)))
    .flatMap((scope) => scope.series) ?? [];
}
export function timing(series: LatencySeries[], metric: 'ttft' | 'tpot' | 'request'): LatencySeries | undefined {
  // SPEC §17: use the role's canonical histogram names (timing.rs and
  // protocol/reports.rs). Router TTFT includes queue/activation; the engine
  // inter-token histogram supplies per-stream TPOT. Never average percentiles.
  const names = {
    ttft: ['router_time_to_first_content', 'engine_time_to_first_token'],
    tpot: ['engine_inter_token_latency'],
    request: ['router_total', 'engine_e2e_request_latency'],
  }[metric];
  for (const name of names) {
    const match = series.find((s) => s.name === name && s.source === (name.startsWith('router_') ? 'keystone' : 'engine'));
    if (match) return match;
  }
  return undefined;
}
// One stream's decode rate: tokens divided by the time that produced them,
// which is 1 / the mean inter-token latency (sum / count). It is what the
// playground measures per answer. 1 / p50 is not: the engine's buckets are
// wide (vLLM's 10–25 ms bucket held 477 of 503 tokens), so an interpolated
// median read 56 tokens/s where the stream ran at 63.
export function streamRate(tpot: LatencySeries | undefined): number | null {
  const mean = tpot?.mean_seconds;
  return mean != null && mean > 0 ? 1 / mean : null;
}
export function trend(samples: (number | null)[], value: number | null, capacity = 24): (number | null)[] {
  return [...samples.slice(-(capacity - 1)), value];
}
export function sparkPoints(samples: (number | null)[]): string {
  const values = samples.filter((v): v is number => v !== null);
  const min = Math.min(...values), max = Math.max(...values);
  return samples.flatMap((v, i) => v === null ? [] : [`${i * 100 / Math.max(1, samples.length - 1)},${24 - (v - min) * 20 / (max - min || 1)}`]).join(' ');
}
