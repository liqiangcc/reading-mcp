use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use encoding_rs::{Encoding, REPLACEMENT, WINDOWS_1252};
use markup5ever::interface::tree_builder::TreeSink;
use scraper::node::Node;
use scraper::{ElementRef, Html, HtmlTreeSink, Selector};

use crate::application::ports::{ApplicationError, Parser, RetrievedResource};
use crate::domain::{
    Document, Location, NormalizedBlock, NormalizedBlockKind, NormalizedBlockMap,
    NormalizedBlockProvenance, NormalizedTextRange, Section, SectionId,
};

use super::blocking::run_blocking;
use super::charset::{DetectedCharset, content_type_charset};
use super::common::{content_hash, document_id, slugify, title_from_metadata};

#[derive(Clone, Default)]
pub struct HtmlParser;

#[derive(Clone, Debug)]
struct NativeBodyBlock {
    kind: NormalizedBlockKind,
    text: String,
    anchor: Option<String>,
    source_ordinal: usize,
}

#[derive(Clone, Debug)]
struct HeadingEvent {
    level: u8,
    title: String,
    anchor: Option<String>,
    body: Vec<NativeBodyBlock>,
    ordinal: usize,
}

#[derive(Clone, Debug)]
struct SectionNode {
    id: SectionId,
    parent: Option<usize>,
    title: String,
    level: u8,
    content: String,
    location: Location,
    path: Vec<String>,
    blocks: Vec<NormalizedBlock>,
}

impl HtmlParser {
    pub(super) fn parse_sync(
        &self,
        resource: RetrievedResource,
    ) -> Result<Document, ApplicationError> {
        let hash = content_hash(&resource.bytes);
        let id = document_id(&resource.final_source, &hash);
        let mut metadata = resource.metadata;
        let (html, charset) = decode_html(&resource.bytes, &resource.media_type.0)?;
        if let Some((encoding, origin)) = charset {
            metadata.insert("html_charset".into(), encoding.name().into());
            metadata.insert("html_charset_source".into(), origin.into());
        }

        let document = remove_noise(Html::parse_document(&html))?;
        let root = content_root(&document)?;
        let (events, preamble) = collect_content(root)?;
        capture_html_metadata(&document, &mut metadata)?;

        let fallback_title = title_from_metadata(&metadata, &resource.final_source);
        let title = events
            .iter()
            .find(|event| event.level == 1)
            .map(|event| event.title.clone())
            .or_else(|| metadata.get("html_title").cloned())
            .unwrap_or_else(|| fallback_title.clone());

        let (root_sections, blocks) = if events.is_empty() {
            let section_id = SectionId("section://document".into());
            let (content, blocks) = if preamble.is_empty() {
                (
                    collapse_whitespace(&root.text().collect::<Vec<_>>().join("")),
                    Vec::new(),
                )
            } else {
                render_blocks(&section_id, &preamble)
            };

            (
                vec![Section {
                    id: section_id,
                    parent_id: None,
                    title: title.clone(),
                    level: 1,
                    content,
                    location: Location {
                        section_path: vec!["document".into()],
                        native_location: Some("html:document".into()),
                        ..Location::default()
                    },
                    children: vec![],
                }],
                blocks,
            )
        } else {
            build_html_sections(&events, &preamble)
        };

        let mut normalized = Document {
            id,
            source: resource.final_source,
            title,
            media_type: resource.media_type,
            content_hash: hash,
            metadata,
            root_sections,
        };
        normalized
            .set_normalized_block_map(NormalizedBlockMap::new(blocks))
            .map_err(|error| ApplicationError::ParseFailed(error.to_string()))?;
        Ok(normalized)
    }
}

#[async_trait]
impl Parser for HtmlParser {
    async fn parse(&self, resource: RetrievedResource) -> Result<Document, ApplicationError> {
        run_blocking(move || HtmlParser.parse_sync(resource)).await
    }
}

