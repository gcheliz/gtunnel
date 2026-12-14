# Agent instructions for gtunnel

These rules apply to every coding agent working in this repository (Google Antigravity,
Claude Code and others). [CONTRIBUTING.md](CONTRIBUTING.md) is the source of truth; this
file is the short version an agent must follow without being reminded.

## The gate: run it before you call a change done

Every pull request must pass these; run them locally before pushing.

| Command | Fails on |
|---|---|
| `cargo fmt --check` | any formatting drift |
| `cargo clippy --all-targets -- -D warnings` | any clippy warning, including the lints in `Cargo.toml` |
| `cargo nextest run --profile ci` and `cargo test --doc` | a failing test, or one that only passes on retry |
| `cargo deny --locked check` | an advisory, a licence outside `deny.toml`, or an unknown source |
| `cargo shear` | a dependency declared in `Cargo.toml` that nothing uses |

`cargo test` is an acceptable stand-in for nextest when it is not installed. The suite needs
no GCP project, network or credentials.

## Writing the change

- **Tests first.** Write the failing test, watch it fail for the expected reason, then make
  it pass. Pick the lowest test layer that can fail for the reason you care about (see
  "Tests: four layers" in CONTRIBUTING.md).
- **One thing per diff.** Do not mix a rename, a reformat and a behaviour change.
- **Comments say why**, not what.
- **`unsafe` carries a `// SAFETY:` comment** stating the invariant that makes it sound
  (`undocumented_unsafe_blocks` is denied). No `dbg!`, `todo!` or `unimplemented!`.
- **Keep `rustfmt.toml` at `style_edition = "2021"`.** Do not change it or reformat to the
  2024 style; that belongs in a formatting-only PR of its own.

## Placeholders only

Nothing in `README.md`, `docs/`, doc comments, help text or test fixtures may carry a real
value. Use:

| Kind | Placeholder |
|---|---|
| GCP project | `example-dev-1a2b`, `example-prod-3c4d` |
| Account | `you@example.com` |
| Instance | `bastion` |
| Private address | `10.0.0.10` |
| Internal hostname | `db.internal` |
| Username in captured output | `you` |

Zones and regions such as `europe-west1-b` stay real.

## Documentation ships in the same PR

A change that alters behaviour updates the matching file in `docs/` (commands, configuration,
usage, architecture, troubleshooting, design, decisions) and `CHANGELOG.md` when a user would
notice it. See the table in CONTRIBUTING.md.

## Commits and pull requests

- Titles and commit subjects are conventional commits in the imperative:
  `feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `build:`, `test:`, `chore:`, `ci:`.
- The PR title becomes the squash commit on `main` and drives the release, so title the PR
  after its most significant change. Only `feat`, `fix`, `perf` and `refactor` cut a release.
- The description says what changed, why, and the impact. No commit list.

## Commands that need explicit permission

Never run these without asking the user first and getting a yes for that specific run:

| Command | Why |
|---|---|
| `gtunnel relay down` | deletes the relay and everything that belongs to it |
| `gtunnel reset` | removes all local gtunnel configuration |
| `gtunnel doctor --fix` | removes the leftovers `doctor` finds instead of only reporting them |

Read-only commands (`gtunnel doctor`, `gtunnel list`, `--json` output) are fine. Never start
a real tunnel (`-s`, `start`) from a test; use the `Harness` in `tests/common` with an account
name no other test uses.
