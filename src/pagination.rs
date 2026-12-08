//! Response-limit and snapshot-bound pagination — task `[037][M3]`.
//!
//! This module is the *response-shaping* layer that sits on top of the [034]
//! ranked [`crate::search::SectionIndex`] and the [036] section/checklist reads:
//! it turns a ranked/filtered result into a page whose **complete serialized
//! payload stays within the 32 KiB response cap** and whose continuation is a
//! **cursor bound to the operation, the filters, and the snapshot identity**.
//!
//! It is the seam `plan.md` §6 ("Retrieval and response rules") and §11
//! ("All tool responses respect the complete serialized size cap and make
//! continuation explicit") require, shared by `search_docs`, `get_api_checklist`,
//! and the section-continuation path (`get_section`), and by the command
//! catalog ([039]+) through the M4 MCP handlers ([048]+) that consume it.
//!
//! ## Two acceptance criteria (`plan.md` §11, issue [#37])
//!
//! * **AC1 — the 32 KiB cap.** A page's *complete serialized* size — the JSON the
//!   server would actually send, *including* JSON escaping and the metadata
//!   envelope (snapshot identity, operation, count, truncation flag, next cursor)
//!   — stays within [`MAX_RESPONSE_BYTES`]. Content that would exceed the cap is
//!   paginated or clipped *with explicit truncation metadata*; a clipped example
//!   is never presented as complete.
//! * **AC2 — snapshot-bound cursors.** A cursor binds the operation, the filters,
//!   and the snapshot identity; a cursor minted for a different
//!   operation/filter/snapshot is rejected as a typed [`CursorError`], and a
//!   split section's continuation always carries the remainder, so a clipped
//!   example is never concealed.
//!
//! ## Total, pure, and offline
//!
//! Every entry point is **total** (returns, never panics): a malformed or
//! mismatched cursor, an over-bound query, or an over-bound body surfaces as a
//! typed error or an explicit continuation — never a panic or a silent clip. The
//! layer is **pure** (a fixed input yields a fixed page) and **offline** (no
//! network, filesystem, or process state): the only argument that decides a page
//! is the result it paginates plus the bound inputs. It is therefore testable
//! offline against hand-built fixtures, with no upstream ingestion or
//! real-client/agent trial.
//!
//! **Out of scope for [037]** (later work, deliberately *not* built here): the
//! command catalog ([039]+), the MCP tool/resource wiring ([048]+), and any
//! change to the [033]-[036] ranking, boosts, source filters, or reads — the
//! pagination layer *consumes* those seams and does not reshape them.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::{ChecklistEntry, SectionId, SnapshotId};
use crate::reads::SectionRead;
use crate::search::Hit;

// ---------------------------------------------------------------------------
// Response-cap and limit constants
// ---------------------------------------------------------------------------

/// The cap on a **complete serialized tool response**, in bytes.
///
/// `plan.md` §6: "Cap complete serialized tool responses at 32 KiB. Account for
/// JSON escaping and metadata." The cap is measured on the *actual* serialized
/// bytes a page would send (see [`ResponsePage::serialized_bytes`]) — not on a
/// raw body length — so JSON escaping and the metadata envelope all count. A page
/// that would exceed the cap is paginated or clipped *with explicit truncation
/// metadata* rather than silently truncated.
pub const MAX_RESPONSE_BYTES: usize = 32 * 1024;

/// The default number of search hits per response (`plan.md` §6: "Default to five
/// search hits").
pub const DEFAULT_HIT_LIMIT: usize = 5;

/// The hard cap on search hits per response (`plan.md` §6: "cap at twenty"). A
/// caller's requested limit is clamped to [`DEFAULT_HIT_LIMIT`..=MAX_HIT_LIMIT].
pub const MAX_HIT_LIMIT: usize = 20;

/// The cap on a search query, in UTF-8 bytes (`plan.md` §6: "Limit queries to
/// 1,000 UTF-8 bytes and reject blank queries").
pub const MAX_QUERY_BYTES: usize = 1000;

/// The effective hit limit for a response — the **single source of truth** for
/// the default-and-clamp rule, shared by the [037] [`paginate_items`] layer and
/// the [038] `search_docs` request validation so the two cannot disagree.
///
/// `limit` is defaulted to [`DEFAULT_HIT_LIMIT`] (five) when `None` and clamped
/// to [`MAX_HIT_LIMIT`] (twenty) when larger: a `None` yields the default, a
/// `0` is honoured as an empty page, and a request above the cap is clamped to
/// the cap (a `100` becomes `20`). Total and pure: it maps every `Option<usize>`
/// to a `usize` without panicking.
pub fn clamp_query_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_HIT_LIMIT).min(MAX_HIT_LIMIT)
}

// ---------------------------------------------------------------------------
// Task [037] AC2: the cursor that binds operation / filters / snapshot
// ---------------------------------------------------------------------------

/// The operation a pagination cursor is minted for and must be resumed against.
///
/// `plan.md` §6 binds a cursor to its operation, so a cursor minted for
/// `search_docs` cannot be replayed against `get_api_checklist` and vice versa.
/// [`Operation::SectionContinuation`] is the `get_section` split-section path;
/// [`Operation::Catalog`] is the command-catalog stream ([039]+), reserved so the
/// cursor format already anticipates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// The `search_docs` ranked-hit stream.
    Search,
    /// The `get_api_checklist` entry stream.
    Checklist,
    /// A split section's continuation stream (`get_section`).
    SectionContinuation,
    /// The command-catalog stream ([039]+); reserved by the cursor format.
    Catalog,
}

/// The canonical, comparable key of a call's **filter** — the part of a cursor's
/// binding that records *which* result stream the cursor belongs to.
///
/// A cursor is rejected as a mismatch unless this key (together with the
/// operation and snapshot) matches the call it is resumed against. The key is a
/// canonical string so two equivalent filters compare equal and two different
/// filters never do:
///
/// * [`FilterKey::all`] is the "no restriction" key (an omitted `source`, or all
///   checklist categories);
/// * a source restriction canonicalizes its ids the same way
///   [`crate::search::SourceFilter::sources`] does — sorted, de-duplicated,
///   comma-joined — so a filter the search layer restricts to is bound by the same
///   key;
/// * a checklist [`category`](FilterKey::category) and a
///   [`section`](FilterKey::section) continuation each get their own namespace, so
///   the three never collide with one another or with [`all`](FilterKey::all).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FilterKey(String);

impl FilterKey {
    /// The "no restriction" key: every source (an omitted `source`) or every
    /// checklist category.
    pub fn all() -> Self {
        Self("all".to_string())
    }

    /// The key for a single restricted source id.
    pub fn source(id: impl AsRef<str>) -> Self {
        Self(format!("source:{}", id.as_ref()))
    }

    /// The key for a set of restricted source ids.
    ///
    /// Mirrors [`crate::search::SourceFilter::sources`]: the ids are sorted and
    /// de-duplicated, and an empty iterable yields [`all`](FilterKey::all) (an
    /// empty restriction is "no sources named", i.e. every source), so the key a
    /// search binds always agrees with the filter it restricts to.
    #[cfg(test)]
    pub fn sources(ids: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let mut set: std::collections::BTreeSet<_> = std::collections::BTreeSet::new();
        for id in ids {
            set.insert(id.as_ref().to_string());
        }
        if set.is_empty() {
            FilterKey::all()
        } else {
            Self(format!(
                "source:{}",
                set.into_iter().collect::<Vec<_>>().join(",")
            ))
        }
    }

    /// The key for a checklist category restriction.
    pub fn category(category: impl AsRef<str>) -> Self {
        Self(format!("category:{}", category.as_ref()))
    }

    /// The key binding a section-continuation cursor to the section it continues.
    pub fn section(section_id: &SectionId) -> Self {
        Self(format!("section:{}", section_id.as_str()))
    }

    /// Borrow the canonical key string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The cursor-binding format version, and the marker that distinguishes a
/// `rust-docs-mcp` cursor from any other JSON a client might echo.
///
/// A token that does not carry the marker (or carries a version this build does
/// not recognize) is rejected as [`CursorError::Malformed`] rather than silently
/// reinterpreted — `plan.md` §6 "reject malformed or mismatched cursors".
const CURSOR_KIND: &str = "rmcp-cursor";
const CURSOR_VERSION: u8 = 1;

/// The structured fields a cursor binds. Serialized to the opaque token a client
/// receives; parsed and checked on resume.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CursorBinding {
    /// The format marker ([`CURSOR_KIND`]); a foreign token fails to match it.
    kind: String,
    /// The binding format version; a version this build does not know is
    /// [`CursorError::Malformed`].
    version: u8,
    /// The operation the cursor belongs to.
    op: Operation,
    /// The canonical filter key (see [`FilterKey`]).
    filter: String,
    /// The validated query this cursor's result stream was minted for, or
    /// `None` for operations that carry no query (checklist, section
    /// continuation, catalog, and command-guidance continuations). Binding the
    /// query makes a cursor that is reused after the query changes a typed
    /// [`CursorError::Mismatch`] (`INVALID_PARAMS`) instead of silently skipping
    /// the new query's top results (#[171]). It is stored as the exact
    /// validated query so the comparison is collision-free (a stable digest
    /// could, on collision, silently reintroduce the skip); the mismatch report
    /// redacts it, so the query text is never echoed through a cursor error
    /// (`#[serde(default)]` so a token minted without the field still parses).
    #[serde(default)]
    query: Option<String>,
    /// The snapshot identity the cursor was minted under.
    snapshot: String,
    /// The resume position: an item index for [`Operation::Search`] /
    /// [`Operation::Checklist`], or a byte offset into the body for
    /// [`Operation::SectionContinuation`].
    offset: usize,
}

/// An opaque, server-issued pagination cursor.
///
/// Opaque to the client: it is a token the server mints and the client echoes
/// back on the next page; the client must not construct or parse it. Its
/// structure ([`CursorBinding`]) binds the **operation**, **filter**, and
/// **snapshot identity** the page belongs to plus the resume **offset**.
///
/// A cursor is minted by [`Cursor::mint`] (which never fails) and validated by
/// [`Cursor::from_token`] / [`Cursor::verify`]: a token that is not a well-formed
/// `rust-docs-mcp` cursor of this version is [`CursorError::Malformed`], and a
/// well-formed token whose operation/filter/snapshot differ from the call it is
/// resumed against is [`CursorError::Mismatch`]. Both are typed errors — never a
/// panic and never a silent wrong page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    binding: CursorBinding,
}

