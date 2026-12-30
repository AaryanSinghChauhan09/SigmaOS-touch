# AGENTS.md — SigmaOS-touch

## Build & Test

```sh
cargo build
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

## Rules

- No unsafe code (`#![forbid(unsafe_code)]`).
- No hardcoded secrets — env vars or secret manager only.
- GPL-3.0-or-later. SigmaOS identity only; no upstream project references.
- Single `main` branch; feature branches only for work needing tests.
- Tests follow AAA pattern.
- Component manifest: `COMPONENT.toml`. Interconnect: `tools-sigmaos.sh`.
- NO DEMO & NO STUB — real working code only.
- Fidelity target: byte-identical observable behaviour vs the reference
  tool where applicable.

## Component notes

- Faithful port of GNU coreutils 9.7 `touch.c`: permuting getopt_long
  replica with GNU-exact diagnostics, `-a`/`-m`/`--time` argmatch aliases,
  `-t` via a posixtime.c port (`PDS_LEADING_YEAR|PDS_CENTURY|PDS_SECONDS`),
  `-d`/`--date` via a parse-datetime.y grammar subset (dates, times,
  meridians, zones, ordinals, relative items, ISO-8601 forms), `-r`
  reference-file times (stat/lstat per `-h`), obsolete `MMDDhhmm[YY]`
  operand gated on `posix2_version() < 200112`, and the `-d now` /
  `amtime_now` re-parse quirk.
- `src/lib.rs` holds the engine plus quotearg/diagnostics helpers and
  libc FFI; `src/main.rs` is `#![forbid(unsafe_code)]`.
- Differential contract: stdout/stderr/exit byte-identical to GNU
  touch 9.7 across the CLI matrix (156/156) and timestamp-verify suite
  (174/174 within run-to-run clock skew).
- `unsafe` is confined to FFI blocks in `src/lib.rs`.

## Repository Skill

- Read `.agents/skills/sigmaos-touch-maintenance/SKILL.md` before changing code, tests, manifests, or documentation.
- Also load `~/.agents/skills/sigmaos-universal-component-maintenance/SKILL.md` (universal rules for all SigmaOS repos).
- Also load `~/.agents/skills/sigmaos-engineering-principles-extended/SKILL.md` (domain-specific rules).
- Also load `.agents/skills/sigmaos-debian-mint-parity/SKILL.md`, `.agents/skills/sigmaos-testing-and-verification/SKILL.md`, and `.agents/skills/sigmaos-docs-wiki-and-security/SKILL.md`.
