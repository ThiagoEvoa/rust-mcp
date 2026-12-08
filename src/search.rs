//! Lexical tokenization and the in-memory BM25 section index — tasks [033] + [034], M3.
//!
//! This module owns two cooperating pieces:
//!
//! 1. **The tokenizer** ([`Token`] / [`tokenize`], task [033]): raw documentation
//!    text and query strings become an ordered, deterministic sequence of
//!    [`Token`]s that the index builds over. It preserves the atomic Rust/tooling
//!    forms `plan.md` §6 requires (`as_`, `to_`, `into_`, `Send`, `Sync`,
//!    `C-CONV`, `cargo test`, `--no-default-features`, `clippy::unwrap_used`).
//! 2. **The in-memory BM25 section index** ([`SectionIndex`], task [034]): a
//!    deterministic lexical ranking over an *immutable* corpus. It tokenizes each
//!    section through the [033] tokenizer, builds a `BTreeMap`-backed inverted
//!    index, and exposes a ranked [`search`](SectionIndex::search) seam that
//!    returns retrievable section identities — **no remote requests**.
//!
//! The index is pure and total: `build` and `search` make no network call, no I/O,
//! no `unsafe`; they never panic on any corpus (including empty). Determinism
//! (AC2) is enforced structurally — postings and the ranking lookup maps are
//! `BTreeMap`s (the `id_index` hash map added in issue #193 is never
//! iterated), and identical-score ties are broken by the section id string,
//! never by iteration order.
//!
//! **Out of scope for [034]** (later M3 work, deliberately *not* built here):
//! exact-code/name/lint boosts and the alias map ([035]), source filtering
//! ([035]), response limits / cursors ([037]), section and checklist reads
//! ([036]), and the command catalog ([039]+). The index produces the ranked
//! identities those consumers refine.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use thiserror::Error;

use crate::model::{Section, SectionId, SnapshotManifest};
use crate::pagination::{MAX_QUERY_BYTES, clamp_query_limit};
use crate::registry::SourceCollection;

/// A single lexical token produced by [`tokenize`].
///
/// The variants are the atomic forms the index must preserve. Each carries the
/// exact source substring as its payload (via [`Token::as_str`]); the variant
/// is the kind, used by later ranking/boost logic. Tokens are `Clone` and fully
/// `Eq`, so a token sequence can be compared by value for determinism tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    /// An ordinary identifier or word, e.g. `as_`, `into_`, `to_`, `Send`,
    /// `Sync`. Underscores are part of the identifier, so trailing/leading
    /// underscore forms survive whole.
    Word(String),
    /// A guideline code such as `C-CONV` or `E-RESCUE`: alnum segments joined by
    /// a hyphen that is *not* treated as a token separator.
    GuidelineCode(String),
    /// A command/flag option such as `--no-default-features` or `-v`: a run of
    /// leading dashes followed by an alnum/hyphen name.
    Flag(String),
    /// A qualified identifier or lint id such as `clippy::unwrap_used` or
    /// `std::fmt::Debug`: identifier segments joined by `::`.
    LintId(String),
    /// A multi-word command phrase such as `cargo test` or `rustup show`: a
    /// documented command verb followed by its subcommand, preserved as one
    /// token.
    Command(String),
}

impl Token {
    /// The token's source substring, regardless of its kind.
    pub fn as_str(&self) -> &str {
        match self {
            Token::Word(s)
            | Token::GuidelineCode(s)
            | Token::Flag(s)
            | Token::LintId(s)
            | Token::Command(s) => s,
        }
    }
}

/// The documented command *verbs* that may open a [`Token::Command`] phrase.
///
/// These are the tool families from `plan.md` §6 "Command guidance catalog".
/// A verb immediately followed by a subcommand *word* forms one `Command` token
/// (`cargo test`); a verb standing alone, or followed by a flag, stays a
/// `Word`. The set is deliberately small and explicit (deterministic, no
/// dictionary matching): the later command catalog ([039]-[044]) is the seam
/// that canonicalizes exact command keys.
const COMMAND_VERBS: &[&str] = &["cargo", "rustc", "rustup", "rustfmt", "rustdoc", "clippy"];

/// Tokenize `text` into an ordered, deterministic sequence of [`Token`]s.
///
/// The result is a pure function of `text`: the same input always produces the
/// same sequence, and the function never panics on any input (including empty
/// or whitespace-only strings, which yield an empty `Vec`).
///
/// See the module-level documentation for the token kinds, the atomic forms
/// that are preserved, and the case-preserving normalization.
pub fn tokenize(text: &str) -> Vec<Token> {
    // A `Vec<char>` cursor keeps the scan total and panic-free: indexing a
    // `&str` by byte could split a multi-byte UTF-8 char, but indexing a
    // `Vec<char>` by position always names a whole char. The corpus is small
    // and offline, so the one-per-call allocation is acceptable.
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();

    // First pass: scan left-to-right into *atomic* tokens. The command-phrase
    // merge (second pass) runs over these, because a phrase is a relationship
    // between two adjacent atomic words, not something one token boundary can
    // express.
    let mut atomic: Vec<Token> = Vec::new();
    let mut i = 0;
    while i < n {
        let c = chars[i];

        // Whitespace is a token separator; runs are collapsed (no empty tokens).
        if c.is_whitespace() {
            i += 1;
            continue;
        }

        // A run starting with `-` is a flag: consume the leading dashes and the
        // following alnum/hyphen run so `--no-default-features` is one token
        // rather than `no`/`default`/`features`. A bare `-`/`--` is still a
        // flag token.
        if c == '-' {
            let start = i;
            while i < n && (chars[i] == '-' || chars[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            atomic.push(Token::Flag(chars[start..i].iter().collect()));
            continue;
        }

        // A run starting with an identifier character consumes identifier
        // segments, with `::` (lint id / module path) and `-` (guideline code)
        // as *internal* separators that are preserved within the token.
        if is_ident_char(c) {
            let start = i;
            let mut has_double_colon = false;
            let mut has_hyphen = false;

            // Consume the opening identifier segment.
            while i < n && is_ident_char(chars[i]) {
                i += 1;
            }

            // Then extend across `::` (lint id / path) and `-` (code)
            // separators, each requiring a following identifier segment. A
            // dangling separator at the end is left unconsumed and ends the
            // token, so we never finish on a bare separator except a trailing
            // `::` already consumed above.
            loop {
                if i + 1 < n && chars[i] == ':' && chars[i + 1] == ':' {
                    has_double_colon = true;
                    i += 2;
                    // A `::` not followed by an identifier ends the token; the
                    // consumed `::` stays part of it.
                    if i < n && is_ident_char(chars[i]) {
                        while i < n && is_ident_char(chars[i]) {
                            i += 1;
                        }
                        continue;
                    }
                    break;
                }
                if i < n && chars[i] == '-' && i + 1 < n && chars[i + 1].is_ascii_alphanumeric() {
                    has_hyphen = true;
                    i += 1; // consume the separating `-`
                    while i < n && is_ident_char(chars[i]) {
                        i += 1;
                    }
                    continue;
                }
                break;
            }

            let slice: String = chars[start..i].iter().collect();
            let token = if has_double_colon {
                Token::LintId(slice)
            } else if has_hyphen {
                Token::GuidelineCode(slice)
            } else {
                Token::Word(slice)
            };
            atomic.push(token);
            continue;
        }

        // Any other punctuation (`.`, `,`, `:`, `(`, `)`, quotes, …) is a
        // token separator and is dropped.
        i += 1;
    }

    merge_commands(atomic)
}

/// Second pass: fold a command *verb* immediately followed by a subcommand
/// *word* into one [`Token::Command`] phrase. Everything else passes through
/// unchanged, preserving order.
fn merge_commands(tokens: Vec<Token>) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        // Decide, in one place, whether `tokens[i]` opens a command phrase: it
        // must be a command *verb* immediately followed by a subcommand *word*.
        // A verb standing alone, or followed by a flag/other token, stays a
        // `Word`. The two-arm `match` below avoids a collapsible nested `if`
        // and any `unreachable!` on the common path.
        let phrase = match (&tokens[i], tokens.get(i + 1)) {
            (Token::Word(verb), Some(Token::Word(sub))) if is_command_verb(verb.as_str()) => {
                Some(format!("{verb} {sub}"))
            }
            _ => None,
        };
        match phrase {
            Some(p) => {
                out.push(Token::Command(p));
                i += 2;
            }
            None => {
                out.push(tokens[i].clone());
                i += 1;
            }
        }
    }
    out
}

/// A char that may appear *inside* an identifier segment: ASCII alphanumerics
/// and `_`. Underscores are part of the identifier, so `as_`/`to_`/`into_`
/// survive whole.
fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `s` is one of the documented command verbs that can open a
/// [`Token::Command`] phrase.
fn is_command_verb(s: &str) -> bool {
    COMMAND_VERBS.contains(&s)
}

// ---------------------------------------------------------------------------
// Task [034]: the in-memory BM25 section index
// ---------------------------------------------------------------------------

/// The default relevance parameters for [`SectionIndex`].
///
/// `k1` controls term-frequency saturation (a term's marginal contribution
/// grows sub-linearly with its frequency in one document) and `b` controls
/// length normalization (`1.0` = ignore length, `0.0` = full normalization).
/// The standard BM25 defaults from the Robertson/Walker literature are used,
/// per `plan.md` §4 "Search: In-memory lexical index with BM25 ranking".
const DEFAULT_K1: f64 = 1.2;
const DEFAULT_B: f64 = 0.75;

// --- Task [035]: exact-match boost tiers ----------------------------------
//
// The [034] ranking is a pure BM25 order. This task lifts an *exact* match
// (guideline code / command name / lint id) above a weaker body match. The lift
// is a deterministic `tier` that becomes the **primary** key of the ranking
// sort, so an exact match always precedes a body-only match regardless of the
// corpus's length statistics — the magnitude of the additive boost below only
// makes the reported `score` grow with match strength; it is *not* what
// guarantees the ordering (that is the tier).

/// Exact-match rank tiers, highest priority first.
///
/// A section's tier is the highest exact-match category it achieves for a query;
/// the tier is the primary key of the ranking sort, so a higher tier always
/// precedes a lower one. Command usage outranks a lint entry, which outranks a
/// guideline code, which outranks a body/heading-only match
/// (`plan.md` §6 "Rank exact guideline-code, command-name, and lint-ID matches
/// first … Keep a large lint catalog from crowding out command-usage answers").
const EXACT_TIER_NONE: u8 = 0; // body / heading / identifier only
const EXACT_TIER_CODE: u8 = 1; // an exact guideline-code match
const EXACT_TIER_LINT: u8 = 2; // an exact lint-id match
const EXACT_TIER_COMMAND: u8 = 3; // an exact command-name match

/// The additive exact-match boosts, one per non-zero tier. Folded into the BM25
/// score so a stronger match reports a higher [`Hit::score`]; the *ordering*
/// guarantee itself is the tier (the primary sort key), not these magnitudes, so
/// the boosts need not dominate the BM25 range.
const EXACT_BOOST_CODE: f64 = 1.0;
const EXACT_BOOST_LINT: f64 = 2.0;
const EXACT_BOOST_COMMAND: f64 = 3.0;

/// A query that *names* a source (a bare tool verb such as `rustfmt`, `rustdoc`,
/// `clippy`, `cargo`, `rustc`, `rustup`, or the verb of a command phrase such as
/// `cargo doc`) lifts sections from that source far enough that the named source
/// wins over a coincidentally larger match from another source. This is the
/// "rank primary guideline explanations first" behaviour of issue #173: e.g.
/// "where do I set rustfmt configuration options" should surface the rustfmt
/// *Configurations* section ahead of a dense api-guidelines section that merely
/// mentions the same words.
///
/// It is a single flat boost, not one per named tool, so it prioritises the
/// named source without letting a bare mention of a tool verb dominate every
/// match.
const TOOL_AFFINITY_BOOST: f64 = 5.0;

/// Additive lift for a section whose *heading* names a token the query uses,
/// in any of the forms [`insert_heading_forms`] expands it to (itself,
/// hyphenated parts, simple-plural stem), case-insensitively. This is the
/// "boost headings … over body text" signal of `plan.md` §6: a heading match
/// is a strong relevance signal (the section is *about* the term), but it
/// stays additive — the exact-match tiers and the primary-guideline rule
/// above remain the categorical guarantees, and the affinity boost above
/// remains the stronger source-level signal.
const HEADING_MATCH_BOOST: f64 = 2.0;

/// The largest number of sections whose headings may share a heading form
/// before it stops counting as a distinctive heading signal (issue #173). A
/// form shared by more sections than this — a chapter breadcrumb such as the
/// rustc `Command-line Arguments` heading (~83 sections) or boilerplate such
/// as `options` (~410) — does not lift a section, so a dense reference page
/// cannot crowd out the section a query actually asks about. Distinctive
/// forms (`toolchains`: 3, `edition`: 7, `clippy`: 4) still lift.
const HEADING_FORM_MAX_DF: usize = 50;

/// Additive lift for a section that is the *landing page* of a source the
/// query explicitly names — the section whose heading breadcrumb is the
/// document title itself (issue #173). The exact-match tier does not gate it:
/// a bare tool verb (`rustc`, `rustfmt`, `rustdoc`, …) may carry the command
/// tier ("rustc" alone names its command page), yet the named tool's landing
/// page is still the answer to "what options does rustc accept", and this
/// lift puts it above body-only matches from the same and other sources. The
/// tier remains the categorical guarantee that exact matches precede body
/// matches; within that order the landing lift orders the named tool's title
/// page. Bounded like the other boosts: it only ever adds, and only to the
/// one page per document that *is* the document's title.
const LANDING_BOOST: f64 = 3.0;

/// Additive lift for a section that is the command page a *different* source
/// documents for a bare tool verb the query names (issue #173): `clippy` is
/// its own source, but the `cargo clippy` command is documented under cargo,
/// so "how do I run Clippy" must reach that page. The lift is cross-source
/// only — a verb's own source is owned by the exact-match tier and the
/// landing lift — and it only ever adds.
const CROSS_SOURCE_COMMAND_BOOST: f64 = 6.0;

/// Insert the *heading match forms* of `token` into `forms`: the lower-cased
/// token itself, its hyphen-separated parts (a natural-language compound such
/// as `edition-related` also names a heading about `edition`), and its
/// simple-plural stem (`Components` and `component` name each other). The
/// guards keep short words intact: parts need at least three characters, and
/// a stem is only formed when the result would not be a two-letter remnant
/// (`ss`-ending words are not English plurals).
fn insert_heading_forms(token: &str, forms: &mut BTreeSet<String>) {
    let lower = token.to_ascii_lowercase();
    forms.insert(lower.clone());
    if lower.contains('-') {
        for part in lower.split('-') {
            if part.len() >= 3 {
                forms.insert(part.to_string());
            }
        }
    }
    if lower.len() > 4 && lower.ends_with('s') && !lower.ends_with("ss") {
        forms.insert(lower[..lower.len() - 1].to_string());
    }
}

