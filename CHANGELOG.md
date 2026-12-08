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

## [0.1.1] - 2026-12-08

A backward-compatible patch release focused on reliable pagination, bounded MCP
responses, retrieval quality, and lower-cost section reads. The five tools,
eight source collections, snapshot schema, and source-install distribution are
unchanged.

### Fixed

- **Search ranks primary guideline explanations first**, rather than inherited
  sections carrying the same code. Natural-language retrieval handles regular
  plurals and two-part hyphenated compounds better, with refined heading, title,
  and named-source ranking. The shipped-corpus section-level top-five recall gate
  now passes at 38/42 (90.5%), with all 10 exact-match cases first; remaining
  misses and content gaps are documented ([#214](https://github.com/ThiagoEvoa/rust-mcp/pull/214)).
- **Complete successful tool replies and error frames respect the 32 KiB cap**,
  accounting for both content representations, JSON escaping, request IDs, the
  JSON-RPC envelope, and stdio framing. Catalog pages adapt to long or
  escape-dense request IDs; requests that cannot fit receive bounded errors or
  transport rejection instead of an oversized reply
  ([#207](https://github.com/ThiagoEvoa/rust-mcp/pull/207),
  [#215](https://github.com/ThiagoEvoa/rust-mcp/pull/215)).
- **Advertised command-catalog continuation URIs remain readable** for long
  snapshot IDs. Compact cursors avoid repeating the snapshot ID, previously
  issued full-form cursors remain supported, and malformed raw query characters
  or overlong continuation links are rejected before publication or use
  ([#208](https://github.com/ThiagoEvoa/rust-mcp/pull/208)).

- **Command guidance paginates against the full stdio reply size.** Ordinary
  requests can now read the bundled `cargo metadata` JSON Format section and
  continue through the rest of the guidance without exceeding 32 KiB
  ([#218](https://github.com/ThiagoEvoa/rust-mcp/pull/218)).
- **HTML tables preserve links.** The regenerated offline corpus keeps sources
  and cross-references that used to be flattened to plain text inside tables.
- **Oversized local snapshots are rejected without reading the whole file**, so
  an oversized snapshot can fall back to the bundle without a large allocation.

- **The command-catalog resource is now readable and paginable over stdio**
  ([#199](https://github.com/ThiagoEvoa/rust-mcp/issues/199)). In v0.1.0 the
  catalog resource and `list_sources` advertised the command-catalog page URI
  (`rust-docs://snapshots/{snapshot_id}/commands`), but `resources/read` against
  it failed, and a truncated root catalog returned a raw `next_cursor` with no
  concrete next-page URI to follow. `resources/read` now serves the advertised
  command-catalog URI as a bounded, paginated page, and every non-final page
  carries an additive `next_page_uri` — the exact URI to pass to the next
  `resources/read` request — alongside the existing `next_cursor`. Following the
  returned URIs reads the full ordered catalog once, with an explicit end; the
  five tools, section resources, and the immutable offline snapshot are
  unchanged. Malformed, repeated, wrong-operation, wrong-snapshot, and over-cap
  continuation URIs are rejected with bounded, version-appropriate errors.

  Example — read the first page, then follow the `next_page_uri` it returns:

  ```jsonc
  {"jsonrpc":"2.0","id":1,"method":"resources/read",
   "params":{"uri":"rust-docs://snapshots/rust-docs-bundled-seed/commands"}}
  ```

  The response's `result.contents[0].text` is the page JSON. When `truncated` is
  `true`, it carries `next_page_uri` (an opaque, percent-encoded token) — pass
  that URI, unchanged, to the next read:

  ```jsonc
  {"jsonrpc":"2.0","id":2,"method":"resources/read",
   "params":{"uri":"rust-docs://snapshots/rust-docs-bundled-seed/commands?cursor=%7B%22kind%22%3A%22rmcp-cursor%22%2C%22version%22%3A1%2C%22op%22%3A%22catalog%22%2C%22filter%22%3A%22all%22%2C%22query%22%3Anull%2C%22snapshot%22%3A%22rust-docs-bundled-seed%22%2C%22offset%22%3A27%7D"}}
  ```

  The final page carries neither `next_cursor` nor `next_page_uri`.

- **The command-catalog page URI parser rejects characters that JSON escaping
  would expand** (hardening follow-up to [#199](https://github.com/ThiagoEvoa/rust-mcp/issues/199)
  and [#200](https://github.com/ThiagoEvoa/rust-mcp/pull/200)). A crafted
  `resources/read` URI carrying raw control characters — or a `"` or `\` —
  inside the `?cursor=` component was accepted and echoed, and each such
  character expands to up to six bytes under JSON escaping, so the documented
  envelope arithmetic ("the echoed URI's JSON escaping is a no-op") was
  unsound in principle. The parser now rejects those characters at the grammar
  boundary as the same typed malformed-URI error the other malformed forms
  produce (a bounded `INVALID_PARAMS`); no canonical URI carries them, so no
  valid read is affected. The canonical-query validation described above also
  rejects raw whitespace. `CommandPageView` gained a focused output-schema
  conformance test.

- **The root catalog resource is now bounded on the wire and stays discoverable
  under wide entries**
  ([#201](https://github.com/ThiagoEvoa/rust-mcp/issues/201)). The root
  `rust-docs://catalog` response assembles full command entries and carries the
  view's escaped JSON as `contents[].text`, but its page was sized against the
  *unescaped* payload: quote- or backslash-dense purposes could push the escaped
  payload — and the serialized frame — over the 32 KiB cap, while a single
  oversized entry made the whole root read fail instead of serving a shorter
  page. The root page is now measured on its escaped payload against a budget
  that reserves the frame envelope, emits the largest prefix of entries that
  fits, and computes its concrete `next_page_uri` and `next_cursor` from the
  entries actually returned — so following the returned continuation URI
  resumes the dedicated command-catalog stream exactly where the root stopped,
  with no skips, duplicates, or repeats. When no entry can fit any page, the
  root still succeeds as a metadata-only page (snapshot identity, per-source
  status rows, the command-catalog URI, and a continuation), and the dedicated
  surface rejects the unpageable entry with a bounded, typed
  `INTERNAL_ERROR` naming its key — never an oversized frame. The bundled
  narrow-corpus root page is unchanged, and the five tools, section resources,
  and the immutable offline snapshot are unaffected.

### Changed

- Section reads use an average O(1) hash lookup instead of scanning the corpus
  ([#197](https://github.com/ThiagoEvoa/rust-mcp/pull/197)). Consistency tests
  reuse the search index without removing assertions.
- Removed stale dead-code scaffolding and clarified infallible fetch-result
  handling ([#195](https://github.com/ThiagoEvoa/rust-mcp/pull/195),
  [#198](https://github.com/ThiagoEvoa/rust-mcp/pull/198)).
- Added this changelog, reconciled completion/CI documentation with the delivered
  MVP, and documented the issue-linking convention in repository instructions
  and a pull-request template
  ([#196](https://github.com/ThiagoEvoa/rust-mcp/pull/196),
  [#216](https://github.com/ThiagoEvoa/rust-mcp/pull/216),
  [#217](https://github.com/ThiagoEvoa/rust-mcp/pull/217)).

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
  section resources (`rust-docs://snapshots/{snapshot_id}/sections/{section_id}`).
  The catalog also advertised the snapshot's command-catalog page URI
  (`rust-docs://snapshots/{snapshot_id}/commands`) — the same URI
  `list_sources` exposes as `command_catalog_uri` — but this release did not yet
  wire `resources/read` to that page: reading the advertised URI failed, and a
  truncated root catalog offered only a raw `next_cursor` with no concrete
  next-page URI to follow. (The command-catalog page became readable in the
  v0.1.1 fix above.)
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

[Unreleased]: https://github.com/ThiagoEvoa/rust-mcp/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/ThiagoEvoa/rust-mcp/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ThiagoEvoa/rust-mcp/releases/tag/v0.1.0