/// A typed cursor failure — either a token this build cannot read, or a
/// well-formed token that does not match the call it is resumed against.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CursorError {
    /// The token is not a well-formed `rust-docs-mcp` cursor of the version this
    /// build recognizes: it is not valid JSON, carries the wrong marker, carries a
    /// version this build does not know, or has an unexpected shape.
    #[error("malformed pagination cursor: {0}")]
    Malformed(String),
    /// The token is a well-formed cursor, but its **operation**, **filter**, or
    /// **snapshot** differs from the call it is being resumed against. A cursor
    /// from a different operation/filter/snapshot cannot continue this call.
    #[error("cursor {field} mismatch: expected {expected:?}, found {found:?}")]
    Mismatch {
        /// Which bound field disagreed.
        field: MismatchField,
        /// The value the *call* expected (what the resume was checked against).
        expected: String,
        /// The value the *cursor* carried.
        found: String,
    },
}

/// Which bound field a [`CursorError::Mismatch`] reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MismatchField {
    /// The operation disagreed.
    Operation,
    /// The filter disagreed.
    Filter,
    /// The snapshot identity disagreed.
    Snapshot,
    /// The bound query disagreed: the cursor was minted for a different query
    /// (or with/without one) than the call it is being resumed against
    /// (#[171]). Reported without echoing the query text.
    Query,
}

impl MismatchField {
    /// A short, human name for use in error messages.
    fn name(&self) -> &'static str {
        match self {
            MismatchField::Operation => "operation",
            MismatchField::Filter => "filter",
            MismatchField::Snapshot => "snapshot",
            MismatchField::Query => "query",
        }
    }
}

impl fmt::Display for MismatchField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl CursorError {
    /// A [`Mismatch`](CursorError::Mismatch) on the bound query (#[171]): the
    /// cursor was minted for a different query (or with/without one) than the
    /// call it is being resumed against.
    ///
    /// The report is deliberately **non-echoing**: the query is caller-controlled
    /// and may be large or sensitive, so neither the token's comparison surface
    /// nor the mismatch's `expected`/`found` carries the query text — they carry
    /// fixed labels naming which side differs, and the actionable guidance is to
    /// start a fresh request. The comparison itself (in [`Cursor::verify`]) uses
    /// the exact stored query, so it is collision-free: a stable digest could,
    /// on a collision, silently let a changed query continue.
    fn query_mismatch() -> Self {
        CursorError::Mismatch {
            field: MismatchField::Query,
            expected: "the current query".to_string(),
            found: "the query the cursor was bound to".to_string(),
        }
    }
}

impl Cursor {
    /// Mint a cursor for `op`/`filter`/`query`/`snapshot_id` resuming at `offset`.
    /// Never fails: it only serializes a well-formed binding.
    ///
    /// `query` binds the result stream's query (#[171]) so a cursor reused after
    /// the query changes is a typed mismatch, never a silent skip. Operations
    /// that carry no query pass `None`.
    pub fn mint(
        op: Operation,
        filter: &FilterKey,
        query: Option<&str>,
        snapshot_id: &SnapshotId,
        offset: usize,
    ) -> Self {
        Cursor {
            binding: CursorBinding {
                kind: CURSOR_KIND.to_string(),
                version: CURSOR_VERSION,
                op,
                filter: filter.as_str().to_string(),
                query: query.map(str::to_string),
                snapshot: snapshot_id.as_str().to_string(),
                offset,
            },
        }
    }

    /// The opaque token the server hands to a client: the compact JSON of the
    /// binding. Total over every well-formed [`Cursor`] (our bindings always
    /// serialize), so it never panics.
    pub fn to_token(&self) -> String {
        // Our binding is always well-formed, so serialization cannot fail; the
        // `expect` documents that invariant rather than hiding a real error.
        serde_json::to_string(&self.binding)
            .expect("a well-formed CursorBinding always serializes to JSON")
    }

    /// Parse and validate a client-echoed token into a [`Cursor`].
    ///
    /// Returns [`CursorError::Malformed`] for anything that is not a well-formed
    /// `rust-docs-mcp` cursor of the current version (invalid JSON, wrong marker,
    /// an unknown version, or an unexpected shape). Never panics on any input.
    pub fn from_token(token: &str) -> Result<Self, CursorError> {
        let binding: CursorBinding =
            serde_json::from_str(token).map_err(|_| CursorError::Malformed(token.to_string()))?;
        if binding.kind != CURSOR_KIND {
            return Err(CursorError::Malformed(token.to_string()));
        }
        if binding.version != CURSOR_VERSION {
            return Err(CursorError::Malformed(format!(
                "cursor version {} is not supported (this build knows version {CURSOR_VERSION})",
                binding.version
            )));
        }
        Ok(Cursor { binding })
    }

    /// Resume this cursor against the call identified by `op`/`filter`/`query`/
    /// `snapshot_id`, returning the resume offset.
    ///
    /// The cursor must already be well-formed (call [`from_token`] first, or mint
    /// it yourself). If any bound field differs, this returns a typed
    /// [`CursorError::Mismatch`] naming the field and both values; otherwise it
    /// returns the offset. Distinct from "no more results": a mismatch is a
    /// *foreign* cursor, while an exhausted stream is simply a call whose next
    /// cursor is `None`.
    ///
    /// The bound **query** (#[171]) is checked last: a cursor minted for a
    /// different query (or with/without one) cannot continue this call. The
    /// query is compared exactly (collision-free) and reported without echoing
    /// its text ([`CursorError::query_mismatch`]). Operations that carry no query
    /// pass `None`.
    pub fn verify(
        &self,
        op: Operation,
        filter: &FilterKey,
        query: Option<&str>,
        snapshot_id: &SnapshotId,
    ) -> Result<usize, CursorError> {
        if self.binding.op != op {
            return Err(CursorError::Mismatch {
                field: MismatchField::Operation,
                expected: format!("{op:?}"),
                found: format!("{:?}", self.binding.op),
            });
        }
        if self.binding.filter != filter.as_str() {
            return Err(CursorError::Mismatch {
                field: MismatchField::Filter,
                expected: filter.as_str().to_string(),
                found: self.binding.filter.clone(),
            });
        }
        if self.binding.snapshot != snapshot_id.as_str() {
            return Err(CursorError::Mismatch {
                field: MismatchField::Snapshot,
                expected: snapshot_id.as_str().to_string(),
                found: self.binding.snapshot.clone(),
            });
        }
        // #[171]: a cursor reused after the query changed must be rejected, not
        // let to continue into the old result set and skip the new query's top
        // results. The exact stored query is compared (collision-free); the
        // report redacts the query text.
        if self.binding.query.as_deref() != query {
            return Err(CursorError::query_mismatch());
        }
        Ok(self.binding.offset)
    }

    /// The resume offset this cursor was minted with.
    pub fn offset(&self) -> usize {
        self.binding.offset
    }

    /// The operation this cursor binds.
    #[cfg(test)]
    pub fn operation(&self) -> Operation {
        self.binding.op
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_token())
    }
}

// ---------------------------------------------------------------------------
// Compact command-catalog continuations (issue #206)
// ---------------------------------------------------------------------------

/// The compact command-catalog continuation binding (issue #206).
///
/// This is [`CursorBinding`] with the snapshot identity **removed**: the
/// snapshot is already carried in the *path* of the continuation URI
/// (`rust-docs://snapshots/{snapshot}/commands`), so embedding it a second time
/// inside the token duplicated the snapshot id in a URI that must stay within
/// the 4,096-byte identifier cap
/// ([`MAX_IDENTIFIER_BYTES`](crate::mcp::protocol_error::MAX_IDENTIFIER_BYTES)).
/// The [`SnapshotId`](crate::model::SnapshotId) grammar constrains an id to a
/// non-empty URI-safe character set and imposes no length bound, so a long id
/// is admissible: the reproduction in issue #206 used a 2,007-byte id whose
/// full-form token drove the concrete continuation URI past that cap, and the
/// server advertised a link its own reader would reject.
///
/// The two shapes are mutually exclusive through `deny_unknown_fields`: a
/// full-form token carries `snapshot` and never parses as this, and this shape
/// carries no `snapshot` and never parses as full-form.
/// [`verify_catalog_cursor`] is the single reader of both: it tries this
/// compact shape first and falls back to [`Cursor`] for cursors already issued
/// in the full form, so compatibility with already-issued cursors is kept.
///
/// Same kind marker ([`CURSOR_KIND`]) and version ([`CURSOR_VERSION`]) as
/// [`CursorBinding`], and the same typed [`CursorError`]s. The snapshot check
/// is absent here because the reader checks the URI-path binding first — and
/// this shape has no snapshot field to check.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CatalogCursorBinding {
    /// The format marker ([`CURSOR_KIND`]); a foreign token fails to match it.
    kind: String,
    /// The binding format version; a version this build does not know is
    /// [`CursorError::Malformed`].
    version: u8,
    /// The operation the cursor belongs to (the command stream always mints
    /// [`Operation::Catalog`]; the field stays explicit so the shape is
    /// identical to the full form's).
    op: Operation,
    /// The canonical filter key (the command stream always mints
    /// [`FilterKey::all`]; explicit for the same reason).
    filter: String,
    /// The validated query this cursor's result stream was minted for, or
    /// `None` — the command catalog carries no query, so this is always `None`
    /// in practice. Kept in the shape so a token minted without the field
    /// still parses and a crafted one that carries a query is a typed
    /// mismatch, never a silent continuation.
    #[serde(default)]
    query: Option<String>,
    /// The resume position: an index into the catalog's key stream.
    offset: usize,
}

/// The compact command-catalog continuation cursor (issue #206).
///
/// The catalog analogue of [`Cursor`]: same marker, version, and typed errors,
/// but the snapshot binding lives entirely in the URI *path*, so the token
/// carries only the operation, filter, query, and offset — keeping the
/// advertised continuation URI small even for a long snapshot id, which the
/// id grammar admits without any length bound (see [`CatalogCursorBinding`]).
///
/// Only the command-catalog stream mints this shape: its continuations ride in
/// `?cursor=` URI components, which the identifier cap bounds. The tool-level
/// cursors (`search_docs`, `get_api_checklist`, `get_section`) never ride in
/// URIs, so they keep the full form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogCursor {
    binding: CatalogCursorBinding,
}

impl CatalogCursor {
    /// Mint a compact continuation for the command-catalog stream. Total over
    /// every well-formed input (it never fails): `offset` is the resume
    /// position in the catalog's key stream.
    pub fn mint(op: Operation, filter: &FilterKey, query: Option<&str>, offset: usize) -> Self {
        CatalogCursor {
            binding: CatalogCursorBinding {
                kind: CURSOR_KIND.to_string(),
                version: CURSOR_VERSION,
                op,
                filter: filter.as_str().to_string(),
                query: query.map(str::to_string),
                offset,
            },
        }
    }

