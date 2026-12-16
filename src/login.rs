//! The linking page's own login, with a password whose bcrypt hash the inbox
//! knows. Sessions last until the inbox restarts.

use std::{collections::HashSet, sync::Mutex};

use axum::{
    Form,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine};
use serde::Deserialize;

use crate::Shared;

pub struct Login {
    hash: String,
    sessions: Mutex<HashSet<String>>,
}

impl Login {
    pub fn new(hash: String) -> Self {
        Self {
            hash,
            sessions: Mutex::default(),
        }
    }
}

fn form(error: &str) -> Html<String> {
    crate::page(
        "",
        &format!(
            r#"<form method="post" action="/login"><p>{error}</p><input type="password" name="password" autocomplete="current-password" autofocus> <button>Log in</button></form>"#
        ),
    )
}

/// Only logged-in sessions get past this. Others get the login page.
pub async fn session(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let logged_in = request
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| cookie.trim().strip_prefix("session="))
        .any(|id| app.login.sessions.lock().unwrap().contains(id));
    if logged_in {
        next.run(request).await
    } else if request.method() == Method::GET {
        form("").into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

#[derive(Deserialize)]
pub struct Password {
    password: String,
}

pub async fn log_in(State(app): State<Shared>, Form(login): Form<Password>) -> Response {
    if !bcrypt::verify(&login.password, &app.login.hash).unwrap_or(false) {
        return (StatusCode::UNAUTHORIZED, form("Wrong password.")).into_response();
    }
    let id = BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    app.login.sessions.lock().unwrap().insert(id.clone());
    let cookie = format!("session={id}; HttpOnly; Secure; SameSite=Strict; Path=/");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
}

/// The page's buttons only work from the page itself, so that other sites
/// can't press them with the browser's session.
pub async fn same_origin(request: Request, next: Next) -> Response {
    let from_page = request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|site| site == "same-origin");
    if request.method() == Method::GET || from_page {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}
