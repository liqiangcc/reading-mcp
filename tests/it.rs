//! The integration tests, built as one binary.
//!
//! Cargo builds each top-level `tests/*.rs` as a test binary of its own, and each of those links the
//! whole crate: 124 links for a full build of the suite. `autotests = false` in `Cargo.toml` and
//! this file build them once instead. Every test file stays where it is and becomes a module here
//! through a `#[path]` declaration, so the suite keeps its file layout and its test names keep their
//! prefixes.
//!
//! A new test file needs one line in this file. With `autotests = false` an unregistered file would
//! never run, and `scripts/check-test-registry.py` fails the CI build for it.
//!
//! Five files set a process environment variable, which is process-global while the tests of one
//! binary run in parallel threads, and one measures the delta of a process-wide counter that every
//! other test increments too. Those six keep a `[[test]]` binary of their own: see `Cargo.toml`.

#[path = "architecture_boundaries.rs"]
mod architecture_boundaries;

#[path = "block_aware_text_unit_identity.rs"]
mod block_aware_text_unit_identity;

#[path = "cite_unit_page.rs"]
mod cite_unit_page;

#[path = "chunked_ingest_crash.rs"]
mod chunked_ingest_crash;

#[path = "directory_navigation.rs"]
mod directory_navigation;

#[path = "directory_navigation_broken_symlink.rs"]
mod directory_navigation_broken_symlink;

#[path = "discovery_continuation.rs"]
mod discovery_continuation;

#[path = "document_body_order.rs"]
mod document_body_order;

#[path = "document_light_cost.rs"]
mod document_light_cost;

#[path = "document_meta_store.rs"]
mod document_meta_store;

#[path = "document_meta_v2.rs"]
mod document_meta_v2;

#[path = "document_repository_arc.rs"]
mod document_repository_arc;

#[path = "document_section_rows.rs"]
mod document_section_rows;

#[path = "epub_navigation_map.rs"]
mod epub_navigation_map;

#[path = "epub_structure_reconciliation.rs"]
mod epub_structure_reconciliation;

#[path = "epub_structure_validator.rs"]
mod epub_structure_validator;

#[path = "extended_formats.rs"]
mod extended_formats;

#[path = "fallback_sentence_degradation.rs"]
mod fallback_sentence_degradation;

#[path = "json_exact_capacity.rs"]
mod json_exact_capacity;

#[path = "layout1_compact_layout.rs"]
mod layout1_compact_layout;

#[path = "lexical_identity_migration.rs"]
mod lexical_identity_migration;

#[path = "lexical_scan_parity.rs"]
mod lexical_scan_parity;

#[path = "lexical_text_unit_index.rs"]
mod lexical_text_unit_index;

#[path = "lexical_units_reuse.rs"]
mod lexical_units_reuse;

#[path = "light_readers.rs"]
mod light_readers;

#[path = "local_source_resolution.rs"]
mod local_source_resolution;

#[path = "media_type.rs"]
mod media_type;

#[path = "normalized_block_model.rs"]
mod normalized_block_model;

#[path = "normalized_block_nesting.rs"]
mod normalized_block_nesting;

#[path = "normalized_block_schema.rs"]
mod normalized_block_schema;

#[path = "normalized_text_index.rs"]
mod normalized_text_index;

#[path = "normalized_text_range.rs"]
mod normalized_text_range;

#[path = "observed_document_repository.rs"]
mod observed_document_repository;

#[path = "ocr_boundary_engine.rs"]
mod ocr_boundary_engine;

#[path = "ocr_ingestion_deadline.rs"]
mod ocr_ingestion_deadline;

#[path = "ocr_private_runtime.rs"]
mod ocr_private_runtime;

#[path = "ocr_real_engine.rs"]
mod ocr_real_engine;

#[path = "ocr_sandbox_runtime.rs"]
mod ocr_sandbox_runtime;

#[path = "open_reading_profile.rs"]
mod open_reading_profile;

