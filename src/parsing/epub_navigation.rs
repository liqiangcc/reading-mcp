use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use roxmltree::{Document as XmlDocument, Node, ParsingOptions};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::application::ports::ApplicationError;

use super::archive::{ArchiveLimits, read_entry, utf8_entry};
use super::html::decode_html;

pub(crate) const EPUB_NAVIGATION_MAP_VERSION: &str = "epub-navigation-map/v1";
const EPUB_NCX_MEDIA_TYPE: &str = "application/x-dtbncx+xml";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManifestItem {
    pub(crate) id: String,
    pub(crate) href: String,
    pub(crate) media_type: String,
    pub(crate) properties: Vec<String>,
    pub(crate) fallback: Option<String>,
}

impl ManifestItem {
    pub(crate) fn has_property(&self, property: &str) -> bool {
        self.properties.iter().any(|value| value == property)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpineItem {
    pub(crate) idref: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EpubPackageFacts {
    pub(crate) version: Option<String>,
    pub(crate) manifest: Vec<ManifestItem>,
    pub(crate) spine: Vec<SpineItem>,
    pub(crate) spine_toc_id: Option<String>,
}

impl EpubPackageFacts {
    pub(crate) fn manifest_item(&self, id: &str) -> Option<&ManifestItem> {
        self.manifest.iter().find(|item| item.id == id)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EpubNavigationProvenance {
    EpubNav,
    EpubNcx,
}

impl EpubNavigationProvenance {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::EpubNav => "epub_nav",
            Self::EpubNcx => "epub_ncx",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NavigationResolutionStatus {
    ResolvedDocument,
    ResolvedFragment,
    MissingFragment,
    MissingResource,
    UnsupportedResource,
    InvalidPath,
    MalformedResource,
    Unlinked,
}

impl NavigationResolutionStatus {
    pub(crate) const fn is_resolved(self) -> bool {
        matches!(self, Self::ResolvedDocument | Self::ResolvedFragment)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EpubNavigationNode {
    pub(crate) label: String,
    pub(crate) depth: usize,
    pub(crate) href: Option<String>,
    pub(crate) resolved_entry_path: Option<String>,
    pub(crate) fragment: Option<String>,
    pub(crate) source_order: usize,
    pub(crate) provenance: EpubNavigationProvenance,
    pub(crate) resolution_status: NavigationResolutionStatus,
    pub(crate) diagnostic: Option<String>,
    pub(crate) children: Vec<EpubNavigationNode>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EpubNavigationDiagnostic {
    pub(crate) code: String,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EpubNavigationMap {
    pub(crate) schema_version: String,
    pub(crate) package_version: Option<String>,
    pub(crate) provenance: Option<EpubNavigationProvenance>,
    pub(crate) source_manifest_id: Option<String>,
    pub(crate) source_path: Option<String>,
    pub(crate) source_properties: Vec<String>,
    pub(crate) nodes: Vec<EpubNavigationNode>,
    pub(crate) diagnostics: Vec<EpubNavigationDiagnostic>,
}

impl EpubNavigationMap {
    pub(crate) fn node_count(&self) -> usize {
        count_nodes(&self.nodes)
    }

    pub(crate) fn resolved_node_count(&self) -> usize {
        count_resolved_nodes(&self.nodes)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum FragmentIndex {
    Resolved(HashSet<String>),
    Malformed(String),
}

pub(crate) type FragmentCache = HashMap<String, FragmentIndex>;

pub(crate) fn parse_package_facts(package_xml: &XmlDocument<'_>) -> EpubPackageFacts {
    let package = package_xml
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == "package");
    let version = package
        .and_then(|node| node.attribute("version"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let manifest = package_xml
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "item")
        .filter_map(|node| {
            Some(ManifestItem {
                id: node.attribute("id")?.to_string(),
                href: node.attribute("href")?.to_string(),
                media_type: node.attribute("media-type").unwrap_or_default().to_string(),
                properties: node
                    .attribute("properties")
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
                fallback: node.attribute("fallback").map(str::to_string),
            })
        })
        .collect();

    let spine_node = package_xml
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == "spine");
    let spine_toc_id = spine_node
        .and_then(|node| node.attribute("toc"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let spine = spine_node
        .into_iter()
        .flat_map(|node| node.children())
        .filter(|node| node.is_element() && node.tag_name().name() == "itemref")
        .filter_map(|node| {
            node.attribute("idref").map(|idref| SpineItem {
                idref: idref.to_string(),
            })
        })
        .collect();

    EpubPackageFacts {
        version,
        manifest,
        spine,
        spine_toc_id,
    }
}

/// XML parsing options for EPUB navigation resources and their targets.
///
/// A document type declaration is ordinary there — every NCX is supposed to carry
/// `<!DOCTYPE ncx …>` and most XHTML pages carry `<!DOCTYPE html …>` — so it is accepted instead of
/// being rejected as `XML with DTD detected`. The crate keeps its own entity-expansion guard
/// (depth and reference-count limits, so a billion-laughs DTD is still refused), and because no
/// `entity_resolver` is supplied an external entity is discarded and never read from disk or the
/// network; referencing one is a parse error.
///
/// The node limit is the archive's per-entry byte limit: every node in the parsed document needs at
/// least one byte of the decoded entry, so this bounds the node tree by the size of the input the
/// archive limits already allow.
fn navigation_xml_options<'a>(limits: &ArchiveLimits) -> ParsingOptions<'a> {
    ParsingOptions {
        allow_dtd: true,
        nodes_limit: u32::try_from(limits.max_entry_bytes).unwrap_or(u32::MAX),
        entity_resolver: None,
    }
}

pub(crate) fn remember_fragment_index(
    cache: &mut FragmentCache,
    entry_path: &str,
    media_type: &str,
    bytes: &[u8],
    limits: &ArchiveLimits,
) {
    cache.insert(
        entry_path.to_string(),
        fragment_index(media_type, bytes, limits),
    );
}

pub(crate) fn build_navigation_map<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    package_path: &str,
    facts: &EpubPackageFacts,
    fragment_cache: &mut FragmentCache,
    limits: &ArchiveLimits,
    total_read: &mut usize,
) -> Result<EpubNavigationMap, ApplicationError> {
    let mut diagnostics = Vec::new();
    let nav_items = facts
        .manifest
        .iter()
        .filter(|item| item.has_property("nav"))
        .collect::<Vec<_>>();
    if nav_items.len() > 1 {
        diagnostics.push(EpubNavigationDiagnostic {
            code: "multiple_epub_nav_resources".into(),
            message: format!(
                "manifest declares {} resources with the nav property; first valid TOC is used",
                nav_items.len()
            ),
        });
    }

    for item in nav_items {
        match load_navigation_source(archive, package_path, item, limits, total_read) {
            Ok((source_path, source)) => match parse_epub_nav(&source, limits) {
                Ok(raw_nodes) if !raw_nodes.is_empty() => {
                    let mut source_order = 0usize;
                    let nodes = resolve_nodes(
                        raw_nodes,
                        1,
                        EpubNavigationProvenance::EpubNav,
                        &source_path,
                        archive,
                        package_path,
                        facts,
                        fragment_cache,
                        limits,
                        total_read,
                        &mut source_order,
                    )?;
                    return Ok(EpubNavigationMap {
                        schema_version: EPUB_NAVIGATION_MAP_VERSION.into(),
                        package_version: facts.version.clone(),
                        provenance: Some(EpubNavigationProvenance::EpubNav),
                        source_manifest_id: Some(item.id.clone()),
                        source_path: Some(source_path),
                        source_properties: item.properties.clone(),
                        nodes,
                        diagnostics,
                    });
                }
                Ok(_) => diagnostics.push(EpubNavigationDiagnostic {
                    code: "epub_nav_has_no_toc_nodes".into(),
                    message: format!("EPUB navigation resource {:?} has no TOC nodes", item.href),
                }),
                Err(message) => diagnostics.push(EpubNavigationDiagnostic {
                    code: "malformed_epub_nav".into(),
                    message: format!("EPUB navigation resource {:?}: {message}", item.href),
                }),
            },
            Err(LoadNavigationError::ResourceLimit(error)) => return Err(error),
            Err(LoadNavigationError::Degraded(message)) => {
                diagnostics.push(EpubNavigationDiagnostic {
                    code: "unreadable_epub_nav".into(),
                    message,
                });
            }
        }
    }

    if let Some(item) = select_ncx_item(facts, &mut diagnostics) {
        match load_navigation_source(archive, package_path, item, limits, total_read) {
            Ok((source_path, source)) => match parse_ncx(&source, limits) {
                Ok(raw_nodes) if !raw_nodes.is_empty() => {
                    let mut source_order = 0usize;
                    let nodes = resolve_nodes(
                        raw_nodes,
                        1,
                        EpubNavigationProvenance::EpubNcx,
                        &source_path,
                        archive,
                        package_path,
                        facts,
                        fragment_cache,
                        limits,
                        total_read,
                        &mut source_order,
                    )?;
                    return Ok(EpubNavigationMap {
                        schema_version: EPUB_NAVIGATION_MAP_VERSION.into(),
                        package_version: facts.version.clone(),
                        provenance: Some(EpubNavigationProvenance::EpubNcx),
                        source_manifest_id: Some(item.id.clone()),
                        source_path: Some(source_path),
                        source_properties: item.properties.clone(),
                        nodes,
                        diagnostics,
                    });
                }
                Ok(_) => diagnostics.push(EpubNavigationDiagnostic {
                    code: "epub_ncx_has_no_navpoints".into(),
                    message: format!("NCX resource {:?} has no navPoint entries", item.href),
                }),
                Err(message) => diagnostics.push(EpubNavigationDiagnostic {
                    code: "malformed_epub_ncx".into(),
                    message: format!("NCX resource {:?}: {message}", item.href),
                }),
            },
            Err(LoadNavigationError::ResourceLimit(error)) => return Err(error),
            Err(LoadNavigationError::Degraded(message)) => {
                diagnostics.push(EpubNavigationDiagnostic {
                    code: "unreadable_epub_ncx".into(),
                    message,
                });
            }
        }
    }

    diagnostics.push(EpubNavigationDiagnostic {
        code: "navigation_unavailable".into(),
        message: "no usable EPUB 3 TOC navigation or legacy NCX navigation was found; XHTML heading/spine fallback remains available for later reconciliation".into(),
    });
    Ok(EpubNavigationMap {
        schema_version: EPUB_NAVIGATION_MAP_VERSION.into(),
        package_version: facts.version.clone(),
        provenance: None,
        source_manifest_id: None,
        source_path: None,
        source_properties: Vec::new(),
        nodes: Vec::new(),
        diagnostics,
    })
}

enum LoadNavigationError {
    ResourceLimit(ApplicationError),
    Degraded(String),
}

fn load_navigation_source<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    package_path: &str,
    item: &ManifestItem,
    limits: &ArchiveLimits,
    total_read: &mut usize,
) -> Result<(String, String), LoadNavigationError> {
    let source_path = resolve_archive_path(package_path, &item.href).map_err(|message| {
        LoadNavigationError::Degraded(format!(
            "invalid navigation resource path {:?}: {message}",
            item.href
        ))
    })?;
    let bytes =
        read_entry(archive, &source_path, limits, total_read).map_err(|error| match error {
            ApplicationError::ResourceLimitExceeded(_) => LoadNavigationError::ResourceLimit(error),
            other => LoadNavigationError::Degraded(other.to_string()),
        })?;
    let source = utf8_entry(bytes, &source_path)
        .map_err(|error| LoadNavigationError::Degraded(error.to_string()))?;
    Ok((source_path, source))
}

fn select_ncx_item<'a>(
    facts: &'a EpubPackageFacts,
    diagnostics: &mut Vec<EpubNavigationDiagnostic>,
) -> Option<&'a ManifestItem> {
    if let Some(toc_id) = facts.spine_toc_id.as_deref() {
        if let Some(item) = facts.manifest_item(toc_id) {
            return Some(item);
        }
        diagnostics.push(EpubNavigationDiagnostic {
            code: "missing_spine_ncx_reference".into(),
            message: format!("spine toc reference {toc_id:?} does not resolve to a manifest item"),
        });
    }

    let candidates = facts
        .manifest
        .iter()
        .filter(|item| item.media_type == EPUB_NCX_MEDIA_TYPE)
        .collect::<Vec<_>>();
    if candidates.len() > 1 {
        diagnostics.push(EpubNavigationDiagnostic {
            code: "multiple_epub_ncx_resources".into(),
            message: format!(
                "manifest contains {} NCX resources without an unambiguous spine toc reference; first manifest-order NCX is used",
                candidates.len()
            ),
        });
    }
    candidates.into_iter().next()
}

#[derive(Clone, Debug)]
struct RawNavigationNode {
    label: String,
    href: Option<String>,
    children: Vec<RawNavigationNode>,
}

fn parse_epub_nav(source: &str, limits: &ArchiveLimits) -> Result<Vec<RawNavigationNode>, String> {
    let xml = XmlDocument::parse_with_options(source, navigation_xml_options(limits))
        .map_err(|error| error.to_string())?;
    let toc = xml
        .descendants()
        .find(|node| {
            node.is_element()
                && node.tag_name().name() == "nav"
                && node.attributes().any(|attribute| {
                    attribute.name() == "type"
                        && attribute
                            .value()
                            .split_whitespace()
                            .any(|value| value == "toc")
                })
        })
        .ok_or_else(|| "navigation document has no nav element with epub:type=toc".to_string())?;
    let ol = toc
        .children()
        .find(|node| node.is_element() && node.tag_name().name() == "ol")
        .ok_or_else(|| "TOC nav has no ordered list".to_string())?;
    Ok(parse_epub_nav_list(ol))
}

fn parse_epub_nav_list(ol: Node<'_, '_>) -> Vec<RawNavigationNode> {
    ol.children()
        .filter(|node| node.is_element() && node.tag_name().name() == "li")
        .map(|li| {
            let target = li
                .children()
                .find(|node| node.is_element() && matches!(node.tag_name().name(), "a" | "span"));
            let label = target.map(normalized_node_text).unwrap_or_default();
            let href = target
                .filter(|node| node.tag_name().name() == "a")
                .and_then(|node| node.attribute("href"))
                .map(str::to_string);
            let children = li
                .children()
                .find(|node| node.is_element() && node.tag_name().name() == "ol")
                .map(parse_epub_nav_list)
                .unwrap_or_default();
            RawNavigationNode {
                label,
                href,
                children,
            }
        })
        .collect()
}

fn parse_ncx(source: &str, limits: &ArchiveLimits) -> Result<Vec<RawNavigationNode>, String> {
    let xml = XmlDocument::parse_with_options(source, navigation_xml_options(limits))
        .map_err(|error| error.to_string())?;
    let nav_map = xml
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == "navMap")
        .ok_or_else(|| "NCX has no navMap".to_string())?;
    Ok(parse_ncx_children(nav_map))
}

fn parse_ncx_children(parent: Node<'_, '_>) -> Vec<RawNavigationNode> {
    parent
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "navPoint")
        .map(|point| {
            let label = point
                .children()
                .find(|node| node.is_element() && node.tag_name().name() == "navLabel")
                .and_then(|label| {
                    label
                        .descendants()
                        .find(|node| node.is_element() && node.tag_name().name() == "text")
                })
                .map(normalized_node_text)
                .unwrap_or_default();
            let href = point
                .children()
                .find(|node| node.is_element() && node.tag_name().name() == "content")
                .and_then(|node| node.attribute("src"))
                .map(str::to_string);
            RawNavigationNode {
                label,
                href,
                children: parse_ncx_children(point),
            }
        })
        .collect()
}

fn normalized_node_text(node: Node<'_, '_>) -> String {
    // An image-only navigation entry has no text nodes at all, so its label would be empty and
    // the section would fall back to a path-shaped title. The `alt` text is the label the author
    // wrote for exactly that case, so it is read in document order beside the text nodes.
    node.descendants()
        .filter_map(|descendant| {
            if descendant.is_text() {
                descendant.text().map(str::to_string)
            } else if descendant.is_element()
                && descendant.tag_name().name().eq_ignore_ascii_case("img")
            {
                descendant.attribute("alt").map(str::to_string)
            } else {
                None
            }
        })
        .flat_map(|value| {
            value
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[allow(clippy::too_many_arguments)]
fn resolve_nodes<R: Read + Seek>(
    raw_nodes: Vec<RawNavigationNode>,
    depth: usize,
    provenance: EpubNavigationProvenance,
    source_path: &str,
    archive: &mut ZipArchive<R>,
    package_path: &str,
    facts: &EpubPackageFacts,
    fragment_cache: &mut FragmentCache,
    limits: &ArchiveLimits,
    total_read: &mut usize,
    source_order: &mut usize,
) -> Result<Vec<EpubNavigationNode>, ApplicationError> {
    let mut output = Vec::with_capacity(raw_nodes.len());
    for raw in raw_nodes {
        let current_order = *source_order;
        *source_order += 1;
        let resolution = resolve_target(
            raw.href.as_deref(),
            source_path,
            archive,
            package_path,
            facts,
            fragment_cache,
            limits,
            total_read,
        )?;
        let children = resolve_nodes(
            raw.children,
            depth + 1,
            provenance,
            source_path,
            archive,
            package_path,
            facts,
            fragment_cache,
            limits,
            total_read,
            source_order,
        )?;
        output.push(EpubNavigationNode {
            label: raw.label,
            depth,
            href: raw.href,
            resolved_entry_path: resolution.entry_path,
            fragment: resolution.fragment,
            source_order: current_order,
            provenance,
            resolution_status: resolution.status,
            diagnostic: resolution.diagnostic,
            children,
        });
    }
    Ok(output)
}

struct TargetResolution {
    entry_path: Option<String>,
    fragment: Option<String>,
    status: NavigationResolutionStatus,
    diagnostic: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn resolve_target<R: Read + Seek>(
    href: Option<&str>,
    source_path: &str,
    archive: &mut ZipArchive<R>,
    package_path: &str,
    facts: &EpubPackageFacts,
    fragment_cache: &mut FragmentCache,
    limits: &ArchiveLimits,
    total_read: &mut usize,
) -> Result<TargetResolution, ApplicationError> {
    let Some(href) = href.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(TargetResolution {
            entry_path: None,
            fragment: None,
            status: NavigationResolutionStatus::Unlinked,
            diagnostic: Some("navigation node has no href".into()),
        });
    };
    if is_external_href(href) {
        return Ok(TargetResolution {
            entry_path: None,
            fragment: None,
            status: NavigationResolutionStatus::UnsupportedResource,
            diagnostic: Some(format!(
                "external navigation target {href:?} is outside the EPUB archive"
            )),
        });
    }

    let (path_part, raw_fragment) = split_navigation_href(href);
    let entry_path = match if path_part.is_empty() {
        Ok(source_path.to_string())
    } else {
        resolve_archive_path(source_path, path_part)
    } {
        Ok(path) => path,
        Err(message) => {
            return Ok(TargetResolution {
                entry_path: None,
                fragment: raw_fragment.map(str::to_string),
                status: NavigationResolutionStatus::InvalidPath,
                diagnostic: Some(message),
            });
        }
    };
    let fragment = match raw_fragment {
        Some(value) if !value.is_empty() => match percent_decode(value) {
            Ok(value) => Some(value),
            Err(message) => {
                return Ok(TargetResolution {
                    entry_path: Some(entry_path),
                    fragment: Some(value.to_string()),
                    status: NavigationResolutionStatus::InvalidPath,
                    diagnostic: Some(format!("invalid fragment encoding: {message}")),
                });
            }
        },
        _ => None,
    };

    let manifest_item = facts.manifest.iter().find(|item| {
        resolve_archive_path(package_path, &item.href)
            .is_ok_and(|candidate| candidate == entry_path)
    });
    let Some(manifest_item) = manifest_item else {
        return Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment,
            status: NavigationResolutionStatus::MissingResource,
            diagnostic: Some("navigation target does not resolve to a manifest resource".into()),
        });
    };
    if archive.index_for_name(&entry_path).is_none() {
        return Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment,
            status: NavigationResolutionStatus::MissingResource,
            diagnostic: Some(
                "navigation target manifest resource is absent from the archive".into(),
            ),
        });
    }
    if !is_supported_content_media_type(&manifest_item.media_type) {
        return Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment,
            status: NavigationResolutionStatus::UnsupportedResource,
            diagnostic: Some(format!(
                "navigation target media type {:?} is not in the reflowable text profile",
                manifest_item.media_type
            )),
        });
    }
    let Some(fragment) = fragment else {
        return Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment: None,
            status: NavigationResolutionStatus::ResolvedDocument,
            diagnostic: None,
        });
    };

    if !fragment_cache.contains_key(&entry_path) {
        let bytes = match read_entry(archive, &entry_path, limits, total_read) {
            Ok(bytes) => bytes,
            Err(error @ ApplicationError::ResourceLimitExceeded(_)) => return Err(error),
            Err(error) => {
                return Ok(TargetResolution {
                    entry_path: Some(entry_path),
                    fragment: Some(fragment),
                    status: NavigationResolutionStatus::MissingResource,
                    diagnostic: Some(error.to_string()),
                });
            }
        };
        fragment_cache.insert(
            entry_path.clone(),
            fragment_index(&manifest_item.media_type, &bytes, limits),
        );
    }

    match fragment_cache.get(&entry_path) {
        Some(FragmentIndex::Resolved(ids)) if ids.contains(&fragment) => Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment: Some(fragment),
            status: NavigationResolutionStatus::ResolvedFragment,
            diagnostic: None,
        }),
        Some(FragmentIndex::Resolved(_)) => Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment: Some(fragment.clone()),
            status: NavigationResolutionStatus::MissingFragment,
            diagnostic: Some(format!(
                "fragment {fragment:?} was not found in the target document"
            )),
        }),
        Some(FragmentIndex::Malformed(message)) => Ok(TargetResolution {
            entry_path: Some(entry_path),
            fragment: Some(fragment),
            status: NavigationResolutionStatus::MalformedResource,
            diagnostic: Some(message.clone()),
        }),
        None => unreachable!("fragment cache entry must exist after insertion"),
    }
}

