'use client';

import SlotMedia from '@/components/SlotMedia';
import UsdcIcon from '@/components/icons/UsdcIcon';
import Countdown from './Countdown';

type Booking = {
  id: string;
  status: string;
  payment_method?: string | null;
  escrow_pda?: string | null;
  image_url?: string | null;
  file_type?: string | null;
  element_id?: string | null;
  started_at?: string | null;
  duration_minutes?: number | string | null;
};

type Props = {
  bookings: Booking[];                       // already-filtered visibleMyBookings
  activeBookings: Booking[];                 // used to look up the canonical live row per chip
  expiringSoon: Set<string>;
  onExpiringWarning: (id: string, seconds: number) => void;
  viewerWallet: string | null;
  cleanupBusy: boolean;
  onStaleCleanup: () => void | Promise<void>;
  cancelling: string | null;
  ending: Set<string>;                       // beams the viewer just pressed "end early" on (optimistic)
  onEndEarly: (booking: Booking, activeBooking: Booking | undefined) => void | Promise<void>;
  onCancel: (id: string) => void | Promise<void>;
  onReclaim: (booking: Booking) => void | Promise<void>;
  onExpire: (activeBooking: Booking) => void | Promise<void>;
};

export default function MyBeamsSection({
  bookings,
  activeBookings,
  expiringSoon,
  onExpiringWarning,
  viewerWallet,
  cleanupBusy,
  onStaleCleanup,
  cancelling,
  ending,
  onEndEarly,
  onCancel,
  onReclaim,
  onExpire,
}: Props) {
  if (!bookings.length) return null;

  const showCleanupButton =
    viewerWallet &&
    bookings.some(b => b.payment_method === 'solana' && b.escrow_pda && (b.status === 'denied' || b.status === 'expired'));

  return (
    <div className="my-beams">
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 10 }}>
        <div className="my-beams-lbl" style={{ marginBottom: 0 }}>Your beams</div>
        {showCleanupButton && (
          <button
            onClick={onStaleCleanup}
            disabled={cleanupBusy}
            style={{ fontFamily: "var(--font-casi-mono),monospace", fontSize: 9, letterSpacing: 1.5, textTransform: 'uppercase', background: 'none', border: '1px solid var(--casi-border)', borderRadius: 8, padding: '4px 10px', color: 'var(--casi-text-muted)', cursor: cleanupBusy ? 'default' : 'pointer', opacity: cleanupBusy ? 0.5 : 1 }}
            title="Probe each escrow and clear rows whose funds already left the vault"
          >
            {cleanupBusy ? '…' : 'Clean up ended'}
          </button>
        )}
      </div>

      <div className="my-beams-list">
        {bookings.map(booking => {
          const isLive     = booking.status === 'active';
          const isApproved = booking.status === 'approved_queued';
          const isPending  = booking.status === 'pending';
          const isDenied   = booking.status === 'denied';
          const isExpired  = booking.status === 'expired';
          const isCancelled = booking.status === 'cancelled';
          const isSolanaLocked = isDenied && booking.payment_method === 'solana' && booking.escrow_pda;
          // Kick-leaked: streamer ended the beam but the on-chain settle
          // didn't go through, so the PDA still holds funds. Visually
          // distinct from a plain denial because the viewer is owed a
          // prorated refund, not a full one.
          const isSolanaKickLeaked = isExpired && booking.payment_method === 'solana' && booking.escrow_pda;
          const isExpiring = isLive && expiringSoon.has(booking.id);
          // Optimistic: the viewer pressed "end early" and the settle tx is
          // in flight. Freeze the chip so the tap reads as registered.
          const isEnding = isLive && ending.has(booking.id);
          const activeBooking = activeBookings.find(b => b.id === booking.id);
          const canCancel = isPending || isApproved;
          const needsRecover = isSolanaLocked || isSolanaKickLeaked;
          const chipStyle = (isExpiring || isEnding)
            // Amber "expiring/ending" warning — semantic status colour, kept
            // fixed across skins (same precedent as the yellow Extend-mode
            // button elsewhere): a viewer learns "amber = about to end"
            // regardless of which skin the streamer is on.
            ? { background: 'rgba(234,179,8,0.08)', borderColor: 'rgba(234,179,8,0.25)', color: '#facc15' }
            : isLive
            // "Live" is a state, not brand — accent2 per the skin token
            // contract, not ink.
            ? { background: 'var(--accent-soft)', borderColor: 'rgba(var(--casi-accent2-rgb),0.35)', color: 'var(--accent)' }
            : isApproved
            ? { background: 'rgba(var(--casi-accent2-rgb),0.10)', borderColor: 'rgba(var(--casi-accent2-rgb),0.28)', color: 'var(--accent)' }
            : needsRecover
            // Purple "funds recoverable" — semantic status colour, kept
            // fixed for the same reason as the amber warning above: this
            // specific hue means "your money is stuck here, click to
            // recover" and shouldn't shift meaning depending on the skin's
            // own accent2 (which already means something else: live/flash).
            ? { background: 'rgba(192,132,252,0.06)', borderColor: 'rgba(192,132,252,0.25)', color: '#c084fc' }
            : isDenied
            ? { background: 'rgba(248,113,113,0.06)', borderColor: 'rgba(248,113,113,0.22)', color: '#f87171' }
            : { background: 'var(--paper-3)', borderColor: 'var(--casi-border)', color: 'var(--casi-text-muted)' };

          const statusLabel = isEnding
            ? '⏳ Ending…'
            : isExpiring ? '⚠ Expiring'
            : isLive ? '● Live'
            : isApproved ? '⏳ Queued'
            : isSolanaKickLeaked ? '⚡ Ended early — USDC recoverable'
            : isSolanaLocked ? '✕ Denied — USDC locked'
            // 2026-12-13: a free send has nothing to refund, and an unanswered one
            // is denied automatically after 10 min (expire_stale_free_sends).
            : isDenied && booking.payment_method === 'free' ? '✕ Not approved'
            : isDenied ? '✕ Denied — refund on the way'
            // `expired` = the beam ran its full duration and finished, and
            // `cancelled` = the viewer pulled it before it aired. Neither had
            // a case here, so both fell through to the '⌛ Pending' default —
            // which is why a viewer's finished history rendered as a wall of
            // identical "Pending" chips for beams that were long since done.
            // isSolanaKickLeaked (expired + unsettled escrow) is checked above
            // and must stay there; it's a more specific expired state.
            : isExpired ? '✓ Aired'
            : isCancelled ? '✕ Cancelled'
            : '⌛ Pending';

          return (
            <div key={booking.id} className="beam-chip" style={chipStyle}>
              {booking.image_url && <SlotMedia src={booking.image_url} fileType={booking.file_type} style={{ width: 20, height: 20, objectFit: 'contain', borderRadius: 4 }} />}
              <span style={{ fontFamily: "var(--font-casi-mono),monospace", fontSize: 10, fontWeight: 500 }}>{statusLabel}</span>
              {isLive && !isEnding && activeBooking && (
                <span style={{ fontFamily: "var(--font-casi-mono),monospace", fontSize: 10, opacity: 0.7 }}>
                  <Countdown
                    booking={activeBooking}
                    onWarning={(s) => onExpiringWarning(booking.id, s)}
                    onExpire={() => onExpire(activeBooking)}
                  />
                </span>
              )}
              {isLive && (
                <button
                  className="cancel-btn"
                  onClick={() => onEndEarly(booking, activeBooking)}
                  disabled={isEnding}
                  style={isEnding ? { opacity: 0.6, cursor: 'default' } : undefined}
                >
                  {isEnding ? 'ending…' : '✕ end early'}
                </button>
              )}
              {canCancel && (
                <button className="cancel-btn" onClick={() => onCancel(booking.id)} disabled={cancelling === booking.id}>
                  {cancelling === booking.id ? '…' : '✕ cancel'}
                </button>
              )}
              {needsRecover && (
                <button
                  className="cancel-btn"
                  style={{ color: '#c084fc', borderColor: 'rgba(192,132,252,0.3)', display: 'inline-flex', alignItems: 'center', gap: 5 }}
                  onClick={() => onReclaim(booking)}
                >
                  <UsdcIcon size={10} mono="currentColor" /> recover USDC
                </button>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}
