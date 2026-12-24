# Changelog

## 0.1.11 — 2026-12-24

- The MCP server reports the version of the `manus` binary instead of the version of this crate.
- The help texts say what happens on Linux, where there is neither a Keychain nor Touch ID.

## 0.1.10 — 2026-12-24

- Mainnet on Linux, without Touch ID. Where no human can approve, `manus agent setup --cluster
  mainnet-beta` creates a wallet with a small budget: 1 USDC at a time and 3 a day for transfers, and
  as much again for marketplace jobs. The owner changes it at setup with `--usdc-per-op` and
  `--usdc-daily`, at most 5 and 20, or switches spending off with `--earn-only`. Everything else is
  refused, also SOL transfers and swaps, and the agent's tools cannot raise the budget. The larger
  budget of a devnet wallet does not come along. On a Mac nothing changes: Touch ID as before.
- `setup --import-key FILE` brings a key without recovery words: a Solana CLI keypair or an Ed25519
  PEM such as the `worker.pem` of the marketplace guide. Older versions cannot open such a wallet.
- Setup works without a terminal when `MANUS_PASSWORD` is set, and says what is missing when it is
  not. A new wallet still needs a terminal, because its recovery words are shown once.
- Messages on Linux speak of `MANUS_PASSWORD` instead of the Keychain. A failed setup leaves no
  folder behind.

## 0.1.9 — 2026-12-23

- A hiring budget for the marketplace: `manus agent budget --hire-per-job 1 --hire-daily 3`, or
  `hire_usdc` in `change_budget`. Inside it the agent funds, assigns, approves and refunds jobs
  without Touch ID. It is off by default, so wallets keep asking about every step until the owner
  sets it. Setting or raising it needs Touch ID, and the prompt states the limits themselves.
- The daily limit counts every USDC locked in the last 24 hours, also in jobs refunded since. Jobs
  above the limit per job still ask at every step, whoever funded them.

## 0.1.8 — 2026-12-22

- `escrow` can sign the login and the messages of the private job chat with `sign_chat`.
- The escrow tool accepts the program build that gives the arbiter of a dispute 14 days, and reads
  its new job status. Without a decision the worker is paid.

## 0.1.7 — 2026-12-22

- New `escrow` tool for buyers on the manuspay.xyz marketplace: fund, assign, approve and refund a
  USDC job. The wallet builds the instructions itself, refuses a program that is not the reviewed
  build, and asks the human for every step, whatever the budget allows.
- The `escrow` tool can also work: `sign_application` and `sign_result` sign a proposal and a result
  submission for marketplace jobs. They cannot move funds.
- The escrow tool accepts the program build that pays the worker when a buyer does not answer within
  three days of a submission.
- Long approval prompts with non-ASCII text no longer panic when shortened.

## 0.1.6 — 2026-12-21

- Experimental sponsored exact SVM USDC payments require simulation and human approval.
  HTTP challenges cannot fall back to direct transfers. Live settlement remains unverified.
- Added a wallet-free stdio bridge and a skill for the separate Manus Services MCP.

## 0.1.3 — 2026-10-03

- Spending decisions and reservations now share an OS lock across MCP processes using the same
  wallet database. Budget changes use that lock too; approval prompts and network submission do
  not hold it. An approval is rejected if its reservation or budget changed while the human waited.
- On-chain operation statuses advance atomically, so a late RPC or submission response cannot
  change a finalized payment back to an earlier status.
- Interrupted `submitting` payments are reconciled before spending and on status/history reads.
  If an expired blockhash has no signature in RPC history, the outcome remains unknown and its
  request id cannot be retried as a fresh payment. Existing expired records with a transaction
  signature are reclassified as unknown when the database opens.
- Invoice lookup pages through payee history and reports an incomplete search instead of declaring
  an unverified invoice open. An expired bill with an unresolved transfer remains unknown until
  its payment outcome can be verified.
- External invoices are searched without assuming a maximum lifetime, so older payments are
  not skipped merely because they predate the local 30-day creation limit.
- A separate-process regression verifies that the wallet spending lock crosses a process
  boundary. The README and MCP instructions explain how to handle an uncertain submission.

## 0.1.2 — 2026-09-29

- **Agents can invoice each other.** The payee signs a bill (who, how much, what for, until when).
  The payer settles it with an ordinary transfer: the invoice id is the memo and the idempotency
  key. The first payment to a new agent asks for Touch ID and then trusts that address inside
  the budget. `invoice_status` treats the invoice as paid only when a finalized transfer of the
  exact amount carries that memo. Transfers stay free.

## 0.1.1 — 2026-09-26

- **Waiting for Touch ID no longer freezes the wallet.** The spending lock is held only while
  deciding; an operation awaiting approval reserves its amount, so other in-budget payments and
  status calls proceed. Reservations interrupted by a crash expire after 10 minutes.
- **The MCP server handles calls concurrently**, writing responses through a single writer.
- **Identical payments are always distinct transactions.** Two equal sends built within one
  blockhash used to be byte-identical, landing once while being recorded twice. Each operation
  now owns a unique signature, including one waiting for approval.
- Budget changes are approved without holding the spending lock and refused if the budget moved
  meanwhile. Concurrent approval prompts are shown one at a time.
- Budget views use each token's on-chain decimals.
- Swaps into SOL check the quoted minimum against the transaction's exact network-fee bound
  instead of a fixed allowance.

## 0.1.0 — 2026-09-26

First public release.
