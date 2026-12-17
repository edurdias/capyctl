/// <reference types="node" />
// ADR 0040 (plan KTD15, U12): refusal and state wording.
import { readdirSync, readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { describe, expect, it } from 'vitest';
import { parseError } from '../src/lib/api';
import type { ObservedState } from '../src/lib/types';
import { describeRefusal, MANAGEMENT_REFUSALS, ROUTER_REFUSALS, STATE_WORDS, stateWord, UNKNOWN_FIT_REASONS } from '../src/lib/vocabulary';

// Read Rust directly: these files are outside Vite's web-root allowlist.
function rustSources(directory: URL): string[] {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const path = new URL(entry.name + (entry.isDirectory() ? '/' : ''), directory);
    if (entry.isDirectory()) return rustSources(path);
    return entry.isFile() && entry.name.endsWith('.rs') ? [readFileSync(path, 'utf8')] : [];
  });
}

const sourceRoot = pathToFileURL(`${process.cwd()}/../crates/`);
const agentSourceDirectory = new URL('keystone-agent/src/', sourceRoot);
const managementSources = [
  ...rustSources(new URL('keystone-management/src/', sourceRoot)),
  ...rustSources(new URL('host_admin/', agentSourceDirectory)),
  ...rustSources(new URL('engine_install/', agentSourceDirectory)),
  ...readdirSync(agentSourceDirectory, { withFileTypes: true })
    .filter((entry) => entry.isFile() && /^host_admin.*\.rs$/.test(entry.name))
    .map((entry) => readFileSync(new URL(entry.name, agentSourceDirectory), 'utf8')),
];

// Fit reasons originate in the store preview, then pass through management.
const fitSource = readFileSync(new URL('keystone-store/src/managed_configuration.rs', sourceRoot), 'utf8').split('#[cfg(test)]')[0];
const UNKNOWN_FIT_CODES = [...new Set([
  'host_offline',
  ...Array.from(fitSource.matchAll(/HostFit::Unknown\("([a-z_]+)"\)/g), (match) => match[1]),
])].sort();

