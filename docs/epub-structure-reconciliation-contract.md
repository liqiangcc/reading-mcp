# EPUB Structure Reconciliation Contract

> Status: Implemented P1 structure-reconciliation foundation
>
> Branch: `feat/epub-structure-reconciliation`
>
> Related: `docs/epub-navigation-map-contract.md`, `docs/normalized-block-model-contract.md`, `docs/adr/0003-epub-first-structure-reliability.md`

## 1. Goal

This increment turns the already-extracted EPUB navigation plane into canonical Section structure without conflating publisher navigation order with EPUB spine/source order.

```text
manifest        = publication resources
spine           = source / reading-order plane
EPUB nav / NCX  = publisher hierarchy / labels
XHTML headings  = fallback structural boundaries
```

The reconciliation result preserves canonical readable text while selecting the strongest structural evidence that can be proven against an existing source boundary.

## 2. Structural precedence

The accepted precedence is implemented:

```text
EPUB 3 toc nav
        ↓
legacy NCX
        ↓
XHTML heading
        ↓
spine-item fallback
```

Precedence means a stronger source may supply canonical title/parentage for a Section when it resolves to a real Section boundary. It does **not** mean navigation order replaces spine/source order.

## 3. Spine remains authoritative for source order

Canonical Section ordering is derived from parsed spine order and source order inside each spine resource.

```text
spine item 1 Sections
→ spine item 2 Sections
→ ...
```

Navigation can alter hierarchy/labels but cannot reverse canonical sibling/root ordering to match a malformed or differently ordered TOC.

A conflict is recorded as:

```text
navigation_order_conflicts_spine_order
```

The canonical tree still uses spine/source order.

## 4. Navigation maps only to proven Section boundaries

A navigation node may become structural authority only when its resolved target maps to an existing canonical Section boundary.

### Resolved heading fragment

```text
nav href → XHTML fragment
fragment == existing Section.location.anchor
→ navigation may supply canonical title/parentage
```

### Whole-document target

A `resolved_document` target maps to the first canonical Section in that content document.

### Missing fragment

A `missing_fragment` may degrade to the first canonical Section in the resolved document, with:

```text
navigation_missing_fragment_document_fallback
```

The lost fragment precision remains visible.

### Non-heading fragment

A fragment that exists in the XHTML DOM but does not correspond to an existing Section boundary does not fabricate a new Section:

```text
navigation_fragment_not_section_boundary
```

`normalized-block-model/v1` is now persisted and can preserve supported native body-block boundaries for validation and future explicitly versioned TextUnit migration. Its existence does not retroactively make every block a Section or silently change reconciliation semantics.

## 5. No TOC wrapper Sections or duplicated text

The reconciliation layer does not create empty Sections just to mirror publisher navigation containers.

It also does not duplicate `Section.content` when multiple navigation nodes point at the same source target.

The first navigation node targeting a Section is the structural owner. Later nodes targeting the same Section are retained as navigation aliases in the structure map:

```text
navigation_aliases[]
duplicate_navigation_target
```

Canonical source text remains present exactly once.

## 6. Publisher labels and hierarchy

When a mapped nav/NCX node has a non-empty label, that label becomes the canonical Section title.

Navigation parentage may replace weaker heading parentage only when the mapped parent occurs before the child in canonical source order.

If a navigation parent would violate source ordering, reconciliation keeps the source-derived parentage and records:

```text
navigation_parent_conflicts_source_order
```

If a navigation parent/ancestor cannot be mapped to a canonical Section boundary, source heading parentage remains and the degradation is explicit, with the count of affected nodes in the message:

```text
navigation_parent_unmapped
```

After successful navigation reparenting, `Section.location.section_path` and `Section.level` are recomputed from the final canonical tree. Original heading title/level remain available in structure provenance facts.

## 6a. In-chapter headings nest under the chapter the navigation names

Navigation hardly ever names every heading of a chapter. A navigation-unmapped Section that is a file-local root (no XHTML heading parent of its own — deeper headings already follow their nearest heading parent, which the adoption carries along) and shares its spine document with a navigation-owned Section is adopted by the nearest preceding navigation-owned file-local root of that document: the chapter its text belongs to. Headings that precede the chapter in the same document (front matter) and headings in documents the navigation never names are not adopted. The count is reported as:

```text
unmapped_in_chapter_sections_nested
```

## 6b. Backward-pointing container targets are re-anchored, never hijacking

A navigation node with children is a container (a volume, a part, a chapter with subsections). Publishers routinely give a volume/part container a bogus target — the volume title page never got an anchor, so the href points at whatever was convenient, sometimes an anchor deep inside the *previous* volume's content. A container whose target maps to content the navigation has already passed (an earlier node outside its subtree targets content at or after it) is backward-pointing. Resolving it verbatim would retitle the mis-anchored Section — a numbered subsection would appear in the outline under the volume's name.