/// Decodes HTML bytes: valid UTF-8 as-is (charset `None`), otherwise by WHATWG precedence.
pub(super) fn decode_html<'a>(
    bytes: &'a [u8],
    content_type: &str,
) -> Result<(Cow<'a, str>, Option<DetectedCharset>), ApplicationError> {
    let error = match std::str::from_utf8(bytes) {
        Ok(text) => return Ok((Cow::Borrowed(text), None)),
        Err(error) => error,
    };
    let invalid_at = error.valid_up_to();
    let unsupported = |detail: String| {
        ApplicationError::UnsupportedTextEncoding(format!(
            "{detail}; first invalid UTF-8 byte at offset {invalid_at}"
        ))
    };
    let declared = |label: &str, origin: &str| {
        Encoding::for_label(label.as_bytes())
            .filter(|encoding| *encoding != REPLACEMENT)
            .ok_or_else(|| {
                unsupported(format!(
                    "declared HTML charset {label:?} (charset source: {origin}) is not supported"
                ))
            })
    };
    let (encoding, origin, body) = if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        (encoding, "bom", &bytes[bom_len..])
    } else if let Some(label) = content_type_charset(content_type) {
        (declared(label, "http")?, "http", bytes)
    } else if let Some(label) = meta_charset(bytes) {
        // WHATWG: a <meta>-declared UTF-16 charset is treated as UTF-8.
        (declared(&label, "meta")?.output_encoding(), "meta", bytes)
    } else {
        (WINDOWS_1252, "fallback", bytes)
    };
    let text = encoding
        .decode_without_bom_handling_and_without_replacement(body)
        .ok_or_else(|| {
            unsupported(format!(
                "HTML bytes are not valid {} (charset source: {origin})",
                encoding.name()
            ))
        })?;
    Ok((text, Some((encoding, origin))))
}

fn meta_charset(bytes: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).to_ascii_lowercase();
    let mut rest = head.as_str();
    while let Some(start) = rest.find("<meta") {
        let tag = &rest[start + "<meta".len()..];
        let (attributes, after) = tag.split_at(tag.find('>').unwrap_or(tag.len()));
        if let Some(value) = charset_attribute(attributes) {
            return Some(value.to_owned());
        }
        rest = after;
    }
    None
}

fn charset_attribute(attributes: &str) -> Option<&str> {
    let (_, value) = attributes.split_once("charset")?;
    let value = value
        .trim_start()
        .strip_prefix('=')?
        .trim_start()
        .trim_start_matches(['"', '\'']);
    let end = value
        .find(|c: char| matches!(c, '"' | '\'' | ';' | '/') || c.is_whitespace())
        .unwrap_or(value.len());
    (end > 0).then(|| &value[..end])
}

fn remove_noise(document: Html) -> Result<Html, ApplicationError> {
    let selector = selector("script, style, nav, footer, aside, noscript, template, svg")?;
    let node_ids = document
        .select(&selector)
        .map(|element| element.id())
        .collect::<Vec<_>>();
    let tree = HtmlTreeSink::new(document);
    for id in node_ids {
        tree.remove_from_parent(&id);
    }
    Ok(tree.finish())
}

fn content_root(document: &Html) -> Result<ElementRef<'_>, ApplicationError> {
    for query in ["main", "article", "body"] {
        let selector = selector(query)?;
        if let Some(element) = document.select(&selector).next() {
            return Ok(element);
        }
    }

    Ok(document.root_element())
}

fn capture_html_metadata(
    document: &Html,
    metadata: &mut BTreeMap<String, String>,
) -> Result<(), ApplicationError> {
    let title_selector = selector("title")?;
    if let Some(title) = document.select(&title_selector).next() {
        let value = normalized_element_text(title);
        if !value.is_empty() {
            metadata.insert("html_title".into(), value);
        }
    }

    let link_selector = selector("link[rel]")?;
    if let Some(canonical) = document.select(&link_selector).find(|element| {
        element.value().attr("rel").is_some_and(|rel| {
            rel.split_ascii_whitespace()
                .any(|item| item.eq_ignore_ascii_case("canonical"))
        })
    }) && let Some(href) = canonical.value().attr("href")
    {
        metadata.insert("canonical_href".into(), href.to_string());
    }

    Ok(())
}

