//! CASI Escrow Program
//!
//! Follows the audited SPL escrow template from solana-developers/program-examples
//! (tokens/escrow/anchor) — uses `anchor_spl::token_interface` for Token-2022
//! compatibility, `transfer_checked` for all SPL transfers, `InterfaceAccount`
//! for token accounts and mints, and `has_one` constraints for relationship checks.
//!
//! Two escrow types:
//!   Flash — viewer locks USDC; streamer approves (funds released) or denies (refund).
//!   Beam  — viewer locks USDC; streamer starts a time-stream; anyone settles with
//!           integer proration after the duration elapses.
//!
//! Generic reusable primitive: the deployer calls `initialize_config` once to set
//! the accepted mint, per-escrow cap, and admin key. Each independent deployment
//! (different program ID) owns its own config. CASI ships a reference deployment;
//! other teams fork and deploy their own copy.

use anchor_lang::{
    prelude::*,
    solana_program::bpf_loader_upgradeable,
    system_program::{transfer, Transfer},
};
use anchor_spl::{
    associated_token::{
        create as create_ata, get_associated_token_address_with_program_id, AssociatedToken,
        Create as CreateAta,
    },
    token_interface::{
        close_account, transfer_checked, CloseAccount, Mint, TokenAccount, TokenInterface,
        TransferChecked,
    },
};

declare_id!("6MUJL1ktHT7R6gTq3AE7HR6Eeq8aFsHUPiMdEzgaaPd8");

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// PDA seed prefix for all CASI escrow state accounts.
pub const ESCROW_SEED: &[u8] = b"casi-escrow";

/// PDA seed prefix for per-streamer delegate accounts.
pub const DELEGATE_SEED: &[u8] = b"casi-delegate";

/// PDA seed for the single global config account (one per deployment).
pub const CONFIG_SEED: &[u8] = b"casi-config";

/// PDA seed prefix for per-streamer registration accounts — see
/// register_streamer / StreamerRegistry.
pub const REGISTRY_SEED: &[u8] = b"casi-registry";

/// Current on-chain layout version for EscrowState. Every handler verifies
/// this; legacy accounts (pre-versioning) fail to deserialize because the
/// account size changed, and any future account that somehow has a lower
/// version is rejected explicitly.
pub const ESCROW_STATE_VERSION: u8 = 1;

/// Current on-chain layout version for StreamerDelegate.
pub const STREAMER_DELEGATE_VERSION: u8 = 1;

/// Current on-chain layout version for StreamerRegistry.
pub const STREAMER_REGISTRY_VERSION: u8 = 1;

/// Current on-chain layout version for GlobalConfig.
pub const GLOBAL_CONFIG_VERSION: u8 = 1;

/// Rent-exempt minimum for a fresh SPL/Token-2022 associated token account,
/// as of the current cluster (2,039,280 lamports — matches the figure
/// measured in docs/fable-security-review-2026-08-10.md Finding 3). Used only
/// to size the SOL buffer initialize_escrow pre-collects from the viewer: 1x
/// for Flash, 2x for Beam (settle_beam may need to create both counterparty
/// ATAs). Settle-shaped instructions reimburse whoever pays to create a
/// missing counterparty ATA out of that buffer, for the rent actually spent
/// (see ensure_ata / reimburse_ata_rent); the rest returns to the viewer
/// when escrow_state closes. Before 2026-11 the reimbursement was a flat
/// amount paid whether or not an ATA was created, so the caller kept the
/// viewer's buffer in the common case where both ATAs already existed.
pub const ATA_RENT_LAMPORTS: u64 = 2_039_280;

/// Maximum lifetime for a session-key delegate. Caps the damage if a session
/// key is ever compromised — the streamer can always revoke manually, but an
/// unrevoked delegate self-expires after this window. 180 days strikes the
/// "set it and forget it" UX balance without making the delegate de-facto
/// permanent.
pub const MAX_DELEGATE_LIFETIME_SECS: i64 = 180 * 24 * 60 * 60;

/// How long a Pending escrow must sit unclaimed before anyone can crank a
/// permissionless cancel on the viewer's behalf. Matches the reconciler's
/// worldview: if the streamer hasn't started after a week, the viewer's USDC
/// shouldn't be hostage to an offline wallet.
pub const PENDING_TIMEOUT_SECS: i64 = 7 * 24 * 60 * 60;

// ---------------------------------------------------------------------------
// Program
// ---------------------------------------------------------------------------

#[program]
pub mod casi_escrow {
    use super::*;

    // -----------------------------------------------------------------------
    // Global config
    // -----------------------------------------------------------------------

