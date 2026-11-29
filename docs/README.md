# Reading MCP documentation index

Every file under `docs/`, one line each. Start with [`development.md`](development.md) if you are
changing the code, and with [`../README.md`](../README.md) if you are running the server.

Status words used below: **current** (describes the code today), **implemented** (a design or
measurement whose change landed; the PR is named), **superseded** (kept for history, no longer the
contract), **measurement** (a data note, no product code change), **not pursued** (designed, never
landed).

## Start here

- [`development.md`](development.md) — the contributor guide: module layout, version constants and what each bump invalidates, gates, censuses, tests, the PR checklist and the release path.
- [`README.md`](README.md) — this index.

## Current reference — runtime, deployment and process

- [`runtime-configuration.md`](runtime-configuration.md) — every environment variable: state, resource budgets, HTTP/SSRF, auth profiles, telemetry, tool set, PDF layout and OCR.
- [`production-deployment.md`](production-deployment.md) — the production topology, identity chain, install/verify/rollback scripts and the tunnel service template.
- [`pdf-layout-deployment.md`](pdf-layout-deployment.md) — the optional PyMuPDF layout backend: dependencies, identity, version/reopen boundary and rollback.
- [`release-process.md`](release-process.md) — the source-release protocol: Release Issue, gate, freeze, immutable tag, GitHub Release, post-release verification.
- [`package-process.md`](package-process.md) — the packaging protocol: build once, archive/manifest/binary SHA256, no rebuild in production.
- [`requirements.md`](requirements.md) — goals, scope, safety requirements, non-goals and acceptance criteria.
- [`architecture.md`](architecture.md) — domain model, retriever/parser/search/cache boundaries, stable locators and SSRF design.
- [`design-principles.md`](design-principles.md) — separation of concerns, single responsibility, change-reason matrix, dependency direction and the architecture review checklist.

## Current reference — tools and contracts

- [`source-view.md`](source-view.md) — `source_view`: TextLocator → original page binding, audit identity, process isolation and resource limits.
- [`directory-navigation-contract.md`](directory-navigation-contract.md) — `browse` over authorized roots: entry kinds, security boundary and symlink rules.
- [`text-index-and-locator-design.md`](text-index-and-locator-design.md) — the text-index/locator architecture: addressing levels, TextUnit/Locator, character coordinates, segmentation version and continuation.
- [`normalized-text-range-contract.md`](normalized-text-range-contract.md) — normalized-document hash, normalization version, section-relative Unicode-scalar ranges and parsed-cache version constraints.
- [`paragraph-text-unit-index.md`](paragraph-text-unit-index.md) — block-aware deterministic paragraph segmentation, stable TextUnit identity, source order and coverage.
- [`sentence-locator-contract.md`](sentence-locator-contract.md) — deterministic sentence locators, paragraph ownership, technical-punctuation protection and native/coarse coverage.
- [`text-unit-enumeration-contract.md`](text-unit-enumeration-contract.md) — the enumeration contract behind `read`'s declared units: anchors, cursors, source-order pagination and completion.
- [`context-granularity-contract.md`](context-granularity-contract.md) — TextLocator-driven neighbor/container/structural context, stale validation and coarse source-preserving context.
- [`precise-read-locator-contract.md`](precise-read-locator-contract.md) — TextLocator → exact read, character ranges and exact-target continuation.
- [`search-locator-contract.md`](search-locator-contract.md) — search hit → handle handoff through the shared locator resolver.
- [`lexical-text-unit-index.md`](lexical-text-unit-index.md) — canonical lexical candidates, `lexical-tokenizer/v1`, CJK/technical-identifier search and the stored lexical index.
- [`epub-navigation-map-contract.md`](epub-navigation-map-contract.md) — EPUB 3 nav discovery, TOC/NCX hierarchy, href/fragment resolution and provenance facts.
- [`epub-structure-reconciliation-contract.md`](epub-structure-reconciliation-contract.md) — nav/NCX/heading/spine precedence, spine-authoritative order, `linear=no` and structural provenance.
- [`normalized-block-model-contract.md`](normalized-block-model-contract.md) — native HTML/XHTML block kinds, exact section-relative ranges, EPUB remap and block-aware identity input.
- [`epub-structure-validator-contract.md`](epub-structure-validator-contract.md) — persisted-fact integrity validation, error/degradation taxonomy and coverage.
- [`block-aware-text-unit-identity-migration.md`](block-aware-text-unit-identity-migration.md) — implemented block-aware segmentation and hash identity, `text-segmentation/v2`, stale fail-closed and lexical rebuild (ADR 0005).
- [`adr/0001-language-and-core-boundaries.md`](adr/0001-language-and-core-boundaries.md) — accepted: implementation language and the domain/application/infrastructure boundaries.
- [`adr/0002-text-index-locator-identity.md`](adr/0002-text-index-locator-identity.md) — accepted: normalized identity, TextLocator, ReadCursor, search candidates and derived indexes.
- [`adr/0003-epub-first-structure-reliability.md`](adr/0003-epub-first-structure-reliability.md) — accepted: EPUB structure precedence, provenance, degradation, validator and coverage.
- [`adr/0004-use-case-first-tool-contracts.md`](adr/0004-use-case-first-tool-contracts.md) — accepted: use-case-first tool contracts; the seven-tool v2 surface is the current form.
- [`adr/0005-block-aware-text-unit-identity.md`](adr/0005-block-aware-text-unit-identity.md) — accepted: block-aware segmentation/hash identity, fail-closed old locators, parsed cache v6 and lexical rebuild.
- [`adr/0006-open-reading-profile.md`](adr/0006-open-reading-profile.md) — superseded by #259: the v2 `open` answer does not carry a reading profile; callers read versions from `cite`.

