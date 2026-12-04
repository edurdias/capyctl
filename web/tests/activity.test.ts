// ADR 0040 (plan U13): Activity pages through the management event history.
// Its own file: the live snapshot it starts from is module state.
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import EventList from '../src/components/EventList.svelte';
import { cursor, installFetch, managementError, StreamMock } from './helpers';
import { button, deployment, DEPLOYMENT_ID, open, role, setUp, snapshotWith, tearDown, tick } from './fixtures';
import { EVENT_KINDS } from '../src/lib/types';
import { eventWord, readActivityPage } from '../src/lib/activity';

beforeEach(setUp);
afterEach(tearDown);

describe('Activity', () => {
  const EVENTS = '/management/v1/events';

  function page(stream: StreamMock, from: number, through: number) {
    for (let sequence = from; sequence <= through; sequence += 1) {
      stream.event(cursor(sequence), 'ready_committed', DEPLOYMENT_ID);
    }
  }

  // T47 T37 (ADR 0036 §6, SPEC R14): restart checks have an Activity label
  // and do not prevent the following event from being read. Use the history
  // reader directly so this test does not publish a snapshot into module state.
  it('names embedding restart checks and reads through the following event', async () => {
    expect(EVENT_KINDS).toContain('embedding_canary_checked');
    installFetch((call) => {
      const stream = new StreamMock(call.signal);
      stream.event(cursor(1), 'embedding_canary_checked', DEPLOYMENT_ID);
      stream.event(cursor(2), 'ready_committed', DEPLOYMENT_ID);
      return stream.response;
    });
    const result = await readActivityPage(cursor(0).split(':')[0], 2, new AbortController().signal);
    expect(result.events.map((event) => eventWord(event.kind))).toEqual([
      'Embedding checked after restart',
      'Ready',
    ]);
    expect(result.events.map((event) => event.cursor)).toEqual([cursor(1), cursor(2)]);
  });

  // T61 / ADR 0046 amendment 2026-12-02: administrators can identify the
  // desktop grant behind each lifecycle outcome, including after deletion.
  it.each([['start', 'Start'], ['park', 'Park'], ['stop', 'Stop'], ['delete', 'Delete']])(
    'shows the grant identity behind each desktop %s outcome',
    async (action, label) => {
      const grantId = '01M5E0PW0GTNAZM76H039K3YFY';
      for (const outcome of ['requested', 'accepted', 'refused'] as const) {
        const component = mount(EventList, {
          target: document.body,
          props: { events: [{
            cursor: cursor(1), kind: `desktop_action_${outcome}`,
            data: {
              api_version: '1', recorded_at_ms: '1793150000000', deployment_id: DEPLOYMENT_ID,
              operation_id: null, payload: { grant_id: grantId, grant_name: 'Panel', action },
            },
          }] },
        });
        try {
          flushSync();
          const row = document.querySelector('.events li')!;
          expect(row.textContent).toContain(`${label} ${outcome} from desktop`);
          expect(row.textContent).toContain(`Desktop grant “Panel” (${grantId})`);
          expect(row.textContent).toContain('a deleted model');
        } finally {
          await unmount(component);
        }
      }
    },
  );

  // T63: identify both the affected key and the named desktop that changed it.
  it('attributes a key revocation to its desktop grant', async () => {
    const id = '01M5E0PW0GTNAZM76H039K3YFY';
    const component = mount(EventList, { target: document.body, props: { events: [{
      cursor: cursor(1), kind: 'inference_key_revoked',
      data: { api_version: '1', recorded_at_ms: '1793150000000', deployment_id: null, operation_id: null,
        payload: { actor: 'desktop_grant', grant_id: id, grant_name: 'Panel', name: 'notebook' } },
    }] } });
    try {
      flushSync();
      const row = document.querySelector('.events li')!;
      expect(row.textContent).toContain('Inference key revoked');
      expect(row.textContent).toContain('Key: notebook');
      expect(row.textContent).toContain(`Desktop grant “Panel” (${id})`);
    } finally {
      await unmount(component);
    }
  });

  // T61 / ADR 0046: the normal operation receipt remains attributable when
  // the separate desktop outcome event could not be written.
  it('shows the operation and actor without a desktop outcome event', async () => {
    const principal = 'desktop:01M5E0PW0GTNAZM76H039K3YFY';
    const operation = '01BX5ZZKBKACTAV9WEVGEMMVS0';
    installFetch((call) => {
      const stream = new StreamMock(call.signal);
      stream.raw(`id: ${cursor(1)}\nevent: operation_command_accepted\ndata: ${JSON.stringify({
        api_version: '1', recorded_at_ms: '1793150000000', deployment_id: DEPLOYMENT_ID,
        operation_id: operation,
        payload: { principal_id: principal, operation_id: operation, deployment_id: DEPLOYMENT_ID },
      })}\n\n`);
      return stream.response;
    });
    const result = await readActivityPage(cursor(0).split(':')[0], 1, new AbortController().signal);
    expect(result.events.map((event) => event.kind)).toEqual(['operation_command_accepted']);
    const component = mount(EventList, { target: document.body, props: { events: result.events } });
    try {
      flushSync();
      const row = document.querySelector('.events li')!;
      expect(row.textContent).toContain('Action accepted');
      expect(row.textContent).toContain(`Actor: ${principal}`);
      expect(row.textContent).toContain(`Operation: ${operation}`);
      expect(row.textContent).toContain('a deleted model');
    } finally {
      await unmount(component);
    }
  });

  // SPEC R14: docs/operations/data-retention.md.
  it('states that older events are not kept once it reaches the retention boundary', async () => {
    const requests: Array<string | null> = [];
    role({
      snapshots: [snapshotWith([deployment()], 120)],
      route: (call) => {
        if (call.url !== EVENTS) {
          return undefined;
        }
        const after = call.headers.get('Last-Event-ID');
        if (after === cursor(120)) {
          // The shell's live stream.
          return new StreamMock(call.signal).response;
        }
        requests.push(after);
        if (after === cursor(70)) {
          const stream = new StreamMock(call.signal);
          page(stream, 71, 120);
          return stream.response;
        }
        if (after === cursor(20)) {
          return managementError(410, 'cursor_expired');
        }
        if (after === null) {
          // Pruned below 60: the oldest kept event is 60.
          const stream = new StreamMock(call.signal);
          page(stream, 60, 75);
          return stream.response;
        }
        throw new Error(`unexpected cursor ${after}`);
      },
    });
    await open('/activity');
    await tick();
    expect(requests).toEqual([cursor(70)]);
    expect(document.querySelectorAll('.events li')).toHaveLength(50);
    expect(document.body.textContent).not.toContain('Older events are not kept');

    button('Show older events').click();
    await tick();
    expect(requests).toEqual([cursor(70), cursor(20), null]);
    // 71..120, then 60..70 from the oldest kept event.
    expect(document.querySelectorAll('.events li')).toHaveLength(61);
    expect(document.body.textContent).toContain('Older events are not kept');
    expect(document.body.textContent).not.toContain('Show older events');
  });

  // SPEC R14: a short or failed stream is not a completed history page.
  it.each(['ended', 'terminal error'])('retries the same page without skipping after its stream %s', async (ending) => {
    const requests: Array<string | null> = [];
    role({
      snapshots: [snapshotWith([deployment()], 120)],
      route: (call) => {
        if (call.url !== EVENTS || call.headers.get('Last-Event-ID') === cursor(120)) {
          return undefined;
        }
        const after = call.headers.get('Last-Event-ID');
        requests.push(after);
        const stream = new StreamMock(call.signal);
        if (requests.length === 1) {
          page(stream, 71, 85);
          if (ending === 'terminal error') {
            stream.raw('event: management_stream_error\ndata: {"api_version":"1","error":{"code":"internal","resnapshot_required":false,"retryable":true}}\n\n');
          }
          stream.end();
        } else if (after === cursor(70)) {
          page(stream, 71, 120);
        } else if (after === cursor(20)) {
          page(stream, 21, 70);
        } else {
          throw new Error(`unexpected cursor ${after}`);
        }
        return stream.response;
      },
    });
    await open('/activity');
    await tick();
    expect(requests).toEqual([cursor(70)]);
    expect(document.querySelectorAll('.events li')).toHaveLength(0);
    expect(document.querySelector('[role="alert"]')).not.toBeNull();
    expect(document.body.textContent).not.toContain('Older events are not kept');

    button('Show older events').click();
    await tick();
    expect(requests).toEqual([cursor(70), cursor(70)]);
    expect(document.querySelectorAll('.events li')).toHaveLength(50);
    expect(document.querySelector('[role="alert"]')).toBeNull();

    button('Show older events').click();
    await tick();
    expect(requests).toEqual([cursor(70), cursor(70), cursor(20)]);
    expect(document.querySelectorAll('.events li')).toHaveLength(100);
  });
});
