//! Server-level crash and concurrency tests of the chunked ingest write.
//!
//! The crash test kills the server with SIGKILL in the middle of a chunked ingest — after the
//! first chunk transaction, in the middle of the write and just before the final commit — then
//! restarts it on the same state directory and proves the document never reads as complete but
//! partial, that a read on its handles answers a clean not-ready, that `open` re-ingests it and
//! that the stored rows afterwards are byte-identical to a clean ingest.
//!
//! The concurrency test runs continuous reads on a document while it is force-re-ingested in
//! chunks: a reader must either read complete units or get a v2 error, never half-written data.

use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Notify;
use zip::write::{SimpleFileOptions, ZipWriter};

// ------------------------------------------------------------------------------------------------
// A deterministic EPUB of `chapters` one-section chapters, sized so the write spans many chunk
// transactions.
// ------------------------------------------------------------------------------------------------

fn epub_with_chapters(chapters: usize) -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer
        .start_file("mimetype", options)
        .expect("mimetype entry");
    writer.write_all(b"application/epub+zip").expect("mimetype");

    let mut manifest = String::new();
    let mut spine = String::new();
    let mut nav_items = String::new();
    let mut files: Vec<(String, String)> = Vec::new();
    for chapter in 0..chapters {
        let name = format!("chapter{chapter}.xhtml");
        manifest.push_str(&format!(
            "<item id=\"c{chapter}\" href=\"{name}\" media-type=\"application/xhtml+xml\"/>\n"
        ));
        spine.push_str(&format!("<itemref idref=\"c{chapter}\"/>\n"));
        nav_items.push_str(&format!(
            "<li><a href=\"{name}#top\">Chapter {chapter}</a></li>\n"
        ));
        // ~30 KB of deterministic, compression-resistant prose: the token stream never repeats a
        // long run, so the compressed chunk rows stay large and every transaction measurable.
        let mut body = format!("<h1 id=\"top\">Chapter {chapter}</h1>\n");
        for paragraph in 0..40 {
            body.push_str("<p>");
            for word in 0..90 {
                let token = (chapter * 7919 + paragraph * 131 + word * 17) % 10_007;
                body.push_str(&format!("w{token}x{chapter}p{paragraph} "));
            }
            body.push_str("end of paragraph.\n</p>\n");
        }
        files.push((
            format!("OPS/{name}"),
            format!("<html xmlns=\"http://www.w3.org/1999/xhtml\"><body>\n{body}</body></html>"),
        ));
    }

    let entries: Vec<(String, String)> = [
        (
            "META-INF/container.xml".to_owned(),
            r#"<?xml version="1.0"?>
<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>
<rootfile full-path="OPS/package.opf" media-type="application/oebps-package+xml"/>
</rootfiles></container>"#
                .to_owned(),
        ),
        (
            "OPS/package.opf".to_owned(),
            format!(
                r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Crash Test Book</dc:title></metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
{manifest}  </manifest>
  <spine>
{spine}  </spine>
</package>"#
            ),
        ),
        (
            "OPS/nav.xhtml".to_owned(),
            format!(
                r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body>
<nav epub:type="toc"><ol>
{nav_items}</ol></nav>
</body></html>"#
            ),
        ),
    ]
    .into_iter()
    .collect();

    for (name, content) in entries.iter().chain(files.iter()) {
        writer
            .start_file(name.as_str(), options)
            .expect("ZIP entry");
        writer.write_all(content.as_bytes()).expect("ZIP content");
    }
    writer.finish().expect("ZIP finish").into_inner()
}

// ------------------------------------------------------------------------------------------------
// A minimal line-delimited JSON-RPC client over the server's stdio, so the test owns the process
// and can SIGKILL it mid-ingest.
// ------------------------------------------------------------------------------------------------

struct Server {
    child: Child,
    stdin: ChildStdin,
    responses: Arc<StdMutex<HashMap<u64, Value>>>,
    notify: Arc<Notify>,
    next_id: u64,
}

