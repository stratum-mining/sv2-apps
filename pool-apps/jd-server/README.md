## Job Declarator

This is the main orchestrator of the Job Declaration process.

It leverages a `impl JobValidationEngine` and a `TokenManager` to make sure that declared Custom Jobs are managed correctly.

Once a client's connection is set up, it only carries Job Declaration messages. A client that sends a message of another protocol, a Job Declaration message only a server sends, or a message of no known type, is disconnected. A message with an extension type the JDS does not know is discarded instead. Extension negotiation messages are ignored.

## Job Validation Engine

The goal of the `JobValidationEngine` trait is to allow for Custom Job validation and solution propagation to be done over a modular interface that is agnostic to:
- Bitcoin node implementation
- Communication method with Bitcoin node implementation

The initial implementation is based on Bitcoin Core over IPC, but other approaches should be doable by implementing the `JobValidationEngine` trait.

That implementation trusts whatever process serves Bitcoin Core's `node.sock`, including its block validation results. See [Socket Trust](../../bitcoin-core-sv2/README.md#socket-trust) for the deployment requirement this puts on the socket directory.

Please note that token management is not covered here.
More specifically, it is the `JobDeclarator` responsability to leverage a `TokenManager` to manage the tokens to be
added to:
- `AllocateMiningJobToken.Success.mining_job_token`
- `DeclareMiningJob.Success.new_mining_job_token`

Similarly, validation of:
- `DeclareMiningJob.mining_job_token` against `AllocateMiningJobToken.Success.mining_job_token`
- `SetCustomMiningJob.mining_job_token` against `DeclareMiningJob.Success.new_mining_job_token`

are also `JobDeclarator` responsability via `TokenManager`.

### Custom Job Rules

`BitcoinCoreIPCEngine` accepts a `SetCustomMiningJob` only when it matches the `DeclareMiningJob` its token came from. On top of that:
- Its `coinbase_prefix` has to begin with a whole push, the block height one, and be all the declared scriptSig has before the extranonce, and the full extranonce of the channel the job is set on has to be the size the declared coinbase leaves room for. Anything else is answered with `invalid-coinbase-prefix`.
- Its `ntime_start` has to be a time the block it builds on may carry, or it is answered with `invalid-ntime-start`: above the median-time-past of the chain it builds on, and no more than two hours ahead of the JDS's clock. The median-time-past comes from Bitcoin Core's `getblockheader` RPC, which is only reachable over IPC from v32 on, so with Bitcoin Core v30.x and v31.x the lower bound is not enforced. A v32.x node that does not answer that RPC, as with an `-rpcwhitelist` that does not allow `getblockheader` to the empty user name the JDS asks with, shuts the JDS down like any other failed request to Bitcoin Core. The timewarp rule Bitcoin Core applies to the first block of a difficulty period is not enforced either.

A `DeclareMiningJob` is accepted only if its coinbase allocates sats, and only to the pool payout script, the first output of `AllocateMiningJobToken.Success.coinbase_tx_outputs`. This is stricter than the Job Declaration Protocol, which lets a client share the reward with other scripts: with every allocated sat going to the pool, the Pool has no shared reward to account for. Outputs without value, the order of the outputs and more than one output paying the pool are all accepted. A coinbase that allocates less than its template earns is accepted, and only pays the pool less. Anything else is answered with `invalid-coinbase-tx`.

## Token Management

`TokenManager` tracks two token states during the Job Declaration flow:
- Allocated tokens: provided to JDC via `AllocateMiningJobToken.Success.mining_job_token`
- Active tokens: provided to JDC via `DeclareMiningJob.Success.new_mining_job_token`

Token values for both allocated and active tokens are 64 random bits. A token is all a client presents to use it, so no client can work out a token that was handed to another, and a token value should be treated like a secret for as long as the token lasts. The JDS, the JDC and the Pool all log token values in full, since a token is the one value that follows a declaration through the three logs, so those logs are for trusted operators only.

