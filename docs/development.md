# Development guide

This is the working guide for changing `reading-mcp`: where the code lives, which version constant
a change has to bump, which gate proves which kind of change, and how a release is cut. Every claim
here is checked against the source and the workflows it names; when this guide and the code disagree,
the code wins and this file should be fixed.

The docs index is [`docs/README.md`](README.md); the public overview is
[`../README.md`](../README.md).

---

## 1. Layout

Dependencies point inward, and `tests/architecture_boundaries.rs` enforces it:

```text
mcp ───────→ application ───────→ domain
                   ↑
                   │ ports
retrieval ─────────┤
security ──────────┤
parsing ───────────┤
infrastructure ────┘
runtime ───────────┘   (composition only)
```

`domain` must not depend on `mcp`, `rmcp`, `reqwest`, `lopdf`, `rusqlite`, `scraper` or `zip`;
`tests/architecture_boundaries.rs` enforces that.

### `src/domain` — identities, text and structure

Pure values and rules, no I/O. `Document`, `Section`, `Location`, `DocumentId`, `SectionId`,
`MediaType` and `ContentHash` live in `src/domain/mod.rs`; `NormalizedDocumentHash`,
`NormalizedTextRange` and `NormalizedTextIndex` (character offsets over a section's text) in
`src/domain/normalized_text.rs`. `src/domain/segmentation.rs` turns normalized section text into
paragraph and sentence ranges, and `src/domain/text_unit.rs` mints the persisted `TextUnit` /
`SentenceTextUnit` identities. `src/domain/text_locator.rs` is the full locator a `cite` returns.
`src/domain/normalized_block.rs` is the flat block model (paragraph, heading, list item, code, table,
blockquote), `src/domain/original_source.rs` the normalized-range → original-page binding, and
`src/domain/ocr.rs` + `src/domain/ocr_observations.rs` the typed OCR derivation and observation
evidence.

### `src/parsing` — bytes to a `Document`

`src/parsing/router.rs` selects a parser by media type; `src/parsing/mod.rs` is the public surface.
There is one parser per format: `text.rs`, `markdown.rs`, `html.rs`, `docx.rs`, `openapi.rs`,
`epub.rs` (with `epub_navigation.rs`, `epub_structure.rs` and the `epub_validator.rs` integrity
report) and `pdf.rs` (with `pdf_text_extract.rs`, `pdf_text_repair.rs`, `pdf_front_matter.rs`,
`pdf_type1_builtin.rs`/`pdf_type1_glyphs.rs`, `pdf_layout.rs` + `layout_pdf.rs` for the optional
PyMuPDF layout backend, `pdf_raster.rs` and `source_view.rs` for original-page rendering).
`archive.rs`, `charset.rs` and `blocking.rs` are shared helpers; `reliability.rs` re-validates
persisted EPUB facts.

### `src/application` — use cases over ports

One module per tool path: `open_document.rs`, `open_reading.rs`, `read_reading.rs`,
`outline_reading.rs`, `cite_reading.rs`, `search_document.rs`/`search_reading.rs`,
`get_text_units.rs`, `list_documents.rs`, `list_directories.rs`, `source_view.rs`. Reading state is
carried by `short_handle.rs` (`d<doc_key>~<checksum>.s<section>.p<paragraph>.<sentence>` and the
`b:` backward cursor), `handle_reading.rs` and the lazy re-ingest in `handle_recovery.rs`.
`text_unit_store.rs`/`text_unit_stream.rs` own the persisted unit stream, `locator_resolution.rs`
resolves locators and cursors, `section_rows.rs`/`body_order.rs` flatten trees and canonical body
order. All ports (`Parser`, `Retriever`, `SourcePolicy`, `DocumentRepository`, `TextUnitIndex`,
`SearchIndex`, caches, `SourceViewRenderer`) are declared in `ports.rs`; `reading_error.rs` is the
v2 error vocabulary, `reading_profile.rs` the capability/coverage profile.

### `src/infrastructure` — the adapters

`sqlite.rs` is the store: `SqliteDocumentRepository`, `SqliteTextUnitIndex`, the open-result store
and the migrations that accompany a store-version bump (`sqlite_support.rs` holds the schema
helpers). `sqlite_search_index.rs` + `lexical.rs` are the lexical search index (no FTS; scans the
stored section text), `file_cache.rs` the raw, parsed-PDF and source-view page caches,
`cache.rs` the `CachingRetriever`/`CachingParser` decorators and their cache key, `section_layout.rs`
the chunked section layout codec, `budget.rs` the resource limits, `observability.rs` telemetry,
`memory_*.rs` the in-memory test implementations, and the `ocr_*` modules the OCR worker, identity,
checkpoint and evidence plumbing.

### `src/mcp` — the tool surface

`server.rs` is the `ReadingMcpServer` and the seven `#[tool]` methods (`open`, `read`, `browse`,
`outline`, `search`, `cite`, `source_view`). `v2_contracts.rs` holds every request/view type and the
error body, including the `retry` builder (`retry_for`, `stale_read_retry`, `too_long_retry`).
`contracts.rs` holds the shared locator DTOs, `usage_log.rs` the opt-in privacy-safe usage log.

### `src/retrieval` and `src/security` — sources and their policy

`retrieval/file.rs` is the local-file retriever (only inside configured roots), `retrieval/http.rs`
the HTTPS retriever, `retrieval/revalidating_http.rs` the conditional-GET layer, `retrieval/auth.rs`
the auth-profile credentials, `retrieval/landing.rs` landing-page → PDF resolution, and
`retrieval/router.rs` the composition. `security/http.rs` is the SSRF scheme/host/DNS/IP policy.

### `src/runtime` — composition only

`runtime/config.rs` is `RuntimeConfig`, built from environment variables (see
[`runtime-configuration.md`](runtime-configuration.md)); `runtime/mod.rs` wires the real adapters
into the use cases and computes the `ingest_fingerprint` (`src/runtime/mod.rs:202-213`);
`runtime/ephemeral_state.rs` owns the temporary state directory. `src/bin/reading-mcp.rs` and
`src/bin/reading-mcp-http.rs` are thin entrypoints over this composition.

---

## 2. Version constants

A version constant is a promise: when the thing it names changes meaning, the constant changes, and
the constant decides what is thrown away. The four effects to keep apart:

- **parsed cache**: `CachingParser::cache_key` (`src/infrastructure/cache.rs:126-146`) keys a
  cached PDF parse by the raw bytes plus `NORMALIZATION_VERSION` and either
  `PDF_TEXT_EXTRACTION_VERSION` or the layout namespace;
- **open-result cache**: `OpenDocumentUseCase::open_result_fingerprint`
  (`src/application/open_document.rs:177-186`) keys a stored `open` result by every identity
  version below plus the package version and the search-index versions;
- **ingest fingerprint**: `current_ingest_fingerprint`
  (`src/application/open_document.rs:195-203`), stamped on each stored document row, decides whether
  the stored text units were produced by this binary and therefore whether `handle_recovery.rs`
  re-ingests lazily;
- **handle checksum**: `handle_checksum` (`src/application/short_handle.rs:117-136`) hashes the
  document id, the normalized document hash and `TEXT_SEGMENTATION_VERSION` (plus
  `PDF_SENTENCE_RULES_VERSION` for PDFs) into the four hex digits of every handle.

| Constant | Value | Defined in | What a bump invalidates |
| --- | --- | --- | --- |
| `NORMALIZATION_VERSION` | `reading-mcp-normalization/v12` | `src/domain/normalized_text.rs:20` | Parsed cache and open results; a persisted document with another value refuses to load (`StaleDocument`, `src/infrastructure/sqlite/mod.rs:6994-7003`), so the source must be reopened. |
| `NORMALIZED_DOCUMENT_HASH_VERSION` | `normalized-document-hash/v3` | `src/domain/normalized_text.rs:21` | The hash domain (`:24`), so every normalized hash changes → every handle checksum changes → every old handle is `stale_handle`; open results and ingest fingerprint re-ingest. |
| `TEXT_SEGMENTATION_VERSION` | `text-segmentation/v6` | `src/domain/text_unit.rs:32` | Handle checksums, TextUnit ids (`:253`, `:274`), the stored segmentation rows (`src/infrastructure/sqlite.rs:411`, `:8283`) and the ingest fingerprint: stored documents re-segment and old handles fail closed. |
| `PDF_SENTENCE_RULES_VERSION` | `pdf-sentence-rules/v4` | `src/domain/text_unit.rs:66` | PDF handle checksums only (`src/application/short_handle.rs:127-130`) and the ingest fingerprint: sentence boundaries inside already-split PDF paragraphs change without touching normalized text. |
| `TEXT_UNIT_STREAM_VERSION` | `text-unit-stream/v1` | `src/application/text_unit_stream.rs:17` | The shape/meaning of a stored section stream; part of the open-result key and the ingest fingerprint, so a document whose rows were written under another value re-ingests on its next open. |
| `TEXT_UNIT_STORE_VERSION` | `text-unit-store/v13` | `src/application/text_unit_stream.rs:31` | The whole stored unit index layout; the open-result key embeds it and stale open results are pruned (`src/infrastructure/sqlite.rs:3539-3544`), so every document re-ingests on its next open. The version history in the doc comment is the model to follow. |
| `TEXT_UNIT_ID_VERSION` | `text-unit-id/v1` | `src/domain/text_unit.rs:33` | Nothing today: the derivation hashes the literal domain `reading-mcp/text-unit-id/v1` (`:68`). A change to id derivation must change that domain **and** bump `TEXT_UNIT_STORE_VERSION` so stored ids are rebuilt. |
| `PDF_TEXT_EXTRACTION_VERSION` | `pdf-text-extraction/v10` | `src/parsing/pdf.rs:80` | The parsed cache for PDFs (`src/infrastructure/cache.rs:139-141`) and, through `ingest_fingerprint` (`src/runtime/mod.rs:209`), stored open results: every PDF re-extracts. Handles change only if the normalized text changed. The doc comment (`src/parsing/pdf.rs:17-79`) is the per-bump log. |
| `OPEN_RESULT_VERSION` | `open-result/v1` | `src/application/open_document.rs:22` | The open-result key shape only; a bump makes every stored open result a miss once. |
| `LEXICAL_TOKENIZER_VERSION` | `lexical-tokenizer/v2` | `src/application/ports.rs:39` | The tokenizer named in search results and the open-result key (`tokenizer_version`). |
| `LEXICAL_SEARCH_INDEX_VERSION` | `lexical-scan/v3` | `src/infrastructure/lexical.rs:25` | The search-index version in the open-result key (`index_version`). |
| `READING_PROFILE_SCHEMA_VERSION` | `reading-profile/v1` | `src/application/reading_profile.rs:8` | The profile embedded in an open result; part of the open-result key. |
| `NORMALIZED_BLOCK_MODEL_VERSION` | `normalized-block-model/v2` | `src/domain/normalized_block.rs:24` | The block projection's schema; a mismatch is rejected on read (`:227`). It is hashed into the normalized document hash, so changing the projection changes hashes and handles. |
| `ORIGINAL_SOURCE_BINDING_MODEL_VERSION` | `original-source-binding/v1` | `src/domain/original_source.rs:8` | The normalized-range → page binding schema; a mismatch is rejected (`:175`), and `cite`/`source_view` report it. |
| `SOURCE_VIEW_RASTER_RULE_VERSION` | `raster-coverage-50-bbox/v1` | `src/application/ports.rs:118` | The raster-coverage rule reported in `source_view` audit fields (`src/application/source_view.rs:534`). |
| `EPUB_VALIDATION_REPORT_VERSION` | `epub-structure-validator/v1` | `src/parsing/epub_validator.rs:16` | The persisted EPUB validation report; a mismatch is a reliability failure (`src/parsing/reliability.rs:198`). |

### When a change must bump which one

| The change | Bump |
| --- | --- |
| Default PDF extraction publishes different text or different section boundaries for the same bytes | `PDF_TEXT_EXTRACTION_VERSION` |
| PDF-only sentence boundary or guard rules change (abbreviations, initials, closers, the coarse guard) | `PDF_SENTENCE_RULES_VERSION` alone: it is in the handle checksum and in `current_ingest_fingerprint` (`src/application/open_document.rs:195-201`), so stored PDFs re-segment on first access without a re-extraction |
| Paragraph/sentence splitting changes for any format | `TEXT_SEGMENTATION_VERSION` |
| Normalized text, section content or the block projection changes | `NORMALIZATION_VERSION` (text) or `NORMALIZED_BLOCK_MODEL_VERSION` (projection) |
| Normalized-document hash inputs or algorithm change | `NORMALIZED_DOCUMENT_HASH_VERSION` |
| Stored unit/stream/table layout changes | `TEXT_UNIT_STORE_VERSION` (and `TEXT_UNIT_STREAM_VERSION` if the stream meaning changed) |
| Only the open-result payload shape changes | `OPEN_RESULT_VERSION` |
| Tokenizer, search-index or reading-profile semantics change | the matching constant |
| Original-page binding or raster rule changes | `ORIGINAL_SOURCE_BINDING_MODEL_VERSION` or `SOURCE_VIEW_RASTER_RULE_VERSION` |
| Pure refactor, telemetry, docs, CI, tests, a new non-PDF parser | nothing |

Two rules follow from the mechanism:

1. **Bumps are batched into one PR per deploy.** A deploy pays one re-extraction and one
   re-ingest, not one per change. The recent history is the pattern: #252 (PDF-6f), #254 (PDF-6g),
   #263 (#257) and #285 (#276/#282) are each a version bump PR that names the deploy it prepares.
2. **A handle must fail closed, not resolve to different text.** `TEXT_SEGMENTATION_VERSION` and
   `PDF_SENTENCE_RULES_VERSION` are in the checksum for exactly this reason; a change that alters
   which unit a handle names without changing the normalized text still needs the right bump.

### Stale handles and `retry` (#283)

A handle whose checksum no longer matches is `stale_handle`; it never silently reads another book.
The first handle read after a deploy lazily re-ingests that one document (`handle_recovery.rs`),
because that is the first moment the server can compare the old layout with the new one. When the
replacement transaction can prove where the old unit's text now is — its whitespace-stripped text
occurs exactly once in the current stripped section text — the error carries an executable `retry`:
`read.retry.from`, `cite`/`outline`/`source_view.retry.at`, `search.retry.doc`
(`src/mcp/v2_contracts.rs:541-613`). Deleted, changed or duplicated text gets no retry and the
pre-#283 error. The remap table is `handle_remap_v1`; the store version is deliberately not bumped
for it. A document handle maps structurally to the current document handle.

---

## 3. Gates

`CI` is required on every PR to `main`; the other gates are dispatched by hand for the changes that
need them. All workflows live in `.github/workflows/`. `gh workflow run <file> --ref <branch>` starts
a run on a branch; the inputs are the `workflow_dispatch` inputs declared in that file. (A
`workflow_dispatch` run needs the workflow to exist on the default branch; the `push` triggers on
`bench/**`, `docs/pdf6a-**` and `ingest-parity-*` are the historical way those gates ran before they
were merged.)

### `CI` — `.github/workflows/ci.yml`

The required status checks are `rust` and `package` (the `main protection` ruleset names exactly
those two). `rust` runs `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets
--all-features -- -D warnings`, `cargo test --locked --all-features`, the real PyMuPDF layout tests
(`python3 -m unittest discover -s tests/pdf_layout`) and `bash -n` on the deployment scripts.
`package` builds the release package with `scripts/package-release.sh` and uploads it; `portability`
then smoke-tests that artifact on four distro images. Run it on every PR:

```bash
gh workflow run ci.yml --ref <branch>
```

Local equivalent before pushing:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

### `Perf A/B` — `.github/workflows/perf-ab.yml`

Builds base and head and measures them interleaved on one runner: the 121-id PDF sweep corpus
(open seconds, peak RSS, extracted-text sha), 1,000 `read` and 150 `search` calls on a large EPUB,
and `source_view` on 100 pages. The read-path probes interleave at chunk granularity: inside every
round the base and head sessions stay open side by side and alternate chunks of the calls, so a
multi-second interference burst covers both sides equally instead of one side's whole round.
`scripts/perf-ab.py` computes per-id paired ratios (head over base,
same round, back to back); the reported metric is the median (p95) of those ratios. **The bar is
one-sided +5%**: only a positive delta beyond +5% fails; an improvement passes and is reported as
improved. A job whose metrics miss the bar is rerun once (`corpus-recheck` / `readpath-recheck`) and
judged on the recheck. The run's summary is the `Final analysis and summary` step's Markdown plus the
`perf-ab` artifact (`summary.md`, JSON); read the verdict, the per-metric deltas and the "Text
changes (reported, not gated)" and "Outcome changes" tables.

It runs automatically on PRs touching `src/**`, `Cargo.toml` or `Cargo.lock`; start it by hand with:

```bash
gh workflow run perf-ab.yml --ref <branch> -f base=main
```

Needed for any change to a read path, parsing hot loop, cache, store or allocation profile. A
correctness-only or docs change does not need it.

### `ingest-parity` — `.github/workflows/ingest-parity.yml`

Proves two binaries ingest the same bytes into the same stored facts. `scripts/ingest-parity.py`
opens each input with both binaries on fresh state directories and compares documents (parsed, after
reassembling stored section text and metadata), section layout, section text hashes, the rebuilt
section tree and body order, and the full v2 short-handle read stream byte for byte. It exits 1 on
any difference. Inputs: public-domain EPUBs, generated CJK/Markdown stress texts and generated text
PDFs.

```bash
gh workflow run ingest-parity.yml --ref <branch> -f base=main
```

Needed when a change is supposed to be output-neutral: refactors of storage, caches, section text
layout, body order or the read walk. It is the gate that proves "no text/locator change" claims.

### `pdf-quality` — `.github/workflows/pdf-quality.yml`

The PDF-6a harness (`scripts/pdf-quality.py`): per unit, measures long/short sentences, page
furniture (headers/footers/page numbers) and how they land in the stream, against a PyMuPDF
reference, under a 600 MB cap. Inputs: `only_ids`, `backend=default|layout`,
`keep_coarse_text`, `keep_pdf_sentence_text`.

```bash
gh workflow run pdf-quality.yml --ref <branch> -f backend=default
```

Needed for any change to PDF extraction, sentence splitting, the #139 fallback guard or page
furniture handling. It is measurement, not a pass/fail gate: compare the tables with the previous
run on `main` and quote the deltas in the PR.

### `pdf-sweep` — `.github/workflows/pdf-sweep.yml`

The PDF-5a wide sweep (`scripts/pdf-sweep.py`) over the committed 121-paper
`scripts/pdf-sweep-ids.txt`: outcome class, text quality, memory and timing per document. Start it
with `gh workflow run pdf-sweep.yml --ref <branch>` (`-f select=true` rebuilds the corpus list).
Needed for a broad PDF backend change where the question is "does any real paper regress?" — e.g. a
new extraction path, a new failure mode, a memory change.

### `pdf-corpus` — `.github/workflows/pdf-corpus.yml`

The PDF-1a 30-paper corpus (`scripts/pdf-corpus.py`) comparing the default backend with the layout
backend on the same papers, including the CJK group. Start it with
`gh workflow run pdf-corpus.yml --ref <branch>` (`-f select=true` rebuilds
`scripts/pdf-corpus-ids.txt`). Needed for layout-backend changes or a change to the default/layout
decision.

### `pdf-cjk` — `.github/workflows/pdf-cjk.yml`

The PDF-1b font-loss probe (`scripts/pdf-cjk.py`) over the committed 25-paper
`scripts/pdf-cjk-ids.txt`: which fonts lose CJK characters in the default backend, with a one-page
repro per paper. Start it with `gh workflow run pdf-cjk.yml --ref <branch>`. Needed for font
decoding, `/ToUnicode`, CMap, Type 1 or CJK gap/spacing changes.

### Which gate for which change

| Change | Gates |
| --- | --- |
| Any PR | `CI` |
| Read path, parsing hot loop, store, cache, allocation | `CI`, `Perf A/B` |
| Storage/cache/body-order refactor that must not change output | `CI`, `ingest-parity` |
| PDF extraction, sentence rules, guard, furniture | `CI`, `pdf-quality`, `Perf A/B` if hot |
| Broad PDF backend / failure-mode change | `CI`, `pdf-sweep`, `pdf-quality` |
| Layout backend or default-vs-layout decision | `CI`, `pdf-corpus`, `pdf-quality -f backend=layout` |
| Font decoding / CJK / CMap | `CI`, `pdf-cjk`, `pdf-sweep` if text changes |
| Docs only | `CI` |

---

## 4. Measurement tools: the censuses

The `investigate/*` branches hold reusable censuses. They are not merged (they are scratch
instruments), so run them from a checkout of the branch, with a release binary of the tree you are
measuring:

```bash
git fetch origin
git worktree add ../census origin/investigate/segmentation-census
python3 ../census/investigate/segc/census.py --binary target/release/reading-mcp \
  --state-dir .tmp/segc/state --sources .tmp/segc/sources.txt --out .tmp/segc/census
```

| Branch / script | Measures |
| --- | --- |
| `investigate/segmentation-census` — `investigate/segc/census.py` | Every sentence unit of a set of sources through `open` + one-unit `read`, classified into segmentation defects (over-long, fragment, glued, missing boundary, …), grouped by source kind. The tool to price a segmentation change. |
| `investigate/pdf-coarse-census` — `investigate/pdfc/census.py` | Why PDF text is still paragraph-only in sentence mode: the coarse paragraphs, their character share, and the #139 guard reason for each refusal, re-derived with the server's own rules imported from `scripts/pdf-guard-events.py` and `scripts/pdf6f-sentence-price.py`. The tool to price a guard change. |
| `investigate/page-furniture` — `investigate/pgf/census.py` | Running headers, footers, page numbers, stamps and review line numbers inside the reader's text: which survive, how they land (`own_unit`, `prefix`, `suffix`, `inside`), how many sentences they cut, what each detection option finds against a PyMuPDF positional reference, and the coarse share before/after stripping. Needs PyMuPDF (`--pymupdf-python`). |
| `investigate/open-blocks-read` — `obr/` | The SQLite wait/hold trace and read-connection prototype behind the read-pool change (#286); a historical probe, not a general census. |

Each script takes `--sources` as one input per line (a path, an `arxiv:<id>` or bare id, an http(s)
URL, or a JSON object line with an `id`), caches downloads under `--cache-dir`, and writes
`units.jsonl`/`census.md`-style output plus a stdout summary. Use a scratch directory outside the
repository for state, inputs and reports; never commit a private corpus or a text dump.

---

## 5. Tests

- **Unit tests** live next to the code in `#[cfg(test)]` modules (for example
  `src/application/short_handle.rs` tests the checksum, `src/infrastructure/cache.rs` the cache
  key). Prefer one here when the behaviour is a pure function.
- **Integration tests** are the files in `tests/`. Most v2 tool tests start a real server over stdio
  or HTTP through `tests/support/v2_mcp.rs` (`start_client`, `start_http_client`, `call`,
  `v2_open`, `v2_read`, `walk`, `reserve_port`, `build_pdf`, `epub_book`). A test that proves a
  tool contract should use that helper, not a mocked use case.
- **Fixtures** are in `tests/fixtures/`: `pdf_tex/` (Type 1 without `/ToUnicode`),
  `scanned_pdf/` (image-only and OCR shapes), `source_view/` (raster, mask, stream and corrupt-image
  PDFs, with `make_fixture.py`) and two golden text files for the mixed-page PDF. Small PDFs are
  built in-test with `lopdf` (`tests/support/v2_mcp.rs:388`, `tests/v2_handle_recovery.rs`).
- **Python tests** for the layout/render workers are in `tests/pdf_layout/` and run in CI with the
  pinned PyMuPDF environment (`scripts/pdf-layout/setup-pdf-layout.sh`).
- **Adding a test**: pick the closest existing file, reuse its fixture builders, assert on the
  tool payload (not on internals) for a contract, and on the pure function for a rule. Keep the
  fixture small and deterministic; a timing-sensitive test needs a generous deadline.
- **Privacy**: the repository is public. Tests and fixtures use invented text of the same shape
  ("Alpha one is the first sentence."); never a real book title, sentence or file name. Do not
  commit a private corpus, a state directory or a text dump.

---

## 6. The PR checklist

1. **One concern per PR.** A version bump, a behaviour fix and a docs update are separate PRs unless
   the bump exists only to deploy that fix (then the bump is the PR's deploy note).
2. **Check the diff before pushing**:

   ```bash
   git fetch origin && git diff --stat origin/main...HEAD
   ```

   It must list only the files this task changes. Never paste an old worktree's files into a new
   branch; that is how merged PRs get reverted.
3. **Run the gates** in §3 for the kind of change. Quote the run ids and the numbers in the body.
4. **Write the Deploy note**: which version constant was bumped, what re-ingests or re-extracts, and
   what a caller holding an old handle sees (usually `stale_handle` with or without `retry`).
5. **Privacy**: the repository is public. Report private-corpus results only as aggregate numbers
   ("7 private Chinese EPUBs: 779 → 0"), never per book, title, file name or quoted sentence.
6. **PR body**: set it with `gh api -X PATCH repos/liqiangcc/reading-mcp/pulls/<n> -F body=@<file>`
   and read it back with `gh pr view <n> --json body --jq .body` (`gh pr edit` is broken here).

---

## 7. Release

The release protocol is [`release-process.md`](release-process.md); packaging is
[`package-process.md`](package-process.md); deployment is
[`production-deployment.md`](production-deployment.md). The short version:

1. Bump `[package].version` in `Cargo.toml` in its own PR; the version is the single source of the
   release identity.
2. Run the Release Gate (the `CI` commands above plus the contract acceptance in
   `release-process.md` §5) on the frozen `main` commit, record the SHA, and open the Release Issue.
3. Create the tag `v<version>` on that exact commit. **Only admins may create `v*` tags**: the
   `release tags` ruleset covers `refs/tags/v*` with creation/update/deletion rules and an admin
   bypass. Tags are immutable; never move or recreate one.
4. Create the GitHub Release from the tag, with notes generated by `scripts/release-notes.py`
   (`docs/releases/` holds the drafts).
5. Upload the artifact by dispatching `package-release.yml` with the tag, the expected SHA, the
   target triple and `publish_assets=true`. It verifies the tag/SHA and uploads the archive and
   `SHA256SUMS` to the **existing** release; it does not create the release.
6. Deploy the exact artifact with the scripts in `scripts/` (`install-production.sh`,
   `deploy-production.sh`, `verify-production.sh`, `rollback-production.sh`) as described in
   `production-deployment.md`. Production never rebuilds with Cargo.
