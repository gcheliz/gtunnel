---
trigger: glob
globs: src/**/*.rs, tests/**/*.rs
---

# Rust gate

When you change a Rust file under `src/` or `tests/`:

1. Write or update the test first and see it fail for the expected reason.
2. Before reporting the change done, run and pass:
   - `cargo fmt --check`
   - `cargo clippy --all-targets -- -D warnings`
   - `cargo nextest run --profile ci` (or `cargo test`) and `cargo test --doc`
   - `cargo deny --locked check` and `cargo shear` when `Cargo.toml` or `Cargo.lock` changed
3. Every `unsafe` block has a `// SAFETY:` comment stating its invariant.
4. Fixtures, doc comments and help text use placeholders only (`example-dev-1a2b`,
   `you@example.com`, `bastion`, `10.0.0.10`, `db.internal`).
5. Do not touch `style_edition = "2021"` in `rustfmt.toml`.

See AGENTS.md for the full rules.
