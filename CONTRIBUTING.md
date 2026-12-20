<!-- omit in toc -->
# Contributing to SV2 Applications

First off, thanks for taking the time to contribute! ❤️

All types of contributions are encouraged and valued. See the [Table of Contents](#table-of-contents) for different ways to help and details about how this project handles them. Please make sure to read the relevant section before making your contribution. It will make it a lot easier for us maintainers and smooth out the experience for all involved. The community looks forward to your contributions. 🎉

> And if you like the project, but just don't have time to contribute, that's fine. There are other easy ways to support the project and show your appreciation, which we would also be very happy about:
> - Star the project
> - Tweet about it
> - Refer this project in your project's readme
> - Mention the project at local meetups and tell your friends/colleagues

<!-- omit in toc -->
## Table of Contents

- [I Have a Question](#i-have-a-question)
- [What Should I Know Before I Get Started](#what-should-i-know-before-i-get-started)
  - [Important Resources About SV2 Applications](#important-resources-about-sv2-applications)
  - [Project Communications](#project-communications)
- [I Want To Contribute](#i-want-to-contribute)
  - [Project Structure](#project-structure)
  - [Contribution workflow](#contribution-workflow)
  - [Companion PRs for stratum changes](#companion-prs-for-stratum-changes)
  - [Monitoring API Schema](#monitoring-api-schema)
  - [Logging](#logging)
  - [Your First Code Contribution](#your-first-code-contribution)
  

## I Have a Question

> If you want to ask a question, we assume that you have read the documentation available at [stratumprotocol.org/docs](https://stratumprotocol.org).

Best way to ask a question is to hop onto our community [Discord](https://discord.com/invite/fsEW23wFYs). Two most suitable places to post a question are:
- #newbies-qs and
- #dev, for technical questions, suitable for developers building on top of SRI, or contributing to it.

If you then still feel the need to ask a question and need clarification, we recommend the following:

- Open an [Issue](https://github.com/stratum-mining/sv2-apps/issues/new).
- Provide as much context as you can about what you're running into.
  
We will then take care of the issue as soon as possible.

## What Should I Know Before I Get Started

### Important Resources About SV2 Applications

In order to have a better overview about what SV2 Applications covers, have a look at the following resources before getting started with contributions.

  - Stratum V2 Protocol [Specifications](https://github.com/stratum-mining/sv2-spec). 
    - Studying SV2 specs can take some time and requires effort, but it's the best way to properly understand what SV2 is about and how it's composed.
  - SRI [Getting-started](https://stratumprotocol.org/getting-started/) guide.
    - This can be explored in the meantime of SV2 protocol study, so that it can help getting a general overview about SV2. Moreover, it's the best way to really understand how the broader SRI project is built on.
  - Main [SRI Repository](https://github.com/stratum-mining/stratum).
    - This is the core Stratum V2 Reference Implementation containing the protocol libraries and primitives that these applications depend on.
  - Stratum V2 [Master Degree Thesis](https://github.com/GitGab19/Stratum-V2-Master-Degree-Thesis) (by [@gitgab19](https://github.com/GitGab19/)).
    - This resource can be useful to get some knowledge about Bitcoin mining, pooled mining protocols history, and Stratum V2.  
  - Stratum V2 Explained - [Videos Playlist](https://www.youtube.com/playlist?list=PLZXAi8dsUIn0GmElOcmqUtgA5psfFIZoO) (by [@plebhash](https://github.com/plebhash)). 
    - This is a series of videos explaining Stratum V2 in depth, which cover the aforementioned topics.

### Project Communications

Most project communications happen in our [Discord](https://discord.gg/fsEW23wFYs) server. Communications related to general development typically happen under [dev](https://discord.com/channels/950687892169195530/958814900770205739) channel.

Discussion about specific codebase work happens in GitHub [issues](https://github.com/stratum-mining/sv2-apps/issues/) and on [pull requests](https://github.com/stratum-mining/sv2-apps/pulls/). For protocol-level discussions, see the main [SRI repository](https://github.com/stratum-mining/stratum).

Our dev calls are scheduled every Tuesday at 16:00 UTC. You can see them in the sidebar under Events on Discord and subscribe to them to be notified.

## I Want To Contribute
> When contributing to this project, you must agree that you have authored 100% of the content, that you have the necessary rights to the content and that the content you contribute may be provided under the project license.

### Project Structure
This repository is part of the broader SRI ecosystem. You can contribute to different aspects of Stratum V2:
  - [SV2 Applications](https://github.com/stratum-mining/sv2-apps) (this repository)
    - This repo contains production-ready pool and miner applications built on top of SRI. All crates belong to a single Cargo workspace rooted at the repository root:
      - `pool-apps/` - Pool server and Job Declarator Server for pool operators
      - `miner-apps/` - Job Declarator Client, Translator Proxy, and test utilities for miners
      - `stratum-apps/` - Shared application-level library used by the roles
      - `bitcoin-core-sv2/` - Bitcoin Core IPC bindings
      - `integration-tests/` - End-to-end testing suite
  - [Stratum V2 Reference Implementation](https://github.com/stratum-mining/stratum)
    - This repo contains the core SV2 protocol implementation, libraries, and primitives written in Rust.
  - [Stratum V2 Specifications](https://github.com/stratum-mining/sv2-specs)
    - This repo contains the entire SV2 protocol specifications.
  - [SRI website - stratumprotocol.org](https://github.com/stratum-mining/stratumprotocol.org)
    - This repo manages our website, containing docs, specs, and getting-started guides.

### Contribution workflow

The SRI project follows an open contributor model, where anyone is welcome to contribute through reviews, documentation, testing, and patches. Follow these steps to contribute:

1. **Fork the Repository**

2. **Create a Branch**

3. **Make Your Changes**

    These guidelines should be kept in mind:
    - When touching Rust code, make sure the changes have corresponding Rustdocs. Be concise and avoid unnecessary verbosity.
    - When adding or modifying features, check whether some corresponding documentation on .md files needs to be updated accordingly.
    - Make sure to run `./scripts/build-all.sh` (builds and formats the workspace) and `./scripts/clippy-fmt-and-test.sh` (runs clippy, tests and formatting on every crate) on your changes. Individual crates can be checked from the repository root with `cargo test -p <crate>` or `cargo clippy -p <crate>`. Prefer `-p` over `--workspace` for clippy and tests: `--workspace` unifies `stratum-apps` features across every crate, so a missing feature in one app would only show up once that app is built alone.

4. **Commit Your Changes**

    These guidelines should be kept in mind:
    - Progressive commit history, with clear separation of concerns.
    - Avoid individual commits that address specific review findings, which breaks commit history cohesion. Always fold review findings into the original commit.
    - Commit messages should provide a clear and concise explanation of the solution's rationale.
    - If the specific commit closes some specific github issue, include the issue URL in the commit message.
    - If possible, sign your commits with your GPG key.
    - Writing style: [chris.beams.io/posts/git-commit](https://chris.beams.io/posts/git-commit/)
    - Structure: [conventionalcommits.org](https://www.conventionalcommits.org/)

5. **Submit a Pull Request**

    Once you're satisfied with your changes, submit a pull request to this repository. Provide a clear and concise description of the changes you've made. If your pull request addresses an existing issue, reference the issue number in the description. Every PR must be opened against the `main` branch. The one exception is the backport of a fix to a release branch, which follows the fix once it is merged on `main` (see [RELEASE.md](RELEASE.md)).

6. **Review and Iterate**

7. **Merge and Close**

    Once your pull request has been approved and all discussions have been resolved, a project maintainer will merge your changes into the `main` branch. Your contribution will then be officially part of the project. The pull request will be closed, marking the completion of your contribution.

### Companion PRs for stratum changes

This repository builds against the `main` branch of [`stratum`](https://github.com/stratum-mining/stratum), through the `stratum-core` crate. A `stratum` PR that breaks an API used here needs a companion PR on this repository that adapts the applications, and the two are reviewed and merged together (see [Changes that break sv2-apps](https://github.com/stratum-mining/stratum/blob/main/CONTRIBUTING.md#changes-that-break-sv2-apps) on the `stratum` contributing guide).

Until the `stratum` PR is merged, `stratum` `main` does not have the change the companion PR depends on, so the companion PR needs a temporary commit on top that builds `stratum-core` from the branch of the `stratum` PR:

1. Append the following to the root `Cargo.toml`, as the last thing in the file, with the fork and the branch of the `stratum` PR:

    ```toml
    # Override dependencies with local paths
    # Temporary: builds against the companion stratum PR's branch until it lands upstream.
    [patch."https://github.com/stratum-mining/stratum"]
    stratum-core = { git = "https://github.com/<user>/stratum", branch = "<branch>" }
    ```

    Keep the first comment line as it is and leave no empty line inside the block: the Integration Tests workflow on `stratum` removes everything from that line down to the next empty line before adding a patch of its own. Leave the `stratum-core` entries in `stratum-apps/Cargo.toml` and `bitcoin-core-sv2/Cargo.toml` untouched, since that patch only applies while they point at `stratum-mining/stratum`. The branch has to be on a fork: cargo refuses a patch that points back at `stratum-mining/stratum`.
2. Run `cargo update -p stratum-core`, and commit `Cargo.toml` and `Cargo.lock` on their own, with a message that says the commit is temporary, e.g. `TEMP: point stratum-core to companion PR branch <branch>`.
3. `Cargo.lock` pins one commit of that branch and CI builds with `--locked`, so repeat step 2 and amend the temporary commit every time the `stratum` branch changes.

`semver-check` fails for as long as the temporary commit is in place, whenever the companion PR uses something that only the `stratum` branch has. It builds each crate outside the workspace, where the `[patch]` above does not apply, so it compiles against `stratum` `main`. It gets its first real run once the temporary commit is dropped.

The two PRs point at each other from their descriptions. On the companion PR here, add:

```
companion https://github.com/stratum-mining/stratum/pull/<number>
```

and on the `stratum` PR, written exactly like this, since the Integration Tests workflow over there searches the description for it:

```
companion https://github.com/stratum-mining/sv2-apps/pull/<number>
```

Integration Tests has to pass on both PRs before either of them is merged. A push here does not re-run it on the `stratum` PR, so a run over there that started before the last push here does not count. The `stratum` PR is merged first. Then drop the temporary commit, run `cargo update -p stratum-core` so that `Cargo.lock` points at `stratum` `main` again, and commit the result, e.g. as `chore(deps): update stratum-core to <short sha>`. The companion PR is merged right after.

### Monitoring API Schema

The `monitoring` module of `stratum-apps` exposes an HTTP API documented with OpenAPI. This schema is:

1. **Auto-generated**: The `openapi.json` file is generated from code at compile time, not manually written
2. **CI-validated**: Every PR that changes monitoring code must update `openapi.json`
3. **Synced to consumer**: Changes trigger an issue in the sv2-ui repository

#### Updating the Schema

If you modify the monitoring HTTP server (endpoints, response types, etc.), you must regenerate the schema:

```bash
cargo run -p stratum-apps --bin generate-openapi --features monitoring > stratum-apps/src/monitoring/openapi.json
```

Then commit the updated file along with your code changes.

#### Why This Matters

The `sv2-ui` project consumes this schema to generate TypeScript types and API clients. Keeping it in sync ensures the frontend stays compatible with the backend.

#### API Stability

The monitoring API is not stable yet. A PR may change or remove an existing endpoint, field or response structure when that is the better design. It does not have to add next to what already exists.

A PR that changes something an existing client relies on must:

1. **Regenerate `openapi.json`** - As described above. CI fails otherwise
2. **List what breaks in its description** - The endpoints and fields that change or go away, so they can be called out as breaking changes in the release notes (see [RELEASE.md](RELEASE.md))
3. **Say what a consumer has to change** - Merging the PR opens an issue in the `sv2-ui` repository that links back to it, and its description is what the `sv2-ui` maintainers read first

### Versioning and public dependencies

Whenever submitting a PR that modifies some crate, it's up to the contributor to make sure the versioning of this crate remains sane. The main factors to take into account are:

1. According to SemVer 2.0.0 and the modifications on this PR, what kind of version bump does this crate deserve?
2. Avoiding redundant version bumps:
   - Has the version of crate already been bumped on this repo since the newest release tag?
   - If yes, do the changes introduced by this PR require a larger bump than the one already made?
3. Keeping sanity across dependency chains:
   - Which other crates on this repo depend on this crate?
   - Amongst them, are there types from this crate exposed on their public APIs?

Factors 1 and 2 are partially enforced via CI (but enforcement via PR review is still encouraged):
- `cargo semver-checks` fails when the public API of a crate changed more than its version bump allows. On `main` the baseline is the newest release tag; on a release branch it is the latest version published on crates.io.
- `scripts/check-version-bumps.sh` fails when a crate has changes on the PR while its version is not above the highest version ever published on crates.io. On `main`, a version carried by a release tag counts as published too. Run `./scripts/check-version-bumps.sh origin/main` locally to check your branch before opening a PR, after fetching the release tags.

Factor 3 must be fully enforced via PR reviews.

Factor 2 is about avoiding redundant version bumps. Since crates are only published to crates.io periodically (during global release), maybe other PRs already bumped this crate version.

A release candidate is a release tag like any other (see [RELEASE.md](RELEASE.md)). It carries the versions its release is going to publish, so once a candidate is cut, a PR to `main` that modifies a crate bumps it above the candidate's version, even though that version is not on crates.io yet: the change ships in the release after that one.

Factor 3 is about keeping sanity across dependency chains. If a crate only uses a dependency internally, updating that dependency does not automatically require an incompatible version bump for the dependent crate. However, if a dependency appears in the dependent crate's public API, then changing that dependency to an incompatible version also changes the dependent crate's public API.
Either way the dependent crate needs some bump: an incompatible bump of a dependency invalidates the `version` requirement declared on the dependent crate's manifest, and once that manifest is updated CI requires the dependent crate to be bumped as well.

Public API exposure includes, but is not limited to:
- re-exports;
- public function or method arguments and return types;
- public trait method signatures;
- public enum variant payloads;
- public struct fields;
- public type aliases and associated types.

For crates that are already `1.0.0` or above, an incompatible version bump means a MAJOR bump. For `0.x.y` crates, an incompatible version bump usually means a MINOR bump, for example `0.2.3 -> 0.3.0`.

On every global release, a github issue (titled "version bumps for `x.y.z`" or similar) is used to keep track of all crate version bumps. If a PR is bumping some crate version, the PR author should take note on the corresponding issue.

### Logging

Logs are layered so each level adds information without repeating the level above it. New log lines default to `DEBUG` unless they earn another level.

#### Levels

- **`ERROR`**: Unrecoverable failures or broken invariants where the component cannot continue. Never for single-client drops, routine disconnects, or clean shutdowns.
- **`WARN`**: Degraded operation or actionable issues — unreachable dependencies, the cause of a fallback, approaching limits, or peer misbehavior/rejections (e.g. low-difficulty/duplicate shares, unsupported extensions, share flooding).
- **`INFO`**: Operator-level view that the component is working — startup/mode, listeners, handshakes, one line per client each for setup, channel open and disconnect (not during shutdown or fallback, which log once per component), block found, stale-tip rejections, and the outcome of a fallback (which server it switched to) or shutdown, once per component (not per client). Keep recurring work events (jobs, shares) at `INFO` only where volume stays readable; in high-fan-out services serving many clients, move them to `DEBUG`.
- **`DEBUG`**: External protocol boundary and decisions — each decoded message once at the wire boundary (`Received from / Sending to <peer>`), validation, vardiff, queueing/skip reasons, share acks, and one `"stopped"` line per component on teardown.
- **`TRACE`**: Internal plumbing — inter-component hops (`Sender -> receiver: ...`), single-line frame header summaries (extension, message type, payload length) instead of `Debug` dumps, and I/O task or internal-channel lifecycle.

Log a failure once at the site that handles it (propagating sites and routine non-final retries stay at `DEBUG`). Do not model routine disconnects or teardown as errors just to exit a loop. On ties, pick the lower level.

#### Style

- Name peers/channels by protocol role (`SV2 server`, `SV1 client`, `SV2 channel`), not Rust internals or generic `upstream`/`downstream`. On `INFO` and above, spell roles out (`Job Declarator Server`, `Job Declarator Client`, `Template Provider`) rather than `JDS`, `JDC`, `TP`. Write `previous block hash`, `channel`/`channel_id`, and `sequence_number` (not `prevhash`, `ch`, `seq`).
- Default to structured `key=value` fields (always on `ERROR`/`WARN` and error values: `error = %e` for display, `error = ?e` for debug); short readable scalars (worker name, address, channel ID, signal) may sit inline in narrative sentences.
- Print SV2 messages with `{}` (never `{:?}`). Never log credentials/passwords (e.g. inbound SV1 `mining.authorize`).
- Phrase `INFO`/`WARN` with context, outcome, and plain reason (plus action or consequence on `WARN`).

### Your First Code Contribution
>In order to contribute, a basic learning about git and github is needed. If you're not familiar with them, have a look at https://docs.github.com/en/get-started/start-your-journey/git-and-github-learning-resources to dig into and learn how to use them.

Unsure where to begin contributing to SV2 Applications? You can start by looking through `good first issue` and `help wanted` issues:

* [Good first issue](https://github.com/stratum-mining/sv2-apps/issues?q=is%3Aopen+is%3Aissue+label%3A%22good+first+issue%22) are issues which should only require a few lines of code, and a test or two.
* [Help wanted](https://github.com/stratum-mining/sv2-apps/issues?q=is%3Aopen+is%3Aissue+label%3A%22help+wanted%22) - issues which should be a bit more involved than `good first issue` issues.

For protocol-level contributions, also check the main SRI repository:
* [SRI Good first issue](https://github.com/stratum-mining/stratum/issues?q=is%3Aopen+is%3Aissue+label%3A%22good+first+issue%22)
* [SRI Help wanted](https://github.com/stratum-mining/stratum/issues?q=is%3Aopen+is%3Aissue+label%3A%22help+wanted%22)

Another way to better understand where to focus your contribution is by looking at our roadmap: https://github.com/orgs/stratum-mining/projects/5