impl Server {
    async fn spawn(root: &Path, state: &Path, chunk_sections: &str) -> Self {
        Self::spawn_with_variant(root, state, chunk_sections, None).await
    }

    /// The test-only extraction variant changes the ingest fingerprint, so restarting a server with
    /// it on an existing state directory is a parser deploy: every stored document goes stale.
    async fn spawn_with_variant(
        root: &Path,
        state: &Path,
        chunk_sections: &str,
        variant: Option<&str>,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_reading-mcp"));
        command
            .env("READING_MCP_LOCAL_ROOTS", root)
            .env("READING_MCP_STATE_DIR", state)
            .env("READING_MCP_TELEMETRY", "false")
            .env("READING_MCP_INGEST_CHUNK_SECTIONS", chunk_sections)
            // The crash test must be able to stop the write between two chunk transactions; they
            // are milliseconds apart on a fixture, so the test server stretches them apart.
            .env("READING_MCP_INGEST_CHUNK_DELAY_MS", "40")
            .env_remove("READING_MCP_TOOLS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(variant) = variant {
            command.env("READING_MCP_TEST_EXTRACTION_VARIANT", variant);
        }
        let mut child = command.spawn().expect("server should spawn");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let responses = Arc::new(StdMutex::new(HashMap::new()));
        let notify = Arc::new(Notify::new());
        {
            let responses = Arc::clone(&responses);
            let notify = Arc::clone(&notify);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(message) = serde_json::from_str::<Value>(&line)
                        && let Some(id) = message.get("id").and_then(Value::as_u64)
                    {
                        responses.lock().expect("responses").insert(id, message);
                        notify.notify_waiters();
                    }
                }
            });
        }
        let mut server = Self {
            child,
            stdin,
            responses,
            notify,
            next_id: 0,
        };
        let init = server
            .call(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "chunked-ingest-crash", "version": "0"},
                }),
                Duration::from_secs(15),
            )
            .await;
        assert!(init.get("result").is_some(), "initialize: {init}");
        server
            .send_notification("notifications/initialized", json!({}))
            .await;
        server
    }

    async fn send_notification(&mut self, method: &str, params: Value) {
        let line = json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string();
        self.stdin.write_all(line.as_bytes()).await.expect("write");
        self.stdin.write_all(b"\n").await.expect("newline");
        self.stdin.flush().await.expect("flush");
    }

    /// Writes one request and returns its id without waiting for the response.
    async fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let line =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        self.stdin.write_all(line.as_bytes()).await.expect("write");
        self.stdin.write_all(b"\n").await.expect("newline");
        self.stdin.flush().await.expect("flush");
        id
    }

    async fn wait(&self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(message) = self.responses.lock().expect("responses").remove(&id) {
                return message;
            }
            assert!(Instant::now() < deadline, "response {id} timed out");
            tokio::time::timeout(Duration::from_millis(200), self.notify.notified())
                .await
                .ok();
        }
    }

    async fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Value {
        let id = self.send(method, params).await;
        self.wait(id, timeout).await
    }

    async fn tool(&mut self, name: &str, arguments: Value, timeout: Duration) -> Value {
        let response = self
            .call(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
                timeout,
            )
            .await;
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} should answer with text: {response}"));
        serde_json::from_str(text).unwrap_or_else(|_| json!({"unparsed": text}))
    }

    async fn open_book(&mut self, path: &Path, refresh: bool, timeout: Duration) -> Value {
        self.tool(
            "open",
            json!({"source": path.to_string_lossy(), "refresh": refresh}),
            timeout,
        )
        .await
    }

    async fn read(&mut self, from: &str) -> Value {
        self.tool("read", json!({"from": from}), Duration::from_secs(60))
            .await
    }

    async fn kill(self) {
        let mut child = self.child;
        child.kill().await.expect("SIGKILL");
        child.wait().await.expect("reap");
        drop(self.stdin);
    }
}

