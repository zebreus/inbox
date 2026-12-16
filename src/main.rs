//! Archives every chat that Matrix bridges deliver to one Matrix user, and
//! serves them read-only, for an assistant to read. A page links accounts
//! through the bridges. The README has the details.

mod api;
mod archive;
mod linking;
mod login;
mod sync;

use std::{
    collections::{BTreeMap, HashMap},
    env, fs, io,
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::Context;
use axum::{
    http::StatusCode,
    middleware,
    response::{Html, IntoResponse, Response},
    routing::post,
};
use matrix_sdk::{Client, authentication::matrix::MatrixSession};
use reqwest::Url;

use crate::archive::Archive;

struct App {
    client: Client,
    /// For the requests that matrix-sdk can't make.
    http: reqwest::Client,
    archive: Archive,
    /// The bridges' provisioning APIs, by the bridges' names.
    bridges: BTreeMap<String, Url>,
    /// The bridges that are linking an account.
    linking: Mutex<HashMap<String, linking::Linking>>,
    /// The API's bearer token.
    token: String,
    login: login::Login,
}

type Shared = Arc<App>;

/// Errors become responses with their message.
struct Error(StatusCode, String);

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(error: E) -> Self {
        Error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{:#}", error.into()),
        )
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

/// A page with a link to the inbox's source, which the AGPL asks for.
fn page(head: &str, body: &str) -> Html<String> {
    let source = env!("CARGO_PKG_REPOSITORY");
    Html(format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width">{head}<title>inbox</title></head><body>{body}<p><a href="{source}">Source</a></p></body></html>"#
    ))
}

fn var(name: &str) -> anyhow::Result<String> {
    env::var(name).with_context(|| format!("${name} isn't set"))
}

/// A systemd credential.
fn credential(name: &str) -> anyhow::Result<String> {
    let path = Path::new(&var("CREDENTIALS_DIRECTORY")?).join(name);
    let value = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(value.trim().to_owned())
}

/// "name=URL name=URL…"
fn bridges(list: &str) -> anyhow::Result<BTreeMap<String, Url>> {
    list.split_whitespace()
        .map(|bridge| {
            let (name, url) = bridge
                .split_once('=')
                .with_context(|| format!("{bridge} isn't name=URL"))?;
            Ok((name.to_owned(), url.parse()?))
        })
        .collect()
}

/// A client with the session in the state directory, after logging in if
/// there is none yet.
async fn client(state: &Path) -> anyhow::Result<Client> {
    let client = Client::builder()
        .homeserver_url(var("INBOX_HOMESERVER")?)
        .sqlite_store(state.join("store"), None)
        .build()
        .await?;
    let session = state.join("session.json");
    match fs::read(&session) {
        Ok(json) => {
            let saved: MatrixSession = serde_json::from_slice(&json)?;
            client.restore_session(saved).await?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let auth = client.matrix_auth();
            auth.login_username(var("INBOX_USER")?, &credential("password")?)
                .initial_device_display_name("inbox")
                .await?;
            let new = auth.session().context("no session after login")?;
            fs::write(&session, serde_json::to_vec(&new)?)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(client)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let state = var("STATE_DIRECTORY")?;
    let state = Path::new(&state);
    let app = Shared::new(App {
        client: client(state).await?,
        http: reqwest::Client::new(),
        archive: Archive::open(state.join("archive.sqlite"))?,
        bridges: bridges(&var("INBOX_BRIDGES")?)?,
        linking: Mutex::default(),
        token: var("INBOX_TOKEN")?,
        login: login::Login::new(credential("page-password-hash")?),
    });
    let routes = linking::routes()
        .layer(middleware::from_fn_with_state(app.clone(), login::session))
        .route("/login", post(login::log_in))
        .layer(middleware::from_fn(login::same_origin))
        .nest("/api", api::routes(app.clone()))
        .with_state(app.clone());
    let listener = tokio::net::TcpListener::bind(var("INBOX_LISTEN")?).await?;
    tokio::select! {
        result = sync::run(&app) => result?,
        result = axum::serve(listener, routes) => result?,
    }
    Ok(())
}
