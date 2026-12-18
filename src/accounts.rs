//! The user's own Matrix accounts, which the page connects to the inbox as a
//! session of theirs. The inbox archives their chats like those of the
//! bridges. It reads the encrypted ones once the user verified the session by
//! comparing emoji with another session of theirs, which then shares the key
//! backup's key with it.

use std::{fmt::Write, fs, io, path::PathBuf};

use anyhow::{Context, bail};
use axum::{
    Form, Router,
    extract::{Path, State},
    http::StatusCode,
    response::Redirect,
    routing::post,
};
use futures_util::StreamExt;
use matrix_sdk::{
    Client,
    authentication::matrix::MatrixSession,
    encryption::{
        backups::BackupState,
        verification::{SasState, SasVerification, Verification, VerificationRequestState},
    },
    ruma::{OwnedUserId, events::key::verification::VerificationMethod},
};
use serde::{Deserialize, Serialize};
use tokio::task::AbortHandle;

use crate::{App, Error, Shared, escape};

pub struct Account {
    client: Client,
    sync: AbortHandle,
    verifying: Option<Verifying>,
}

#[derive(Clone)]
enum Verifying {
    /// Until another session accepts.
    Waiting,
    Compare(SasVerification),
    Failed(String),
}

/// What the inbox keeps of an account, in its directory.
#[derive(Serialize, Deserialize)]
struct Saved {
    homeserver: String,
    session: MatrixSession,
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/accounts", post(connect))
        .route("/accounts/{user}/verify", post(verify))
        .route("/accounts/{user}/match", post(confirm))
        .route("/accounts/{user}/mismatch", post(mismatch))
        .route("/accounts/{user}/disconnect", post(disconnect))
}

impl App {
    fn account_dir(&self, user: &OwnedUserId) -> PathBuf {
        self.state.join("accounts").join(user.as_str())
    }

    /// Archives the account's chats from now on.
    fn start(self: &Shared, client: Client) -> anyhow::Result<()> {
        let user = client.user_id().context("logged out")?.to_owned();
        let (app, syncing, name) = (self.clone(), client.clone(), user.clone());
        let sync = tokio::spawn(async move {
            if let Err(error) = crate::sync::run(&app, &syncing).await {
                tracing::warn!("{name} stopped syncing: {error:#}");
            }
        });
        let account = Account {
            client,
            sync: sync.abort_handle(),
            verifying: None,
        };
        self.accounts.lock().unwrap().insert(user, account);
        Ok(())
    }

    fn client(&self, user: &OwnedUserId) -> Result<Client, Error> {
        match self.accounts.lock().unwrap().get(user) {
            Some(account) => Ok(account.client.clone()),
            None => Err(Error(
                StatusCode::NOT_FOUND,
                format!("{user} isn't connected"),
            )),
        }
    }

    fn set_verifying(&self, user: &OwnedUserId, verifying: Option<Verifying>) {
        if let Some(account) = self.accounts.lock().unwrap().get_mut(user) {
            account.verifying = verifying;
        }
    }

    /// Asks the account's other sessions to compare emoji, shows them, and
    /// waits until the user said whether they match.
    async fn verify(&self, user: &OwnedUserId, client: &Client) -> anyhow::Result<()> {
        let identity = client
            .encryption()
            .request_user_identity(user)
            .await?
            .context("the account has no cross-signing keys to verify with")?;
        let request = identity
            .request_verification_with_methods(vec![VerificationMethod::SasV1])
            .await?;
        let mut changes = request.changes();
        let mut state = request.state();
        let sas = loop {
            match state {
                VerificationRequestState::Ready { .. } => {
                    if let Some(sas) = request.start_sas().await? {
                        break sas;
                    }
                }
                // The other session started comparing first.
                VerificationRequestState::Transitioned {
                    verification: Verification::SasV1(sas),
                } => {
                    sas.accept().await?;
                    break sas;
                }
                VerificationRequestState::Cancelled(info) => bail!("{}", info.reason()),
                _ => {}
            }
            state = changes.next().await.context("the verification stopped")?;
        };
        let mut changes = sas.changes();
        let mut state = sas.state();
        loop {
            match state {
                SasState::KeysExchanged { .. } => {
                    self.set_verifying(user, Some(Verifying::Compare(sas.clone())));
                }
                SasState::Done { .. } => return Ok(()),
                SasState::Cancelled(info) => bail!("{}", info.reason()),
                _ => {}
            }
            state = changes.next().await.context("the verification stopped")?;
        }
    }
}