Such a container is re-anchored to the first Section of the earliest wholly navigation-unmapped spine document immediately before the container's own subtree content: the volume front matter, which is exactly what the label names. A document only partly inside that unmapped run is real content of the preceding part of the book and is never entered. When no such document exists, the container keeps its structural ownership (its subtree's parentage still depends on it) but its label is **not** applied: the Section keeps its source heading title.

```text
navigation_container_target_reanchored
navigation_container_backward_target
```

The container's own target Section — backward or not — remains exactly one canonical Section; no wrapper Section is created.

## 7. Structural provenance

Each reconciled Section has one effective provenance:

```text
epub_nav
| epub_ncx
| xhtml_heading
| spine_item
```

The structure map also retains:

```text
source_title
source_level
canonical_title
canonical_level
canonical_parent_id
navigation_source_order?
navigation_resolution_status?
navigation_aliases[]
```

This separates the original XHTML evidence from the final canonical structural decision.

## 8. `linear=no` semantics

Every spine item records:

```text
spine_index
idref
linear
manifest_href?
resolved_entry_path?
media_type?
parse_status
```

Current parse statuses:

```text
parsed
missing_manifest
unsupported_media
```

`linear=no` means auxiliary reading-order content; it does **not** mean nonexistent content.

Supported XHTML/XML with `linear=no` is parsed and remains addressable/searchable/readable in the canonical Document. The structure map records its `linear=false` status so future traversal policies can distinguish primary and auxiliary sequences without deleting source material.

## 9. Fallback behavior

### XHTML heading fallback

A parsed heading Section not upgraded by nav/NCX keeps:

```text
provenance = xhtml_heading
```

### Spine-item fallback

A supported XHTML resource with no heading still remains addressable through the generic HTML document Section and is recorded as:

```text
provenance = spine_item
```

This prevents readable spine content from disappearing solely because it lacks a heading hierarchy.

## 10. Versioned structure map

Current parser fact:

```text
epub-structure-reconciliation/v1
```

It is serialized into:

```text
Document.metadata["epub_structure_map"]
```

Summary metadata includes:

```text
epub_structure_map_version
epub_structure_sections
epub_structure_applied_navigation_nodes
epub_linear_spine_items
epub_non_linear_spine_items
epub_structure_diagnostics
```

The map is provenance/diagnostic state derived during parsing; canonical `Document.root_sections` remains the source-facing normalized structure.

## 11. Normalization and identity

Structure reconciliation can change addressing-relevant canonical facts:

```text
Section.title
Section.parent_id
Section.level
Section.location.section_path
children/root hierarchy
```

That increment advanced Parsed Cache policy to `reading-mcp-normalization/v3`. The later normalized-block increment advances parser/cache policy again to:

```text
reading-mcp-normalization/v4
```

because persisted parser output and HTML text normalization change.

The normalized hash algorithm/version remains:

```text
normalized-document-hash/v1
```

No new hash algorithm was needed for reconciliation because hash v1 already includes canonical Section facts changed by reconciliation. Block metadata alone is not yet an input to current `text-segmentation/v1` identity, so the block-persistence increment also does not silently redefine hash v1 or existing TextUnit locators.

## 12. Acceptance evidence

Reconciliation tests cover:

- EPUB 3 publisher labels replacing XHTML heading titles only at proven boundaries;
- publisher navigation hierarchy reparenting Sections across spine documents;
- source text preserved without TOC wrapper/duplicate content;
- canonical root/sibling order remains spine order when navigation order conflicts;
- `linear=no` supported XHTML remains parsed and addressable;
- `linear` and spine parse status persisted in the structure map;
- non-heading DOM fragments do not fabricate canonical Sections;
- headingless readable XHTML gets `spine_item` fallback provenance;
- NCX can supply canonical structure while retaining `epub_ncx` provenance;
- normalization v2 Parsed Cache entries miss after the v3 upgrade;
- existing precise-read/TextUnit/search invariants remain governed by the resulting canonical Document.

The follow-on normalized-block tests additionally prove that reconciled Section IDs/content remain valid block owners after EPUB remapping and that native block maps survive repository recreation.

Release gate remains:

```text
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

## 13. Remaining non-goals after reconciliation + block persistence

The completed reconciliation and normalized-block increments still do not implement:

```text
block-aware Paragraph/Sentence identity migration
text-segmentation/v2
EPUB full structural/range/provenance validator
complete EPUB coverage report
SVG/fixed-layout precise reading
primary-only traversal Tool/mode
SearchIndex changes based on block identity
new MCP Tools
```

## 14. Next dependency

The next ADR 0003 increment is:

```text
feat/epub-structure-validator
```

It can now validate stable package/navigation/reconciliation facts together with `normalized-block-model/v1` exact owner/range/provenance facts. Validator/coverage evidence should precede any separately versioned change that makes Paragraph/Sentence identity depend on native block boundaries.
