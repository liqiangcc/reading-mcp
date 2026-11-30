//! pgf PR-2 (MCP-82): a sentence that continues across a page break reaches the reader as one
//! sentence instead of two units, because the section builders join the two pages with one line
//! break instead of a blank line when the continuation rule matches.

use lopdf::content::{Content, Operation};
use lopdf::{Bookmark, Document as PdfDocument, Object, ObjectId, Stream, dictionary, text_string};
use reading_mcp::application::ports::Parser;
use reading_mcp::application::ports::RetrievedResource;
use reading_mcp::domain::{Document, DocumentSource, MediaType};
use reading_mcp::parsing::PdfParser;

/// One `BT`/`Tf`/`Td`/`Tj`/`ET` line per string, stacked down the page: every block is one
/// extracted line, so a page of `["first line", "second line"]` extracts as
/// `"first line\nsecond line"`.
fn lines_page_operations(font: &str, lines: &[&str]) -> Vec<Operation> {
    let mut operations = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        operations.extend([
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![font.into(), 12.into()]),
            Operation::new("Td", vec![72.into(), (700 - index as i64 * 14).into()]),
            Operation::new("Tj", vec![Object::string_literal(*line)]),
            Operation::new("ET", vec![]),
        ]);
    }
    operations
}

fn bytes_lines_page_operations(font: &str, lines: &[Vec<u8>]) -> Vec<Operation> {
    let mut operations = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        operations.extend([
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![font.into(), 12.into()]),
            Operation::new("Td", vec![72.into(), (700 - index as i64 * 14).into()]),
            Operation::new(
                "Tj",
                vec![Object::String(line.clone(), lopdf::StringFormat::Literal)],
            ),
            Operation::new("ET", vec![]),
        ]);
    }
    operations
}

/// A simple font whose `Differences` array names `uniXXXX` glyphs: byte `33 + index` decodes to
/// the character at that index of `characters`. Returns the resources and the encoder.
fn cjk_fixture(
    document: &mut PdfDocument,
    characters: &[char],
) -> (lopdf::Dictionary, impl Fn(&str) -> Vec<u8> + use<>) {
    assert!(characters.len() <= 200, "one byte per glyph");
    let mut differences = vec![Object::Integer(33)];
    for character in characters {
        differences.push(Object::Name(
            format!("uni{:04X}", *character as u32).into_bytes(),
        ));
    }
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "IMFCTT1",
        "Encoding" => dictionary! {
            "Type" => "Encoding",
            "Differences" => differences,
        },
    });
    let owned: Vec<char> = characters.to_vec();
    let encode = move |text: &str| -> Vec<u8> {
        text.chars()
            .map(|character| {
                if character.is_ascii() {
                    return character as u8;
                }
                let index = owned
                    .iter()
                    .position(|candidate| *candidate == character)
                    .unwrap_or_else(|| panic!("the fixture font has no glyph for {character}"));
                33 + index as u8
            })
            .collect()
    };
    (
        dictionary! { "Font" => dictionary! { "F1" => font_id } },
        encode,
    )
}

/// The fixture PDF: top-level outline entries at the given pages, so the native-TOC builder
/// runs and one section spans every page after its entry. The caller owns the document so a
/// fixture font is added before the pages reference it.
fn build_pdf_bytes_in(
    mut document: PdfDocument,
    pages: Vec<(Vec<Operation>, lopdf::Dictionary)>,
    titles: &[&str],
) -> Vec<u8> {
    let pages_id = document.new_object_id();
    let mut page_ids = Vec::new();
    for (operations, resources) in pages {
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            Content { operations }
                .encode()
                .expect("fixture content should encode"),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => Object::Dictionary(resources),
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        page_ids.push(page_id);
    }
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => page_ids
                .iter()
                .copied()
                .map(Object::Reference)
                .collect::<Vec<_>>(),
            "Count" => page_ids.len() as i64,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    let info_id = document.add_object(dictionary! {
        "Title" => text_string("Page Break Fixture"),
    });
    document.trailer.set("Root", catalog_id);
    document.trailer.set("Info", info_id);

    for (index, title) in titles.iter().enumerate() {
        document.add_bookmark(
            Bookmark::new((*title).into(), [0.0, 0.0, 0.0], 0, page_ids[index]),
            None,
        );
    }
    // A single entry heads the fixture, so the whole document is one section and every page
    // break inside it is a join point the rule decides.
    if let Some(outline_id) = document.build_outline() {
        document
            .get_dictionary_mut(catalog_id)
            .expect("catalog should exist")
            .set("Outlines", outline_id);
    }

    let mut bytes = Vec::new();
    document
        .save_to(&mut bytes)
        .expect("fixture PDF should serialize");
    bytes
}

async fn parse_bytes(bytes: Vec<u8>) -> Document {
    let source = DocumentSource("memory:page-break.pdf".into());
    PdfParser
        .parse(RetrievedResource {
            source: source.clone(),
            final_source: source,
            media_type: MediaType("application/pdf".into()),
            bytes,
            etag: None,
            last_modified: None,
            metadata: Default::default(),
        })
        .await
        .expect("the fixture PDF parses")
}

fn latin_pdf(page_lines: &[&[&str]], titles: &[&str]) -> Vec<u8> {
    // The document is built inside `build_pdf_bytes`; the operations only name the font key
    // `F1`, so they can be encoded before the font object exists. The resources dictionary
    // carries no object ids yet — the font is added there inside the builder.
    let pages = page_lines
        .iter()
        .map(|lines| lines_page_operations("F1", lines))
        .collect();
    build_latin_pdf(pages, titles)
}