function managementCodes(sources: string[]): string[] {
  const codes = new Set<string>();
  const patterns = [
    /StatusCode::[A-Z_]+\s*,\s*"([a-z][a-z_:]+)"/g,
    /(?:"code"|\bcode)\s*:\s*"([a-z][a-z_:]+)"/g,
    /\b(?:error|refusal)\(\s*"([a-z][a-z_:]+)"/g,
    // Host-admin wire error constants; unrelated string constants do not match.
    /\bconst\s+(?:CONFIRMATION_\w+|DEADLINE_EXCEEDED|HOST_ADMIN_BUSY|REPLY_TOO_LARGE)\s*:\s*&str\s*=\s*"([a-z][a-z_:]+)"/g,
    // The host-admin closed-code conversion passes through these wire codes.
    /"([a-z][a-z_:]+)"\s*=>\s*"\1"/g,
  ];
  for (const source of sources) {
    const production = source.split('#[cfg(test)]')[0];
    for (const pattern of patterns) {
      for (const match of production.matchAll(pattern)) codes.add(match[1]);
    }
  }
  return [...codes].sort();
}

// These codes arrive through typed controller failures, not literal management
// constructors. Keep this small boundary explicit rather than duplicating all codes.
const MANAGEMENT_CODES = [...new Set([
  ...managementCodes(managementSources),
  'host_capability_missing:host_admin',
  'host_upgrade_required',
  'outcome_unknown',
  'fixed_share_memory_total_changed',
  'engine_unavailable_in_release:tensorrt_llm',
  'llamacpp_split_memory_unsupported',
  'host_capability_missing:engine_install_v1',
  'server_capability_missing:engine_install_v1',
  // T58 / ADR 0044: grouped/default installer conversions are not identity arms.
  'installation_busy',
  'python_unavailable',
  'invalid_engine_install',
  'installation_failed',
])].sort();

// Every code the router envelope carries (crates/keystone-router/src/chat.rs).
const ROUTER_CODES = [
  'unauthorized',
  'request_too_large',
  'invalid_request',
  'internal',
  'unknown_model',
  'queue_full',
  'unsupported_parameter',
  'cache_salt_unsupported',
  'api_mismatch',
  'unsupported',
  'engine_unavailable_in_release:tensorrt_llm',
  'insufficient_resources',
  'conflict',
  'deployment_stopped',
  'deployment_inactive',
  'activation_uncertain',
  'activation_failed',
  'unavailable',
  'shutting_down',
  'engine_rejected',
  'engine_error',
  'deadline_exceeded',
];

// SPEC R15: internal terms never reach the owner.
const INTERNAL_TERMS = /\b(lease|leases|epoch|epochs|reservation|reservations|fencing|fenced)\b/i;

describe('refusal vocabulary', () => {
  it.each(MANAGEMENT_CODES)('maps management code %s to a reason and an action', (code) => {
    const text = describeRefusal(parseError(409, { api_version: '1', error: { code, message: 'server text', retryable: false, operation_id: null, details: {} } }));
    expect(text.reason).not.toBe('');
    expect(text.reason).not.toBe('server text');
    expect(text.action).toBeTruthy();
    expect(text.details).toBe('server text');
  });

  // T61 / ADR 0046: management scope and CLI storage refusals share exact wording.
  it.each([
    ['desktop_scope_refused', 'This desktop authorization does not allow that action.', 'Ask the role owner for the required desktop scope, or open the full UI.'],
    ['desktop_grant_limit', 'Keystone already has as many desktop authorizations as it allows.', 'Revoke a desktop authorization you no longer use, then try again.'],
    ['desktop_grant_name_taken', 'A desktop permission with this name already exists.', 'Choose another name, or revoke the existing permission before creating it again.'],
    ['deployment_already_running', 'The targeted instances are recorded as running.', 'No start is needed; inspect status, or stop before starting again.'],
    ['desktop_action_limit', 'Too many actions from this desktop permission this week.', 'Wait for the desktop action limit to reset, or open the full UI.'],
    ['desktop_storage_unsafe', 'The desktop credential cannot be stored or read safely here.', 'Choose a private directory and file owned by the desktop user.'],
  ])('pins desktop refusal %s to its public reason and action', (code, reason, action) => {
    const text = describeRefusal(parseError(403, {
      api_version: '1',
      error: { code, message: 'private diagnostic', retryable: false, operation_id: null, details: {} },
    }));
    expect({ reason: text.reason, action: text.action }).toEqual({ reason, action });
  });

  it.each(ROUTER_CODES)('maps router code %s to a reason and an action', (code) => {
    const text = describeRefusal(parseError(503, { code, message: 'server text', retryable: true }));
    expect(text.reason).not.toBe('');
    expect(text.reason).not.toBe('server text');
    expect(text.action).toBeTruthy();
  });

  it('covers the Rust management and host-admin error constructors', () => {
    expect(managementSources.length).toBeGreaterThan(0);
    expect(MANAGEMENT_REFUSALS).toHaveProperty('shutting_down');
    expect(MANAGEMENT_CODES).toContain('profile_exists');
    expect(MANAGEMENT_CODES).toContain('llamacpp_split_memory_unsupported');
    for (const code of MANAGEMENT_CODES) expect(MANAGEMENT_REFUSALS).toHaveProperty(code);
    expect(Object.keys(ROUTER_REFUSALS).sort()).toEqual([...ROUTER_CODES].sort());
  });

  // T57–T58 / SPEC §15.3 / ADR 0044: status carries literal worker codes too.
  it('covers worker job status and bounded registration codes', () => {
    const workerCodes = new Set<string>([
      'completion_record_unavailable',
      'registration_verification_timeout',
      'registration_verification_cancelled',
    ]);
    for (const name of ['mod', 'process', 'archive', 'inputs', 'limits', 'safe_fs']) {
      const source = readFileSync(new URL(`engine_install/${name}.rs`, agentSourceDirectory), 'utf8');
      for (const match of source.matchAll(/Error::refuse\(\s*(?:format!\(\s*)?"([a-z_]+)(?=[":])/g)) {
        workerCodes.add(match[1]);
      }
    }
    for (const code of workerCodes) {
      expect(MANAGEMENT_REFUSALS, code).toHaveProperty(code);
      expect(MANAGEMENT_REFUSALS[code].reason).toBeTruthy();
      expect(MANAGEMENT_REFUSALS[code].action).toBeTruthy();
    }
    expect(MANAGEMENT_REFUSALS.patch_inspection_limit.action).toContain('8 MiB');
    expect(MANAGEMENT_REFUSALS.invalid_install_receipt.action).toContain('Do not repair or recreate');
  });

  // T19 T47: a host transport bound is not an engine rejection; its actual
  // byte limit stays visible for chat, embeddings and extraction requests.
  it('keeps the host body limit in request-size refusal details', () => {
    const message = 'inference request exceeds host body limit of 8388608 bytes';
    const text = describeRefusal(parseError(413, { code: 'request_too_large', message }));
    expect(text.reason).toBe('The request body is too large.');
    expect(text.action).toContain('limit in the details');
    expect(text.details).toBe(message);
    expect(text.reason).not.toContain('engine');
  });

  // T14: keep server operands and the guide reference in details, not action copy.
  it('keeps checkpoint sizing operands and the guide reference in details', () => {
    const guide = '"Selecting model source files" in the configuration guide (docs/operations/configuration.md)';
    const message = `the derived KV cache (request_bytes=21474836480 minus weight_bytes=17179869184 minus margin_bytes=8589934592) is not positive (derived_kv_cache_bytes=-4294967296); see ${guide}. For a Hugging Face source, select files only after checking everything the loader needs.`;
    const text = describeRefusal(parseError(409, {
      api_version: '1',
      error: { code: 'checkpoint_unusable', message, retryable: false, operation_id: null, details: {} },
    }));
    expect(text.reason).toBe('The model’s memory needs, measured from its files, do not fit this configuration.');
    expect(text.action).toBe('Open the details for file-selection guidance, or change the memory limits or placement and save again.');
    for (const operand of ['request_bytes', 'weight_bytes', 'margin_bytes', 'derived_kv_cache_bytes']) {
      expect(text.details).toContain(operand);
      expect(text.action).not.toContain(operand);
    }
    expect(text.details).toContain(guide);
    expect(text.action).not.toContain('docs/');
    expect(text.details).toBe(message);
  });

  it('extracts error codes without treating unrelated Rust strings as refusals', () => {
    expect(managementCodes([`
      let engine = "not_a_refusal";
      let details = json!({"name": "another_unrelated_value"});
      error(StatusCode::CONFLICT, "profile_in_use", false);
      error("engine_unsupported", "explanation");
      Failure { code: "observation_stale".into(), message: "details".into() };
      json!({"code": "invalid_config"});
      pub const CONFIRMATION_STALE: &str = "confirmation_stale";
      pub const OTHER: &str = "not_an_error";
      #[cfg(test)]
      fn test_only() { error("test_only_code", "details"); }
    `])).toEqual([
      'confirmation_stale', 'engine_unsupported', 'invalid_config',
      'observation_stale', 'profile_in_use',
    ]);
  });

  it.each([
    'shutting_down', 'profile_in_use', 'profile_exists', 'publish_rejected',
    'confirmation_required', 'custom_manifest_invalid', 'engine_unsupported',
    'host_admin_busy', 'reply_too_large', 'host_upgrade_required',
    'observation_stale', 'outcome_unknown', 'confirmation_stale',
  ])('provides plain reasons and actions for host-admin code %s', (code) => {
    expect(MANAGEMENT_REFUSALS[code]?.reason).toBeTruthy();
    expect(MANAGEMENT_REFUSALS[code]?.action).toBeTruthy();
  });

  // T68: keep the server's profile-specific command alongside the remedy.
  it('explains a removed engine without suggesting a retry', () => {
    const message = 'TensorRT-LLM is not supported; remove this profile with `keystone engine remove old-gpu`';
    const text = describeRefusal(parseError(400, {
      api_version: '1',
      error: { code: 'engine_unavailable_in_release:tensorrt_llm', message, retryable: false, operation_id: null, details: {} },
    }));
    expect(text.reason).toContain('removed TensorRT-LLM in 0.3.0');
    expect(text.action).toContain('Choose a supported profile');
    expect(text.action).not.toMatch(/retry|try again/i);
    expect(text.details).toBe(message);
  });

  // T14 T44 / issue #337: actual no-budget check and selected-GGUF sizing
  // diagnostics, not a fabricated invalid_config message or generic fallback.
  it.each([
    [
      'no-budget check',
      'engine_config.extra_args',
      'llamacpp_split_memory_unsupported at `engine_config.extra_args`: cannot derive this llama.cpp deployment\'s memory: `--override-tensor` sets weight or KV-cache placement; declare engine_config.memory.request, engine_config.memory.kv_cache, or resources. The built-in engine still uses whole-model GPU accounting. For CPU/GPU offload, register a custom engine with `keystone engine add --custom`, then declare both `resources.gpu` and `resources.ram`; see docs/guide/engines.md#example-llamacpp-cpu-offload',
    ],
    [
      'selected-GGUF sizing',
      'resources',
      'Invalid deployment configuration: llamacpp_split_memory_unsupported at `resources`: the checkpoint\'s weights fill the declared Ready allocation; raise it; `--override-tensor` sets weight or KV-cache placement. The built-in llama.cpp engine reserves GPU memory for the whole model; CPU placement does not reduce that bound. Host memory for the CPU part counts only through `resources.ram`. Raise the GPU budget so it holds the whole model. For CPU/GPU offload, register a custom engine with `keystone engine add --custom`, then declare both `resources.gpu` and `resources.ram`; see docs/guide/engines.md#example-llamacpp-cpu-offload',
    ],
  ])('explains the typed llama.cpp refusal (%s)', (_source, path, message) => {
    const text = describeRefusal(parseError(400, {
      api_version: '1',
      error: { code: 'llamacpp_split_memory_unsupported', message, retryable: false, operation_id: null, details: { path } },
    }));
    expect(text.reason).toBe('This llama.cpp placement needs an explicit budget that meets built-in whole-model sizing.');
    expect(text.action).toContain('Declare or raise the GPU memory budget so it holds the whole model');
    expect(text.action).toContain('custom engine');
    expect(text.action).toContain('GPU and RAM');
    expect(text.action).toContain('discrete card');
    expect(text.action).not.toMatch(/retry|try again/i);
    expect(text.details).toBe(message);
    expect(text.details).toContain('resources.ram');
    expect(text.details).toContain('docs/guide/engines.md#example-llamacpp-cpu-offload');
    if (_source === 'selected-GGUF sizing') {
      expect(text.details).toContain('Raise the GPU budget so it holds the whole model.');
    }
  });

  // T14 T44: aggregate checkpoint bytes cannot prove selected-GGUF fit.
  it('explains why llama.cpp fit remains unknown without loaded-file measurements', () => {
    expect(UNKNOWN_FIT_CODES).toContain('llamacpp_launch_weights_unknown');
    for (const code of UNKNOWN_FIT_CODES) {
      expect(UNKNOWN_FIT_REASONS[code]).toBeTruthy();
      expect(UNKNOWN_FIT_REASONS[code]).not.toMatch(INTERNAL_TERMS);
    }
    const reason = UNKNOWN_FIT_REASONS.llamacpp_launch_weights_unknown;
    expect(reason).toContain('GGUF files llama.cpp will load');
    expect(reason).toContain('have not been measured');
    expect(reason).toContain('cannot tell whether the model fits');
    expect(reason).not.toMatch(INTERNAL_TERMS);
  });

  it('does not promise that retrying a timed-out host change is safe', () => {
    const { reason, action } = MANAGEMENT_REFUSALS.deadline_exceeded;
    expect(reason).toContain('did not answer');
    expect(action).toContain('may already have happened');
    expect(action).toContain('Check the current state');
    expect(action).not.toMatch(/does not repeat|safe.*retry|retry safely/i);
  });

  // T08 T30: healthy running state and a retained failed name have distinct
  // recovery actions; neither should be described as uncertain cleanup.
  it('explains an already-running deployment without suggesting cleanup', () => {
    const text = describeRefusal(parseError(409, {
      api_version: '1',
      error: { code: 'deployment_already_running', message: 'already running', retryable: false, operation_id: null, details: {} },
    }));
    expect(text.reason).toBe('The targeted instances are recorded as running.');
    expect(text.action).toContain('No start is needed');
    expect(text.action).not.toMatch(/cleanup|retry/i);
  });

  it('explains how to recover a name retained after failed activation', () => {
    const text = describeRefusal(parseError(409, {
      api_version: '1',
      error: { code: 'failed_deployment_name_held', message: 'name held', retryable: false, operation_id: null, details: {} },
    }));
    expect(text.reason).toBe('An earlier failed deployment still owns this name.');
    expect(text.action).toContain('current revision');
    expect(text.action).toContain('--stop');
  });

  // T14: the server's exact field/value/range and decimal-quantity hint stay
  // visible rather than being replaced by generic invalid-config wording.
  it.each([
    'resource_policy.queue.request_deadline: given 43200000 ms; allowed range: 1 to 3600000 ms',
    'resources.gpu: quantity is not an integral base unit; use 7782MiB instead',
  ])('preserves configuration diagnostic details: %s', (message) => {
    const text = describeRefusal(parseError(400, {
      api_version: '1',
      error: { code: 'invalid_config', message, retryable: false, operation_id: null, details: {} },
    }));
    expect(text.reason).toBeTruthy();
    expect(text.action).toBeTruthy();
    expect(text.details).toBe(message);
  });

  // T19 T45: deadline diagnostics must not promise the backend did no work.
  it('explains deadline expiry without promising safe replay', () => {
    const text = describeRefusal(parseError(504, {
      code: 'deadline_exceeded', message: 'completion unverified', retryable: false,
    }));
    expect(text.reason).toContain('deadline');
    expect(text.action).toContain('may still be working');
    expect(text.action).not.toMatch(/send it again|retry safely/i);
    expect(text.details).toBe('completion unverified');
  });

  it('falls back to the server message for an unknown code in either envelope', () => {
    const management = describeRefusal(parseError(409, { api_version: '1', error: { code: 'brand_new', message: 'The server explains.', retryable: false, operation_id: null, details: {} } }));
    expect(management).toEqual({ reason: 'The server explains.', action: null, details: 'The server explains.' });
    const router = describeRefusal(parseError(400, { code: 'brand_new', message: 'The router explains.' }));
    expect(router).toEqual({ reason: 'The router explains.', action: null, details: 'The router explains.' });
  });

  it('keeps internal terms out of every reason and action', () => {
    for (const refusal of [...Object.values(MANAGEMENT_REFUSALS), ...Object.values(ROUTER_REFUSALS)]) {
      expect(refusal.reason).not.toMatch(INTERNAL_TERMS);
      expect(refusal.action).not.toMatch(INTERNAL_TERMS);
    }
  });

  // T59 / ADR 0046: desktop status cannot reflect raw diagnostic text.
  // Keep its fixed Rust reason/action pairs in step with this vocabulary.
  it('keeps desktop refusal text identical to the web vocabulary', () => {
    const rust = readFileSync(new URL('keystone-management/src/desktop/vocabulary.rs', sourceRoot), 'utf8');
    const pairs = [...rust.matchAll(/"((?:\\.|[^"\\])*)"\s*=>\s*\(\s*"((?:\\.|[^"\\])*)",\s*"((?:\\.|[^"\\])*)"/g)];
    expect(pairs.length).toBeGreaterThan(50);
    for (const [, code, reason, action] of pairs) {
      expect({ reason: JSON.parse(`"${reason}"`), action: JSON.parse(`"${action}"`) })
        .toEqual(MANAGEMENT_REFUSALS[code]);
    }
  });
});

// T22: launch failures use the operation hint supplied by the server.
describe('placement vocabulary', () => {
  it.each([
    'placement_inventory_changed', 'placement_mapping_missing',
    'placement_digest_mismatch', 'placement_observation_failed', 'placement_mismatch',
  ])('does not duplicate server operation hints for %s', (code) => {
    expect(Object.hasOwn(MANAGEMENT_REFUSALS, code)).toBe(false);
  });
});

describe('state words', () => {
  it('uses the guide words for every snapshot state', () => {
    const expected: Record<ObservedState, string> = {
      ready: 'ready',
      parked: 'parked',
      stopped: 'stopped',
      failed: 'failed',
      starting: 'starting',
      waking: 'starting',
      queued: 'starting',
      parking: 'parking',
      stopping: 'stopping',
      uncertain: 'checking',
      reconciling: 'checking',
    };
    expect(STATE_WORDS).toEqual(expected);
  });

  it('reads a suspended deployment as stopped', () => {
    expect(stateWord('ready', true)).toBe('stopped');
  });
});
