
# Job Declarator Client

The **Job Declarator Client (JDC)** is responsible for:

* Connecting to the **Pool** and **JD Server**.
* Connecting to the **Template Provider**.
* Receiving custom block templates from the Template Provider and declaring them to the pool via the **Job Declaration Protocol**.
* Sending jobs to downstream clients.
* Forwarding shares to the pool.

## Architecture Overview

The JDC sits between **SV2 downstream clients** (e.g., SV2 mining devices or Translator Proxies) and **SV2 upstream servers** (the Pool and JD Server).

* It obtains templates from the Bitcoin node.
* It creates and broadcasts jobs to downstream clients.
* It declares and sets custom jobs to the pool side.
* It also supports solo mining mode in case no upstream is available or the upstream is fraudulent

Note: while JDC can cater for multiple downstream clients, with either one or multiple channels per client, it only opens one single extended channel with the upstream Pool server.

```
<--- Most Downstream ------------------------------------------------------------------------------------------------ Most Upstream --->

+----------------------------------------------------------------------------------------------------+   +------------------------------+
|                     Mining Farm                                                                     |  |      Remote Pool             |
|                                                                                                     |  |                              |
|  +-------------------+     +------------------+                                                     |  |    +-----------------+       |
|  | SV1 Mining Device | <-> | Translator Proxy |-------|                  |------------------------------->  | SV2 Pool Server |       |
|  +-------------------+     +------------------+       |                  |                          |  |    +-----------------+       |
|                                                       |                  |                          |  |                              |
|                                                       |                  |                          |  |                              |
|                                                 +-----------------------+|                          |  |                              |
|                                                 | Job Declarator Client |                           |  |                              |
|                                                 +-----------------------+|                          |  |    +-----------------------+ |
|                                                     |                    |--------------------------------> | Job Declarator Server | |
|   +-------------------+                             |                                               |  |    +-----------------------+ |
|   | SV2 Mining Device |-----------------------------|                                               |  |                              |
|   +-------------------+                                                                             |  |                              |
|                                                                                                     |  |                              |
|                                                                                                     |  |                              |
|                                                                                                     |  |                              |
+----------------------------------------------------------------------------------------------------+   +------------------------------+

It can receive templates from two potential sources:
- Sv2 Template Provider: a separate Sv2 application running either locally or on a different machine, for which a (optionally encrypted) TCP connection will be established
- Bitcoin Core v30.2+: an officially released Bitcoin Core node running locally, on the same machine, for which a UNIX socket connection will be established

```

## Requirements

In order to build this, crate you need `capnproto` on your system.

For example, on Ubuntu/Debian:
```
apt-get install capnproto libcapnp-dev
```

Or macOS:
```
brew install capnproto
```

## Setup

### Configuration File

The configuration file contains the following information:

1. The downstream socket information, which includes the listening IP address (`downstream_address`) and port (`downstream_port`).
2. The maximum and minimum protocol versions (`max_supported_version` and `min_supported_version`). Optional: 2, the only version there is.
3. The keys JDC presents to downstreams in the Noise handshake, see [Server keys](#server-keys).
4. The `template_provider_type` section, which determines how the pool obtains block templates. There are two options:
   - `[template_provider_type.Sv2Tp]` - Connects to an SV2 Template Provider, with the following parameters:
     - `address` - The Template Provider's network address
     - `public_key` - The TP's authority public key, which its certificate must verify against
   - `[template_provider_type.BitcoinCoreIpc]` - Connects directly to Bitcoin Core via IPC. The node's major version (30, 31 or 32) is worked out at every connection, and a newer version is refused. A `version` parameter left over from an earlier configuration is ignored. On Bitcoin Core 32, the version is read with the `getnetworkinfo` RPC over IPC, made with an empty user name: a node started with `-rpcwhitelist` has to allow it (`-rpcwhitelist=:getnetworkinfo`), or the connection is refused. It takes the following parameters:
     - `network` - Bitcoin network (mainnet, testnet4, signet, regtest) for determining socket path
     - `data_dir` - (Optional) Custom Bitcoin data directory. Uses OS default if not set. The directory holding `node.sock` must be owned by the Bitcoin Core user and not writable by others; run this app as that user (see [Socket Trust](../../bitcoin-core-sv2/README.md#socket-trust))
     - `fee_threshold` - (Optional) Minimum fee threshold to trigger new templates, in satoshis. Defaults to 100
     - `min_interval` - (Optional) Minimum interval between template updates in seconds. Defaults to 5

`public_key` is the authority key your TP prints at startup, for example:

```
# 2024-02-13T14:59:24Z Template Provider authority key: EguTM8URcZDQVeEBsM4B5vg9weqEUnufA8pm85fG4bZd
```

Make sure the machine running the JDC has its clock synced with an NTP server. Certificate validation is time-sensitive, and even a small drift of a few seconds can trigger an `InvalidCertificate` error.

### Upstreams

The `[[upstreams]]` array lists the Pool + JDS pairs JDC connects to, tried in the order they appear
in the file. Each entry requires a `user_identity`: the account name JDC presents to that upstream.
JDC sends it unchanged as `OpenExtendedMiningChannel.user_identity` to the Pool and as
`AllocateMiningJobToken.user_identifier` to the JDS, so it can only hold printable ASCII characters.

```toml
[[upstreams]]
authority_pubkey = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
pool_address = "0.0.0.0"
pool_port = 3333
jds_address = "0.0.0.0"
jds_port = 3334
user_identity = "your_primary_username_here"
```

`user_identity` belongs to the upstream rather than to JDC as a whole because each upstream is a
separate operator: the account you hold at your primary pool is not the account you hold at your
backup. It is mandatory, and JDC exits with an error if any entry omits it. Solo mining mode has no
upstreams (`upstreams = []`) and therefore no `user_identity`.

When the Pool or JDS in use stops being usable, JDC falls back: it goes through the configured
upstreams in order, the first being the primary, and mines solo while none of them connects. A token
answer from the JDS whose coinbase outputs JDC can't use is one such case: the outputs don't
deserialize, there are none, one carries a value (the JDS hands every output out at 0 sats, and JDC
puts the template's reward in the first), they need more room or sigops than
`CoinbaseOutputConstraints` can reserve, or they're too big for a job's coinbase to fit the messages
that carry it. An answer to a token request JDC never sent, or a second answer to one already
answered, is ignored instead.

No upstream is excluded for good. An upstream fails when the three connection attempts JDC makes on
it fail, when it does not answer a probe, or when it drops less than 10 minutes after it connected.
It then backs off before it is tried again: 10 seconds, doubled on each consecutive failure up to 10
minutes, at most 1 minute while JDC mines solo, each backoff varied by up to 20 %. Staying connected
for 10 minutes clears the count. While mining solo, or connected to an upstream other than the
first, JDC probes the upstreams ranked above the current one as their backoffs run out: it connects
to the Pool and the JDS and completes `SetupConnection` with both, leaving the current connections
alone, and switches to the first upstream that answers through a fallback, which disconnects the
downstreams like any other.

Answers to declarations and custom jobs follow the same split. A `SetCustomMiningJob.Error` with any
code but `stale-chain-tip`, a `DeclareMiningJob.Error` with any code but `stale-chain-tip` or
`missing-txs`, or a Pool answer naming another channel than the custom job it answers, makes JDC
fall back. An answer to a declaration or custom job JDC never sent, a second answer to one, or an
answer for a job JDC released when the chain tip moved past its template, is ignored.

A `DeclareMiningJob.Error` with `missing-txs` is most often the work of RBF: while the JDS validates
a declaration, a transaction of the template is replaced in the mempool of the JDS's node, which
then no longer holds it. The JDS asks JDC for the transactions it lacks, and refuses the declaration
if its node keeps losing some between one request and the next. The template was valid when JDC
declared it, so JDC drops that declaration, keeps its Pool and JDS, and declares its next template
as usual. Shares found on the refused template don't reach the Pool.

JDC still leaves a JDS that keeps refusing: ten declarations in a row refused with
`stale-chain-tip` or `missing-txs`, with none accepted in between, make it fall back.

JDC tells the Pool every change of its downstream channels: whenever one opens, closes, or changes
its nominal hashrate or `max_target`, it sends an `UpdateChannel` with their total nominal hashrate
and, as `max_target`, the hardest target vardiff wants for any of them, unless both are what it
last asked the Pool for. While their total hashrate is 0, as with no channel open, the `max_target`
gets no easier than the target the Pool's channel has, nor than the last one sent, since the Pool
may assign it and the next miner would start there.

A miner works at the easier of its vardiff target and the Pool's target for JDC's channel, so it
does not discard shares the Pool would credit, even while the Pool has not applied an update yet or
ignores it. The one limit is the miner's own `max_target`: JDC never assigns an easier target than
that.

JDC holds the Pool to the Stratum V2 rules on targets, as tProxy does:
- The target assigned when the channel opens must not exceed the requested `max_target`.
- A `SetTarget` must not exceed the `max_target` of the latest `UpdateChannel` the Pool accepted, or
  of the open request. The Pool gets 30 seconds to process each `UpdateChannel`: until then, a
  `SetTarget` within the previous value is still accepted. A change the Pool rejects with
  `UpdateChannel.Error` leaves the previous value in force. JDC asks for the rejected `max_target`
  again at the next change of its downstream channels, or within a minute.

A Pool that breaks either rule makes JDC fall back.

The specification recommends not changing `max_target` again within those 30 seconds. JDC sends
every change right away instead, and accepts a `SetTarget` within any value the Pool may still be
bound by, as [tProxy's README](../translator/README.md) explains in more detail.

### Running Without Mining

JDC runs until it is told to stop. Besides that, only an error in its configuration ends it: one
that cannot be loaded, server keys that fail their check at startup, a Bitcoin Core data directory
that cannot be worked out, or a monitoring address that cannot be bound.

- `upstreams` and `coinbase_reward_script` may be left out. JDC is not configured while it has no
  `coinbase_reward_script`, or while it has no upstream and `mode` is not `SOLOMINING`. It then runs
  without mining: its downstream port stays closed and it connects to nothing, neither an upstream
  nor the Template Provider. An empty `coinbase_reward_script` counts as left out.
- Only what JDC cannot know by itself is required, in the TOML file or as `JDC__*` environment
  variables: `listening_address`, its keys, and the Template Provider. The other settings take their
  defaults when they are left out: protocol version 2, no `jdc_signature`,
  `shares_per_minute = 6.0`, `share_batch_size = 10`, and in
  `[template_provider_type.BitcoinCoreIpc]` `fee_threshold = 100` and `min_interval = 5`.
- While the Template Provider cannot be reached, at startup or after it was lost, JDC runs without
  mining: its downstream port is closed, so that miners can go elsewhere, and it is connected to no
  upstream. It tries the Template Provider again no sooner than 10 seconds after the last attempt
  started. Once the Template Provider is back JDC mines again, on the upstream it had: losing the
  Template Provider does not count against it.
- Any other error JDC cannot go on from, such as a custom job that cannot be built, ends mining the
  way a fallback does. Every downstream is disconnected, the upstream JDC was connected to is
  treated as one that dropped, and JDC starts mining again, on an upstream or solo. It does so no
  sooner than 10 seconds after the attempt that ended on the error started. A downstream port that
  cannot be opened ends mining in the same way, but does not count against the upstream.
- The monitoring API, when an address is configured for it, answers the whole time. While JDC is
  not mining it reports no channels and no clients, and `/api/v1/state` says why.

### Miner Telemetry

JDC can enrich the monitoring API with telemetry from SV2 ASIC miners that connect directly to JDC.
This lets the UI show each miner's management IP, firmware, hashrate, power, temperature, uptime,
and mining status.

Set `[miner_telemetry].cidrs` to the LAN subnet that contains the miners' web/API addresses. For
example, if a Bitaxe web UI is available at `192.168.1.63`, use:

```toml
monitoring_address = "0.0.0.0:9091"
monitoring_cache_refresh_secs = 15

# LAN subnet containing ASIC miner web/API addresses (for example, 192.168.1.0/24).
[miner_telemetry]
cidrs = ["192.168.1.0/24"]
```

Use the miner's LAN subnet, not the Docker subnet and not JDC's own IP. JDC scans that subnet and
assigns telemetry to a connected SV2 miner when the username configured in the miner's pool settings
matches the user identity on the miner's SV2 channel and the miner's pool port matches JDC's
listening port.

If SV1 miners connect to Translator Proxy and Translator Proxy connects to JDC, configure miner
telemetry on Translator Proxy instead. JDC identifies Translator Proxy as a proxy client, not as the
ASICs behind it.

Keep pool usernames/worker names unique for connected miners. If two connected miners use the same
name, telemetry is not assigned to either of them and the monitoring API reports
`duplicate_worker_name`.

### Protocol Extensions

JDC negotiates protocol extensions on both of its sides, with a pair of settings for each:

- `supported_extensions` and `required_extensions` are for the Pool. JDC asks the Pool for the
  required ones, and moves to the next upstream when the Pool doesn't support them all. When the
  Pool requires extensions itself, JDC agrees to the ones in `supported_extensions` and moves on
  otherwise.
- `supported_downstream_extensions` and `required_downstream_extensions` are for downstreams. JDC
  grants a downstream the supported ones it asks for, and refuses and disconnects a downstream
  that leaves out a required one.

All four are empty by default.

### Server keys

A downstream verifies the JDC by the authority public key it pins (`authority_pubkey` in its
upstream config). The JDC proves it holds that identity with a certificate over its static key,
issued where the authority secret key is kept: the JDC host never sees that key. It gets the
certificate in one of two ways:

- `static_private_key` and `certificate` in its configuration, loaded once at startup.
- `active_static_key` pointing at a TOML file holding the same fields. The file is read before
  every handshake, so replacing it (or the symlink it is) rotates the static key without a restart
  and without disturbing open connections.

An optional `authority_public_key` makes the JDC check the certificate against it at startup and
before every handshake, so a wrong file fails with a reason. For the file, an
`authority_public_key` inside the file is checked as well.

Precedence. Each of these fields can come from the TOML file or from the environment
(`JDC__STATIC_PRIVATE_KEY`, `JDC__CERTIFICATE`, `JDC__ACTIVE_STATIC_KEY`,
`JDC__AUTHORITY_PUBLIC_KEY`), and the environment overrides the TOML field by field, as for
every other setting. On the merged result:

1. `static_private_key` and `certificate` set: they are used, and `active_static_key` is ignored.
2. Otherwise `active_static_key` set: the file is used.
3. Neither: the JDC refuses to start.

So an inline pair in the TOML still wins over `JDC__ACTIVE_STATIC_KEY` from the environment:
the environment overrides fields, not the choice between inline and file. To use the file, leave the
inline pair unset in both places. Half an inline pair, and `authority_secret_key` or
`cert_validity_sec` anywhere, are refused with a reason.

The example configs ship a throwaway static key with a certificate from the development authority
`9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72`, whose secret key is public, so they start out of the
box and prove nothing to anyone else. Issue your own on the machine that holds your authority
secret key with the `sv2-certificate` binary from `stratum-apps`:

```bash
# once: an authority keypair; publish the public key, keep the secret key off every server
cargo run -p stratum-apps --features cli --bin sv2-certificate -- keygen
# per rotation: a fresh static key and a certificate over it, as the file `active_static_key`
# points at and/or as `JDC__*` environment variables. The authority secret key is read from
# SV2_AUTHORITY_SECRET_KEY; typed at a silent prompt it stays out of the shell history and of
# `ps` output
read -rs SV2_AUTHORITY_SECRET_KEY && export SV2_AUTHORITY_SECRET_KEY
cargo run -p stratum-apps --features cli --bin sv2-certificate -- issue-certificate --valid-for 93600 \
    --toml key_2.toml --env key_2.env --env-prefix JDC
cargo run -p stratum-apps --features cli --bin sv2-certificate -- inspect-certificate <CERTIFICATE>
```

Make a certificate valid from before the moment it goes live and until after the next rotation,
so a late rotation never breaks handshakes.

### Environment Variables

Every configuration value can also be supplied through the environment. Variables are prefixed
with `JDC` and joined with a **double underscore** (`__`) between nested keys — a single
underscore is just part of a field name (`JDC__LISTENING_ADDRESS` sets `listening_address`).

Environment variables take precedence over the TOML file, and the file itself is optional: JDC
can be configured entirely from the environment. If a mandatory parameter is supplied by neither
source, JDC exits with an error.

```bash
JDC__LISTENING_ADDRESS=0.0.0.0:34265
# Server keys (see above); `sv2-certificate issue-certificate --env <file> --env-prefix JDC` writes these three:
JDC__STATIC_PRIVATE_KEY=...
JDC__CERTIFICATE=...
JDC__AUTHORITY_PUBLIC_KEY=...
# Tagged enums (template_provider_type) take the variant as a path segment,
# matched case-insensitively. If the file selects a different variant, the
# environment's variant replaces it; set only one variant in the environment:
JDC__TEMPLATE_PROVIDER_TYPE__BITCOINCOREIPC__NETWORK=mainnet
# List fields (supported_extensions, required_extensions and their downstream counterparts) are
# comma-separated.
# A lone value is read as a 1-element list:
JDC__SUPPORTED_EXTENSIONS=2,3
# Nested list fields work the same way (see Miner Telemetry above):
JDC__MINER_TELEMETRY__CIDRS=192.168.1.0/24
```

#### Upstreams via the environment

The `[[upstreams]]` array cannot be addressed with `__` paths alone, so it uses a dedicated
form: `JDC__UPSTREAM_<NAME>__<FIELD>`. `<NAME>` groups one upstream's fields together. If any
such variable is set, the resulting list **fully replaces** the `upstreams` array from the file.

```bash
JDC__UPSTREAM_01__AUTHORITY_PUBKEY=9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72
JDC__UPSTREAM_01__POOL_ADDRESS=127.0.0.1
JDC__UPSTREAM_01__POOL_PORT=34254
JDC__UPSTREAM_01__JDS_ADDRESS=127.0.0.1
JDC__UPSTREAM_01__JDS_PORT=34264
JDC__UPSTREAM_01__USER_IDENTITY=your_username_here
```

Upstreams are prioritized in **alphabetical order** of `<NAME>`. Watch out for these footguns:

* Ordering is lexicographic, not numeric: `10` sorts before `2`. Zero-pad numbered upstreams
  (`01`, `02`, …, `10`) to keep the intended order.
* Names sort alphabetically, not by meaning: `BACKUP` sorts before `PRIMARY`.
* Only a **double** underscore separates the name from the field; single underscores belong to
  the name or field itself (`JDC__UPSTREAM_POOL_A__POOL_PORT` is upstream `POOL_A`'s
  `pool_port`).

See `docker/docker_env.example` for a complete working set of variables.

### Run

Example configuration files are available under `miner-apps/jd-client/config-examples/<network>/`.
Common choices include:

1. `jdc-config-hosted-infra-example.toml` - Connects to a community hosted infra (Pool + JDS + Sv2 TP)
2. `jdc-config-local-infra-example.toml` - Connects to a local infra (Pool + JDS + Sv2 TP)
3. `jdc-config-bitcoin-core-ipc-hosted-infra-example.toml` - Connects to a local Bitcoin Core via IPC, and a community hosted infra (Pool + JDS)
4. `jdc-config-bitcoin-core-ipc-local-infra-example.toml` - Connects to a local Bitcoin Core via IPC, and a local infra (Pool + JDS)
5. `jdc-config-solo-mining-example.toml` - Runs JDC in solo mining mode

Run JDC (example using hosted infra):
```bash
cd miner-apps/jd-client
cargo run -- -c config-examples/mainnet/jdc-config-bitcoin-core-ipc-hosted-infra-example.toml
```

## Architecture Details

### **Component Overview**

1. **Channel Manager**: Orchestrates message routing among sub-systems in JDC
2. **Task Manager**: Manages async task lifecycle and coordination
3. **Status System**: Provides real-time monitoring and health reporting

## Internal Architecture

JDC is built from several modules that divide responsibility for handling different roles and protocols:

### **Modules**

1. **Upstream**

   * Connects to the **pool**.
   * Handles messages coming from the Pool  (the ones defined in the Common Protocol are directly handled, others are forwarded to the Channel Manager).

2. **Downstream**

   * Accepts connections from Sv2 Mining Devices or Translator Proxies.
   * Includes a **ChannelState**, which provisions new channels when `OpenStandard/ExtendedChannel` messages arrive from the downstreams.

3. **Template Receiver**

   * Connects to the **Template Provider**.
   * Handles messages received by the TP (the ones defined in the Common Protocol are directly handled, while the others are forwarded to the Channel Manager).

4. **Job Declarator**

   * Connects to the **Job Declarator Server (JDS)**.
   * Handles messages received by the JDS (the ones defined in the Common Protocol are directly handled, while the others are forwarded to the Channel Manager).

5. **Channel Manager (Orchestrator)**

   * Central coordination point.
   * Responsibilities:

     * Handles **non-common messages** forwarded from all modules.
     * Maintains **upstream channel state**.
     * Maintains most of the **Job Declarator state**.
     * Orchestrates job lifecycle and state synchronization across upstream and downstream roles.
