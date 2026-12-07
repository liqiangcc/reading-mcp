use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::application::ports::ApplicationError;

pub(crate) fn path_from_input(value: &str) -> Result<PathBuf, ApplicationError> {
    let value = value.trim();
    let path = value.strip_prefix("file://").unwrap_or(value);
    if path.is_empty() {
        return Err(ApplicationError::InvalidRequest(
            "local path must not be empty".into(),
        ));
    }
    let path = PathBuf::from(path);
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(ApplicationError::InvalidRequest(
            "local path must not contain '..' traversal components".into(),
        ));
    }
    Ok(path)
}

/// A missing or unreadable local source is the caller's mistake, not a transient
/// fetch failure: report it as a non-retryable invalid request.
pub(crate) fn local_io_error(path: &Path, error: &std::io::Error) -> ApplicationError {
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied => {
            ApplicationError::InvalidRequest(format!(
                "local file is not readable: {}: {error}",
                path.display()
            ))
        }
        _ => ApplicationError::RetrievalFailed(format!("{}: {error}", path.display())),
    }
}

/// Resolves a client-supplied local source. An absolute path is canonicalized
/// as-is. A relative path keeps its historical meaning when it names an existing
/// path from the process working directory; otherwise it is resolved under the
/// configured roots in order, so a bare name returned by directory navigation
/// can be passed straight to `open`. The caller still enforces root containment
/// after canonicalization.
pub(crate) async fn resolve_local_source(
    value: &str,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, ApplicationError> {
    // Same parsing as `retrieval::file::source_to_path`: only `file://` is
    // accepted as a scheme. Traversal is contained by canonicalization plus
    // the caller's root check, so `..` is not rejected here.
    let value = value.trim();
    let path = value.strip_prefix("file://").unwrap_or(value);
    if path.is_empty() {
        return Err(ApplicationError::InvalidRequest(
            "local path must not be empty".into(),
        ));
    }
    let path = PathBuf::from(path);
    if path.is_absolute() {
        return tokio::fs::canonicalize(&path)
            .await
            .map_err(|error| local_io_error(&path, &error));
    }

    // Preserve the pre-existing relative-path meaning first; the containment
    // check still rejects anything outside the roots.
    let direct_error = match tokio::fs::canonicalize(&path).await {
        Ok(canonical) => return Ok(canonical),
        Err(error) => error,
    };

    let mut last_error = None;
    for root in allowed_roots {
        let candidate = root.join(&path);
        match tokio::fs::canonicalize(&candidate).await {
            Ok(canonical) => return Ok(canonical),
            Err(error) => last_error = Some((candidate, error)),
        }
    }

    match last_error {
        Some((candidate, error)) => Err(local_io_error(&candidate, &error)),
        None => Err(local_io_error(&path, &direct_error)),
    }
}

pub(crate) fn is_contained_by(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.strip_prefix(root).is_ok()
}

pub(crate) fn is_within_any_root(roots: &[String], candidate: &Path) -> bool {
    roots
        .iter()
        .any(|root| is_contained_by(Path::new(root), candidate))
}

pub(crate) async fn canonical_roots(configured_roots: &[PathBuf]) -> Vec<String> {
    let mut roots = Vec::new();
    for root in configured_roots {
        if let Ok(canonical) = tokio::fs::canonicalize(root).await {
            roots.push(canonical);
        }
    }
    roots.sort();
    roots.dedup();
    roots
        .into_iter()
        .map(|root| root.to_string_lossy().into_owned())
        .collect()
}

pub(crate) async fn canonicalize_authorized_directory(
    value: &str,
    allowed_roots: &[String],
    action: &str,
) -> Result<PathBuf, ApplicationError> {
    let path = path_from_input(value)?;
    let canonical = tokio::fs::canonicalize(&path).await.map_err(|error| {
        ApplicationError::RetrievalFailed(format!("{}: {error}", path.display()))
    })?;
    if !is_within_any_root(allowed_roots, &canonical) {
        return Err(ApplicationError::BlockedSource(format!(
            "{action} path is outside configured roots: {}",
            canonical.display()
        )));
    }
    let metadata = tokio::fs::metadata(&canonical).await.map_err(|error| {
        ApplicationError::RetrievalFailed(format!("{}: {error}", canonical.display()))
    })?;
    if !metadata.is_dir() {
        return Err(ApplicationError::InvalidRequest(format!(
            "{action} path is not a directory: {}",
            canonical.display()
        )));
    }
    Ok(canonical)
}
