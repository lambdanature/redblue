# ADR-003: Publishing the crates to crates.io

**Status:** Accepted
**Date:** 2026-12-05
**Deciders:** Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))
**Issue:** [#8](https://github.com/lambdanature/redblue/issues/8)

## Context

The workspace has three crates: `redblue` (core library, 0.2.0),
`redblue-redb` (redb backend, 0.1.0) and `redblue-cli` (the `redblue`
command, 0.1.0). None is on crates.io, and all three names are free.

Publishing them lets people use redb sealing and the CLI with plain
`cargo add` and `cargo install`. It also unblocks fileset, which lives in
another repository: a crate on crates.io cannot depend on a git
dependency, so fileset needs `redblue-redb` from crates.io before it can
publish itself.

Today:

- `redblue-redb` has `publish = false`.
- The crates have no `readme`, `keywords` or `categories`, so their
  crates.io pages would be bare.
- The README's status note says `redblue-redb` is not published.
- CI tests on push and pull request but never publishes.
- `redblue-cli` and `redblue-redb` depend on `redblue` 0.2.0, so
  `redblue` must be published first.

## Decision

Publish all three crates once, by hand. Automate it later (issue
[#9](https://github.com/lambdanature/redblue/issues/9)).

### Changes in the repository

- **Metadata, in each crate's `Cargo.toml`:**

  | Crate | `keywords` | `categories` |
  | --- | --- | --- |
  | `redblue` | `seal`, `checksum`, `blake3`, `integrity`, `trailer` | `filesystem`, `cryptography` |
  | `redblue-redb` | `redb`, `seal`, `checksum`, `blake3`, `integrity` | `database`, `filesystem` |
  | `redblue-cli` | `seal`, `checksum`, `blake3`, `integrity`, `cli` | `command-line-utilities`, `filesystem` |

  `readme` points to the root `README.md`, set once in
  `[workspace.package]`. `documentation` is left out: crates.io links to
  docs.rs on its own. (Keywords and categories: our call.)
- **`redblue-redb`:** remove `publish = false`.
- **Versions stay as they are:** `redblue` 0.2.0, `redblue-redb` 0.1.0,
  `redblue-cli` 0.1.0.
- **README:** the status note says the three crates are on crates.io, with
  one line each on how to add or install them.

### Publishing

1. `cargo publish --workspace --dry-run` passes on the merged `main`.
2. The owner runs `cargo publish --workspace` by hand, with their own
   crates.io token. Cargo publishes `redblue` first, then `redblue-redb`
   and `redblue-cli`.
3. Tag the published commit once per crate, since their versions differ:
   `redblue-v0.2.0`, `redblue-redb-v0.1.0`, `redblue-cli-v0.1.0`, and
   push the tags. (Our call.)

A crates.io release cannot be deleted, only yanked (hidden from new
users), so the real publish is always a person's decision, never an
agent's.

## Options considered

### A. Publish once by hand (chosen)

Metadata and README changes, a dry run, then `cargo publish --workspace`
from the owner's machine.

- **For:** fastest way to unblock fileset; adds nothing to CI.
- **Against:** each later release is a manual step, done with a token on
  a laptop.

### B. By-hand first release, then CI publishes on a release tag

A, plus a GitHub workflow that publishes when a release tag is pushed,
using crates.io trusted publishing (GitHub proves the workflow's identity
to crates.io, so no long-lived token is stored in GitHub).

- **For:** repeatable releases, no stored token.
- **Against:** more setup now. crates.io only allows trusted publishing
  for crates that already exist, so the first release is by hand anyway.

Chosen as the next step, in issue #9.

### C. release-plz

A bot opens release pull requests that bump versions and write
changelogs, and publishes when they are merged.

- **For:** the most automated.
- **Against:** a new tool and a changelog routine, too much for three
  young crates.

## Consequences

- People can `cargo add redblue`, `cargo add redblue-redb` and
  `cargo install redblue-cli`.
- fileset can depend on `redblue-redb` by version.
- The published versions are permanent. Any change to the public API or
  the trailer format after this needs a new version, following semver
  for 0.x (a breaking change bumps the minor version).
- Until #9 is done, every release is a manual `cargo publish`.

## Action items

1. [x] Add the metadata, drop `publish = false`, update the README status.
2. [x] `cargo publish --workspace --dry-run` passes.
3. [x] Owner publishes by hand and pushes the three tags.
4. [x] CI publishing (#9): see [ADR-006](ADR-006-publish-from-ci.md).
