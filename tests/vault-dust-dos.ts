/**
 * CASI Escrow — vault dust DoS (reported externally by KupiaSec, 2026-10).
 *
 * Every exit path moves exactly `escrow_state.total_amount` out of the vault
 * and then closes it. The vault is the escrow PDA's associated token
 * account, so anyone can send tokens to it, and SPL CloseAccount fails on a
 * non-zero balance. Before the fix, one micro-USDC sent to the vault made
 * every settle/cancel path for that escrow revert, permanently freezing the
 * viewer's deposit and the streamer's earnings.
 *
 * The fix (`sweep_and_close_vault` in lib.rs) re-reads the vault after the
 * planned transfers and sends any leftover on before closing. Each test
 * below dusts a vault from an unrelated wallet, runs one exit path, and
 * checks that it succeeds, the vault is gone, and no token went missing.
 *
 * `cancel_stale_pending` uses the same helper but needs a 7-day clock jump
 * that a live-clock local validator can't do (same limitation noted in
 * security-findings.ts), so it isn't exercised here.
 */

import * as anchor from "@coral-xyz/anchor";
import BN from "bn.js";
import {
  ASSOCIATED_TOKEN_PROGRAM_ID,
  TOKEN_PROGRAM_ID,
  createMint,
  getAccount,
  getAssociatedTokenAddressSync,
  getOrCreateAssociatedTokenAccount,
  mintTo,
  transfer,
} from "@solana/spl-token";
import {
  Keypair,
  LAMPORTS_PER_SOL,
  PublicKey,
  SystemProgram,
} from "@solana/web3.js";
import { expect } from "chai";
import { randomBytes } from "crypto";

const ESCROW_SEED   = Buffer.from("casi-escrow");
const CONFIG_SEED   = Buffer.from("casi-config");
const DELEGATE_SEED = Buffer.from("casi-delegate");
const REGISTRY_SEED = Buffer.from("casi-registry");
const TYPE_FLASH = 0;
const TYPE_BEAM  = 1;

const DEPOSIT = 1_000_000n; // 1 USDC
const DUST    = 1n;         // 1 micro-USDC

function makeEscrowId(): number[] {
  return Array.from(randomBytes(32));
}

function derivePda(seeds: Buffer[], programId: PublicKey): PublicKey {
  return PublicKey.findProgramAddressSync(seeds, programId)[0];
}

function nowSecs(): number {
  return Math.floor(Date.now() / 1000);
}