    /// One-time deployment initializer. Sets the accepted token mint, the
    /// per-escrow cap, and the admin key. Uses `init` (not `init_if_needed`)
    /// so it can only succeed once — calling it a second time always fails
    /// with AccountAlreadyInitialized, preventing re-initialization attacks.
    ///
    /// `accepted_mint` is stored but not updatable after init. If a different
    /// mint is ever required, deploy a new program. Immutability here prevents
    /// an admin key compromise from switching the mint out from under live
    /// escrows.
    ///
    /// `max_escrow_amount` — 0 means no cap (unlimited). Updatable by admin
    /// via `update_config` so it can be tightened or loosened for a capped
    /// launch without redeploying.
    pub fn initialize_config(
        ctx: Context<InitializeConfig>,
        max_escrow_amount: u64,
        min_escrow_amount: u64,
    ) -> Result<()> {
        // 0 means "no cap"/"no floor" respectively, so the check only bites
        // when both are actually set — an admin fat-finger here (min > max)
        // would otherwise make initialize_escrow's two independent require!
        // checks mutually unsatisfiable, silently taking new-escrow creation
        // offline platform-wide. See
        // docs/fable-security-review-2026-08-28.md Finding 5.
        require!(
            max_escrow_amount == 0 || min_escrow_amount == 0 || min_escrow_amount <= max_escrow_amount,
            CasiError::InvalidCapFloor
        );

        // Verify that `initializer` is the upgrade authority for this program.
        // ProgramData is bincode-serialized by the BPF Upgradeable Loader:
        //   [0..4]  variant index u32 LE (3 = ProgramData)
        //   [4..12] slot u64 LE
        //   [12]    Option tag (1 = Some, 0 = None)
        //   [13..45] upgrade_authority_address: [u8; 32]  (when tag == 1)
        //
        // When [12] == 0 the program has been made immutable (upgrade authority
        // removed). A front-run is impossible on an immutable program because no
        // one can deploy different bytecode; we accept the call from any signer.
        // When [12] == 1 the program is still mutable and we enforce that
        // initializer == upgrade_authority to prevent deploy-day front-running.
        {
            let data = ctx.accounts.program_data.data.borrow();
            require!(data.len() >= 13, CasiError::Unauthorized);
            let variant = u32::from_le_bytes(
                data[0..4].try_into().map_err(|_| error!(CasiError::Unauthorized))?,
            );
            require!(variant == 3, CasiError::Unauthorized); // 3 = ProgramData
            let has_authority = data[12];
            if has_authority == 1 {
                require!(data.len() >= 45, CasiError::Unauthorized);
                let authority = Pubkey::from(
                    <[u8; 32]>::try_from(&data[13..45])
                        .map_err(|_| error!(CasiError::Unauthorized))?,
                );
                require!(authority == ctx.accounts.initializer.key(), CasiError::Unauthorized);
            }
            // has_authority == 0: immutable program, any signer may initialize.
        }

        // accepted_mint is derived from the verified on-chain mint account passed
        // in the accounts struct — not from a raw instruction argument — so a
        // typo in the mint address is caught by Anchor's account deserialization
        // before this handler runs, preventing a permanent bricked config.
        let accepted_mint = ctx.accounts.accepted_mint.key();

        // Reject Token-2022 mints that have a TransferHook extension configured.
        // A transfer hook executes arbitrary on-chain code during every
        // `transfer_checked` CPI in this program (approve_flash, deny_flash,
        // settle_beam, cancel_*, etc.). A malicious hook could manipulate shared
        // mutable accounts or drain ATAs it has authority over.
        //
        // Classic SPL Token mints are exactly 82 bytes (no room for extensions).
        // Token-2022 mints with any extension are larger, but the AccountType
        // byte is NOT at index 82 — spl-token-2022 pads a Mint's extension
        // area out to `BASE_ACCOUNT_LENGTH = Account::LEN = 165` bytes before
        // placing AccountType, specifically so a Mint-with-extensions and an
        // Account-with-extensions share one fixed AccountType offset (see
        // spl-token-2022 v6.0.0 extension/mod.rs: `BASE_ACCOUNT_LENGTH`,
        // `BASE_ACCOUNT_AND_TYPE_LENGTH`, and the doc comment above them
        // explaining the Account-size-165 collision this avoids). So for a
        // Mint: bytes [82..165) are zero padding, AccountType is at [165],
        // and real TLV-encoded extensions start at [166) — not [83).
        //
        // TLV layout:  [u16 LE type][u16 LE len][len bytes data] ...
        // TransferHook extension type = 14 (0x000E), per ExtensionType's
        // declaration order in spl-token-2022 (Uninitialized=0 through
        // NonTransferableAccount=13, then TransferHook=14). Verified against
        // spl-token-2022 v6.0.0's source directly, not just documentation.
        // TransferHook data: [authority: 32 B][program_id: 32 B]
        // All-zero program_id → no hook configured (safe).
        //
        // This whole check was a silent no-op before this fix: it hardcoded
        // both the wrong extension-type constant (26 instead of 14) AND the
        // wrong TLV start offset (83 instead of 166, i.e. it read 82 bytes of
        // zero padding as if it were extension data). Either bug alone would
        // have broken the rejection; both were present. Caught by
        // tests/00-transfer-hook-rejection.ts, which builds an actual
        // Token-2022 mint with a real TransferHook extension — it failed
        // (initialize_config wrongly accepted the mint) before this fix.
        {
            let mint_info = ctx.accounts.accepted_mint.to_account_info();
            let mint_data = mint_info.data.borrow();
            const BASE_ACCOUNT_AND_TYPE_LENGTH: usize = 166; // Account::LEN (165) + AccountType (1)
            if mint_data.len() >= BASE_ACCOUNT_AND_TYPE_LENGTH {
                const TRANSFER_HOOK_EXT_TYPE: u16 = 14;
                let tlv = &mint_data[BASE_ACCOUNT_AND_TYPE_LENGTH..];
                let mut pos = 0usize;
                while pos + 4 <= tlv.len() {
                    let ext_type = u16::from_le_bytes([tlv[pos], tlv[pos + 1]]);
                    let ext_len  = u16::from_le_bytes([tlv[pos + 2], tlv[pos + 3]]) as usize;
                    pos += 4;
                    if ext_type == TRANSFER_HOOK_EXT_TYPE {
                        // program_id is at bytes [32..64] of the extension data.
                        if ext_len >= 64 && pos + 64 <= tlv.len() {
                            let program_id_bytes: &[u8; 32] = tlv[pos + 32..pos + 64]
                                .try_into()
                                .map_err(|_| error!(CasiError::TransferHookNotAllowed))?;
                            require!(
                                program_id_bytes == &[0u8; 32],
                                CasiError::TransferHookNotAllowed
                            );
                        }
                        break;
                    }
                    if pos.saturating_add(ext_len) > tlv.len() { break; }
                    pos += ext_len;
                }
            }
        }

        ctx.accounts.config.set_inner(GlobalConfig {
            version:            GLOBAL_CONFIG_VERSION,
            admin:              ctx.accounts.initializer.key(),
            accepted_mint,
            paused:             false,
            max_escrow_amount,
            min_escrow_amount,
            bump:               ctx.bumps.config,
        });

        emit!(ConfigInitialized {
            admin:              ctx.accounts.initializer.key(),
            accepted_mint:      ctx.accounts.accepted_mint.key(),
            max_escrow_amount,
            min_escrow_amount,
        });

        Ok(())
    }

    /// Admin-only: flip the pause flag and/or adjust the per-escrow cap.
    ///
    /// Pause only gates `initialize_escrow` — new escrows cannot be created
    /// while paused. Existing escrows are NOT affected: viewers and streamers
    /// can always settle, cancel, or approve regardless of the pause state.
    /// This prevents a pause from trapping funds.
    ///
    /// `accepted_mint` is intentionally NOT updatable here. Changing the
    /// accepted mint after escrows are live could create an inconsistency
    /// between what was locked (old mint) and what downstream code expects
    /// (new mint). Deploy a new program instead.
    pub fn update_config(
        ctx: Context<UpdateConfig>,
        paused: bool,
        max_escrow_amount: u64,
        min_escrow_amount: u64,
    ) -> Result<()> {
        require!(
            ctx.accounts.config.version == GLOBAL_CONFIG_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            max_escrow_amount == 0 || min_escrow_amount == 0 || min_escrow_amount <= max_escrow_amount,
            CasiError::InvalidCapFloor
        );

        ctx.accounts.config.paused             = paused;
        ctx.accounts.config.max_escrow_amount  = max_escrow_amount;
        ctx.accounts.config.min_escrow_amount  = min_escrow_amount;

        emit!(ConfigUpdated {
            paused,
            max_escrow_amount,
            min_escrow_amount,
        });

        Ok(())
    }

