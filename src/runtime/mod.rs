mod config;
mod ephemeral_state;

use std::sync::Arc;

pub(crate) use ephemeral_state::EphemeralStateDir;

use crate::application::cite_reading::CiteReadingUseCase;
use crate::application::handle_recovery::HandleRecovery;
use crate::application::list_directories::ListDirectoryUseCase;
use crate::application::list_documents::ListDocumentsUseCase;
use crate::application::open_document::OpenDocumentUseCase;
use crate::application::open_reading::OpenReadingUseCase;
use crate::application::outline_reading::OutlineReadingUseCase;
use crate::application::ports::{
    DocumentRepository, HttpUrlPolicy, OpenResultStore, ParsedDocumentCache, Parser,
    RawResourceCache, Retriever, SearchIndex, SourcePolicy, TextUnitIndex,
};
use crate::application::read_reading::ReadReadingUseCase;
use crate::application::search_document::SearchDocumentUseCase;
use crate::application::search_reading::SearchReadingUseCase;
use crate::application::source_view::SourceViewUseCase;
use crate::infrastructure::{
    BudgetedParser, BudgetedRetriever, CachingParser, FileParsedDocumentCache,
    FileRawResourceCache, FileSourceViewCache, ObservedDocumentRepository,
    ObservedParsedDocumentCache, ObservedParser, ObservedRawResourceCache, ObservedRetriever,
    ObservedSearchIndex, ObservedTextUnitIndex, SqliteDocumentRepository, SqliteOpenResultStore,
    SqliteSearchIndex, SqliteTextUnitIndex,
};
use crate::mcp::ReadingMcpServer;
use crate::parsing::{
    ArchiveLimits, FileProcessIsolatedPdfSourceViewRenderer, ParserRouter,
    PersistedDocumentReliabilityInspector,
};
use crate::retrieval::{
    EnvironmentCredentialProvider, HttpRetriever, LandingPageConfig, LandingPageRetriever,
    LimitedFileRetriever, RetrieverRouter, RevalidatingHttpRetriever, SourcePolicyRouter,
};
use crate::security::{HttpAccessPolicy, PublicHttpAccessPolicy};

pub use config::RuntimeConfig;

struct RuntimeComponents {
    raw_cache: Arc<dyn RawResourceCache>,
    /// The concrete cache `raw_cache` delegates to: `source_view`'s cached URL
    /// path locates entries on the same instance the retriever stores through,
    /// whether or not telemetry wraps the trait object.
    file_raw_cache: Arc<FileRawResourceCache>,
    parsed_cache: Arc<dyn ParsedDocumentCache>,
    repository: Arc<dyn DocumentRepository>,
    text_unit_index: Arc<dyn TextUnitIndex>,
    search_index: Arc<dyn SearchIndex>,
    open_results: Arc<dyn OpenResultStore>,
    source_view_cache: Arc<FileSourceViewCache>,
}

impl RuntimeComponents {
    fn observed(self) -> Self {
        Self {
            raw_cache: Arc::new(ObservedRawResourceCache::new(self.raw_cache)),
            file_raw_cache: self.file_raw_cache,
            parsed_cache: Arc::new(ObservedParsedDocumentCache::new(self.parsed_cache)),
            repository: Arc::new(ObservedDocumentRepository::new(self.repository)),
            text_unit_index: Arc::new(ObservedTextUnitIndex::new(self.text_unit_index)),
            search_index: Arc::new(ObservedSearchIndex::new(self.search_index)),
            open_results: self.open_results,
            source_view_cache: self.source_view_cache,
        }
    }
}