fn fragment_index(media_type: &str, bytes: &[u8], limits: &ArchiveLimits) -> FragmentIndex {
    let source = match decode_html(bytes, media_type) {
        Ok((source, _)) => source,
        Err(error) => {
            return FragmentIndex::Malformed(format!(
                "target content could not be decoded: {error}"
            ));
        }
    };
    if matches!(
        media_type,
        "application/xhtml+xml" | "application/xml" | "text/xml"
    ) {
        return match XmlDocument::parse_with_options(&source, navigation_xml_options(limits)) {
            Ok(document) => FragmentIndex::Resolved(
                document
                    .descendants()
                    .filter(|node| node.is_element())
                    .flat_map(|node| {
                        node.attributes()
                            .filter(|attribute| matches!(attribute.name(), "id" | "name"))
                            .map(|attribute| attribute.value().to_string())
                            .collect::<Vec<_>>()
                    })
                    .collect(),
            ),
            // XHTML 1.1 pages use named entities such as `&nbsp;` that only the external DTD
            // subset declares; that subset is never fetched, so a strict parse reports an unknown
            // entity. The same bytes are already read by the lenient HTML5 tokenizer when the
            // section text is parsed, so the fragment index falls back to it instead of losing
            // every anchor on the page. A page whose anchors cannot be read either way stays
            // malformed.
            Err(error) => {
                let ids = html_fragment_ids(&source);
                if ids.is_empty() {
                    FragmentIndex::Malformed(format!("target XHTML/XML is malformed: {error}"))
                } else {
                    FragmentIndex::Resolved(ids)
                }
            }
        };
    }
    if media_type == "text/html" {
        return match html_fragment_ids_checked(&source) {
            Ok(ids) => FragmentIndex::Resolved(ids),
            Err(message) => FragmentIndex::Malformed(message),
        };
    }
    FragmentIndex::Malformed(format!(
        "unsupported fragment-index media type {media_type:?}"
    ))
}