    /// The opaque token the server hands to a client: the compact JSON of the
    /// binding. Total over every well-formed [`CatalogCursor`] (our bindings
    /// always serialize), so it never panics.
    pub fn to_token(&self) -> String {
        // Our binding is always well-formed, so serialization cannot fail; the
        // `expect` documents that invariant rather than hiding a real error.
        serde_json::to_string(&self.binding)
            .expect("a well-formed CatalogCursorBinding always serializes to JSON")
    }

    /// Parse and validate a client-echoed token into a [`CatalogCursor`].
    ///
    /// Returns [`CursorError::Malformed`] for anything that is not a
    /// well-formed *compact* `rust-docs-mcp` cursor of the current version
    /// (invalid JSON, wrong marker, an unknown version, or an unexpected
    /// shape — including the full form, which carries the `snapshot` field this
    /// shape rejects). Never panics on any input.
    pub fn from_token(token: &str) -> Result<Self, CursorError> {
        let binding: CatalogCursorBinding =
            serde_json::from_str(token).map_err(|_| CursorError::Malformed(token.to_string()))?;
        if binding.kind != CURSOR_KIND {
            return Err(CursorError::Malformed(token.to_string()));
        }
        if binding.version != CURSOR_VERSION {
            return Err(CursorError::Malformed(format!(
                "cursor version {} is not supported (this build knows version {CURSOR_VERSION})",
                binding.version
            )));
        }
        Ok(CatalogCursor { binding })
    }

    /// Resume this cursor against the command-catalog call, returning the
    /// resume offset.
    ///
    /// The cursor must already be well-formed (call [`from_token`] first, or
    /// mint it yourself). If the bound operation, filter, or query differs,
    /// this returns a typed [`CursorError::Mismatch`] naming the field; the
    /// snapshot is not bound here — the reader checks the URI-path binding
    /// first. Distinct from "no more results": a mismatch is a *foreign*
    /// cursor, while an exhausted stream is simply a call whose next cursor is
    /// `None`.
    ///
    /// The bound **query** is checked last, exactly like [`Cursor::verify`]:
    /// the command catalog carries no query, so a bound query is either absent
    /// (the norm) or a crafted anomaly; either way the exact comparison decides
    /// and the report redacts the query text ([`CursorError::query_mismatch`]).
    pub fn verify(
        &self,
        op: Operation,
        filter: &FilterKey,
        query: Option<&str>,
    ) -> Result<usize, CursorError> {
        if self.binding.op != op {
            return Err(CursorError::Mismatch {
                field: MismatchField::Operation,
                expected: format!("{op:?}"),
                found: format!("{:?}", self.binding.op),
            });
        }
        if self.binding.filter != filter.as_str() {
            return Err(CursorError::Mismatch {
                field: MismatchField::Filter,
                expected: filter.as_str().to_string(),
                found: self.binding.filter.clone(),
            });
        }
        if self.binding.query.as_deref() != query {
            return Err(CursorError::query_mismatch());
        }
        Ok(self.binding.offset)
    }
}

impl fmt::Display for CatalogCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_token())
    }
}

/// Verify an echoed command-catalog continuation token, returning the resume
/// offset (issue #206).
///
/// The `snapshot_id` argument binds the **full** shape only. The compact
/// shape carries no snapshot field: its snapshot binding is the URI *path*,
/// which the command-page reader checks before it verifies any cursor, and
/// the root catalog surface passes no cursor at all. This function sees only
/// the token, never the URI, so it cannot reject a compact token whose URI
/// names a foreign snapshot — verify compact tokens only where that path
/// binding is already established.
///
/// The token is read in either accepted shape:
///
/// * the **compact** shape ([`CatalogCursor`]) this server mints — the URI
///   path already binds the snapshot, so the token carries no snapshot field;
/// * the **full** shape ([`Cursor`]) of cursors issued before the compact form
///   — the token carries its own snapshot binding, which is checked here
///   against `snapshot_id`.
///
/// The shapes are mutually exclusive (`deny_unknown_fields`), so the read is
/// unambiguous: a compact token that parses is authoritative — a compact
/// token bound to a different operation, filter, or query is a typed
/// [`CursorError::Mismatch`], never reinterpreted as full-form garbage.
/// Anything that is not compact falls back to the full form, and a token that
/// is neither is [`CursorError::Malformed`]. Both shapes bind the same
/// operation ([`Operation::Catalog`]), filter ([`FilterKey::all`]), and
/// absence of a query, so the two discovery surfaces and the reader can never
/// drift apart.
pub fn verify_catalog_cursor(token: &str, snapshot_id: &SnapshotId) -> Result<usize, CursorError> {
    match CatalogCursor::from_token(token) {
        Ok(cursor) => cursor.verify(Operation::Catalog, &FilterKey::all(), None),
        Err(_) => {
            // Not the compact shape (or not readable at all): fall back to the
            // full form, which additionally binds the snapshot identity in the
            // token itself.
            let cursor = Cursor::from_token(token)?;
            cursor.verify(Operation::Catalog, &FilterKey::all(), None, snapshot_id)
        }
    }
}

// ---------------------------------------------------------------------------
// Task [037] AC1: the 32 KiB cap, measured on the real serialized page
// ---------------------------------------------------------------------------

/// An item the [`paginate_items`] layer can paginate.
///
/// Each variant serializes to a stable, compact JSON object:
/// * [`Item::Hit`] wraps a [`crate::search::Hit`] (the `search_docs` stream),
/// * [`Item::Checklist`] wraps a [`crate::model::ChecklistEntry`]
///   (`get_api_checklist`),
/// * [`Item::Section`] wraps a [`crate::reads::SectionRead`] (the `get_section`
///   stream, already split so a clipped example is never concealed — see
///   [`clip_body`]).
///
/// The two large variants are boxed: a `SectionRead` can carry a section body
/// up to the response cap, so holding it unboxed would make every `Vec<Item>
///` page buffer as large as the biggest section. Boxing keeps the enum
/// pointer-sized per slot without adding a body copy — the bodies are already
/// heap-allocated — and the accessor arms auto-deref through the `Box`.
///
/// `Item` is the type the shared seam is parameterized over, so one
/// [`paginate_items`] serves all three streams ([034] hits, [036] checklist
/// entries, [036] section continuations) and the command catalog ([039]+).
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// A `search_docs` hit.
    Hit(Hit),
    /// A `get_api_checklist` entry.
    Checklist(Box<ChecklistEntry>),
    /// A `get_section` read (one part of a possibly split section).
    Section(Box<SectionRead>),
}

impl Item {
    /// The item's compact JSON object, as the server would embed it in a page.
    ///
    /// Each variant is projected to a small, dedicated `Serialize` struct rather
    /// than requiring the source type to derive `Serialize`: the [034] [`Hit`] and
    /// the [036] [`SectionRead`] are internal read types, and widening them (or
    /// pulling [`Token`](crate::search::Token) into `Serialize`) would touch
    /// other milestones' contracts. A checklist [`ChecklistEntry`] is already
    /// `Serialize`, so it serializes directly. The projection carries exactly the
    /// fields a `search_docs` / `get_api_checklist` / `get_section` page must
    /// send, so the cap is measured on the real, escaping-and-metadata-bearing
    /// bytes.
    fn to_value(&self) -> serde_json::Value {
        match self {
            Item::Hit(h) => serde_json::to_value(HitValue {
                section_id: h.section_id.as_str().to_string(),
                score: h.score,
            })
            .expect("a projected Hit always serializes"),
            Item::Checklist(e) => {
                serde_json::to_value(e.as_ref()).expect("a ChecklistEntry always serializes")
            }
            Item::Section(s) => {
                let sec = &s.section;
                serde_json::to_value(SectionValue {
                    section_id: sec.id.as_str().to_string(),
                    source_id: sec.source_id.as_str().to_string(),
                    doc_title: sec.doc_title.clone(),
                    heading_path: sec.heading_path.clone(),
                    body: sec.body.clone(),
                    snapshot_id: s.snapshot_id.as_str().to_string(),
                })
                .expect("a projected SectionRead always serializes")
            }
        }
    }
}

/// The compact JSON projection of a [`crate::search::Hit`] for the page cap
/// measurement — the retrievable identity plus the ranking score. A dedicated
/// struct keeps the [034] [`Hit`] (and, transitively, [`Token`]) free of a
/// `Serialize` obligation.
#[derive(Serialize)]
struct HitValue {
    /// The retrievable section identity the hit resolves to.
    section_id: String,
    /// The deterministic BM25 score that ranks the hit.
    score: f64,
}

/// The compact JSON projection of a [`crate::reads::SectionRead`] for the page
/// cap measurement: the retrievable identity, the heading breadcrumb, the
/// Markdown body (the bulk the cap bounds and clips), and the snapshot identity.
///
/// This is a *projection* of the read, not the whole read — it carries exactly
/// the fields a `get_section` page must send, so the cap is measured on the real
/// escaping-and-metadata-bearing bytes without widening the [036] read's own type
/// to be `Serialize` (its [`crate::provenance::SourceFreshness`] is not
/// `Serialize`, and the read is a pure value a caller may hold by reference).
#[derive(Serialize)]
struct SectionValue {
    /// The section's identity.
    section_id: String,
    /// The source the section belongs to.
    source_id: String,
    /// The document title.
    doc_title: String,
    /// The heading breadcrumb, most-to-least specific.
    heading_path: Vec<String>,
    /// The Markdown body — the bulk the cap bounds and clips.
    body: String,
    /// The snapshot the read was served under.
    snapshot_id: String,
}

/// The exact JSON the server sends for a page — the object whose *byte length* is
/// the AC1 measurement. Every field a client needs to resume counts: the snapshot
/// identity, the operation, the returned count, the truncation flag, whether the
/// next item is too large to fit, the next cursor, and each item in full.
#[derive(Serialize)]
struct SerializedPage {
    snapshot_id: String,
    operation: Operation,
    returned: usize,
    truncated: bool,
    next_item_oversized: bool,
    next_cursor: Option<String>,
    items: Vec<serde_json::Value>,
}

/// A single, cap-bounded page of an item stream.
///
/// A page holds at most the items that keep the *complete serialized* response
/// within [`MAX_RESPONSE_BYTES`], and always carries the metadata a client needs
/// to resume: the snapshot identity it was served under, the operation it belongs
/// to, whether it was clipped, whether the next item is too large to fit (and so
/// must be clipped via [`clip_body`]), and the next cursor.
#[derive(Clone, Debug, PartialEq)]
pub struct ResponsePage {
    /// The snapshot the page was served under (provenance for the resume).
    pub snapshot_id: String,
    /// The operation this page belongs to.
    pub operation: Operation,
    /// Offset of the first item, for transports that must fit a smaller prefix.
    pub(crate) start_offset: usize,
    /// The items returned on this page (each fits within the cap).
    pub items: Vec<Item>,
    /// The number of items returned (`== items.len()`).
    pub returned: usize,
    /// Whether more items follow that this page did not return.
    pub truncated: bool,
    /// Whether the *next* item, on its own, exceeds the cap and must be clipped
    /// via [`clip_body`] rather than returned whole. Distinct from
    /// [`truncated`](ResponsePage::truncated): a page can be truncated with a
    /// fittable next item, or empty with an oversized next item.
    pub next_item_oversized: bool,
    /// The cursor to resume this exact stream (operation/filter/snapshot), or
    /// `None` when this page is the last.
    pub next_cursor: Option<String>,
}