describe("casi-escrow — vault dust DoS (external report, 2026-10)", () => {
  const provider = anchor.AnchorProvider.env();
  anchor.setProvider(provider);

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const program: any = anchor.workspace.CasiEscrow;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const payer: Keypair = ((provider.wallet as any).payer) as Keypair;

  let usdcMint: PublicKey;
  let configPda: PublicKey;
  let attackerAta: PublicKey;
  const attacker = Keypair.generate();

  interface Ctx {
    viewer: Keypair;
    streamer: Keypair;
    viewerAta: PublicKey;
    streamerAta: PublicKey;
    escrowId: number[];
    escrowPda: PublicKey;
    vault: PublicKey;
  }

  async function airdrop(pubkey: PublicKey, sol = 2) {
    const sig = await provider.connection.requestAirdrop(pubkey, sol * LAMPORTS_PER_SOL);
    await provider.connection.confirmTransaction(sig, "confirmed");
  }

  async function balanceOf(ata: PublicKey): Promise<bigint> {
    try {
      return (await getAccount(provider.connection, ata)).amount;
    } catch {
      return 0n;
    }
  }

  before(async function () {
    this.timeout(30_000);
    configPda = derivePda([CONFIG_SEED], program.programId);
    const existing = await provider.connection.getAccountInfo(configPda);
    if (existing) {
      const cfg = await program.account.globalConfig.fetch(configPda);
      usdcMint = cfg.acceptedMint as PublicKey;
    } else {
      usdcMint = await createMint(provider.connection, payer, payer.publicKey, null, 6);
      const progInfo = await provider.connection.getAccountInfo(program.programId);
      if (!progInfo) throw new Error("casi_escrow program not found on localnet");
      await program.methods
        .initializeConfig(new BN(0), new BN(0))
        .accounts({
          initializer: payer.publicKey,
          config: configPda,
          acceptedMint: usdcMint,
          programData: new PublicKey(progInfo.data.slice(4, 36)),
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        })
        .signers([payer])
        .rpc();
    }

    await airdrop(attacker.publicKey);
    attackerAta = (
      await getOrCreateAssociatedTokenAccount(provider.connection, payer, usdcMint, attacker.publicKey)
    ).address;
    await mintTo(provider.connection, payer, usdcMint, attackerAta, payer, 100n);
  });

  async function setup(amount: bigint, durationSecs: bigint, typeVal: 0 | 1): Promise<Ctx> {
    const viewer = Keypair.generate();
    const streamer = Keypair.generate();
    await airdrop(viewer.publicKey);
    await airdrop(streamer.publicKey);
    await program.methods
      .registerStreamer()
      .accounts({
        streamer: streamer.publicKey,
        registry: derivePda([REGISTRY_SEED, streamer.publicKey.toBuffer()], program.programId),
        systemProgram: SystemProgram.programId,
      })
      .signers([streamer])
      .rpc();

    const viewerAta = (
      await getOrCreateAssociatedTokenAccount(provider.connection, payer, usdcMint, viewer.publicKey)
    ).address;
    await mintTo(provider.connection, payer, usdcMint, viewerAta, payer, amount);
    const streamerAta = getAssociatedTokenAddressSync(usdcMint, streamer.publicKey);

    const escrowId = makeEscrowId();
    const escrowPda = derivePda([ESCROW_SEED, Buffer.from(escrowId)], program.programId);
    const vault = getAssociatedTokenAddressSync(usdcMint, escrowPda, true);
    const ctx = { viewer, streamer, viewerAta, streamerAta, escrowId, escrowPda, vault };

    await program.methods
      .initializeEscrow(escrowId, new BN(amount.toString()), new BN(durationSecs.toString()), typeVal)
      .accounts({
        viewer: viewer.publicKey,
        streamer: streamer.publicKey,
        config: configPda,
        escrowState: escrowPda,
        vault,
        viewerAta,
        usdcMint,
        tokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      })
      .signers([viewer])
      .rpc();
    return ctx;
  }

  /** An unrelated wallet sends dust straight to the vault — no program call. */
  async function dust(ctx: Ctx) {
    await transfer(provider.connection, attacker, attackerAta, ctx.vault, attacker, DUST);
    expect(await balanceOf(ctx.vault)).to.equal(DEPOSIT + DUST);
  }

  /** The exit succeeded, the vault is closed, and deposit + dust all landed. */
  async function expectCleanExit(ctx: Ctx) {
    expect(await provider.connection.getAccountInfo(ctx.vault)).to.equal(null);
    expect(await provider.connection.getAccountInfo(ctx.escrowPda)).to.equal(null);
    const total = (await balanceOf(ctx.viewerAta)) + (await balanceOf(ctx.streamerAta));
    expect(total).to.equal(DEPOSIT + DUST);
  }

  async function startBeam(ctx: Ctx) {
    await program.methods
      .startBeam(ctx.escrowId)
      .accounts({ streamer: ctx.streamer.publicKey, escrowState: ctx.escrowPda })
      .signers([ctx.streamer])
      .rpc();
  }

  async function installDelegate(ctx: Ctx): Promise<{ session: Keypair; cranker: Keypair; delegate: PublicKey }> {
    const session = Keypair.generate();
    const cranker = Keypair.generate();
    await airdrop(cranker.publicKey);
    const delegate = derivePda([DELEGATE_SEED, ctx.streamer.publicKey.toBuffer()], program.programId);
    await program.methods
      .setDelegate(session.publicKey, new BN(nowSecs() + 3600))
      .accounts({ streamer: ctx.streamer.publicKey, delegate, systemProgram: SystemProgram.programId })
      .signers([ctx.streamer])
      .rpc();
    return { session, cranker, delegate };
  }

  const common = () => ({
    usdcMint,
    tokenProgram: TOKEN_PROGRAM_ID,
    associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
    systemProgram: SystemProgram.programId,
  });

  it("settle_beam still settles a dusted Active beam", async () => {
    const ctx = await setup(DEPOSIT, 3600n, TYPE_BEAM);
    await startBeam(ctx);
    await dust(ctx);
    await program.methods
      .settleBeam(ctx.escrowId)
      .accounts({
        caller: ctx.streamer.publicKey,
        streamer: ctx.streamer.publicKey,
        viewer: ctx.viewer.publicKey,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        streamerAta: ctx.streamerAta,
        viewerAta: ctx.viewerAta,
        ...common(),
      })
      .signers([ctx.streamer])
      .rpc();
    await expectCleanExit(ctx);
  });

  it("settle_beam_delegated still settles a dusted Active beam", async () => {
    const ctx = await setup(DEPOSIT, 3600n, TYPE_BEAM);
    await startBeam(ctx);
    const { session, cranker, delegate } = await installDelegate(ctx);
    await dust(ctx);
    await program.methods
      .settleBeamDelegated(ctx.escrowId)
      .accounts({
        session: session.publicKey,
        cranker: cranker.publicKey,
        streamer: ctx.streamer.publicKey,
        viewer: ctx.viewer.publicKey,
        delegate,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        streamerAta: ctx.streamerAta,
        viewerAta: ctx.viewerAta,
        ...common(),
      })
      .signers([session, cranker])
      .rpc();
    await expectCleanExit(ctx);
  });

  it("cancel_escrow still refunds a dusted Pending beam", async () => {
    const ctx = await setup(DEPOSIT, 3600n, TYPE_BEAM);
    await dust(ctx);
    await program.methods
      .cancelEscrow(ctx.escrowId)
      .accounts({
        viewer: ctx.viewer.publicKey,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        viewerAta: ctx.viewerAta,
        ...common(),
      })
      .signers([ctx.viewer])
      .rpc();
    await expectCleanExit(ctx);
    expect(await balanceOf(ctx.viewerAta)).to.equal(DEPOSIT + DUST);
  });

  it("approve_flash still pays out a dusted Flash", async () => {
    const ctx = await setup(DEPOSIT, 0n, TYPE_FLASH);
    await dust(ctx);
    await program.methods
      .approveFlash(ctx.escrowId)
      .accounts({
        streamer: ctx.streamer.publicKey,
        viewer: ctx.viewer.publicKey,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        streamerAta: ctx.streamerAta,
        ...common(),
      })
      .signers([ctx.streamer])
      .rpc();
    await expectCleanExit(ctx);
    expect(await balanceOf(ctx.streamerAta)).to.equal(DEPOSIT + DUST);
  });

  it("deny_flash still refunds a dusted Flash", async () => {
    const ctx = await setup(DEPOSIT, 0n, TYPE_FLASH);
    await dust(ctx);
    await program.methods
      .denyFlash(ctx.escrowId)
      .accounts({
        streamer: ctx.streamer.publicKey,
        viewer: ctx.viewer.publicKey,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        viewerAta: ctx.viewerAta,
        ...common(),
      })
      .signers([ctx.streamer])
      .rpc();
    await expectCleanExit(ctx);
    expect(await balanceOf(ctx.viewerAta)).to.equal(DEPOSIT + DUST);
  });

  it("approve_flash_delegated still pays out a dusted Flash", async () => {
    const ctx = await setup(DEPOSIT, 0n, TYPE_FLASH);
    const { session, cranker, delegate } = await installDelegate(ctx);
    await dust(ctx);
    await program.methods
      .approveFlashDelegated(ctx.escrowId)
      .accounts({
        session: session.publicKey,
        cranker: cranker.publicKey,
        streamer: ctx.streamer.publicKey,
        viewer: ctx.viewer.publicKey,
        delegate,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        streamerAta: ctx.streamerAta,
        ...common(),
      })
      .signers([session, cranker])
      .rpc();
    await expectCleanExit(ctx);
  });

  it("deny_flash_delegated still refunds a dusted Flash", async () => {
    const ctx = await setup(DEPOSIT, 0n, TYPE_FLASH);
    const { session, cranker, delegate } = await installDelegate(ctx);
    await dust(ctx);
    await program.methods
      .denyFlashDelegated(ctx.escrowId)
      .accounts({
        session: session.publicKey,
        cranker: cranker.publicKey,
        streamer: ctx.streamer.publicKey,
        viewer: ctx.viewer.publicKey,
        delegate,
        escrowState: ctx.escrowPda,
        vault: ctx.vault,
        viewerAta: ctx.viewerAta,
        ...common(),
      })
      .signers([session, cranker])
      .rpc();
    await expectCleanExit(ctx);
  });
});