/// The simple-plural stems of a lower-cased token (issue #173): a word ending
/// in `ies` is also indexed under its `y` form (`dependencies` ->
/// `dependency`), and a regular `-s` plural is also indexed under its singular
/// form (`declarations` -> `declaration`, `modules` -> `module`), so a query
/// written in the singular still reaches a section written in the plural. The
/// guard mirrors [`insert_heading_forms`]' plural rule: a stem is only formed
/// when the word is longer than four characters, ends in `s`, and is not an
/// `ss`-ending word (`access`, `class` are not English plurals); short words
/// (`ties`, `dies`, `this`, `was`) are left intact.
fn simple_plural_stem(lower: &str) -> Option<String> {
    if lower.len() > 4 && lower.ends_with("ies") {
        Some(format!("{}y", &lower[..lower.len() - 3]))
    } else if lower.len() > 4 && lower.ends_with('s') && !lower.ends_with("ss") {
        Some(lower[..lower.len() - 1].to_string())
    } else {
        None
    }
}

/// A ranked match returned by [`SectionIndex::search`].
///
/// It carries the **retrievable section identity** ([`SectionId`], AC1) plus
/// its deterministic BM25 [`score`](Hit::score). Callers resolve the identity
/// to section content and a source URL through the section reads ([036]); the
/// index itself returns only the identity and the ranking signal.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// The retrievable section identity the hit resolves to.
    pub section_id: SectionId,
    /// The deterministic BM25 score that ranks this hit.
    ///
    /// A floating-point score, so `Hit` is `PartialEq` but not `Eq` (an
    /// `f64` is not `Eq`); callers that need an exact identity compare
    /// [`section_id`](Hit::section_id) instead.
    pub score: f64,
}

#[cfg(test)]
impl Hit {
    /// The section ids of a ranked hit list, in order — the order-only view the
    /// ranking assertions read (`score` is the float, `section_id` the
    /// identity).
    fn section_ids(hits: &[Hit]) -> Vec<String> {
        hits.iter()
            .map(|h| h.section_id.as_str().to_string())
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Task [035]: source filtering + exact-match boosts
//
// The [034] ranking above returns the *retrievable section identities* in a
// deterministic BM25 order. This task layers two things onto that same seam
// without changing it: (1) **source filtering** — restrict the ranked hits to
// the requested source(s), with an *unknown source value* as a clear
// [`SearchError`] rather than a silent empty result; and (2) **exact-match
// boosts** — an exact guideline-code / command-name / lint-id match lifts a
// section above weaker body matches (and a command-usage section above the
// individual lint entries a large catalog would otherwise crowd it under).
// ---------------------------------------------------------------------------

/// The eight canonical source ids as a single comma-joined list, used in
/// [`SearchError::UnsupportedSource`] messages so a mistyped source names the
/// valid alternatives. Guarded by `supported_sources_match_registry` so it can
/// never drift from the [`SourceCollection`] registry.
const SUPPORTED_SOURCES: &str =
    "api-guidelines, style-guide, cargo, rustc, rustup, rustfmt, clippy, rustdoc";

/// A query-time search error.
///
/// Distinct from the corpus/schema errors: these are *query* validation
/// failures — chiefly an unsupported source value — that must surface as a
/// clear, typed error rather than a silent empty result. `plan.md` §6: "Unknown
/// … and unsupported source values produce clear validation errors"; §11:
/// "Source filters, … unknown IDs, invalid cursors, and oversized inputs behave
/// predictably."
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SearchError {
    /// The requested source value is not one of the eight canonical source ids
    /// (`api-guidelines`, `style-guide`, `cargo`, `rustc`, `rustup`, `rustfmt`,
    /// `clippy`, `rustdoc`).
    ///
    /// The message lists the valid ids as *discoverable alternatives*
    /// (`plan.md` §6 "Reject unsupported keys with discoverable alternatives"),
    /// so a caller that mistyped a source can correct it from the error alone —
    /// the caller distinguishes this from a successful zero-hit search.
    #[error("unsupported source `{0}`: expected one of {SUPPORTED_SOURCES}")]
    UnsupportedSource(String),

    /// The query is blank — empty or whitespace-only.
    ///
    /// `plan.md` §6: "Limit queries to 1,000 UTF-8 bytes and reject blank
    /// queries." A blank query cannot match anything, so it is a clear, typed
    /// validation error that the caller distinguishes from a *successful*
    /// zero-hit search (which carries helpful next steps instead of failing).
    #[error("blank search query: a query must contain at least one non-whitespace character")]
    BlankQuery,

    /// The query exceeds [`MAX_QUERY_BYTES`] UTF-8 bytes.
    ///
    /// `plan.md` §6: "Limit queries to 1,000 UTF-8 bytes." The bound is on
    /// UTF-8 *byte* length (not character count): a 1,000-byte query is accepted
    /// and a 1,001-byte query is this error — a clear, bounded failure that names
    /// the offending length and the cap, never a panic or a silent truncation.
    #[error("search query is {bytes} UTF-8 bytes, over the {limit}-byte limit")]
    QueryTooLarge {
        /// The query's UTF-8 byte length.
        bytes: usize,
        /// The cap ([`MAX_QUERY_BYTES`]).
        limit: usize,
    },
}

/// A source restriction for [`SectionIndex::search_in`] / [`search_source`].
///
/// `plan.md` §6 defines `search_docs`'s optional `source` as "one of the eight
/// canonical ids …; omission searches all sources." This type is that
/// restriction, **validated at construction** so an unknown/unsupported value is
/// a clear [`SearchError`] (from [`SourceFilter::source`] / [`sources`]) rather
/// than a silent empty result:
///
/// - [`SourceFilter::all`] (the default / an omitted source) imposes no
///   restriction;
/// - a non-empty set of canonical source ids (the [`SourceCollection`] ids) restricts hits to
///   those source(s) — the filter supports one *or many*; the MVP tool passes at most
///   one, but the seam is written for the general case.
///
/// A `SourceFilter` is *always valid*: it is built only through the fallible
/// [`source`](Self::source) / [`sources`](Self::sources) constructors, which
/// reject any id outside the eight canonical ids before a filter is returned, so
/// a consumer that already holds a `SourceFilter` never needs to re-check it.
/// `is_all` / [`contains`](Self::contains) are infallible.
///
/// The set is a `BTreeSet` so membership and iteration are deterministic (AC2),
/// and duplicate ids collapse to one restriction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceFilter(Option<BTreeSet<&'static str>>);

impl SourceFilter {
    /// No restriction — search every source (`plan.md` §6 "omission searches all
    /// sources"). The default for the omitted `source` parameter.
    pub fn all() -> Self {
        SourceFilter(None)
    }

    /// Restrict to the single source whose canonical id is `id`.
    ///
    /// Fails with [`SearchError::UnsupportedSource`] if `id` is not one of the
    /// eight canonical ids — a clear error, never a silent empty result.
    pub fn source(id: impl AsRef<str>) -> Result<Self, SearchError> {
        let canonical = resolve_source(id.as_ref())?;
        Ok(SourceFilter(Some(BTreeSet::from([canonical]))))
    }

    /// Restrict to a set of sources, each identified by its canonical id.
    ///
    /// Duplicates collapse (the restriction is a set) and order is irrelevant.
    /// Any id outside the eight canonical ids fails with
    /// [`SearchError::UnsupportedSource`] *before* a filter is returned. An
    /// empty iterable yields [`all`](Self::all) — the natural reading of "no
    /// sources named" — rather than a vacuous "no sources" filter.
    #[cfg(test)]
    pub fn sources(ids: impl IntoIterator<Item = impl AsRef<str>>) -> Result<Self, SearchError> {
        let mut set = BTreeSet::new();
        for id in ids {
            set.insert(resolve_source(id.as_ref())?);
        }
        // An empty iterable means "no sources named": the unrestricted, all-sources
        // filter (`all()`), not a vacuous "no sources" filter that would match
        // nothing. This keeps the empty case in lock-step with the constructor's
        // documented intent (F-035-3) and with `all()`. A blank/unknown id never
        // collapses to empty here — it fails with `UnsupportedSource` above — so
        // only a genuinely empty input yields the unrestricted filter.
        Ok(if set.is_empty() {
            SourceFilter::all()
        } else {
            SourceFilter(Some(set))
        })
    }

    /// Whether this filter restricts to a *subset* of sources.
    ///
    /// `false` means [`all`](Self::all): every source is searched.
    #[cfg(test)]
    pub fn is_all(&self) -> bool {
        self.0.is_none()
    }

    /// Whether the source with canonical id `source_id` is within this filter.
    ///
    /// An [`all`](Self::all) filter contains every source; a restricted filter
    /// contains only its named collections. This is the membership test
    /// [`SectionIndex::search_in`] uses to drop out-of-filter hits.
    pub fn contains(&self, source_id: &str) -> bool {
        match &self.0 {
            None => true,
            Some(set) => set.contains(source_id),
        }
    }
}

/// Resolve a source id string to its canonical [`SourceCollection`], failing
/// clearly on a value outside the eight registry ids.
///
/// The match is by exact, case-sensitive id against the [`SourceCollection`]
/// registry (`plan.md` §2/§6): no aliasing or case-folding, so a value like
/// `cargo-book` or `CARGO` is *not* silently accepted — it is an
/// [`UnsupportedSource`](SearchError::UnsupportedSource).
fn resolve_source(id: &str) -> Result<&'static str, SearchError> {
    SourceCollection::ALL
        .iter()
        .find(|c| c.id() == id)
        .map(|c| c.id())
        .ok_or_else(|| SearchError::UnsupportedSource(id.to_string()))
}

// ---------------------------------------------------------------------------
// Task [038]: a validated search_docs entry + useful, non-fabricated results
//
// The [034]/[035] seam (`search` / `search_in` / `search_source`) is a pure,
// ranked `Vec<Hit>` and is deliberately *unvalidated*: a blank or whitespace-only
// query yields an empty `Vec`. This task layers a *validated* `search_docs` entry
// on top of that same ranking without changing it:
//
// * a [`SearchRequest`] is built only from a non-blank, within-`MAX_QUERY_BYTES`
//   query, so a blank or oversized query is a clear [`SearchError`]
//   ([`SearchError::BlankQuery`] / [`SearchError::QueryTooLarge`]) — never a
//   silent empty result and never a panic (`plan.md` §6 "reject blank queries";
//   "Limit queries to 1,000 UTF-8 bytes");
// * the request's hit limit is defaulted to [`DEFAULT_HIT_LIMIT`] (five) and
//   clamped to [`MAX_HIT_LIMIT`] (twenty) via the shared
//   [`crate::pagination::clamp_query_limit`] helper — the *same* clamp the [037]
//   `paginate_items` layer applies, so the two agree (a 100 becomes 20);
// * a request that matches no section is a *successful* zero-hit
//   [`SearchResult`] carrying helpful, non-fabricated next steps — the "empty
//   results are a successful search with zero hits" rule (`plan.md` §6), kept
//   distinct from the blank/oversized *error* above.
//
// The [037] byte cap and cursor pagination layer on top of this count-bounded
// result at the MCP seam; this task owns the query/limit *validation* and the
// empty-result guidance only, reusing the [037] limit constants verbatim.
// ---------------------------------------------------------------------------

/// A validated `search_docs` request: a non-blank, within-`MAX_QUERY_BYTES`
/// query and a hit limit clamped to the [`DEFAULT_HIT_LIMIT`..=`MAX_HIT_LIMIT`]
/// range.
///
/// Built only through the fallible constructors below, so a held `SearchRequest`
/// is always valid: a blank or oversized query is a [`SearchError`] (never a
/// value), and an out-of-range limit is *clamped*, not rejected — matching the
/// [037] `paginate_items` clamp. The query is held as an owned `String` so the
/// validated value outlives the `&str` it was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchRequest {
    query: String,
    limit: usize,
}

impl SearchRequest {
    /// Build a request for `query` with the default hit limit
    /// ([`DEFAULT_HIT_LIMIT`], five).
    ///
    /// Fails with [`SearchError::BlankQuery`] for a blank or whitespace-only
    /// query and [`SearchError::QueryTooLarge`] for one over `MAX_QUERY_BYTES`
    /// UTF-8 bytes — a clear, typed error, never a silent empty result.
    #[cfg(test)]
    pub fn new(query: impl AsRef<str>) -> Result<Self, SearchError> {
        Self::with_limit(query, None)
    }

    /// Build a request for `query` with `limit` hits.
    ///
    /// `limit` defaults to [`DEFAULT_HIT_LIMIT`] (five) when `None` and is
    /// clamped to [`MAX_HIT_LIMIT`] (twenty) when larger — a 100 becomes 20 — via
    /// the shared [`crate::pagination::clamp_query_limit`] helper, exactly the
    /// clamp the [037] `paginate_items` layer applies, so the two layers share
    /// one source of truth. A `0` is honored as an empty result. The query is
    /// validated as in [`new`](Self::new).
    pub fn with_limit(query: impl AsRef<str>, limit: Option<usize>) -> Result<Self, SearchError> {
        let query = query.as_ref();
        validate_query(query)?;
        // Clamp via the shared [037] helper so this request and the
        // `paginate_items` layer apply the identical default-and-cap rule.
        let limit = clamp_query_limit(limit);
        Ok(SearchRequest {
            query: query.to_string(),
            limit,
        })
    }

    /// The validated query.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The effective hit limit: defaulted to [`DEFAULT_HIT_LIMIT`] and clamped to
    /// [`MAX_HIT_LIMIT`].
    pub fn limit(&self) -> usize {
        self.limit
    }
}

/// The outcome of a validated `search_docs` call: the count-bounded ranked hits
/// plus, for a successful zero-hit search, helpful, non-fabricated next steps.
///
/// [`hits`](SearchResult::hits) holds at most [`SearchRequest::limit`] hits, in
/// the ranking's order. When the query matched no section, [`next_steps`]
/// is populated with generic guidance that names the real tools and the source
/// registry — it never claims a match the ranking did not produce, so an empty
/// result is *helpful but never fabricated* (`plan.md` §6 "Empty results are a
/// successful search with zero hits"). When the query matched one or more
/// sections, `next_steps` is empty even if the count limit returned fewer than
/// the match count.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchResult {
    /// The ranked hits, bounded by the request's limit.
    pub hits: Vec<Hit>,
    /// The effective (defaulted, clamped) hit limit.
    pub limit: usize,
    /// Generic, non-fabricated guidance, populated only for a zero-hit search.
    pub next_steps: Vec<&'static str>,
}