fn collect_content(
    root: ElementRef<'_>,
) -> Result<(Vec<HeadingEvent>, Vec<NativeBodyBlock>), ApplicationError> {
    let block_selector = selector(
        "h1, h2, h3, h4, h5, h6, p, pre, blockquote, li, table, center, figcaption, caption",
    )?;
    let mut events: Vec<HeadingEvent> = Vec::new();
    let mut preamble = Vec::new();
    let mut body_ordinal = 0usize;

    for element in root.select(&block_selector) {
        let tag = element.value().name();
        if let Some(level) = heading_level(tag) {
            let title = normalized_element_text(element);
            if title.is_empty() {
                continue;
            }
            events.push(HeadingEvent {
                level,
                title,
                anchor: element.value().attr("id").map(str::to_string),
                body: Vec::new(),
                ordinal: events.len() + 1,
            });
            continue;
        }

        let Some(kind) =
            normalized_block_kind(tag).or_else(|| caption_container_kind(tag, element))
        else {
            continue;
        };
        if has_native_body_block_ancestor(element) {
            continue;
        }
        // A quote or a list item that holds paragraphs is one block per paragraph, each keeping
        // the container's kind: the container's own text is those paragraphs run together, with
        // no boundary a reader or a segmenter can see. A container whose text is not all inside
        // its paragraphs (stray text, a nested list, a nested quote) keeps one block, so no text
        // is dropped.
        let container_paragraphs = match tag {
            "blockquote" | "li" => native_container_paragraphs(element),
            _ => Vec::new(),
        };
        if !container_paragraphs.is_empty()
            && container_text_is_all_in_paragraphs(element, &container_paragraphs)
        {
            let container_anchor = element.value().attr("id").map(str::to_string);
            let mut first = true;
            for paragraph in container_paragraphs {
                let text = normalized_element_text(paragraph);
                if text.is_empty() {
                    continue;
                }
                // An `<ol>` item's marker belongs to the item, so it goes on the first paragraph
                // only.
                let text = match (first, kind) {
                    (true, NormalizedBlockKind::ListItem) => {
                        match ordered_list_ordinal_prefix(element, &text) {
                            Some(prefix) => format!("{prefix}{text}"),
                            None => text,
                        }
                    }
                    _ => text,
                };
                first = false;
                body_ordinal += 1;
                let block = NativeBodyBlock {
                    kind,
                    text,
                    anchor: paragraph
                        .value()
                        .attr("id")
                        .map(str::to_string)
                        .or_else(|| container_anchor.clone()),
                    source_ordinal: body_ordinal,
                };
                push_native_body_block(&mut events, &mut preamble, block);
            }
            continue;
        }

        let texts = match tag {
            "pre" => vec![preformatted_text(element)],
            // One block per table row, so a row boundary is visible in the read stream and an
            // empty cell keeps its column position as an empty field.
            "table" => normalized_table_rows(element)?,
            _ => vec![normalized_element_text(element)],
        };
        // A table yields several blocks for one element: only the first of them carries the
        // element's own anchor, so one native location is never claimed twice.
        let mut anchor = element.value().attr("id").map(str::to_string);
        for text in texts {
            if text.is_empty() {
                continue;
            }
            let text = if kind == NormalizedBlockKind::ListItem {
                match ordered_list_ordinal_prefix(element, &text) {
                    Some(prefix) => format!("{prefix}{text}"),
                    None => text,
                }
            } else {
                text
            };

            body_ordinal += 1;
            let block = NativeBodyBlock {
                kind,
                text,
                anchor: anchor.take(),
                source_ordinal: body_ordinal,
            };
            push_native_body_block(&mut events, &mut preamble, block);
        }
    }

    Ok((events, preamble))
}

/// `<ol>` items get their marker as text: `3. `, `c. `, `III. `, honouring
/// `<ol start>`, `reversed`, `type` and `<li value>`. `<ul>` items, and items
/// whose text already opens with the same number, are left alone.
fn ordered_list_ordinal_prefix(element: ElementRef<'_>, text: &str) -> Option<String> {
    let list = element.parent().and_then(ElementRef::wrap)?;
    if !list.value().name().eq_ignore_ascii_case("ol") {
        return None;
    }
    let value = ordered_list_item_value(list, element)?;
    let label = ordered_list_label(value, list.value().attr("type"));
    (!text_starts_with_ordinal(text, &label)).then(|| format!("{label}. "))
}

