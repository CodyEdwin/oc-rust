# Versioning plan for `ocr`

Author: Cody Reichenbach. This document is the plan for how `ocr` versions are
chosen, bumped, verified and published. It complements
[the changelog](../CHANGELOG.md), the release workflow
(`.github/workflows/release.yml`) and `cargo xtask`.

## Why this exists

`ocr` sat on its initial release for its whole life so far. Every build
reported the same number, every release carried the same tag, and "which build
am I running?" had no answer. That is not a cosmetic problem: the binary is
installed by hand into `~/.local/bin`, so a stale copy and a fresh one are
indistinguishable, and a bug report cannot name the build it came from.

The goal is a version that **moves**, that a human can read at a glance, and
that is impossible to get wrong by hand.

## What a version means here

`ocr` follows Semantic Versioning with the `0.y.z` convention spelled out,
because it is still pre-1.0 and `0.x` alone does not say enough. For this
project a version is `MAJOR.MINOR.PATCH`:

- **MINOR** (`0.Y.0`) — one "wave" of user-visible behaviour. A wave is a set of
  changes a user would notice in one sitting: new commands, new TUI
  capabilities, changed keybindings, changed defaults. While `MAJOR` is `0`,
  breaking changes are allowed in a MINOR bump, but they must be called out
  under `### Changed` with a migration note.
- **PATCH** (`0.Y.Z`) — no new behaviour: bug fixes, performance work, docs,
  dependency updates, internal refactors. A patch must not change what a user
  expects a key or command to do.
- **MAJOR** (`X.0.0`) — reserved. Reached when the CLI surface, the
  `opencode.json` config schema and the session file format are all declared
  stable. Not before.

Pre-release suffixes (`-rc.1`) are **not** used: there is a single user, and a
suffix would only make the version string longer without changing behaviour.

The working tree is always described by four things, in this order:

    Cargo.toml version  >  git tag  >  CHANGELOG [Unreleased]  >  CHANGELOG [x.y.z]

So an untagged tree is `0.Y.Z` plus everything under `[Unreleased]`.

## The version is derived, never typed

The only place a version number is written by hand is `Cargo.toml` under
`[workspace.package]`. Every crate inherits it with `version.workspace = true`,
and the CLI prints it through `env!("CARGO_PKG_VERSION")`. Two rules keep it
that way:

1. **No version string is hard-coded in a test.** `crates/ocr-cli/tests/cli.rs`
   asserts `format!("ocr {}", env!("CARGO_PKG_VERSION"))`, so a bump can never
   break it and a stale hard-coded number can never hide.
2. **No version string is hard-coded in documentation.** README and
   `docs/*.md` refer to "the latest release" or link to the changelog, never
   to a literal version.

`cargo xtask version` is the single entry point for reading and changing it (see
"Tooling" below), so nobody hand-edits three files and forgets the fourth.

## Release cadence

There is no calendar. A release happens when a wave is finished and verified:

1. `cargo xtask check` passes.
2. `cargo xtask bench-memory` stays inside the 50 MiB idle ceiling.
3. `CHANGELOG.md` has the wave's entries under `[Unreleased]`.
4. Everything is committed to `main`.

Then the release is cut (below). Multiple releases in one day are fine; a
release is a decision about coherence, not about time.

## How to cut a release

All of it is `cargo xtask release`, which refuses to do anything if the tree is
dirty or any check fails. The steps it performs, in order:

1. **Decide the bump.** `minor` by default (a wave); `patch` for a pure fix
   release; `major` is refused below `1.0.0` unless forced with a reason.
2. **Bump `Cargo.toml`** — the single hand-editable number — and update
   `Cargo.lock` by building once. Then cross-check every version surface.
3. **Rewrite `CHANGELOG.md`:** rename `## [Unreleased]` to `## [x.y.z] — DATE`
   and open a fresh empty `## [Unreleased]` above it, adding the new link
   reference at the bottom.
4. **Re-run the gates:** `cargo xtask check` and `cargo xtask bench-memory`, so
   a release can never be cut from a tree that does not pass them.