impl ResponsePage {
    /// The **complete serialized size** of this page in bytes — the measurement
    /// AC1 enforces: every page this module produces is `<= MAX_RESPONSE_BYTES`.
    #[cfg(test)]
    pub fn serialized_bytes(&self) -> usize {
        serialized_page_bytes(
            self.operation,
            &self.snapshot_id,
            &self.items,
            self.truncated,
            self.next_item_oversized,
            self.next_cursor.as_deref(),
        )
    }
}

/// The exact serialized byte length of a page that holds `items`, measured the
/// way AC1 requires — over the whole JSON the server would send, including the
/// metadata envelope (snapshot identity, operation, counts, truncation flag,
/// the oversized-next-item flag) and any next cursor.
fn serialized_page_bytes(
    op: Operation,
    snapshot_id: &str,
    items: &[Item],
    truncated: bool,
    next_item_oversized: bool,
    next_cursor: Option<&str>,
) -> usize {
    let page = SerializedPage {
        snapshot_id: snapshot_id.to_string(),
        operation: op,
        returned: items.len(),
        truncated,
        next_item_oversized,
        next_cursor: next_cursor.map(str::to_string),
        items: items.iter().map(Item::to_value).collect(),
    };
    // Our items always serialize; on the (impossible) failure, assume the page is
    // over the cap so the caller never lets an unmeasured page through.
    serde_json::to_vec(&page)
        .map(|bytes| bytes.len())
        .unwrap_or(MAX_RESPONSE_BYTES + 1)
}

/// Paginate `items` into a cap-bounded [`ResponsePage`] for `op`/`filter`/
/// `snapshot_id`, resuming after the `cursor` (or from the start when `cursor` is
/// `None`). This is the single seam shared by `search_docs`, `get_api_checklist`,
/// and section continuations.
///
/// The page is bounded on two counts a client cannot bypass:
/// * a **limit** — the requested item count, defaulting to
///   [`DEFAULT_HIT_LIMIT`] and clamped to [`MAX_HIT_LIMIT`] (`0` yields an empty
///   page, any request above the cap is clamped to the cap);
/// * the **byte cap** — the page stops adding items once the *complete
///   serialized* page would exceed [`MAX_RESPONSE_BYTES`].
///
/// A non-empty, non-final page returns a [`next_cursor`](ResponsePage::next_cursor)
/// bound to this exact operation/filter/snapshot, resuming after the last returned
/// item; a final page returns `None`.
///
/// When the *next* item would not fit on its own, the page stops short of it and
/// sets [`next_item_oversized`](ResponsePage::next_item_oversized): the item is
/// **not** returned and **not** silently truncated — the caller serves it across
/// continuations via [`clip_body`], which is the "paginate/clip rather than
/// silently truncate" rule of AC1.
///
/// `cursor` must be a token this layer minted (or `None` for the first page): a
/// well-formed token for a **different** operation/filter/snapshot is a typed
/// [`CursorError::Mismatch`], and a malformed token is [`CursorError::Malformed`]
/// — never a panic, never a wrong page.
pub fn paginate_items(
    op: Operation,
    filter: &FilterKey,
    query: Option<&str>,
    snapshot_id: &SnapshotId,
    items: &[Item],
    limit: Option<usize>,
    cursor: Option<&str>,
) -> Result<ResponsePage, CursorError> {
    // AC2: resolve the resume cursor (rejecting a foreign/malformed one) to its
    // offset. `None` is the first page (offset 0). The bound query (#[171]) is
    // threaded through so a cursor reused after the query changed is a typed
    // `MismatchField::Query` mismatch, not a silent skip of the new query's top
    // results; query-less operations pass `None`.
    let start = match cursor {
        None => 0,
        Some(token) => {
            let c = Cursor::from_token(token)?;
            c.verify(op, filter, query, snapshot_id)?
        }
    };

    let remaining = items.get(start..).unwrap_or(&[]);
    // Effective item count: default to five, clamp to [0, 20] via the shared
    // [`clamp_query_limit`] so this layer and the [038] `search_docs` request
    // agree on the rule. A request of 0 yields an empty page; a request above
    // the cap is clamped to the cap.
    let count_limit = clamp_query_limit(limit);

    // Greedily fill up to `count_limit` items, stopping when the next item would
    // push the *complete serialized* page over the cap.
    let mut chosen: Vec<Item> = Vec::with_capacity(count_limit.min(remaining.len()));
    let mut k = 0;
    while k < remaining.len() && chosen.len() < count_limit {
        let would_truncate = (k + 1) < remaining.len();
        let next_cursor = if would_truncate {
            Some(Cursor::mint(op, filter, query, snapshot_id, start + k + 1).to_token())
        } else {
            None
        };
        let mut candidate = chosen.clone();
        candidate.push(remaining[k].clone());
        // The cap gate measures the candidate with the largest flag spelling
        // (`"false"` out-serializes `"true"`), so a candidate that passes here
        // also passes once the final page's `next_item_oversized` is filled in.
        if serialized_page_bytes(
            op,
            snapshot_id.as_str(),
            &candidate,
            would_truncate,
            false,
            next_cursor.as_deref(),
        ) > MAX_RESPONSE_BYTES
        {
            break; // this item would exceed the cap; stop here
        }
        chosen = candidate;
        k += 1;
    }

    let truncated = k < remaining.len();
    let next_cursor = if truncated {
        Some(Cursor::mint(op, filter, query, snapshot_id, start + k).to_token())
    } else {
        None
    };
    // Is the very next item, alone, too large to fit? If so, the caller clips it
    // via `clip_body` (AC1: paginate/clip, never silently truncate).
    let next_item_oversized = if truncated {
        let single = [remaining[k].clone()];
        let single_cursor =
            Some(Cursor::mint(op, filter, query, snapshot_id, start + k + 1).to_token());
        serialized_page_bytes(
            op,
            snapshot_id.as_str(),
            &single,
            true,
            false,
            single_cursor.as_deref(),
        ) > MAX_RESPONSE_BYTES
    } else {
        false
    };

    let returned = chosen.len();
    Ok(ResponsePage {
        snapshot_id: snapshot_id.as_str().to_string(),
        operation: op,
        start_offset: start,
        items: chosen,
        returned,
        truncated,
        next_item_oversized,
        next_cursor,
    })
}

// ---------------------------------------------------------------------------
// Task [037] AC1/AC2: clip an over-cap body, carrying the remainder
// ---------------------------------------------------------------------------

/// The first page of a body that is too large for one response: the leading
/// `body` that fits under the cap, plus a continuation that carries the remainder.
///
/// `truncated` is `true` with a [`next`](BodyPart::next) cursor exactly when a
/// remainder follows; resuming that cursor (slicing the body from the cursor's
/// offset and clipping again) yields the rest, and the concatenation of every
/// part is the original body. This is the "a split section must not conceal a
/// clipped example; the next part must carry the remainder" rule
/// (`plan.md` §6): a clipped example is never lost, and the continuation is bound
/// to the section's operation/filter/snapshot so a continuation from another
/// section/snapshot is rejected by [`Cursor::verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyPart {
    /// The body returned on this part (bounded so its complete serialized size
    /// stays within the cap).
    pub body: String,
    /// Whether a remainder follows.
    pub truncated: bool,
    /// The continuation carrying the remainder (a cursor whose offset is the byte
    /// position of the remainder within the original body), or `None` when this
    /// part is the last.
    pub next: Option<Cursor>,
}

impl BodyPart {
    /// The complete serialized size of this body part (body + the continuation
    /// cursor + a small envelope) — the measurement the cap applies to.
    pub fn serialized_size(&self) -> usize {
        let page = SerializedBodyPart {
            body: self.body.clone(),
            truncated: self.truncated,
            next_cursor: self.next.as_ref().map(Cursor::to_token),
        };
        serde_json::to_vec(&page)
            .map(|b| b.len())
            .unwrap_or(MAX_RESPONSE_BYTES + 1)
    }
}

#[derive(Serialize)]
struct SerializedBodyPart {
    body: String,
    truncated: bool,
    next_cursor: Option<String>,
}

/// Clip `body` into its first cap-bounded part, returning a continuation that
/// carries the remainder when there is one.
///
/// The cut is on a **character boundary** (never splitting a multi-byte UTF-8
/// code point), and the returned body is bounded so the part's *complete
/// serialized* size — the JSON the server would actually send, **including JSON
/// escaping** — stays within the cap. Because escaping *expands* a body (a
/// backslash or quote becomes `\\`/`\\"`, a control character becomes `\\uXXXX`),
/// the cut is chosen on the *emitted* size, not the raw byte length: a body
/// dense in escapable characters is shrunk until its serialized part fits, so an
/// escaping-dense body can never push the cap past [`MAX_RESPONSE_BYTES`] even
/// though its raw length is a fraction of the cap. (This is the F-037-1 fix:
/// a fixed raw-byte reserve was unsafe because `\\`/`\"`/`\\uXXXX` can
/// multiply the emitted size well past the reserved room.)
///
/// When a remainder exists, `next` is a cursor bound to `op`/`filter`/
/// `snapshot_id` whose offset is the byte position of the remainder; resuming it
/// re-clips the tail. Total: any body — empty, single-line, multi-line,
/// multi-byte, or escaping-dense — clips without panicking.
pub fn clip_body(
    body: &str,
    op: Operation,
    filter: &FilterKey,
    snapshot_id: &SnapshotId,
) -> BodyPart {
    // If the whole body fits within the cap with no continuation, return it
    // whole. This is the only path that returns a non-truncated part.
    let whole = BodyPart {
        body: body.to_string(),
        truncated: false,
        next: None,
    };
    if whole.serialized_size() <= MAX_RESPONSE_BYTES {
        return whole;
    }

    // The body is too large on its complete *serialized*, escaped bytes to send
    // whole. Find the largest character boundary `cut` such that a part holding
    // `body[..cut]` with its continuation cursor stays within the cap. A
    // serialized body size is monotone non-decreasing in the prefix length
    // (escaping is position-independent, and a longer prefix never shortens the
    // token), so the largest fitting `cut` is found by a binary search over the
    // byte range; each probe snaps down to a character boundary, so a multi-byte
    // code point is never split. When the region between `lo` and `hi` collapses
    // to a single code point wider than the search gap, the snapped probe returns
    // `lo` and the search would stall, so it steps to that code point's end
    // instead — the loop always advances. The empty part (`lo`) always fits and
    // the whole body (`hi`) never does: the two sentinels the search closes on.
    let mut lo = 0usize;
    let mut hi = body.len();
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let probe = char_boundary_at_or_below(body, mid);
        if probe == lo {
            // The region `(lo, hi)` holds at most one code point wider than the
            // gap; step to that code point's end so the boundary advances and a
            // multi-byte run can never stall the search.
            let end = next_char_boundary(body, lo);
            if end >= hi {
                break;
            }
            if body_part_fits(body, end, op, filter, snapshot_id) {
                lo = end;
            } else {
                hi = end;
            }
        } else if body_part_fits(body, probe, op, filter, snapshot_id) {
            lo = probe;
        } else {
            hi = probe;
        }
    }
    let mut cut = lo;
    // Forward progress: for the 32 KiB cap the first code point always fits, so
    // this never fires; it keeps the continuation from looping on a body whose
    // smallest part would still overflow a (hypothetically) tiny cap.
    if cut == 0 {
        cut = next_char_boundary(body, 0);
    }
    BodyPart {
        body: body[..cut].to_string(),
        truncated: true,
        // A section continuation carries no query (#[171]: only the `Search`
        // operation binds one), so the binding is `None`.
        next: Some(Cursor::mint(op, filter, None, snapshot_id, cut)),
    }
}