Allocated tokens are created when a JDC requests a mining job token. The token is stored together with the downstream ID that requested it, so a later `DeclareMiningJob.mining_job_token` is valid only when it is well formed, still allocated, and owned by the same downstream.

An allocated token backs one declaration. While a `DeclareMiningJob` waits for transactions, another `DeclareMiningJob` with its token, or with its `request_id` and any token, is refused with `invalid-mining-job-token`, and the one waiting stays as it is with its token. A declaration whose token is gone by the time its `ProvideMissingTransactions.Success` arrives is refused the same way, without being validated again.

The `JobDeclarator` keeps a declaration while it waits for transactions. A downstream has at most 4 declarations waiting: a client that leaves one more waiting is disconnected, which drops the ones it had waiting along with its tokens. A waiting declaration is kept whole, so, unlike a token, it is not something a client is left to pile up. A declaration counts as waiting until the JDS handles the client's `ProvideMissingTransactions.Success`, and the JDS handles the messages of all its clients one at a time: when it lags, whatever the reason, a client that keeps declaring can reach 5 without having left any unanswered. The `JobValidationEngine` keeps only the declarations it accepted, each under the allocated token it was made with, so two declarations never share state because their `request_id`s are equal. An accepted declaration is kept as long as its active token lasts, and goes with it. The exception is each downstream's most recent accepted declaration, which stays, with its transactions, until a newer one replaces it or the downstream disconnects: a `PushSolution` is rebuilt from it.

When `DeclareMiningJob` is successfully validated, the allocated token is removed from the allocated-token set and a new active token is created. The allocated token value is retained only as an internal lookup key: when `SetCustomMiningJob` later presents the active token, the `JobDeclarator` maps it back to the original allocated token value so the `JobValidationEngine` can find the stored declaration.

Active tokens are single-use. During `SetCustomMiningJob` handling, the `JobDeclarator` spends the active token before passing the original allocated token value to the `JobValidationEngine`: checking it and removing it are one step, so the same token never reaches the `JobValidationEngine` twice. The token stays spent when the `JobValidationEngine` refuses the job, and the client has to declare the job again to get another.

Each token is also bound to the identity it was allocated under, taken from `AllocateMiningJobToken.user_identifier`, and the active token inherits it on activation. When the Pool validates a `SetCustomMiningJob` through the `JobDeclarator`, it passes the `user_identity` of the channel the job is set on, and the job is rejected unless that identity matches the one bound to the token.

A JDC may allocate tokens under different identities, e.g. one per Mining channel it opens with the Pool. The content of the identity is not constrained, so an empty string is bound and compared like any other value.

Malformed, unknown, expired, wrong-owner, identity-mismatched, or already consumed tokens are rejected with `invalid-mining-job-token`.

A downstream holds at most 16 allocated tokens and 16 active ones. The Job Declaration Protocol has no message that refuses an `AllocateMiningJobToken`, so a client is always answered: a token past that number takes the place of one the downstream holds of its kind, which is then refused with `invalid-mining-job-token` like any unknown token, and each replacement is logged. An active token takes the place of the oldest active one, and the job accepted with that one goes with it. An allocated token takes the place of the oldest allocated one that backs no declaration waiting for transactions, or of the oldest of all when every one of them does, and that declaration is then refused the same way when its transactions arrive. A client that keeps no more than 16 tokens of a kind at a time never has one replaced. One that keeps more has a `DeclareMiningJob` or a `SetCustomMiningJob` refused, and the Job Declaration Protocol says a refused `DeclareMiningJob` should make a client fall back, which SRI's JDC does for this error code.

Allocated and active tokens are periodically removed by a janitor task after their configured timeouts. An active token stops being accepted as soon as its timeout has passed, whether or not the janitor has removed it yet. When a client disconnects, the `JobDeclarator` tears it down from the loop that handles the messages of all its clients: its allocated and active tokens, its waiting declarations and what the `JobValidationEngine` keeps for it are removed together, once the message being handled at that moment is done. A client is therefore never torn down in the middle of one of its own declarations, and the messages it still had queued are dropped without being handled.