/// Reject a blank or over-`MAX_QUERY_BYTES` query with a clear [`SearchError`].
///
/// A blank (empty or whitespace-only) query is [`SearchError::BlankQuery`]; a
/// query over `MAX_QUERY_BYTES` UTF-8 bytes is [`SearchError::QueryTooLarge`]
/// carrying the offending byte length and the cap. A blank query is checked
/// first, so a long whitespace-only string is reported as blank. Total: any
/// input — including multi-byte UTF-8 — validates without panicking.
fn validate_query(query: &str) -> Result<(), SearchError> {
    if query.trim().is_empty() {
        return Err(SearchError::BlankQuery);
    }
    if query.len() > MAX_QUERY_BYTES {
        return Err(SearchError::QueryTooLarge {
            bytes: query.len(),
            limit: MAX_QUERY_BYTES,
        });
    }
    Ok(())
}

/// The generic, non-fabricated next steps for a successful zero-hit search.
///
/// Each step names a real capability the server already offers (`list_sources`,
/// `get_section`) or a property of the corpus (the source registry; the exact
/// codes/keys/ids the ranking matches on). None claims a match, names a
/// fabricated section, or invents content: an empty result is *helpful* without
/// being *fabricated* (`plan.md` §6 "Empty results are a successful search with
/// zero hits"; §11 "…behave predictably").
fn empty_result_next_steps() -> Vec<&'static str> {
    vec![
        "No documentation matched this query in the current snapshot.",
        "Try broader or fewer terms, or use the exact guideline code, command name, or lint id.",
        "Confirm the source is registered: list_sources lists the eight canonical sources.",
        "A section you expected may sit under a different heading; verify it with get_section using its exact id.",
    ]
}

/// The in-memory, deterministic BM25 index over an immutable corpus
/// ([`SnapshotManifest`]'s sections).
///
/// Built once per loaded snapshot (`plan.md` §5 "Rebuild the search index in
/// memory"), it holds:
///
/// - `sections` — the indexed sections, **in the order the snapshot presents
///   them** (the canonical ordering used only as a last-resort tie-break);
/// - `postings` — a `token -> BTreeMap<doc_index, term_frequency>` inverted
///   index. `BTreeMap` guarantees deterministic iteration, which is what makes
///   the ranking reproducible.
/// - `id_index` — a `SectionId -> doc_index` hash map for the O(1)
///   [`SectionIndex::get`] resolution (issue #193); it is never iterated, so
///   it cannot affect the deterministic ranking.
///
/// `n_docs` and `avg_doc_len` are the corpus-wide statistics BM25 needs;
/// `doc_lens` is the per-document (length-normalized) term count.
///
/// Task [036] wires the section read through [`SectionIndex::get`], which
/// resolves a server-issued [`SectionId`] to its full [`Section`] record; the
/// BM25 ranking path in this module serves `search_docs` ([037]).
#[derive(Debug)]
pub struct SectionIndex {
    sections: Vec<Section>,
    id_index: HashMap<SectionId, usize>,
    postings: BTreeMap<String, BTreeMap<usize, usize>>,
    n_docs: usize,
    avg_doc_len: f64,
    doc_lens: Vec<usize>,
    /// Per-section *heading match forms* (issue #173): the lower-cased tokens
    /// of the section's heading breadcrumb, each expanded through
    /// [`insert_heading_forms`] (itself, hyphenated parts, simple-plural
    /// stem). Indexed once at build so a query can ask, for any of its own
    /// forms, which sections *name in a heading* — the field the plan §6
    /// "boost headings … over body text" boost keys off.
    heading_forms: Vec<BTreeSet<String>>,
    /// Document frequency of each heading form: how many sections carry it in
    /// a heading. A form shared by many sections (a chapter breadcrumb such as
    /// the rustc `command-line` heading, or boilerplate such as `options`) is
    /// not a signal that a section is *about* the term, so the heading boost
    /// only applies to forms at or below [`HEADING_FORM_MAX_DF`].
    heading_df: BTreeMap<String, usize>,
    /// The guideline codes the corpus actually carries (issue #173): a
    /// hyphenated query token that is not one of them (`edition-related`) is
    /// not an exact code match, and its readable parts still name the query's
    /// topic, so they contribute as plain terms.
    known_codes: BTreeSet<String>,
    /// Per bare tool verb, the doc indices of the command pages a *different*
    /// source documents for it (issue #173: `clippy` names the `cargo clippy`
    /// page under cargo). Computed once per build, so a query pays only the
    /// per-verb lookup.
    command_page_docs: BTreeMap<String, Vec<usize>>,
    k1: f64,
    b: f64,
}

// ---------------------------------------------------------------------------
// issue #175: the "built once" instrumentation
//
// A long-running server builds the section index a **single time**, at snapshot
// activation ([`DocsServer::with_snapshot`](crate::mcp::DocsServer::with_snapshot)),
// and shares it across every request — so a request pays no O(corpus) rebuild
// (the regression the issue reports: `command_guidance` and `search_docs` rebuilt
// the index per request, and the catalog resolver rebuilt it once *per cited
// section*). To make that property *testable and auditable* with zero cost in the
// shipped build, the single construction site below
// ([`SectionIndex::with_params`], through which **every** builder funnels) records
// one build on the *current thread* under `#[cfg(test)]`. A build counter
// therefore counts exactly the indexes this thread constructed: a server build
// moves it by exactly one, and serving many requests through the shared index
// moves it by zero. It is `#[cfg(test)]` so the released binary pays nothing and
// stays free of the thread-local bookkeeping.
// ---------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    /// The number of [`SectionIndex`]s the *current thread* has constructed — the
    /// audit point for issue #175's "the index is built once per snapshot, not
    /// per request or per section" acceptance check.
    static BUILD_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl SectionIndex {
    /// The number of [`SectionIndex`]s the *current thread* has constructed — the
    /// "built once" counter for issue #175. A server build moves it by exactly
    /// one; reusing the shared index moves it by zero.
    pub fn test_build_count() -> u64 {
        BUILD_COUNT.with(|c| c.get())
    }

    /// Reset the current thread's "built once" counter to zero. A test that
    /// resets, builds a server, and then drives many requests asserts the counter
    /// never moves — the per-request / per-section rebuild is gone.
    pub fn test_reset_build_count() {
        BUILD_COUNT.with(|c| c.set(0));
    }
}

impl SectionIndex {
    /// Build the index over every section of `manifest`, tokenized through the
    /// [033] [`tokenize`] API.
    ///
    /// The result indexes **every loaded section** (AC1). An empty corpus
    /// yields an empty index whose [`search`](Self::search) returns no hits
    /// (never a panic).
    pub fn build(manifest: &SnapshotManifest) -> SectionIndex {
        // `build_from_sections` owns the indexing; this is the manifest seam.
        SectionIndex::build_from_sections(manifest.body.sections.as_slice())
    }

    /// Build the index over an explicit slice of sections.
    ///
    /// Separated from [`build`] so a caller can index a *subset* (e.g. a
    /// source filter, [035]) through the identical code path; the manifest seam
    /// passes the whole corpus.
    pub fn build_from_sections(sections: &[Section]) -> SectionIndex {
        SectionIndex::with_params(sections, DEFAULT_K1, DEFAULT_B)
    }

    /// Build the index with explicit `k1`/`b` (used by the determinism tests
    /// to pin the constants and to exercise non-default parameters).
    ///
    /// `sections` is kept **in the order supplied** (the snapshot's canonical
    /// order), so an index built twice from the same input is byte-for-byte
    /// identical — the basis of AC2's "identical inputs → identical ordering".
    pub fn with_params(sections: &[Section], k1: f64, b: f64) -> SectionIndex {
        // issue #175: every builder funnels through this one construction site, so
        // this is the single point that records a build for the "built once" audit.
        #[cfg(test)]
        BUILD_COUNT.with(|c| c.set(c.get() + 1));
        // One pass over the sections: per-document term frequencies feed the
        // inverted `postings`, the per-document token counts feed length
        // normalization, and each section's id feeds `id_index` (issue #193).
        // The `BTreeMap`s keep every ranking iteration ordered, so the ranking
        // is independent of `HashMap`/insertion order.
        let n_docs = sections.len();
        let mut postings: BTreeMap<String, BTreeMap<usize, usize>> = BTreeMap::new();
        // issue #193: the id -> position map behind the O(1) `get` lookup.
        // `SectionId` is unique per the model invariant, so entries cannot
        // collide; `or_insert` keeps the first occurrence regardless, which
        // matches the previous `.iter().find()` resolution exactly.
        let mut id_index: HashMap<SectionId, usize> = HashMap::with_capacity(n_docs);
        let mut doc_lens: Vec<usize> = Vec::with_capacity(n_docs);
        let mut total_tokens: u64 = 0;

        for (doc, section) in sections.iter().enumerate() {
            // issue #193: record this section's id -> position mapping.
            id_index.entry(section.id.clone()).or_insert(doc);

            // The section's indexable text: body plus the structured fields a
            // query plausibly names (guideline codes, command keys, lint ids,
            // qualifications) and the heading/title breadcrumb. All are folded
            // through the [033] tokenizer, so `C-CONV`, `cargo test`, and
            // `clippy::unwrap_used` are preserved as the atomic tokens they are.
            let tokens = section_tokens(section);
            let df = tokens.len();
            total_tokens += df as u64;
            doc_lens.push(df);

            // Collapse repeated tokens in this document to a term frequency,
            // accumulating into the already-ordered `postings`. Issue #173: the
            // posting key is the *lower-cased* token, so a query's casing never
            // decides whether a term matches (`Stable` and `stable` name the
            // same term); the token itself keeps its case for the exact-match
            // tiers, which compare structured fields verbatim.
            let mut freqs: BTreeMap<String, usize> = BTreeMap::new();
            // issue #173: the simple-plural aliases of this document's words
            // (`dependencies` also indexes under `dependency`; `declarations`
            // under `declaration`), merged into the frequencies below. The
            // aliases never change `doc_lens`: they are a retrieval aid, not
            // document content.
            let mut aliases: BTreeMap<String, usize> = BTreeMap::new();
            for t in &tokens {
                let term = t.as_str().to_ascii_lowercase();
                if let Token::Word(_) = t
                    && let Some(stem) = simple_plural_stem(&term)
                {
                    *aliases.entry(stem).or_insert(0) += 1;
                }
                *freqs.entry(term).or_insert(0) += 1;
            }
            for (stem, tf) in aliases {
                *freqs.entry(stem).or_insert(0) += tf;
            }
            for (term, tf) in freqs {
                postings.entry(term).or_default().insert(doc, tf);
            }
        }

        let avg_doc_len = if n_docs == 0 {
            0.0
        } else {
            total_tokens as f64 / n_docs as f64
        };

        // issue #173: the per-section heading match forms behind the heading
        // boost. Computed once per build (the "built once" property of issue
        // #175 holds: a query pays only the per-form lookup, not a re-scan).
        let heading_forms: Vec<BTreeSet<String>> = sections
            .iter()
            .map(|section| {
                let mut forms = BTreeSet::new();
                for heading in &section.heading_path {
                    for token in tokenize(heading) {
                        insert_heading_forms(token.as_str(), &mut forms);
                    }
                }
                forms
            })
            .collect();
        let mut heading_df: BTreeMap<String, usize> = BTreeMap::new();
        for forms in &heading_forms {
            for form in forms {
                *heading_df.entry(form.clone()).or_insert(0) += 1;
            }
        }

        // issue #173: the guideline codes the corpus actually carries, so a
        // hyphenated query token can be told apart from a real code: a code the
        // corpus does not carry ("edition-related") is not an exact code
        // match, and its readable parts still name the query's topic.
        let mut known_codes: BTreeSet<String> = BTreeSet::new();
        for section in sections {
            for code in &section.guideline_codes {
                known_codes.insert(code.clone());
            }
        }

        // issue #173: the command pages a *different* source documents for each
        // bare tool verb ("clippy" names the `cargo clippy` page under cargo),
        // so a workflow query that names the tool by its verb reaches its
        // command page even when the command lives under another source.
        let mut command_page_docs: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for verb in COMMAND_VERBS {
            let docs: Vec<usize> = sections
                .iter()
                .enumerate()
                .filter(|(_, section)| {
                    section.source_id.as_str() != *verb
                        && section
                            .command_keys
                            .iter()
                            .any(|key| key.split_whitespace().any(|word| word == *verb))
                })
                .map(|(doc, _)| doc)
                .collect();
            if !docs.is_empty() {
                command_page_docs.insert((*verb).to_string(), docs);
            }
        }

        SectionIndex {
            sections: sections.to_vec(),
            id_index,
            postings,
            n_docs,
            avg_doc_len,
            doc_lens,
            heading_forms,
            heading_df,
            known_codes,
            command_page_docs,
            k1,
            b,
        }
    }

    /// The number of sections the index covers (AC1: "every loaded source").
    #[cfg(test)]
    pub fn doc_count(&self) -> usize {
        self.n_docs
    }

    /// Rank the sections that contain any token of `query` across **every**
    /// source, in descending deterministic order.
    ///
    /// This is the all-sources convenience entry (`plan.md` §6: "omission
    /// searches all sources"); it is [`search_in`](Self::search_in) with no
    /// source restriction. Empty query, empty index, or no matches all return
    /// `Vec::new()` — a successful search with zero hits (`plan.md` §6 "Empty
    /// results are a successful search with zero hits"), never a panic. The
    /// ranking is a pure function of the index and the query string, so repeated
    /// calls are identical (AC2).
    pub fn search(&self, query: &str) -> Vec<Hit> {
        self.search_in(query, &SourceFilter::all())
    }