fn ordered_list_item_value(list: ElementRef<'_>, item: ElementRef<'_>) -> Option<i64> {
    let reversed = list.value().attr("reversed").is_some();
    let items = list
        .children()
        .filter_map(ElementRef::wrap)
        .filter(|child| child.value().name().eq_ignore_ascii_case("li"))
        .collect::<Vec<_>>();
    let start = list
        .value()
        .attr("start")
        .and_then(|start| start.trim().parse::<i64>().ok());
    let mut current = start.unwrap_or(if reversed { items.len() as i64 } else { 1 });
    let step = if reversed { -1 } else { 1 };
    for child in items {
        if let Some(value) = child
            .value()
            .attr("value")
            .and_then(|value| value.trim().parse::<i64>().ok())
        {
            current = value;
        }
        if child.id() == item.id() {
            return Some(current);
        }
        current += step;
    }
    None
}

fn ordered_list_label(value: i64, list_type: Option<&str>) -> String {
    match list_type {
        Some("a") if value > 0 => alphabetic_ordinal(value, false),
        Some("A") if value > 0 => alphabetic_ordinal(value, true),
        Some("i") => roman_ordinal(value, false).unwrap_or_else(|| value.to_string()),
        Some("I") => roman_ordinal(value, true).unwrap_or_else(|| value.to_string()),
        _ => value.to_string(),
    }
}

fn alphabetic_ordinal(value: i64, uppercase: bool) -> String {
    let mut remaining = value;
    let mut letters = Vec::new();
    while remaining > 0 {
        remaining -= 1;
        letters.push((b'a' + (remaining % 26) as u8) as char);
        remaining /= 26;
    }
    let label = letters.into_iter().rev().collect::<String>();
    if uppercase {
        label.to_uppercase()
    } else {
        label
    }
}

