import type { ObservedState } from './types';

// ADR 0040 (plan KTD15): the UI's wording is a code-keyed table here, so the
// server's messages (which the CLI prints) stay as they are. Words follow the
// user guide (docs/guide/how-it-works.md): ready, parked, stopped. Internal
// terms (leases, epochs, reservations, fencing) never appear (SPEC R15).

export type StateWord = 'ready' | 'parked' | 'stopped' | 'starting' | 'failed' | 'parking' | 'stopping' | 'checking';

export const STATE_WORDS: Record<ObservedState, StateWord> = {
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

// A suspended deployment reads as stopped (plan KTD9, KTD15). A state this
// build does not know reads as "checking" rather than a raw code.
export function stateWord(state: ObservedState, suspended = false): StateWord {
  if (suspended) {
    return 'stopped';
  }
  return STATE_WORDS[state] ?? 'checking';
}

export interface Refusal {
  // What went wrong, in the owner's words.
  reason: string;
  // What the owner can do about it.
  action: string;
}

// Every code the management envelope carries today
// (crates/capyctl-management/src: lib.rs `error`, configuration.rs
// `ConfigurationFailure::response`, events.rs `Failure`, engine_log.rs,
// drain.rs, enrollment.rs, metrics.rs, hosts.rs), plus `origin_refused`
// from ADR 0040's request checks (plan KTD5).
export const MANAGEMENT_REFUSALS: Record<string, Refusal> = {
  deployment_already_running: {
    reason: 'The targeted instances are recorded as running.',
    action: 'No start is needed; inspect status, or stop before starting again.',
  },
  failed_deployment_name_held: {
    reason: 'An earlier failed deployment still owns this name.',
    action: 'Retry its start, replace its configuration at the current revision, or delete it with --stop before reusing the name.',
  },
  'lmcache_unavailable:sleep_clears_cache': {
    reason: 'This engine cannot be verified to preserve LMCache when it parks.',
    action: 'Use an engine installation that preserves LMCache through sleep, or set lmcache to auto or off.',
  },
  admin_required: {
    reason: 'This action needs access from the CapyCTL box.',
    action: 'Run the administrative command on the box.',
  },
  sign_in_link_refused: {
    reason: 'This sign-in link cannot be used.',
    action: 'Run `capyctl open ui` on the box to create a new link.',
  },
  capability_missing: {
    reason: 'This host does not support the requested action.',
    action: 'Update CapyCTL on the host and reconnect it.',
  },
  toolchain_missing: {
    reason: 'The host is missing tools needed to install this engine.',
    action: 'Install the engine’s required tools on the host, then detect it again.',
  },
  unauthenticated: {
    reason: 'This browser is not signed in.',
    action: 'Run `capyctl open ui` on the box and open the link it prints.',
  },
  origin_refused: {
    reason: 'The request did not come from this CapyCTL page.',
    action: 'Reload the page from the address CapyCTL is served on and try again.',
  },
  invalid_request: {
    reason: 'CapyCTL did not accept the request.',
    action: 'Reload the page and try again. If it keeps happening, the UI and the server may be different versions.',
  },
  unsupported_media_type: {
    reason: 'CapyCTL did not accept the request format.',
    action: 'Reload the page and try again.',
  },
  identity_conflict: {
    reason: 'The host’s identity does not match what CapyCTL has on record.',
    action: 'Check which machine you are joining, then create a new invitation for it.',
  },
  host_not_revoked: {
    reason: 'This host is not revoked, so there is nothing to recover.',
    action: 'No action is needed.',
  },
  queue_full: {
    reason: 'CapyCTL is busy with other requests.',
    action: 'Wait a moment and try again.',
  },
  not_found: {
    reason: 'That item no longer exists.',
    action: 'Go back to the list; it may have been deleted.',
  },
  method_not_allowed: {
    reason: 'CapyCTL does not offer that action here.',
    action: 'Reload the page; the UI and the server may be different versions.',
  },
  internal: {
    reason: 'CapyCTL hit an internal error.',
    action: 'Try again. If it keeps happening, check the role’s log on the box.',
  },
  invalid_cursor: {
    reason: 'The live updates could not resume from where they left off.',
    action: 'The page reloads the current state by itself.',
  },
  cursor_expired: {
    reason: 'The live updates were away too long to catch up.',
    action: 'The page reloads the current state by itself.',
  },
  invalid_config: {
    reason: 'The model’s configuration is not valid.',
    action: 'Fix the field named in the details and try again.',
  },
  body_too_large: {
    reason: 'The request is too large.',
    action: 'Shorten the configuration and try again.',
  },
  deadline_exceeded: {
    reason: 'CapyCTL did not answer in time.',
    action: 'The change may already have happened. Check the current state on the host before trying again.',
  },
  unsupported_capability: {
    reason: 'This CapyCTL role or host cannot do that.',
    action: 'Upgrade the host or the role, then try again.',
  },
  revision_conflict: {
    reason: 'The model changed since this page loaded.',
    action: 'Review the current version and try again.',
  },
  idempotency_conflict: {
    reason: 'A different request was already sent with this request’s identity.',
    action: 'Start the action again from its button.',
  },
  route_conflict: {
    reason: 'Another model already uses that name.',
    action: 'Pick a different name.',
  },
  runtime_retained: {
    reason: 'The model’s engine is still being cleaned up.',
    action: 'Wait until the model shows stopped, then try again.',
  },
  delete_requires_cleanup: {
    reason: 'The model is still running or still being stopped.',
    action: 'Stop the model, or use Stop and delete, and wait until it shows stopped.',
  },
  reconciliation_required: {
    reason: 'CapyCTL is still checking what is running.',
    action: 'Wait a moment and try again.',
  },
  checkpoint_digest_pending: {
    reason: 'CapyCTL is still checking the model’s files.',
    action: 'Wait a moment and try again.',
  },
  checkpoint_mismatch: {
    reason: 'The model’s files do not match the ones recorded for it.',
    action: 'Check the model files on the host, or deploy a new version of the model.',
  },
  // weight_bytes is the weights this instance is sized with, not the source total.
  checkpoint_unusable: {
    reason: 'The model’s memory needs, measured from its files, do not fit this configuration.',
    action: 'Open the details for file-selection guidance, or change the memory limits or placement and save again.',
  },
  // T14 T44 / ADR 0029 §9: placement cannot bypass whole-model GPU sizing.
  llamacpp_split_memory_unsupported: {
    reason: 'This llama.cpp placement needs an explicit budget that meets built-in whole-model sizing.',
    action: 'Declare or raise the GPU memory budget so it holds the whole model, or use a custom engine with measured GPU and RAM resources for a real split on a discrete card.',
  },
  // SPEC §8.2 / ADR 0014 A25: a fixed share keeps its admitted denominator.
  fixed_share_memory_total_changed: {
    reason: 'The host’s memory capacity changed since this model was deployed.',
    action: 'Deploy the model again so its memory share uses the current capacity.',
  },
  model_source_pending: {
    reason: 'The model is still downloading on its host.',
    action: 'Wait for the download to finish, then try again.',
  },
  model_source_failed: {
    reason: 'The model’s download failed on its host.',
    action: 'Fix the model source or the host’s download settings, then save the model again.',
  },
  host_policy_denied: {
    reason: 'The host’s settings do not allow this.',
    action: 'Change the host’s settings on the box, or choose another host.',
  },
  capacity_blocked: {
    reason: 'There is not enough free memory, GPU or port room on the host.',
    action: 'Park or stop another model, or use Make room and start.',
  },
  host_ineligible: {
    reason: 'No allowed host can run this model right now.',
    action: 'Check the hosts’ health on the Hosts page, or allow another host.',
  },
  profile_not_published: {
    reason: 'No allowed host has the engine this model needs.',
    action: 'Add that engine on a host from the Engines page, then save the model again.',
  },
  startup_requires_empty_host: {
    reason: 'The model’s first start needs the whole host, because its memory use is not measured yet.',
    action: 'Use Make room and start to switch the other models out.',
  },
  switch_failed: {
    reason: 'Making room did not finish, so nothing was started.',
    action: 'Try again; models that were not switched out keep serving.',
  },
  still_stopping: {
    reason: 'A stop is still finishing, and new starts wait for it.',
    action: 'Wait until the stop finishes, then start again.',
  },
  lifecycle_conflict: {
    reason: 'The model’s current state does not allow that action.',
    action: 'Wait for the model to settle, then try again.',
  },
  host_not_found: {
    reason: 'That host is not known to CapyCTL.',
    action: 'Go back to the Hosts page; it may have been removed.',
  },
  // ADR 0040 (review blocker 2): Edit's `GET …/deployments/{id}/source` for a
  // deployment with no accepted document.
  deployment_not_found: {
    reason: 'That model is no longer deployed.',
    action: 'Go back to Models and refresh the list; it may have been deleted.',
  },
  forbidden: {
    reason: 'This engine log was written in debug mode and is never sent off the host.',
    action: 'Read it on the host itself.',
  },
  observation_stale: {
    reason: 'CapyCTL does not have a current view of this host.',
    action: 'Check that the host is connected and wait for its details to refresh before starting another change.',
  },
  snapshot_unavailable: {
    reason: 'CapyCTL could not read its current state.',
    action: 'Wait a moment and try again.',
  },
  // ADR 0040 §§10, 11: host administration.
  shutting_down: {
    reason: 'CapyCTL is shutting down.',
    action: 'Wait for CapyCTL to restart and check the current state before trying again.',
  },
  profile_in_use: {
    reason: 'A model still uses this engine profile.',
    action: 'Move or remove the models using this profile before removing it.',
  },
  profile_exists: {
    reason: 'An engine profile already uses that name.',
    action: 'Choose another name, or review the existing profile before changing it.',
  },
  profile_not_found: {
    reason: 'That engine profile no longer exists.',
    action: 'Refresh the engines list and choose an existing profile.',
  },
  publish_rejected: {
    reason: 'The running CapyCTL role did not accept the engine profile.',
    action: 'Check the host’s engines and configuration before making another change.',
  },
  confirmation_required: {
    reason: 'This engine change needs your approval.',
    action: 'Request a preview, review the command and its effects, then confirm it.',
  },
  custom_manifest_invalid: {
    reason: 'The custom engine manifest is not valid.',
    action: 'Correct the manifest using the details, then request a new preview.',
  },
  engine_unsupported: {
    reason: 'This engine installation does not support the requested setup.',
    action: 'Choose a supported engine installation or change the requested settings.',
  },
  // SPEC R01/T49; ADR 0038: unsupported in 0.2.x; the refusal code stays.
  'engine_unavailable_in_release:tensorrt_llm': {
    reason: 'TensorRT-LLM is not supported by CapyCTL.',
    action: 'Choose another engine. Remove a saved profile with `capyctl engine remove <name>`.',
  },
  host_admin_busy: {
    reason: 'The host is busy with other configuration changes.',
    action: 'Wait for those changes to finish, refresh the host’s details, then try again.',
  },
  reply_too_large: {
    reason: 'The host’s answer was too large to send.',
    action: 'Check the host’s configuration and engines directly before repeating a change.',
  },
  'host_capability_missing:host_admin': {
    reason: 'This host runs an older CapyCTL that cannot be managed from here.',
    action: 'Update CapyCTL on the host and restart it, then try again.',
  },
  host_upgrade_required: {
    reason: 'This host runs a CapyCTL too old to talk to this server.',
    action: 'Update CapyCTL on the host and restart it, then try again.',
  },
  outcome_unknown: {
    reason: 'The host did not return a confirmed answer, so the change may or may not have happened.',
    action: 'Check the host’s current configuration and engines before trying again.',
  },
  confirmation_stale: {
    reason: 'The host’s details changed after you reviewed the change.',
    action: 'Request a new preview, review it, and confirm again.',
  },
  // ADR 0044: engine installation refusals.
  'host_capability_missing:engine_install_v1': {
    reason: 'This host cannot prepare engines through CapyCTL.',
    action: 'Upgrade CapyCTL on the host and restart it before requesting a new preview.',
  },
  'server_capability_missing:engine_install_v1': {
    reason: 'This server cannot prepare engines through CapyCTL.',
    action: 'Upgrade the management role and restart it before requesting a new preview.',
  },
  invalid_engine_install: {
    reason: 'The engine installation input or its prerequisites are not valid.',
    action: 'Correct the field or prerequisite named in the details, then request a new preview.',
  },
  operation_conflict: {
    reason: 'This operation ID already belongs to a different installation request.',
    action: 'Inspect the existing operation; request a new preview only for a separate installation.',
  },
  operation_not_found: {
    reason: 'The host has no installation operation with that ID.',
    action: 'Check the selected host and the operation ID returned by the preview.',
  },
  install_root_unavailable: {
    reason: 'The role cannot use its selected home-directory installation location.',
    action: 'Provide a protected writable directory under the same user’s home; do not use sudo.',
  },
  python_unavailable: {
    reason: 'The exact Python interpreter declared by the installation is unavailable.',
    action: 'Supply the declared interpreter outside CapyCTL, then request a new preview.',
  },
  input_staging_full: {
    reason: 'The host has reached its temporary installation input limit.',
    action: 'Inspect existing operations and allow unused inputs to expire before uploading again.',
  },
  input_staging_busy: {
    reason: 'Another request is changing the host’s temporary installation inputs.',
    action: 'Wait for that request to finish, then inspect the operation before trying again.',
  },
  result_limit: {
    reason: 'The installation result is too large to transfer.',
    action: 'Inspect the operation and its completion record on the host.',
  },
  result_digest_mismatch: {
    reason: 'The transferred installation result failed its integrity check.',
    action: 'Read the same operation again; do not start another build.',
  },
  invalid_result_offset: {
    reason: 'The requested result chunk is outside the retained result.',
    action: 'Read the same operation again from the beginning.',
  },
  invalid_list_limit: {
    reason: 'The requested installation list size is outside the allowed range.',
    action: 'Use the default list size or the range named in the details.',
  },
  upload_digest_mismatch: {
    reason: 'The uploaded installation input failed its integrity check.',
    action: 'Check the local file and upload it again before requesting a new preview.',
  },
  upload_offset_mismatch: {
    reason: 'The uploaded chunk does not match the retained input.',
    action: 'Upload the unchanged file from the beginning, then request a new preview.',
  },
  input_limit: {
    reason: 'The installation input exceeds the allowed size or file count.',
    action: 'Reduce the input to the bounds named in the details.',
  },
  invalid_operation_id: {
    reason: 'The installation operation ID is not valid.',
    action: 'Use the exact operation ID returned by the preview.',
  },
  installation_failed: {
    reason: 'The engine installation failed on its host.',
    action: 'Inspect the private completion record on that host, fix the cause and review a new preview before starting another installation.',
  },
  git_version_unsupported: {
    reason: 'The host’s Git cannot safely fetch the installation source.',
    action: 'Provide trusted Git 2.37 or newer outside CapyCTL, then request a new installation preview. Check the found version in the operation details.',
  },
  installation_busy: {
    reason: 'The host is initializing a model, lacks build room or is changing another installation.',
    action: 'Wait for model initialization to finish, then check the operation status and available memory and disk space before trying again.',
  },
  installation_in_use: {
    reason: 'The installation is still used by a registered engine, a running process or a parked model.',
    action: 'Stop the deployments that use it and remove its engine registration, then uninstall it again.',
  },
  usage_unavailable: {
    reason: 'CapyCTL could not confirm whether the installation is still in use, so it was not removed.',
    action: 'Check that the host is connected, then try again.',
  },
  invalid_install_receipt: {
    reason: 'The installation’s completion record is missing or no longer matches the files on the host.',
    action: 'Check the installation’s status. If it is damaged, install the engine again before registering it.',
  },
  engine_install_accounting: {
    reason: 'CapyCTL could not record the installation because the host’s answer was incomplete or disagrees with its records.',
    action: 'Check the installation’s status before trying again.',
  },
  agent_unreachable: {
    reason: 'CapyCTL could not reach the role on the host, so the outcome is unknown.',
    action: 'Check the host’s engines list before trying again.',
  },
};

// Every code the router envelope carries today
// (crates/capyctl-router/src/chat.rs `err` and lib.rs `err_json`).
export const ROUTER_REFUSALS: Record<string, Refusal> = {
  deadline_exceeded: {
    reason: 'The request passed its deadline before the answer finished.',
    action: 'The engine may still be working; check the model’s status before deciding whether to send another request.',
  },
  unauthorized: {
    reason: 'The request was not signed in.',
    action: 'Sign in again with `capyctl open ui` on the box.',
  },
  request_too_large: {
    reason: 'The request body is too large.',
    action: 'Reduce it below the limit in the details and send it again.',
  },
  invalid_request: {
    reason: 'The model did not accept the request.',
    action: 'Check the message and its settings, then send it again.',
  },
  internal: {
    reason: 'CapyCTL hit an internal error.',
    action: 'Try again. If it keeps happening, check the role’s log on the box.',
  },
  unknown_model: {
    reason: 'No model with that name exists.',
    action: 'Pick a model from the list.',
  },
  queue_full: {
    reason: 'The model is busy with other requests.',
    action: 'Wait a moment and send it again.',
  },
  unsupported_parameter: {
    reason: 'The model’s engine does not support one of the request’s settings.',
    action: 'Remove that setting and send it again.',
  },
  cache_salt_unsupported: {
    reason: 'The model’s engine cannot keep this request’s cache separate.',
    action: 'Send it without the cache setting.',
  },
  api_mismatch: {
    reason: 'This model answers a different kind of request (chat or decisions).',
    action: 'Use the playground tab that matches the model.',
  },
  unsupported: {
    reason: 'The model’s engine cannot answer this kind of request.',
    action: 'Choose another model.',
  },
  insufficient_resources: {
    reason: 'There is not enough room on the host to start the model.',
    action: 'Park or stop another model, then send it again.',
  },
  conflict: {
    reason: 'The model is changing state.',
    action: 'Wait for it to settle, then send it again.',
  },
  deployment_stopped: {
    reason: 'The model is stopped.',
    action: 'Start the model, then send it again.',
  },
  deployment_inactive: {
    reason: 'The model only starts when you start it.',
    action: 'Start the model, then send it again.',
  },
  activation_uncertain: {
    reason: 'The model may still be starting.',
    action: 'Wait a moment and send it again.',
  },
  activation_failed: {
    reason: 'The model failed to start.',
    action: 'Open the model’s page to see why.',
  },
  unavailable: {
    reason: 'The model is not serving right now.',
    action: 'Wait a moment and send it again.',
  },
  shutting_down: {
    reason: 'The model’s engine is shutting down.',
    action: 'Wait a moment and send it again.',
  },
  engine_rejected: {
    reason: 'The model’s engine rejected the request.',
    action: 'Check the details, adjust the message or its settings, and send it again.',
  },
  engine_error: {
    reason: 'The model’s engine answered with an error.',
    action: 'Open the model’s page and check its engine log.',
  },
};

export interface RefusalText {
  reason: string;
  action: string | null;
  // The server's own message, shown under "Details".
  details: string;
}

// The server's message is the fallback for a code this table does not know.
export function describeRefusal(error: { code: string | null; message: string; envelope: 'management' | 'router' | 'none' }): RefusalText {
  const table = error.envelope === 'router' ? ROUTER_REFUSALS : MANAGEMENT_REFUSALS;
  const known = error.code !== null && Object.hasOwn(table, error.code) ? table[error.code] : undefined;
  if (known) {
    return { reason: known.reason, action: known.action, details: error.message };
  }
  return { reason: error.message || 'CapyCTL refused the request.', action: null, details: error.message };
}

// ADR 0040 §9: why a fit check could not decide, in guide wording.
export const UNKNOWN_FIT_REASONS: Record<string, string> = {
  host_offline: 'The host is not connected, so CapyCTL cannot tell whether the model fits.',
  no_observations: 'The host has not reported its memory yet, so CapyCTL cannot tell whether the model fits.',
  weights_unknown: 'The model’s size is not known until it is measured on the host, so CapyCTL cannot tell whether it fits.',
  llamacpp_launch_weights_unknown: 'The GGUF files llama.cpp will load have not been measured yet, so CapyCTL cannot tell whether the model fits.',
};