/// Anchor ids of an HTML document, or of XHTML that a strict XML parse rejected.
fn html_fragment_ids(source: &str) -> HashSet<String> {
    html_fragment_ids_checked(source).unwrap_or_default()
}

fn html_fragment_ids_checked(source: &str) -> Result<HashSet<String>, String> {
    let document = Html::parse_document(source);
    let selector = Selector::parse("[id], a[name]")
        .map_err(|error| format!("failed building HTML fragment selector: {error}"))?;
    Ok(document
        .select(&selector)
        .flat_map(|element| {
            [element.value().attr("id"), element.value().attr("name")]
                .into_iter()
                .flatten()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect())
}

pub(crate) fn is_supported_content_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "application/xhtml+xml" | "text/html" | "application/xml" | "text/xml"
    )
}

pub(crate) fn resolve_archive_path(base_document_path: &str, href: &str) -> Result<String, String> {
    let href_path = href
        .split('#')
        .next()
        .unwrap_or(href)
        .split('?')
        .next()
        .unwrap_or(href);
    if href_path.starts_with('/') || href_path.contains('\\') {
        return Err(format!("archive href {href:?} is not a safe relative path"));
    }
    let base = base_document_path
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or_default();
    let combined = if href_path.is_empty() {
        base_document_path.to_string()
    } else if base.is_empty() {
        href_path.to_string()
    } else {
        format!("{base}/{href_path}")
    };
    let mut segments = Vec::new();
    for raw_segment in combined.split('/') {
        let segment = percent_decode(raw_segment)?;
        if segment.contains('/') || segment.contains('\\') {
            return Err("percent-decoded EPUB path segment contains a path separator".into());
        }
        match segment.as_str() {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err("EPUB path escapes archive root".into());
                }
            }
            _ => segments.push(segment),
        }
    }
    if segments.is_empty() {
        return Err("EPUB path resolves to an empty archive path".into());
    }
    Ok(segments.join("/"))
}