#[path = "open_result_store.rs"]
mod open_result_store;

#[path = "open_segmentation_once.rs"]
mod open_segmentation_once;

#[path = "parser_isolation.rs"]
mod parser_isolation;

#[path = "parser_utf8_errors.rs"]
mod parser_utf8_errors;

#[path = "pdf4a_image_only.rs"]
mod pdf4a_image_only;

#[path = "pdf4b_ocr_required_hint.rs"]
mod pdf4b_ocr_required_hint;

#[path = "pdf6d_guard_pdf_only.rs"]
mod pdf6d_guard_pdf_only;

#[path = "pdf6e_guard_names.rs"]
mod pdf6e_guard_names;

#[path = "pdf7a_date_and_tables.rs"]
mod pdf7a_date_and_tables;

#[path = "pdf7c_glue_rules.rs"]
mod pdf7c_glue_rules;

#[path = "pdf7d_references_block.rs"]
mod pdf7d_references_block;

#[path = "pdf7e_guard_document_names.rs"]
mod pdf7e_guard_document_names;

#[path = "pdf7f_caption_second_line.rs"]
mod pdf7f_caption_second_line;

#[path = "pdf8a_exact_strings.rs"]
mod pdf8a_exact_strings;

#[path = "pdf_abstract_front_matter.rs"]
mod pdf_abstract_front_matter;

#[path = "pdf_heading_inference.rs"]
mod pdf_heading_inference;

#[path = "pdf_page_break_join.rs"]
mod pdf_page_break_join;

#[path = "pdf_tex_type1.rs"]
mod pdf_tex_type1;

#[path = "phase0_boundaries.rs"]
mod phase0_boundaries;

#[path = "phase1_local_reading.rs"]
mod phase1_local_reading;

#[path = "phase2_search_context.rs"]
mod phase2_search_context;

#[path = "phase3_html.rs"]
mod phase3_html;

#[path = "phase4_pdf.rs"]
mod phase4_pdf;

#[path = "phase5_http_security_cache.rs"]
mod phase5_http_security_cache;

#[path = "phase5_persistent_cache.rs"]
mod phase5_persistent_cache;

#[path = "phase7_http_convergence.rs"]
mod phase7_http_convergence;

#[path = "phase9_landing_resolution.rs"]
mod phase9_landing_resolution;

#[path = "point_query_readers.rs"]
mod point_query_readers;

#[path = "projection_boundary_engine.rs"]
mod projection_boundary_engine;

#[path = "raft_named_section_evidence.rs"]
mod raft_named_section_evidence;

#[path = "raw_cache_hygiene.rs"]
mod raw_cache_hygiene;

#[path = "read_pool.rs"]
mod read_pool;

#[path = "real_books_stream_parity.rs"]
mod real_books_stream_parity;

#[path = "release_hardening.rs"]
mod release_hardening;

#[path = "release_http.rs"]
mod release_http;

#[path = "search_compact_phrase.rs"]
mod search_compact_phrase;

#[path = "search_han_fold.rs"]
mod search_han_fold;

#[path = "search_index_compatibility.rs"]
mod search_index_compatibility;

#[path = "search_locator.rs"]
mod search_locator;

#[path = "search_prewarm.rs"]
mod search_prewarm;

#[path = "search_prewarm_after_open.rs"]
mod search_prewarm_after_open;

#[path = "search_scan_cache.rs"]
mod search_scan_cache;

#[path = "search_scan_differential.rs"]
mod search_scan_differential;

#[path = "search_scan_parity_books.rs"]
mod search_scan_parity_books;

#[path = "search_scan_profile.rs"]
mod search_scan_profile;

#[path = "search_total_page_parity.rs"]
mod search_total_page_parity;

#[path = "sec3_single_source.rs"]
mod sec3_single_source;

#[path = "section_location_encoding.rs"]
mod section_location_encoding;