fn roman_ordinal(value: i64, uppercase: bool) -> Option<String> {
    const PLACES: [(i64, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    if !(1..=3999).contains(&value) {
        return None;
    }
    let mut remaining = value;
    let mut label = String::new();
    for (amount, glyph) in PLACES {
        while remaining >= amount {
            label.push_str(glyph);
            remaining -= amount;
        }
    }
    Some(if uppercase {
        label.to_uppercase()
    } else {
        label
    })
}

fn text_starts_with_ordinal(text: &str, label: &str) -> bool {
    let Some(rest) = text.strip_prefix(label) else {
        return false;
    };
    let mut rest = rest.chars();
    match rest.next() {
        None => true,
        // `1.5` is a decimal number, not an item whose own text is `1.`.
        Some('.' | '\u{ff0e}') => !rest.next().is_some_and(|next| next.is_ascii_digit()),
        Some('\u{3001}' | ')' | '\u{ff09}' | ':' | '\u{ff1a}') => true,
        Some(next) => next.is_whitespace(),
    }
}

fn push_native_body_block(
    events: &mut [HeadingEvent],
    preamble: &mut Vec<NativeBodyBlock>,
    block: NativeBodyBlock,
) {
    if let Some(current) = events.last_mut() {
        current.body.push(block);
    } else {
        preamble.push(block);
    }
}

/// The `<p>` children of a `blockquote`/`li`, in document order.
///
/// A paragraph nested under another block container (`li > blockquote > p`) belongs to that
/// container, not to this one, so the split below never emits it twice.
fn native_container_paragraphs(element: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    let container_id = element.id();
    element
        .descendants()
        .filter_map(ElementRef::wrap)
        .filter(|descendant| descendant.value().name() == "p")
        .filter(|paragraph| {
            nearest_native_body_block_ancestor(*paragraph)
                .is_some_and(|ancestor| ancestor.id() == container_id)
        })
        .collect()
}

/// True when every non-blank text node of `element` sits inside one of `paragraphs`.
fn container_text_is_all_in_paragraphs(
    element: ElementRef<'_>,
    paragraphs: &[ElementRef<'_>],
) -> bool {
    let paragraph_ids = paragraphs
        .iter()
        .map(|paragraph| paragraph.id())
        .collect::<Vec<_>>();
    element.descendants().all(|node| match node.value() {
        Node::Text(text) => {
            text.trim().is_empty()
                || node
                    .ancestors()
                    .any(|ancestor| paragraph_ids.contains(&ancestor.id()))
        }
        _ => true,
    })
}

/// A caption is a block wherever the book puts it.
///
/// `center`, `figcaption` and `caption` carry figure/table captions in real books, but none of
/// them was in the block selector, so the whole caption text was dropped from the document. It
/// becomes an ordinary `Paragraph` block - no new kind, so no persisted-schema change - and the
/// reader gets the caption as a normal unit after the image it belongs to.
///
/// A container that holds a block child is not a block itself: `<center><p>..</p></center>` keeps
/// the inner paragraph as the block, so the caption is never merged into one run-on range and an
/// existing kind is never re-labelled. A `<caption>` inside `<table>` stays suppressed the same
/// way, because the table owns its cell text.
fn caption_container_kind(tag: &str, element: ElementRef<'_>) -> Option<NormalizedBlockKind> {
    let is_caption_container = matches!(tag, "center" | "figcaption" | "caption");
    (is_caption_container && !has_native_body_block_descendant(element))
        .then_some(NormalizedBlockKind::Paragraph)
}

fn has_native_body_block_descendant(element: ElementRef<'_>) -> bool {
    let element_id = element.id();
    element
        .descendants()
        .filter(|node| node.id() != element_id)
        .filter_map(ElementRef::wrap)
        .any(|descendant| normalized_block_kind(descendant.value().name()).is_some())
}

fn has_native_body_block_ancestor(element: ElementRef<'_>) -> bool {
    let element_id = element.id();
    element
        .ancestors()
        .filter(|node| node.id() != element_id)
        .filter_map(ElementRef::wrap)
        .any(|ancestor| normalized_block_kind(ancestor.value().name()).is_some())
}

fn nearest_native_body_block_ancestor(element: ElementRef<'_>) -> Option<ElementRef<'_>> {
    let element_id = element.id();
    element
        .ancestors()
        .filter(|node| node.id() != element_id)
        .filter_map(ElementRef::wrap)
        .find(|ancestor| normalized_block_kind(ancestor.value().name()).is_some())
}

fn build_html_sections(
    events: &[HeadingEvent],
    preamble: &[NativeBodyBlock],
) -> (Vec<Section>, Vec<NormalizedBlock>) {
    let mut nodes: Vec<SectionNode> =
        Vec::with_capacity(events.len() + usize::from(!preamble.is_empty()));
    let mut last_at_level: [Option<usize>; 6] = [None; 6];
    let mut id_counts: HashMap<String, usize> = HashMap::new();

    if !preamble.is_empty() {
        let id = SectionId("section://preamble".into());
        let (content, blocks) = render_blocks(&id, preamble);
        nodes.push(SectionNode {
            id,
            parent: None,
            title: "Preamble".into(),
            level: 1,
            content,
            location: Location {
                section_path: vec!["Preamble".into()],
                native_location: Some("html:preamble".into()),
                ..Location::default()
            },
            path: vec!["Preamble".into()],
            blocks,
        });
    }

    let heading_base = nodes.len();
    for (event_index, event) in events.iter().enumerate() {
        let level_index = usize::from(event.level - 1);
        let parent_event_index = (0..level_index)
            .rev()
            .find_map(|index| last_at_level[index]);
        let parent = parent_event_index.map(|index| heading_base + index);

        for slot in last_at_level.iter_mut().skip(level_index) {
            *slot = None;
        }
        last_at_level[level_index] = Some(event_index);

        let mut path = parent
            .map(|parent_index| nodes[parent_index].path.clone())
            .unwrap_or_default();
        path.push(event.title.clone());

        let base_id = format!(
            "section://{}",
            path.iter()
                .map(|segment| slugify(segment))
                .collect::<Vec<_>>()
                .join("/")
        );
        let count = id_counts.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let section_id = SectionId(if *count == 1 {
            base_id
        } else {
            format!("{base_id}-{}", *count)
        });

        let native_location = event
            .anchor
            .as_ref()
            .map(|anchor| format!("html:#{anchor}"))
            .unwrap_or_else(|| format!("html:heading:{}", event.ordinal));
        let (content, blocks) = render_blocks(&section_id, &event.body);

        nodes.push(SectionNode {
            id: section_id,
            parent,
            title: event.title.clone(),
            level: event.level,
            content,
            location: Location {
                section_path: path.clone(),
                anchor: event.anchor.clone(),
                native_location: Some(native_location),
                ..Location::default()
            },
            path,
            blocks,
        });
    }

    let root_sections = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.parent.is_none())
        .map(|(index, _)| build_section(index, &nodes))
        .collect();
    let mut blocks = Vec::new();
    for node in &nodes {
        for block in &node.blocks {
            let mut block = block.clone();
            block.source_order = blocks.len();
            blocks.push(block);
        }
    }
    (root_sections, blocks)
}

fn render_blocks(
    owner_section_id: &SectionId,
    blocks: &[NativeBodyBlock],
) -> (String, Vec<NormalizedBlock>) {
    let mut content = String::new();
    let mut normalized_blocks = Vec::with_capacity(blocks.len());

    for (offset, block) in blocks.iter().enumerate() {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        let start = content.chars().count();
        content.push_str(&block.text);
        let end = content.chars().count();
        let normalized_range = NormalizedTextRange::new(start, end)
            .expect("rendered normalized block boundaries must be ordered");
        let native_location = block
            .anchor
            .as_ref()
            .map(|anchor| format!("html:#{anchor}"))
            .unwrap_or_else(|| {
                format!(
                    "html:block:{}:{}",
                    block.kind.as_str(),
                    block.source_ordinal
                )
            });
        normalized_blocks.push(NormalizedBlock {
            owner_section_id: owner_section_id.clone(),
            block_index: offset + 1,
            source_order: offset,
            kind: block.kind,
            normalized_range,
            native_anchor: block.anchor.clone(),
            native_location: Some(native_location),
            provenance: NormalizedBlockProvenance::XhtmlNativeBlock,
        });
    }

    (content, normalized_blocks)
}

fn build_section(index: usize, nodes: &[SectionNode]) -> Section {
    let node = &nodes[index];
    let children = nodes
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.parent == Some(index))
        .map(|(child_index, _)| build_section(child_index, nodes))
        .collect();

    Section {
        id: node.id.clone(),
        parent_id: node.parent.map(|parent| nodes[parent].id.clone()),
        title: node.title.clone(),
        level: node.level,
        content: node.content.clone(),
        location: node.location.clone(),
        children,
    }
}

fn heading_level(tag: &str) -> Option<u8> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn normalized_block_kind(tag: &str) -> Option<NormalizedBlockKind> {
    match tag {
        "p" => Some(NormalizedBlockKind::Paragraph),
        "blockquote" => Some(NormalizedBlockKind::BlockQuote),
        "li" => Some(NormalizedBlockKind::ListItem),
        "pre" => Some(NormalizedBlockKind::Preformatted),
        "table" => Some(NormalizedBlockKind::Table),
        _ => None,
    }
}

fn normalized_element_text(element: ElementRef<'_>) -> String {
    let mut marked = String::new();
    collect_marked_text(element, &mut marked);
    tighten_note_markers(&collapse_whitespace(&marked))
}

/// A note marker that the book wrapped in its own element (`<sup>`, a same-page `<a>`).
///
/// Text nodes are concatenated without a separator, so once the elements are gone nothing tells a
/// marker from an ordinary bracket. Tagging the marker here lets [`tighten_note_markers`] drop the
/// spaces the source left around it, and only there: a bracket the author typed as text, or a link
/// to another page, keeps its spacing.
const NOTE_MARKER_OPEN: char = '\u{e000}';
const NOTE_MARKER_CLOSE: char = '\u{e001}';

fn collect_marked_text(element: ElementRef<'_>, out: &mut String) {
    for child in element.children() {
        if let Some(text) = child.value().as_text() {
            out.push_str(text);
        } else if let Some(child) = ElementRef::wrap(child) {
            if is_note_marker_element(child) {
                out.push(NOTE_MARKER_OPEN);
                out.push_str(&collapse_whitespace(
                    &child.text().collect::<Vec<_>>().join(""),
                ));
                out.push(NOTE_MARKER_CLOSE);
            } else {
                collect_marked_text(child, out);
            }
        }
    }
}

fn is_note_marker_element(element: ElementRef<'_>) -> bool {
    let tag = element.value().name();
    if tag != "sup" && tag != "a" {
        return false;
    }
    if tag == "a"
        && element
            .value()
            .attr("href")
            .is_some_and(|href| !href.trim_start().starts_with('#'))
    {
        // A link to another page is content, not a note reference.
        return false;
    }
    let token = collapse_whitespace(&element.text().collect::<Vec<_>>().join(""));
    is_note_marker_token(&token)
}

/// The marker shapes the parser can recognise without a note table: `①`–`⑳`, `[n]`, `【n】`, and a
/// one-to-four-letter superscript such as the `i` of an inline endnote.
fn is_note_marker_token(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let rest = chars.as_str();
    match first {
        '\u{2460}'..='\u{2473}' => rest.is_empty(),
        '[' => rest.strip_suffix(']').is_some_and(is_marker_number),
        '【' => rest.strip_suffix('】').is_some_and(is_marker_number),
        'a'..='z' => rest.len() <= 3 && rest.bytes().all(|byte| byte.is_ascii_lowercase()),
        _ => false,
    }
}

fn is_marker_number(digits: &str) -> bool {
    !digits.is_empty() && digits.len() <= 3 && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Removes the source's separator spaces around a tagged note marker: one between a CJK character
/// and the marker, and one between the marker and the punctuation that closes the clause.
fn tighten_note_markers(value: &str) -> String {
    if !value.contains(NOTE_MARKER_OPEN) {
        return value.to_string();
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != NOTE_MARKER_OPEN {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        let Some(offset) = chars[index..]
            .iter()
            .position(|&ch| ch == NOTE_MARKER_CLOSE)
        else {
            out.extend(chars[index..].iter());
            break;
        };
        let end = index + offset;
        if out.ends_with(' ') && out.chars().rev().nth(1).is_some_and(is_cjk_text) {
            out.pop();
        }
        out.extend(&chars[index + 1..end]);
        index = end + 1;
        if chars.get(index) == Some(&' ')
            && chars
                .get(index + 1)
                .copied()
                .is_some_and(is_clause_punctuation)
        {
            index += 1;
        }
    }
    out
}

fn is_cjk_text(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2010..=0x2027
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

fn is_clause_punctuation(ch: char) -> bool {
    matches!(ch, '。' | '，' | '、' | '；' | '：' | ',' | ';' | ':')
}

/// A whitespace character that indents a line rather than separating markup: the books use
/// `U+00A0` runs and tabs for the indentation of a code line, while pretty-printed markup uses
/// spaces and newlines.
fn is_line_indent(value: char) -> bool {
    value.is_whitespace() && !matches!(value, ' ' | '\n' | '\r')
}

/// Text of a `<pre>` block, with its line structure kept.
///
/// Many EPUB listings put one line of code in one element
/// (`<pre><code><div>alpha();</div><div>beta();</div></code></pre>`), so joining only the text
/// nodes glued the lines together (`alpha();beta();`). A `<br>` and a block-level child (`div`,
/// `p`) end the current line; a literal newline in a text node is kept. Inline elements still
/// concatenate as before, and the whole listing stays one block.
fn preformatted_text(element: ElementRef<'_>) -> String {
    // A `<pre>` that uses elements for its lines is usually pretty-printed too: the newlines
    // and indentation *between* those elements are markup, not code. Drop such whitespace-only
    // text nodes, otherwise every listing would gain a blank line between its lines.
    let has_block_children = element
        .descendants()
        .filter_map(ElementRef::wrap)
        .any(|node| matches!(node.value().name(), "div" | "p" | "br"));
    let mut lines = PreformattedLines::default();
    collect_preformatted_lines(element, has_block_children, &mut lines);
    lines.finish()
}

#[derive(Default)]
struct PreformattedLines {
    text: String,
}

impl PreformattedLines {
    fn push_text(&mut self, value: &str) {
        for (index, part) in value.split('\n').enumerate() {
            if index > 0 {
                // A literal newline is content: keep a blank line as a blank line.
                self.end_line();
            }
            self.text.push_str(part);
        }
    }

    fn end_line(&mut self) {
        self.text.push('\n');
    }

    /// A block boundary only starts a new line when the current line has content, so the
    /// element after a closing `</div>` does not leave an empty line behind.
    ///
    /// A trailing run of line indentation (`U+00A0`, a tab) belongs to the line that starts
    /// here, not to the one that just ended.
    fn end_open_line(&mut self) {
        let keep = self.text.trim_end_matches(is_line_indent).len();
        if keep == 0 || self.text[..keep].ends_with('\n') {
            return;
        }
        self.text.insert(keep, '\n');
    }

    fn finish(self) -> String {
        self.text.trim().to_string()
    }
}

fn collect_preformatted_lines(
    element: ElementRef<'_>,
    has_block_children: bool,
    lines: &mut PreformattedLines,
) {
    for child in element.children() {
        match child.value() {
            Node::Text(text) => {
                let value: &str = &text.text;
                if has_block_children && value.trim().is_empty() {
                    // Markup whitespace between the line elements: drop it, but keep the
                    // indentation of the next line.
                    let kept: String = value
                        .chars()
                        .filter(|value| is_line_indent(*value))
                        .collect();
                    if !kept.is_empty() {
                        lines.push_text(&kept);
                    }
                    continue;
                }
                lines.push_text(value);
            }
            Node::Element(data) => {
                let tag = data.name();
                if tag == "br" {
                    lines.end_line();
                    continue;
                }
                let block_level = matches!(tag, "div" | "p");
                if block_level {
                    lines.end_open_line();
                }
                if let Some(child_element) = ElementRef::wrap(child) {
                    collect_preformatted_lines(child_element, has_block_children, lines);
                }
                if block_level {
                    lines.end_open_line();
                }
            }
            _ => {}
        }
    }
}

/// One line per `<tr>`, cells joined by ` | `. An empty cell stays an empty field, so column
/// positions survive; a table with no row at all keeps its whole text as one line.
///
/// A direct `<caption>` is its own leading line: the caption is a block, never part of a row,
/// so the reader meets the caption first and then one unit per row.
fn normalized_table_rows(element: ElementRef<'_>) -> Result<Vec<String>, ApplicationError> {
    let rows = selector("tr")?;
    let cells = selector("th, td")?;
    let table_id = element.id();
    let mut lines = Vec::new();
    for caption in element
        .children()
        .filter_map(ElementRef::wrap)
        .filter(|child| child.value().name() == "caption")
    {
        let text = normalized_element_text(caption);
        if !text.is_empty() {
            lines.push(text);
        }
    }
    for row in element.select(&rows) {
        // A nested table's rows belong to that table, not to this one.
        if nearest_element_named(row, "table").map(|table| table.id()) != Some(table_id) {
            continue;
        }
        let row_id = row.id();
        let mut fields = Vec::new();
        for cell in row.select(&cells) {
            if nearest_element_named(cell, "tr").map(|row| row.id()) == Some(row_id) {
                fields.push(normalized_element_text(cell));
            }
        }
        if fields.is_empty() || fields.iter().all(String::is_empty) {
            continue;
        }
        lines.push(fields.join(" | ").trim().to_string());
    }
    if lines.is_empty() {
        let whole = normalized_element_text(element);
        return Ok(if whole.is_empty() {
            Vec::new()
        } else {
            vec![whole]
        });
    }
    Ok(lines)
}

fn nearest_element_named<'a>(element: ElementRef<'a>, name: &str) -> Option<ElementRef<'a>> {
    element
        .ancestors()
        .filter_map(ElementRef::wrap)
        .find(|ancestor| ancestor.value().name() == name)
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn selector(value: &str) -> Result<Selector, ApplicationError> {
    Selector::parse(value).map_err(|error| {
        ApplicationError::ParseFailed(format!("invalid internal HTML selector `{value}`: {error}"))
    })
}