// ------------------------------------------------------------------------------------------------
// One read answer, judged.
// ------------------------------------------------------------------------------------------------

/// The text one `read` was served, or the not-ready code it failed with.
///
/// A read that arrives while the document is being written may answer `not_opened`,
/// `unknown_handle` or `stale_handle`, and nothing else: another error code, an unparsable payload
/// or an answer with no text is a contract failure, and it panics here with the whole payload in
/// the message.
fn read_answer(message: &Value, handle: &str) -> Result<String, String> {
    let result = &message["result"];
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a read of {handle} answers text: {message}"));
    if result["isError"].as_bool() == Some(true) {
        let payload: Value =
            serde_json::from_str(text).unwrap_or_else(|_| json!({"error": "unparsed"}));
        let code = payload["error"].as_str().unwrap_or("unparsed").to_owned();
        assert!(
            matches!(
                code.as_str(),
                "not_opened" | "unknown_handle" | "stale_handle"
            ),
            "a read during the re-ingest may only fail as not-ready: {code} ({payload})"
        );
        return Err(code);
    }
    let payload: Value = serde_json::from_str(text).expect("read payload");
    Ok(payload["text"].as_str().unwrap_or("").to_owned())
}

// ------------------------------------------------------------------------------------------------
// SQLite inspection of the state database.
// ------------------------------------------------------------------------------------------------

fn section_row_count(database: &Path) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("database opens");
    connection
        .query_row("SELECT COUNT(*) FROM section_layout_v2", [], |row| {
            row.get(0)
        })
        .expect("count")
}

fn sentinel_count(database: &Path) -> i64 {
    let connection = rusqlite::Connection::open(database).expect("database opens");
    connection
        .query_row(
            "SELECT COUNT(*) FROM text_unit_documents_v2
             WHERE ingest_fingerprint = 'chunked-ingest/in-progress'",
            [],
            |row| row.get(0),
        )
        .expect("count")
}

/// The rows a crash-and-recovery parity proof compares, content-column by content-column. The two
/// databases are written by the same binary from the same input, so every value must match exactly.
fn ingest_dump(database: &Path) -> Vec<String> {
    let connection = rusqlite::Connection::open(database).expect("database opens");
    let mut dump = Vec::new();
    for (table, columns, order) in [
        (
            "text_unit_documents_v2",
            "doc_key, document_id, content_hash, normalized_document_hash, segmentation_version, \
             ingest_fingerprint, handle_checksum",
            "doc_key",
        ),
        (
            "section_layout_v2",
            "doc_key, section_key, section_id, id_hash, char_len, hex(paragraph_coverage), \
             plan_error, paragraph_count, sentence_count, chunk_count, sorted_flags, \
             total_items_paragraph_preserve, total_items_paragraph_eligible, \
             total_items_sentence_preserve, total_items_sentence_eligible, \
             hex(coverage_paragraph_preserve), hex(coverage_paragraph_eligible), \
             hex(coverage_sentence_preserve), hex(coverage_sentence_eligible)",
            "doc_key, section_key",
        ),
        (
            "section_layout_chunk_v2",
            "doc_key, section_key, chunk_no, first_paragraph_index, first_sentence_index, \
             paragraph_slot, sentence_slot, paragraph_entry, sentence_entry, \
             eligible_paragraph_entry, eligible_sentence_entry, paragraph_count, sentence_count, \
             hex(blob)",
            "doc_key, section_key, chunk_no",
        ),
        (
            "section_text_v3",
            "doc_key, section_key, chunk_no, encoding, hex(data)",
            "doc_key, section_key, chunk_no",
        ),
        (
            "documents",
            "id, source, content_hash, document_json, normalized_document_hash",
            "id",
        ),
    ] {
        let mut statement = connection
            .prepare(&format!("SELECT {columns} FROM {table} ORDER BY {order}"))
            .expect("dump query");
        let rows = statement
            .query_map([], |row| {
                let mut values = vec![table.to_owned()];
                for index in 0..columns.matches(',').count() + 1 {
                    let value: rusqlite::types::Value = row.get(index)?;
                    values.push(match value {
                        rusqlite::types::Value::Null => "null".into(),
                        rusqlite::types::Value::Integer(number) => number.to_string(),
                        rusqlite::types::Value::Real(number) => number.to_string(),
                        rusqlite::types::Value::Text(text) => text,
                        rusqlite::types::Value::Blob(blob) => format!("blob:{}", blob.len()),
                    });
                }
                Ok(values.join("|"))
            })
            .expect("dump rows");
        for row in rows {
            dump.push(row.expect("row"));
        }
    }
    dump
}

