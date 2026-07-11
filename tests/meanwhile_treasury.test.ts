/**
 * Integration tests for the treasury core: initialize, oracle configuration,
 * and authority gating.
 *
 * Runs under `anchor test` (which boots a local validator and sets the
 * ANCHOR_* env). The crank's swap path needs a real/forked AMM plus live
 * Switchboard quotes and is covered on devnet — see README "Testing".
 */
import * as anchor from "@coral-xyz/anchor";
import { createMint, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { Keypair } from "@solana/web3.js";
import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import { feedIdBytes, oracleConfigPda, treasuryPda, u64LeBytes } from "../scripts/lib";

const provider = anchor.AnchorProvider.env();
anchor.setProvider(provider);
const program = anchor.workspace.MeanwhileTreasury as anchor.Program<anchor.Idl>;

const BUYBACK_BPS = 3000; // 30%
const swapProgram = Keypair.generate().publicKey; // pinned target; not invoked in these tests
const pool = Keypair.generate().publicKey;
const switchboardQueue = Keypair.generate().publicKey;
const feedId = feedIdBytes("11".repeat(32));

let usdcMint: anchor.web3.PublicKey;
let cashbackMint: anchor.web3.PublicKey;

beforeAll(async () => {
  // Genesis-loaded BPF programs (the SPL fixtures in Anchor.toml) only become
  // executable from slot 1, and `anchor test` starts the suite fast enough to
  // land in slot 0 — wait a couple of slots before touching the token program.
  while ((await provider.connection.getSlot()) < 2) {
    await new Promise((resolve) => setTimeout(resolve, 200));
  }

  const authority = (provider.wallet as anchor.Wallet).payer;
  usdcMint = await createMint(provider.connection, authority, authority.publicKey, null, 6);
  cashbackMint = await createMint(provider.connection, authority, authority.publicKey, null, 6);
});

describe("meanwhile_treasury", () => {
  it("initializes the treasury with the configured buyback bps", async () => {
    await program.methods
      .initialize(BUYBACK_BPS, swapProgram)
      .accounts({ authority: provider.publicKey, usdcMint, cashbackMint, cashbackTokenProgram: TOKEN_PROGRAM_ID })
      .rpc();

    const state = await (program.account as any).treasury.fetch(treasuryPda(program));
    expect(state.buybackBps).toBe(BUYBACK_BPS);
    expect(Number(state.buybackCount)).toBe(0);
    expect(state.totalSpentBaseUnits.toString()).toBe("0");
  });

  it("pins the oracle config (queue, feed id, pool, limits)", async () => {
    await program.methods
      .configureOracle(
        switchboardQueue,
        feedId,
        pool,
        new anchor.BN(150),
        300,
        new anchor.BN(100_000_000),
        new anchor.BN(750)
      )
      .accounts({
        authority: provider.publicKey,
        treasury: treasuryPda(program),
        oracleConfig: oracleConfigPda(program)
      })
      .rpc();

    const config = await (program.account as any).oracleConfig.fetch(oracleConfigPda(program));
    expect(new anchor.web3.PublicKey(config.switchboardQueue).equals(switchboardQueue)).toBe(true);
    expect(Buffer.from(config.revenueFeedId).toString("hex")).toBe("11".repeat(32));
    expect(new anchor.web3.PublicKey(config.pool).equals(pool)).toBe(true);
    expect(config.maxSlippageBps).toBe(300);
    expect(Number(config.maxTrancheBaseUnits)).toBe(100_000_000);
    expect(Number(config.lastCrankSlot)).toBe(0);
  });

  it("rejects configure_oracle from a non-authority signer", async () => {
    const intruder = Keypair.generate();
    const sig = await provider.connection.requestAirdrop(intruder.publicKey, 1e9);
    await provider.connection.confirmTransaction(sig);

    let threw = false;
    try {
      await program.methods
        .configureOracle(
          switchboardQueue,
          feedId,
          pool,
          new anchor.BN(1),
          0,
          new anchor.BN(1),
          new anchor.BN(0)
        )
        .accounts({
          authority: intruder.publicKey,
          treasury: treasuryPda(program),
          oracleConfig: oracleConfigPda(program)
        })
        .signers([intruder])
        .rpc();
    } catch {
      threw = true;
    }
    expect(threw).toBe(true);
  });

  it("derives buyback PDAs from the little-endian index", () => {
    // Guards against the seed encoding drifting from the program's to_le_bytes().
    expect(u64LeBytes(1).toString("hex")).toBe("0100000000000000");
  });
});

afterAll(async () => {
  // Local validator is torn down by anchor; nothing to clean up here.
});