pub fn build_server(
    config: RuntimeConfig,
) -> Result<ReadingMcpServer, crate::application::ports::ApplicationError> {
    // Validate/discover once, before opening persistent state or querying caches.
    let identity = build_ocr_identity(&config)?;
    let http_policy = Arc::new(if config.allow_http {
        PublicHttpAccessPolicy::allow_http()
    } else {
        PublicHttpAccessPolicy::https_only()
    });
    let source_http_policy: Arc<dyn SourcePolicy> = http_policy.clone();
    let source_view_http_policy: Arc<dyn HttpUrlPolicy> = http_policy.clone();
    let retriever_http_policy: Arc<dyn HttpAccessPolicy> = http_policy;

    let file_source_policy =
        crate::retrieval::LocalFileSourcePolicy::allow_roots(config.local_roots.clone());
    let source_policy: Arc<dyn SourcePolicy> = Arc::new(SourcePolicyRouter::new(
        Arc::new(file_source_policy.clone()),
        source_http_policy,
    ));

    let (components, ephemeral_state) = build_state_components(&config)?;
    // The opt-in usage log writes under the same state directory the stores use; when the state
    // is ephemeral, so is the log. `None` state means the ephemeral directory `build_state_components`
    // created, which the server's ephemeral-state guard keeps alive for exactly the server's life.
    // Spawned here because `config` is partially moved below.
    let usage_state = usage_state_dir(&config, ephemeral_state.as_deref());
    let usage_log = crate::mcp::usage_log::build_usage_log(
        config.usage_log,
        config.usage_log_days,
        &usage_state,
    );
    let components = if config.telemetry {
        components.observed()
    } else {
        components
    };

    let landing_policy: Arc<dyn HttpAccessPolicy> = retriever_http_policy.clone();
    let http = Arc::new(HttpRetriever::with_credentials(
        retriever_http_policy,
        config.http.clone(),
        Arc::new(EnvironmentCredentialProvider),
    ));
    let http: Arc<dyn Retriever> =
        Arc::new(RevalidatingHttpRetriever::new(http, components.raw_cache));
    // The resolver sits above the revalidating retriever: the pure URL rules pick the PDF URL
    // before any fetch, so a reopen of a landing-page link revalidates the cached PDF exactly like
    // a direct PDF link, and a resolved target is fetched through the same cache and policy.
    let http: Arc<dyn Retriever> = Arc::new(LandingPageRetriever::new(
        http,
        landing_policy,
        LandingPageConfig {
            enabled: config.resolve_landing_pages,
            allow_http: config.allow_http,
        },
    ));
    let file: Arc<dyn Retriever> = Arc::new(LimitedFileRetriever::with_roots(
        config.resource_budget.max_document_bytes,
        config.local_roots.clone(),
    ));
    let retriever: Arc<dyn Retriever> = Arc::new(RetrieverRouter::new(file, http));
    let retriever: Arc<dyn Retriever> = Arc::new(BudgetedRetriever::new(
        retriever,
        config.resource_budget.max_document_bytes,
    ));
    let retriever: Arc<dyn Retriever> = if config.telemetry {
        Arc::new(ObservedRetriever::new(retriever))
    } else {
        retriever
    };

    let archive_limits = ArchiveLimits {
        max_entries: config.resource_budget.max_archive_entries,
        max_entry_bytes: config.resource_budget.max_archive_entry_bytes,
        max_total_bytes: config.resource_budget.max_archive_total_bytes,
    };
    let mut router = ParserRouter::release(config.resource_budget.max_pdf_pages, archive_limits);
    if let Some(python) = &config.pdf_layout_python {
        let parser_python = identity
            .as_ref()
            .and_then(|i| i.runtime_package.as_ref())
            .map(|p| std::path::PathBuf::from(&p.python_path))
            .unwrap_or_else(|| python.clone());
        let parser =
            crate::parsing::LayoutPdfParser::new(parser_python, config.resource_budget.clone());
        let parser = if let Some(identity) = &identity {
            parser
                .with_ocr_config(config.ocr_config())
                .with_ocr_identity(identity.clone())
                .with_systemd_ocr_sandbox()
        } else {
            parser
        };
        let parser = if config.ocr_enabled {
            if let (Some(root), Some(manifest)) =
                (&config.ocr_runtime_root, &config.ocr_runtime_manifest)
            {
                parser.with_ocr_runtime_package(root.clone(), manifest.clone())
            } else {
                parser
            }
        } else {
            parser
        };
        let parser = if let Some(state) = &config.state_dir {
            let store = Arc::new(crate::infrastructure::FileOcrEvidenceStore::new(
                state.join("ocr-evidence"),
            ));
            let parser = parser.with_evidence_store(store);
            // Durable per-page progress survives the hard 60s open deadline;
            // the soft bound lets the worker stop at a bounded unit and report
            // a typed retryable OCR_TIMEOUT instead of being killed mid-page.
            let checkpoints = Arc::new(crate::infrastructure::FileOcrCheckpointStore::new(
                state.join("ocr-checkpoints"),
            ));
            parser
                .with_checkpoint_store(checkpoints)
                .with_ocr_invocation_budget(
                    crate::infrastructure::OCR_PARSE_TIMEOUT - std::time::Duration::from_secs(10),
                )
        } else {
            parser
        };
        router = router.with_pdf_parser(Arc::new(parser));
    }
    let fingerprint = identity
        .as_ref()
        .map(|i| i.sha256.clone())
        .unwrap_or_else(|| "ocr-disabled/v1".into());
    // Everything that changes what the parser publishes for the same bytes; keys the stored open results.
    let mut ingest_fingerprint = format!(
        "{fingerprint}|pdf-layout={}|pdf-text={}",
        if config.pdf_layout_python.is_some() {
            crate::parsing::PDF_LAYOUT_CACHE_NAMESPACE
        } else {
            "off"
        },
        crate::parsing::PDF_TEXT_EXTRACTION_VERSION,
    );
    if let Ok(variant) = std::env::var("READING_MCP_TEST_EXTRACTION_VARIANT") {
        ingest_fingerprint.push_str("|test-extraction=");
        ingest_fingerprint.push_str(&variant);
    }
    let mut cached = CachingParser::new(Arc::new(router), components.parsed_cache)
        .with_ocr_fingerprint(fingerprint)
        .with_ocr_admission(config.ocr_enabled)
        .with_pdf_only(true);
    if config.pdf_layout_python.is_some() {
        cached = cached.with_pdf_namespace(crate::parsing::PDF_LAYOUT_CACHE_NAMESPACE);
    }
    let parser: Arc<dyn Parser> = Arc::new(cached);
    let parser: Arc<dyn Parser> = Arc::new(
        BudgetedParser::new(parser, config.resource_budget.clone())
            .with_ocr_budget(config.ocr_enabled),
    );
    let parser: Arc<dyn Parser> = if config.telemetry {
        Arc::new(ObservedParser::new(parser))
    } else {
        parser
    };

    let repository = components.repository;
    let text_unit_index = components.text_unit_index;
    let search_index = components.search_index;
    let open_results = components.open_results;
    let mut source_view_renderer =
        FileProcessIsolatedPdfSourceViewRenderer::current_executable(config.source_view.timeout)?;
    if let Some(python) = &config.pdf_layout_python {
        source_view_renderer = source_view_renderer.with_pymupdf(python.clone());
    }
    let source_view_renderer = Arc::new(source_view_renderer);
    let source_view = Arc::new(
        SourceViewUseCase::new(
            repository.clone(),
            retriever.clone(),
            source_view_renderer,
            config.source_view,
        )
        .with_text_unit_index(text_unit_index.clone())
        .with_local_source_access(Arc::new(crate::retrieval::LocalFileSourceAccess::new(
            file_source_policy,
            config.resource_budget.max_document_bytes,
        )))
        // The same `FileRawResourceCache` instance the revalidating retriever
        // stores through, the same HTTP policy (URL-level only), and the
        // document size limit the budget enforces.
        .with_url_source_cache(
            components.file_raw_cache,
            source_view_http_policy,
            config.resource_budget.max_document_bytes,
        )
        .with_render_cache(components.source_view_cache),
    );
    let open_document = Arc::new(
        OpenDocumentUseCase::with_text_unit_index(
            source_policy,
            retriever,
            parser,
            repository.clone(),
            text_unit_index.clone(),
            search_index.clone(),
        )
        .with_reliability_inspector(Arc::new(PersistedDocumentReliabilityInspector))
        .with_ocr_budget(config.ocr_enabled)
        .with_open_result_store(open_results, ingest_fingerprint),
    );
    let list_documents = Arc::new(ListDocumentsUseCase::new(config.local_roots.clone()));
    let list_directory = Arc::new(ListDirectoryUseCase::new(config.local_roots.clone()));
    let search_document = Arc::new(
        SearchDocumentUseCase::new(search_index, repository.clone())
            .with_text_unit_index(text_unit_index.clone()),
    );
    let open_reading = Arc::new(OpenReadingUseCase::new(
        open_document.clone(),
        repository.clone(),
        text_unit_index.clone(),
    ));
    let handle_recovery = open_document
        .current_ingest_fingerprint()
        .map(|fingerprint| {
            Arc::new(HandleRecovery::new(
                open_document.clone(),
                repository.clone(),
                text_unit_index.clone(),
                fingerprint,
            ))
        });
    let read_reading = Arc::new(match handle_recovery.clone() {
        Some(recovery) => ReadReadingUseCase::new(repository.clone(), text_unit_index.clone())
            .with_handle_recovery(recovery),
        None => ReadReadingUseCase::new(repository.clone(), text_unit_index.clone()),
    });
    let outline_reading = Arc::new(match handle_recovery.clone() {
        Some(recovery) => OutlineReadingUseCase::new(repository.clone(), text_unit_index.clone())
            .with_handle_recovery(recovery),
        None => OutlineReadingUseCase::new(repository.clone(), text_unit_index.clone()),
    });
    let search_reading = Arc::new(match handle_recovery.clone() {
        Some(recovery) => SearchReadingUseCase::new(
            repository.clone(),
            text_unit_index.clone(),
            search_document.clone(),
        )
        .with_handle_recovery(recovery),
        None => SearchReadingUseCase::new(
            repository.clone(),
            text_unit_index.clone(),
            search_document.clone(),
        ),
    });
    let cite_reading = Arc::new(match handle_recovery {
        Some(recovery) => CiteReadingUseCase::new(repository.clone(), text_unit_index.clone())
            .with_handle_recovery(recovery),
        None => CiteReadingUseCase::new(repository.clone(), text_unit_index.clone()),
    });
    Ok(ReadingMcpServer::from_use_cases(
        list_documents,
        list_directory,
        source_view,
        open_reading,
        read_reading,
        outline_reading,
        search_reading,
        cite_reading,
        ephemeral_state,
    )
    .with_usage_log(usage_log))
}

