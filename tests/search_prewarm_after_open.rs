//! The bounded background warm of the scan text cache runs after the `open` response, not while the
//! response is still being built (srch1: every open logged `scan_prewarm` with `sections:0`,
//! `skipped:"foreground"`, because the warm's plan ran while the open's own section reads were on
//! the store). It still yields to a foreground request, and the search answers exactly the same
//! hits with and without it.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reading_mcp::application::open_document::OpenDocumentUseCase;
use reading_mcp::application::open_reading::{OpenReadingCommand, OpenReadingUseCase};
use reading_mcp::application::ports::{
    ApplicationError, DocumentRepository, Parser, RetrievalOptions, RetrievedResource, Retriever,
    SourcePolicy, TextUnitIndex,
};
use reading_mcp::domain::{Document, DocumentSource, MediaType, Section};
use reading_mcp::infrastructure::{
    SqliteDocumentRepository, SqliteSearchIndex, SqliteTextUnitIndex,
};
use reading_mcp::parsing::MarkdownParser;
use rmcp::ServiceExt;
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};
use tokio::process::Command;

#[path = "support/v2_mcp.rs"]
mod v2_mcp;

use v2_mcp::{call, payload, server_command};

// ------------------------------------------------------------------------------------------------
// Fixtures
// ------------------------------------------------------------------------------------------------

/// How many sections the fixture book has. The warm reads one section per step, so more than one
/// section is what makes "the warm ran" observable at all.
const SECTIONS: usize = 40;

/// The invented fixture book: `SECTIONS` chapters, each holding the query word once, so a search
/// has something to find and every chapter's text is worth warming.
fn book() -> String {
    let mut text = String::from("# Warm Book\n\nAlpha opening sentence of the warm book.\n\n");
    for chapter in 0..SECTIONS {
        text.push_str(&format!("# Chapter {chapter}\n\n"));
        text.push_str(&format!(
            "Lantern {chapter} first sentence. The lantern phrase appears here. Lantern {chapter} \
             closing sentence.\n\n"
        ));
    }
    text
}

const QUERIES: [&str; 3] = ["lantern", "Lantern 7", "no such phrase here"];

struct AllowAllPolicy;

#[async_trait]
impl SourcePolicy for AllowAllPolicy {
    async fn validate(&self, _source: &DocumentSource) -> Result<(), ApplicationError> {
        Ok(())
    }
}

/// Serves the fixture book's bytes, whatever source is asked for.
struct BookRetriever {
    bytes: Vec<u8>,
}

#[async_trait]
impl Retriever for BookRetriever {
    async fn retrieve(
        &self,
        source: &DocumentSource,
        _options: &RetrievalOptions,
    ) -> Result<RetrievedResource, ApplicationError> {
        Ok(RetrievedResource {
            source: source.clone(),
            final_source: source.clone(),
            media_type: MediaType("text/markdown".into()),
            bytes: self.bytes.clone(),
            etag: None,
            last_modified: None,
            metadata: Default::default(),
        })
    }
}

/// One in-process `open` stack over a real SQLite store: the same wiring the runtime builds, so the
/// warm under test is the production one.
struct Stack {
    open: OpenReadingUseCase,
    index: Arc<SqliteSearchIndex>,
    repository: Arc<SqliteDocumentRepository>,
    _directory: tempfile::TempDir,
}

async fn stack() -> Stack {
    let directory = tempfile::tempdir().expect("temp directory");
    let database = directory.path().join("prewarm-after-open.sqlite");
    // The runtime's wiring: one repository and one text unit store, shared with the search index, so
    // the open's own reads are the foreground work the warm yields to (`build_state_components`).
    let repository = Arc::new(SqliteDocumentRepository::open(&database).expect("repository"));
    let units = Arc::new(SqliteTextUnitIndex::open(&database).expect("text unit index"));
    let index = Arc::new(SqliteSearchIndex::new(
        Arc::clone(&repository) as Arc<dyn DocumentRepository>,
        Arc::clone(&units),
    ));
    let parser: Arc<dyn Parser> = Arc::new(MarkdownParser);
    let open_document = Arc::new(OpenDocumentUseCase::with_text_unit_index(
        Arc::new(AllowAllPolicy),
        Arc::new(BookRetriever {
            bytes: book().into_bytes(),
        }),
        parser,
        Arc::clone(&repository) as Arc<dyn DocumentRepository>,
        Arc::clone(&units) as Arc<dyn TextUnitIndex>,
        Arc::clone(&index) as Arc<dyn reading_mcp::application::ports::SearchIndex>,
    ));
    Stack {
        open: OpenReadingUseCase::new(
            open_document,
            Arc::clone(&repository) as Arc<dyn DocumentRepository>,
            Arc::clone(&units) as Arc<dyn TextUnitIndex>,
        ),
        index,
        repository,
        _directory: directory,
    }
}