    /// Admin-only: transfer admin rights to a new key.
    ///
    /// Two-step is NOT enforced on-chain — the admin is responsible for
    /// confirming the new address is correct before calling this. Setting
    /// admin to `Pubkey::default()` (the zero address) is rejected because
    /// it would permanently brick `update_config` and `transfer_admin`.
    pub fn transfer_admin(
        ctx: Context<TransferAdmin>,
        new_admin: Pubkey,
    ) -> Result<()> {
        require!(
            ctx.accounts.config.version == GLOBAL_CONFIG_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            new_admin != Pubkey::default(),
            CasiError::InvalidAdmin
        );
        // An earlier version of this check rejected off-curve addresses (PDAs,
        // program IDs) via `new_admin.is_on_curve()`, to stop an admin typo
        // from permanently bricking update_config/transfer_admin. That check
        // is REMOVED: `Pubkey::is_on_curve()`'s on-chain implementation is
        // `unimplemented!()` in this SDK (`bytes_are_curve_point` in
        // solana-pubkey gates the real curve25519 math to
        // `#[cfg(not(target_os = "solana"))]` and panics under
        // `#[cfg(target_os = "solana")]`), so calling it here didn't add a
        // safety net — it made transfer_admin panic on every single call,
        // for any input, valid or not. Confirmed via a real BPF deployment
        // (tests/config-admin-and-delegated-flash.ts's transfer_admin tests
        // all failed with "not implemented" before this fix). The
        // Pubkey::default() guard above still stands; a typo'd PDA is an
        // accepted residual risk here, same as everywhere else in this
        // program that trusts the admin to double-check addresses before
        // signing (see update_config, which has no analogous check either).

        ctx.accounts.config.admin = new_admin;

        emit!(AdminTransferred {
            old_admin: ctx.accounts.admin.key(),
            new_admin,
        });

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Escrow lifecycle
    // -----------------------------------------------------------------------

    /// Viewer locks tokens into a PDA-owned vault ATA.
    ///
    /// * `escrow_id`       — 32-byte UUID; used as PDA seed and stored for signing.
    /// * `amount`          — token micro-units (e.g. 6 decimals for USDC; 1 USDC = 1_000_000).
    /// * `duration_secs`   — 0 for Flash, > 0 for Beam.
    /// * `escrow_type_val` — 0 = Flash, 1 = Beam.
    ///
    /// Gated by GlobalConfig: fails if paused, if the mint doesn't match the
    /// configured accepted mint, or if the amount exceeds the per-escrow cap.
    pub fn initialize_escrow(
        ctx: Context<InitializeEscrow>,
        escrow_id: [u8; 32],
        amount: u64,
        duration_secs: u64,
        escrow_type_val: u8,
    ) -> Result<()> {
        require!(
            ctx.accounts.config.version == GLOBAL_CONFIG_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(!ctx.accounts.config.paused, CasiError::ProtocolPaused);
        require!(amount > 0, CasiError::InvalidAmount);

        if ctx.accounts.config.max_escrow_amount > 0 {
            require!(
                amount <= ctx.accounts.config.max_escrow_amount,
                CasiError::AmountExceedsCap
            );
        }

        if ctx.accounts.config.min_escrow_amount > 0 {
            require!(
                amount >= ctx.accounts.config.min_escrow_amount,
                CasiError::AmountBelowMin
            );
        }

        let etype = EscrowType::from_u8(escrow_type_val)?;
        match etype {
            EscrowType::Beam  => require!(duration_secs > 0,  CasiError::InvalidDuration),
            EscrowType::Flash => require!(duration_secs == 0, CasiError::FlashMustHaveZeroDuration),
        }

        // Sized before `etype` moves into EscrowState below. See
        // ATA_RENT_LAMPORTS / reimburse_ata_rent for the full explanation:
        // Beam covers settle_beam's worst case of both streamer_ata and
        // viewer_ata needing creation in the same call; Flash only ever
        // needs at most one (approve/deny are mutually exclusive).
        let rent_buffer_lamports = match etype {
            EscrowType::Beam  => ATA_RENT_LAMPORTS.saturating_mul(2),
            EscrowType::Flash => ATA_RENT_LAMPORTS,
        };

        ctx.accounts.escrow_state.set_inner(EscrowState {
            escrow_id,
            viewer:          ctx.accounts.viewer.key(),
            streamer:        ctx.accounts.streamer.key(),
            usdc_mint:       ctx.accounts.usdc_mint.key(),
            total_amount:    amount,
            duration_secs,
            escrow_type:     etype,
            status:          EscrowStatus::Pending,
            start_timestamp: 0,
            bump:            ctx.bumps.escrow_state,
            version:         ESCROW_STATE_VERSION,
            created_at:      Clock::get()?.unix_timestamp,
        });

        transfer_tokens(
            &ctx.accounts.viewer_ata,
            &ctx.accounts.vault,
            amount,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.viewer,
            &ctx.accounts.token_program,
        )?;

        // Pre-fund the ATA-rent buffer this escrow might need at
        // settle/approve/deny/cancel time (rent_buffer_lamports computed
        // above, before etype moved into EscrowState). Any portion never
        // actually needed returns to the viewer when escrow_state closes,
        // exactly like the rest of its rent.
        transfer(
            CpiContext::new(
                ctx.accounts.system_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.viewer.to_account_info(),
                    to:   ctx.accounts.escrow_state.to_account_info(),
                },
            ),
            rent_buffer_lamports,
        )?;

        emit!(EscrowInitialized {
            escrow_id,
            viewer:          ctx.accounts.viewer.key(),
            streamer:        ctx.accounts.streamer.key(),
            amount,
            escrow_type_val,
        });

        Ok(())
    }

    /// Streamer approves a Flash: full amount → streamer ATA.
    /// Vault + EscrowState are closed; rent returned to viewer (the original
    /// rent payer at `initialize_escrow`).
    pub fn approve_flash(
        ctx: Context<ApproveFlash>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Flash,
            CasiError::WrongEscrowType
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Settled;

        let total = ctx.accounts.escrow_state.total_amount;
        let bump  = ctx.accounts.escrow_state.bump;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `streamer` spent creating a missing token account; 0 if
        // none was needed. Only this much is reimbursed below.
        let ata_rent_spent = ensure_ata(
            &ctx.accounts.streamer_ata.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;

        pda_transfer_checked(
            &ctx.accounts.vault,
            ctx.accounts.streamer_ata.to_account_info(),
            total,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to streamer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.streamer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse the streamer if this call had to create their ATA — see
        // ATA_RENT_LAMPORTS / reimburse_ata_rent. Funded by the buffer the
        // viewer pre-paid at initialize_escrow; any unused portion still
        // flows to the viewer via escrow_state's close = viewer below.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(FlashSettled {
            escrow_id,
            streamer_amount: total,
            approved: true,
        });

        Ok(())
    }

    /// Streamer denies a Flash: full refund to viewer.
    /// Vault + EscrowState are closed; rent returned to viewer.
    pub fn deny_flash(
        ctx: Context<DenyFlash>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Flash,
            CasiError::WrongEscrowType
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Cancelled;

        let total = ctx.accounts.escrow_state.total_amount;
        let bump  = ctx.accounts.escrow_state.bump;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `streamer` spent creating a missing token account; 0 if
        // none was needed. Only this much is reimbursed below.
        let ata_rent_spent = ensure_ata(
            &ctx.accounts.viewer_ata.to_account_info(),
            &ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;

        pda_transfer_checked(
            &ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            total,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to viewer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse the streamer, who paid to create the viewer's refund ATA
        // — see ATA_RENT_LAMPORTS / reimburse_ata_rent.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(FlashSettled {
            escrow_id,
            streamer_amount: 0,
            approved: false,
        });

        Ok(())
    }

    /// Viewer cancels a pending Flash or Beam before the streamer acts.
    /// Full refund; vault + EscrowState closed; rent returned to viewer.
    pub fn cancel_escrow(
        ctx: Context<CancelEscrow>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Cancelled;

        let total = ctx.accounts.escrow_state.total_amount;
        let bump  = ctx.accounts.escrow_state.bump;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        pda_transfer_checked(
            &ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            total,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to viewer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        Ok(())
    }

    /// Streamer starts a Beam: records `start_timestamp`, sets status → Active.
    pub fn start_beam(
        ctx: Context<StartBeam>,
        _escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Beam,
            CasiError::WrongEscrowType
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Active;
        ctx.accounts.escrow_state.start_timestamp = Clock::get()?.unix_timestamp;

        emit!(BeamStarted {
            escrow_id: ctx.accounts.escrow_state.escrow_id,
            streamer:  ctx.accounts.streamer.key(),
            start_timestamp: ctx.accounts.escrow_state.start_timestamp,
            delegated: false,
        });

        Ok(())
    }

    /// Session-key path for starting a Beam. Identical effect to `start_beam`
    /// except the signer is a pre-authorized delegate instead of the streamer
    /// themselves.
    pub fn start_beam_delegated(
        ctx: Context<StartBeamDelegated>,
        _escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.delegate.version == STREAMER_DELEGATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Beam,
            CasiError::WrongEscrowType
        );

        let now = Clock::get()?.unix_timestamp;
        require!(
            now < ctx.accounts.delegate.expires_at,
            CasiError::DelegateExpired
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Active;
        ctx.accounts.escrow_state.start_timestamp = now;

        emit!(BeamStarted {
            escrow_id: ctx.accounts.escrow_state.escrow_id,
            streamer:  ctx.accounts.escrow_state.streamer,
            start_timestamp: now,
            delegated: true,
        });

        Ok(())
    }

    /// Beam settlement with pro-rata vesting.
    ///
    /// * Before `duration` elapses: only `streamer` or `viewer` may call.
    /// * After `duration` elapses: permissionless (anyone may crank).
    ///
    /// Integer proration: vested = total × min(elapsed, duration) / duration.
    pub fn settle_beam(
        ctx: Context<SettleBeam>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Active,
            CasiError::NotActive
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Beam,
            CasiError::WrongEscrowType
        );

        let now      = Clock::get()?.unix_timestamp;
        let start_ts = ctx.accounts.escrow_state.start_timestamp;
        let elapsed  = now.saturating_sub(start_ts).max(0) as u64;
        let duration = ctx.accounts.escrow_state.duration_secs;
        let total    = ctx.accounts.escrow_state.total_amount;
        let bump     = ctx.accounts.escrow_state.bump;

        require!(duration > 0, CasiError::InvalidDuration);

        // Before duration elapses, only the two consenting parties may settle.
        let caller_key = ctx.accounts.caller.key();
        let is_party   = caller_key == ctx.accounts.escrow_state.streamer
                      || caller_key == ctx.accounts.escrow_state.viewer;
        require!(is_party || elapsed >= duration, CasiError::Unauthorized);

        let vested_ticks = elapsed.min(duration);
        let streamer_amt = ((total as u128) * (vested_ticks as u128) / (duration as u128)) as u64;
        let refund       = total.checked_sub(streamer_amt).ok_or(CasiError::MathOverflow)?;

        ctx.accounts.escrow_state.status = EscrowStatus::Settled;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `caller` spent creating missing token accounts; 0 if
        // none were needed. Only this much is reimbursed below.
        let streamer_ata_rent = ensure_ata(
            &ctx.accounts.streamer_ata.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            &ctx.accounts.caller.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;
        let viewer_ata_rent = ensure_ata(
            &ctx.accounts.viewer_ata.to_account_info(),
            &ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.caller.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;
        let ata_rent_spent = streamer_ata_rent.saturating_add(viewer_ata_rent);

        if streamer_amt > 0 {
            pda_transfer_checked(
                &ctx.accounts.vault,
                ctx.accounts.streamer_ata.to_account_info(),
                streamer_amt,
                &ctx.accounts.usdc_mint,
                &ctx.accounts.escrow_state.to_account_info(),
                &ctx.accounts.token_program,
                signer,
            )?;
        }

        if refund > 0 {
            pda_transfer_checked(
                &ctx.accounts.vault,
                ctx.accounts.viewer_ata.to_account_info(),
                refund,
                &ctx.accounts.usdc_mint,
                &ctx.accounts.escrow_state.to_account_info(),
                &ctx.accounts.token_program,
                signer,
            )?;
        }

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to viewer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse whoever called settle for any ATA(s) this call had to
        // create — up to 2x since streamer_ata AND viewer_ata can both need
        // creating in the same call. See ATA_RENT_LAMPORTS / reimburse_ata_rent.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.caller.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(BeamSettled {
            escrow_id,
            streamer_amount: streamer_amt,
            viewer_refund: refund,
        });

        Ok(())
    }

    /// Session-key path for early-ending a Beam. Same pro-rata vesting math as
    /// `settle_beam`, authorized via a delegate PDA instead of the streamer's
    /// wallet.
    ///
    /// Trust model: a compromised session key can force-settle at any elapsed
    /// time, including elapsed=0 immediately after start_beam (0 USDC to
    /// streamer, full refund to viewer). This matches what the streamer can do
    /// with the wallet-signed path and is an accepted risk: the attacker gains
    /// nothing (funds always go to the declared parties), and the damage is
    /// bounded and recoverable via `revoke_delegate`. The elapsed=0 case is
    /// intentionally allowed so a streamer can end a beam immediately if needed
    /// (wrong viewer, wrong content) without a wallet popup.
    pub fn settle_beam_delegated(
        ctx: Context<SettleBeamDelegated>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.delegate.version == STREAMER_DELEGATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Active,
            CasiError::NotActive
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Beam,
            CasiError::WrongEscrowType
        );

        let now = Clock::get()?.unix_timestamp;
        require!(
            now < ctx.accounts.delegate.expires_at,
            CasiError::DelegateExpired
        );

        let start_ts = ctx.accounts.escrow_state.start_timestamp;
        let elapsed  = now.saturating_sub(start_ts).max(0) as u64;
        let duration = ctx.accounts.escrow_state.duration_secs;
        let total    = ctx.accounts.escrow_state.total_amount;
        let bump     = ctx.accounts.escrow_state.bump;

        require!(duration > 0, CasiError::InvalidDuration);

        let vested_ticks = elapsed.min(duration);
        let streamer_amt = ((total as u128) * (vested_ticks as u128) / (duration as u128)) as u64;
        let refund       = total.checked_sub(streamer_amt).ok_or(CasiError::MathOverflow)?;

        ctx.accounts.escrow_state.status = EscrowStatus::Settled;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `cranker` spent creating missing token accounts; 0 if
        // none were needed. Only this much is reimbursed below.
        let streamer_ata_rent = ensure_ata(
            &ctx.accounts.streamer_ata.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;
        let viewer_ata_rent = ensure_ata(
            &ctx.accounts.viewer_ata.to_account_info(),
            &ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;
        let ata_rent_spent = streamer_ata_rent.saturating_add(viewer_ata_rent);

        if streamer_amt > 0 {
            pda_transfer_checked(
                &ctx.accounts.vault,
                ctx.accounts.streamer_ata.to_account_info(),
                streamer_amt,
                &ctx.accounts.usdc_mint,
                &ctx.accounts.escrow_state.to_account_info(),
                &ctx.accounts.token_program,
                signer,
            )?;
        }

        if refund > 0 {
            pda_transfer_checked(
                &ctx.accounts.vault,
                ctx.accounts.viewer_ata.to_account_info(),
                refund,
                &ctx.accounts.usdc_mint,
                &ctx.accounts.escrow_state.to_account_info(),
                &ctx.accounts.token_program,
                signer,
            )?;
        }

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to viewer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse the cranker for any ATA(s) this call had to create — see
        // ATA_RENT_LAMPORTS / reimburse_ata_rent. This is the fix for the
        // cranker cost-asymmetry finding: previously the cranker ate this
        // cost personally regardless of the escrow's size.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(BeamSettled {
            escrow_id,
            streamer_amount: streamer_amt,
            viewer_refund: refund,
        });

        Ok(())
    }