    /// Rank the sections that contain any token of `query` and belong to the
    /// sources named by `filter`, in descending deterministic order.
    ///
    /// This is the filtered entry point that the `search_docs` handler will map
    /// its optional `source` onto ([037]). The filter is validated at
    /// construction ([`SourceFilter::source`] / [`SourceFilter::sources`]), so a
    /// value that is *not* one of the eight canonical source ids fails there
    /// with a [`SearchError`] — never as a silent empty result here. A *valid*
    /// filter that matches no section yields an empty `Vec` (a successful search
    /// with zero hits), which is distinct from that construction error.
    ///
    /// The ranking is a pure function of the index, the query, and the filter,
    /// so repeated calls are identical (AC2). Filtering is a post-ranking
    /// restriction: the BM25 statistics (idf, average length) are computed over
    /// the whole corpus, and the filter only drops hits outside the requested
    /// source(s) — the source filter never reshapes the ranking, only which of
    /// the ranked hits are returned.
    pub fn search_in(&self, query: &str, filter: &SourceFilter) -> Vec<Hit> {
        // A query with no tokens cannot match; return the empty (successful)
        // result up front. This also covers an empty/whitespace-only query.
        let query_tokens = tokenize(query);
        if query_tokens.is_empty() || self.n_docs == 0 {
            return Vec::new();
        }

        // Group the query's exact-match tokens by kind: a token that *exactly*
        // equals one of a section's structured fields (guideline code / command
        // key / lint id) lifts that section to the matching rank tier
        // (`plan.md` §6 "Rank exact guideline-code, command-name, and lint-ID
        // matches first"). Word/flag tokens are the "weaker" body matches the
        // boost sits above, so they contribute no tier.
        let (codes, commands, lints) = split_exact(&query_tokens);

        // Sum BM25 over the distinct query terms. Deduplicating on the token
        // string (via the `BTreeMap` accumulator below) keeps scoring
        // deterministic and independent of a repeated query term's order.
        // Issue #173: the posting key is lower-cased at build, so the query's
        // casing never decides whether a term matches.
        let mut scored: BTreeMap<usize, f64> = BTreeMap::new();
        for token in &query_tokens {
            let term = token.as_str().to_ascii_lowercase();
            self.score_term(&term, &mut scored);
            // issue #173: a hyphenated token the corpus does not carry as a
            // guideline code ("edition-related") is not an exact code match;
            // its readable parts ("edition", "related") still name the query's
            // topic, so they contribute as plain terms when the corpus indexes
            // them. The expansion is limited to two-part tokens — the
            // characteristic shape of a natural-language hyphenated compound —
            // so a nonsense hyphen run ("zzz-no-such-term-xyzzy") cannot fold
            // stray fragments into the results and break the no-match contract.
            if let Token::GuidelineCode(code) = token
                && !self.known_codes.contains(code)
                && code.split('-').count() == 2
            {
                for part in code.split('-') {
                    let part = part.to_ascii_lowercase();
                    if part.len() >= 3 && self.postings.contains_key(&part) {
                        self.score_term(&part, &mut scored);
                    }
                }
            }
            // issue #173: a command phrase also names its individual words. The
            // [033] merge folds a bare tool verb and the word after it into one
            // phrase ("rustdoc configuration"), but the corpus may carry only
            // the bare tool name ("rustdoc") — so when the corpus has no section
            // with the full phrase, the phrase's words still describe the query's
            // topic and contribute as plain terms, keeping the tool name
            // retrievable instead of silently swallowed by the merge.
            if let Token::Command(phrase) = token
                && !self.postings.contains_key(&term)
            {
                for part in phrase.split(' ') {
                    let part = part.to_ascii_lowercase();
                    if !part.is_empty() && self.postings.contains_key(&part) {
                        self.score_term(&part, &mut scored);
                    }
                }
            }
        }

        // Restrict to the requested source(s) *after* ranking, then apply the
        // exact-match boost and the tool affinity. The sort key is
        // (tier desc, primary-code desc, title-landing desc, score desc,
        // section id asc):
        //
        //   * `tier` is the categorical guarantee that an exact match precedes a
        //     body-only match — so a large lint catalog cannot crowd out a
        //     command-usage answer when the query names the command (AC2);
        //   * `primary_code` lifts the *primary* guideline explanation — the
        //     section whose own heading carries the `(C-…)` marker — above the
        //     standard-library / example sections that merely *inherit* the same
        //     code (issue #173: rank the primary guideline explanation first). It
        //     is a separate sort key, not folded into the score, so a primary
        //     explanation always precedes an inherited one even when the
        //     inherited section scored higher on raw BM25;
        //   * `title_landing` lifts the document *title* section whose heading
        //     names a distinctive query form above the sections below it that
        //     merely inherit the same breadcrumb (issue #173: prefer the
        //     primary heading over descendants) — "how do I write documentation
        //     tests" retrieves the *Documentation tests* title page, not only
        //     its attribute subsections. Like `primary_code` it is a separate
        //     sort key, not folded into the score, so the titled page always
        //     precedes its own descendants for a query that names its topic;
        //   * within a tier and primary/inherit/title status, the boosted
        //     `score`
        //     refines the order. Four additive components sit inside that
        //     score (issue #173): the tool affinity (a source the query
        //     *names*), the heading-match boost (a *distinctive* heading that
        //     names a query term), the landing-page lift (the named tool's
        //     title page), and the cross-source command lift (the command page
        //     a different source documents for a bare tool verb) — so "where do
        //     I set rustfmt configuration options" surfaces the rustfmt
        //     *Configurations* section, not a dense api-guidelines section that
        //     merely mentions the words;
        //   * `section id asc` is the total, deterministic tie-break (section
        //     ids are unique), preserving [034]'s deterministic total order.
        //
        // The ranking signal is computed over the whole corpus; the source
        // filter only decides which of the ranked hits are returned.
        // The source ids a query explicitly *names* — a bare tool verb or the
        // verb of a multi-word command phrase (issue #173 affinity).
        let named_sources = named_tool_sources(&query_tokens);
        // issue #173: the query's own *heading match forms* — each token
        // expanded through [`insert_heading_forms`] (itself, hyphenated parts,
        // simple-plural stem) — so a heading that *names* a query term in any
        // of those forms lifts its section (plan §6 "boost headings … over
        // body text"). The words of a [`Token::Command`] phrase are heading
        // forms in their own right ("rustfmt configuration" also names a
        // heading about `rustfmt`), so each word is expanded separately rather
        // than the whole phrase being one opaque form.
        let mut query_forms: BTreeSet<String> = BTreeSet::new();
        for token in &query_tokens {
            if let Token::Command(phrase) = token {
                for word in phrase.split_whitespace() {
                    insert_heading_forms(word, &mut query_forms);
                }
            } else {
                insert_heading_forms(token.as_str(), &mut query_forms);
            }
        }
        // issue #173: the command pages a *different* source documents for the
        // query's bare tool verbs (see [`command_page_docs`]).
        let mut cross_source_docs: BTreeSet<usize> = BTreeSet::new();
        for token in &query_tokens {
            if let Token::Word(w) = token {
                let lower = w.to_ascii_lowercase();
                if is_command_verb(&lower)
                    && let Some(docs) = self.command_page_docs.get(&lower)
                {
                    cross_source_docs.extend(docs.iter().copied());
                }
            }
        }
        let mut ranked: Vec<(u8, bool, bool, Hit)> = scored
            .into_iter()
            .filter(|(doc, _)| filter.contains(self.sections[*doc].source_id.as_str()))
            .map(|(doc, bm25)| {
                let section = &self.sections[doc];
                let (tier, boost) = section_boost(section, &codes, &commands, &lints);
                // A flat tool affinity when the section's source is one the query
                // explicitly names; it only ever adds, so it can never demote a
                // section below a weaker match it did not name.
                let affinity = if named_sources.contains(section.source_id.as_str()) {
                    TOOL_AFFINITY_BOOST
                } else {
                    0.0
                };
                // issue #173: the heading-match boost — additive, so it lifts a
                // section whose heading names a query term above body-only
                // matches without ever demoting one below a weaker match it did
                // not lift. Only *distinctive* heading forms lift: a form shared
                // by more than [`HEADING_FORM_MAX_DF`] sections is a chapter
                // breadcrumb or boilerplate, not a topic signal.
                let heading_boost = if self.heading_forms[doc].iter().any(|form| {
                    query_forms.contains(form)
                        && self
                            .heading_df
                            .get(form)
                            .is_some_and(|&df| df <= HEADING_FORM_MAX_DF)
                }) {
                    HEADING_MATCH_BOOST
                } else {
                    0.0
                };
                // issue #173: the landing-page lift for a named tool source (see
                // [`LANDING_BOOST`]) — the exact-match tier does not gate it:
                // the tier already orders exact matches first, and a bare tool
                // verb may carry the command tier while the named tool's landing
                // page is still the answer to "what options does rustc accept".
                let landing_boost = if named_sources.contains(section.source_id.as_str())
                    && section.heading_path.len() == 1
                {
                    LANDING_BOOST
                } else {
                    0.0
                };
                // issue #173: the cross-source command lift — a bare tool verb
                // also names the command page a *different* source documents
                // for it (see [`CROSS_SOURCE_COMMAND_BOOST`]).
                let cross_boost = if cross_source_docs.contains(&doc) {
                    CROSS_SOURCE_COMMAND_BOOST
                } else {
                    0.0
                };
                // issue #173: the title-match landing lift — for a one-element
                // heading path the section's heading forms *are* its title's
                // forms, so this is true when the document is titled with a
                // distinctive form the query names: the titled page answers a
                // query that names its topic, above the sections that merely
                // inherit the breadcrumb. It only reorders already-retrieved
                // sections (the `scored` set); it never retrieves a section the
                // query has no term for.
                //
                // The lift is *categorical*, so it demands a more distinctive
                // title signal than the additive heading boost: a matched form
                // of four characters or fewer (`type`, `code`, `name`, `test`)
                // is a short generic word that does not justify reordering a
                // document's title page for a query that merely contains it,
                // while the longer topic words (`rustfmt`, `documentation`,
                // `component`) do. Both the length and the document-frequency
                // guards apply to the same matched form.
                let title_landing = section.heading_path.len() == 1
                    && self.heading_forms[doc].iter().any(|form| {
                        form.len() >= 5
                            && query_forms.contains(form)
                            && self
                                .heading_df
                                .get(form)
                                .is_some_and(|&df| df <= HEADING_FORM_MAX_DF)
                    });
                (
                    tier,
                    primary_code_match(section, &codes),
                    title_landing,
                    Hit {
                        section_id: section.id.clone(),
                        score: bm25
                            + boost
                            + affinity
                            + landing_boost
                            + heading_boost
                            + cross_boost,
                    },
                )
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| {
                    b.3.score
                        .partial_cmp(&a.3.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.3.section_id.as_str().cmp(b.3.section_id.as_str()))
        });
        ranked.into_iter().map(|(_, _, _, hit)| hit).collect()
    }

    /// Resolve a server-issued [`SectionId`] to the full [`Section`] it names,
    /// or `None` when the snapshot carries no such section.
    ///
    /// This is the resolution primitive the [036] section read
    /// (`crate::reads::get_section`) builds on: a hit is a section the server
    /// can return in full, and a miss is the read's `UnknownSection` error. It
    /// looks the id up in the `id_index` hash map built at construction
    /// (issue #193: O(1) instead of the former linear scan) — the index
    /// already holds every section, so no manifest re-scan or re-parse is
    /// needed. Total: it never panics on a malformed or oversized ID,
    /// returning `None` instead.
    pub fn get(&self, id: &SectionId) -> Option<&Section> {
        self.id_index.get(id).map(|&doc| &self.sections[doc])
    }

    /// Rank the sections that contain any token of `query` within a single
    /// source named by `source` (its canonical id), in descending deterministic
    /// order.
    ///
    /// This is the fallible, single-source entry the `search_docs` handler's
    /// optional `source` maps onto: a `source` value that is **not** one of the
    /// eight canonical source ids fails with [`SearchError::UnsupportedSource`]
    /// (a clear, typed error with the valid ids as discoverable alternatives —
    /// `plan.md` §6 "unsupported source values produce clear validation
    /// errors"), **not** a silent empty result. A valid source that matches no
    /// section returns `Ok` of an empty `Vec` (a successful zero-hit search).
    #[cfg(test)]
    pub fn search_source(&self, query: &str, source: &str) -> Result<Vec<Hit>, SearchError> {
        let filter = SourceFilter::source(source)?;
        Ok(self.search_in(query, &filter))
    }

    /// Run a validated `search_docs` request across **every** source, returning
    /// a [`SearchResult`] with the count-bounded hits and (for a zero-hit search)
    /// helpful, non-fabricated next steps.
    ///
    /// This is [`run_in`](Self::run_in) with the all-sources filter — the
    /// `search_docs` entry for an omitted `source` (`plan.md` §6 "omission
    /// searches all sources"). The request is already validated at construction,
    /// so a blank or oversized query never reaches here: it failed at
    /// [`SearchRequest::new`] / [`SearchRequest::with_limit`].
    #[cfg(test)]
    pub fn run(&self, request: &SearchRequest) -> SearchResult {
        self.run_in(request, &SourceFilter::all())
    }

    /// Run a validated `search_docs` request restricted to `filter`, returning a
    /// count-bounded [`SearchResult`] with next steps when the query matched
    /// nothing.
    ///
    /// The query is the request's validated query and the filter is an already
    /// validated [`SourceFilter`] ([035]); the result holds at most
    /// [`SearchRequest::limit`] hits in ranking order. A query that matches no
    /// section in the filtered scope is a *successful* zero-hit result carrying
    /// [`next_steps`](SearchResult::next_steps); a blank or oversized query can
    /// never reach this path — it failed at request construction. The [037] byte
    /// cap and cursor pagination layer on top of this count-bounded result.
    pub fn run_in(&self, request: &SearchRequest, filter: &SourceFilter) -> SearchResult {
        // Rank over the validated, non-blank query through the single, unchanged
        // [034]/[035] seam.
        let matched = self.search_in(request.query(), filter);
        let limit = request.limit();
        // Whether the query matched anything is decided *before* the count limit
        // consumes the list: next steps key off the match count, not the
        // count-limited result, so a query that matched but was limited to zero
        // is not treated as a no-match.
        let no_match = matched.is_empty();
        // The count limit is applied here; the [037] byte cap + cursor pagination
        // layers on top at the MCP seam.
        let hits = matched.into_iter().take(limit).collect();
        let next_steps = if no_match {
            empty_result_next_steps()
        } else {
            Vec::new()
        };
        SearchResult {
            hits,
            limit,
            next_steps,
        }
    }

    /// Add `term`'s BM25 contributions to `scored` (issue #173: extracted from
    /// [`search_in`](Self::search_in) so the lower-cased query term and its
    /// alias parts share one scoring path). A term absent from the corpus
    /// contributes nothing.
    fn score_term(&self, term: &str, scored: &mut BTreeMap<usize, f64>) {
        let Some(posting) = self.postings.get(term) else {
            return; // term absent from the corpus: contributes nothing
        };
        let idf = self.idf(posting.len());
        for (&doc, &tf) in posting {
            let doc_len = self.doc_lens[doc];
            let norm = self.k1 * (1.0 - self.b + self.b * (doc_len as f64 / self.avg_doc_len));
            let contribution = idf * (tf as f64 * (self.k1 + 1.0)) / (tf as f64 + norm);
            *scored.entry(doc).or_insert(0.0) += contribution;
        }
    }

    /// The corpus-wide inverse-document-frequency factor for a term seen in
    /// `df` of `n_docs` documents, using the BM25 "+1" smoothing variant.
    ///
    /// The `+1` smoothing keeps the value **finite and panic-free** for any
    /// corpus: the denominator `df + 1` is always `>= 1` and the numerator
    /// `n_docs - df + 1` is always `>= 1` (since `df <= n_docs`), so the ratio
    /// is positive and `.ln()` is well-defined — it never divides by zero or
    /// logs a non-positive value. The result may, however, be slightly
    /// **negative** for a term present in nearly all documents: when
    /// `df == n_docs` the ratio is `1 / (n_docs + 1) < 1`, so
    /// `log(1 / (n_docs + 1)) < 0`. That is expected for the BM25 "+1" variant
    /// and is harmless to ranking. `df == 0` is never consulted, since `search`
    /// skips absent terms.
    fn idf(&self, df: usize) -> f64 {
        ((self.n_docs - df + 1) as f64 / (df + 1) as f64).ln()
    }
}

/// Fold a section's indexable fields into a token sequence.
///
/// The body plus the structured fields a query plausibly names
/// (`guideline_codes`, `command_keys`, `lint_ids`, `qualifications`) and the
/// heading/title breadcrumb are all tokenized through [`tokenize`], so the
/// atomic Rust/tooling forms survive as the tokens they are. This is the text
/// BM25 ranks over; the [035] exact-match boosts and [037] response bounds are
/// layered on the returned identities, not here.
fn section_tokens(section: &Section) -> Vec<Token> {
    use std::fmt::Write;

    let mut buf = String::new();
    // Body first (the bulk of the document).
    let _ = write!(buf, "{}", section.body);
    // The heading breadcrumb and document title: a query that names a section's
    // heading should rank it (plan.md §6 "boost headings … over body text");
    // the [035] boost multiplies this contribution, the fold is here.
    for h in &section.heading_path {
        let _ = write!(buf, "\n{h}");
    }
    let _ = write!(buf, "\n{}", section.doc_title);
    // The structured, query-facing fields, each as its own space-separated run
    // so their tokens index on their own.
    for field in [
        &section.guideline_codes,
        &section.command_keys,
        &section.lint_ids,
        &section.qualifications,
    ] {
        for value in field {
            let _ = write!(buf, "\n{value}");
        }
    }
    tokenize(&buf)
}

/// Split a query's tokens into the three exact-match sets (guideline codes,
/// command keys, lint ids), each a `BTreeSet` for deterministic membership.
///
/// Only the structured-field token kinds contribute: [`Token::Word`] and
/// [`Token::Flag`] are the "weaker" body/heading/identifier matches that sit
/// *below* an exact match (`plan.md` §6 "then boost headings and identifier
/// matches over body text"), so they lift no section's tier. The sets dedupe
/// and order the payloads, which keeps the boost (and therefore the ranking)
/// independent of the order a repeated exact term appears in the query.
fn split_exact(query_tokens: &[Token]) -> (BTreeSet<String>, BTreeSet<String>, BTreeSet<String>) {
    let mut codes = BTreeSet::new();
    let mut commands = BTreeSet::new();
    let mut lints = BTreeSet::new();
    for token in query_tokens {
        match token {
            Token::GuidelineCode(s) => {
                codes.insert(s.clone());
            }
            Token::Command(s) => {
                commands.insert(s.clone());
            }
            Token::LintId(s) => {
                lints.insert(s.clone());
            }
            Token::Word(s) => {
                // A *bare* documented command verb — a query of just `rustc`,
                // `cargo`, `rustup`, … with no subcommand — is still a
                // command-name match: the user named a tool by its verb and wants
                // that tool's command page. The [033] tokenizer keeps a bare verb
                // a `Word` (there is no subcommand to fuse into a `Command`
                // phrase), but for exact-match ranking a bare verb still names a
                // command key, so it lifts a section that carries the same verb as
                // a `command_keys` entry to the command tier. This is the general
                // rule "a bare command verb names its command page", not a
                // per-query special case: it uses the same `is_command_verb`
                // verb set the tokenizer already trusts, and it only *adds* a
                // section to the highest (command) tier — it can never demote a
                // weaker match, so it strengthens the exact-over-body guarantee
                // rather than weakening it.
                if is_command_verb(s) {
                    commands.insert(s.clone());
                }
            }
            Token::Flag(_) => {}
        }
    }
    (codes, commands, lints)
}

/// The exact-match rank `tier` and additive `boost` for `section` given the
/// query's exact-match sets (see [`split_exact`]).
///
/// The tier is the *highest-priority* exact match the section achieves: a
/// command-key match ([`EXACT_TIER_COMMAND`]) outranks a lint-id match
/// ([`EXACT_TIER_LINT`]), which outranks a guideline-code match
/// ([`EXACT_TIER_CODE`]); no exact match is [`EXACT_TIER_NONE`] (body/heading
/// only). The boost is the matching tier's additive score, folded into the BM25
/// score so the reported [`Hit::score`] grows with match strength. The
/// *ordering guarantee*, however, is the tier itself (the primary sort key in
/// [`SectionIndex::search_in`]), not these magnitudes — so an exact match
/// always precedes a body-only match regardless of the corpus's length
/// statistics, and a command-usage section is never crowded out by the
/// individual lint entries of a large catalog.
///
/// The match is exact string equality between a query token's payload and a
/// section's structured field, so `cargo clippy` matches a `command_keys` entry
/// of `"cargo clippy"` but not `"clippy"`, and `clippy::unwrap_used` matches a
/// `lint_ids` entry of the same but not a body mention of the words.
fn section_boost(
    section: &Section,
    codes: &BTreeSet<String>,
    commands: &BTreeSet<String>,
    lints: &BTreeSet<String>,
) -> (u8, f64) {
    // Command usage outranks the individual lint entries it would otherwise be
    // crowded out by (`plan.md` §6: "Keep a large lint catalog from crowding
    // out command-usage answers when the query names a command").
    if section
        .command_keys
        .iter()
        .any(|k| commands.contains(k.as_str()))
    {
        return (EXACT_TIER_COMMAND, EXACT_BOOST_COMMAND);
    }
    if section.lint_ids.iter().any(|l| lints.contains(l.as_str())) {
        return (EXACT_TIER_LINT, EXACT_BOOST_LINT);
    }
    if section
        .guideline_codes
        .iter()
        .any(|c| codes.contains(c.as_str()))
    {
        return (EXACT_TIER_CODE, EXACT_BOOST_CODE);
    }
    (EXACT_TIER_NONE, 0.0)
}

/// The source ids a query explicitly *names* — a bare tool verb (`rustfmt`,
/// `rustdoc`, `clippy`, `cargo`, `rustc`, `rustup`) or the verb of a multi-word
/// command phrase (`cargo doc` → `cargo`). Matched case-insensitively, so a
/// capitalized "Clippy" names `clippy` too. A query that names no tool yields an
/// empty set, so the affinity never fabricates a source.
///
/// This is the "rank primary guideline explanations first" signal of issue #173
/// for queries that name a tool by its (often lower-case) verb: the named source
///'s sections rise above coincidental matches from a larger source. It is keyed
/// off the verb set [`is_command_verb`] already trusts for the command tier, so
/// it is the same "a tool verb names its tool" rule, extended to a ranking
/// affinity rather than a hard tier — it cannot demote a section, only lift the
/// named source.
fn named_tool_sources(query_tokens: &[Token]) -> BTreeSet<String> {
    use Token::{Command, Flag, GuidelineCode, LintId, Word};
    query_tokens
        .iter()
        .filter_map(|token| match token {
            Word(word) => Some(word.as_str()),
            // A multi-word command names its verb's source (the first word).
            Command(cmd) => cmd.split_whitespace().next(),
            // A `lint::name` id already names `clippy`; the exact lint match
            // handles it, so it adds no separate source affinity.
            // A guideline code or a `-f`/`--flag` names no source.
            LintId(_) | GuidelineCode(_) | Flag(_) => None,
        })
        .filter_map(|word| {
            let lowered = word.to_ascii_lowercase();
            is_command_verb(&lowered).then_some(lowered)
        })
        .collect()
}

/// Whether `section` is the *primary* explanation for a matched guideline code —
/// its own leaf heading carries a `(C-…)` marker that is one of the codes the
/// query matched (`codes`). Used to lift the primary guideline explanation above
/// the standard-library / example sections that merely *inherit* the same code
/// (issue #173: rank the primary guideline explanation first, e.g. the
/// "Ad-hoc conversions (C-CONV)" heading over an inherited "More examples").
///
/// The marker check reuses the ingestion rule
/// [`crate::ingest::guideline_code_in`], so ranking and ingestion agree on what
/// a primary `(C-…)` heading is.
fn primary_code_match(section: &Section, codes: &BTreeSet<String>) -> bool {
    section
        .heading_path
        .last()
        .and_then(|heading| crate::ingest::guideline_code_in(heading))
        .map(|code| codes.contains(&code))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        ManifestBody, Release, SchemaVersion, SectionBuilder, SnapshotId, SnapshotManifest, Source,
        SourceId, Timestamp, Url,
    };
    use crate::pagination::{DEFAULT_HIT_LIMIT, MAX_HIT_LIMIT};