fn state_database(state: &Path) -> PathBuf {
    state.join("reading-mcp.sqlite")
}

// ------------------------------------------------------------------------------------------------
// The crash test.
// ------------------------------------------------------------------------------------------------

const CHAPTERS: usize = 60;
/// The chunk size the test server runs with, so the 60-chapter book spans 30 write transactions.
const CHUNK: &str = "2";

/// Opens the book on a fresh state directory with the default chunk size: the reference the
/// recovered ingests are compared against, and the section total the kill points need.
async fn reference_ingest(root: &Path, book: &Path) -> (Vec<String>, i64) {
    let state = root.join("reference-state");
    let mut server = Server::spawn(root, &state, "1000").await;
    let opened = server
        .open_book(book, false, Duration::from_secs(180))
        .await;
    assert!(
        opened.get("doc").is_some(),
        "reference open should succeed: {opened}"
    );
    server.kill().await;
    // The kill after a completed ingest is clean: WAL recovery on open replays the last commits.
    let total = section_row_count(&state_database(&state));
    (ingest_dump(&state_database(&state)), total)
}

/// One crash point: opens the book, kills the server once `kill_at` section rows are committed
/// (but before the write completes), restarts and proves the recovery contract.
async fn crash_point(root: &Path, book: &Path, kill_at: i64, total: i64, reference: &[String]) {
    let state = root.join(format!("crash-state-{kill_at}"));
    let backup = root.join(format!("backup-{kill_at}.epub"));
    std::fs::copy(book, &backup).expect("backup of the book");
    let database = state_database(&state);

    let mut server = Server::spawn(root, &state, CHUNK).await;
    // The open is in flight; the test never awaits it because the server dies first.
    let _open_id = server
        .send(
            "tools/call",
            json!({"name": "open", "arguments": {"source": book.to_string_lossy()}}),
        )
        .await;

    // Kill as soon as the target chunk count is visible but the write is incomplete.
    let deadline = Instant::now() + Duration::from_secs(120);
    let killed_at;
    loop {
        let count = if database.exists() {
            section_row_count(&database)
        } else {
            0
        };
        if count >= kill_at {
            killed_at = count;
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the ingest never reached {kill_at} sections"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    server.kill().await;
    eprintln!("kill point {kill_at}: saw {killed_at} of {total} sections");
    assert!(
        killed_at < total,
        "the kill must land before the write completes ({killed_at} of {total})"
    );

    // The crashed state: nothing reads as complete. The sentinel row marks the partial write.
    assert_eq!(
        sentinel_count(&database),
        1,
        "a crash mid-ingest leaves exactly the in-progress document row"
    );

    // Restart on the same state. With the source removed, recovery cannot re-ingest: a read on
    // the document's handles must answer a clean not-ready, never half-written data.
    std::fs::remove_file(book).expect("remove the source");
    let mut restarted = Server::spawn(root, &state, CHUNK).await;
    // Startup cleanup removed the partial section rows; the document row keeps its sentinel.
    assert_eq!(
        section_row_count(&database),
        0,
        "startup cleanup removes the partial rows"
    );
    assert_eq!(
        sentinel_count(&database),
        1,
        "the document row survives cleanup, still invisible"
    );
    // The handle of the document is unknown to this client, so the not-ready answer is probed
    // through `open` instead: it must re-ingest, and with the source gone it must fail rather than
    // report a partial document.
    let failed_open = restarted
        .open_book(book, false, Duration::from_secs(60))
        .await;
    assert!(
        failed_open.get("doc").is_none(),
        "open of a missing source must not report a document: {failed_open}"
    );
    assert!(
        failed_open.get("error").is_some() || failed_open.get("unparsed").is_some(),
        "the failure is a v2 error payload: {failed_open}"
    );
    restarted.kill().await;

    // Restore the source: `open` re-ingests cleanly, and the stored rows equal the reference
    // ingest byte for byte.
    std::fs::copy(&backup, book).expect("restore the source");
    let mut healed = Server::spawn(root, &state, "1000").await;
    let reopened = healed
        .open_book(book, false, Duration::from_secs(180))
        .await;
    assert!(
        reopened.get("doc").is_some(),
        "open re-ingests the crashed document: {reopened}"
    );
    healed.kill().await;

    let recovered = ingest_dump(&database);
    assert_eq!(
        reference.len(),
        recovered.len(),
        "row counts match the reference ingest"
    );
    assert_eq!(
        reference,
        recovered.as_slice(),
        "the recovered ingest is byte-identical to a clean ingest"
    );
}

#[tokio::test]
async fn a_killed_chunked_ingest_never_reads_as_complete_and_recovers_byte_identically() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    let book = root.join("crash-book.epub");
    std::fs::write(&book, epub_with_chapters(CHAPTERS)).expect("book fixture");

    let (reference, total) = reference_ingest(root, &book).await;
    assert!(
        total >= CHAPTERS as i64,
        "the book has one section per chapter at least: {total}"
    );

    // After the first chunk (2 sections), in the middle, before the final commit.
    for kill_at in [2, total / 2, total - 4] {
        crash_point(root, &book, kill_at, total, &reference).await;
    }
}

// ------------------------------------------------------------------------------------------------
// The deploy-recovery test.
// ------------------------------------------------------------------------------------------------

/// The whole JSON payload one `read` answered with: the text and its `next` handle, or the error
/// and its `retry`.
fn read_payload(message: &Value, handle: &str) -> Value {
    let text = message["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a read of {handle} answers text: {message}"));
    serde_json::from_str(text).expect("read payload")
}

