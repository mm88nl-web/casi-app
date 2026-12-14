-- Free sends nobody approved in time stop waiting (2026-12-13).
--
-- Stress test on the casi stream: 22 free sends in 26 min. When approvals
-- stopped, the last 6 (3 beams/backdrops, 3 flashes) sat on "pending" for
-- good, and the slots kept showing "pending". A free send is meant for the
-- stream right now; one that waited 10 minutes has lost its moment.
--
-- Only FREE sends are touched. Paid pending rows hold money (Stripe
-- authorisations, Solana escrow) and are released by their own janitors,
-- which refund as they go; marking those denied here would skip that.
--
-- Status 'denied' (not a new value): flashes.status has a CHECK that only
-- allows pending/approved/denied, every reader already treats denied as
-- finished, and a late Approve/Deny click in Discord or Studio is a no-op
-- (both update with .eq('status','pending')). The viewer page now says
-- "Not approved" for a free denied send instead of "refund on the way".

CREATE OR REPLACE FUNCTION public.expire_stale_free_sends()
RETURNS integer
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path TO 'public'
AS $$
DECLARE
  n_beams integer;
  n_flashes integer;
BEGIN
  UPDATE public.bookings
  SET status = 'denied'
  WHERE status = 'pending'
    AND payment_method = 'free'
    AND created_at < now() - interval '10 minutes';
  GET DIAGNOSTICS n_beams = ROW_COUNT;

  UPDATE public.flashes
  SET status = 'denied'
  WHERE status = 'pending'
    AND payment_method = 'free'
    AND created_at < now() - interval '10 minutes';
  GET DIAGNOSTICS n_flashes = ROW_COUNT;

  RETURN n_beams + n_flashes;
END;
$$;

REVOKE ALL ON FUNCTION public.expire_stale_free_sends() FROM PUBLIC, anon, authenticated;

SELECT cron.unschedule('expire-stale-free-sends')
WHERE EXISTS (SELECT 1 FROM cron.job WHERE jobname = 'expire-stale-free-sends');
SELECT cron.schedule('expire-stale-free-sends', '* * * * *', 'SELECT public.expire_stale_free_sends();');