    /// Unique probe words, one per sample section, in the same order as
    /// `sample_sections`. Each word is embedded only in its own section's body,
    /// so a query for it resolves to exactly that section's `SectionId` — the
    /// AC1 coverage check ("every section is retrievable by an identity").
    const SAMPLE_PROBES: [&str; 5] = [
        "alphacargo",
        "bravocrustc",
        "charlieapi",
        "deltacode",
        "echoes",
    ];

    // --- Fixtures ---------------------------------------------------------

    /// A minimal, well-formed section at `(source, chapter)`, carrying the
    /// structured fields a query plausibly names so the ranking has something
    /// to match. `probe` is a single, unique word prefixed into the body so the
    /// section is retrievable by a term no other section shares. Built through
    /// `SectionBuilder` so the id and content hash are the consistent,
    /// recomputed values the model requires.
    fn section(
        source: &str,
        chapter: &str,
        probe: &str,
        body: &str,
        codes: &[String],
        cmds: &[String],
        lints: &[String],
    ) -> Section {
        SectionBuilder::new(
            SourceId::new(source).expect("a registry id builds a SourceId"),
            "Test doc",
            chapter,
            Url::new("https://doc.rust-lang.org/cargo/").expect("a valid URL"),
            format!("{probe} {body}"),
        )
        .guideline_codes(codes)
        .command_keys(cmds)
        .lint_ids(lints)
        .build()
        .expect("a well-formed section builds")
    }

    /// A snapshot that carries the given sections (the corpus the index builds
    /// over). Every other field is the minimal valid shape `SectionBuilder` / the
    /// manifest envelope require.
    fn snapshot(sections: Vec<Section>) -> SnapshotManifest {
        SnapshotManifest {
            schema_version: SchemaVersion::CURRENT,
            body: ManifestBody {
                snapshot_id: SnapshotId::new("rust-docs-search-test").expect("a valid snapshot id"),
                created_at: Timestamp::new("2026-10-30T00:00:00Z").expect("a valid timestamp"),
                parser_version: "test/1".into(),
                sources: vec![Source {
                    id: SourceId::new("cargo").expect("a registry id builds a SourceId"),
                    title: "The Cargo Book".into(),
                    entry_url: Url::new("https://doc.rust-lang.org/cargo/").expect("a valid URL"),
                    document_urls: vec![],
                    last_checked: None,
                    fetched_at: Timestamp::new("2026-10-30T00:00:00Z").expect("a valid timestamp"),
                    upstream_modified: None,
                    etag: None,
                    content_hash: crate::model::CorpusHash::compute(b"fixture"),
                    release: Release::default(),
                    parser: "test/1".into(),
                }],
                sections,
                checklist: vec![],
                commands: vec![],
                validation: Default::default(),
                attribution: vec![],
            },
        }
    }

    /// A small but multi-source corpus exercising distinct sources, a
    /// guideline-code section, a command-phrase section, a lint-id section, and
    /// a section whose text has no overlap with the others (the no-match
    /// control). Each section carries a unique probe word in its body so it is
    /// retrievable on its own.
    fn sample_sections() -> Vec<Section> {
        vec![
            section(
                "cargo",
                "commands/cargo-build",
                "alphacargo",
                "cargo build compiles the local package and its dependencies",
                &[],
                &["cargo build".to_string()],
                &[],
            ),
            section(
                "rustc",
                "options",
                "bravocrustc",
                "rustc accepts compiler options such as --no-default-features and -O",
                &[],
                &[],
                &[],
            ),
            section(
                "api-guidelines",
                "about",
                "charlieapi",
                "The guideline C-CONV prefers From and Into for conversions",
                &["C-CONV".to_string()],
                &[],
                &[],
            ),
            section(
                "clippy",
                "configuration",
                "deltacode",
                "The lint clippy::unwrap_used catches unwrap calls in production code",
                &[],
                &[],
                &["clippy::unwrap_used".to_string()],
            ),
            // A no-overlap control section: shares none of the query terms
            // above, so a query that names one of the others must never rank it
            // (the no-match / empty-result guarantee is exercised against it).
            section(
                "style-guide",
                "intro",
                "echoes",
                "whitespace and comment style notes",
                &[],
                &[],
                &[],
            ),
        ]
    }

    fn sample_snapshot() -> SnapshotManifest {
        snapshot(sample_sections())
    }

    // --- AC1: indexing covers every loaded source / section ---------------

    /// AC1: `build` indexes **every** section of the corpus, and each indexed
    /// section's identity resolves through the index — a query naming that
    /// section's distinctive term returns its `SectionId`.
    #[test]
    fn indexing_covers_every_section_and_produces_retrievable_identities() {
        let snap = sample_snapshot();
        let index = SectionIndex::build(&snap);

        // The index covers every loaded section.
        assert_eq!(
            index.doc_count(),
            snap.body.sections.len(),
            "the index must cover every loaded section"
        );
        assert_ne!(index.doc_count(), 0, "the corpus is non-empty");

        // Every section is retrievable by an identity: a query naming that
        // section's distinctive probe word returns a hit carrying its
        // `SectionId`, and the probe word is unique so exactly one section
        // resolves.
        let mut resolved: Vec<String> = Vec::new();
        for (i, section) in snap.body.sections.iter().enumerate() {
            let id = section.id.clone();
            let query = SAMPLE_PROBES[i];
            let hits = index.search(query);
            let got = Hit::section_ids(&hits);
            assert_eq!(
                got,
                vec![id.as_str().to_string()],
                "section {id:?} must be the sole hit for its probe {query:?}; got {got:?}"
            );
            resolved.push(id.as_str().to_string());
        }

        // The identities are distinct and complete: every loaded section's id
        // appears, exactly once, across the per-section retrievals.
        let mut expected: Vec<String> = snap
            .body
            .sections
            .iter()
            .map(|s| s.id.as_str().to_string())
            .collect();
        expected.sort_unstable();
        let mut got_ids = resolved.clone();
        got_ids.sort_unstable();
        assert_eq!(
            got_ids, expected,
            "every loaded section must resolve to its own identity, exactly once"
        );
    }

