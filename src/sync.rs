//! Keeps the archive up to date with a client's chats: first with whatever
//! came while the inbox was down, then with every sync. Joins the chats that
//! the bridges invite the inbox to, and decrypts events once their keys come.
//! Archiving runs beside the sync, so that a long import doesn't hold up what
//! the sync brings, like verifications.

use std::{collections::HashSet, convert::Infallible, mem, sync::Mutex};

use anyhow::Context;
use matrix_sdk::{
    Client, LoopCtrl, Room, RoomState,
    config::SyncSettings,
    deserialized_responses::TimelineEvent,
    room::MessagesOptions,
    ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, UserId, serde::Raw, uint},
    sync::SyncResponse,
};
use serde::{Deserialize, de::IgnoredAny};
use tokio::sync::Notify;

use crate::App;

pub async fn run(app: &App, client: &Client) -> matrix_sdk::Result<()> {
    let archiver = &Archiver {
        app,
        client,
        pending: Mutex::new(
            client
                .rooms()
                .iter()
                .map(|room| room.room_id().to_owned())
                .collect(),
        ),
        behind: Mutex::default(),
        wake: Notify::new(),
    };
    tokio::select! {
        result = client.sync_with_callback(SyncSettings::default(), |response| async move {
            archiver.synced(response);
            LoopCtrl::Continue
        }) => result,
        never = archiver.work() => match never {},
    }
}

struct Archiver<'a> {
    app: &'a App,
    client: &'a Client,
    /// The chats to archive next.
    pending: Mutex<HashSet<OwnedRoomId>>,
    /// The chats with events that couldn't be stored or decrypted yet.
    behind: Mutex<HashSet<OwnedRoomId>>,
    wake: Notify,
}

impl Archiver<'_> {
    /// The chats that got events or invites, and those that are behind.
    fn synced(&self, response: SyncResponse) {
        let rooms = response.rooms;
        let joined = rooms.joined.iter().map(|(id, room)| (id, &room.timeline));
        let left = rooms.left.iter().map(|(id, room)| (id, &room.timeline));
        let mut pending = self.pending.lock().unwrap();
        pending.extend(self.behind.lock().unwrap().iter().cloned());
        pending.extend(
            joined
                .chain(left)
                .filter(|(_, timeline)| !timeline.events.is_empty())
                .map(|(id, _)| id.clone()),
        );
        pending.extend(rooms.invited.into_keys());
        self.wake.notify_one();
    }

    /// Archives the pending chats, whenever there are some.
    async fn work(&self) -> Infallible {
        loop {
            let ids = mem::take(&mut *self.pending.lock().unwrap());
            for id in ids {
                if let Some(room) = self.client.get_room(&id) {
                    self.archive(&room).await;
                }
            }
            self.wake.notified().await;
        }
    }

    async fn archive(&self, room: &Room) {
        let complete = catch_up(self.app, room).await.unwrap_or_else(|error| {
            tracing::warn!("couldn't archive {}: {error:#}", room.room_id());
            false
        });
        let mut behind = self.behind.lock().unwrap();
        if complete {
            behind.remove(room.room_id());
        } else {
            behind.insert(room.room_id().to_owned());
        }
    }
}

/// The bridge that a user belongs to: the bridges' users are on the inbox's
/// homeserver, and their names start with the bridge's.
pub fn network<'a>(app: &'a App, user: &UserId) -> Option<&'a str> {
    let own = app.client.user_id()?;
    (user.server_name() == own.server_name())
        .then(|| {
            app.bridges
                .keys()
                .find(|name| user.localpart().starts_with(*name))
        })
        .flatten()
        .map(String::as_str)
}

#[derive(Deserialize)]
struct Event {
    event_id: OwnedEventId,
    sender: OwnedUserId,
    #[serde(default)]
    unsigned: Unsigned,
}

#[derive(Default, Deserialize)]
struct Unsigned {
    /// The redaction, if the event was gone before the inbox saw it.
    redacted_because: Option<IgnoredAny>,
}

