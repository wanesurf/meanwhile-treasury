# Meanwhile Treasury

The on-chain buy-and-burn program behind [$CASHBACK](https://meanwhile.cash): it converts
attested advertiser revenue into permanent $CASHBACK supply reduction, with **no trusted
operator in the money path**.

- Program: [`GZoRrzqnSor9tQMB1VsZa2hyFPVnzBGvWtSCLQqqvuBN`](https://solscan.io/account/GZoRrzqnSor9tQMB1VsZa2hyFPVnzBGvWtSCLQqqvuBN) (Solana mainnet)
- Live activity: [meanwhile.cash/transparency](https://meanwhile.cash/transparency)
- First permissionless buy-and-burn: [solscan.io/tx/4kL9rF...NYy27BZ](https://solscan.io/tx/4kL9rFCQfLJTBkLWMbVVHaxfpTeJ6UY8zQSJd99VMhPKC3KnLQ9jLfRDBQDCUmGtQ81nx99ES3ctxQAukNYy27BZ)
- Revenue feed: [explorer.switchboardlabs.xyz/feed-explorer/8a9bfc89...d95336](https://explorer.switchboardlabs.xyz/feed-explorer/8a9bfc89678884bb6727a6cb9d07c1174ac07fb644883628dc8d147821d95336)

## What happens, end to end

```
Meanwhile API                Switchboard oracles           this program
/v1/oracle/revenue  ──────▶  fetch + sign the value ────▶  verify signatures
(public endpoint,            (Ed25519 quote,               cap lifetime spend
 anyone can open it)          anyone can request it)       swap USDC -> $CASHBACK
                                                           burn, atomically
```

1. **The revenue figure is public.** The Meanwhile API exposes
   `total_completed_settled_cents`: cumulative settled advertiser spend over *completed*
   campaigns, in integer USD cents. A campaign contributes nothing until its funding has
   fully settled, then its final amount forever. The figure is therefore **monotonic**,
   so a stale or replayed oracle quote can only under-authorize, never over-authorize.
2. **Switchboard oracles attest it.** Oracles on the pinned queue independently fetch the
   endpoint and sign what they saw. The program never trusts the API; it verifies the
   oracle signatures on-chain (Switchboard's standard `QuoteVerifier`: Ed25519
   instruction verification, queue signer membership, signed slothash, staleness bound).
3. **Anyone executes the buyback.** `crank_buyback` is permissionless. The caller submits
   the Switchboard quote instruction and the crank in one transaction. The program:
   - requires the quote to match the **pinned feed id** (the hash of the stored job
     definition: URL + JSON path, so the value's provenance is verifiable) and the
     **pinned queue**, within a max-age bound;
   - converts attested cents into the lifetime spend cap
     `attested_cents x buyback_bps` (USDC base units) and requires this swap's ceiling
     to fit inside `cap - total_spent`;
   - rate-limits the public crank: bounded tranche per call plus a slot cooldown;
   - enforces a **price floor derived from the pinned pool's reserves** (constant
     product, with a conservative fee ceiling), so a hostile cranker cannot dump the
     budget into a manipulated price;
   - swaps USDC to $CASHBACK on the pinned pump.fun (PumpSwap) pool, with the program
     itself building and signing the CPI (callers pass amounts and accounts, never
     instruction bytes);
   - **burns everything received in the same transaction** and writes a `BuybackRecord`.
4. **Attribution is public data.** Per-campaign "this campaign's revenue has been bought
   back" is a deterministic off-chain join (FIFO by campaign completion) between the
   API's campaign list and the on-chain `BuybackRecord`s, rendered on the transparency
   page. Anyone can recompute it.

## Instructions

| Instruction | Signer | Purpose |
|---|---|---|
| `initialize(buyback_bps, swap_program)` | authority (once) | Create the treasury PDA and program-owned USDC / $CASHBACK vaults; pin the AMM program. |
| `configure_oracle(queue, feed_id, pool, max_quote_age, max_slippage_bps, max_tranche, cooldown)` | authority | Pin everything the permissionless crank trusts, and its rate limits. |
| `crank_buyback(base_amount_out, max_quote_amount_in)` | **anyone** | Verify the Switchboard quote, then swap and burn within the attested cap. |
| `burn_cashback(amount)` | authority | Manual burn of residual vault balance. Irreversible. |
| `update_config(new_authority?, new_buyback_bps?, new_swap_program?)` | authority | Rotate config. |

## State

- **`Treasury`** (PDA `["treasury"]`): authority, mints, vaults, pinned swap program,
  `buyback_bps`, and cumulative counters (`total_spent_base_units`,
  `total_cashback_bought`, `total_cashback_burned`), all publicly readable.
- **`OracleConfig`** (PDA `["oracle_config"]`): pinned Switchboard queue and revenue feed
  id, pinned pool, quote max age, slippage bound, tranche cap, crank cooldown,
  last crank slot.
- **`BuybackRecord`** (PDA `["buyback", index]`): one per executed buyback: USDC in,
  $CASHBACK out and burned, the attested revenue total used, who cranked, when. The
  append-only history the transparency page reads.

Money units: USD in **cents** (1 cent = 10,000 USDC base units); token amounts in base
units. Switchboard values arrive scaled by 1e18 and must divide back to an exact integer
cent count or the crank fails closed.

## Security model, stated honestly

**What is trustless:** the spend cap (oracle-attested, signature-verified on-chain), the
execution path (permissionless, rate-limited, price-floored), custody (vaults are owned
by the treasury PDA; no private key can sign a transfer out), and the burn (atomic with
the swap; bought tokens never sit in reach of anyone).

**What is trusted today:**

- **The revenue endpoint's content.** Oracles attest what the public API said, making the
  figure tamper-evident and reproducible (open the URL yourself), not independently true.
  This bridge narrows as advertiser payments move on-chain and closes with the planned
  zero-knowledge settlement proofs (SP1), where the buyback budget becomes a proven
  output of the published rules.

  **This oracle-attested design is a deliberately transitory state.** The end state is
  Proof of Attention: the buyback budget, the revenue split, and the fraud rules that
  decide which ad views count all become a single SP1 validity proof, verified on-chain
  by this same program, with no trusted operator and no attested number anywhere in the
  path. Switchboard attestation is the honest v1 bridge while we build it. See the
  [litepaper](https://meanwhile.cash/litepaper) for the full Proof of Attention design
  and the migration path.
- **The authority key** can rotate config (including `swap_program` and the oracle
  pinning) and burn vault residue. It cannot move USDC or $CASHBACK out. Migration of
  the authority and the program upgrade authority to a Squads multisig is planned; until
  then this is a single operator key and you should weight it accordingly.
- **Delivery liveness.** Nothing forces cranks to happen; anyone can, nobody must.

Found something? See [SECURITY.md](SECURITY.md).

## Build, test, verify

```bash
# prerequisites: rust, solana cli, anchor 0.31.0, bun
anchor build
anchor test        # boots a local validator with the SPL fixtures in tests/
```

To check that this source is what runs on mainnet, use
[verified builds](https://solana.com/developers/guides/advanced/verified-builds):

```bash
solana-verify verify-from-repo --program-id GZoRrzqnSor9tQMB1VsZa2hyFPVnzBGvWtSCLQqqvuBN <this repo url>
```

The `idl/` directory carries the Anchor IDL for client integration.

## License

Apache-2.0. See [LICENSE](LICENSE).
