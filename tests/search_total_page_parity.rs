//! `total` counts exactly the hits a caller can page through: every matching sentence, every
//! matching paragraph none of whose sentences matched, and every matching section title.
//!
//! A paragraph copy a matching sentence already answers is neither a hit nor a count, so it never
//! takes a page slot from a unit that is retrievable. Both halves of that rule are visible here:
//! a page cut by `limit` still holds every retrievable hit it was told about, and a paragraph whose
//! tokens sit in different sentences is a hit of its own.
//!
//! Every fixture phrase is invented text of the same shape.

use super::v2_mcp;

use serde_json::{Value, json};
use v2_mcp::{call, payload, start_client, v2_open};

async fn search(client: &v2_mcp::Client, doc: &str, query: &str, limit: usize) -> Value {
    payload(
        &call(
            client,
            "search",
            json!({ "doc": doc, "query": query, "limit": limit }),
        )
        .await,
    )
}

fn kinds(found: &Value) -> (usize, usize, usize) {
    let mut sentence = 0;
    let mut paragraph = 0;
    let mut section = 0;
    for hit in found["hits"].as_array().expect("hits") {
        match hit[2].as_str().expect("kind") {
            "sentence" => sentence += 1,
            "paragraph" => paragraph += 1,
            "section" => section += 1,
            other => panic!("unknown hit kind {other}: {found}"),
        }
    }
    (sentence, paragraph, section)
}

/// Six prose paragraphs that each hold `zephyr` in their one sentence, then a code block that holds
/// it too. The block is a coarse paragraph, so it is a hit of its own, and it ranks below the six
/// sentence hits and below the six paragraph copies: a page of ten is filled by copies the caller
/// never sees unless the copies are dropped before the page is cut.
fn zephyr_book() -> &'static str {
    "# Field Notes\n\n\
     Aurora one mentions zephyr plainly.\n\n\
     Aurora two mentions zephyr plainly.\n\n\
     Aurora three mentions zephyr plainly.\n\n\
     Aurora four mentions zephyr plainly.\n\n\
     Aurora five mentions zephyr plainly.\n\n\
     Aurora six mentions zephyr plainly.\n\n\
     ```text\nBasalt keeps zephyr as a block of its own.\n```\n"
}

#[tokio::test]
async fn a_page_limit_counts_only_the_hits_a_caller_can_read() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let path = directory.path().join("zephyr.md");
    tokio::fs::write(&path, zephyr_book())
        .await
        .expect("fixture should be written");
    let client = start_client(directory.path(), &directory.path().join("state")).await;
    let doc = v2_open(&client, &path).await["doc"]
        .as_str()
        .expect("doc handle")
        .to_owned();

    // Six sentences and one block: seven retrievable hits, and the page holds all seven even though
    // the six paragraph copies of those sentences rank above the block.
    let found = search(&client, &doc, "zephyr", 10).await;
    assert_eq!(
        found["total"], 7,
        "the count is the retrievable hits, not the page size: {found}"
    );
    let hits = found["hits"].as_array().expect("hits");
    assert_eq!(
        hits.len(),
        7,
        "a page of ten holds every retrievable hit, and no copy of one: {found}"
    );
    assert_eq!(
        kinds(&found),
        (6, 1, 0),
        "six sentence hits and the code block: {found}"
    );
    let block = hits
        .iter()
        .find(|hit| hit[2] == "paragraph")
        .expect("the code block is the paragraph hit");
    assert!(
        block[1].as_str().expect("snippet").contains("zephyr"),
        "the block hit carries its match: {found}"
    );
    let read = payload(&call(&client, "read", json!({ "from": block[0] })).await);
    assert!(
        v2_mcp::flat_text(&read).contains("zephyr"),
        "the block hit reads at the block: {read}"
    );

    // The count never depends on the page size: the same seven for a page of one.
    let small = search(&client, &doc, "zephyr", 1).await;
    assert_eq!(
        small["total"], 7,
        "the count is the page size's senior: {small}"
    );
    assert_eq!(small["hits"].as_array().expect("hits").len(), 1);

    client.cancel().await.expect("client should close cleanly");
}

/// One paragraph holding `zephyr` in its first sentence and `quasar` in its second, plus filler that
/// holds neither: no single sentence matches both tokens, so the paragraph is the hit.
fn spanning_book() -> &'static str {
    "# Ledger\n\n\
     Alpha holds zephyr in its own sentence. Beta holds quasar in another one.\n\n\
     A filler sentence holds neither of the two words.\n"
}

#[tokio::test]
async fn a_paragraph_whose_sentences_do_not_match_is_a_counted_hit() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let path = directory.path().join("spanning.md");
    tokio::fs::write(&path, spanning_book())
        .await
        .expect("fixture should be written");
    let client = start_client(directory.path(), &directory.path().join("state")).await;
    let doc = v2_open(&client, &path).await["doc"]
        .as_str()
        .expect("doc handle")
        .to_owned();

    let found = search(&client, &doc, "zephyr quasar", 50).await;
    assert_eq!(
        found["total"], 1,
        "the paragraph that holds both tokens is the one retrievable hit: {found}"
    );
    let hits = found["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 1, "the count and the page agree: {found}");
    assert_eq!(
        kinds(&found),
        (0, 1, 0),
        "the hit is the paragraph, not a sentence of it: {found}"
    );
    // Reading from the paragraph handle walks its sentences, so both tokens arrive over the pages.
    let mut text = String::new();
    let mut cursor = hits[0][0].as_str().expect("handle").to_owned();
    for _ in 0..5 {
        let read = payload(&call(&client, "read", json!({ "from": cursor })).await);
        text.push_str(&v2_mcp::flat_text(&read));
        match read["next"].as_str() {
            Some(next) => cursor = next.to_owned(),
            None => break,
        }
    }
    assert!(
        text.contains("zephyr") && text.contains("quasar"),
        "the hit reads the paragraph holding both: {text:?}"
    );

    // The same page asked for by a query whose tokens do share a sentence: the sentence is the hit
    // and the paragraph copy is not counted, so the two rules meet in one document.
    let single = search(&client, &doc, "filler", 50).await;
    assert_eq!(single["total"], 1, "one sentence holds the word: {single}");
    assert_eq!(single["hits"].as_array().expect("hits").len(), 1);
    assert_eq!(
        kinds(&single),
        (1, 0, 0),
        "the prose paragraph is answered by its sentence: {single}"
    );

    client.cancel().await.expect("client should close cleanly");
}
