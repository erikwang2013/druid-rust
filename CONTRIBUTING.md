# Contributing to Druid-Rust

## Branches

- `dev`: default development branch (includes `site/`, planning and report docs).
- `main`: release-only branch. Do not develop here; it is updated from `dev` at release time and excludes the static site, planning/report docs and dev tooling.

## Development Setup

```bash
git clone https://github.com/erikwang2013/druid-rust.git
cd druid-rust
git checkout dev
cargo build
```

## Before Submitting

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

## Project Structure

9 crates in a Cargo workspace. See [README.md](README.md#项目结构) for the full layout.

## Commit Style

- Use Chinese or English commit messages
- Prefix with the affected crate: `druid-pool: fix waiting_count leak`
- Keep commits focused — one logical change per commit

## License

Apache 2.0. All contributions are under this license.