5. **Commit** everything as `Release vX.Y.Z`.
6. **Tag** `vX.Y.Z` (annotated).
7. **Push** `main` and the tag. The tag triggers
   `.github/workflows/release.yml`, which re-runs `cargo xtask check` and
   `cargo xtask bench-memory --limit-mib 50`, then publishes a GitHub release
   with `ocr-linux-x86_64` and `ocr-linux-x86_64.sha256` attached.
8. **Verify the artifact, not the intention:** download the published binary
   from the GitHub release, check its sha256 against the published checksum,
   run `ocr --version` and confirm it prints the version just tagged.

A release is not done at step 7. It is done at step 8. `cargo xtask release`
performs all eight; `--skip-artifact` stops after step 7 and `--dry-run` prints
the sequence and changes nothing.

## Version surfaces that must all agree

The release is only coherent when every one of these carries the same number.
`cargo xtask version --verify` checks them and fails loudly on a mismatch:

| Surface | Where | Checked by |
| --- | --- | --- |
| workspace version | `Cargo.toml` `[workspace.package]` | `xtask version --verify` |
| crate versions | every `crates/*/Cargo.toml` (`version.workspace = true`) | same |
| lockfile | `Cargo.lock` entries for the workspace members | same |
| binary | `ocr --version` output | same (runs the built binary) |
| tag | `git tag` matching `v<version>` (on a release commit) | same |
| changelog | a `## [<version>]` heading, with a link reference | same |

## What is deliberately *not* versioned

- **Session file format** — sessions carry their own `schema` field; a reader
  must still load an older schema. Bumping `ocr`'s version must never require a
  migration, and a format change is a separate decision recorded in
  `CHANGELOG.md` under `### Changed`.
- **Config schema** (`opencode.json`) — additive changes only, so an old config
  keeps working with a newer binary.
- **The `ocr` binary's own `--version` format** — `ocr <semver>` stays; any
  additional build information goes on a second line, never inline, so scripts
  that parse the first line keep working.

## Tooling (implemented in `xtask`, no shell scripts)

One subcommand with three modes, plus the release sequence, per the repo rule
that all build and release logic lives in Rust:

    cargo xtask version              # print the current version + the next minor/patch
    cargo xtask version --verify     # cross-check every surface in the table above
    cargo xtask version --bump minor # write Cargo.toml, CHANGELOG.md and Cargo.lock

    cargo xtask release [--bump minor|patch] [--dry-run] [--skip-artifact]

`release` runs the sequence in "How to cut a release" end to end: it refuses a
dirty tree or an empty `[Unreleased]`, bumps and rolls the changelog through the
same code as `version --bump`, builds once to refresh `Cargo.lock`, runs
`version --verify`, commits `Release vX.Y.Z`, tags it, pushes `main` and the
tag, then waits for the Release workflow and verifies the published artifact
(checksum + `ocr --version`). `--dry-run` prints that sequence and changes
nothing; `--skip-artifact` stops after the push.

Both read the version from `Cargo.toml` (never from an env var or a hard-coded
string), and both **fail** rather than guess: an unknown bump word, a dirty
tree, an `[Unreleased]` section that is empty, or a changelog whose top heading
is already a released version all stop the run with a message.

## Milestones

- **0.2.0** — the wave that is currently in `[Unreleased]`: window title,
  selectable + copyable text, inline markdown, thinking indent, prompt history,
  the loop/stall guards and the `bash`→`shell` alias fix.
- **0.3.0** — composer editing parity (word movement, kill-line, undo/redo),
  auto-continuation of an active lifecycle run, `/compact`.
- **0.4.0** — the remaining UI parity work: richer side panel, command palette,
  dialogs, syntax highlighting, diff line numbers.
- **1.0.0** — CLI, config schema and session format declared stable; the
  OpenCode parity checklist in `docs/parity.md` fully migrated.

Numbers beyond `0.2.0` are intent, not commitments; each wave re-decides the
next one at the moment it is cut.