/// Whether a part holding `body[..cut]` plus its continuation cursor stays within
/// the response cap, measured on the part's *complete serialized* (escaped) bytes
/// — the AC1 measurement. `cut` must be a character boundary of `body`; the probe
/// that feeds it ([`char_boundary_at_or_below`]) guarantees that, so the slice
/// never splits a code point.
fn body_part_fits(
    body: &str,
    cut: usize,
    op: Operation,
    filter: &FilterKey,
    snapshot_id: &SnapshotId,
) -> bool {
    let part = BodyPart {
        body: body[..cut].to_string(),
        truncated: true,
        next: Some(Cursor::mint(op, filter, None, snapshot_id, cut)),
    };
    part.serialized_size() <= MAX_RESPONSE_BYTES
}

/// The largest index `<= max` that is a character boundary of `s`.
///
/// Total: walks back from `max` to the nearest char boundary (`0` is always one),
/// so it never returns a position that would split a multi-byte code point.
fn char_boundary_at_or_below(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// The character boundary after `from` (a byte offset that is itself a character
/// boundary): `from` plus the length of the following code point, or `s.len()`
/// when `from` is already the end. `from` must be a char boundary.
fn next_char_boundary(s: &str, from: usize) -> usize {
    from + s
        .get(from..)
        .and_then(|rest| rest.chars().next())
        .map_or(0, |c| c.len_utf8())
}

// ---------------------------------------------------------------------------
// Tests: total, pure, offline. No upstream, no real-client/agent trial.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SchemaVersion, SectionBuilder, SourceId, Url};
    use crate::provenance::{Instant, SourceFreshness, StaleThreshold};

    // The tests build real read types -- a [`Hit`], a real
    // [`ChecklistEntry`], and a [`SectionRead`] assembled through the
    // [`SectionBuilder`] -- so the pagination contract is asserted against the
    // exact types the [034]/[036] read types produce. A "thin" section carries
    // a small Markdown body; a "huge" one overflows the cap.
    //
    // Tests are organized by acceptance criterion; the cursor is verified against
    // a `MismatchField`, and each page is verified to stay within the cap.
    fn snap(id: &str) -> SnapshotId {
        SnapshotId::new(id).expect("a uri-safe snapshot id builds")
    }

    /// Build a well-formed section id under a fixed test source, from a
    /// URI-safe `label` used as the chapter path (the [036]/[007] grammar).
    fn section(label: &str) -> SectionId {
        SectionId::derive(
            &SourceId::new("cargo").expect("a registry id builds"),
            label,
            None,
            None,
        )
        .expect("a well-formed section id")
    }

    fn hit(label: &str, score: f64) -> Hit {
        Hit {
            section_id: section(label),
            score,
        }
    }

    fn entry(label: &str, category: &str) -> ChecklistEntry {
        ChecklistEntry {
            code: label.to_string(),
            title: format!("title for {label}"),
            category: category.to_string(),
            location: format!("{category}#{label}"),
            explanation_sections: vec![section("about")],
        }
    }

    /// A complete section read carrying the given Markdown `body` under
    /// `snapshot_id`, built through the real [`SectionBuilder`] so its `Section`
    /// has a consistent identity and content hash, and the freshness is the
    /// honest "unknown" verdict.
    fn read(label: &str, body: &str, snapshot_id: &str) -> SectionRead {
        let section = SectionBuilder::new(
            SourceId::new("cargo").expect("a registry id builds"),
            "Test doc",
            label,
            Url::new("https://doc.rust-lang.org/cargo/").expect("a valid URL"),
            body.to_string(),
        )
        .build()
        .expect("a well-formed section builds");
        SectionRead {
            section,
            snapshot_id: snap(snapshot_id),
            schema_version: SchemaVersion::V1,
            freshness: SourceFreshness {
                as_of: Instant::parse("2026-10-30T00:00:00Z").expect("a valid instant"),
                last_checked: None,
                threshold: StaleThreshold::default(),
                stale: None,
            },
        }
    }

    // --- AC2: the cursor binds operation / filter / snapshot --------------

    #[test]
    fn a_cursor_round_trips_through_its_token() {
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap-a"),
            7,
        );
        let token = c.to_token();
        let back = Cursor::from_token(&token).expect("a minted token is well-formed");
        assert_eq!(back, c, "mint -> token -> parse must be identity");
        assert!(
            token.contains(CURSOR_KIND),
            "the token carries the marker: {token}"
        );
        assert_eq!(c.offset(), 7);
        assert_eq!(c.operation(), Operation::Search);
    }

    #[test]
    fn a_matching_cursor_verifies_to_its_offset() {
        let c = Cursor::mint(
            Operation::Checklist,
            &FilterKey::category("Error Handling"),
            None,
            &snap("snap-b"),
            3,
        );
        let offset = c
            .verify(
                Operation::Checklist,
                &FilterKey::category("Error Handling"),
                None,
                &snap("snap-b"),
            )
            .expect("an identical binding verifies");
        assert_eq!(offset, 3);
    }

    #[test]
    fn a_cursor_from_a_different_operation_is_a_mismatch() {
        let c = Cursor::mint(Operation::Search, &FilterKey::all(), None, &snap("snap"), 1);
        let err = c
            .verify(Operation::Checklist, &FilterKey::all(), None, &snap("snap"))
            .expect_err("a search cursor cannot resume a checklist call");
        assert_eq!(
            err,
            CursorError::Mismatch {
                field: MismatchField::Operation,
                expected: "Checklist".to_string(),
                found: "Search".to_string(),
            }
        );
    }

    #[test]
    fn a_cursor_from_a_different_filter_is_a_mismatch() {
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::source("cargo"),
            None,
            &snap("snap"),
            1,
        );
        let err = c
            .verify(
                Operation::Search,
                &FilterKey::source("clippy"),
                None,
                &snap("snap"),
            )
            .expect_err("a cargo-filtered cursor cannot resume a clippy call");
        match err {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Filter),
            other => panic!("expected a filter mismatch, got {other:?}"),
        }
    }

    #[test]
    fn a_cursor_from_a_different_snapshot_is_a_mismatch() {
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap-a"),
            1,
        );
        let err = c
            .verify(Operation::Search, &FilterKey::all(), None, &snap("snap-b"))
            .expect_err("a cursor from another snapshot cannot resume this one");
        match err {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Snapshot),
            other => panic!("expected a snapshot mismatch, got {other:?}"),
        }
    }

    // --- issue #206: the compact command-catalog continuation ---------------
    //
    // The catalog's continuation URI embeds the token in a `?cursor=`
    // component that must stay within the identifier cap, so the catalog mints
    // a compact shape whose binding lives in the URI path instead of the
    // token. These tests pin the compact shape, its mutual exclusivity with
    // the full form, and the dual-parse reader both shapes go through.

    #[test]
    fn a_compact_catalog_cursor_round_trips_and_drops_the_snapshot() {
        let c = CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), None, 7);
        let token = c.to_token();
        let back = CatalogCursor::from_token(&token).expect("a minted token is well-formed");
        assert_eq!(back, c, "mint -> token -> parse must be identity");
        assert!(
            token.contains(CURSOR_KIND),
            "the token carries the marker: {token}"
        );
        assert!(
            !token.contains("snapshot"),
            "the compact token carries no snapshot field: {token}"
        );
        // The offset rides back out through `verify`, the only reader-facing
        // accessor: a cursor that verifies against its own binding resumes at
        // the offset it was minted with.
        assert_eq!(
            c.verify(Operation::Catalog, &FilterKey::all(), None)
                .expect("the minted binding verifies against itself"),
            7,
            "the minted cursor resumes at its minted offset"
        );
        // The compact token is strictly smaller than the full form for the
        // same binding — the size the URI cap has to absorb.
        let full = Cursor::mint(
            Operation::Catalog,
            &FilterKey::all(),
            None,
            &snap("snap-a"),
            7,
        );
        assert!(
            token.len() < full.to_token().len(),
            "the compact token ({}) is smaller than the full one ({})",
            token.len(),
            full.to_token().len()
        );
    }

    #[test]
    fn a_compact_cursor_verifies_to_its_offset() {
        let c = CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), None, 3);
        let offset = c
            .verify(Operation::Catalog, &FilterKey::all(), None)
            .expect("an identical binding verifies");
        assert_eq!(offset, 3);
    }

    #[test]
    fn the_compact_and_full_shapes_are_mutually_exclusive() {
        // A full-form token carries `snapshot`, which the compact shape
        // rejects (deny_unknown_fields) — and vice versa.
        let full = Cursor::mint(
            Operation::Catalog,
            &FilterKey::all(),
            None,
            &snap("snap-a"),
            1,
        );
        let compact = CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), None, 1);
        let full_token = full.to_token();
        let compact_token = compact.to_token();
        assert!(
            matches!(
                CatalogCursor::from_token(&full_token),
                Err(CursorError::Malformed(_))
            ),
            "the full form never parses as compact"
        );
        assert!(
            matches!(
                Cursor::from_token(&compact_token),
                Err(CursorError::Malformed(_))
            ),
            "the compact form never parses as full"
        );
    }

    #[test]
    fn verify_catalog_cursor_reads_both_shapes_and_rejects_foreign_ones() {
        let sid = snap("snap-a");

        // The compact shape verifies against the catalog binding.
        let compact = CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), None, 5);
        assert_eq!(
            verify_catalog_cursor(&compact.to_token(), &sid).expect("compact verifies"),
            5
        );

        // The full shape (already-issued cursors) still verifies.
        let full = Cursor::mint(Operation::Catalog, &FilterKey::all(), None, &sid, 9);
        assert_eq!(
            verify_catalog_cursor(&full.to_token(), &sid).expect("full verifies"),
            9
        );

        // A full-form token from another snapshot is a snapshot mismatch.
        let foreign = Cursor::mint(
            Operation::Catalog,
            &FilterKey::all(),
            None,
            &snap("snap-b"),
            9,
        );
        match verify_catalog_cursor(&foreign.to_token(), &sid)
            .expect_err("a foreign-snapshot full cursor cannot resume this one")
        {
            CursorError::Mismatch { field, .. } => {
                assert_eq!(field, MismatchField::Snapshot)
            }
            other => panic!("expected a snapshot mismatch, got {other:?}"),
        }

        // A compact token from another operation is an operation mismatch —
        // reported directly, never reinterpreted as full-form garbage.
        let wrong_op = CatalogCursor::mint(Operation::Search, &FilterKey::all(), None, 5);
        match verify_catalog_cursor(&wrong_op.to_token(), &sid)
            .expect_err("a wrong-op compact cursor cannot resume the catalog")
        {
            CursorError::Mismatch { field, .. } => {
                assert_eq!(field, MismatchField::Operation)
            }
            other => panic!("expected an operation mismatch, got {other:?}"),
        }

        // A compact token from another filter is a filter mismatch.
        let wrong_filter =
            CatalogCursor::mint(Operation::Catalog, &FilterKey::source("cargo"), None, 5);
        match verify_catalog_cursor(&wrong_filter.to_token(), &sid)
            .expect_err("a wrong-filter compact cursor cannot resume the catalog")
        {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Filter),
            other => panic!("expected a filter mismatch, got {other:?}"),
        }

        // Garbage is neither shape: a full-parse Malformed, never a panic.
        match verify_catalog_cursor("not-a-cursor", &sid).expect_err("garbage is rejected") {
            CursorError::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn a_compact_cursor_bound_to_a_query_is_a_query_mismatch() {
        // The command catalog carries no query; a crafted compact token that
        // carries one is a typed mismatch, never a silent continuation.
        let c = CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), Some("q"), 5);
        match c
            .verify(Operation::Catalog, &FilterKey::all(), None)
            .expect_err("a query-bound compact cursor cannot resume the catalog")
        {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Query),
            other => panic!("expected a query mismatch, got {other:?}"),
        }
    }

    // --- #[171]: the cursor binds the exact validated query ---------------
    //
    // A cursor minted for one query must not resume a call whose query changed:
    // the new query's top results would otherwise be silently skipped. The query
    // is bound as its exact string (not a digest, which could collide on a
    // normalization-equivalent pair) and the mismatch report never echoes the
    // query text.

    #[test]
    fn query_binding_a_changed_query_is_a_mismatch() {
        // AC1: a cursor minted for "cargo" cannot resume a "rustup" call.
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            Some("cargo"),
            &snap("snap"),
            1,
        );
        let err = c
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("rustup"),
                &snap("snap"),
            )
            .expect_err("a cursor from a different query cannot resume this call");
        assert_eq!(
            err,
            CursorError::query_mismatch(),
            "a changed query is a typed query mismatch"
        );
    }

    #[test]
    fn query_binding_an_identical_query_resumes_losslessly() {
        // AC2: the same op/filter/query/snapshot resumes at its bound offset.
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            Some("cargo"),
            &snap("snap"),
            4,
        );
        let offset = c
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("cargo"),
                &snap("snap"),
            )
            .expect("an identical call resumes its bound cursor");
        assert_eq!(offset, 4, "the resume returns the minted offset");
    }

    #[test]
    fn query_binding_mismatch_does_not_echo_the_query_text() {
        // AC1/AC4: the mismatch is actionable but never carries the
        // caller-controlled query text (which may be large or sensitive).
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            Some("the-caller-controlled-secret-query-xyz"),
            &snap("snap"),
            1,
        );
        let err = c
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("another-distinct-query"),
                &snap("snap"),
            )
            .expect_err("a changed query is a mismatch");
        let rendered = format!("{err:?}");
        assert!(
            !rendered.contains("the-caller-controlled-secret-query-xyz"),
            "the bound query text must not leak into the mismatch: {rendered}"
        );
        assert!(
            !rendered.contains("another-distinct-query"),
            "the current query text must not leak into the mismatch: {rendered}"
        );
    }

    #[test]
    fn query_binding_a_none_query_is_distinct_from_a_some_query() {
        // A query-less cursor (a section/catalog/checklist continuation) must not
        // be resumed against a call that carries a query, and vice versa.
        let queryless = Cursor::mint(Operation::Search, &FilterKey::all(), None, &snap("snap"), 1);
        let err = queryless
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("cargo"),
                &snap("snap"),
            )
            .expect_err("a query-less cursor cannot resume a query-bearing call");
        assert_eq!(
            err,
            CursorError::query_mismatch(),
            "a None-vs-Some query difference is a query mismatch"
        );
    }

    #[test]
    fn query_binding_source_operation_and_snapshot_still_enforced() {
        // AC3: adding the query binding must not weaken the existing bindings.
        // With an identical query, a source/operation/snapshot difference is
        // still rejected on its own field (before the query check).
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::source("cargo"),
            Some("q"),
            &snap("snap-a"),
            1,
        );
        // Source differs (same query) -> a filter mismatch.
        let filter_err = c
            .verify(
                Operation::Search,
                &FilterKey::source("clippy"),
                Some("q"),
                &snap("snap-a"),
            )
            .expect_err("a source change is a filter mismatch");
        match filter_err {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Filter),
            other => panic!("expected a filter mismatch, got {other:?}"),
        }
        // Operation differs (same query, same source) -> an operation mismatch.
        let op_err = c
            .verify(
                Operation::Checklist,
                &FilterKey::source("cargo"),
                Some("q"),
                &snap("snap-a"),
            )
            .expect_err("an operation change is an operation mismatch");
        match op_err {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Operation),
            other => panic!("expected an operation mismatch, got {other:?}"),
        }
        // Snapshot differs (same query, same source, same op) -> a snapshot mismatch.
        let snap_err = c
            .verify(
                Operation::Search,
                &FilterKey::source("cargo"),
                Some("q"),
                &snap("snap-b"),
            )
            .expect_err("a snapshot change is a snapshot mismatch");
        match snap_err {
            CursorError::Mismatch { field, .. } => assert_eq!(field, MismatchField::Snapshot),
            other => panic!("expected a snapshot mismatch, got {other:?}"),
        }
    }

    #[test]
    fn query_binding_a_unicode_query_is_bound_exactly() {
        // AC4: a Unicode query binds by its exact string; an identical Unicode
        // query resumes, a differently-encoded one is a mismatch.
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            Some("caf\u{00e9}"),
            &snap("snap"),
            2,
        );
        assert_eq!(
            c.verify(
                Operation::Search,
                &FilterKey::all(),
                Some("caf\u{00e9}"),
                &snap("snap")
            )
            .expect("an identical Unicode query resumes"),
            2
        );
        let err = c
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("cafe"),
                &snap("snap"),
            )
            .expect_err("a differently-encoded Unicode query is a mismatch");
        assert_eq!(err, CursorError::query_mismatch());
    }

    #[test]
    fn query_binding_treats_normalization_forms_as_distinct() {
        // AC4: the binding is an exact string compare (no NFC/NFD normalization,
        // no trimming), so two byte-different but visually similar queries are
        // distinct cursors. This is deliberate: a digest could collide on a
        // normalization-equivalent pair and silently reintroduce the skip.
        //
        // Composed `e-acute` (U+00E9) vs decomposed `e` + combining acute
        // (U+0301) are normalization-equivalent but byte-different, so a mismatch.
        let composed = "caf\u{00e9}";
        let decomposed = "caf\u{0065}\u{0301}";
        assert_ne!(
            composed, decomposed,
            "precondition: the two forms differ in bytes"
        );
        let c = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            Some(composed),
            &snap("snap"),
            1,
        );
        let err = c
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some(decomposed),
                &snap("snap"),
            )
            .expect_err("normalization-equivalent-but-distinct bytes are a mismatch");
        assert_eq!(err, CursorError::query_mismatch());

        // A trailing space is also significant (no whitespace normalization).
        let space = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            Some("cargo"),
            &snap("snap"),
            1,
        );
        let space_err = space
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("cargo "),
                &snap("snap"),
            )
            .expect_err("a trailing space changes the bound query");
        assert_eq!(space_err, CursorError::query_mismatch());
    }

    #[test]
    fn query_binding_a_malformed_cursor_is_rejected_with_a_query() {
        // AC4: a malformed token is still rejected even when a query is supplied
        // (the malformed check runs first, in `from_token`, before verify).
        let err = Cursor::from_token("not-a-cursor")
            .map(|c| {
                c.verify(
                    Operation::Search,
                    &FilterKey::all(),
                    Some("cargo"),
                    &snap("snap"),
                )
            })
            .expect_err("a malformed token never parses");
        assert!(matches!(err, CursorError::Malformed(_)));
    }

    #[test]
    fn query_binding_a_token_omitting_the_query_field_still_parses() {
        // F-1 (#[171]): the `query` field carries `#[serde(default)]`, so a token
        // minted *before* the field existed -- one that omits the key entirely --
        // must still parse, with the absent field deserializing to `None`. This is
        // the backward-compat property the field's doc comment claims, and no other
        // test constructs a token without the key (the others mint a full binding,
        // whose serialization emits `"query":null`). A hand-written token is the
        // only way to exercise the omitted-key path.
        let token = r#"{"kind":"rmcp-cursor","version":1,"op":"search","filter":"all","snapshot":"snap","offset":0}"#;
        // The omitted field defaults to `None`, so the token parses as a
        // query-less cursor of this build's kind/version.
        let c = Cursor::from_token(token)
            .expect("a token omitting the query key still parses via #[serde(default)]");
        // It is a query-less cursor, so it resumes a query-less op at its offset.
        let offset = c
            .verify(Operation::Search, &FilterKey::all(), None, &snap("snap"))
            .expect("a query-less token resumes a query-less call losslessly");
        assert_eq!(offset, 0, "the omitted-field token keeps its bound offset");
        // And it is still a *query-less* cursor: a call carrying a query must
        // mismatch, proving the absent field became `None` (not a spurious match).
        let err = c
            .verify(
                Operation::Search,
                &FilterKey::all(),
                Some("cargo"),
                &snap("snap"),
            )
            .expect_err("a query-less cursor cannot resume a query-bearing call");
        assert_eq!(
            err,
            CursorError::query_mismatch(),
            "the defaulted `None` query mismatches a `Some` query"
        );
    }

    #[test]
    fn a_section_continuation_cursor_binds_its_section() {
        // A continuation for section A cannot be resumed against section B.
        let c = Cursor::mint(
            Operation::SectionContinuation,
            &FilterKey::section(&section("guides-book")),
            None,
            &snap("snap"),
            100,
        );
        let err = c
            .verify(
                Operation::SectionContinuation,
                &FilterKey::section(&section("reference")),
                None,
                &snap("snap"),
            )
            .expect_err("a continuation for one section cannot resume another");
        assert!(matches!(
            err,
            CursorError::Mismatch {
                field: MismatchField::Filter,
                ..
            }
        ));
    }

    #[test]
    fn a_non_json_token_is_malformed() {
        let err = Cursor::from_token("not-json-at-all").expect_err("garbage is malformed");
        assert!(matches!(err, CursorError::Malformed(_)));
    }

    #[test]
    fn a_json_object_without_our_marker_is_malformed() {
        // Valid JSON, but not a `rust-docs-mcp` cursor: the marker must match.
        let err = Cursor::from_token(r#"{"op":"search","offset":0}"#)
            .expect_err("a foreign object is malformed");
        assert!(matches!(err, CursorError::Malformed(_)));
    }

    #[test]
    fn a_cursor_of_an_unknown_version_is_malformed() {
        // A well-formed token of an old/future version is rejected, not reinterpreted.
        let old = CursorBinding {
            kind: CURSOR_KIND.to_string(),
            version: 99,
            op: Operation::Search,
            filter: "all".to_string(),
            query: None,
            snapshot: "snap".to_string(),
            offset: 0,
        };
        let token = serde_json::to_string(&old).unwrap();
        let err = Cursor::from_token(&token).expect_err("an unknown version is malformed");
        assert!(matches!(err, CursorError::Malformed(_)));
    }

    #[test]
    fn cursor_tokens_are_deterministic() {
        let a = Cursor::mint(
            Operation::Search,
            &FilterKey::sources(["cargo", "clippy"]),
            None,
            &snap("s"),
            2,
        );
        let b = Cursor::mint(
            Operation::Search,
            &FilterKey::sources(["clippy", "cargo"]),
            None,
            &snap("s"),
            2,
        );
        // The order of the ids does not matter: the canonical key sorts them.
        assert_eq!(a.to_token(), b.to_token());
        // Repeated minting of the same inputs is byte-identical.
        assert_eq!(a.to_token(), a.to_token());
    }

    // --- AC2: paginate_items rejects a foreign/malformed cursor -----------

    #[test]
    fn paginate_items_rejects_a_foreign_cursor() {
        let items = vec![Item::Hit(hit("ch1", 1.0))];
        let other = Cursor::mint(
            Operation::Checklist,
            &FilterKey::all(),
            None,
            &snap("snap"),
            0,
        )
        .to_token();
        let err = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            None,
            Some(&other),
        )
        .expect_err("a checklist cursor cannot resume a search page");
        assert!(matches!(
            err,
            CursorError::Mismatch {
                field: MismatchField::Operation,
                ..
            }
        ));
    }

    #[test]
    fn paginate_items_rejects_a_malformed_cursor() {
        let items = vec![Item::Hit(hit("ch1", 1.0))];
        let err = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            None,
            Some("garbage"),
        )
        .expect_err("a malformed cursor is a typed error");
        assert!(matches!(err, CursorError::Malformed(_)));
    }

    // --- AC1: the default and the limit cap -------------------------------

    #[test]
    fn paginate_items_defaults_to_five_hits_and_truncates() {
        let items: Vec<Item> = (0..30)
            .map(|i| Item::Hit(hit("ch1", 1.0 + i as f64 * 0.01)))
            .collect();
        let page = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            None,
            None,
        )
        .expect("pagination is total");
        assert_eq!(page.returned, DEFAULT_HIT_LIMIT, "the default is five hits");
        assert!(page.truncated, "thirty hits truncate after the first five");
        assert!(
            page.next_cursor.is_some(),
            "a truncated page returns a cursor"
        );
        assert!(!page.next_item_oversized, "small hits are not oversized");
    }

    #[test]
    fn paginate_items_clamps_a_limit_above_the_cap() {
        let items: Vec<Item> = (0..50).map(|_| Item::Hit(hit("ch1", 1.0))).collect();
        let page = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            Some(100),
            None,
        )
        .expect("pagination is total");
        assert_eq!(
            page.returned, MAX_HIT_LIMIT,
            "a 100 limit is clamped to the cap"
        );
        assert!(page.truncated);
    }

    #[test]
    fn paginate_items_treats_a_zero_limit_as_an_empty_page() {
        let items = vec![Item::Hit(hit("ch1", 1.0))];
        let page = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            Some(0),
            None,
        )
        .expect("pagination is total");
        assert_eq!(page.returned, 0);
        assert!(page.items.is_empty());
        assert!(page.truncated, "an empty page still knows more items exist");
        assert!(
            page.next_cursor.is_some(),
            "a zero-limit page returns a cursor to resume"
        );
    }

    #[test]
    fn a_final_page_reports_no_truncation_and_no_cursor() {
        let items: Vec<Item> = (0..3).map(|_| Item::Hit(hit("ch1", 1.0))).collect();
        let page = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            None,
            None,
        )
        .expect("pagination is total");
        assert_eq!(page.returned, 3);
        assert!(!page.truncated);
        assert!(
            page.next_cursor.is_none(),
            "the last page has no next cursor"
        );
        assert!(!page.next_item_oversized);
    }

    // --- AC1: the shared default-and-clamp helper ------------------------

    #[test]
    fn clamp_query_limit_defaults_caps_and_honours_zero() {
        // The single source of truth for the default-and-cap rule, shared by
        // `paginate_items` and the [038] `search_docs` request. A `None` yields
        // the default, a `0` is honoured, and a request above the cap is
        // clamped — the three behaviours [038] F-038-1 asked for.
        assert_eq!(
            clamp_query_limit(None),
            DEFAULT_HIT_LIMIT,
            "None -> default"
        );
        assert_eq!(
            clamp_query_limit(Some(MAX_HIT_LIMIT)),
            MAX_HIT_LIMIT,
            "a limit at the cap is kept"
        );
        assert_eq!(
            clamp_query_limit(Some(MAX_HIT_LIMIT + 1)),
            MAX_HIT_LIMIT,
            "a limit above the cap is clamped to the cap"
        );
        assert_eq!(
            clamp_query_limit(Some(100)),
            MAX_HIT_LIMIT,
            "a 100 clamps to 20"
        );
        assert_eq!(clamp_query_limit(Some(1)), 1, "a small limit is kept");
        assert_eq!(clamp_query_limit(Some(0)), 0, "a 0 is honoured as empty");
    }

    #[test]
    fn clamp_query_limit_matches_paginate_items_effective_limit() {
        // The shared helper must drive `paginate_items` exactly: a 100 request
        // returns the clamped cap of items and a `None` returns the default.
        let items: Vec<Item> = (0..50).map(|_| Item::Hit(hit("ch1", 1.0))).collect();
        let page = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            Some(100),
            None,
        )
        .expect("pagination is total");
        // `paginate_items` and the shared helper agree on the effective limit.
        assert_eq!(
            page.returned,
            clamp_query_limit(Some(100)),
            "paginate_items uses the shared clamp"
        );
        assert_eq!(
            page.returned, MAX_HIT_LIMIT,
            "a 100 request returns the clamped cap"
        );
    }

    // --- AC1: every page stays within the 32 KiB cap ---------------------

    #[test]
    fn every_page_stays_within_the_response_cap() {
        // Ten items of ~20 KiB each: *two* items would exceed the cap, so the
        // byte cap — not the five-item count — cuts every page to a single item.
        // This forces AC1: the page stops on serialized size (the count of five
        // is not the binding constraint), and the cursor walk still returns every
        // item exactly once.
        let big = "x".repeat(20 * 1024);
        let items: Vec<Item> = (0..10)
            .map(|i| Item::Section(Box::new(read(&format!("s{i}"), &big, "snap"))))
            .collect();
        // Walk the whole stream via the cursor and assert every page fits.
        let mut cursor: Option<String> = None;
        let mut total = 0usize;
        let mut pages = 0usize;
        loop {
            let page = paginate_items(
                Operation::Search,
                &FilterKey::all(),
                None,
                &snap("snap"),
                &items,
                None,
                cursor.as_deref(),
            )
            .expect("pagination is total");
            assert!(
                page.serialized_bytes() <= MAX_RESPONSE_BYTES,
                "page {pages} is {} bytes, over the {} byte cap",
                page.serialized_bytes(),
                MAX_RESPONSE_BYTES
            );
            // The byte cap, not the five-item count, is what bounds the page: a
            // single 20 KiB item fits but two do not, so every page holds one.
            assert_eq!(
                page.returned, 1,
                "the byte cap bounds the page to one item, not the count limit"
            );
            total += page.returned;
            pages += 1;
            if page.truncated {
                cursor = page.next_cursor;
            } else {
                break;
            }
            assert!(pages <= 100, "the walk must terminate");
        }
        assert_eq!(total, 10, "the walk returns every item exactly once");
        assert_eq!(
            pages, 10,
            "the byte cap bounds each page to one item, so ten items span ten pages"
        );
    }

    #[test]
    fn a_single_over_cap_item_is_not_returned_but_flagged_oversized() {
        // A body larger than the cap cannot be returned whole: the page is empty,
        // truncated, and flags the next item oversized so the caller clips it.
        let huge = "y".repeat(MAX_RESPONSE_BYTES + 4096);
        let items = vec![Item::Section(Box::new(read("huge", &huge, "snap")))];
        let page = paginate_items(
            Operation::Search,
            &FilterKey::all(),
            None,
            &snap("snap"),
            &items,
            None,
            None,
        )
        .expect("pagination is total");
        assert!(
            page.items.is_empty(),
            "an over-cap item is not returned whole"
        );
        assert!(page.truncated, "the item remains, to be clipped");
        assert!(
            page.next_item_oversized,
            "the over-cap item is flagged for clipping, not silently dropped"
        );
        assert!(page.next_cursor.is_some());
    }

    // --- AC1/AC2: clip_body carries the remainder (no concealed example) --

    #[test]
    fn clip_body_carries_the_remainder_so_nothing_is_concealed() {
        let body = "z".repeat(MAX_RESPONSE_BYTES + 3000);
        // Walk the body through its continuation until it is whole.
        let mut offset = 0usize;
        let mut reassembled = String::new();
        let mut parts = 0usize;
        loop {
            let tail = &body[offset..];
            let part = clip_body(
                tail,
                Operation::SectionContinuation,
                &FilterKey::section(&section("big")),
                &snap("snap"),
            );
            reassembled.push_str(&part.body);
            parts += 1;
            // Each part's complete serialized size stays within the cap.
            assert!(
                part.serialized_size() <= MAX_RESPONSE_BYTES,
                "part {parts} is {} bytes, over the cap",
                part.serialized_size()
            );
            if part.truncated {
                let next = part.next.expect("a truncated part has a continuation");
                // The continuation is bound to the same section/snapshot.
                assert_eq!(next.offset(), offset + part.body.len());
                assert!(
                    next.verify(
                        Operation::SectionContinuation,
                        &FilterKey::section(&section("big")),
                        None,
                        &snap("snap")
                    )
                    .is_ok()
                );
                offset = next.offset();
                assert!(parts <= 100, "the walk must terminate");
            } else {
                break;
            }
        }
        assert_eq!(reassembled, body, "the parts reassemble the original body");
        assert!(parts >= 2, "an over-cap body yields at least two parts");
    }

    #[test]
    fn clip_body_never_splits_a_multibyte_code_point() {
        // '€' is 3 bytes; a cut on a char boundary keeps every code point intact.
        let body = "€".repeat(MAX_RESPONSE_BYTES + 1000);
        let part = clip_body(
            &body,
            Operation::SectionContinuation,
            &FilterKey::section(&section("big")),
            &snap("snap"),
        );
        assert!(part.truncated);
        assert!(
            part.body.chars().all(|c| c == '€'),
            "the cut is on a char boundary: no split code point"
        );
        assert!(part.body.len() < body.len(), "the body was clipped");
        // Reassembling the clipped head with the resumed tail is the original.
        let tail = &body[part.next.expect("a truncated part continues").offset()..];
        assert_eq!(part.body + tail, body);
    }

    // --- AC1: clip_body bounds escaping-dense bodies on serialized bytes ------

    #[test]
    fn clip_body_keeps_backslash_dense_bodies_within_the_cap() {
        // F-037-1 regression: a body of backslashes serializes to twice its raw
        // length (each backslash -> `\\`). The old raw-byte reserve cut at
        // `MAX_RESPONSE_BYTES - 1024` raw, so a 32 768-byte backslash body cut to
        // 31 744 raw serialized to ~63 565 bytes — far over the cap. clip_body now
        // bounds on the *emitted* (serialized) size, so every part stays within the
        // cap even though its raw length is a fraction of the cap.
        let dense = "\\".repeat(MAX_RESPONSE_BYTES); // 32 768 raw backslashes
        let mut offset = 0usize;
        let mut reassembled = String::new();
        let mut parts = 0usize;
        loop {
            let tail = &dense[offset..];
            let part = clip_body(
                tail,
                Operation::SectionContinuation,
                &FilterKey::section(&section("backslashes")),
                &snap("snap"),
            );
            // The part's *complete serialized* size stays within the cap even
            // though its raw length (a fraction of the cap) escapes to twice as
            // many bytes.
            assert!(
                part.serialized_size() <= MAX_RESPONSE_BYTES,
                "part {parts} is {} serialized bytes, over the {} cap (raw {})",
                part.serialized_size(),
                MAX_RESPONSE_BYTES,
                part.body.len()
            );
            // A truncated part's raw length is well short of the raw cap: the
            // bound is on serialized bytes, not raw length.
            if part.truncated {
                assert!(
                    part.body.len() < MAX_RESPONSE_BYTES,
                    "a truncated part's raw length is below the raw cap"
                );
            }
            reassembled.push_str(&part.body);
            parts += 1;
            if part.truncated {
                let next = part.next.expect("a truncated part has a continuation");
                // The continuation offset is the remainder's start within `tail`,
                // which equals the raw body just emitted; it must advance the
                // global position (no stalling, no concealed clip).
                assert_eq!(
                    next.offset(),
                    part.body.len(),
                    "the continuation offset is the remainder's start within the tail"
                );
                assert!(
                    !part.body.is_empty(),
                    "each part emits progress; no stalling clip"
                );
                // The continuation is bound to the same section/snapshot.
                assert!(
                    next.verify(
                        Operation::SectionContinuation,
                        &FilterKey::section(&section("backslashes")),
                        None,
                        &snap("snap")
                    )
                    .is_ok()
                );
                offset += part.body.len();
                assert!(parts <= 100, "the walk must terminate");
            } else {
                break;
            }
        }
        assert_eq!(
            reassembled, dense,
            "the backslash-dense body reassembles intact"
        );
        assert!(
            parts >= 2,
            "an over-cap dense body yields at least two parts"
        );
    }

    #[test]
    fn clip_body_keeps_control_char_dense_bodies_within_the_cap() {
        // A body of U+0001 control characters serializes to six times its raw
        // length (each -> `\\u0001`): the most aggressive escaping. The bound on
        // serialized size still keeps every part within the cap and reassembles.
        let dense = "\u{1}".repeat(MAX_RESPONSE_BYTES); // 32 768 raw control chars
        let mut offset = 0usize;
        let mut reassembled = String::new();
        let mut parts = 0usize;
        loop {
            let tail = &dense[offset..];
            let part = clip_body(
                tail,
                Operation::SectionContinuation,
                &FilterKey::section(&section("controls")),
                &snap("snap"),
            );
            assert!(
                part.serialized_size() <= MAX_RESPONSE_BYTES,
                "part {parts} is {} serialized bytes, over the {} cap (raw {})",
                part.serialized_size(),
                MAX_RESPONSE_BYTES,
                part.body.len()
            );
            reassembled.push_str(&part.body);
            parts += 1;
            if part.truncated {
                let next = part.next.expect("a truncated part has a continuation");
                assert_eq!(
                    next.offset(),
                    part.body.len(),
                    "the continuation offset is the remainder's start within the tail"
                );
                assert!(
                    !part.body.is_empty(),
                    "each part emits progress; no stalling clip"
                );
                offset += part.body.len();
                assert!(parts <= 100, "the walk must terminate");
            } else {
                break;
            }
        }
        assert_eq!(
            reassembled, dense,
            "the control-char-dense body reassembles intact"
        );
        assert!(
            parts >= 2,
            "an over-cap dense body yields at least two parts"
        );
    }

    #[test]
    fn clip_body_reports_no_continuation_when_it_fits() {
        let body = "small body".to_string();
        let part = clip_body(
            &body,
            Operation::SectionContinuation,
            &FilterKey::section(&section("s")),
            &snap("snap"),
        );
        assert!(!part.truncated);
        assert!(part.next.is_none(), "a fitting body has no continuation");
        assert_eq!(part.body, body);
    }

    #[test]
    fn an_empty_body_clips_to_one_part() {
        let part = clip_body(
            "",
            Operation::SectionContinuation,
            &FilterKey::all(),
            &snap("snap"),
        );
        assert!(!part.truncated);
        assert!(part.body.is_empty());
        assert!(part.next.is_none());
    }

    #[test]
    fn a_continuation_from_another_snapshot_is_rejected() {
        // A body clipped under snapshot A cannot be resumed under snapshot B.
        let body = "q".repeat(MAX_RESPONSE_BYTES + 1000);
        let part = clip_body(
            &body,
            Operation::SectionContinuation,
            &FilterKey::section(&section("big")),
            &snap("snap-a"),
        );
        let cursor = part.next.expect("the part is truncated");
        let err = cursor
            .verify(
                Operation::SectionContinuation,
                &FilterKey::section(&section("big")),
                None,
                &snap("snap-b"),
            )
            .expect_err("a continuation from snapshot A cannot resume under B");
        assert!(matches!(
            err,
            CursorError::Mismatch {
                field: MismatchField::Snapshot,
                ..
            }
        ));
    }

    #[test]
    fn paginate_then_resume_with_the_returned_cursor_is_consistent() {
        // Walk the whole stream through the cursor each page hands back: a page
        // returned under the default five-item limit of twelve items spans
        // several pages, and every page's cursor is accepted by the next.
        let items: Vec<Item> = (0..12)
            .map(|i| Item::Hit(hit("ch1", 1.0 + i as f64)))
            .collect();
        let mut cursor: Option<String> = None;
        let mut all: Vec<f64> = Vec::new();
        let mut pages = 0usize;
        loop {
            let page = paginate_items(
                Operation::Search,
                &FilterKey::all(),
                None,
                &snap("snap"),
                &items,
                None,
                cursor.as_deref(),
            )
            .expect("a page is total");
            for it in &page.items {
                match it {
                    Item::Hit(h) => all.push(h.score),
                    other => panic!("expected hits, got {other:?}"),
                }
            }
            pages += 1;
            if page.truncated {
                cursor = page.next_cursor;
            } else {
                break;
            }
            assert!(pages <= 100, "the walk must terminate");
        }
        // The pages together return every item exactly once, in order.
        assert_eq!(all, (0..12).map(|i| 1.0 + i as f64).collect::<Vec<_>>());
        assert!(
            pages >= 2,
            "twelve items at the default limit need at least two pages"
        );
    }

    // --- AC1/AC2: a checklist entry stream paginates within the cap ------

    /// A `get_api_checklist` entry stream paginates under a category filter:
    /// the default limit truncates, every page stays within the cap, the
    /// returned cursor is bound to the same operation/filter/snapshot, and the
    /// walk returns every entry exactly once.
    #[test]
    fn a_checklist_entry_stream_paginates_and_binds_its_filter() {
        let entries: Vec<Item> = (0..8)
            .map(|i| {
                Item::Checklist(Box::new(entry(
                    &format!("C-{i:03}"),
                    "Conversions and From",
                )))
            })
            .collect();
        let filter = FilterKey::category("Conversions and From");
        let mut cursor: Option<String> = None;
        let mut total = 0usize;
        loop {
            let page = paginate_items(
                Operation::Checklist,
                &filter,
                None,
                &snap("snap"),
                &entries,
                None,
                cursor.as_deref(),
            )
            .expect("checklist pagination is total");
            assert!(
                page.serialized_bytes() <= MAX_RESPONSE_BYTES,
                "a checklist page stays within the cap"
            );
            total += page.returned;
            if page.truncated {
                cursor = page.next_cursor;
            } else {
                break;
            }
        }
        assert_eq!(total, 8, "the walk returns every entry exactly once");
    }
}