/// Starts the accounts that were connected before.
pub async fn restore(app: &Shared) -> anyhow::Result<()> {
    let dirs = match fs::read_dir(app.state.join("accounts")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        dirs => dirs?,
    };
    for dir in dirs {
        let dir = dir?.path();
        let saved: Saved = serde_json::from_slice(&fs::read(dir.join("session.json"))?)?;
        let client = crate::build(&saved.homeserver, &dir).await?;
        client.restore_session(saved.session).await?;
        app.start(client)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Connect {
    homeserver: String,
    user: OwnedUserId,
    password: String,
}

/// Logs in as a new session, which the inbox keeps until it is disconnected.
async fn connect(State(app): State<Shared>, Form(form): Form<Connect>) -> Result<Redirect, Error> {
    if app.accounts.lock().unwrap().contains_key(&form.user) {
        return Err(Error(
            StatusCode::CONFLICT,
            format!("{} is connected", form.user),
        ));
    }
    // What a failed connection left behind.
    let dir = app.account_dir(&form.user);
    match fs::remove_dir_all(&dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => fs::create_dir_all(&dir)?,
    }
    let client = crate::build(&form.homeserver, &dir).await?;
    let auth = client.matrix_auth();
    auth.login_username(&form.user, &form.password)
        .initial_device_display_name("inbox")
        .await?;
    let saved = Saved {
        homeserver: form.homeserver,
        session: auth.session().context("no session after login")?,
    };
    fs::write(dir.join("session.json"), serde_json::to_vec(&saved)?)?;
    app.start(client)?;
    Ok(Redirect::to("/"))
}

async fn verify(
    State(app): State<Shared>,
    Path(user): Path<OwnedUserId>,
) -> Result<Redirect, Error> {
    let client = app.client(&user)?;
    app.set_verifying(&user, Some(Verifying::Waiting));
    tokio::spawn(async move {
        let verifying = match app.verify(&user, &client).await {
            Ok(()) => None,
            Err(error) => Some(Verifying::Failed(format!("{error:#}"))),
        };
        app.set_verifying(&user, verifying);
    });
    Ok(Redirect::to("/"))
}

/// The emoji that the user compares, if they are shown.
fn comparing(app: &App, user: &OwnedUserId) -> Result<SasVerification, Error> {
    match app
        .accounts
        .lock()
        .unwrap()
        .get(user)
        .and_then(|account| account.verifying.as_ref())
    {
        Some(Verifying::Compare(sas)) => Ok(sas.clone()),
        _ => Err(Error(
            StatusCode::CONFLICT,
            format!("{user} isn't comparing emoji"),
        )),
    }
}

async fn confirm(
    State(app): State<Shared>,
    Path(user): Path<OwnedUserId>,
) -> Result<Redirect, Error> {
    comparing(&app, &user)?.confirm().await?;
    Ok(Redirect::to("/"))
}

async fn mismatch(
    State(app): State<Shared>,
    Path(user): Path<OwnedUserId>,
) -> Result<Redirect, Error> {
    comparing(&app, &user)?.mismatch().await?;
    Ok(Redirect::to("/"))
}

/// Logs the session out and forgets its keys. The archive keeps what it has.
async fn disconnect(
    State(app): State<Shared>,
    Path(user): Path<OwnedUserId>,
) -> Result<Redirect, Error> {
    let account = app.accounts.lock().unwrap().remove(&user);
    let account =
        account.ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("{user} isn't connected")))?;
    account.sync.abort();
    if let Err(error) = account.client.matrix_auth().logout().await {
        tracing::warn!("couldn't log {user} out: {error:#}");
    }
    fs::remove_dir_all(app.account_dir(&user))?;
    Ok(Redirect::to("/"))
}

/// Each account with its verification, and a form to connect another. Says
/// whether a verification is running, which the page then shows as it goes.
pub async fn section(app: &App) -> anyhow::Result<(String, bool)> {
    let mut body = String::from("<h2>Matrix</h2>");
    let mut running = false;
    let accounts: Vec<_> = app
        .accounts
        .lock()
        .unwrap()
        .iter()
        .map(|(user, account)| {
            (
                user.clone(),
                account.client.clone(),
                account.verifying.clone(),
            )
        })
        .collect();
    for (user, client, verifying) in accounts {
        let name = escape(user.as_str());
        let verified = match client.encryption().get_own_device().await? {
            Some(device) => device.is_cross_signed_by_owner(),
            None => false,
        };
        let backup = match client.encryption().backups().state() {
            BackupState::Enabled | BackupState::Downloading => "reads the key backup",
            _ => "has no key from the key backup",
        };
        let state = if verified { "verified" } else { "not verified" };
        write!(
            body,
            r#"<form method="post" action="/accounts/{name}/disconnect"><p>{name} is {state} and {backup} <button>Disconnect</button></p></form>"#
        )?;
        match verifying {
            Some(Verifying::Waiting) => {
                running = true;
                write!(
                    body,
                    "<p>Accept the verification in another session of {name}…</p>"
                )?;
            }
            Some(Verifying::Compare(sas)) => {
                running = true;
                body.push_str("<p>Do these emoji match those of the other session?</p><p>");
                for emoji in sas.emoji().into_iter().flatten() {
                    write!(body, "{} {}<br>", emoji.symbol, escape(emoji.description))?;
                }
                write!(
                    body,
                    r#"</p><form method="post" action="/accounts/{name}/match"><button>They match</button></form><form method="post" action="/accounts/{name}/mismatch"><button>They don't match</button></form>"#
                )?;
            }
            failed => {
                if let Some(Verifying::Failed(error)) = failed {
                    write!(body, "<p>{}</p>", escape(&error))?;
                }
                if !verified {
                    write!(
                        body,
                        r#"<form method="post" action="/accounts/{name}/verify"><button>Verify with emoji</button></form>"#
                    )?;
                }
            }
        }
    }
    write!(
        body,
        r#"<form method="post" action="/accounts"><p><input name="homeserver" value="{}" required> <input name="user" placeholder="@you:example.org" required> <input type="password" name="password" placeholder="Password" autocomplete="off" required> <button>Connect</button></p></form>"#,
        escape(app.client.homeserver().as_str())
    )?;
    Ok((body, running))
}
