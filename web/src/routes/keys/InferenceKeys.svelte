<script lang="ts">
  import { onMount } from 'svelte';
  import ConfirmDialog from '../../components/ConfirmDialog.svelte';
  import Refusal from '../../components/Refusal.svelte';
  import { ApiError, request } from '../../lib/api';
  import { lostResponse } from '../../lib/operate';

  // SPEC §§10, 13.3 / ADR 0050: only this mounted page holds the creation response.
  type Key = { id: string; name: string; created_at_ms: number };
  const path = '/management/v1/inference/keys';
  let keys = $state<Key[]>([]);
  let loaded = $state(false);
  let authenticated = $state<boolean | undefined>(undefined);
  let busy = $state(false);
  let error = $state<ApiError | null>(null);
  let name = $state('');
  let issued = $state<{ key: Key; secret: string } | null>(null);
  let selection = $state<Key | null>(null);
  const valid = $derived(/^(?!ik_)[a-z0-9][a-z0-9._-]{0,31}$/.test(name));

  async function act(run: () => Promise<void>) {
    if (busy) return;
    busy = true;
    error = null;
    try { await run(); } catch (e) { error = e instanceof ApiError ? e : lostResponse(); } finally { busy = false; }
  }
  function load() { return act(async () => {
    const [list, status] = await Promise.all([
      request<{ keys: Key[] }>(path),
      request<{ inference_listener: { authenticated: boolean } | null }>('/management/v1/inference-listener'),
    ]);
    keys = list.keys;
    authenticated = status.inference_listener?.authenticated;
    loaded = true;
  }); }
  onMount(() => { void load(); });
  function create() { return act(async () => {
    issued = await request<{ key: Key; secret: string }>(path, { body: { name } });
    keys = [...keys, issued.key]; name = '';
  }); }
  function revoke() {
    const key = selection;
    selection = null;
    if (key) void act(async () => {
      await request(`${path}/${encodeURIComponent(key.id)}/revoke`, { body: {} });
      keys = keys.filter((k) => k.id !== key.id);
      if (issued?.key.id === key.id) issued = null;
    });
  }
</script>

<section>
  <h1>Inference keys</h1>
  <p class="muted">Give each client its own key to call your models. Revoking one client’s key leaves the others working.</p>
  {#if authenticated === false}
    <aside role="status"><strong>Inference authentication is off.</strong> Clients can call models without a key. Revoking a key won’t block access until you turn authentication on.</aside>
  {/if}
  {#if error}<Refusal {error} /><button type="button" disabled={busy} onclick={load}>Refresh keys</button>{/if}
  {#if loaded}
    <h2>Create a key</h2>
    <form onsubmit={(e) => { e.preventDefault(); if (valid && !issued) void create(); }}>
      <label for="key-name">Key name</label>
      <div class="fields"><input id="key-name" bind:value={name} maxlength="32" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="name-help" placeholder="e.g. notebook" /><button class="primary" disabled={busy || !valid || !!issued || keys.length >= 16}>Create key</button></div>
      <p id="name-help" class="muted">Use 1–32 lowercase letters, numbers, hyphens, underscores or dots. Start with a letter or number; <code>ik_</code> is reserved.</p>
    </form>
    {#if issued}
      <aside aria-label="One-time secret"><h3>Save the key for {issued.key.name}</h3><p>Copy this secret now. You won’t be able to look it up later.</p><code class="secret">{issued.secret}</code><button type="button" onclick={() => issued = null}>I’ve saved the key</button></aside>
    {/if}
    <header><h2>Active keys</h2><span>{keys.length} of 16</span></header>
    <ul>{#each keys as key (key.id)}<li><div><strong>{key.name}</strong><code>{key.id}</code><small>Created {new Date(key.created_at_ms).toLocaleString()}</small></div><button type="button" disabled={busy || keys.length <= 1} aria-label={`Revoke ${key.name}`} onclick={() => selection = key}>Revoke</button></li>{/each}</ul>
    {#if keys.length === 1}<p class="muted">Create a replacement before revoking the last key.</p>{:else if keys.length >= 16}<p class="muted">Revoke a key to free a slot.</p>{/if}
  {:else if !error}<p class="muted">Reading keys…</p>{/if}
  <ConfirmDialog open={selection !== null} title={`Revoke ${selection?.name ?? 'key'}?`} confirmLabel="Revoke key" onconfirm={revoke} oncancel={() => selection = null}><p>This key will no longer start requests. Requests already accepted will finish.</p></ConfirmDialog>
</section>

<style>
  section { max-width: 54rem; }
  h2 { margin-top: 1.75rem; }
  .fields, header, li { display: flex; align-items: center; gap: .75rem; }
  .fields { flex-wrap: wrap; margin-top: .4rem; }
  input { min-width: 0; max-width: 100%; font: inherit; color: var(--keystone-text); background: var(--keystone-bg); border: 1px solid var(--keystone-rule); border-radius: 6px; padding: .55rem .75rem; }
  aside { padding: 1rem; border-left: 3px solid var(--keystone-accent); background: var(--keystone-surface); }
  aside h3 { margin: 0; }
  .secret { display: block; overflow-wrap: anywhere; user-select: all; margin: .75rem 0; }
  header { justify-content: space-between; align-items: baseline; }
  header span, small { color: var(--keystone-muted); }
  ul { list-style: none; padding: 0; margin: 0; }
  li { justify-content: space-between; padding: .85rem 0; border-top: 1px solid var(--keystone-rule); }
  li div { min-width: 0; overflow-wrap: anywhere; }
  li code, small { display: block; margin-top: .2rem; }
</style>