fn usage_state_dir(
    config: &RuntimeConfig,
    ephemeral_state: Option<&EphemeralStateDir>,
) -> std::path::PathBuf {
    match (&config.state_dir, ephemeral_state) {
        (Some(state_dir), _) => state_dir.clone(),
        (None, Some(ephemeral)) => ephemeral.path().to_path_buf(),
        (None, None) => std::env::temp_dir(),
    }
}

fn build_ocr_identity(
    config: &RuntimeConfig,
) -> Result<Option<crate::domain::OcrRuntimeIdentity>, crate::application::ports::ApplicationError>
{
    use crate::application::ports::ApplicationError;
    if !config.ocr_enabled {
        return Ok(None);
    }
    let python = config
        .pdf_layout_python
        .as_ref()
        .ok_or_else(|| ApplicationError::ParseFailed("OCR requires PDF layout backend".into()))?;
    let ocr_config = config.ocr_config();
    ocr_config
        .validate()
        .map_err(ApplicationError::ParseFailed)?;
    match (&config.ocr_runtime_root, &config.ocr_runtime_manifest) {
        (Some(root), Some(manifest)) => {
            crate::parsing::inspect_private_ocr_runtime(ocr_config, python, root, manifest)
                .map(Some)
        }
        (None, None) => {
            crate::parsing::require_systemd_ocr_support()?;
            crate::infrastructure::build_ocr_runtime_identity(ocr_config)
                .map(Some)
                .map_err(ApplicationError::ParseFailed)
        }
        _ => Err(ApplicationError::ParseFailed(
            "OCR runtime root and manifest must be configured together".into(),
        )),
    }
}