/// Archives what the chat got since the archive last saw it, paging back from
/// the latest event to the first that the archive has. It stores them
/// together, so that an error leaves no gap behind. Says whether the archive
/// has all of the chat's events, and can read them.
async fn catch_up(app: &App, room: &Room) -> anyhow::Result<bool> {
    let joined = match room.state() {
        _ if room.is_space() => return Ok(true),
        RoomState::Joined => true,
        RoomState::Left | RoomState::Banned => false,
        // The bridges invite the inbox to each chat. Its events come with the
        // join.
        RoomState::Invited => {
            let inviter = room.invite_details().await?.inviter_id;
            if network(app, &inviter).is_some() {
                room.join().await?;
            }
            return Ok(true);
        }
        RoomState::Knocked => return Ok(true),
    };
    let chat = room.room_id().as_str();
    // Also when its events are gone: the bridges only leave a chat when they
    // delete it.
    let name = room.display_name().await?.to_string();
    let network = room
        .creators()
        .into_iter()
        .flatten()
        .find_map(|creator| network(app, &creator));
    app.archive.save_chat(chat, &name, network, !joined)?;

    let mut events = Vec::new();
    let mut from = None;
    'paging: loop {
        let mut options = MessagesOptions::backward();
        options.limit = uint!(100);
        options.from = from;
        let page = match room.messages(options).await {
            // The homeserver deleted the chat, or forgot it for the inbox, also
            // when a purge kept the inbox from hearing that it left. The
            // archive keeps what it has.
            Err(error) if refused(&error) => {
                app.archive.save_chat(chat, &name, network, true)?;
                break;
            }
            page => page?,
        };
        let more = !page.chunk.is_empty();
        for event in page.chunk {
            let parsed: Event = event.raw().deserialize_as_unchecked()?;
            if app.archive.contains(parsed.event_id.as_str())? {
                break 'paging;
            }
            let sender = match room.get_member_no_sync(&parsed.sender).await? {
                Some(member) => member.name().to_owned(),
                None => parsed.sender.to_string(),
            };
            let event = match parsed.unsigned.redacted_because {
                Some(_) => unredacted(app, room, &parsed.event_id)
                    .await
                    .unwrap_or_else(|error| {
                        tracing::debug!("{} stays redacted: {error:#}", parsed.event_id);
                        event
                    }),
                None => event,
            };
            events.push((sender, event.raw().json().get().to_owned()));
        }
        match page.end {
            Some(end) if more => from = Some(end),
            _ => break,
        }
    }
    // The oldest first, for those with the same time.
    let events = events.iter().rev();
    app.archive.store(
        chat,
        events.map(|(sender, json)| (sender.as_str(), json.as_str())),
    )?;
    decrypt_stored(app, room).await
}

fn refused(error: &matrix_sdk::Error) -> bool {
    error
        .as_client_api_error()
        .is_some_and(|error| matches!(error.status_code.as_u16(), 403 | 404))
}

/// The event as it was before its redaction, if the homeserver still has it
/// and lets the inbox see it (MSC2815), decrypted if it can be.
async fn unredacted(app: &App, room: &Room, id: &EventId) -> anyhow::Result<TimelineEvent> {
    let client = room.client();
    let mut url = client.homeserver();
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("{} can't be a base URL", client.homeserver()))?
        .pop_if_empty()
        .extend(["_matrix", "client", "v3", "rooms"])
        .extend([room.room_id().as_str(), "event", id.as_str()]);
    url.query_pairs_mut()
        .append_pair("fi.mau.msc2815.include_unredacted_content", "true");
    let event: Raw<_> = app
        .http
        .get(url)
        .bearer_auth(client.access_token().context("logged out")?)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(
        match room.decrypt_event(event.cast_ref_unchecked(), None).await {
            Ok(decrypted) if !decrypted.kind.is_utd() => decrypted,
            _ => TimelineEvent::from_plaintext(event),
        },
    )
}

/// Decrypts what came before its room key. Says whether the archive can read
/// all of the chat's events now; those that were redacted before the inbox
/// saw them never can be.
async fn decrypt_stored(app: &App, room: &Room) -> anyhow::Result<bool> {
    let mut readable = true;
    for json in app.archive.encrypted(room.room_id().as_str())? {
        let event = room
            .decrypt_event(&serde_json::from_str(&json)?, None)
            .await?;
        if event.kind.is_utd() {
            readable = false;
        } else {
            app.archive.decrypted(event.raw().json().get())?;
        }
    }
    Ok(readable)
}
