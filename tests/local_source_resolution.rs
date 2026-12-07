use std::sync::Arc;

use reading_mcp::application::open_document::{OpenDocumentCommand, OpenDocumentUseCase};
use reading_mcp::application::ports::{
    ApplicationError, RetrievalOptions, Retriever, SourcePolicy,
};
use reading_mcp::domain::DocumentSource;
use reading_mcp::infrastructure::{InMemoryDocumentRepository, NoopSearchIndex};
use reading_mcp::parsing::ParserRouter;
use reading_mcp::retrieval::{LimitedFileRetriever, LocalFileSourcePolicy};
use tempfile::tempdir;

#[tokio::test]
async fn a_document_name_from_browse_opens_under_an_allowed_root() {
    let directory = tempdir().expect("temp directory should be created");
    let path = directory.path().join("unix-systems.md");
    tokio::fs::write(&path, "# Unix Systems\n\nProcess details.\n")
        .await
        .expect("fixture should be written");

    let policy = Arc::new(LocalFileSourcePolicy::allow_roots([directory.path()]));
    let retriever = Arc::new(LimitedFileRetriever::with_roots(
        usize::MAX,
        vec![directory.path().to_path_buf()],
    ));

    let open = OpenDocumentUseCase::new(
        policy,
        retriever,
        Arc::new(ParserRouter::phase1()),
        Arc::new(InMemoryDocumentRepository::default()),
        Arc::new(NoopSearchIndex),
    );

    let opened = open
        .execute(OpenDocumentCommand {
            source: DocumentSource("unix-systems.md".into()),
            options: RetrievalOptions::default(),
        })
        .await
        .expect("a bare document name should resolve under the allowed root");

    assert_eq!(opened.title, "Unix Systems");
    assert_eq!(opened.media_type.0, "text/markdown");
}

#[tokio::test]
async fn a_missing_relative_name_is_a_non_retryable_invalid_request() {
    let directory = tempdir().expect("temp directory should be created");
    let policy = LocalFileSourcePolicy::allow_roots([directory.path()]);

    let error = policy
        .validate(&DocumentSource("missing.md".into()))
        .await
        .expect_err("a missing name must not validate");

    assert!(
        matches!(error, ApplicationError::InvalidRequest(_)),
        "missing local sources must not be reported as transient fetch failures: {error:?}"
    );
}

#[tokio::test]
async fn a_missing_absolute_path_is_a_non_retryable_invalid_request() {
    let directory = tempdir().expect("temp directory should be created");
    let missing = directory.path().join("missing.md");
    let retriever =
        LimitedFileRetriever::with_roots(usize::MAX, vec![directory.path().to_path_buf()]);

    let error = retriever
        .retrieve(
            &DocumentSource(missing.to_string_lossy().into_owned()),
            &RetrievalOptions::default(),
        )
        .await
        .expect_err("a missing file must not retrieve");

    assert!(
        matches!(error, ApplicationError::InvalidRequest(_)),
        "missing local sources must not be reported as transient fetch failures: {error:?}"
    );
}

#[tokio::test]
async fn traversal_names_cannot_escape_the_allowed_root() {
    let parent = tempdir().expect("temp directory should be created");
    let root = parent.path().join("root");
    tokio::fs::create_dir(&root)
        .await
        .expect("root should be created");
    tokio::fs::write(parent.path().join("outside.md"), "# Outside\n")
        .await
        .expect("outside fixture should be written");
    let policy = LocalFileSourcePolicy::allow_roots([&root]);

    let error = policy
        .validate(&DocumentSource("../outside.md".into()))
        .await
        .expect_err("traversal must not validate");

    assert!(
        matches!(error, ApplicationError::BlockedSource(_)),
        "a relative traversal must fail the root containment check: {error:?}"
    );
}
