//! A section that carries no text (a title page, a cover, an image-only page) must not answer with
//! the next section's text as if it were the caller's. `read` from such a section answers
//! `empty_section`, names the first readable section the walk would have continued from in `next`,
//! and carries a `retry` that repeats the call from it. Reading on from the document handle still
//! skips the empty section in reading order, unchanged.

#[path = "support/v2_mcp.rs"]
mod v2_mcp;

use serde_json::json;

use v2_mcp::{
    call, epub_book_with_empty_chapter, payload, read_items, start_client, tool_error, v2_open,
    v2_read, walk,
};

async fn open_fixture() -> (v2_mcp::Client, tempfile::TempDir, serde_json::Value) {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let document_path = directory.path().join("empty-chapter.epub");
    std::fs::write(&document_path, epub_book_with_empty_chapter())
        .expect("fixture should be written");
    let client = start_client(directory.path(), std::path::Path::new("memory")).await;
    let opened = v2_open(&client, &document_path).await;
    (client, directory, opened)
}

async fn outline_rows(client: &v2_mcp::Client, doc: &str) -> Vec<(String, String, usize)> {
    let outline = payload(
        &call(
            client,
            "outline",
            json!({ "at": doc, "depth": 8, "limit": 100 }),
        )
        .await,
    );
    outline["items"]
        .as_array()
        .expect("outline items")
        .iter()
        .map(|row| {
            (
                row[0].as_str().expect("handle").to_owned(),
                row[1].as_str().expect("title").to_owned(),
                row[3].as_u64().expect("chars") as usize,
            )
        })
        .collect()
}

#[tokio::test]
async fn reading_an_empty_section_answers_empty_section_with_the_next_readable_section() {
    let (client, _directory, opened) = open_fixture().await;
    let doc = opened["doc"].as_str().expect("doc handle").to_owned();
    let rows = outline_rows(&client, &doc).await;
    let (empty_handle, empty_title, _) = rows
        .iter()
        .find(|(_, _, chars)| *chars == 0)
        .cloned()
        .unwrap_or_else(|| panic!("the fixture has an empty section: {rows:?}"));
    assert_eq!(empty_title, "Title Page", "{rows:?}");
    let (readable_handle, _, _) = rows
        .iter()
        .find(|(_, _, chars)| *chars > 0)
        .cloned()
        .unwrap_or_else(|| panic!("the fixture has a readable section: {rows:?}"));

    // The flat (single-item) read answers empty_section, and the first readable section it names
    // is the next readable section in body order — never a silent jump.
    let result = v2_read(&client, &empty_handle, json!({})).await;
    let error = tool_error(&result);
    assert_eq!(
        error["error"], "empty_section",
        "the empty section answers empty_section: {error}"
    );
    assert!(
        error["hint"]
            .as_str()
            .expect("hint")
            .contains("Readable Chapter"),
        "the hint names the next readable section: {error}"
    );
    assert_eq!(
        error["next"][0].as_str(),
        Some(readable_handle.as_str()),
        "next names the next readable section's handle: {error}"
    );
    assert_eq!(
        error["next"][1].as_str(),
        Some("Readable Chapter"),
        "next names the next readable section's title: {error}"
    );
    assert_eq!(
        error["retry"]["from"].as_str(),
        Some(readable_handle.as_str()),
        "the retry repeats the call from the next readable section: {error}"
    );

    // A batch read answers the same way, and repeats the caller's arguments in the retry.
    let batch = v2_read(
        &client,
        &empty_handle,
        json!({ "max_chars": 4000, "back": 1 }),
    )
    .await;
    let batch_error = tool_error(&batch);
    assert_eq!(batch_error["error"], "empty_section", "{batch_error}");
    assert_eq!(batch_error["retry"]["max_chars"], json!(4000));
    assert_eq!(batch_error["retry"]["back"], json!(1));
    assert_eq!(
        batch_error["retry"]["from"].as_str(),
        Some(readable_handle.as_str()),
        "{batch_error}"
    );

    // The retry the error carries is executable: it reads the first sentence of that section.
    let retried = v2_read(
        &client,
        batch_error["retry"]["from"].as_str().expect("retry from"),
        json!({}),
    )
    .await;
    assert!(
        retried.is_error != Some(true),
        "the retry reads the next readable section: {retried:?}"
    );
    assert_eq!(
        payload(&retried)["text"].as_str(),
        Some("First readable sentence."),
    );

    // The document handle still reads the whole book in order: the empty section is skipped, and
    // no section is repeated.
    let items = walk(&client, &doc, json!({})).await;
    let texts = items
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        ["First readable sentence.", "Second readable sentence."],
        "the whole-book walk skips the empty section, unchanged: {items:?}"
    );

    client
        .cancel()
        .await
        .expect("MCP process should close cleanly");
}

#[tokio::test]
async fn reading_a_section_with_text_is_not_empty_section() {
    // Negative case: a non-empty section of the same fixture still answers its own text, and the
    // answer carries no empty_section fields.
    let (client, _directory, opened) = open_fixture().await;
    let doc = opened["doc"].as_str().expect("doc handle").to_owned();
    let rows = outline_rows(&client, &doc).await;
    let (readable_handle, _, _) = rows
        .iter()
        .find(|(_, _, chars)| *chars > 0)
        .cloned()
        .expect("the fixture has a readable section");

    let result = v2_read(&client, &readable_handle, json!({})).await;
    assert!(
        result.is_error != Some(true),
        "a readable section reads: {result:?}"
    );
    let flat = payload(&result);
    assert_eq!(flat["text"].as_str(), Some("First readable sentence."));
    assert!(
        flat.get("next").is_none() || flat["next"].is_string(),
        "a flat read carries a handle as next, never a section pair: {flat}"
    );
    let items = read_items(&flat, &readable_handle);
    assert_eq!(items.len(), 1);
    assert!(
        items[0].0.starts_with(&readable_handle),
        "the item belongs to the asked-for section: {items:?}"
    );

    client
        .cancel()
        .await
        .expect("MCP process should close cleanly");
}