#[path = "section_locator_hash.rs"]
mod section_locator_hash;

#[path = "section_text_content_store.rs"]
mod section_text_content_store;

#[path = "section_text_v3.rs"]
mod section_text_v3;

#[path = "segmentation_equivalence.rs"]
mod segmentation_equivalence;

#[path = "segmentation_speedups.rs"]
mod segmentation_speedups;

#[path = "sentence_locator.rs"]
mod sentence_locator;

#[path = "source_view.rs"]
mod source_view;

#[path = "source_view_page_binding.rs"]
mod source_view_page_binding;

#[path = "sql_section_text_units.rs"]
mod sql_section_text_units;

#[path = "sqlite_blocking_pool.rs"]
mod sqlite_blocking_pool;

#[path = "sqlite_document_persistence.rs"]
mod sqlite_document_persistence;

#[path = "sqlite_normalization_migration.rs"]
mod sqlite_normalization_migration;

#[path = "stdio_initialization_guard.rs"]
mod stdio_initialization_guard;

#[path = "storage_prune.rs"]
mod storage_prune;

#[path = "text_declared_charset.rs"]
mod text_declared_charset;

#[path = "text_unit_index.rs"]
mod text_unit_index;

#[path = "text_unit_index_invariants.rs"]
mod text_unit_index_invariants;

#[path = "text_unit_stream_sql.rs"]
mod text_unit_stream_sql;

#[path = "text_units_once.rs"]
mod text_units_once;

#[path = "tools_switch.rs"]
mod tools_switch;

#[path = "unit_text_slices.rs"]
mod unit_text_slices;

#[path = "usage_log.rs"]
mod usage_log;

#[path = "v2_acceptance_matrix.rs"]
mod v2_acceptance_matrix;

#[path = "v2_browse_open_journey.rs"]
mod v2_browse_open_journey;

#[path = "v2_coarse_paragraph_kind.rs"]
mod v2_coarse_paragraph_kind;

#[path = "v2_context_slice.rs"]
mod v2_context_slice;

#[path = "v2_handle_recovery.rs"]
mod v2_handle_recovery;

#[path = "v2_identity_fields.rs"]
mod v2_identity_fields;

#[path = "v2_ocr_mcp_http.rs"]
mod v2_ocr_mcp_http;

#[path = "v2_ocr_mcp_stdio.rs"]
mod v2_ocr_mcp_stdio;

#[path = "v2_ocr_private_mcp.rs"]
mod v2_ocr_private_mcp;

#[path = "v2_open_read.rs"]
mod v2_open_read;

#[path = "v2_outline_forest.rs"]
mod v2_outline_forest;

#[path = "v2_parsed_cache_pdf_only_stdio.rs"]
mod v2_parsed_cache_pdf_only_stdio;

#[path = "v2_phase6_mcp_stdio.rs"]
mod v2_phase6_mcp_stdio;

#[path = "v2_phase8_http_reading_lifecycle.rs"]
mod v2_phase8_http_reading_lifecycle;

#[path = "v2_precise_read.rs"]
mod v2_precise_read;

#[path = "v2_read_empty_section.rs"]
mod v2_read_empty_section;

#[path = "v2_read_continuation_mcp.rs"]
mod v2_read_continuation_mcp;

#[path = "v2_section_text_content_store.rs"]
mod v2_section_text_content_store;

#[path = "v2_source_view_http.rs"]
mod v2_source_view_http;

#[path = "v2_source_view_stdio.rs"]
mod v2_source_view_stdio;

#[path = "v2_tools.rs"]
mod v2_tools;

#[path = "verify_production_redaction_guard.rs"]
mod verify_production_redaction_guard;

// Shared helpers, once: the test files `use super::keyed_index` and so on, instead of including the
// file by path in each of them.
#[path = "support/keyed_index.rs"]
mod keyed_index;

#[path = "support/v2_mcp.rs"]
mod v2_mcp;
