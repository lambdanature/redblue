# ADR-006: Publishing from CI on release tags

**Status:** Accepted
**Date:** 2026-12-08
**Deciders:** Michael Wildpaner ([@lambdanature](https://github.com/lambdanature))
**Issue:** [#9](https://github.com/lambdanature/redblue/issues/9)
**Builds on:** [ADR-003](ADR-003-publishing-to-crates-io.md) (option B)

## Context

ADR-003 published the crates by hand, with the owner's crates.io token on
their own machine, and chose CI publishing as the next step. All four
crates (`redblue`, `redblue-redb`, `redblue-cli`, `redblue-sqlite`) are
now on crates.io, which trusted publishing needs: GitHub proves the
workflow's identity to crates.io, which hands back a token that lasts
minutes, so no long-lived token is stored in GitHub.

Each crate has its own version and its own tag, such as
`redblue-sqlite-v0.2.0`.

## Decision

A workflow, `.github/workflows/publish.yml`, publishes one crate when its
tag is pushed:

1. It runs on tags matching `*-v[0-9]*`. The crate is the part before the
   last `-v`, the version the part after it.
2. It checks out by hand, like `ci.yml`, since `actions/checkout` can't
   fetch SHA-256 repositories.
3. It stops if the tagged commit is not on `main`, if no workspace crate
   has that name, or if the crate's `Cargo.toml` has another version.
4. It runs that crate's tests on Linux. The full matrix already ran in CI
   on `main`.
5. `rust-lang/crates-io-auth-action` swaps GitHub's identity token for a
   crates.io token, and `cargo publish -p <crate>` publishes.

The job runs in the GitHub environment `release`, which requires the
owner's approval. Pushing a tag asks for a publish; the owner still
decides, as ADR-003 requires, since a crates.io release cannot be deleted.

One tag publishes one crate. When a release spans crates, such as
`redblue` and a crate that needs its new version, push the tags in
dependency order and approve each run after the one before it finished.

## Options considered

### A. Tag per crate, one crate per run (chosen)

- **For:** matches the existing tags; each publish is approved and seen on
  its own.
- **Against:** a release of several crates takes several tags and approvals.

### B. One tag publishes the whole workspace

`cargo publish --workspace` skips nothing: it fails on crates whose
version is already on crates.io.

- **For:** one step for a multi-crate release.
- **Against:** needs a new tag scheme and logic to skip unchanged crates.

### C. No approval gate

- **For:** one step less.
- **Against:** a stray or mistyped tag publishes for good.

## Consequences

- Releasing a crate is: bump its version on `main`, push its tag, approve
  the run.
- No crates.io token lives in GitHub or on a laptop for releases.
- One-time setup, by the owner:
  - on crates.io, for each crate, Settings → Trusted Publishing: owner
    `lambdanature`, repository `redblue`, workflow `publish.yml`,
    environment `release`;
  - on GitHub, Settings → Environments: create `release` and add the owner
    as a required reviewer.

## Action items

1. [x] Add `publish.yml` and the release steps to the README.
2. [ ] Owner sets up trusted publishing and the `release` environment.
3. [ ] First release through the workflow.
