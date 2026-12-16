//! The page that links accounts to the inbox through the bridges'
//! provisioning APIs, as the inbox's Matrix user, and unlinks them.

use std::fmt::Write;

use anyhow::{Context, anyhow, bail, ensure};
use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::{Html, Redirect},
    routing::{get, post},
};
use qrcode::{QrCode, render::svg};
use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{App, Error, Shared};

/// A bridge that is linking an account.
pub enum Linking {
    /// What the phone scans, once the bridge has it.
    Qr(Option<String>),
    Failed(String),
}

#[derive(Deserialize)]
struct Whoami {
    logins: Vec<Login>,
}

#[derive(Deserialize)]
struct Login {
    id: String,
    name: String,
    state: LoginState,
}

#[derive(Deserialize)]
struct LoginState {
    state_event: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Step {
    login_id: String,
    #[serde(rename = "type")]
    kind: String,
    step_id: String,
    display_and_wait: Option<Display>,
}

#[derive(Deserialize)]
struct Display {
    data: Option<String>,
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/", get(page))
        .route("/link/{bridge}", post(link))
        .route("/unlink/{bridge}/{login}", post(unlink))
}

/// Only the bridges that the inbox knows.
fn known(app: &App, bridge: &str) -> Result<(), Error> {
    match app.bridges.contains_key(bridge) {
        true => Ok(()),
        false => Err(Error(StatusCode::NOT_FOUND, format!("no bridge {bridge}"))),
    }
}

impl App {
    /// Calls a bridge's provisioning API (v3) at a path below it.
    async fn provision<T: DeserializeOwned>(
        &self,
        bridge: &str,
        method: Method,
        path: &[&str],
    ) -> anyhow::Result<T> {
        let mut url = self.bridges[bridge].clone();
        url.path_segments_mut()
            .map_err(|()| anyhow!("{} can't be a base URL", self.bridges[bridge]))?
            .pop_if_empty()
            .push("v3")
            .extend(path);
        let response = self
            .http
            .request(method, url)
            .bearer_auth(self.client.access_token().context("logged out")?)
            .query(&[(
                "user_id",
                self.client.user_id().context("logged out")?.as_str(),
            )])
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            bail!("{bridge} answered {status}: {}", response.text().await?);
        }
        Ok(response.json().await?)
    }

    /// Shows each QR code as the bridge makes it, until the phone scanned one.
    async fn link(&self, bridge: &str) -> anyhow::Result<()> {
        let mut step: Step = self
            .provision(bridge, Method::POST, &["login", "start", "qr"])
            .await?;
        while step.kind == "display_and_wait" {
            let qr = step.display_and_wait.and_then(|display| display.data);
            self.linking
                .lock()
                .unwrap()
                .insert(bridge.to_owned(), Linking::Qr(qr));
            let (login, step_id) = (step.login_id.as_str(), step.step_id.as_str());
            let path = ["login", "step", login, step_id, "display_and_wait"];
            step = self.provision(bridge, Method::POST, &path).await?;
        }
        ensure!(
            step.kind == "complete",
            "{bridge} wants a step of type {}, which this page can't do",
            step.kind
        );
        Ok(())
    }
}

async fn link(State(app): State<Shared>, Path(bridge): Path<String>) -> Result<Redirect, Error> {
    known(&app, &bridge)?;
    {
        let mut linking = app.linking.lock().unwrap();
        if matches!(linking.get(&bridge), Some(Linking::Qr(_))) {
            return Ok(Redirect::to("/"));
        }
        linking.insert(bridge.clone(), Linking::Qr(None));
    }
    tokio::spawn(async move {
        let result = app.link(&bridge).await;
        let mut linking = app.linking.lock().unwrap();
        match result {
            Ok(()) => linking.remove(&bridge),
            Err(error) => linking.insert(bridge, Linking::Failed(format!("{error:#}"))),
        };
    });
    Ok(Redirect::to("/"))
}

async fn unlink(
    State(app): State<Shared>,
    Path((bridge, login)): Path<(String, String)>,
) -> Result<Redirect, Error> {
    known(&app, &bridge)?;
    let _: serde::de::IgnoredAny = app
        .provision(&bridge, Method::POST, &["logout", login.as_str()])
        .await?;
    Ok(Redirect::to("/"))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Each bridge's logins, or its QR code while it is linking.
async fn page(State(app): State<Shared>) -> Result<Html<String>, Error> {
    let mut body = String::new();
    let mut waiting = false;
    for bridge in app.bridges.keys() {
        let name = escape(bridge);
        write!(body, "<h2>{name}</h2>")?;
        match app
            .provision::<Whoami>(bridge, Method::GET, &["whoami"])
            .await
        {
            Ok(whoami) => {
                for login in whoami.logins {
                    write!(
                        body,
                        r#"<form method="post" action="/unlink/{name}/{}"><p>{} is {} {} <button>Unlink</button></p></form>"#,
                        escape(&login.id),
                        escape(&login.name),
                        escape(&login.state.state_event),
                        escape(&login.state.message),
                    )?;
                }
            }
            Err(error) => write!(body, "<p>{}</p>", escape(&format!("{error:#}")))?,
        }
        match app.linking.lock().unwrap().get(bridge) {
            Some(Linking::Qr(qr)) => {
                waiting = true;
                match qr {
                    Some(qr) => body.push_str(
                        &QrCode::new(qr)?
                            .render::<svg::Color>()
                            .min_dimensions(320, 320)
                            .build(),
                    ),
                    None => body.push_str("<p>Waiting for the QR code…</p>"),
                }
            }
            failed => {
                if let Some(Linking::Failed(error)) = failed {
                    write!(body, "<p>{}</p>", escape(error))?;
                }
                write!(
                    body,
                    r#"<form method="post" action="/link/{name}"><button>Link</button></form>"#
                )?;
            }
        }
    }
    // While a QR code is up, the page shows the next one.
    let refresh = if waiting {
        r#"<meta http-equiv="refresh" content="2">"#
    } else {
        ""
    };
    let user = app
        .client
        .user_id()
        .map(|user| escape(user.as_str()))
        .unwrap_or_default();
    Ok(crate::page(refresh, &format!("<h1>{user}</h1>{body}")))
}