fn build_state_components(
    config: &RuntimeConfig,
) -> Result<
    (RuntimeComponents, Option<Arc<EphemeralStateDir>>),
    crate::application::ports::ApplicationError,
> {
    let (state_dir, ephemeral_state) = match &config.state_dir {
        Some(state_dir) => (state_dir.clone(), None),
        None => {
            let ephemeral = EphemeralStateDir::new().map_err(|error| {
                crate::application::ports::ApplicationError::RepositoryFailed(format!(
                    "failed to create temporary state directory: {error}"
                ))
            })?;
            (ephemeral.path().to_path_buf(), Some(Arc::new(ephemeral)))
        }
    };
    std::fs::create_dir_all(&state_dir).map_err(|error| {
        crate::application::ports::ApplicationError::RepositoryFailed(format!(
            "{}: {error}",
            state_dir.display()
        ))
    })?;
    let cache_root = state_dir.join("cache");
    // Non-PDF documents are no longer cached as parsed output, and the parsed
    // cache moved to a new directory. Drop the legacy directory once.
    remove_legacy_parsed_cache(&cache_root.join("parsed"));
    let database = state_dir.join("reading-mcp.sqlite");
    let repository = Arc::new(SqliteDocumentRepository::open(&database)?);
    let text_unit_index = Arc::new(SqliteTextUnitIndex::open(&database)?);
    let open_results = Arc::new(SqliteOpenResultStore::open(&database)?);
    // One bounded sweep per start: stale open results of another store version, then the
    // documents they made unreachable. A state directory that is never re-saved still converges.
    // It is best effort: a prune failure must not take the server down.
    if let Err(error) = open_results.prune_at_startup() {
        eprintln!("warning: failed to prune stale reading state: {error}");
    }
    let file_raw_cache = Arc::new(FileRawResourceCache::with_cap_mib(
        &cache_root,
        config.raw_cache_mib,
    ));
    let source_view_cache = Arc::new(FileSourceViewCache::open(
        cache_root.join("source-view"),
        config.source_view_cache_mib as u64,
    )?);
    Ok((
        RuntimeComponents {
            raw_cache: file_raw_cache.clone(),
            file_raw_cache,
            parsed_cache: Arc::new(FileParsedDocumentCache::new(&cache_root)),
            search_index: Arc::new(SqliteSearchIndex::new(
                repository.clone(),
                text_unit_index.clone(),
            )),
            repository,
            text_unit_index,
            open_results,
            source_view_cache,
        },
        ephemeral_state,
    ))
}

