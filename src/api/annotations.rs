//! Reader annotations on passages (#1208, ADR 0067): a reader's comment
//! on one source or one of its paragraphs, stored beside the passage
//! without changing it.

use std::time::Instant;

use axum::extract::State;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use taguru::deadline::Deadline;

use crate::metrics::ErrorKind;
use crate::passages::{AnnotateError, AnnotationView};
use crate::registry::{AnnotationWriteError, AppState};

use super::sources::{invalid_source, passages_unreadable};
use super::{
    AppJson, AppQuery, ContextIdPath, ErrorCode, MAX_ANNOTATION_BYTES, MAX_ANNOTATIONS_SHOWN,
    deadline_exceeded, empty, error, not_found, ok, oversized,
};

#[derive(Debug, Deserialize)]
pub struct AnnotateRequest {
    pub source_id: String,
    pub paragraph: Option<u32>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotationOut {
    pub id: String,
    pub source_id: String,
    pub paragraph: Option<u32>,
    pub body: String,
    pub created_at: u64,
    pub author: Option<String>,
    pub stale: bool,
}

impl From<AnnotationView> for AnnotationOut {
    fn from(view: AnnotationView) -> Self {
        Self {
            id: view.annotation.id,
            source_id: view.source,
            paragraph: view.annotation.paragraph,
            body: view.annotation.body,
            created_at: view.annotation.created_at,
            author: view.annotation.author,
            stale: view.stale,
        }
    }
}

pub(crate) fn shown(views: Vec<AnnotationView>) -> (Vec<AnnotationOut>, usize) {
    let omitted = views.len().saturating_sub(MAX_ANNOTATIONS_SHOWN);
    let annotations = views
        .into_iter()
        .take(MAX_ANNOTATIONS_SHOWN)
        .map(AnnotationOut::from)
        .collect();
    (annotations, omitted)
}

pub async fn annotate(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<AnnotateRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = invalid_source("source_id", &request.source_id, started_at) {
        return refusal;
    }
    if let Some(refusal) = empty("body", &request.body, started_at)
        .or_else(|| oversized("body", &request.body, MAX_ANNOTATION_BYTES, started_at))
    {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    let author = key.as_ref().map(|extension| extension.0.0.to_string());
    let source = request.source_id;
    match tokio::task::block_in_place(|| {
        state.annotate(&id, &source, request.paragraph, request.body, author)
    }) {
        None => not_found(&id, started_at),
        Some(Ok(annotation)) => {
            tracing::info!(
                target: "taguru::audit",
                key = %crate::api::key_name(&key),
                context = %id,
                source = %source,
                annotation = %annotation.id,
                "annotation written",
            );
            state.note_write(&id);
            ok(
                AnnotationOut::from(AnnotationView {
                    source,
                    annotation,
                    stale: false,
                }),
                started_at,
            )
        }
        Some(Err(AnnotationWriteError::QuotaExceeded(message))) => {
            error(ErrorCode::StorageFull, message, started_at)
        }
        Some(Err(AnnotationWriteError::Annotate(AnnotateError::UnknownSource))) => error(
            ErrorCode::NoSource,
            format!("source '{source}' has no passage in context '{id}' to annotate"),
            started_at,
        ),
        Some(Err(AnnotationWriteError::Annotate(AnnotateError::ParagraphOutOfRange {
            paragraphs,
        }))) => error(
            ErrorCode::NoParagraph,
            format!(
                "paragraph {} out of range for source '{source}' in context '{id}' — it stores \
                 {paragraphs} paragraph(s), 0-based",
                request.paragraph.unwrap_or_default()
            ),
            started_at,
        ),
        Some(Err(AnnotationWriteError::Annotate(AnnotateError::Io(io_error)))) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("annotation could not be persisted: {io_error}"),
                started_at,
            )
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ListAnnotationsQuery {
    pub source_id: String,
}

#[derive(Debug, Serialize)]
pub struct AnnotationList {
    pub annotations: Vec<AnnotationOut>,
}

pub async fn list_annotations(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppQuery(query): AppQuery<ListAnnotationsQuery>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = invalid_source("source_id", &query.source_id, started_at) {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    match tokio::task::block_in_place(|| state.annotations(&id, &query.source_id)) {
        None => not_found(&id, started_at),
        Some(Ok(views)) => {
            state.note_read(&id, views.is_empty());
            ok(
                AnnotationList {
                    annotations: views.into_iter().map(AnnotationOut::from).collect(),
                },
                started_at,
            )
        }
        Some(Err(io_error)) => passages_unreadable(&state, io_error, started_at),
    }
}

#[derive(Debug, Deserialize)]
pub struct DeleteAnnotationRequest {
    pub annotation_id: String,
}

#[derive(Debug, Serialize)]
pub struct DeleteAnnotationOutcome {
    pub deleted: bool,
    pub source_id: Option<String>,
}

pub async fn delete_annotation(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<DeleteAnnotationRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = invalid_source("annotation_id", &request.annotation_id, started_at) {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    match tokio::task::block_in_place(|| state.delete_annotation(&id, &request.annotation_id)) {
        None => not_found(&id, started_at),
        Some(Ok(source_id)) => {
            tracing::info!(
                target: "taguru::audit",
                key = %crate::api::key_name(&key),
                context = %id,
                annotation = %request.annotation_id,
                deleted = source_id.is_some(),
                "annotation deleted",
            );
            if source_id.is_some() {
                state.note_write(&id);
            }
            ok(
                DeleteAnnotationOutcome {
                    deleted: source_id.is_some(),
                    source_id,
                },
                started_at,
            )
        }
        Some(Err(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("annotation could not be deleted: {io_error}"),
                started_at,
            )
        }
    }
}