    /// Delegated Flash approval. Same effect as `approve_flash`, signed by
    /// the session key.
    pub fn approve_flash_delegated(
        ctx: Context<ApproveFlashDelegated>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.delegate.version == STREAMER_DELEGATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Flash,
            CasiError::WrongEscrowType
        );

        let now = Clock::get()?.unix_timestamp;
        require!(
            now < ctx.accounts.delegate.expires_at,
            CasiError::DelegateExpired
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Settled;

        let total = ctx.accounts.escrow_state.total_amount;
        let bump  = ctx.accounts.escrow_state.bump;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `cranker` spent creating a missing token account; 0 if
        // none was needed. Only this much is reimbursed below.
        let ata_rent_spent = ensure_ata(
            &ctx.accounts.streamer_ata.to_account_info(),
            &ctx.accounts.streamer.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;

        pda_transfer_checked(
            &ctx.accounts.vault,
            ctx.accounts.streamer_ata.to_account_info(),
            total,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to streamer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.streamer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse the cranker if this call had to create the streamer's
        // ATA — see ATA_RENT_LAMPORTS / reimburse_ata_rent.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(FlashSettled {
            escrow_id,
            streamer_amount: total,
            approved: true,
        });

        Ok(())
    }

    /// Delegated Flash denial. Same effect as `deny_flash`, signed by the
    /// session key.
    pub fn deny_flash_delegated(
        ctx: Context<DenyFlashDelegated>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.delegate.version == STREAMER_DELEGATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Flash,
            CasiError::WrongEscrowType
        );

        let now = Clock::get()?.unix_timestamp;
        require!(
            now < ctx.accounts.delegate.expires_at,
            CasiError::DelegateExpired
        );

        ctx.accounts.escrow_state.status = EscrowStatus::Cancelled;

        let total = ctx.accounts.escrow_state.total_amount;
        let bump  = ctx.accounts.escrow_state.bump;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `cranker` spent creating a missing token account; 0 if
        // none was needed. Only this much is reimbursed below.
        let ata_rent_spent = ensure_ata(
            &ctx.accounts.viewer_ata.to_account_info(),
            &ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;

        pda_transfer_checked(
            &ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            total,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to viewer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse the cranker if this call had to create the viewer's
        // refund ATA — see ATA_RENT_LAMPORTS / reimburse_ata_rent.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(FlashSettled {
            escrow_id,
            streamer_amount: 0,
            approved: false,
        });

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Streamer registration
    // -----------------------------------------------------------------------

    /// One-time on-chain registration proving a pubkey is a real, opted-in
    /// CASI streamer. initialize_escrow requires this account to exist for
    /// whatever `streamer` pubkey a viewer targets — see
    /// docs/fable-security-review-2026-08-10.md Finding 4. This is a
    /// one-time setup step (during wallet connect), NOT a per-booking
    /// requirement: once registered, a viewer can still book that streamer
    /// instantly with zero live participation from them at booking time.
    /// `init_if_needed` makes re-calling (e.g. after a wallet reconnect) a
    /// harmless no-op rather than an error.
    pub fn register_streamer(ctx: Context<RegisterStreamer>) -> Result<()> {
        ctx.accounts.registry.set_inner(StreamerRegistry {
            version:  STREAMER_REGISTRY_VERSION,
            streamer: ctx.accounts.streamer.key(),
            bump:     ctx.bumps.registry,
        });

        emit!(StreamerRegistered {
            streamer: ctx.accounts.streamer.key(),
        });

        Ok(())
    }