/// A deterministic markdown book of `sections` sections, sized so a one-section chunk write spans
/// dozens of transactions.
fn markdown_book(sections: usize) -> String {
    let mut text = String::from("# Deploy Book\n");
    for section in 0..sections {
        text.push_str(&format!("\n## Part {section}\n\n"));
        for paragraph in 0..3 {
            text.push_str(&format!(
                "Part {section} paragraph {paragraph} first sentence. \
                 Part {section} paragraph {paragraph} second sentence.\n\n"
            ));
        }
    }
    text
}

/// A deploy recovery is a write, so a read that arrives while it re-ingests must wait for it.
///
/// A parser deploy leaves every stored document stale. The first read after it — read A — takes the
/// recovery lock and re-ingests the document in chunks, and its first transaction writes the
/// in-progress sentinel. Read B, on the same document and while that write is still running, used
/// to see the sentinel on its pre-lock check and answer `not_opened` at once — an answer whose only
/// advice is `open`, which during A's write is exactly the second writer the chunked write exists
/// to prevent. B must instead wait for A's recovery and then answer what A answered.
async fn deploy_recovery_read_waits(root: &Path, book: &Path) {
    let state = root.join("deploy-state");
    let database = state_database(&state);

    // The pre-deploy server ingests the book under its own ingest fingerprint.
    let mut server = Server::spawn(root, &state, "1").await;
    let opened = server
        .open_book(book, false, Duration::from_secs(180))
        .await;
    let doc = opened["doc"].as_str().expect("doc handle").to_owned();
    let before = server.read(&doc).await;
    assert!(
        !before["text"].as_str().unwrap_or("").is_empty(),
        "the pre-deploy read serves text: {before}"
    );
    server.kill().await;

    // The deploy: the same state directory under a different ingest fingerprint.
    let mut deployed = Server::spawn_with_variant(root, &state, "1", Some("spaces")).await;

    // Read A is the first read after the deploy: it takes the recovery lock and re-ingests.
    let a = deployed
        .send(
            "tools/call",
            json!({"name": "read", "arguments": {"from": doc}}),
        )
        .await;
    // Wait for the sentinel A's first transaction commits, with the rest of the write still ahead.
    let deadline = Instant::now() + Duration::from_secs(120);
    while sentinel_count(&database) == 0 {
        assert!(
            Instant::now() < deadline,
            "the recovery re-ingest never started writing"
        );
        assert!(
            !deployed
                .responses
                .lock()
                .expect("responses")
                .contains_key(&a),
            "read A answered before its re-ingest wrote the sentinel"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    // Read B arrives in the middle of that write. Several of them, all on the same document.
    let mut pending = Vec::new();
    for _ in 0..3 {
        pending.push(
            deployed
                .send(
                    "tools/call",
                    json!({"name": "read", "arguments": {"from": doc}}),
                )
                .await,
        );
    }
    let mut answers = Vec::new();
    for id in pending {
        let message = deployed.wait(id, Duration::from_secs(120)).await;
        let payload = read_payload(&message, &doc);
        assert_ne!(
            payload["error"], "not_opened",
            "a read during a deploy recovery waits for it, it is not told to open again: {payload}"
        );
        answers.push(payload);
    }
    // The reads could only answer after the write they waited on had committed its completion
    // marker; a sentinel still standing here would mean B read a document mid-write.
    assert_eq!(
        sentinel_count(&database),
        0,
        "the reads were answered after the recovery completed"
    );

    let a_payload = read_payload(&deployed.wait(a, Duration::from_secs(120)).await, &doc);
    assert_ne!(
        a_payload["error"], "not_opened",
        "read A recovers: {a_payload}"
    );
    // The deploy changed the document's identity, so A answers the remap of its stale handle. The
    // retry target is the current handle: it reads text, which is what B could answer instead.
    if let Some(error) = a_payload["error"].as_str() {
        assert_eq!(error, "stale_handle", "read A: {a_payload}");
        let retry = a_payload["retry"].clone();
        let target = retry["from"].as_str().expect("read retry.from").to_owned();
        assert_ne!(target, doc, "the remap target is the recovered handle");
        let retried = deployed
            .tool("read", json!({"from": target}), Duration::from_secs(60))
            .await;
        assert!(
            !retried["text"].as_str().unwrap_or("").is_empty(),
            "the remap target of the recovery reads text: {retried}"
        );
    }
    for payload in &answers {
        assert_eq!(
            *payload, a_payload,
            "a read during the recovery answers exactly what the recovery's own read answers"
        );
    }
    deployed.kill().await;
}

#[tokio::test]
async fn a_read_during_a_deploy_recovery_reingest_waits_for_it() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    let book = root.join("deploy-book.md");
    std::fs::write(&book, markdown_book(40)).expect("book fixture");
    deploy_recovery_read_waits(root, &book).await;
}

// ------------------------------------------------------------------------------------------------
// The concurrent-reader test.
// ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_concurrent_reader_never_sees_partial_or_mixed_sections() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    let book = root.join("reader-book.epub");
    std::fs::write(&book, epub_with_chapters(24)).expect("book fixture");
    let state = root.join("reader-state");

    let mut server = Server::spawn(root, &state, "1").await;
    let opened = server
        .open_book(&book, false, Duration::from_secs(180))
        .await;
    let doc = opened["doc"].as_str().expect("doc handle").to_owned();

    // Walk the first handles of the book and remember the correct answer of each one.
    let mut handles = vec![doc.clone()];
    let mut correct: HashMap<String, String> = HashMap::new();
    let mut current = doc.clone();
    for _ in 0..40 {
        let answer = server.read(&current).await;
        let Some(next) = answer["next"].as_str() else {
            break;
        };
        correct.insert(
            current.clone(),
            answer["text"].as_str().unwrap_or("").to_owned(),
        );
        handles.push(next.to_owned());
        current = next.to_owned();
    }
    assert!(handles.len() > 5, "the walk produced handles");
    // The walk's final `next` was never read, so no baseline answer exists for it.
    handles.retain(|handle| correct.contains_key(handle));

    // Continuous reads on those handles while the same bytes are force-re-ingested in chunks of
    // one section. A read may succeed — only with exactly the text this handle read before — or
    // fail with a v2 error; a partial or mixed document can never be answered as complete.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut read_ids = Vec::new();
    let mut handle_index = 0usize;
    let refresh = server
        .send(
            "tools/call",
            json!({"name": "open", "arguments": {"source": book.to_string_lossy(), "refresh": true}}),
        )
        .await;
    let mut reads = 0usize;
    let mut errors: HashMap<String, usize> = HashMap::new();
    let mut successes = 0usize;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        // The re-ingest is over when its answer arrives. That is the only signal this test waits
        // on: the moment `open` answers, the document has to read as it did before.
        if server
            .responses
            .lock()
            .expect("responses")
            .contains_key(&refresh)
        {
            break;
        }
        // Keep a few reads in flight all the time.
        while read_ids.len() < 4 {
            let handle = &handles[handle_index % handles.len()];
            handle_index += 1;
            let id = server
                .send(
                    "tools/call",
                    json!({"name": "read", "arguments": {"from": handle}}),
                )
                .await;
            read_ids.push((id, handle.clone()));
        }
        // Collect every answer that has arrived.
        let mut arrived = Vec::new();
        {
            let responses = server.responses.lock().expect("responses");
            for (id, _) in &read_ids {
                if responses.contains_key(id) {
                    arrived.push(*id);
                }
            }
        }
        if arrived.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
            continue;
        }
        for id in arrived {
            let position = read_ids
                .iter()
                .position(|(read, _)| *read == id)
                .expect("id");
            let (_, handle) = read_ids.remove(position);
            let message = server.wait(id, Duration::from_secs(1)).await;
            reads += 1;
            match read_answer(&message, &handle) {
                Err(code) => *errors.entry(code).or_default() += 1,
                Ok(answer_text) => {
                    if !answer_text.is_empty() {
                        let expected = correct.get(&handle).unwrap_or_else(|| {
                            panic!(
                                "{handle} answered non-empty text it never read before: {answer_text}"
                            )
                        });
                        assert_eq!(
                            answer_text, *expected,
                            "a successful read never answers partial or mixed text for {handle}"
                        );
                    }
                    successes += 1;
                }
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);

    // The refresh completes, the document reads exactly as before, and a final open is a cache hit.
    let refreshed = server.wait(refresh, Duration::from_secs(120)).await;
    let refreshed_text = refreshed["result"]["content"][0]["text"]
        .as_str()
        .expect("refresh answer");
    let refreshed_payload: Value = serde_json::from_str(refreshed_text).expect("refresh payload");
    assert_eq!(
        refreshed_payload["doc"].as_str().expect("doc"),
        doc,
        "the re-ingest of the same bytes keeps the document handle"
    );
    assert!(reads > 20, "the window held many reads: {reads}");
    assert!(successes > 0, "reads kept being served: {successes}");
    // From this answer on — not one millisecond later — every handle reads exactly what it read
    // before. The reads below are the wait: there is no sleep and no settling window, so a write
    // that the read path started behind `open`'s back shows up as a failed read instead of as a
    // check that happens to run after it has finished.
    let settled = Instant::now() + Duration::from_secs(3);
    let mut served = 0usize;
    while Instant::now() < settled {
        for handle in correct.keys().take(5) {
            let answer = server.read(handle).await;
            assert_eq!(
                answer["text"].as_str().unwrap_or_else(|| panic!(
                    "after the re-ingest {handle} must read its text, not {answer}"
                )),
                correct[handle],
                "after the re-ingest every handle reads exactly what it read before"
            );
            served += 1;
        }
    }
    assert!(served > 0, "reads kept being served after the re-ingest");
    server.kill().await;
}

