# Contributing to regrow

regrow is a GPL-3.0-or-later raw-sector maintenance utility. Two
invariants survive every change: the rescued data is untouchable (atomic
writes, backup before overwrite, no blind writes), and the observable
output is byte-for-byte stable (bilingual golden tests and PTY smokes
prove it).

## Code language

- **Identifiers in English.** Functions, types, traits, fields, enum
  variants, constants and module names declared in `src/` are English.
- **Data grammar is exempt.** Formats are data, not code: bilingual
  catalog keys, `DISKn.LOG` fields and legend, mapfile magic and legend,
  serialized manifest/registry keys, DD XML keys, Win32 FFI names. These
  must NOT be "translated".
- **Tests keep Spanish names.** Test functions are readable requirements
  and their `#[cfg(test)]` region is out of the audit; their docs may be
  Spanish too.
- **Docs language.** Every publicly reachable item carries an English
  `///` (enforced crate-wide by `#![warn(missing_docs)]`). Module headers
  (`//!`) use one language per module. Internal (`pub(crate)`) engine
  documentation may stay Spanish as explanatory prose.
- Inline `//` comments may be in any language.

The audit that enforces this is part of the repo:

```
python3 scripts/idiom_audit.py            # summary per file + total
python3 scripts/idiom_audit.py --all      # every finding listed
```

It walks `src/` looking for Spanish segments in declarations, skips
`cfg(test)` regions and applies `scripts/idiom_allowlist.txt`. The
criterion is **0 findings outside the allowlist**. Every allowlist entry
must carry a one-line justification; emptying it without justification
breaks the rule.

## Gates (run all before a PR)

```
cargo test
cargo test --no-default-features
cargo test --doc                              # both variants accept the flag
cargo test --no-default-features --doc
cargo test --features ui --test pty_smoke -- --ignored --test-threads=1
cargo clippy
RUSTDOCFLAGS="--deny rustdoc::broken_intra_doc_links" cargo doc --no-deps
RUSTDOCFLAGS="--deny rustdoc::broken_intra_doc_links" cargo doc --no-deps --no-default-features
python3 scripts/idiom_audit.py
```

Notes:

- The PTY smokes are `#[ignore]`d on purpose: they drive a real terminal
  through a forked pty and must run serially.
- Clippy and `cargo check` have a documented warning baseline; a change
  may not grow it.
- The two CI jobs (test matrix on Linux/Windows, docs with broken-link
  denial on Linux) mirror these commands.

## Commit conventions

One idea per commit, format:

```
type(scope): title in imperative, <= 65 chars, no trailing period

Qué:  concrete changes, one per line.
Por qué: the problem or finding that motivated them.
Efecto: what the user will see, only if there is anything to see.
```

Types: `feat fix perf refactor test docs chore revert`. Scope is the
module (`engine`, `rescue`, `mapfile`, `cli`, `smart`, `tui`,
`surfmap`, `source`, `log`, `catalog`, `repo`…). A rename commit is
line-balanced: every `+` has its mirror `-`.

License headers: every source file starts with the two SPDX lines
(`GPL-3.0-or-later`, copyright).

## Safety rules for rescue-related code

- Never write to a sector without a prior backup of its content (unless
  the user gave the explicit double confirmation).
- Mapfile and checkpoint updates stay atomic (temp + `fsync` + rename).
- Destructive options require `--allow-data-loss` plus a typed
  confirmation; `--yes` only replaces the typing, never the flag.
- Tests never touch real media: loops and synthetic images only.