    /// Reverses register_streamer — closes the registry account, so new
    /// escrows can no longer target this pubkey until it re-registers.
    /// Escrows already open against it are completely unaffected (same
    /// non-retroactive spirit as GlobalConfig's pause flag) — this only
    /// gates NEW initialize_escrow calls.
    pub fn unregister_streamer(ctx: Context<UnregisterStreamer>) -> Result<()> {
        emit!(StreamerUnregistered {
            streamer: ctx.accounts.streamer.key(),
        });
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Session-key delegation
    // -----------------------------------------------------------------------

    /// Install or rotate a session-key delegate for a streamer.
    ///
    /// Re-calling overwrites the session_key / expires_at in-place (rotation).
    pub fn set_delegate(
        ctx: Context<SetDelegate>,
        session_key: Pubkey,
        expires_at: i64,
    ) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        require!(expires_at > now, CasiError::InvalidExpiry);
        require!(
            expires_at <= now.saturating_add(MAX_DELEGATE_LIFETIME_SECS),
            CasiError::DelegateLifetimeExceedsMax
        );

        ctx.accounts.delegate.set_inner(StreamerDelegate {
            version:     STREAMER_DELEGATE_VERSION,
            streamer:    ctx.accounts.streamer.key(),
            session_key,
            expires_at,
            bump:        ctx.bumps.delegate,
        });

        emit!(DelegateInstalled {
            streamer: ctx.accounts.streamer.key(),
            session_key,
            expires_at,
        });

        Ok(())
    }

    /// Streamer revokes their session-key delegate. The PDA closes and rent
    /// refunds to the streamer.
    pub fn revoke_delegate(ctx: Context<RevokeDelegate>) -> Result<()> {
        require!(
            ctx.accounts.delegate.version == STREAMER_DELEGATE_VERSION,
            CasiError::UnsupportedVersion
        );
        emit!(DelegateRevoked {
            streamer: ctx.accounts.streamer.key(),
        });
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Permissionless stale-pending cancel
    // -----------------------------------------------------------------------

    /// Permissionless refund for a Pending escrow that has sat untouched past
    /// `PENDING_TIMEOUT_SECS` since creation. Anyone can crank this.
    /// The refund destination is forced to `viewer_ata` so a cranker cannot
    /// redirect funds.
    pub fn cancel_stale_pending(
        ctx: Context<CancelStalePending>,
        escrow_id: [u8; 32],
    ) -> Result<()> {
        require!(
            ctx.accounts.escrow_state.version == ESCROW_STATE_VERSION,
            CasiError::UnsupportedVersion
        );
        require!(
            ctx.accounts.escrow_state.status == EscrowStatus::Pending,
            CasiError::AlreadySettled
        );
        // Flash viewers can already self-refund at any time via cancel_escrow.
        // Restricting the permissionless crank to Beams prevents a cranker from
        // force-refunding an unmoderated Flash after 7 days and denying the
        // streamer revenue they intended to capture.
        require!(
            ctx.accounts.escrow_state.escrow_type == EscrowType::Beam,
            CasiError::WrongEscrowType
        );

        let now = Clock::get()?.unix_timestamp;
        let age = now.saturating_sub(ctx.accounts.escrow_state.created_at);
        require!(age >= PENDING_TIMEOUT_SECS, CasiError::PendingNotStale);

        ctx.accounts.escrow_state.status = EscrowStatus::Cancelled;

        let total = ctx.accounts.escrow_state.total_amount;
        let bump  = ctx.accounts.escrow_state.bump;

        let signer_seeds: &[&[u8]] = &[ESCROW_SEED, escrow_id.as_ref(), &[bump]];
        let signer = &[signer_seeds];

        // Rent `cranker` spent creating a missing token account; 0 if
        // none was needed. Only this much is reimbursed below.
        let ata_rent_spent = ensure_ata(
            &ctx.accounts.viewer_ata.to_account_info(),
            &ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.token_program,
            &ctx.accounts.associated_token_program,
            &ctx.accounts.system_program,
        )?;

        pda_transfer_checked(
            &ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            total,
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // See sweep_and_close_vault: anything beyond total_amount someone
        // sent to the vault goes to viewer_ata, so the close can't be blocked.
        sweep_and_close_vault(
            &mut ctx.accounts.vault,
            ctx.accounts.viewer_ata.to_account_info(),
            ctx.accounts.viewer.to_account_info(),
            &ctx.accounts.usdc_mint,
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.token_program,
            signer,
        )?;

        // Reimburse the cranker if this call had to create the viewer's
        // refund ATA — see ATA_RENT_LAMPORTS / reimburse_ata_rent.
        reimburse_ata_rent(
            &ctx.accounts.escrow_state.to_account_info(),
            &ctx.accounts.cranker.to_account_info(),
            ata_rent_spent,
        )?;

        emit!(StalePendingCancelled {
            escrow_id,
            age_secs: age,
        });

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn transfer_tokens<'info>(
    from: &InterfaceAccount<'info, TokenAccount>,
    to: &InterfaceAccount<'info, TokenAccount>,
    amount: u64,
    mint: &InterfaceAccount<'info, Mint>,
    authority: &Signer<'info>,
    token_program: &Interface<'info, TokenInterface>,
) -> Result<()> {
    let accounts = TransferChecked {
        from:      from.to_account_info(),
        mint:      mint.to_account_info(),
        to:        to.to_account_info(),
        authority: authority.to_account_info(),
    };
    transfer_checked(
        CpiContext::new(token_program.to_account_info(), accounts),
        amount,
        mint.decimals,
    )
}

fn pda_transfer_checked<'info>(
    from: &InterfaceAccount<'info, TokenAccount>,
    to: AccountInfo<'info>,
    amount: u64,
    mint: &InterfaceAccount<'info, Mint>,
    authority: &AccountInfo<'info>,
    token_program: &Interface<'info, TokenInterface>,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = TransferChecked {
        from:      from.to_account_info(),
        mint:      mint.to_account_info(),
        to,
        authority: authority.clone(),
    };
    transfer_checked(
        CpiContext::new_with_signer(token_program.to_account_info(), accounts, signer_seeds),
        amount,
        mint.decimals,
    )
}

/// Makes sure `ata` — already pinned by the accounts struct to the
/// associated token account of `authority` for `mint` — exists, creating it
/// with `payer`'s SOL if it doesn't. Returns the lamports `payer` actually
/// spent: the new account's rent, or 0 when it already existed.
///
/// This replaces `init_if_needed` on settle-shaped instructions because
/// Anchor runs that before the handler, leaving no way to tell whether an
/// account was created. Without knowing, the ATA-rent buffer the viewer
/// pre-paid was reimbursed to the caller on every call, so in the common
/// case (both accounts already exist) the caller pocketed it instead of it
/// returning to the viewer.
fn ensure_ata<'info>(
    ata: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    payer: &AccountInfo<'info>,
    mint: &InterfaceAccount<'info, Mint>,
    token_program: &Interface<'info, TokenInterface>,
    associated_token_program: &Program<'info, AssociatedToken>,
    system_program: &Program<'info, System>,
) -> Result<u64> {
    if ata.data_is_empty() {
        // Measured rather than assumed: lamports someone already sent to
        // this address reduce what the payer has to put in.
        let before = payer.lamports();
        create_ata(CpiContext::new(
            associated_token_program.to_account_info(),
            CreateAta {
                payer:            payer.clone(),
                associated_token: ata.clone(),
                authority:        authority.clone(),
                mint:             mint.to_account_info(),
                system_program:   system_program.to_account_info(),
                token_program:    token_program.to_account_info(),
            },
        ))?;
        return Ok(before.saturating_sub(payer.lamports()));
    }

    // Existing account: same checks Anchor's associated_token constraint
    // made. Token and Token-2022 accounts both start with mint, then owner.
    require_keys_eq!(*ata.owner, token_program.key(), CasiError::InvalidTokenAccount);
    let data = ata.try_borrow_data()?;
    require!(
        data.len() >= 64
            && data[0..32] == mint.key().to_bytes()
            && data[32..64] == authority.key().to_bytes(),
        CasiError::InvalidTokenAccount
    );
    Ok(0)
}

