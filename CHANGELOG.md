<!--
Maintenance: keep this file updated with every release. When cutting a
release, move the entries under [Unreleased] into a new
`## [X.Y.Z] - YYYY-MM-DD` section dated with the release date, update the
link references at the bottom, and follow
https://keepachangelog.com/en/1.1.0/ with semantic versioning
(https://semver.org/spec/v2.0.0.html).
-->

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-11-19

First public source release of `rust-docs-mcp`, a local stdio MCP server that
gives AI coding assistants searchable, attributable access to official Rust
documentation. This release completes the planned MVP scope — milestones M1–M5
of [`plan.md`](plan.md) §10 — with the acceptance audit recorded in
[`docs/ACCEPTANCE.md`](docs/ACCEPTANCE.md). No API key or account is needed.

### Added

- **Five MCP tools** for documentation retrieval over the stdio transport:
  - `list_sources` — lists the source collections the snapshot serves, with
    per-source freshness and the available command-catalog keys.
  - `search_docs` — searches the corpus by query, optionally scoped to a
    source and paginated; returns ranked hits with excerpts and citations.
  - `get_section` — reads one documentation section by its id, with its heading
    breadcrumb, body, and provenance; resumable via a continuation cursor.
  - `get_api_checklist` — lists Rust API-guideline checklist entries,
    optionally filtered by category and paginated.
  - `get_command_guidance` — reads the guidance for one command (e.g.
    `cargo test`): its purpose, syntax, examples, prerequisites, compatibility,
    effect notes, and the source-backed sections it cites.
- **Catalog and section resources** over the same corpus: the
  `rust-docs://catalog` resource (the bounded, paginated catalog of source
  collections and command entries for the active snapshot) and concrete
  section resources (`rust-docs://snapshots/{snapshot_id}/sections/{section_id}`)
  with paginated command-catalog pages.
- **An immutable local snapshot model**: retrieval works offline from a bundled
  or previously synchronized snapshot; `sync` is the only command that uses the
  network and publishes a new snapshot atomically, preserving the last valid
  corpus on failure; responses are bounded with explicit pagination.
- **The `serve` / `sync` / `status` / `inspect` CLI**, with a configurable data
  directory (`--data-dir`), a configurable staleness window (`--stale-days`),
  and stderr-only diagnostics (see
  [`docs/OPERATIONS.md`](docs/OPERATIONS.md)).
- **Coverage of the eight planned documentation sources**: `api-guidelines`,
  `style-guide`, `cargo`, `rustc`, `rustup`, `rustfmt`, `clippy`, and `rustdoc`.
- **Licensing and attribution**: the release is dual-licensed under
  MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`), with upstream
  attribution in `THIRD_PARTY_NOTICES.md` and
  [`docs/DISTRIBUTION.md`](docs/DISTRIBUTION.md).

[Unreleased]: https://github.com/ThiagoEvoa/rust-mcp/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/ThiagoEvoa/rust-mcp/releases/tag/v0.1.0