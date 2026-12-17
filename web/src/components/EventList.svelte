<script lang="ts">
  import { eventWord } from '../lib/activity';
  import { snapshot } from '../lib/state';
  import type { ManagementEvent } from '../lib/types';
  import { relative } from '../lib/presentation';

  // SPEC R14, R15: events newest first, in the guide's words, with the model
  // each one is about.
  let { events, relativeTime = false }: { events: ManagementEvent[]; relativeTime?: boolean } = $props();

  function model(id: string | null): string {
    if (id === null) {
      return '';
    }
    return $snapshot?.deployments.find((d) => d.id === id)?.name ?? 'a deleted model';
  }

  // T61 / ADR 0046: the administrator sees which grant asked. Payload text
  // remains escaped; only the closed lifecycle verbs become action labels.
  function desktopAudit(kind: string): boolean {
    return kind === 'desktop_action_requested' || kind === 'desktop_action_accepted' || kind === 'desktop_action_refused';
  }

  function desktopAction(kind: string, action: unknown): string {
    const outcome = kind === 'desktop_action_accepted' ? 'accepted' : kind === 'desktop_action_refused' ? 'refused' : 'requested';
    switch (action) {
      case 'start': return `Start ${outcome} from desktop`;
      case 'park': return `Park ${outcome} from desktop`;
      case 'stop': return `Stop ${outcome} from desktop`;
      case 'delete': return `Delete ${outcome} from desktop`;
      default: return eventWord(kind);
    }
  }

  function when(ms: string): string {
    return new Date(Number(ms)).toLocaleString();
  }
</script>

<ol class="events">
  {#each events as event (event.cursor)}
    {@const keyChange = event.kind === 'inference_key_created' || event.kind === 'inference_key_revoked'}
    <li>
      <time title={when(event.data.recorded_at_ms)} datetime={new Date(Number(event.data.recorded_at_ms)).toISOString()}>{relativeTime ? `${relative(Number(event.data.recorded_at_ms))} ago` : when(event.data.recorded_at_ms)}</time>
      <span class="severity" class:failure={/failed|refused|uncertain|expired|exited/.test(event.kind)} aria-label={/failed|refused|uncertain|expired|exited/.test(event.kind) ? 'warning' : 'activity'}></span>
      <span class="what">{desktopAudit(event.kind) ? desktopAction(event.kind, event.data.payload.action) : eventWord(event.kind)}</span>
      {#if keyChange && typeof event.data.payload.name === 'string'}
        <span>Key: {event.data.payload.name}</span>
      {/if}
      {#if (desktopAudit(event.kind) || (keyChange && event.data.payload.actor === 'desktop_grant')) && typeof event.data.payload.grant_name === 'string' && typeof event.data.payload.grant_id === 'string'}
        <span class="grant">Desktop grant “{event.data.payload.grant_name}” ({event.data.payload.grant_id})</span>
      {:else if keyChange && event.data.payload.actor === 'administrator'}
        <span>Actor: administrator</span>
      {:else if keyChange && event.data.payload.actor === 'browser_session'}
        <span>Actor: signed-in browser</span>
      {/if}
      {#if event.kind === 'operation_command_accepted' && typeof event.data.payload.principal_id === 'string'}
        <span class="grant">Actor: {event.data.payload.principal_id}</span>
      {/if}
      {#if event.data.operation_id !== null}
        <span class="operation">Operation: {event.data.operation_id}</span>
      {/if}
      {#if event.data.deployment_id !== null}
        <span class="model">{model(event.data.deployment_id)}</span>
      {/if}
    </li>
  {/each}
</ol>

<style>
  .events {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  li {
    display: flex;
    flex-wrap: wrap;
    gap: 0.25rem 0.75rem;
    padding: 0.5rem 0;
    border-bottom: 1px solid var(--keystone-rule);
  }
  time {
    color: var(--keystone-muted);
    font-size: 0.875rem;
    min-width: 3rem;
  }
  .model {
    font-weight: 600;
  }
  .grant, .operation { overflow-wrap: anywhere; min-width: 0; }
  .severity { align-self: center; width: 6px; height: 6px; border-radius: 50%; background: var(--state-ready); }
  .severity.failure { background: var(--keystone-danger); }
</style>