/// Moves whatever is still in `vault` to `sweep_to`, then closes `vault`.
///
/// Every exit path transfers exactly `escrow_state.total_amount` out of the
/// vault before closing it. The vault is a plain associated token account,
/// so anyone can send tokens to it, and SPL CloseAccount refuses a non-zero
/// balance. Without this sweep, one micro-USDC sent to a vault would make
/// every settle/cancel path for that escrow revert forever, freezing both
/// the viewer's deposit and the streamer's earnings. The extra balance only
/// ever comes from whoever sent it, so where it lands doesn't change any
/// party's share of total_amount.
fn sweep_and_close_vault<'info>(
    vault: &mut InterfaceAccount<'info, TokenAccount>,
    sweep_to: AccountInfo<'info>,
    rent_destination: AccountInfo<'info>,
    mint: &InterfaceAccount<'info, Mint>,
    authority: &AccountInfo<'info>,
    token_program: &Interface<'info, TokenInterface>,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    // The cached deserialization predates this instruction's transfers.
    vault.reload()?;
    let leftover = vault.amount;
    if leftover > 0 {
        pda_transfer_checked(
            vault,
            sweep_to,
            leftover,
            mint,
            authority,
            token_program,
            signer_seeds,
        )?;
    }
    pda_close_account(vault, rent_destination, authority, token_program, signer_seeds)
}

fn pda_close_account<'info>(
    account: &InterfaceAccount<'info, TokenAccount>,
    destination: AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    token_program: &Interface<'info, TokenInterface>,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = CloseAccount {
        account:     account.to_account_info(),
        destination,
        authority:   authority.clone(),
    };
    close_account(
        CpiContext::new_with_signer(token_program.to_account_info(), accounts, signer_seeds),
    )
}

/// Reimburses up to `amount` lamports out of `escrow_state`'s own balance to
/// `dest` — the ATA-rent buffer initialize_escrow pre-collected from the
/// viewer, paid out here to whoever paid to create a missing counterparty
/// ATA. Callers pass what ensure_ata measured, usually 0. `escrow_state` is owned by this program, so adjusting its
/// lamports directly is valid without a CPI (unlike the SPL-token transfers
/// above, which move funds owned by the token program).
///
/// Capped at whatever's actually available above escrow_state's own
/// rent-exempt minimum — by construction this should always exactly match
/// what was pre-funded, but this is computed live via Rent::get() rather
/// than trusting that invariant, so a future account-size change (or an
/// escrow created before this fix, which never received a buffer) can never
/// under-rent the account mid-instruction or panic. escrow_state closes
/// immediately after every caller of this helper returns, sweeping whatever
/// remains to `viewer` exactly as before this change.
fn reimburse_ata_rent<'info>(
    escrow_state: &AccountInfo<'info>,
    dest: &AccountInfo<'info>,
    amount: u64,
) -> Result<()> {
    let rent_exempt_min = Rent::get()?.minimum_balance(escrow_state.data_len());
    let available = escrow_state.lamports().saturating_sub(rent_exempt_min);
    let reimbursement = amount.min(available);
    if reimbursement == 0 {
        return Ok(());
    }
    **escrow_state.try_borrow_mut_lamports()? = escrow_state
        .lamports()
        .checked_sub(reimbursement)
        .ok_or(CasiError::MathOverflow)?;
    **dest.try_borrow_mut_lamports()? = dest
        .lamports()
        .checked_add(reimbursement)
        .ok_or(CasiError::MathOverflow)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Account Contexts
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub initializer: Signer<'info>,

    /// `init` (not `init_if_needed`) makes this instruction callable exactly
    /// once. A second call always fails with AccountAlreadyInitialized.
    #[account(
        init,
        payer  = initializer,
        space  = 8 + GlobalConfig::INIT_SPACE,
        seeds  = [CONFIG_SEED],
        bump,
    )]
    pub config: Account<'info, GlobalConfig>,

    /// The token mint that this deployment will accept for all escrows.
    /// Passing it as a verified on-chain account (rather than a raw Pubkey arg)
    /// means Anchor's InterfaceAccount deserialization confirms it is a real
    /// mint before the handler runs — a typo in the address is caught
    /// immediately rather than silently bricking the deployment forever.
    #[account(mint::token_program = token_program)]
    pub accepted_mint: InterfaceAccount<'info, Mint>,

    /// This program's ProgramData account, owned by the BPF Upgradeable Loader.
    /// Required so the instruction handler can verify that `initializer` is the
    /// current upgrade authority, preventing front-running between deploy and
    /// the first `initialize_config` call.
    ///
    /// CHECK: owner is the BPF Upgradeable Loader; PDA seeds verify it belongs
    ///        to this program. Upgrade-authority check happens in the handler.
    #[account(
        owner = bpf_loader_upgradeable::ID,
        seeds = [crate::ID.as_ref()],
        seeds::program = bpf_loader_upgradeable::ID,
        bump,
    )]
    pub program_data: UncheckedAccount<'info>,

    pub token_program:  Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UpdateConfig<'info> {
    pub admin: Signer<'info>,

    #[account(
        mut,
        seeds   = [CONFIG_SEED],
        bump    = config.bump,
        has_one = admin @ CasiError::Unauthorized,
    )]
    pub config: Account<'info, GlobalConfig>,
}

#[derive(Accounts)]
pub struct TransferAdmin<'info> {
    pub admin: Signer<'info>,

    #[account(
        mut,
        seeds   = [CONFIG_SEED],
        bump    = config.bump,
        has_one = admin @ CasiError::Unauthorized,
    )]
    pub config: Account<'info, GlobalConfig>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct InitializeEscrow<'info> {
    #[account(mut)]
    pub viewer: Signer<'info>,

    /// CHECK: Streamer wallet — stored in EscrowState, verified on settle/deny.
    /// Not required to sign or co-operate at booking time (a viewer can still
    /// book instantly) — but must have a StreamerRegistry account (see
    /// below), a one-time step any real CASI streamer completes during
    /// wallet setup.
    pub streamer: UncheckedAccount<'info>,

    /// Proves `streamer` opted in to receiving CASI escrows at some point in
    /// the past — see register_streamer. Anchor fails this account's
    /// deserialization (AccountNotInitialized) if it's never been created,
    /// which is exactly the gate this exists for: without it, `streamer`
    /// above is a fully unchecked, unsigned pubkey of the CALLER's choosing,
    /// so anyone could open Pending escrows "against" an address that never
    /// signed up for CASI at all. See
    /// docs/fable-security-review-2026-08-10.md Finding 4.
    #[account(
        seeds = [REGISTRY_SEED, streamer.key().as_ref()],
        bump  = streamer_registry.bump,
    )]
    pub streamer_registry: Account<'info, StreamerRegistry>,

    /// Global config is read to enforce: not paused, correct mint, amount cap/floor.
    #[account(
        seeds = [CONFIG_SEED],
        bump,
    )]
    pub config: Account<'info, GlobalConfig>,

    #[account(
        init,
        payer  = viewer,
        space  = 8 + EscrowState::INIT_SPACE,
        seeds  = [ESCROW_SEED, escrow_id.as_ref()],
        bump,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        init,
        payer  = viewer,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = viewer,
        associated_token::token_program = token_program,
    )]
    pub viewer_ata: InterfaceAccount<'info, TokenAccount>,

    /// Must equal `config.accepted_mint`. Enforced in the instruction body
    /// rather than as an inline constraint so the error is `InvalidMint`
    /// rather than a generic account mismatch.
    #[account(
        mint::token_program = token_program,
        constraint = usdc_mint.key() == config.accepted_mint @ CasiError::InvalidMint,
    )]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct ApproveFlash<'info> {
    #[account(mut)]
    pub streamer: Signer<'info>,

    /// CHECK: Receives the vault ATA + EscrowState rent on close. Bound to
    /// the escrow's `viewer` field via `has_one`.
    #[account(mut)]
    pub viewer: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds    = [ESCROW_SEED, escrow_id.as_ref()],
        bump     = escrow_state.bump,
        has_one  = streamer  @ CasiError::Unauthorized,
        has_one  = viewer    @ CasiError::Unauthorized,
        has_one  = usdc_mint @ CasiError::InvalidMint,
        close    = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `streamer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `streamer` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &streamer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub streamer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct DenyFlash<'info> {
    #[account(mut)]
    pub streamer: Signer<'info>,

    #[account(mut)]
    pub viewer: SystemAccount<'info>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = streamer  @ CasiError::Unauthorized,
        has_one = viewer    @ CasiError::Unauthorized,
        has_one = usdc_mint @ CasiError::InvalidMint,
        close   = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `viewer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `streamer` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &viewer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub viewer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct CancelEscrow<'info> {
    #[account(mut)]
    pub viewer: Signer<'info>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = viewer    @ CasiError::Unauthorized,
        has_one = usdc_mint @ CasiError::InvalidMint,
        close   = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = viewer,
        associated_token::token_program = token_program,
    )]
    pub viewer_ata: InterfaceAccount<'info, TokenAccount>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(_escrow_id: [u8; 32])]
