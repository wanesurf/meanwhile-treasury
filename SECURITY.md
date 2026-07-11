# Security policy

## Reporting a vulnerability

Email **helwan.mande@gmail.com** with the details. Please do not open a public issue for
anything exploitable. We aim to acknowledge within 48 hours.

If the finding involves funds at risk in the deployed program
(`GZoRrzqnSor9tQMB1VsZa2hyFPVnzBGvWtSCLQqqvuBN`), say so in the subject line.

## Known posture (so you do not have to rediscover it)

These are deliberate, documented trade-offs of the current version, not undisclosed
surprises. They are also listed in the README's trust model.

1. **Single authority key.** The treasury authority and the program upgrade authority are
   currently single operator keys. Planned migration: Squads multisig. The authority
   cannot withdraw funds; it can rotate configuration (`update_config`,
   `configure_oracle`) and burn vault residue.
2. **`update_config` can re-point `swap_program`,** and `configure_oracle` can re-point
   the queue, feed and pool. A compromised authority could therefore direct future
   buybacks through a hostile venue, bounded per crank by the tranche cap, cooldown and
   price floor. Hardening (freezing these after configuration settles) is planned
   alongside the multisig migration.
3. **The oracle attests a public API's statement,** not ground truth. The revenue
   endpoint is public and its history is reproducible, but its content originates from
   Meanwhile's payment ledger until payments are fully on-chain or proven (SP1 roadmap).
4. **Crank liveness is unforced.** Buybacks require someone (anyone) to crank.

## Scope

In scope: the program in `programs/meanwhile_treasury`, its account constraints, CPI
construction, oracle verification, arithmetic, and rate limiting.

Out of scope for this repo: the Meanwhile API, website, extension, and the Switchboard
oracle network itself (report Switchboard issues to Switchboard).
