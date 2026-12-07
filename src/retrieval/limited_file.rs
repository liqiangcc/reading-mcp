use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::application::ports::{
    ApplicationError, LocalSourceAccess, ResolvedLocalSource, RetrievalOptions, RetrievedResource,
    Retriever,
};
use crate::domain::DocumentSource;

use super::file::media_type_for_path;
use super::{FileRetriever, LocalFileSourcePolicy};

pub struct LimitedFileRetriever {
    inner: FileRetriever,
    max_bytes: usize,
    roots: Vec<PathBuf>,
}

impl LimitedFileRetriever {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            inner: FileRetriever,
            max_bytes,
            roots: Vec::new(),
        }
    }

    /// Resolves relative source names under the configured roots, in order.
    pub fn with_roots(max_bytes: usize, roots: Vec<PathBuf>) -> Self {
        Self {
            inner: FileRetriever,
            max_bytes,
            roots,
        }
    }
}

#[async_trait]
impl Retriever for LimitedFileRetriever {
    async fn retrieve(
        &self,
        source: &DocumentSource,
        options: &RetrievalOptions,
    ) -> Result<RetrievedResource, ApplicationError> {
        let canonical =
            crate::application::local_path::resolve_local_source(&source.0, &self.roots).await?;
        check_local_size_limit(&canonical, self.max_bytes).await?;
        let mut resource = self
            .inner
            .retrieve(
                &DocumentSource(canonical.to_string_lossy().into_owned()),
                options,
            )
            .await?;
        // Keep the caller's spelling of the source; only the final source is canonical.
        resource.source = source.clone();
        Ok(resource)
    }
}
/// The size limit `LimitedFileRetriever` applies to a canonical local path,
/// shared with the source-view resolver so a refused file fails the same way
/// whether it is read for parsing or mapped for rendering.
async fn check_local_size_limit(
    canonical: &Path,
    max_bytes: usize,
) -> Result<(), ApplicationError> {
    let metadata = tokio::fs::metadata(canonical).await.map_err(|error| {
        ApplicationError::RetrievalFailed(format!("{}: {error}", canonical.display()))
    })?;
    if metadata.len() > max_bytes as u64 {
        return Err(ApplicationError::ResourceLimitExceeded(format!(
            "local file is {} bytes; limit is {} bytes",
            metadata.len(),
            max_bytes
        )));
    }
    Ok(())
}

/// Resolves a local-file document source to the canonical path a source-view
/// worker reads itself, enforcing exactly what the retrieval chain enforces:
/// `LocalFileSourcePolicy`'s roots and symlink rules, then
/// `LimitedFileRetriever`'s `READING_MCP_MAX_DOCUMENT_BYTES` check — without
/// reading the file. A refused source fails with the same error the matching
/// check reports today.
pub struct LocalFileSourceAccess {
    policy: LocalFileSourcePolicy,
    max_bytes: usize,
}

impl LocalFileSourceAccess {
    pub fn new(policy: LocalFileSourcePolicy, max_bytes: usize) -> Self {
        Self { policy, max_bytes }
    }
}

#[async_trait]
impl LocalSourceAccess for LocalFileSourceAccess {
    async fn resolve(
        &self,
        source: &DocumentSource,
    ) -> Result<ResolvedLocalSource, ApplicationError> {
        let canonical = self.policy.resolve_canonical(source).await?;
        check_local_size_limit(&canonical, self.max_bytes).await?;
        Ok(ResolvedLocalSource {
            path: canonical.clone(),
            final_source: DocumentSource(format!("file://{}", canonical.to_string_lossy())),
            media_type: media_type_for_path(&canonical),
        })
    }
}
