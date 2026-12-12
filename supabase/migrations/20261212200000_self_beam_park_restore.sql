-- ── Self-published beams come back after a viewer beam ───────────────────────
-- A streamer's own self-published content (bookings.payment_method =
-- 'streamer', see /api/bookings/streamer-publish) is filler: it gives way the
-- moment a real viewer beam is approved on the same slot. Until now "give
-- way" meant expired for good, with its uploaded file deleted, so the slot
-- went blank once the viewer beam ended.
--
-- Now the app PARKS the self beam instead (status 'parked', file kept; see
-- parkSelfBeamOccupant in src/lib/self-beam.ts). This trigger brings it back:
-- whenever a slot's image is cleared (every "no next booking" path clears it,
-- in app code AND in expire_stale_bookings()), and nothing else is live or
-- waiting on that slot, the newest parked self beam goes active again.
--
-- 'parked' is a new bookings.status value. There is no CHECK constraint on
-- bookings.status, and no RLS change is needed: the streamer's own UPDATE
-- policy already covers the client-side park, and this function runs as
-- SECURITY DEFINER so it works no matter which path cleared the slot (anon
-- countdown, service-role route, pg_cron).

CREATE OR REPLACE FUNCTION public.restore_parked_self_beam()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = public
AS $$
DECLARE
  parked record;
BEGIN
  -- A viewer beam is already live, or one is approved and waiting (e.g. a
  -- Solana start that failed and needs Play Now): leave the slot alone.
  IF EXISTS (SELECT 1 FROM public.bookings
             WHERE element_id = NEW.id
               AND status IN ('active', 'approved_queued')) THEN
    RETURN NEW;
  END IF;

  SELECT id, image_url INTO parked
  FROM public.bookings
  WHERE element_id = NEW.id
    AND status = 'parked'
    AND payment_method = 'streamer'
    AND coalesce(image_url, '') <> ''
  ORDER BY created_at DESC
  LIMIT 1;

  IF parked.id IS NULL THEN
    RETURN NEW;
  END IF;

  UPDATE public.bookings
     SET status = 'active', started_at = now(), ended_at = NULL
   WHERE id = parked.id AND status = 'parked';

  -- Sets a non-empty image, so the WHEN clause below stops this from firing
  -- itself again.
  UPDATE public.overlay_elements SET image_url = parked.image_url WHERE id = NEW.id;

  RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION public.restore_parked_self_beam() FROM PUBLIC, anon, authenticated;

DROP TRIGGER IF EXISTS overlay_elements_restore_self_beam ON public.overlay_elements;

CREATE TRIGGER overlay_elements_restore_self_beam
  AFTER UPDATE OF image_url ON public.overlay_elements
  FOR EACH ROW
  WHEN (coalesce(NEW.image_url, '') = '' AND coalesce(OLD.image_url, '') <> '')
  EXECUTE FUNCTION public.restore_parked_self_beam();