fn source() -> DocumentSource {
    DocumentSource("memory:prewarm-after-open.md".into())
}

async fn run_open(stack: &Stack) {
    stack
        .open
        .execute(OpenReadingCommand {
            source: source(),
            refresh: true,
        })
        .await
        .expect("reading open");
}

/// The sections a scan reads: the ones that hold text.
fn sections_with_text(document: &Document) -> usize {
    fn count(section: &Section) -> usize {
        let own = usize::from(!section.content.is_empty());
        own + section.children.iter().map(count).sum::<usize>()
    }
    document.root_sections.iter().map(count).sum()
}

/// Polls the scan text cache until it holds `expected` sections, or fails at `deadline`.
async fn wait_for_cache(index: &SqliteSearchIndex, expected: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some((held, over_cap)) = index.scan_text_cache_state() {
            assert!(!over_cap, "{what}: a small book must not be over the cap");
            if held == expected {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{what}: the store held {:?} of {expected} sections after 20 s",
            index.scan_text_cache_state()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ------------------------------------------------------------------------------------------------
// The warm runs after the open response
// ------------------------------------------------------------------------------------------------

/// The rule this file exists for: a normal `open` leaves the store warming, so the first `search`
/// after it finds the section texts instead of reading all of them. Before the fix the plan always
/// saw the open's own foreground reads and warmed nothing.
#[tokio::test]
async fn the_warm_fills_the_store_after_the_open_response() {
    let stack = stack().await;
    run_open(&stack).await;

    let document = stack
        .repository
        .get(&source_document_id())
        .await
        .expect("repository read")
        .expect("the opened document is stored");
    let sections = sections_with_text(&document);
    assert!(
        sections > 1,
        "the fixture must have more than one section with text, it has {sections}"
    );

    // The open has answered; the warm is still running on its own thread. It must reach every
    // section within its budget (250 ms of reads on a book this small).
    wait_for_cache(&stack.index, sections, "the warm after open").await;
}

/// The warm still yields: while a foreground request is on the store, an `open` warms nothing, and
/// the same warm fills the store once that request is gone.
#[tokio::test]
async fn the_warm_after_open_still_yields_to_a_foreground_request() {
    let stack = stack().await;

    let foreground = stack.index.hold_foreground();
    run_open(&stack).await;

    // Give the warm every chance to start and read: it must not read a single section.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        assert_eq!(
            stack.index.scan_text_cache_state(),
            None,
            "a warm with a foreground request on the store must not read a section"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(foreground);

    let document = stack
        .repository
        .get(&source_document_id())
        .await
        .expect("repository read")
        .expect("the opened document is stored");
    let sections = sections_with_text(&document);
    assert_eq!(
        stack
            .index
            .prewarm_blocking(
                &document.id,
                &document.normalized_document_hash(),
                usize::MAX,
            )
            .expect("blocking warm"),
        sections,
        "the warm fills every section once the foreground request is gone"
    );
    assert_eq!(stack.index.scan_text_cache_state(), Some((sections, false)));
}

/// The document id of the fixture book as the stack stores it.
fn source_document_id() -> reading_mcp::domain::DocumentId {
    reading_mcp::domain::DocumentId::derive(&source(), &content_hash())
}

fn content_hash() -> reading_mcp::domain::ContentHash {
    reading_mcp::domain::ContentHash::of_bytes(book().as_bytes())
}

// ------------------------------------------------------------------------------------------------
// Telemetry: a normal open reports a warm with sections > 0
// ------------------------------------------------------------------------------------------------

/// With telemetry on, the `scan_prewarm` event of a normal open reports the sections it warmed —
/// for a fresh ingest and for a cached open result (a restart, when the in-memory cache is empty).
#[tokio::test]
async fn a_normal_open_reports_a_warm_with_sections() {
    let directory = tempfile::tempdir().expect("temp directory");
    let book_path = directory.path().join("warm-book.md");
    std::fs::write(&book_path, book()).expect("write the fixture book");
    let state = directory.path().join("state");
    std::fs::create_dir_all(&state).expect("state directory");

    // A fresh ingest, then a cached open of the same bytes in a second process.
    for (pass, fresh) in [(0, true), (1, false)] {
        let telemetry_path = directory.path().join(format!("telemetry-{pass}.jsonl"));
        let telemetry = std::fs::File::create(&telemetry_path).expect("telemetry file");
        let client = start_client_with_telemetry(directory.path(), &state, telemetry).await;
        let opened = payload(&call(&client, "open", json!({ "source": book_path })).await);
        assert!(opened["doc"].is_string(), "the open answers a handle");
        let warm = wait_for_prewarm_event(&telemetry_path).await;
        client.cancel().await.expect("client shutdown");

        let what = if fresh {
            "a fresh open"
        } else {
            "a cached open"
        };
        assert_eq!(
            warm["skipped"],
            Value::Null,
            "{what} must not skip the warm: {warm}"
        );
        assert!(
            warm["sections"].as_u64().unwrap_or(0) > 0,
            "{what} must warm at least one section: {warm}"
        );
        assert!(
            warm["sections_total"].as_u64().unwrap_or(0) > 1,
            "{what} must see the book's sections: {warm}"
        );
    }
}

async fn start_client_with_telemetry(
    local_root: &Path,
    state: &Path,
    stderr: std::fs::File,
) -> v2_mcp::Client {
    let mut command: Command = server_command(local_root, state);
    command.env("READING_MCP_TELEMETRY", "true");
    let (transport, _) = TokioChildProcess::builder(command)
        .stderr(stderr)
        .spawn()
        .expect("MCP process should start");
    ().serve(transport)
        .await
        .expect("MCP initialization should succeed")
}

/// Polls the telemetry file for the first finished `scan_prewarm` event.
async fn wait_for_prewarm_event(path: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                if let Ok(event) = serde_json::from_str::<Value>(line)
                    && event["event"] == "scan_prewarm"
                {
                    return event;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "no scan_prewarm event within 20 s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ------------------------------------------------------------------------------------------------
// Nothing else changes: the hits are byte-identical with and without the warm
// ------------------------------------------------------------------------------------------------

/// The search answers byte for byte what it answers with the warm off, on the same store.
#[tokio::test]
async fn the_search_is_byte_identical_with_and_without_the_warm() {
    let directory = tempfile::tempdir().expect("temp directory");
    let book_path = directory.path().join("warm-book.md");
    std::fs::write(&book_path, book()).expect("write the fixture book");
    let state = directory.path().join("state");
    std::fs::create_dir_all(&state).expect("state directory");

    let warm_on = search_payloads(directory.path(), &state, &book_path, &[]).await;
    let warm_off = search_payloads(
        directory.path(),
        &state,
        &book_path,
        &[("READING_MCP_SCAN_PREWARM", "0")],
    )
    .await;

    assert_eq!(
        warm_on, warm_off,
        "the warm must not change a single search answer"
    );
    assert!(
        warm_on.iter().any(|hits| !hits.is_empty()),
        "the fixture must produce hits, else this proves nothing"
    );
}

/// The one text block of a tool answer, exactly as the server sent it.
fn raw_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .find_map(|block| match block {
            rmcp::model::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .expect("the tool answers with one text block")
}

/// Opens `book_path` on a fresh client over `state` and returns the raw `search` payloads, one per
/// query, exactly as the tool answered them.
async fn search_payloads(
    local_root: &Path,
    state: &Path,
    book_path: &Path,
    env: &[(&str, &str)],
) -> Vec<String> {
    let client = v2_mcp::start_client_with_env(local_root, state, env).await;
    payload(&call(&client, "open", json!({ "source": book_path })).await);
    let mut answers = Vec::new();
    for query in QUERIES {
        let result = call(&client, "search", json!({ "query": query })).await;
        answers.push(raw_text(&result));
    }
    client.cancel().await.expect("client shutdown");
    answers
}