fn remove_legacy_parsed_cache(directory: &std::path::Path) {
    match std::fs::remove_dir_all(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "warning: failed to remove legacy parsed cache {}: {error}",
            directory.display()
        ),
    }
}

#[cfg(test)]
mod startup_cache_tests {
    use super::*;

    fn state_config(state: &std::path::Path) -> RuntimeConfig {
        RuntimeConfig {
            state_dir: Some(state.to_path_buf()),
            ..RuntimeConfig::default()
        }
    }

    #[test]
    fn startup_removes_the_legacy_parsed_cache_and_keeps_the_other_caches() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        let cache = state.join("cache");
        std::fs::create_dir_all(cache.join("parsed")).unwrap();
        std::fs::write(cache.join("parsed").join("stale.json"), b"{}").unwrap();
        std::fs::create_dir_all(cache.join("raw")).unwrap();
        std::fs::write(cache.join("raw").join("kept.bin"), b"raw").unwrap();
        std::fs::create_dir_all(cache.join("parsed-v2")).unwrap();
        std::fs::write(cache.join("parsed-v2").join("kept.json"), b"{}").unwrap();

        build_state_components(&state_config(&state)).unwrap();

        assert!(!cache.join("parsed").exists());
        assert!(cache.join("raw").join("kept.bin").is_file());
        assert!(cache.join("parsed-v2").join("kept.json").is_file());
        assert!(state.join("reading-mcp.sqlite").is_file());
    }

    #[test]
    fn startup_tolerates_a_missing_legacy_parsed_cache() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");

        build_state_components(&state_config(&state)).unwrap();

        assert!(!state.join("cache").join("parsed").exists());
        assert!(state.join("reading-mcp.sqlite").is_file());
    }
}

#[cfg(test)]
mod ocr_startup_tests {
    use super::*;

    #[test]
    fn disabled_ocr_does_not_inspect_missing_private_package() {
        let config = RuntimeConfig {
            ocr_runtime_root: Some("/missing-test-ocr-root".into()),
            ocr_runtime_manifest: Some("/missing-test-ocr-manifest".into()),
            pdf_layout_python: Some("/missing-test-layout-python".into()),
            ..RuntimeConfig::default()
        };
        assert!(build_ocr_identity(&config).unwrap().is_none());
    }

    #[test]
    fn build_server_without_state_dir_uses_ephemeral_sqlite() {
        let server = build_server(RuntimeConfig {
            state_dir: None,
            telemetry: false,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let prefix = format!("reading-mcp-ephemeral-{}-", std::process::id());
        let database = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
            })
            .map(|entry| entry.path().join("reading-mcp.sqlite"))
            .find(|path| path.is_file());
        assert!(database.is_some());
        drop(server);
    }

    #[test]
    fn invalid_ocr_configuration_cannot_create_persistent_state() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("must-not-be-created");
        let config = RuntimeConfig {
            ocr_enabled: true,
            ocr_language: "../invalid".into(),
            pdf_layout_python: Some("/missing-test-layout-python".into()),
            state_dir: Some(state.clone()),
            ..RuntimeConfig::default()
        };
        assert!(
            matches!(build_server(config), Err(crate::application::ports::ApplicationError::ParseFailed(message)) if message == "invalid OCR languages")
        );
        assert!(!state.exists());
    }
}