fn split_navigation_href(href: &str) -> (&str, Option<&str>) {
    let (before_fragment, fragment) = href
        .split_once('#')
        .map_or((href, None), |(path, fragment)| (path, Some(fragment)));
    let path = before_fragment
        .split_once('?')
        .map_or(before_fragment, |(path, _)| path);
    (path, fragment)
}

fn is_external_href(href: &str) -> bool {
    let before_fragment = href.split('#').next().unwrap_or(href);
    let scheme_end = before_fragment.find(':');
    let slash = before_fragment.find('/');
    scheme_end.is_some_and(|index| slash.is_none_or(|slash| index < slash))
}

fn percent_decode(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(format!("incomplete percent escape in {value:?}"));
            }
            let high = hex_value(bytes[index + 1])
                .ok_or_else(|| format!("invalid percent escape in {value:?}"))?;
            let low = hex_value(bytes[index + 2])
                .ok_or_else(|| format!("invalid percent escape in {value:?}"))?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded)
        .map_err(|error| format!("percent-decoded value is not UTF-8: {error}"))
}

const fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn count_nodes(nodes: &[EpubNavigationNode]) -> usize {
    nodes
        .iter()
        .map(|node| 1 + count_nodes(&node.children))
        .sum()
}

fn count_resolved_nodes(nodes: &[EpubNavigationNode]) -> usize {
    nodes
        .iter()
        .map(|node| {
            usize::from(node.resolution_status.is_resolved()) + count_resolved_nodes(&node.children)
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::{
        FragmentIndex, fragment_index, parse_epub_nav, parse_ncx, percent_decode,
        resolve_archive_path,
    };
    use crate::parsing::archive::ArchiveLimits;

    const NCX_WITH_DOCTYPE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE ncx PUBLIC "-//NISO//DTD ncx 2005-1//EN" "http://www.daisy.org/z3986/2005/ncx-2005-1.dtd">
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <head><meta name="dtb:uid" content="urn:uuid:alpha"/></head>
  <docTitle><text>Alpha manual</text></docTitle>
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>Alpha one</text></navLabel>
      <content src="text/alpha01.xhtml"/>
    </navPoint>
    <navPoint id="np2" playOrder="2">
      <navLabel><text>Alpha two</text></navLabel>
      <content src="text/alpha02.xhtml#beta"/>
      <navPoint id="np2-1" playOrder="3">
        <navLabel><text>Beta one</text></navLabel>
        <content src="text/alpha02.xhtml#beta-1"/>
      </navPoint>
    </navPoint>
  </navMap>
</ncx>
"#;

    const NAV_WITH_DOCTYPE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <head><title>Alpha contents</title></head>
  <body>
    <nav epub:type="toc" id="toc">
      <h1>Contents</h1>
      <ol>
        <li><a href="text/alpha01.xhtml">Alpha one</a></li>
        <li><a href="text/alpha02.xhtml#beta">Alpha two</a>
          <ol><li><a href="text/alpha02.xhtml#beta-1">Beta one</a></li></ol>
        </li>
      </ol>
    </nav>
  </body>
</html>
"#;

    const XHTML_WITH_DOCTYPE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.1//EN" "http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd">
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>Alpha two</title></head>
  <body>
    <h1 id="beta">Alpha two</h1>
    <h2 id="beta-1">Beta one</h2>
  </body>
</html>
"#;

    #[test]
    fn ncx_with_a_document_type_declaration_yields_its_nav_points() {
        let nodes = parse_ncx(NCX_WITH_DOCTYPE, &ArchiveLimits::default())
            .expect("an NCX with the standard DOCTYPE must parse");
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].label, "Alpha one");
        assert_eq!(nodes[0].href.as_deref(), Some("text/alpha01.xhtml"));
        assert_eq!(nodes[1].label, "Alpha two");
        assert_eq!(nodes[1].href.as_deref(), Some("text/alpha02.xhtml#beta"));
        assert_eq!(nodes[1].children.len(), 1);
        assert_eq!(nodes[1].children[0].label, "Beta one");
    }

    #[test]
    fn epub_nav_with_a_document_type_declaration_yields_its_toc() {
        let nodes = parse_epub_nav(NAV_WITH_DOCTYPE, &ArchiveLimits::default())
            .expect("a nav document with <!DOCTYPE html> must parse");
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].label, "Alpha one");
        assert_eq!(nodes[1].label, "Alpha two");
        assert_eq!(nodes[1].children.len(), 1);
        assert_eq!(
            nodes[1].children[0].href.as_deref(),
            Some("text/alpha02.xhtml#beta-1")
        );
    }

    #[test]
    fn fragment_index_reads_ids_from_xhtml_that_carries_a_document_type_declaration() {
        match fragment_index(
            "application/xhtml+xml",
            XHTML_WITH_DOCTYPE.as_bytes(),
            &ArchiveLimits::default(),
        ) {
            FragmentIndex::Resolved(ids) => {
                assert!(ids.contains("beta"), "fragment ids were {ids:?}");
                assert!(ids.contains("beta-1"), "fragment ids were {ids:?}");
            }
            FragmentIndex::Malformed(message) => {
                panic!("a DTD-carrying XHTML target must not be malformed: {message}")
            }
        }
    }

    #[test]
    fn xhtml_whose_named_entities_come_from_the_external_dtd_still_yields_its_fragment_index() {
        // XHTML 1.0/1.1 pages use `&nbsp;` and friends, which only the external DTD subset
        // declares. That subset is never fetched, so the strict parse cannot see the entity; the
        // index still has to find the anchors in the same bytes the content parser accepts.
        let xhtml = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd">
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>Alpha three</title></head>
  <body>
    <h1 id="gamma">Alpha&nbsp;three</h1>
    <p><a name="gamma-note"></a>Note.</p>
  </body>
</html>
"#;
        match fragment_index(
            "application/xhtml+xml",
            xhtml.as_bytes(),
            &ArchiveLimits::default(),
        ) {
            FragmentIndex::Resolved(ids) => {
                assert!(ids.contains("gamma"), "fragment ids were {ids:?}");
                assert!(ids.contains("gamma-note"), "fragment ids were {ids:?}");
            }
            FragmentIndex::Malformed(message) => {
                panic!("a page with a named entity must not be malformed: {message}")
            }
        }
    }

    #[test]
    fn an_xhtml_target_without_any_readable_anchor_stays_malformed() {
        let garbage = b"\x00\x01 not markup at all \xff";
        match fragment_index("application/xhtml+xml", garbage, &ArchiveLimits::default()) {
            FragmentIndex::Resolved(ids) => panic!("no anchors were expected, got {ids:?}"),
            FragmentIndex::Malformed(message) => {
                assert!(
                    message.contains("malformed"),
                    "unexpected message: {message}"
                )
            }
        }
    }

    #[test]
    fn an_external_entity_in_a_dtd_is_never_resolved() {
        // The entity is declared in the internal subset and referenced in the label. With no
        // entity resolver the reference is discarded, so the document must fail to parse instead
        // of pulling content from the URI.
        let ncx = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE ncx [
  <!ENTITY alpha SYSTEM "https://example.invalid/alpha.txt">
]>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>Alpha &alpha;</text></navLabel>
      <content src="text/alpha01.xhtml"/>
    </navPoint>
  </navMap>
</ncx>
"#;
        let error = parse_ncx(ncx, &ArchiveLimits::default())
            .expect_err("an unresolved external entity must not be expanded");
        assert!(
            error.contains("unknown entity reference"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_billion_laughs_dtd_is_still_refused() {
        let ncx = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE ncx [
  <!ENTITY lol "lol">
  <!ENTITY lol1 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">
  <!ENTITY lol2 "&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;">
  <!ENTITY lol3 "&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;">
  <!ENTITY lol4 "&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;">
  <!ENTITY lol5 "&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;">
  <!ENTITY lol6 "&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;">
  <!ENTITY lol7 "&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;">
  <!ENTITY lol8 "&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;">
  <!ENTITY lol9 "&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;">
]>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>&lol9;</text></navLabel>
      <content src="text/alpha01.xhtml"/>
    </navPoint>
  </navMap>
</ncx>
"#;
        let error = parse_ncx(ncx, &ArchiveLimits::default())
            .expect_err("a billion-laughs DTD must be refused");
        assert!(
            error.contains("entity reference loop"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn the_node_limit_comes_from_the_archive_limits() {
        let limits = ArchiveLimits {
            max_entries: 10,
            max_entry_bytes: 4,
            max_total_bytes: 64,
        };
        let error = parse_ncx(NCX_WITH_DOCTYPE, &limits)
            .expect_err("a four-node limit must refuse this nav map");
        assert!(error.contains("nodes limit"), "unexpected error: {error}");
    }

    #[test]
    fn an_image_only_nav_entry_uses_its_alt_text_as_the_label() {
        let nav = r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="toc">
      <ol>
        <li><a href="text/cover.xhtml"><img src="images/cover.png" alt="Cover  Plate"/></a></li>
        <li><a href="text/alpha01.xhtml"><img src="images/missing.png"/></a></li>
      </ol>
    </nav>
  </body>
</html>
"#;
        let nodes = parse_epub_nav(nav, &ArchiveLimits::default()).expect("nav must parse");
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].label, "Cover Plate");
        // Negative case: an image without `alt` contributes nothing and the label stays empty.
        assert_eq!(nodes[1].label, "");
    }

    #[test]
    fn an_image_alt_in_an_ncx_label_joins_the_text_nodes() {
        let ncx = r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>Alpha <img src="images/dot.png" alt="illustrated"/> one</text></navLabel>
      <content src="text/alpha01.xhtml"/>
    </navPoint>
  </navMap>
</ncx>
"#;
        let nodes = parse_ncx(ncx, &ArchiveLimits::default()).expect("NCX must parse");
        assert_eq!(nodes[0].label, "Alpha illustrated one");
    }

    #[test]
    fn archive_paths_resolve_relative_and_percent_encoded_segments() {
        assert_eq!(
            resolve_archive_path("OPS/nav/nav.xhtml", "../text/chapter%201.xhtml#start").unwrap(),
            "OPS/text/chapter 1.xhtml"
        );
        assert_eq!(percent_decode("sec%20one").unwrap(), "sec one");
    }

    #[test]
    fn archive_paths_reject_root_escape_even_when_percent_encoded() {
        assert!(resolve_archive_path("package.opf", "%2e%2e/outside.xhtml").is_err());
        assert!(resolve_archive_path("OPS/package.opf", "/absolute.xhtml").is_err());
        assert!(resolve_archive_path("OPS/package.opf", "text\\chapter.xhtml").is_err());
    }
}
