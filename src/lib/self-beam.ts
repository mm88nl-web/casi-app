/**
 * Self-published beams (bookings.payment_method === 'streamer') are the
 * streamer's own filler content. A real viewer beam always wins the slot,
 * but the self beam isn't thrown away: it is PARKED (status 'parked', file
 * kept) and the overlay_elements_restore_self_beam trigger
 * (supabase/migrations/20261212200000_self_beam_park_restore.sql) puts it
 * back on the slot as soon as the slot goes empty again.
 *
 * Shared by the studio (client supabase, streamer session) and server routes
 * (service-role client), so it only takes a SupabaseClient.
 */
import type { SupabaseClient } from '@supabase/supabase-js';

export type SlotOccupant = {
  /** A viewer booking is live on the slot: the new beam has to queue. */
  viewerBusy: boolean;
  /** Id of the self beam that was live and is now parked, if any. */
  parkedId: string | number | null;
};

/**
 * Look at what's live on a slot. If it's the streamer's own self beam, park
 * it so a viewer beam can take over; report whether a viewer booking holds
 * the slot instead.
 *
 * Call it only once the incoming beam is certain to go live (after a Stripe
 * capture or an on-chain start), or a failed approval leaves the slot empty.
 */
export async function parkSelfBeamOccupant(
  supabase: SupabaseClient,
  elementId: string,
): Promise<SlotOccupant> {
  const { data: actives } = await supabase
    .from('bookings')
    .select('id, payment_method')
    .eq('element_id', elementId)
    .eq('status', 'active');

  const rows = actives ?? [];
  if (rows.some((b) => b.payment_method !== 'streamer')) {
    return { viewerBusy: true, parkedId: null };
  }
  const self = rows.find((b) => b.payment_method === 'streamer');
  if (!self) return { viewerBusy: false, parkedId: null };

  await supabase
    .from('bookings')
    .update({ status: 'parked', ended_at: new Date().toISOString() })
    .eq('id', self.id)
    .eq('status', 'active');
  return { viewerBusy: false, parkedId: self.id };
}

/**
 * Throw away parked self beams for good: expire the rows and delete their
 * files (unless another live row still uses the same file). Used when the
 * streamer publishes something new on the slot (the old filler is replaced,
 * not parked) and when they end the stream (nothing should come back).
 */
export async function retireParkedSelfBeams(
  supabase: SupabaseClient,
  filter: { elementId?: string; profileId?: string },
): Promise<void> {
  let q = supabase
    .from('bookings')
    .select('id, storage_path')
    .eq('status', 'parked');
  if (filter.elementId) q = q.eq('element_id', filter.elementId);
  if (filter.profileId) q = q.eq('profile_id', filter.profileId);
  const { data: parked } = await q;
  if (!parked?.length) return;

  const ids = parked.map((b) => b.id);
  await supabase
    .from('bookings')
    .update({ status: 'expired', image_url: null })
    .in('id', ids)
    .eq('status', 'parked');

  for (const b of parked) {
    if (!b.storage_path) continue;
    const { data: stillUsed } = await supabase
      .from('bookings')
      .select('id')
      .eq('storage_path', b.storage_path)
      .in('status', ['pending', 'approved_queued', 'active', 'parked'])
      .limit(1);
    if (stillUsed?.length) continue;
    await supabase.storage.from('beams').remove([b.storage_path]).then(
      () => undefined,
      () => undefined, // non-fatal
    );
  }
}