    /// AC1 over a *multi-source* corpus: sections from different sources are
    /// each indexed and retrievable under their own identities.
    #[test]
    fn every_source_section_is_indexed_and_resolvable() {
        let snap = sample_snapshot();
        let index = SectionIndex::build(&snap);
        // Four distinct sources are present and indexed.
        let mut sources: Vec<String> = snap
            .body
            .sections
            .iter()
            .map(|s| s.source_id.as_str().to_string())
            .collect();
        sources.sort_unstable();
        sources.dedup();
        assert!(
            sources.len() >= 3,
            "the sample corpus spans multiple sources"
        );
        // Each source's section resolves to its identity (a non-empty hit list
        // carrying that section's id), searched by its unique probe word.
        for (i, section) in snap.body.sections.iter().enumerate() {
            let got = Hit::section_ids(&index.search(SAMPLE_PROBES[i]));
            assert_eq!(
                got,
                vec![section.id.as_str().to_string()],
                "source section {section:?} must be retrievable by its probe {}",
                SAMPLE_PROBES[i]
            );
        }
    }

    /// AC1: an **empty corpus** yields an empty index whose `search` is the
    /// empty, successful result — never a panic.
    #[test]
    fn empty_corpus_yields_no_results_without_panicking() {
        let index = SectionIndex::build(&snapshot(Vec::new()));
        assert_eq!(index.doc_count(), 0);
        assert!(index.search("cargo build").is_empty());
        assert!(index.search("anything at all").is_empty());
        assert!(index.search("").is_empty());
    }

    // --- AC2: deterministic scoring and tie-breaking ----------------------

    /// AC2: building the same corpus twice and searching the same query yields
    /// **identical ordering and scores**, run several times (no randomness, no
    /// order dependence).
    #[test]
    fn build_and_search_are_deterministic_across_runs() {
        let snap = sample_snapshot();
        let a = SectionIndex::build(&snap);
        let b = SectionIndex::build(&snap);

        for query in [
            "cargo build",
            "C-CONV",
            "clippy::unwrap_used",
            "--no-default-features",
            "build dependencies",
            "",
            "nonexistent-term-xyzzy",
        ] {
            let ra = a.search(query);
            let rb = b.search(query);
            assert_eq!(
                Hit::section_ids(&ra),
                Hit::section_ids(&rb),
                "ordering must be identical for {query:?}"
            );
            assert_eq!(
                ra, rb,
                "scored hits (identity + score) must be identical for {query:?}"
            );
            // Repeated searches of one index agree too.
            for _ in 0..8 {
                assert_eq!(Hit::section_ids(&a.search(query)), Hit::section_ids(&ra));
                assert_eq!(a.search(query), ra, "scores stable for {query:?}");
            }
        }
    }

    /// AC2: when two sections score identically, the tie is broken by the
    /// section id string (a total, deterministic order), **not** by any
    /// iteration/insertion order. The two sections have identical indexable
    /// text, so they score exactly equal and are ordered purely by id.
    #[test]
    fn equal_scores_tie_break_by_section_id() {
        // Identical body, codes, commands, lints => identical token multiset =>
        // identical length and identical BM25 contribution for any query. The
        // two sections also share a source, so the source affinity that issue
        // #173 added to the score (a query that *names* a source lifts that
        // source's sections) is symmetric across the two and cannot
        // differentiate them: the id remains the sole tie-breaker. Making the
        // source identical — rather than differing — is what keeps the two
        // sections' scores equal now that the score carries a source signal.
        let a = section(
            "cargo",
            "aaa",
            "ignored",
            "cargo build compiles the package and its dependencies",
            &[],
            &["cargo build".to_string()],
            &[],
        );
        let b = section(
            "cargo",
            "zzz",
            "ignored",
            "cargo build compiles the package and its dependencies",
            &[],
            &["cargo build".to_string()],
            &[],
        );
        let index = SectionIndex::build(&snapshot(vec![b.clone(), a.clone()]));
        // Insert the higher-id section *first* to prove ordering does not follow
        // build/insertion order.

        let hits = index.search("cargo build dependencies");
        assert_eq!(hits.len(), 2, "both equal-score sections match the query");
        assert_eq!(
            hits[0].score, hits[1].score,
            "the two sections must score identically"
        );
        // Tie broken by id string: the lexicographically smaller id ranks first.
        let order: Vec<&str> = hits.iter().map(|h| h.section_id.as_str()).collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(
            order, sorted,
            "equal scores must be ordered by ascending section id"
        );
    }

    /// AC2 (no-remote guarantee): `search` reads only the in-memory index and
    /// the query string; it issues no I/O. Exercised here as an offline, pure
    /// call — no network, async, or `unsafe` path is reachable from `build`/
    /// `search`. A query with no matches returns an empty (successful) result
    /// rather than fabricating a hit or panicking.
    #[test]
    fn search_is_offline_and_no_match_is_empty() {
        let index = SectionIndex::build(&sample_snapshot());
        assert!(
            index.search("nonexistent-term-xyzzy").is_empty(),
            "a query with no matches is a successful, empty result"
        );
        assert!(index.search("").is_empty(), "a blank query yields no hits");
        assert!(
            index.search("   \t \n  ").is_empty(),
            "whitespace-only query is blank"
        );
    }

    // --- Ranking quality (sanity for the later [035] boosts) ---------------

    /// A guideline-code query surfaces only its section, mirroring the
    /// behavioural case "an exact `C-CONV` query returns its upstream
    /// explanation first". This is the *ranking* signal [035] will formalize
    /// with an explicit boost; the index already isolates the exact-code
    /// section.
    #[test]
    fn exact_guideline_code_resolves_its_section() {
        let index = SectionIndex::build(&sample_snapshot());
        let got = Hit::section_ids(&index.search("C-CONV"));
        let api = section(
            "api-guidelines",
            "about",
            "ignored",
            "ignored",
            &["C-CONV".to_string()],
            &[],
            &[],
        )
        .id;
        assert_eq!(
            got,
            vec![api.as_str().to_string()],
            "the C-CONV section must be the sole hit; got {got:?}"
        );
    }

    /// A command-phrase query surfaces the section documenting that command, and
    /// a lint-id query surfaces its lint section — the exact-name/lint cases
    /// the index must resolve without [035]'s explicit boosts.
    #[test]
    fn command_phrase_and_lint_id_queries_resolve_their_sections() {
        let index = SectionIndex::build(&sample_snapshot());

        let cmd = section(
            "cargo",
            "commands/cargo-build",
            "ignored",
            "cargo command reference text",
            &[],
            &["cargo build".to_string()],
            &[],
        )
        .id;
        let cmd_hits = index.search("cargo build");
        assert_eq!(
            Hit::section_ids(&cmd_hits).first().map(|s| s.as_str()),
            Some(cmd.as_str()),
            "`cargo build` must surface its command section"
        );

        let lint = section(
            "clippy",
            "configuration",
            "ignored",
            "lint configuration reference text",
            &[],
            &[],
            &["clippy::unwrap_used".to_string()],
        )
        .id;
        let lint_hits = index.search("clippy::unwrap_used");
        assert_eq!(
            Hit::section_ids(&lint_hits).first().map(|s| s.as_str()),
            Some(lint.as_str()),
            "`clippy::unwrap_used` must surface its lint section"
        );
    }

    /// A section that contains none of a query's terms must not appear in the
    /// results: a no-overlap query returns zero hits, never a fabricated one.
    #[test]
    fn a_no_overlap_query_returns_no_hits() {
        let index = SectionIndex::build(&sample_snapshot());
        // No section mentions `quantum chromodynamics`.
        assert!(index.search("quantum chromodynamics").is_empty());
    }

    /// A command-phrase query returns only the section that names the command —
    /// relevance is not a constant, and a no-overlap section is excluded.
    #[test]
    fn a_term_query_ranks_only_sections_containing_it() {
        let index = SectionIndex::build(&sample_snapshot());
        let got = Hit::section_ids(&index.search("cargo build"));
        assert!(
            got.iter()
                .any(|s| s.contains("cargo/commands%2Fcargo-build")),
            "the cargo-build section must match; got {got:?}"
        );
        assert!(
            !got.iter().any(|s| s.contains("style-guide")),
            "a no-overlap section must not match `cargo build`; got {got:?}"
        );
    }

    /// A singular query term reaches a section written in the plural (issue
    /// #173, review correction): `declarations` also indexes under
    /// `declaration`, so "module declaration" retrieves a section whose body
    /// only carries the plural form. The exact plural form still matches too —
    /// the alias is additive, never a replacement.
    #[test]
    fn a_singular_query_term_reaches_a_plural_written_section() {
        let manifest = snapshot(vec![section(
            "cargo",
            "items",
            "probeX",
            "module declarations must come before other items",
            &[],
            &[],
            &[],
        )]);
        let index = SectionIndex::build(&manifest);
        let singular = Hit::section_ids(&index.search("module declaration"));
        assert!(
            singular.iter().any(|s| s.contains("items")),
            "the singular query term must reach the plural-written section; got {singular:?}"
        );
        let plural = Hit::section_ids(&index.search("module declarations"));
        assert!(
            plural.iter().any(|s| s.contains("items")),
            "the exact plural form must still match; got {plural:?}"
        );
    }

    /// The plural-stem guards: regular `-s` plurals stem to their singular,
    /// `ies` plurals stem to `y`, and non-plural endings (`ss`, short words)
    /// are left intact so "access" never indexes under a bogus "acces".
    #[test]
    fn plural_stem_guards_keep_non_plurals_intact() {
        assert_eq!(
            simple_plural_stem("declarations"),
            Some("declaration".to_string())
        );
        assert_eq!(
            simple_plural_stem("dependencies"),
            Some("dependency".to_string())
        );
        assert_eq!(simple_plural_stem("access"), None);
        assert_eq!(simple_plural_stem("class"), None);
        assert_eq!(simple_plural_stem("this"), None);
        assert_eq!(simple_plural_stem("ties"), None);
        assert_eq!(simple_plural_stem("declaration"), None);
    }

    /// Token preservation end-to-end through the index: the atomic forms the
    /// [033] tokenizer protects (`as_`, `into_`, `--no-default-features`)
    /// survive as indexable terms and are retrievable.
    #[test]
    fn index_preserves_atomic_token_forms_end_to_end() {
        let built = section(
            "cargo",
            "commands/cargo-build",
            "ignored",
            "as_ and into_ conversions; --no-default-features is a flag",
            &[],
            &[],
            &[],
        );
        let index = SectionIndex::build(&snapshot(vec![built]));
        for q in ["as_", "into_", "--no-default-features"] {
            let got = Hit::section_ids(&index.search(q));
            assert!(!got.is_empty(), "atomic form {q:?} must be retrievable");
        }
    }

    // -------------------------------------------------------------------
    // Task [033] tokenizer regression tests — restored in [034].
    //
    // The [033] tokenizer is byte-for-byte unchanged and load-bearing (consumed
    // through `section_tokens` → `tokenize`), but the [034] index build replaced
    // this module's `#[cfg(test)]` body with index-only tests. Those are a
    // different layer and not a superset of these, so the tokenizer's own
    // regression coverage is restored here to coexist with the index tests.
    // -------------------------------------------------------------------

    /// The source substrings of the tokens, in order — a kind-agnostic view
    /// for asserting a phrase/word survives regardless of its tag.
    fn texts(tokens: &[Token]) -> Vec<&str> {
        tokens.iter().map(Token::as_str).collect()
    }

    // --- AC1: the required forms survive as whole tokens -------------------

    #[test]
    fn guideline_code_survives() {
        assert_eq!(
            tokenize("C-CONV"),
            vec![Token::GuidelineCode("C-CONV".to_string())]
        );
        assert_eq!(
            tokenize("follow E-RESCUE"),
            vec![
                Token::Word("follow".to_string()),
                Token::GuidelineCode("E-RESCUE".to_string()),
            ]
        );
    }

    #[test]
    fn identifier_with_trailing_underscore_survives() {
        for form in ["as_", "into_", "to_"] {
            assert_eq!(
                tokenize(form),
                vec![Token::Word(form.to_string())],
                "trailing-underscore identifier `{form}` must survive whole"
            );
        }
    }

    #[test]
    fn camelcase_type_names_survive_with_case() {
        for form in ["Send", "Sync"] {
            let tokens = tokenize(form);
            assert_eq!(tokens, vec![Token::Word(form.to_string())]);
            // Case is preserved: `Send` is not lower-cased to `send`.
            assert_ne!(tokens[0].as_str(), "send");
        }
    }

    #[test]
    fn command_phrase_survives_as_one_token() {
        assert_eq!(
            tokenize("cargo test"),
            vec![Token::Command("cargo test".to_string())]
        );
        assert_eq!(
            tokenize("run rustup show"),
            vec![
                Token::Word("run".to_string()),
                Token::Command("rustup show".to_string())
            ]
        );
    }

    #[test]
    fn long_flag_survives() {
        assert_eq!(
            tokenize("--no-default-features"),
            vec![Token::Flag("--no-default-features".to_string())]
        );
        assert_eq!(tokenize("-v"), vec![Token::Flag("-v".to_string())]);
    }

    #[test]
    fn lint_id_with_double_colon_survives() {
        assert_eq!(
            tokenize("clippy::unwrap_used"),
            vec![Token::LintId("clippy::unwrap_used".to_string())]
        );
        assert_eq!(
            tokenize("see std::fmt::Debug"),
            vec![
                Token::Word("see".to_string()),
                Token::LintId("std::fmt::Debug".to_string()),
            ]
        );
    }

    #[test]
    fn every_ac1_form_survives_in_mixed_text() {
        let tokens = tokenize(
            "Preserve C-CONV and clippy::unwrap_used; use cargo test \
             --no-default-features for a Send implementation (as_ and into_).",
        );
        let seen = texts(&tokens);
        for required in [
            "C-CONV",
            "clippy::unwrap_used",
            "cargo test",
            "--no-default-features",
            "Send",
            "as_",
            "into_",
        ] {
            assert!(
                seen.contains(&required),
                "mixed text must preserve `{required}`; got {seen:?}"
            );
        }
    }

    // --- AC2: determinism across repeated tokenization ---------------------

    #[test]
    fn tokenize_is_deterministic_repeated() {
        let samples = [
            "cargo test --no-default-features --locked",
            "C-CONV clippy::unwrap_used as_ Send",
            "rustup show; rustfmt --check",
            "std::fmt::Debug and E-RESCUE",
            "  mixed   spacing  and\ttabs\nand newlines",
            "",
            "   ",
            "only-punctuation ! @ # $ % ^ & * ()",
            "a-very-long-hyphenated-code-value-1",
        ];
        for sample in samples {
            let first = tokenize(sample);
            // Re-tokenize the same input several times; the sequence must be
            // identical every time (no ordering/randomness/load-order effect).
            for _ in 0..8 {
                assert_eq!(tokenize(sample), first, "non-deterministic for `{sample}`");
            }
        }
    }

