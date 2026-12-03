# Settlement decisions

These are the nine decisions the challenge asks for, as implemented. The short
version is: a trusted sequencer, a shared treasury, and absolute balances. The cost
is custody and trust, not cryptography.

## 1. How lamports get committed

The wallet hands its own address to the program. It signs a System `Assign` to the
settlement program and, in the same transaction, the program's `commit` instruction.
The program moves every lamport above the empty-account rent reserve into a treasury
PDA and leaves the address with zero data and that reserve.

This keeps one address inside and outside the rollup, so the rollup does not need a
deposit address or a mapping table. Wallet software only has to sign one extra
transaction. The cost is that the wallet cannot spend the committed lamports on the
cluster while they are committed, and it cannot use that account as a fee payer.
It can still receive lamports at the address, but the design does not credit them
(see decision 3).

A deposit-account design would leave the wallet normal and spendable, but the rollup
would need a separate rollup address for every wallet and a way to map withdrawals
back. That was more machinery than this exercise needs.

## 2. What the rollup accepts

With settlement configured, every writable account in a transaction must be
committed. A transfer from or to an uncommitted account is refused with HTTP 422 and
no fee is charged. Read-only queries may still show an uncommitted cluster account,
because reading it does not create a rollup balance.

This prevents a balance that exists only in memory and has nothing behind it on the
cluster. The cost is that a new user has to commit before they can be paid in the
rollup; a first payment cannot onboard them by itself.

Without settlement configured the rollup keeps its original behaviour: any account
pulled from the configured cluster or created by a transfer can be used. The check
is deliberately tied to settlement, so the standalone demo and its smoke test still
run.

## 3. Balances or differences

Balances are absolute. `commit` records the wallet's spendable balance, the rollup
executes transfers against that number, and `exit(wallet, final_balance)` pays the
final local number back.

Lamports that arrive at the committed address on the cluster after `commit` are not
seen. The account belongs to the settlement program, so only the program could move
them, and there is no top-up or sweep instruction. They stay at the address until a
future program version adds a recovery path. This is a real limitation of the small
implementation.

Using differences instead would require the rollup to track every cluster deposit and
to reconcile them with local transfers. That is the right direction for a production
design, but it needs an indexer or a proof and is outside the trusted-sequencer
scope here.

## 4. Between whom lamports move

Lamports move between each wallet and one shared treasury PDA, not directly between
the two wallets that traded. The treasury holds all committed lamports. A transfer in
the rollup changes only the two local balances; it does not move cluster lamports.

This is what lets the receiver leave while the payer stays: the receiver's balance is
already in the shared pool, regardless of who paid it. The cost is that the program
holds custody and the treasury must stay solvent for every exit. Per-pair channels
would avoid a pool but make an early exit depend on the counterparty.

## 5. Where an early leaver's lamports come from

They come from the treasury, not from the sequencer's own funds. When a wallet that
earned exits before the wallets that paid it, the treasury already holds the lamports
that were committed by everyone. The program checks that the treasury has at least the
requested final balance before paying.

The trade-off is that the program trusts the sequencer's local number and only checks
solvency, not that this wallet contributed that amount. A malicious or buggy
sequencer could pay a wallet more than it earned and take the difference from the
pool. Proofs or per-wallet caps would prevent that; they are out of scope.

## 6. Who is allowed to settle

`initialize` stores the sequencer public key in a config PDA. `exit` requires a
signer equal to that key. A transaction signed by anyone else fails with
`UnauthorizedSequencer`, before any lamports move.

The config can only be initialized once, because the config PDA already exists after
that. The obvious cost remains: this is trust, not verification. The sequencer
decides the final balance, so a compromised sequencer can invent a number up to the
treasury balance. The program's checks stop outsiders, not a dishonest sequencer.

## 7. Who pays the cluster fees

A separate System-owned settlement fee payer pays every cluster transaction:
`initialize`, both `commit`s and both `exit`s. The committed wallet signs `commit`,
but it cannot pay because it is owned by the settlement program at that moment. The
sequencer signs `exit`, but its own account is not the payer either.

The fee payer therefore has to be funded and available, which is a liveness
dependency. A production version could let the wallet pay before the `Assign` in the
same commit transaction, or let the sequencer pay from its own balance, but that
would add another balance to reconcile. Keeping one fee payer makes the fee arithmetic
in the test exact and easy to audit.

The rollup's own transfer fee is separate from the cluster fee. It is deducted from
the payer's local balance during execution and is never paid out at exit, so it stays
in the treasury. The test checks that the treasury ends with exactly its rent plus that
fee.

## 8. How a wallet leaves

The user asks the rollup to exit an address. The sequencer looks up that address in
its in-memory state and refuses with 422 if it has no active balance. Otherwise it
sends the program's `exit(wallet, final_balance)` transaction, signed by the
sequencer, with the fee payer paying the cluster fee.

The program checks the config, the commitment PDA, the wallet identity, the wallet's
program ownership and zero data, and the treasury balance. It pays the final balance
to the same address, on top of the rent reserve that stayed there, assigns the
zero-data account back to the System program, and closes the commitment PDA to the
fee payer. Only after the cluster transaction is confirmed does the rollup remove its
local copy.

The order matters: cluster first, local second. If the cluster send fails, the local
balance remains and the user can retry. If the response is lost after confirmation,
the retry finds the commitment closed and fails, but the lamports are already back on
the wallet. No local state is trusted as a substitute for the cluster result.

## 9. If the sequencer disappears or restarts

Rollup state is in memory, so a restart loses receipts, transfers and local balances.
Committed lamports stay in the treasury, and the wallets stay program-owned with
their rent reserve. Nobody can spend the committed lamports on the cluster in the
meantime.

The guarantee is limited to custody: the funds are not lost to a random cluster
spender. There is no implemented recovery path without the sequencer, and no promise
that a restart reconstructs the correct local balances. A production design would
persist the rollup state, or add a time-locked emergency exit with a challenge window.
Neither is implemented here.
