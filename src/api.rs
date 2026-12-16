//! The read API: the chats, their messages and files, and search. It only
//! answers to the bearer token.

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use matrix_sdk::{
    media::{MediaFormat, MediaRequestParameters},
    ruma::events::room::MediaSource,
};
use serde::Deserialize;

use crate::{
    Error, Shared,
    archive::{Chat, Page},
};

pub fn routes(app: Shared) -> axum::Router<Shared> {
    Router::new()
        .route("/chats", get(chats))
        .route("/chats/{id}/messages", get(messages))
        .route("/search", get(search))
        .route("/files/{id}", get(file))
        .layer(middleware::from_fn_with_state(app, authorize))
}

async fn authorize(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    // In constant time.
    let equal = token.len() == app.token.len()
        && token
            .bytes()
            .zip(app.token.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0;
    if equal {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// The chats, the one with the latest message first.
async fn chats(State(app): State<Shared>) -> Result<Json<Vec<Chat>>, Error> {
    Ok(Json(app.archive.chats()?))
}

#[derive(Deserialize)]
struct Paging {
    limit: Option<u16>,
    /// Where the previous page ended.
    from: Option<i64>,
}

/// A chat's messages, a page at a time from the latest back, the oldest first.
async fn messages(
    State(app): State<Shared>,
    Path(id): Path<String>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page>, Error> {
    let limit = paging.limit.unwrap_or(50);
    app.archive
        .messages(&id, limit, paging.from)?
        .map(Json)
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no chat {id}")))
}

#[derive(Deserialize)]
struct Search {
    q: String,
    limit: Option<u16>,
    /// Where the previous page ended.
    from: Option<i64>,
}

/// The messages with all of these words, the latest first.
async fn search(
    State(app): State<Shared>,
    Query(search): Query<Search>,
) -> Result<Json<Page>, Error> {
    let limit = search.limit.unwrap_or(20);
    Ok(Json(app.archive.search(&search.q, limit, search.from)?))
}

#[derive(Deserialize)]
struct File {
    #[serde(flatten)]
    source: MediaSource,
    info: Option<FileInfo>,
}

#[derive(Deserialize)]
struct FileInfo {
    mimetype: Option<String>,
}

/// A message's file, as of its latest edit, decrypted.
async fn file(State(app): State<Shared>, Path(id): Path<String>) -> Result<Response, Error> {
    let no_file = || Error(StatusCode::NOT_FOUND, format!("no file in {id}"));
    let content = app.archive.content(&id)?.ok_or_else(no_file)?;
    let file: File = serde_json::from_str(&content).map_err(|_| no_file())?;
    let request = MediaRequestParameters {
        source: file.source,
        format: MediaFormat::File,
    };
    let bytes = app
        .client
        .media()
        .get_media_content(&request, false)
        .await?;
    let mimetype = file
        .info
        .and_then(|info| info.mimetype)
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    Ok(([(header::CONTENT_TYPE, mimetype)], bytes).into_response())
}
