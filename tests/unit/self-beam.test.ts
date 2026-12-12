import { expect } from 'chai';
import type { SupabaseClient } from '@supabase/supabase-js';
import { parkSelfBeamOccupant, retireParkedSelfBeams } from '../../src/lib/self-beam';

type Row = Record<string, unknown>;

/** Tiny in-memory stand-in for the bits of supabase-js self-beam.ts uses. */
function fakeSupabase(rows: Row[]) {
  const removed: string[] = [];
  const from = () => {
    const filters: Array<(r: Row) => boolean> = [];
    let patch: Row | null = null;
    const match = () => rows.filter((r) => filters.every((f) => f(r)));
    const q = {
      select: () => q,
      update: (p: Row) => { patch = p; return q; },
      eq: (c: string, v: unknown) => { filters.push((r) => r[c] === v); return q; },
      in: (c: string, vs: unknown[]) => { filters.push((r) => vs.includes(r[c])); return q; },
      limit: () => q,
      then: (resolve: (v: { data: Row[]; error: null }) => unknown) => {
        const hit = match();
        if (patch) hit.forEach((r) => Object.assign(r, patch));
        return Promise.resolve({ data: hit, error: null }).then(resolve);
      },
    };
    return q;
  };
  const storage = {
    from: () => ({ remove: (paths: string[]) => { removed.push(...paths); return Promise.resolve({}); } }),
  };
  return { client: { from, storage } as unknown as SupabaseClient, removed };
}

describe('self-beam', () => {
  it('parks a live self beam so a viewer beam can go live', async () => {
    const rows = [{ id: 1, element_id: 'e1', status: 'active', payment_method: 'streamer' }];
    const { client } = fakeSupabase(rows);
    const r = await parkSelfBeamOccupant(client, 'e1');
    expect(r).to.deep.equal({ viewerBusy: false, parkedId: 1 });
    expect(rows[0].status).to.equal('parked');
    expect(rows[0].ended_at).to.be.a('string');
  });

  it('reports a viewer beam as busy and parks nothing', async () => {
    const rows = [{ id: 2, element_id: 'e1', status: 'active', payment_method: 'free' }];
    const { client } = fakeSupabase(rows);
    const r = await parkSelfBeamOccupant(client, 'e1');
    expect(r).to.deep.equal({ viewerBusy: true, parkedId: null });
    expect(rows[0].status).to.equal('active');
  });

  it('treats an empty slot as free', async () => {
    const { client } = fakeSupabase([{ id: 3, element_id: 'e2', status: 'active', payment_method: 'streamer' }]);
    expect(await parkSelfBeamOccupant(client, 'e1')).to.deep.equal({ viewerBusy: false, parkedId: null });
  });

  it('retires parked self beams and deletes files nothing else uses', async () => {
    const rows = [
      { id: 4, element_id: 'e1', profile_id: 'p', status: 'parked', storage_path: 'self-published/a.mp4' },
      { id: 5, element_id: 'e1', profile_id: 'p', status: 'parked', storage_path: 'self-published/b.png' },
      { id: 6, element_id: 'e2', profile_id: 'p', status: 'active', storage_path: 'self-published/b.png' },
    ];
    const { client, removed } = fakeSupabase(rows);
    await retireParkedSelfBeams(client, { elementId: 'e1' });
    expect(rows[0].status).to.equal('expired');
    expect(rows[1].status).to.equal('expired');
    expect(rows[2].status).to.equal('active');
    expect(removed).to.deep.equal(['self-published/a.mp4']); // b.png still live on e2
  });
});