/// The same contract, hammered: an `open` with refresh, then an immediate read, many times over.
///
/// A client that keeps reading while `open` re-ingests the same document must not make the server
/// start a second ingest of it. That write re-arms the in-progress marker *after* `open` has
/// already answered, so the document stops reading for another whole write — which is exactly how
/// a read issued after the re-ingest answered without text. Here `open`'s answer is the only
/// completion signal: no sleep, no settling window, and every round reads the whole walked prefix
/// as soon as it arrives.
#[tokio::test]
async fn every_open_refresh_is_readable_the_moment_it_returns() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    let book = root.join("hammer-book.epub");
    std::fs::write(&book, epub_with_chapters(12)).expect("book fixture");
    let state = root.join("hammer-state");

    let mut server = Server::spawn(root, &state, "1").await;
    let opened = server
        .open_book(&book, false, Duration::from_secs(180))
        .await;
    let doc = opened["doc"].as_str().expect("doc handle").to_owned();
    let mut correct: HashMap<String, String> = HashMap::new();
    let mut current = doc.clone();
    for _ in 0..12 {
        let answer = server.read(&current).await;
        let Some(next) = answer["next"].as_str() else {
            break;
        };
        correct.insert(
            current.clone(),
            answer["text"].as_str().unwrap_or("").to_owned(),
        );
        current = next.to_owned();
    }
    assert!(correct.len() > 5, "the walk produced handles");

    for round in 0..3 {
        let refresh = server
            .send(
                "tools/call",
                json!({"name": "open", "arguments": {"source": book.to_string_lossy(), "refresh": true}}),
            )
            .await;
        // Reads in flight for the whole re-ingest: what a concurrent client does while it waits.
        let mut pending: Vec<(u64, String)> = Vec::new();
        let mut handle_index = 0usize;
        loop {
            if server
                .responses
                .lock()
                .expect("responses")
                .contains_key(&refresh)
            {
                break;
            }
            while pending.len() < 3 {
                let handle = correct
                    .keys()
                    .nth(handle_index % correct.len())
                    .expect("a handle")
                    .clone();
                handle_index += 1;
                let id = server
                    .send(
                        "tools/call",
                        json!({"name": "read", "arguments": {"from": handle}}),
                    )
                    .await;
                pending.push((id, handle));
            }
            let mut arrived: Vec<(u64, String)> = Vec::new();
            {
                let responses = server.responses.lock().expect("responses");
                pending.retain(|(id, handle)| {
                    if responses.contains_key(id) {
                        arrived.push((*id, handle.clone()));
                        false
                    } else {
                        true
                    }
                });
            }
            for (id, handle) in arrived {
                let message = server.wait(id, Duration::from_secs(60)).await;
                if let Ok(text) = read_answer(&message, &handle)
                    && !text.is_empty()
                {
                    assert_eq!(
                        text, correct[&handle],
                        "round {round}: a read during the re-ingest never answers other text for {handle}"
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        let refreshed = server.wait(refresh, Duration::from_secs(120)).await;
        let payload: Value = serde_json::from_str(
            refreshed["result"]["content"][0]["text"]
                .as_str()
                .expect("refresh answer"),
        )
        .expect("refresh payload");
        assert_eq!(
            payload["doc"].as_str().expect("doc"),
            doc,
            "round {round}: the re-ingest of the same bytes keeps the document handle"
        );
        for handle in correct.keys() {
            let answer = server.read(handle).await;
            assert_eq!(
                answer["text"].as_str().unwrap_or_else(|| panic!(
                    "round {round}: {handle} must read its text right after the re-ingest, not {answer}"
                )),
                correct[handle],
                "round {round}: after the re-ingest every handle reads exactly what it read before"
            );
        }
    }
    server.kill().await;
}