    #[test]
    fn repeated_corpus_load_is_deterministic() {
        // Simulate "loading the same corpus" by tokenizing a fixed set of
        // documents, then loading it again, and asserting identical results.
        let corpus = [
            "Convert to Option: see the C-CONV guideline and into_ conversion.",
            "Run cargo test --locked to verify the build is reproducible.",
            "Enable clippy::unwrap_used to catch unwraps in production code.",
            "A Send + Sync bound is required for the Send implementation.",
            "Inspect the toolchain with rustup show.",
        ];
        let pass_one: Vec<Vec<Token>> = corpus.iter().map(|doc| tokenize(doc)).collect();
        let pass_two: Vec<Vec<Token>> = corpus.iter().map(|doc| tokenize(doc)).collect();
        assert_eq!(
            pass_one, pass_two,
            "repeated corpus loads must tokenize identically"
        );
    }

    // --- Edge cases / total (no-panic) behaviour ---------------------------

    #[test]
    fn empty_and_whitespace_input_yields_no_tokens() {
        assert!(tokenize("").is_empty());
        assert!(tokenize("   ").is_empty());
        assert!(tokenize("\t\n\r").is_empty());
    }

    #[test]
    fn punctuation_is_a_separator_and_is_dropped() {
        assert_eq!(
            tokenize("a, b. c"),
            vec![
                Token::Word("a".to_string()),
                Token::Word("b".to_string()),
                Token::Word("c".to_string()),
            ]
        );
    }

    #[test]
    fn a_single_colon_is_a_separator_but_double_colon_is_not() {
        // `a:b` -> two words (single colon separates); `a::b` -> one lint id.
        assert_eq!(
            tokenize("a:b"),
            vec![Token::Word("a".to_string()), Token::Word("b".to_string())]
        );
        assert_eq!(tokenize("a::b"), vec![Token::LintId("a::b".to_string())]);
    }

    #[test]
    fn multiple_flags_and_a_command_phrase() {
        assert_eq!(
            texts(&tokenize("cargo test --no-default-features --locked")),
            vec!["cargo test", "--no-default-features", "--locked"]
        );
    }

    #[test]
    fn flag_with_equals_splits_into_flag_and_value() {
        assert_eq!(
            texts(&tokenize("--features=dev")),
            vec!["--features", "dev"]
        );
    }

    #[test]
    fn a_command_verb_alone_stays_a_word() {
        // `rustc` with nothing after it is not a phrase; it stays a word.
        assert_eq!(tokenize("rustc"), vec![Token::Word("rustc".to_string())]);
        // A verb followed by a flag does not absorb the flag into a phrase.
        assert_eq!(texts(&tokenize("cargo -v")), vec!["cargo", "-v"]);
    }

    #[test]
    fn verb_absorbs_only_the_immediately_following_word() {
        // `cargo test suite` -> `cargo test` (phrase) then the bare word `suite`.
        assert_eq!(
            texts(&tokenize("cargo test suite")),
            vec!["cargo test", "suite"]
        );
    }

    #[test]
    fn a_bare_subcommand_word_is_not_a_phrase() {
        // `test` is not a command verb, so "run the test" keeps `test` a word.
        assert_eq!(texts(&tokenize("run the test")), vec!["run", "the", "test"]);
    }

    #[test]
    fn unicode_and_odd_input_does_not_panic() {
        // Total: arbitrary (even multi-byte / unusual) input tokenizes without
        // panicking and preserves the recognizable ASCII forms around it.
        let tokens = tokenize("café::CONV — C-CONV ƒ\u{1F600}\n");
        let out = texts(&tokens);
        // The multibyte pieces are non-identifier punctuation/chars (separators)
        // or stand alone; what matters is no panic and that `C-CONV` survives.
        assert!(out.contains(&"C-CONV"));
        assert!(out.iter().all(|t| !t.contains('\0')));
    }

    #[test]
    fn ordering_is_stable_and_left_to_right() {
        // Tokens appear in source order; no reordering.
        assert_eq!(
            texts(&tokenize("A B C-CONV clippy::x cargo test --f")),
            vec!["A", "B", "C-CONV", "clippy::x", "cargo test", "--f"]
        );
    }

    // --- Task [035]: exact-match boosts -----------------------------------

    /// AC1: an exact guideline-code match ranks its canonical section first,
    /// above a body-only mention of the same code — even when the body-only
    /// section mentions the code far more often.
    ///
    /// The corpus is built so the queried code is *rare*: it appears in only
    /// two of the many sections, so its BM25 idf is **positive** and raw
    /// frequency decides the plain ranking — the high-frequency body-only
    /// section wins on raw score. The exact match is lifted to first by its
    /// *tier* (the primary sort key), not by raw frequency, so this assertion
    /// **fails if the tier logic is removed**: with no tier the higher-frequency
    /// body-only section would rank first. This is the discriminating case the
    /// plain two-document version was not: under a negative idf the
    /// higher-frequency body-only section already ranked last without any tier.
    /// The large lint-catalog test below keeps the crowding case.
    #[test]
    fn exact_guideline_code_ranks_above_body_only_mention() {
        // Carries "C-CONV" as a structured guideline code; its body does not
        // mention the code, so its only "C-CONV" occurrence is the exact field.
        let exact = section(
            "api-guidelines",
            "about",
            "alphacode",
            "prefers From and Into for conversions between types",
            &["C-CONV".to_string()],
            &[],
            &[],
        );
        // Mentions "C-CONV" many times in prose, with no structured field: a
        // stronger frequency match that a plain (tier-free) ranking puts first,
        // because the code is rare enough for a positive idf.
        let body_only = section(
            "api-guidelines",
            "style",
            "betabody",
            "C-CONV C-CONV C-CONV C-CONV C-CONV C-CONV",
            &[],
            &[],
            &[],
        );
        // Noise sections that share no term with the query: they keep "C-CONV"
        // rare (df < n_docs / 2, a positive idf) so raw frequency — not the
        // tier — decides the plain ranking, and frequency favors body_only.
        let mut corpus = vec![body_only.clone(), exact.clone()];
        for i in 0..10 {
            corpus.push(section(
                "style-guide",
                &format!("noise/{i}"),
                &format!("noise{i}"),
                "general whitespace and comment style notes",
                &[],
                &[],
                &[],
            ));
        }
        let index = SectionIndex::build(&snapshot(corpus));
        let hits = index.search("C-CONV");
        assert_eq!(
            hits.len(),
            2,
            "only the two sections that mention the code match"
        );
        assert_eq!(
            hits[0].section_id, exact.id,
            "the exact-code section must rank first above the higher-frequency body mention (via its tier)"
        );
        assert_eq!(hits[1].section_id, body_only.id);
    }

    /// AC1: an exact lint-id match ranks its canonical entry first, above a
    /// body-only mention of the same lint id. As with the guideline-code case,
    /// the corpus is built so the lint id is *rare* (it appears in only two of
    /// the many sections), giving it a **positive** idf so raw frequency decides
    /// the plain ranking and favors the high-frequency body-only section. The
    /// exact match is lifted to first by its *tier*; the assertion **fails if the
    /// tier logic is removed** (the higher-frequency body-only section would then
    /// rank first).
    #[test]
    fn exact_lint_id_ranks_above_body_only_mention() {
        // Carries "clippy::unwrap_used" as a structured lint id; its body uses
        // the bare word `unwrap_used` but not the qualified id as a field.
        let exact = section(
            "clippy",
            "lints/unwrap-used",
            "alphalint",
            "the unwrap_used lint flags unwrap calls in production code",
            &[],
            &[],
            &["clippy::unwrap_used".to_string()],
        );
        // Mentions "clippy::unwrap_used" many times in prose as a qualified
        // lint id, with no structured field: a stronger frequency match that a
        // plain (tier-free) ranking puts first.
        let body_only = section(
            "clippy",
            "style",
            "betabody",
            "clippy::unwrap_used clippy::unwrap_used clippy::unwrap_used clippy::unwrap_used",
            &[],
            &[],
            &[],
        );
        // Noise sections that share no term with the query: they keep the lint id
        // rare (df < n_docs / 2, a positive idf) so raw frequency — not the tier
        // — decides the plain ranking, and frequency favors body_only.
        let mut corpus = vec![body_only.clone(), exact.clone()];
        for i in 0..10 {
            corpus.push(section(
                "clippy",
                &format!("noise/{i}"),
                &format!("noise{i}"),
                "general whitespace and comment style notes",
                &[],
                &[],
                &[],
            ));
        }
        let index = SectionIndex::build(&snapshot(corpus));
        let hits = index.search("clippy::unwrap_used");
        assert_eq!(
            hits.len(),
            2,
            "only the two sections that mention the lint id match"
        );
        assert_eq!(
            hits[0].section_id, exact.id,
            "the exact lint-id entry must rank first above the higher-frequency body mention (via its tier)"
        );
        assert_eq!(hits[1].section_id, body_only.id);
    }

    /// AC2: a large lint catalog must not crowd out a command-usage answer when
    /// the query names the command. Five clippy lint entries all mention the
    /// command in prose (a catalog a plain ranking could let dominate); one
    /// usage section carries the command as an exact key and must rank first.
    #[test]
    fn exact_command_not_crowded_out_by_large_lint_catalog() {
        // Each lint entry mentions "cargo clippy" in prose, so a plain ranking
        // of the catalog could bury the usage answer.
        let mut corpus = Vec::new();
        for i in 0..5 {
            corpus.push(section(
                "clippy",
                &format!("lints/lint-{i}"),
                &format!("beta{i}"),
                "run cargo clippy to find this clippy lint in the source",
                &[],
                &[],
                &[format!("clippy::lint_{i}")],
            ));
        }
        let usage = section(
            "clippy",
            "commands/cargo-clippy",
            "alphacargo",
            "cargo clippy runs the clippy lints over your crate",
            &[],
            &["cargo clippy".to_string()],
            &[],
        );
        corpus.push(usage.clone());
        let index = SectionIndex::build(&snapshot(corpus));
        let hits = index.search("cargo clippy");
        assert!(!hits.is_empty(), "the command query must retrieve sections");
        assert_eq!(
            hits[0].section_id, usage.id,
            "the exact command-usage section must rank first, not be crowded out by the catalog"
        );
    }

    /// AC2 (bare verb): a query of just a documented command verb — `rustdoc` with
    /// no subcommand — ranks the section that carries it as a `command_keys` entry
    /// first, above a body-only mention of the verb. The [033] tokenizer keeps a
    /// bare verb a `Word` (there is no subcommand to fuse into a `Command`
    /// phrase), so without this rule a bare tool name gets no exact-match tier and
    /// falls back to a length-normalized BM25 order a shorter sibling could win.
    /// The rule is **general** — it reuses the same `is_command_verb` set the
    /// tokenizer already trusts, so *any* documented verb names its command page —
    /// not a per-query special case. A distinct verb (`rustdoc`, not the `rustc`
    /// the [046] harness exercises) shows the behaviour does not hard-code a query.
    #[test]
    fn a_bare_command_verb_ranks_its_command_page_first() {
        // Carries "rustdoc" as a structured command key; the key is indexed as a
        // standalone `rustdoc` token (written as its own field run, *after* the
        // body/heading/title), so the bare query matches it.
        let usage = section(
            "rustdoc",
            "commands/rustdoc",
            "alphacmd",
            "the documentation generator and its command-line options",
            &[],
            &["rustdoc".to_string()],
            &[],
        );
        // A body-only sibling that also carries a standalone `rustdoc` token, so
        // the two sections genuinely compete. The flag `--help` sits between the
        // verb and the next word, so the [033] phrase-merge does *not* fold
        // `rustdoc` into a command phrase (it fuses a verb only with a following
        // *word*, never with a following flag), and `rustdoc` indexes as its own
        // body token — but the sibling carries no `command_keys` entry, so it
        // stays in the body-only (tier 0) tier.
        let sibling = section(
            "rustdoc",
            "reference/options",
            "betacmd",
            "a documentation generator, run rustdoc --help to generate docs",
            &[],
            &[],
            &[],
        );
        let corpus = vec![sibling, usage.clone()];
        let index = SectionIndex::build(&snapshot(corpus));
        let hits = index.search("rustdoc");
        assert_eq!(
            hits.len(),
            2,
            "both sections carry a standalone `rustdoc` token, so both match"
        );
        assert_eq!(
            hits[0].section_id, usage.id,
            "a bare documented command verb must rank its command page first, above a body-only mention"
        );
    }

    /// `search_in` with the empty (all-sources) filter is exactly the public
    /// `search`: the ranking path is shared, so an unfiltered search is a
    /// filtered one over every source — the boost layer does not distort it.
    #[test]
    fn search_in_all_filter_matches_public_search() {
        let index = SectionIndex::build(&sample_snapshot());
        for query in [
            "cargo build",
            "C-CONV",
            "clippy::unwrap_used",
            "",
            "no-such-term",
        ] {
            assert_eq!(
                index.search(query),
                index.search_in(query, &SourceFilter::all()),
                "an all-sources filter must equal the public search for {query:?}"
            );
        }
    }

    // --- Task [035]: source filtering --------------------------------------

    /// AC2: a source filter restricts the ranked hits to the requested source.
    /// Three sections in three sources all contain the query term; filtering to
    /// one source returns only that source's section.
    #[test]
    fn source_filter_restricts_to_one_source() {
        let cargo = section(
            "cargo",
            "a",
            "probe1",
            "the common term here",
            &[],
            &[],
            &[],
        );
        let rustc = section(
            "rustc",
            "b",
            "probe2",
            "the common term here",
            &[],
            &[],
            &[],
        );
        let clippy = section(
            "clippy",
            "c",
            "probe3",
            "the common term here",
            &[],
            &[],
            &[],
        );
        let index = SectionIndex::build(&snapshot(vec![
            cargo.clone(),
            rustc.clone(),
            clippy.clone(),
        ]));

        // No filter: all three match.
        assert_eq!(index.search("common").len(), 3);
        // Filter to cargo: only cargo's section.
        let filter = SourceFilter::source("cargo").expect("cargo is a valid source");
        let hits = index.search_in("common", &filter);
        assert_eq!(hits.len(), 1, "only the cargo section is returned");
        assert_eq!(hits[0].section_id, cargo.id);
    }

    /// An empty filter (or the public `search`) spans every source.
    #[test]
    fn source_filter_empty_means_all_sources() {
        let cargo = section("cargo", "a", "p1", "the common term here", &[], &[], &[]);
        let rustc = section("rustc", "b", "p2", "the common term here", &[], &[], &[]);
        let index = SectionIndex::build(&snapshot(vec![cargo.clone(), rustc.clone()]));
        assert_eq!(index.search_in("common", &SourceFilter::all()).len(), 2);
    }

