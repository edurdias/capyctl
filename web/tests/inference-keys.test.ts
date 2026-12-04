// T63 T03 T37 / ADR 0050: the secret disappears from page memory on navigation;
// revocation confirms the name but targets the ID even when a name is reusable.
import { afterEach, beforeEach, expect, it } from 'vitest';
import { button, dialog, open, role, setUp, snapshotWith, tearDown, tick } from './fixtures';
import { json } from './helpers';
import { navigate } from '../src/lib/router';

beforeEach(setUp);
afterEach(tearDown);
it('delivers once and confirms the selected key before revoking it', async () => {
  const base = '/management/v1/inference/keys';
  const initial = { name: 'default', id: 'ik_initial', created_at_ms: 1 };
  const key = { name: 'notebook', id: 'ik_new', created_at_ms: 2 };
  const secret = 'inference_' + 'a'.repeat(64);
  let keys = [initial];
  const api = role({ snapshots: [snapshotWith([])], route(call) {
    if (call.url === '/management/v1/inference-listener') return json({ inference_listener: { authenticated: false } });
    if (call.url === base && call.method === 'GET') return json({ keys });
    if (call.url === base && call.method === 'POST') { keys = [...keys, key]; return json({ key, secret }, 201); }
    if (call.url === `${base}/${key.id}/revoke`) { keys = [initial]; return json({ key, revoked: true }); }
  } });
  await open('/inference-keys');
  expect(document.querySelector('aside[role="status"]')?.textContent).toContain('Inference authentication is off');
  expect(button('Revoke').disabled).toBe(true);
  const input = document.querySelector<HTMLInputElement>('#key-name')!;
  input.value = key.name;
  input.dispatchEvent(new Event('input', { bubbles: true }));
  await tick();
  button('Create key').click();
  await tick();
  expect(document.querySelector('.secret')?.textContent).toBe(secret);
  expect(JSON.parse(api.posts()[0].body!)).toEqual({ name: key.name });
  navigate('/settings'); await tick(); navigate('/inference-keys'); await tick();
  expect(document.body.textContent).not.toContain(secret);
  expect(localStorage.length + sessionStorage.length).toBe(0);
  document.querySelector<HTMLButtonElement>('[aria-label="Revoke notebook"]')!.click(); await tick();
  expect(dialog().querySelector('h2')?.textContent).toBe('Revoke notebook?');
  button('Cancel', dialog()).click(); await tick();
  expect(api.posts()).toHaveLength(1);
  document.querySelector<HTMLButtonElement>('[aria-label="Revoke notebook"]')!.click(); await tick();
  button('Revoke key', dialog()).click(); await tick();
  expect(api.posts().at(-1)?.url).toBe(`${base}/${key.id}/revoke`);
  expect(button('Revoke').disabled).toBe(true);
});