fn build_latin_pdf(pages: Vec<Vec<Operation>>, titles: &[&str]) -> Vec<u8> {
    let mut document = PdfDocument::with_version("1.5");
    let font_id: ObjectId = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources = dictionary! { "Font" => dictionary! { "F1" => font_id } };
    let pages = pages
        .into_iter()
        .map(|operations| (operations, resources.clone()))
        .collect();
    build_pdf_bytes_in(document, pages, titles)
}

fn sentence_texts(document: &Document) -> Vec<String> {
    document
        .sentence_text_units()
        .units
        .iter()
        .map(|unit| unit.text.clone())
        .collect()
}

fn flatten_contents(document: &Document) -> Vec<(String, String)> {
    fn walk(section: &reading_mcp::domain::Section, out: &mut Vec<(String, String)>) {
        out.push((section.title.clone(), section.content.clone()));
        for child in &section.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for section in &document.root_sections {
        walk(section, &mut out);
    }
    out
}

#[tokio::test]
async fn a_sentence_across_the_page_break_is_one_unit() {
    let bytes = latin_pdf(
        &[
            &[
                "One",
                "Our three-factor model includes the market factor as well as size and value",
            ],
            &["factors incorporating the China-specific elements. For comparison, we construct."],
        ],
        &["One"],
    );
    let document = parse_bytes(bytes).await;
    let texts = sentence_texts(&document);
    assert!(
        texts
            .iter()
            .any(|text| { text.contains("value") && text.contains("factors incorporating") }),
        "the sentence did not survive the page break as one unit: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.trim()
            == "Our three-factor model includes the market factor as well as size and value"),
        "the sentence reached the reader in two units: {texts:?}"
    );
}

#[tokio::test]
async fn a_heading_at_the_top_of_the_page_still_starts_a_new_paragraph() {
    let bytes = latin_pdf(
        &[
            &["One", "a sentence that never ends on"],
            &["Results", "body of the results section."],
        ],
        &["One"],
    );
    let document = parse_bytes(bytes).await;
    let contents = flatten_contents(&document);
    let joined = contents
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<String>();
    // `Results` opens capitalised, so the unfinished sentence on the left page does not reach
    // across the break: the blank line stays.
    assert!(
        joined.contains("on\n\nResults"),
        "the heading was joined into the sentence: {joined:?}"
    );
}

#[tokio::test]
async fn a_terminal_before_a_capitalised_page_stays_two_sentences() {
    let bytes = latin_pdf(
        &[
            &["One", "The first paragraph ends on this page."],
            &["The next paragraph begins here and ends."],
        ],
        &["One"],
    );
    let document = parse_bytes(bytes).await;
    let contents = flatten_contents(&document);
    let joined = contents
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<String>();
    assert!(
        joined.contains("page.\n\nThe next"),
        "the paragraphs joined across a terminal: {joined:?}"
    );
}

#[tokio::test]
async fn a_cjk_continuation_across_the_break_is_one_sentence() {
    let mut document = PdfDocument::with_version("1.5");
    // 32 CJK characters, enough for a prose-shaped continuation line and a heading-shaped one.
    let characters: Vec<char> = "中文研究定价效率市场因素以及风险收益作用关系实证分析结果表明显著结论假设检验样本数据回归估计稳健".chars().collect();
    let (resources, encode) = cjk_fixture(&mut document, &characters);
    let left_tail = encode("中文研究定价效率市场");
    let right_first = encode("以及风险收益作用关系实证分析结果表明显著");
    let heading = encode("结论");
    let rest = encode("中文研究定价效率市场因素");
    // One outline entry at page 1, so the whole document is one section and every page break
    // is a join point: page 2 opens with the continuation of page 1's unfinished sentence,
    // page 3 with the bare CJK heading `结论`.
    let pages = vec![
        (
            bytes_lines_page_operations("F1", &[encode("市场"), left_tail]),
            resources.clone(),
        ),
        (
            bytes_lines_page_operations(
                "F1",
                &[right_first.clone(), encode("中文研究定价效率市场")],
            ),
            resources.clone(),
        ),
        (
            bytes_lines_page_operations("F1", &[heading, rest]),
            resources,
        ),
    ];
    let bytes = build_pdf_bytes_in(document, pages, &["市场"]);
    let document = parse_bytes(bytes).await;
    let contents = flatten_contents(&document);
    let first = contents
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<String>();
    // The continuation line and its predecessor sit in one paragraph (single line break),
    // while the heading page keeps its blank line.
    assert!(
        first.contains("中文研究定价效率市场\n以及风险收益作用关系实证分析结果表明显著"),
        "the CJK sentence split at the page break: {first:?}"
    );
    // Section 风险 ends with an unfinished sentence too, but page 3 opens with the bare CJK
    // heading `结论` — no punctuation, shorter than a prose line — so the blank line stays.
    assert!(
        first.contains("中文研究定价效率市场\n\n结论"),
        "the CJK heading was joined: {first:?}"
    );
}

#[tokio::test]
async fn a_table_page_in_between_is_not_joined_into_prose() {
    let bytes = latin_pdf(
        &[
            &["One", "Table 7 summarises the results"],
            &["Two", "Method Alpha 0.42 0.31", "Method Beta 0.51 0.22"],
            &[
                "As the last column shows, the gaps are small.",
                "and the caption sentence continues.",
            ],
        ],
        &["One"],
    );
    let document = parse_bytes(bytes).await;
    let contents = flatten_contents(&document);
    let joined = contents
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<String>();
    assert!(
        joined.contains("results\n\nTwo\nMethod Alpha"),
        "prose was joined into the table page: {joined:?}"
    );
    // A table page breaks the prose on both sides: the page before it ends without a terminal
    // yet the upper-case row opener and the capitalised caption opener are no continuations.
    assert!(
        joined.contains("0.22\n\nAs the last column"),
        "the capitalised caption opener was joined into the table: {joined:?}"
    );
}