pub struct StartBeam<'info> {
    pub streamer: Signer<'info>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, _escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = streamer @ CasiError::Unauthorized,
    )]
    pub escrow_state: Account<'info, EscrowState>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct SettleBeam<'info> {
    /// CHECK: Any signer may trigger settlement once the Beam is Active.
    #[account(mut)]
    pub caller: Signer<'info>,

    #[account(mut)]
    pub streamer: SystemAccount<'info>,

    #[account(mut)]
    pub viewer: SystemAccount<'info>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = streamer  @ CasiError::Unauthorized,
        has_one = viewer    @ CasiError::Unauthorized,
        has_one = usdc_mint @ CasiError::InvalidMint,
        close   = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `streamer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `caller` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &streamer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub streamer_ata: UncheckedAccount<'info>,

    /// CHECK: `viewer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `caller` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &viewer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub viewer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
pub struct RegisterStreamer<'info> {
    #[account(mut)]
    pub streamer: Signer<'info>,

    #[account(
        init_if_needed,
        payer  = streamer,
        space  = 8 + StreamerRegistry::INIT_SPACE,
        seeds  = [REGISTRY_SEED, streamer.key().as_ref()],
        bump,
    )]
    pub registry: Account<'info, StreamerRegistry>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UnregisterStreamer<'info> {
    #[account(mut)]
    pub streamer: Signer<'info>,

    #[account(
        mut,
        seeds   = [REGISTRY_SEED, streamer.key().as_ref()],
        bump    = registry.bump,
        has_one = streamer @ CasiError::Unauthorized,
        close   = streamer,
    )]
    pub registry: Account<'info, StreamerRegistry>,
}

#[derive(Accounts)]
pub struct SetDelegate<'info> {
    #[account(mut)]
    pub streamer: Signer<'info>,

    #[account(
        init_if_needed,
        payer  = streamer,
        space  = 8 + StreamerDelegate::INIT_SPACE,
        seeds  = [DELEGATE_SEED, streamer.key().as_ref()],
        bump,
    )]
    pub delegate: Account<'info, StreamerDelegate>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RevokeDelegate<'info> {
    #[account(mut)]
    pub streamer: Signer<'info>,

    #[account(
        mut,
        seeds   = [DELEGATE_SEED, streamer.key().as_ref()],
        bump    = delegate.bump,
        has_one = streamer @ CasiError::Unauthorized,
        close   = streamer,
    )]
    pub delegate: Account<'info, StreamerDelegate>,
}

#[derive(Accounts)]
#[instruction(_escrow_id: [u8; 32])]
pub struct StartBeamDelegated<'info> {
    pub session: Signer<'info>,

    /// CHECK: Identifies the streamer whose delegate this is. Constraints
    /// below bind this key to both the delegate PDA seed and the escrow's
    /// own `streamer` field, preventing cross-streamer abuse.
    pub streamer: UncheckedAccount<'info>,

    #[account(
        seeds = [DELEGATE_SEED, streamer.key().as_ref()],
        bump  = delegate.bump,
        constraint = delegate.streamer    == streamer.key()   @ CasiError::Unauthorized,
        constraint = delegate.session_key == session.key()    @ CasiError::Unauthorized,
    )]
    pub delegate: Account<'info, StreamerDelegate>,

    #[account(
        mut,
        seeds = [ESCROW_SEED, _escrow_id.as_ref()],
        bump  = escrow_state.bump,
        constraint = escrow_state.streamer == streamer.key() @ CasiError::Unauthorized,
    )]
    pub escrow_state: Account<'info, EscrowState>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct SettleBeamDelegated<'info> {
    pub session: Signer<'info>,

    #[account(mut)]
    pub cranker: Signer<'info>,

    /// CHECK: Receives streamer_amt. Bound to escrow's `streamer` via `has_one`.
    #[account(mut)]
    pub streamer: SystemAccount<'info>,

    /// CHECK: Receives refund + rent. Bound to escrow's `viewer` via `has_one`.
    #[account(mut)]
    pub viewer: SystemAccount<'info>,

    #[account(
        seeds = [DELEGATE_SEED, streamer.key().as_ref()],
        bump  = delegate.bump,
        constraint = delegate.streamer    == streamer.key()   @ CasiError::Unauthorized,
        constraint = delegate.session_key == session.key()    @ CasiError::Unauthorized,
    )]
    pub delegate: Account<'info, StreamerDelegate>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = streamer  @ CasiError::Unauthorized,
        has_one = viewer    @ CasiError::Unauthorized,
        has_one = usdc_mint @ CasiError::InvalidMint,
        close   = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `streamer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `cranker` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &streamer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub streamer_ata: UncheckedAccount<'info>,

    /// CHECK: `viewer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `cranker` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &viewer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub viewer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct ApproveFlashDelegated<'info> {
    pub session: Signer<'info>,

    #[account(mut)]
    pub cranker: Signer<'info>,

    /// CHECK: Receives the full escrowed tokens. Bound via `has_one`.
    #[account(mut)]
    pub streamer: SystemAccount<'info>,

    /// CHECK: Receives vault ATA + EscrowState rent. Bound via `has_one`.
    #[account(mut)]
    pub viewer: UncheckedAccount<'info>,

    #[account(
        seeds = [DELEGATE_SEED, streamer.key().as_ref()],
        bump  = delegate.bump,
        constraint = delegate.streamer    == streamer.key() @ CasiError::Unauthorized,
        constraint = delegate.session_key == session.key()  @ CasiError::Unauthorized,
    )]
    pub delegate: Account<'info, StreamerDelegate>,

    #[account(
        mut,
        seeds    = [ESCROW_SEED, escrow_id.as_ref()],
        bump     = escrow_state.bump,
        has_one  = streamer  @ CasiError::Unauthorized,
        has_one  = viewer    @ CasiError::Unauthorized,
        has_one  = usdc_mint @ CasiError::InvalidMint,
        close    = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `streamer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `cranker` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &streamer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub streamer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct DenyFlashDelegated<'info> {
    pub session: Signer<'info>,

    #[account(mut)]
    pub cranker: Signer<'info>,

    /// CHECK: Delegate-PDA seed anchor. Not a funds destination.
    pub streamer: SystemAccount<'info>,

    /// CHECK: Refund + rent destination. Bound via `has_one`.
    #[account(mut)]
    pub viewer: SystemAccount<'info>,

    #[account(
        seeds = [DELEGATE_SEED, streamer.key().as_ref()],
        bump  = delegate.bump,
        constraint = delegate.streamer    == streamer.key() @ CasiError::Unauthorized,
        constraint = delegate.session_key == session.key()  @ CasiError::Unauthorized,
    )]
    pub delegate: Account<'info, StreamerDelegate>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = streamer  @ CasiError::Unauthorized,
        has_one = viewer    @ CasiError::Unauthorized,
        has_one = usdc_mint @ CasiError::InvalidMint,
        close   = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `viewer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `cranker` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &viewer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub viewer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(escrow_id: [u8; 32])]