## Guides and runbooks

- [`chatgpt-acceptance.md`](chatgpt-acceptance.md) — the ChatGPT / Secure MCP Tunnel acceptance runbook.
- [`CODEX_EXECUTION.md`](CODEX_EXECUTION.md) — the Codex execution protocol: entrypoint, task file, evidence and report rules.
- [`codex-execution-entrypoint.md`](codex-execution-entrypoint.md) — the short entrypoint that loads the execution protocol.
- [`codex-development-production-rollout-plan.README.md`](codex-development-production-rollout-plan.README.md) — how to read the rollout plan.
- [`codex-development-production-rollout-plan.md`](codex-development-production-rollout-plan.md) — historical rollout plan (development → release → production); superseded where it names the removed tunnel workflow and v1 tools.
- [`codex-sentence-reading-closure-amendment.md`](codex-sentence-reading-closure-amendment.md) — historical amendment closing the sentence-reading work.
- [`release-hardening-plan.md`](release-hardening-plan.md) — the v0.1 hardening matrix and release gate; historical but still the checklist of hardening areas.
- [`mvp.md`](mvp.md) — historical MVP implementation plan and the v0.1 convergence state.
- [`mvp-review.md`](mvp-review.md) — the pre-release architecture, security, contract and real-use review.
- [`phase5-security-cache.md`](phase5-security-cache.md) — historical phase note: HTTP retriever, SSRF/DNS/redirect evidence chain and cache boundaries.
- [`phase6-mcp-stdio.md`](phase6-mcp-stdio.md) — historical phase note: the real stdio binary and end-to-end tests.

## Design (historical)

Each design note carries the same status line at its top.

