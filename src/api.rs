//! The read API: the chats, their messages and files, search, and the people
//! who write. It only answers to the bearer token.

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
    ruma::{OwnedMxcUri, OwnedUserId, UserId, events::room::MediaSource, profile::UserProfile},
};
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};

use crate::{
    App, Error, Shared,
    archive::{Chat, Page},
    sync,
};

pub fn routes(app: Shared) -> axum::Router<Shared> {
    Router::new()
        .route("/chats", get(chats))
        .route("/chats/{id}/messages", get(messages))
        .route("/search", get(search))
        .route("/files/{id}", get(file))
        .route("/people/{id}", get(person))
        .route("/people/{id}/avatar", get(avatar))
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

/// A message's file, as of its latest edit, decrypted, from the inbox's own
/// files or else the homeserver.
async fn file(State(app): State<Shared>, Path(id): Path<String>) -> Result<Response, Error> {
    let no_file = || Error(StatusCode::NOT_FOUND, format!("no file in {id}"));
    let content = app.archive.content(&id)?.ok_or_else(no_file)?;
    let file: File = serde_json::from_str(&content).map_err(|_| no_file())?;
    let own = match &file.source {
        MediaSource::Plain(url) => app.files.read(url.as_str()).await?,
        MediaSource::Encrypted(_) => None,
    };
    let bytes = match own {
        Some(bytes) => bytes,
        None => {
            let request = MediaRequestParameters {
                source: file.source,
                format: MediaFormat::File,
            };
            app.client
                .media()
                .get_media_content(&request, false)
                .await?
        }
    };
    let mimetype = file
        .info
        .and_then(|info| info.mimetype)
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    Ok(([(header::CONTENT_TYPE, mimetype)], bytes).into_response())
}

/// What someone shows of themselves on their network now, as far as their
/// bridge sees it.
#[derive(Deserialize, Serialize)]
struct Person {
    /// The bridge that they come through.
    #[serde(skip_deserializing)]
    network: Option<String>,
    #[serde(rename(deserialize = "displayname"))]
    name: Option<String>,
    /// Whether /people/{id}/avatar has their picture.
    #[serde(
        rename(deserialize = "avatar_url"),
        deserialize_with = "present",
        default
    )]
    avatar: bool,
    /// Their phone number as tel:+…, their username and the like, as far as
    /// their network shows them.
    #[serde(rename(deserialize = "com.beeper.bridge.identifiers"), default)]
    identifiers: Vec<String>,
    /// What they say about themselves.
    #[serde(rename(deserialize = "us.zebre.about"))]
    about: Option<String>,
    #[serde(rename(deserialize = "us.zebre.about_emoji"))]
    about_emoji: Option<String>,
}

fn present<'de, D: Deserializer<'de>>(value: D) -> Result<bool, D::Error> {
    Ok(Option::<IgnoredAny>::deserialize(value)?.is_some())
}

/// Someone who writes in the chats, by their sender_id.
async fn person(State(app): State<Shared>, Path(id): Path<String>) -> Result<Json<Person>, Error> {
    let (id, profile) = profile(&app, &id).await?;
    let mut person: Person = serde_json::from_value(serde_json::to_value(profile)?)?;
    person.network = sync::network(&app, &id).map(str::to_owned);
    Ok(Json(person))
}

/// Their picture.
async fn avatar(State(app): State<Shared>, Path(id): Path<String>) -> Result<Response, Error> {
    let (id, profile) = profile(&app, &id).await?;
    let uri = profile
        .get("avatar_url")
        .and_then(|uri| uri.as_str())
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no picture of {id}")))?;
    let request = MediaRequestParameters {
        source: MediaSource::Plain(OwnedMxcUri::from(uri)),
        format: MediaFormat::File,
    };
    let bytes = app.client.media().get_media_content(&request, true).await?;
    // The profile doesn't say which kind of image it is.
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

/// The profile that the homeserver has for someone. It only shows those of the
/// people who share a chat with the inbox.
async fn profile(app: &App, id: &str) -> Result<(OwnedUserId, UserProfile), Error> {
    let id =
        UserId::parse(id).map_err(|error| Error(StatusCode::BAD_REQUEST, error.to_string()))?;
    match app.client.account().fetch_user_profile_of(&id).await {
        Ok(response) => Ok((id, response.data)),
        Err(error)
            if error.as_client_api_error().is_some_and(|error| {
                [StatusCode::NOT_FOUND, StatusCode::FORBIDDEN].contains(&error.status_code)
            }) =>
        {
            Err(Error(StatusCode::NOT_FOUND, format!("no person {id}")))
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn people_are_what_their_profiles_show() {
        let profile = json!({
            "displayname": "Alice",
            "avatar_url": "mxc://example.org/a",
            "com.beeper.bridge.identifiers": ["tel:+4915112345678"],
            "com.beeper.bridge.remote_id": "4915112345678",
            "us.zebre.about": "Hi",
        });
        let person: Person = serde_json::from_value(profile).unwrap();
        let shown = json!({
            "network": null,
            "name": "Alice",
            "avatar": true,
            "identifiers": ["tel:+4915112345678"],
            "about": "Hi",
            "about_emoji": null,
        });
        assert_eq!(serde_json::to_value(person).unwrap(), shown);
        let nobody: Person = serde_json::from_value(json!({})).unwrap();
        assert!(!nobody.avatar && nobody.identifiers.is_empty());
    }
}
