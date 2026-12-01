# Contributing to Alphacode

Thanks for helping make Alphacode better! This guide keeps contributions fast,
predictable, and mergeable.

## Quick start

```sh
git clone https://github.com/dragonked2/r3v_code.git
cd r3v_code
cargo build --release
cargo test --lib
cargo clippy --lib -- -D warnings
```

Requirements: **Rust 1.94.1** (pinned in `rust-toolchain.toml`, edition 2024) and a C toolchain matching your platform.

## Project layout

All first-party code lives under `src/`. The crate is intentionally monolithic
(fewer workspace rebuilds) and is split into focused module trees. The
naming convention is `r3v_code_<area>_<role>` so contributors can navigate
by file path.

| Module | Responsibility |
| --- | --- |
| `r3v_code_core` | Provider-agnostic trait types and shared state |
| `r3v_code_base` | System prompt, prompt builder, capability enum |
| `r3v_code_app_core` | Agent loop, tools, autonomous layer, server protocol |
| `r3v_code_tui*` | Terminal UI: rendering, widgets, style, animations |
| `r3v_code_tool_core` / `r3v_code_tool_types` | The `Tool` trait and shared tool types |
| `r3v_code_provider_*` | Per-provider runtimes (Anthropic, OpenAI, Gemini, …) |
| `r3v_code_auth_*` | Per-provider OAuth flows |
| `r3v_code_swarm_core` | Multi-agent coordination (task DAG, deep/light modes) |
| `r3v_code_modules` | High-level autonomous modules (Main Brain, planner, …) |
| `cli` | Command-line entrypoint + subcommand dispatch |

For a deeper tour of how the pieces fit together, see
[`docs/architecture.md`](docs/architecture.md).

## Pull request checklist

- [ ] `cargo build --release` passes locally.
- [ ] `cargo test --lib` passes locally (add unit tests when behavior changes).
- [ ] `cargo clippy --lib -- -D warnings` is clean.
- [ ] Public APIs have rustdoc comments.
- [ ] No new dependencies unless justified in the PR description.
- [ ] User-visible changes are documented in `CHANGELOG.md` (add an
      entry under "Unreleased" or the version you're targeting).

## Style

- 4-space indent, max line width 100.
- Prefer explicit error handling over `unwrap()` outside tests.
- Doc-comments explain *why*, not *what*.
- Tests live next to the code they exercise (`#[cfg(test)] mod tests`).

## Reporting bugs

Please use the **Bug report** issue template and include:

1. `r3v_code --version` output
2. The exact command you ran
3. Expected vs. actual behavior
4. The minimal reproduction (a snippet, a repo, or a transcript)
5. Your terminal: `echo $TERM`, `echo $TERM_PROGRAM`

## Suggesting features

Open a **Feature request** issue. Briefly describe the user problem, your
proposed solution, and any alternatives you considered. Large changes are best
discussed before code is written.

## Security

See `SECURITY.md` for how to report vulnerabilities. Please do **not** file
public issues for security bugs.

## License

By contributing, you agree that your contributions are licensed under the MIT
License (see `LICENSE`).