    /// A filter may name several sources at once; only those sources are
    /// returned, in the ranked order.
    #[test]
    fn source_filter_accepts_multiple_sources() {
        let cargo = section("cargo", "a", "p1", "the common term here", &[], &[], &[]);
        let _rustc = section("rustc", "b", "p2", "the common term here", &[], &[], &[]);
        let clippy = section("clippy", "c", "p3", "the common term here", &[], &[], &[]);
        let index = SectionIndex::build(&snapshot(vec![cargo.clone(), _rustc, clippy.clone()]));
        let filter = SourceFilter::sources(["cargo", "clippy"]).expect("both ids are valid");
        let hits = index.search_in("common", &filter);
        let ids: Vec<&str> = hits.iter().map(|h| h.section_id.as_str()).collect();
        assert_eq!(hits.len(), 2, "only the two requested sources are returned");
        assert!(ids.iter().any(|id| *id == cargo.id.as_str()));
        assert!(ids.iter().any(|id| *id == clippy.id.as_str()));
    }

    /// F-035-3: an *empty* iterable passed to [`SourceFilter::sources`] means
    /// "no sources named": it yields the unrestricted [`all`](SourceFilter::all)
    /// filter — matching every source — rather than a vacuous "no sources" filter
    /// that would match nothing. This pins the constructor's documented intent so
    /// the empty case cannot silently regress to a matching-nothing filter.
    #[test]
    fn source_filter_empty_iterable_means_all_sources() {
        // A genuinely empty input is the unrestricted filter, not "no sources".
        let empty = SourceFilter::sources(Vec::<&str>::new()).expect("an empty iterable is valid");
        assert!(
            empty.is_all(),
            "an empty iterable must yield the all-sources filter"
        );
        assert_eq!(
            empty,
            SourceFilter::all(),
            "an empty iterable must equal `all()`"
        );
        // It therefore contains every source, verified through `contains`.
        for id in [
            "api-guidelines",
            "style-guide",
            "cargo",
            "rustc",
            "rustup",
            "rustfmt",
            "clippy",
            "rustdoc",
        ] {
            assert!(
                empty.contains(id),
                "the all-sources filter must contain {id}"
            );
        }
        // End-to-end: an empty-iterable filter spans the whole corpus, exactly
        // like the public `search` and an explicit `all()` filter.
        let cargo = section("cargo", "a", "p1", "the common term here", &[], &[], &[]);
        let rustc = section("rustc", "b", "p2", "the common term here", &[], &[], &[]);
        let clippy = section("clippy", "c", "p3", "the common term here", &[], &[], &[]);
        let index = SectionIndex::build(&snapshot(vec![cargo, rustc, clippy]));
        assert_eq!(
            index.search_in("common", &empty).len(),
            3,
            "an empty-iterable filter spans every source"
        );
    }

    /// AC2: an *unsupported* source is a typed error that names the bad value
    /// and lists the valid ids as discoverable alternatives — never a silent
    /// empty result.
    #[test]
    fn search_source_unsupported_is_a_typed_error() {
        let cargo = section("cargo", "a", "p1", "the common term here", &[], &[], &[]);
        let index = SectionIndex::build(&snapshot(vec![cargo]));
        let err = index
            .search_source("common", "not-a-real-source")
            .expect_err("an unknown source must be a typed error, not an empty Vec");
        let msg = err.to_string();
        assert!(
            msg.contains("not-a-real-source"),
            "the error names the bad value; got {msg:?}"
        );
        // The valid ids are surfaced as discoverable alternatives.
        for id in [
            "api-guidelines",
            "style-guide",
            "cargo",
            "rustc",
            "rustup",
            "rustfmt",
            "clippy",
            "rustdoc",
        ] {
            assert!(
                msg.contains(id),
                "the error lists the valid source id {id}; got {msg:?}"
            );
        }
    }

    /// A valid source that matches no section returns `Ok` of an empty `Vec` — a
    /// successful zero-hit search, distinct from the unsupported-source error.
    #[test]
    fn search_source_valid_source_no_match_is_empty() {
        let cargo = section("cargo", "a", "p1", "the common term here", &[], &[], &[]);
        let index = SectionIndex::build(&snapshot(vec![cargo]));
        // "rustc" is a valid source but has no section matching "common" here.
        let hits = index
            .search_source("common", "rustc")
            .expect("rustc is a valid source");
        assert!(
            hits.is_empty(),
            "a valid source with no match is an empty, successful result"
        );
    }

    /// Drift guard for [`SUPPORTED_SOURCES`]: the eight ids the
    /// [`SearchError::UnsupportedSource`] message advertises as the valid
    /// alternatives must equal the eight canonical ids of the
    /// [`SourceCollection`] registry, each via [`SourceCollection::id`]. If the
    /// constant and the registry ever disagree — an added, removed, renamed, or
    /// duplicated id, or a stray/blank token in the list — this fails, so the
    /// error message can never silently fall out of sync with the registry.
    #[test]
    fn supported_sources_match_registry() {
        // Parse the advertised, comma-joined list into its constituent ids.
        let advertised: Vec<&'static str> = SUPPORTED_SOURCES
            .split(", ")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .collect();
        // The registry's canonical ids.
        let registry: Vec<&'static str> = SourceCollection::ALL
            .iter()
            .map(SourceCollection::id)
            .collect();

        // The same set of ids, no more and no fewer (catches an added/removed/
        // renamed source and any stray or blank token in the list).
        let advertised_set: BTreeSet<&'static str> = advertised.iter().copied().collect();
        let registry_set: BTreeSet<&'static str> = registry.iter().copied().collect();
        assert_eq!(
            advertised_set, registry_set,
            "the advertised source list must equal the registry's ids"
        );
        assert_eq!(
            advertised.len(),
            registry.len(),
            "the advertised list must list exactly the registry's sources, no duplicates"
        );
        assert_eq!(
            registry_set.len(),
            8,
            "the registry has exactly the eight approved sources"
        );
    }

    // -------------------------------------------------------------------
    // Task [038]: query/limit validation + useful, non-fabricated results
    // -------------------------------------------------------------------

    /// AC1: a blank or whitespace-only query is a clear, typed error — never a
    /// silent empty result, never a panic. Both entry points reject it.
    #[test]
    fn blank_or_whitespace_query_is_a_clear_error() {
        for blank in ["", "   ", "\t\n", " \t \n "] {
            assert_eq!(
                SearchRequest::new(blank),
                Err(SearchError::BlankQuery),
                "a blank query {blank:?} must be a clear BlankQuery error"
            );
            // The limit overload validates the query before clamping.
            assert_eq!(
                SearchRequest::with_limit(blank, Some(5)),
                Err(SearchError::BlankQuery),
                "with_limit must reject a blank query {blank:?}"
            );
        }
    }

    /// AC1: a query over `MAX_QUERY_BYTES` UTF-8 bytes is a clear, typed error
    /// naming the offending length and the cap.
    #[test]
    fn query_over_1000_bytes_is_a_clear_error() {
        let too_long = "a".repeat(MAX_QUERY_BYTES + 1);
        let err = SearchRequest::new(&too_long).expect_err("an over-cap query fails");
        assert_eq!(
            err,
            SearchError::QueryTooLarge {
                bytes: MAX_QUERY_BYTES + 1,
                limit: MAX_QUERY_BYTES,
            }
        );
        // The message names both the length and the cap, so a caller can
        // correct from the error alone.
        let msg = err.to_string();
        assert!(
            msg.contains(&(MAX_QUERY_BYTES + 1).to_string()),
            "the error names the offending length; got {msg:?}"
        );
        assert!(
            msg.contains(&MAX_QUERY_BYTES.to_string()),
            "the error names the cap; got {msg:?}"
        );
    }

    /// AC1 (boundary): a query of exactly `MAX_QUERY_BYTES` UTF-8 bytes is
    /// accepted, with the default limit of five — the cap is on the byte length,
    /// not on the count being merely "near" it.
    #[test]
    fn a_query_of_exactly_1000_bytes_is_accepted() {
        let ok = "a".repeat(MAX_QUERY_BYTES);
        let req = SearchRequest::new(&ok).expect("a 1000-byte query is within the cap");
        assert_eq!(req.query().len(), MAX_QUERY_BYTES);
        assert_eq!(req.limit(), DEFAULT_HIT_LIMIT, "the default limit is five");
    }

    /// AC1: the default limit is five and a limit above the cap is clamped to
    /// twenty — the same clamp the [037] `paginate_items` layer applies. A `0`
    /// is honored (an empty page) and `None` is the default.
    #[test]
    fn default_limit_is_five_and_over_max_is_clamped() {
        assert_eq!(SearchRequest::new("cargo").unwrap().limit(), 5);
        assert_eq!(
            SearchRequest::with_limit("cargo", Some(100))
                .unwrap()
                .limit(),
            MAX_HIT_LIMIT,
            "a 100 limit is clamped to the cap"
        );
        assert_eq!(
            SearchRequest::with_limit("cargo", Some(MAX_HIT_LIMIT))
                .unwrap()
                .limit(),
            MAX_HIT_LIMIT
        );
        assert_eq!(
            SearchRequest::with_limit("cargo", Some(1)).unwrap().limit(),
            1
        );
        assert_eq!(
            SearchRequest::with_limit("cargo", Some(0)).unwrap().limit(),
            0,
            "a zero limit is honored, matching [037]"
        );
        assert_eq!(
            SearchRequest::with_limit("cargo", None).unwrap().limit(),
            DEFAULT_HIT_LIMIT,
            "a None limit is the default"
        );
    }

    /// AC1: the cap is measured on UTF-8 *bytes*, not on character count. A run
    /// of 334 `€` (3 bytes each = 1002 bytes) is rejected though it is only 334
    /// characters; 333 `€` (999 bytes) is accepted.
    #[test]
    fn query_length_is_measured_in_utf8_bytes_not_chars() {
        let just_under = "€".repeat(333); // 999 bytes, 333 chars
        assert!(SearchRequest::new(&just_under).is_ok());
        let just_over = "€".repeat(334); // 1002 bytes, 334 chars
        assert_eq!(
            SearchRequest::new(&just_over),
            Err(SearchError::QueryTooLarge {
                bytes: 1002,
                limit: MAX_QUERY_BYTES,
            })
        );
    }

    /// AC2: a valid query that matches no section is a *successful* zero-hit
    /// result carrying helpful, non-fabricated next steps.
    #[test]
    fn an_empty_search_succeeds_with_zero_hits_and_next_steps() {
        let index = SectionIndex::build(&sample_snapshot());
        let req = SearchRequest::new("quantum chromodynamics").expect("a valid query");
        let result = index.run(&req);
        assert!(result.hits.is_empty(), "a no-match query returns zero hits");
        assert_eq!(
            result.limit, DEFAULT_HIT_LIMIT,
            "the result records the effective limit"
        );
        assert!(
            !result.next_steps.is_empty(),
            "a zero-hit search carries helpful next steps"
        );

        // Non-fabricated: none of the next steps names a section id from the
        // corpus (which would be a fabricated "match"), and the guidance names
        // the real tools.
        let corpus_ids: Vec<String> = sample_snapshot()
            .body
            .sections
            .iter()
            .map(|s| s.id.as_str().to_string())
            .collect();
        for step in &result.next_steps {
            for id in &corpus_ids {
                assert!(
                    !step.contains(id),
                    "a next step must not name a fabricated match ({id:?}): {step:?}"
                );
            }
        }
        assert!(
            result.next_steps.iter().any(|s| s.contains("list_sources")),
            "the guidance references the real list_sources tool"
        );
        assert!(
            result.next_steps.iter().any(|s| s.contains("get_section")),
            "the guidance references the real get_section tool"
        );
    }

    /// AC2 contrast: a query that *does* match returns hits and no next steps —
    /// next steps are only for a zero-hit search, so a match is never padded,
    /// even when the count limit trims it to zero.
    #[test]
    fn a_matching_search_returns_hits_without_next_steps() {
        let index = SectionIndex::build(&sample_snapshot());
        // A query that matches, count-limited to zero: still a match, so no
        // next steps (there *are* matches, the caller just asked for none).
        let zero = SearchRequest::with_limit("C-CONV", Some(0)).expect("a valid query");
        let result = index.run(&zero);
        assert!(result.hits.is_empty(), "a zero limit returns no hits");
        assert!(
            result.next_steps.is_empty(),
            "a query with matches carries no next steps, even at a zero limit"
        );

        // The same query with the default limit returns its hit and no next steps.
        let def = SearchRequest::new("C-CONV").expect("a valid query");
        let result = index.run(&def);
        assert!(!result.hits.is_empty(), "an exact-code query matches");
        assert!(
            result.next_steps.is_empty(),
            "a match carries no next steps"
        );
    }

    /// AC2: a source filter that matches nothing is also a successful zero-hit
    /// result with next steps.
    #[test]
    fn a_filtered_empty_search_also_carries_next_steps() {
        let index = SectionIndex::build(&sample_snapshot());
        // "rustdoc" is a valid source with no section matching the query here.
        let filter = SourceFilter::source("rustdoc").expect("rustdoc is a valid source");
        let req = SearchRequest::new("cargo build").expect("a valid query");
        let result = index.run_in(&req, &filter);
        assert!(
            result.hits.is_empty(),
            "a filtered no-match returns zero hits"
        );
        assert!(
            !result.next_steps.is_empty(),
            "a filtered zero-hit search carries next steps"
        );
    }

    /// AC2: an empty corpus yields a zero-hit result with next steps — never a
    /// panic.
    #[test]
    fn an_empty_corpus_query_carries_next_steps() {
        let index = SectionIndex::build(&snapshot(Vec::new()));
        let req = SearchRequest::new("cargo build").expect("a valid query");
        let result = index.run(&req);
        assert!(result.hits.is_empty());
        assert!(!result.next_steps.is_empty());
    }

    /// AC1/AC2: `run` applies the validated count limit to the ranked hits — a
    /// query matching more than the limit returns exactly the limit, in ranked
    /// order, with no next steps (the query matched).
    #[test]
    fn run_applies_the_count_limit_to_the_hits() {
        // Ten sections all containing the term "sharedterm".
        let mut sections = Vec::new();
        for i in 0..10 {
            sections.push(section(
                "cargo",
                &format!("shared/{i}"),
                &format!("probe{i}"),
                "this section discusses sharedterm and probe",
                &[],
                &[],
                &[],
            ));
        }
        let index = SectionIndex::build(&snapshot(sections));

        // The default limit bounds ten matches to five hits.
        let req = SearchRequest::new("sharedterm").expect("a valid query");
        let result = index.run(&req);
        assert_eq!(
            result.hits.len(),
            DEFAULT_HIT_LIMIT,
            "the default limit bounds the hits to five"
        );
        assert!(
            result.next_steps.is_empty(),
            "a match carries no next steps"
        );

        // An explicit smaller limit further bounds the hits.
        let small = SearchRequest::with_limit("sharedterm", Some(2)).expect("a valid query");
        assert_eq!(
            index.run(&small).hits.len(),
            2,
            "an explicit limit of two bounds to two"
        );
    }
}