pub struct CancelStalePending<'info> {
    #[account(mut)]
    pub cranker: Signer<'info>,

    /// CHECK: Refund + rent destination. Bound to escrow's `viewer` via `has_one`.
    #[account(mut)]
    pub viewer: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds   = [ESCROW_SEED, escrow_id.as_ref()],
        bump    = escrow_state.bump,
        has_one = viewer    @ CasiError::Unauthorized,
        has_one = usdc_mint @ CasiError::InvalidMint,
        close   = viewer,
    )]
    pub escrow_state: Account<'info, EscrowState>,

    #[account(
        mut,
        associated_token::mint          = usdc_mint,
        associated_token::authority     = escrow_state,
        associated_token::token_program = token_program,
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: `viewer`'s associated token account, pinned by `address`.
    /// Created in the handler when missing (see ensure_ata) so `cranker` is
    /// reimbursed only for rent it actually spent.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(
            &viewer.key(), &usdc_mint.key(), &token_program.key(),
        ),
    )]
    pub viewer_ata: UncheckedAccount<'info>,

    #[account(mint::token_program = token_program)]
    pub usdc_mint: InterfaceAccount<'info, Mint>,

    pub token_program:            Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program:           Program<'info, System>,
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// One global config account per deployment, seeded by CONFIG_SEED.
/// Initialized once by the deployer; `accepted_mint` is immutable after that.
#[account]
#[derive(InitSpace)]
pub struct GlobalConfig {
    pub version:            u8,
    pub admin:              Pubkey,
    /// The only token mint accepted by `initialize_escrow`. Immutable.
    pub accepted_mint:      Pubkey,
    /// When true, `initialize_escrow` is blocked. Existing escrows are unaffected.
    pub paused:             bool,
    /// Per-escrow maximum in token micro-units. 0 = no cap.
    pub max_escrow_amount:  u64,
    /// Per-escrow minimum in token micro-units. 0 = no floor.
    /// Set to a value that makes ATA-rent griefing uneconomical
    /// (e.g. 1_000_000 = 1 USDC at 6 decimals; each deny costs the
    /// streamer ~0.002 SOL to init the viewer ATA).
    pub min_escrow_amount:  u64,
    pub bump:               u8,
}

#[account]
#[derive(InitSpace)]
pub struct EscrowState {
    // ─── Original layout (v0). Do NOT reorder; off-chain decoders in
    // `src/lib/casi-escrow-decoder.ts` and the reconciler read `status` at
    // byte offset 161 from the start of the account data (= 8-byte
    // discriminator + fixed fields below).
    pub escrow_id:       [u8; 32],
    pub viewer:          Pubkey,
    pub streamer:        Pubkey,
    pub usdc_mint:       Pubkey,
    pub total_amount:    u64,
    pub duration_secs:   u64,
    pub start_timestamp: i64,
    pub escrow_type:     EscrowType,
    pub status:          EscrowStatus,   // ← byte offset 161
    pub bump:            u8,             // ← byte offset 162

    // ─── v1 additions (appended so the above offsets are preserved).
    pub version:         u8,
    pub created_at:      i64,
}

#[account]
#[derive(InitSpace)]
pub struct StreamerDelegate {
    pub version:     u8,
    pub streamer:    Pubkey,
    pub session_key: Pubkey,
    pub expires_at:  i64,
    pub bump:        u8,
}

/// One per streamer who's opted in to receiving CASI escrows. Existence
/// alone is the whole signal — initialize_escrow just needs this account to
/// deserialize successfully for whatever `streamer` pubkey is targeted.
#[account]
#[derive(InitSpace)]
pub struct StreamerRegistry {
    pub version:  u8,
    pub streamer: Pubkey,
    pub bump:     u8,
}

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

#[derive(AnchorSerialize, AnchorDeserialize, Clone, PartialEq, Eq, InitSpace)]
pub enum EscrowType {
    Flash,
    Beam,
}

impl EscrowType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(EscrowType::Flash),
            1 => Ok(EscrowType::Beam),
            _ => err!(CasiError::InvalidEscrowType),
        }
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, PartialEq, Eq, InitSpace)]
pub enum EscrowStatus {
    Pending,
    Active,
    Settled,
    Cancelled,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[event]
pub struct ConfigInitialized {
    pub admin:             Pubkey,
    pub accepted_mint:     Pubkey,
    pub max_escrow_amount: u64,
    pub min_escrow_amount: u64,
}

#[event]
pub struct ConfigUpdated {
    pub paused:            bool,
    pub max_escrow_amount: u64,
    pub min_escrow_amount: u64,
}

#[event]
pub struct AdminTransferred {
    pub old_admin: Pubkey,
    pub new_admin: Pubkey,
}

#[event]
pub struct EscrowInitialized {
    pub escrow_id:       [u8; 32],
    pub viewer:          Pubkey,
    pub streamer:        Pubkey,
    pub amount:          u64,
    pub escrow_type_val: u8,
}

#[event]
pub struct FlashSettled {
    pub escrow_id:       [u8; 32],
    pub streamer_amount: u64,
    pub approved:        bool,
}

#[event]
pub struct BeamSettled {
    pub escrow_id:      [u8; 32],
    pub streamer_amount: u64,
    pub viewer_refund:  u64,
}

#[event]
pub struct BeamStarted {
    pub escrow_id:       [u8; 32],
    pub streamer:        Pubkey,
    pub start_timestamp: i64,
    pub delegated:       bool,
}

#[event]
pub struct StreamerRegistered {
    pub streamer: Pubkey,
}

#[event]
pub struct StreamerUnregistered {
    pub streamer: Pubkey,
}

#[event]
pub struct DelegateInstalled {
    pub streamer:    Pubkey,
    pub session_key: Pubkey,
    pub expires_at:  i64,
}

#[event]
pub struct DelegateRevoked {
    pub streamer: Pubkey,
}

#[event]
pub struct StalePendingCancelled {
    pub escrow_id: [u8; 32],
    pub age_secs:  i64,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[error_code]
pub enum CasiError {
    #[msg("Amount must be greater than zero")]
    InvalidAmount,
    #[msg("Duration must be > 0 for Beam escrows")]
    InvalidDuration,
    #[msg("Flash escrows must have duration_secs == 0")]
    FlashMustHaveZeroDuration,
    #[msg("Invalid escrow type — expected 0 (Flash) or 1 (Beam)")]
    InvalidEscrowType,
    #[msg("Caller is not the authorized party for this escrow")]
    Unauthorized,
    #[msg("Escrow is not in Pending status")]
    AlreadySettled,
    #[msg("Escrow is not in Active status")]
    NotActive,
    #[msg("This instruction requires a different escrow type")]
    WrongEscrowType,
    #[msg("Arithmetic overflow or underflow")]
    MathOverflow,
    #[msg("Account layout version is not supported by this program")]
    UnsupportedVersion,
    #[msg("Delegate expiry must be in the future")]
    InvalidExpiry,
    #[msg("Delegate expiry exceeds the maximum allowed lifetime")]
    DelegateLifetimeExceedsMax,
    #[msg("Delegate has expired — streamer must re-install")]
    DelegateExpired,
    #[msg("Pending escrow has not yet passed the stale timeout")]
    PendingNotStale,
    #[msg("Protocol is paused — new escrows cannot be created")]
    ProtocolPaused,
    #[msg("Token mint does not match the configured accepted mint")]
    InvalidMint,
    #[msg("Amount exceeds the per-escrow cap set in GlobalConfig")]
    AmountExceedsCap,
    #[msg("Admin address cannot be the zero address")]
    InvalidAdmin,
    #[msg("Token mint has a TransferHook extension — not accepted by this program")]
    TransferHookNotAllowed,
    #[msg("Amount is below the per-escrow minimum set in GlobalConfig")]
    AmountBelowMin,
    #[msg("min_escrow_amount cannot exceed max_escrow_amount")]
    InvalidCapFloor,
    #[msg("Token account does not belong to the expected owner and mint")]
    InvalidTokenAccount,
}