- [`design/layout1-compact-layout.md`](design/layout1-compact-layout.md) — implemented in #247: compact `section_layout_v2`/`section_layout_chunk_v2` rows.
- [`design/open-peak-memory-now.md`](design/open-peak-memory-now.md) — measurement (MEM-2a), no product code change; its one-off workflow was removed in #279.
- [`design/pdf-backend-data.md`](design/pdf-backend-data.md) — measurement (PDF-1a) in #208: 30 real papers, default vs layout.
- [`design/pdf-cjk-loss-data.md`](design/pdf-cjk-loss-data.md) — measurement (PDF-1b) in #210: which fonts lose CJK characters.
- [`design/pdf-open-time-and-cmap.md`](design/pdf-open-time-and-cmap.md) — measurement (PDF-2a) in #213: open-time breakdown and `/ToUnicode` CMap loss; the one-off workflow was removed in #279.
- [`design/pdf-sweep-data.md`](design/pdf-sweep-data.md) — measurement (PDF-5a) in #222: 121 real PDFs with the production backend.
- [`design/pdf1c-extraction.md`](design/pdf1c-extraction.md) — implemented in #212: read text in Form XObjects and `uniXXXX` fonts.
- [`design/pdf2c-open-memory.md`](design/pdf2c-open-memory.md) — implemented in #225: the open peak of a large PDF and the reductions that landed.
- [`design/pdf4a-image-only.md`](design/pdf4a-image-only.md) — implemented in #224: an image-only PDF reports `ocr_required`.
- [`design/pdf4b-ocr-required-hint.md`](design/pdf4b-ocr-required-hint.md) — implemented in #231: the v2 `ocr_required` answer names pages, characters and the two routes.
- [`design/pdf6a-text-quality.md`](design/pdf6a-text-quality.md) — measurement (PDF-6a) in #233; its ranked fixes landed in #237, #242, #251 and #253.
- [`design/pdf6d-guard-false-glue.md`](design/pdf6d-guard-false-glue.md) — implemented in #237: PDF prose stops tripping the #139 guard on model sizes and units.
- [`design/pdf6e-guard-main-events.md`](design/pdf6e-guard-main-events.md) — implemented in #242: a repeated camel-case name is no longer glue.
- [`design/pdf6f-guard-per-sentence.md`](design/pdf6f-guard-per-sentence.md) — implemented in #251: the #139 guard is judged per sentence in long PDF paragraphs.
- [`design/pdf6g-initials-et-al.md`](design/pdf6g-initials-et-al.md) — implemented in #253: initials and `et al.` stay inside one sentence; PDF handles fail closed.
- [`design/pdf7a-layout-backend-data.md`](design/pdf7a-layout-backend-data.md) — measurement (PDF-7a) in #238: the layout backend on the 121-paper corpus; the A/B input.
- [`design/pdf7b-a-positional-text.md`](design/pdf7b-a-positional-text.md) — not pursued: design only (#244); the staged implementation lives on the unmerged `feat/pdf7b1-positional-lines` branch and is not in `main`.
- [`design/r1c3-document-reads.md`](design/r1c3-document-reads.md) — implemented in #207: hot readers use the light document and stored body order.
- [`design/r2c4-cache-free-reads.md`](design/r2c4-cache-free-reads.md) — implemented in #201: cache-free O(page) reads with chunked rowid layout.
- [`design/sec2-point-query-reads.md`](design/sec2-point-query-reads.md) — implemented in #223: hot readers answer from the point-query rows.
- [`design/sec3-single-source-tree.md`](design/sec3-single-source-tree.md) — implemented in #226: one source for the section tree and the body order.
- [`design/sec3c-compact-locations.md`](design/sec3c-compact-locations.md) — implemented in #228: compact section locations.
- [`design/storage1-prune-stale-rows.md`](design/storage1-prune-stale-rows.md) — implemented in #230: prune stale open results and unreachable documents.
- [`design/v2-4a-measurement-in-v2.md`](design/v2-4a-measurement-in-v2.md) — implemented in #246: every measurement script gets a `--tools v2` mode; completed by v2-4b.
- [`design/v2-4b-delete-v1.md`](design/v2-4b-delete-v1.md) — implemented in #269 and #270: the nine v1 tools and their measurement paths are deleted (plan #249).
- [`discovery-continuation-design.md`](discovery-continuation-design.md) — implemented in #44 for the v1 `list_documents` cursor; superseded by the v2 `browse` surface, which takes no cursor (#269).
- [`epub-structure-reliability-design.md`](epub-structure-reliability-design.md) — implemented in #27, #28, #29 and #30: EPUB-first navigation, reconciliation, block model and validator (ADR 0003).
- [`named-section-boundary-contract.md`](named-section-boundary-contract.md) — implemented in #71 for the v1 `get_document_structure`; superseded by the v1 tool deletion (#269).
- [`named-section-boundary-design.md`](named-section-boundary-design.md) — implemented in #71 for the v1 `get_document_structure` scope gate; superseded by the v1 tool deletion (#269).
- [`open-reading-profile-design.md`](open-reading-profile-design.md) — implemented in #36; dropped for v2 in #259, so the v2 `open` answer carries no profile.
- [`structure-continuation-design.md`](structure-continuation-design.md) — implemented in #42 for the v1 structure cursor; superseded by the v1 tool deletion (#269).
- [`tool-contract-use-case-design.md`](tool-contract-use-case-design.md) — superseded: the historical use-case-first tool baseline; the current surface is the seven v2 tools (ADR 0004, #196-#203, #269).
- [`whole-document-reading-order-design.md`](whole-document-reading-order-design.md) — implemented in #46: canonical whole-document body order (`body-order/v1`).

## Release records

- [`releases/v0.5.0-draft.md`](releases/v0.5.0-draft.md) — draft release notes for v0.5.0 (no tag, no release; the owner decides).
- [`releases/v0.5.0-prs.md`](releases/v0.5.0-prs.md) — the per-PR evidence table for those notes, generated by `scripts/release-notes.py`.

## Task records

- [`tasks/124-resumable-ocr/design.md`](tasks/124-resumable-ocr/design.md) — #124: bounded per-page checkpoint design for resumable OCR ingestion.
- [`tasks/95-scanned-pdf/design.md`](tasks/95-scanned-pdf/design.md) — #95: bounded local OCR design for scanned PDFs.
- [`tasks/95-scanned-pdf/evidence.md`](tasks/95-scanned-pdf/evidence.md) — #95 stage A/B evidence and environment observations.
- [`tasks/95-scanned-pdf/evidence/disabled-mixed-coverage-v2.md`](tasks/95-scanned-pdf/evidence/disabled-mixed-coverage-v2.md) — OCR disabled: mixed pages do not publish missing body text.
- [`tasks/95-scanned-pdf/evidence/mixed-native-order-v5.md`](tasks/95-scanned-pdf/evidence/mixed-native-order-v5.md) — mixed-page native-order wiring, inspection v5.
- [`tasks/95-scanned-pdf/evidence/visual-projection-candidate-v1.md`](tasks/95-scanned-pdf/evidence/visual-projection-candidate-v1.md) — source-preserving classification projection candidate.
- [`tasks/95-scanned-pdf/implementation-evidence.md`](tasks/95-scanned-pdf/implementation-evidence.md) — #95 implementation evidence for the released and deployed change.
- [`tasks/95-scanned-pdf/layout-prerequisite.md`](tasks/95-scanned-pdf/layout-prerequisite.md) — #95 layout prerequisite review handoff.
- [`tasks/95-scanned-pdf/prompt.md`](tasks/95-scanned-pdf/prompt.md) — #95 executor handoff and stage gate.
