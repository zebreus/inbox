//! Imports the history of the WhatsApp chats from a backup of the phone's
//! database, as far back as the backup goes, as the events that
//! mautrix-whatsapp would have sent for it, so that it reads like the history
//! that the bridge delivered. The backup is msgstore.db and wa.db, decrypted,
//! and the WhatsApp folder that the paths of its media start in. The bridge's
//! databases, the current one first, say which messages Matrix has already,
//! which rooms the chats are, and what the bridge calls the people.
//!
//! The import keeps the attachments in the inbox's own files. For the
//! attachments that the bridge didn't get, it adds the edits with which the
//! bridge shows them when the phone sends them again, or says that the phone
//! no longer has them. It adds nothing twice when it runs again.
//!
//! With `--compare`, it converts the messages that the bridge delivered
//! instead, and shows how they differ from the archived ones.

use std::{
    cmp::{Ordering, Reverse},
    collections::{BTreeMap, HashMap},
    fs, mem,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{archive::Archive, files::Files};

/// `[--compare] <msgstore.db> <wa.db> <WhatsApp folder> <bridge database>…`
pub fn run(archive: &Archive, files: &Files, args: &[String]) -> Result<()> {
    let (compare, args) = match args {
        [first, rest @ ..] if first == "--compare" => (true, rest),
        _ => (false, args),
    };
    let [msgstore, wa, folder, bridges @ ..] = args else {
        bail!(
            "usage: import-whatsapp [--compare] <msgstore.db> <wa.db> <WhatsApp folder> <bridge database>…"
        );
    };
    let backup = Backup::open(msgstore, wa)?;
    let bridge = Bridge::open(bridges)?;
    let files = (!compare).then_some(files);
    let mut import = Import::new(archive, files, &backup, &bridge)?;
    index(&Path::new(folder).join("Media"), &mut import.local)?;
    match compare {
        true => import.compare(),
        false => import.import(),
    }
}

/// Finds the files in a folder and the folders in it, by their SHA-256 in
/// base64.
fn index(folder: &Path, files: &mut HashMap<String, PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            index(&path, files)?;
        } else {
            let hash = STANDARD.encode(Sha256::digest(fs::read(&path)?));
            files.insert(hash, path);
        }
    }
    Ok(())
}

fn read_only(path: &str) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {path}"))
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Jid {
    user: String,
    server: String,
}

impl Jid {
    fn string(&self) -> String {
        match self.user.as_str() {
            "" => self.server.clone(),
            user => format!("{user}@{}", self.server),
        }
    }
}

struct Chat {
    /// As a row of `jid`.
    jid: i64,
    subject: Option<String>,
}

struct Message {
    id: i64,
    chat: i64,
    from_me: bool,
    key: String,
    /// Who sent it into a group, as a row of `jid`.
    sender: Option<i64>,
    /// In milliseconds since 1970.
    time: i64,
    /// Where it is in its chat.
    sort: i64,
    kind: i64,
    text: Option<String>,
    preview: Option<Preview>,
    /// How long it stays, in seconds, if it disappears.
    timer: Option<i64>,
    forwarded: bool,
    /// The key ID of the message that it replies to.
    quoted: Option<String>,
    revoked_by_admin: bool,
    media: Option<Media>,
    /// Whether audio is a voice message.
    voice: bool,
    system: Option<System>,
    location: Option<Location>,
    /// Of a missed call, whether it was a video call and a group call.
    call: Option<(bool, bool)>,
    /// How many of its options one may choose, if it is a poll.
    selectable: Option<i64>,
    /// How many photos and videos an album has.
    album: Option<(i64, i64)>,
}

/// A reaction to a message, or a vote on a poll.
struct Response {
    /// The message that it responds to, as a row of `message`.
    message: i64,
    from_me: bool,
    key: String,
    /// Who sent it into a group, as a row of `jid`.
    sender: Option<i64>,
    /// In milliseconds since 1970, if the phone has it.
    time: i64,
    answer: Answer,
}

enum Answer {
    Reaction(String),
    /// The chosen options.
    Vote(Vec<String>),
}

/// What a location message points to.
struct Location {
    latitude: f64,
    longitude: f64,
    name: Option<String>,
    address: Option<String>,
    url: Option<String>,
}

/// What the backup has of a system message.
struct System {
    action: i64,
    /// Those whom it is about, as rows of `jid`.
    participants: Vec<i64>,
    /// The number that someone changed, as a row of `jid`.
    old_number: Option<i64>,
    /// A new timer for disappearing messages, in seconds.
    timer: Option<i64>,
}

/// What the backup has of an attachment.
struct Media {
    /// Of the file, and of the encrypted one that WhatsApp has, in base64.
    sha256: Option<String>,
    enc_sha256: Option<String>,
    key: Option<Vec<u8>>,
    mimetype: Option<String>,
    size: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    /// In seconds.
    duration: Option<i64>,
    /// A document's, which has its caption here.
    name: Option<String>,
    caption: Option<String>,
    waveform: Option<Vec<u8>>,
}

/// A link's preview.
struct Preview {
    url: Option<String>,
    title: Option<String>,
    description: Option<String>,
    video: bool,
}

impl Preview {
    /// As the bridge has it (convertURLPreviewToBeeper), without the image,
    /// if the text has a link. That is the link in the text that WhatsApp
    /// matched, which the backup only has as the address of the page.
    fn json(&self, text: &str) -> Option<Value> {
        static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://\S+").unwrap());
        let links: Vec<_> = LINK
            .find_iter(text)
            .map(|link| link.as_str().trim_end_matches(['.', ',']))
            .collect();
        let url = self.url.as_deref().unwrap_or_default();
        let matched = links
            .iter()
            .find(|link| !url.is_empty() && link.contains(url));
        let mut preview = Map::new();
        preview.insert("matched_url".into(), (*matched.or(links.first())?).into());
        for (key, value) in [
            ("og:title", &self.title),
            ("og:description", &self.description),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                preview.insert(key.into(), value.into());
            }
        }
        if self.video {
            preview.insert("og:type".into(), "video.other".into());
        }
        Some(preview.into())
    }
}

/// The phone's database.
struct Backup {
    messages: Vec<Message>,
    jids: HashMap<i64, Jid>,
    chats: HashMap<i64, Chat>,
    /// The names that WhatsApp users gave themselves, by their JIDs.
    names: HashMap<String, String>,
    /// The LIDs of phone numbers, and the other way round, as rows of `jid`.
    alternatives: HashMap<i64, i64>,
    /// Those that a message mentions, as rows of `jid`.
    mentions: HashMap<i64, Vec<i64>>,
    /// The contacts of a contact message.
    vcards: HashMap<i64, Vec<String>>,
    /// The options of a poll.
    options: HashMap<i64, Vec<String>>,
    responses: Vec<Response>,
}

impl Backup {
    fn open(msgstore: &str, wa: &str) -> Result<Self> {
        let db = read_only(msgstore)?;
        let jids = db
            .prepare("SELECT _id, coalesce(user, ''), server FROM jid")?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Jid {
                        user: row.get(1)?,
                        server: row.get(2)?,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?;
        let chats = db
            .prepare("SELECT _id, jid_row_id, subject FROM chat")?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Chat {
                        jid: row.get(1)?,
                        subject: row.get(2)?,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?;
        let names = read_only(wa)?
            .prepare("SELECT jid, wa_name FROM wa_contacts WHERE wa_name != ''")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        // A phone number can have had several LIDs. The bridge knows the
        // first.
        let mut alternatives = HashMap::new();
        for pair in db
            .prepare("SELECT lid_row_id, jid_row_id FROM jid_map ORDER BY sort_id DESC")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        {
            let (lid, pn): (i64, i64) = pair?;
            alternatives.insert(lid, pn);
            alternatives.insert(pn, lid);
        }
        let mut mentions: HashMap<_, Vec<_>> = HashMap::new();
        for mention in db
            .prepare("SELECT message_row_id, jid_row_id FROM message_mentions ORDER BY _id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        {
            let (message, jid) = mention?;
            mentions.entry(message).or_default().push(jid);
        }
        let lists = |sql| -> Result<HashMap<i64, Vec<String>>> {
            let mut lists: HashMap<_, Vec<_>> = HashMap::new();
            for item in db
                .prepare(sql)?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            {
                let (message, item) = item?;
                lists.entry(message).or_default().push(item);
            }
            Ok(lists)
        };
        let vcards = lists("SELECT message_row_id, vcard FROM message_vcard ORDER BY _id")?;
        let options =
            lists("SELECT message_row_id, option_name FROM message_poll_option ORDER BY _id")?;
        let mut choices = lists(
            "SELECT choice.message_add_on_row_id, option.option_name
            FROM message_add_on_poll_vote_selected_option AS choice
            JOIN message_poll_option AS option ON option._id = choice.message_poll_option_id
            ORDER BY choice._id",
        )?;
        let responses = db
            .prepare(
                "SELECT add_on._id AS id, add_on.parent_message_row_id AS message, add_on.from_me,
                    add_on.key_id AS key,
                    CASE WHEN add_on.sender_jid_row_id > 0 THEN add_on.sender_jid_row_id END
                        AS sender,
                    coalesce(reaction.sender_timestamp, vote.sender_timestamp, 0) AS time,
                    reaction.reaction
                FROM message_add_on AS add_on
                LEFT JOIN message_add_on_reaction AS reaction
                    ON reaction.message_add_on_row_id = add_on._id
                LEFT JOIN message_add_on_poll_vote AS vote
                    ON vote.message_add_on_row_id = add_on._id
                -- Without the reactions that were taken back.
                WHERE reaction.reaction != '' OR vote.message_add_on_row_id IS NOT NULL
                ORDER BY add_on._id",
            )?
            .query_map([], |row| {
                Ok(Response {
                    message: row.get("message")?,
                    from_me: row.get("from_me")?,
                    key: row.get("key")?,
                    sender: row.get("sender")?,
                    time: row.get("time")?,
                    answer: match row.get("reaction")? {
                        Some(emoji) => Answer::Reaction(emoji),
                        None => Answer::Vote(choices.remove(&row.get("id")?).unwrap_or_default()),
                    },
                })
            })?
            .collect::<Result<_, _>>()?;
        let mut participants: HashMap<i64, Vec<i64>> = HashMap::new();
        for participant in db
            .prepare(
                "SELECT message_row_id, user_jid_row_id FROM message_system_chat_participant
                ORDER BY rowid",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        {
            let (message, jid) = participant?;
            participants.entry(message).or_default().push(jid);
        }
        let messages = db
            .prepare(
                "SELECT message._id AS id, message.chat_row_id AS chat, message.from_me,
                    -- An edited message has the key of its edit, and a deleted one
                    -- that of its deletion as the original key.
                    CASE message.message_type
                        WHEN 15 THEN message.key_id
                        ELSE coalesce(nullif(edit.original_key_id, ''), message.key_id)
                    END AS key,
                    nullif(message.sender_jid_row_id, 0) AS sender,
                    message.timestamp AS time, message.sort_id AS sort,
                    message.message_type AS kind,
                    message.text_data AS text, coalesce(message.origin, 0) != 0 AS voice,
                    text.message_row_id IS NOT NULL AS preview, text.url,
                    text.page_title AS title, text.description, text.preview_type,
                    nullif(ephemeral.duration, 0) AS timer,
                    coalesce(message.origination_flags, 0) & 1 AS forwarded,
                    quoted.key_id AS quoted,
                    revoked.admin_jid_row_id IS NOT NULL AS revoked_by_admin,
                    media.message_row_id IS NOT NULL AS media, media.file_hash AS sha256,
                    media.enc_file_hash AS enc_sha256, media.media_key AS media_key,
                    media.mime_type AS mimetype,
                    coalesce(nullif(media.file_length, 0), media.file_size) AS size,
                    nullif(media.width, 0) AS width, nullif(media.height, 0) AS height,
                    nullif(media.media_duration, 0) AS duration, media.media_name AS name,
                    media.media_caption AS document_caption,
                    audio.waveform, system.action_type AS action,
                    number.old_jid_row_id AS old_number, setting.setting_duration AS setting,
                    location.latitude, location.longitude, location.place_name,
                    location.place_address, location.url AS location_url,
                    call.video_call, coalesce(call.group_jid_row_id, 0) != 0 AS group_call,
                    poll.message_row_id IS NOT NULL AS poll,
                    coalesce(poll.selectable_options_count, 0) AS selectable,
                    album.message_row_id IS NOT NULL AS album,
                    coalesce(album.expected_image_count, 0) AS album_images,
                    coalesce(album.expected_video_count, 0) AS album_videos
                FROM message
                LEFT JOIN message_text AS text ON text.message_row_id = message._id
                LEFT JOIN message_edit_info AS edit ON edit.message_row_id = message._id
                LEFT JOIN message_ephemeral AS ephemeral ON ephemeral.message_row_id = message._id
                LEFT JOIN message_quoted AS quoted ON quoted.message_row_id = message._id
                LEFT JOIN message_revoked AS revoked ON revoked.message_row_id = message._id
                LEFT JOIN message_media AS media ON media.message_row_id = message._id
                LEFT JOIN audio_data AS audio ON audio.message_row_id = message._id
                LEFT JOIN message_system AS system ON system.message_row_id = message._id
                LEFT JOIN message_system_number_change AS number
                    ON number.message_row_id = message._id
                LEFT JOIN message_ephemeral_setting AS setting
                    ON setting.message_row_id = message._id
                LEFT JOIN message_location AS location ON location.message_row_id = message._id
                LEFT JOIN missed_call_logs AS call ON call.message_row_id = message._id
                LEFT JOIN message_poll AS poll ON poll.message_row_id = message._id
                LEFT JOIN message_album AS album ON album.message_row_id = message._id
                -- Some system messages are left of deleted chats.
                WHERE message.chat_row_id IN (SELECT _id FROM chat)
                ORDER BY message.timestamp, message.sort_id",
            )?
            .query_map([], |row| {
                Ok(Message {
                    id: row.get("id")?,
                    chat: row.get("chat")?,
                    from_me: row.get("from_me")?,
                    key: row.get("key")?,
                    sender: row.get("sender")?,
                    time: row.get("time")?,
                    sort: row.get("sort")?,
                    kind: row.get("kind")?,
                    text: row.get("text")?,
                    preview: match row.get("preview")? {
                        true => Some(Preview {
                            url: row.get("url")?,
                            title: row.get("title")?,
                            description: row.get("description")?,
                            // ExtendedTextMessage.PreviewType VIDEO
                            video: row.get::<_, Option<i64>>("preview_type")? == Some(1),
                        }),
                        false => None,
                    },
                    timer: row.get("timer")?,
                    forwarded: row.get("forwarded")?,
                    quoted: row.get("quoted")?,
                    revoked_by_admin: row.get("revoked_by_admin")?,
                    media: match row.get("media")? {
                        true => Some(Media {
                            sha256: row.get("sha256")?,
                            enc_sha256: row.get("enc_sha256")?,
                            key: row.get("media_key")?,
                            mimetype: row.get("mimetype")?,
                            size: row.get("size")?,
                            width: row.get("width")?,
                            height: row.get("height")?,
                            duration: row.get("duration")?,
                            name: row.get("name")?,
                            caption: row.get("document_caption")?,
                            waveform: row.get("waveform")?,
                        }),
                        false => None,
                    },
                    voice: row.get("voice")?,
                    system: match row.get("action")? {
                        Some(action) => Some(System {
                            action,
                            participants: participants.remove(&row.get("id")?).unwrap_or_default(),
                            old_number: row.get("old_number")?,
                            timer: row.get("setting")?,
                        }),
                        None => None,
                    },
                    location: match row.get("latitude")? {
                        Some(latitude) => Some(Location {
                            latitude,
                            longitude: row.get("longitude")?,
                            name: row.get("place_name")?,
                            address: row.get("place_address")?,
                            url: row.get("location_url")?,
                        }),
                        None => None,
                    },
                    call: match row.get("video_call")? {
                        Some(video) => Some((video, row.get("group_call")?)),
                        None => None,
                    },
                    selectable: match row.get("poll")? {
                        true => Some(row.get("selectable")?),
                        false => None,
                    },
                    album: match row.get("album")? {
                        true => Some((row.get("album_images")?, row.get("album_videos")?)),
                        false => None,
                    },
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(Self {
            messages,
            jids,
            chats,
            names,
            alternatives,
            mentions,
            vcards,
            options,
            responses,
        })
    }

    fn jid(&self, row: i64) -> Result<&Jid> {
        self.jids
            .get(&row)
            .with_context(|| format!("no JID in row {row}"))
    }
}

/// What the bridge or the import sent for a WhatsApp message.
#[derive(Clone)]
struct Sent {
    event: String,
    sender: String,
}

/// The bridge's databases.
struct Bridge {
    /// By the messages' key IDs.
    messages: HashMap<String, Vec<Sent>>,
    /// The chats' rooms, by their JIDs.
    rooms: HashMap<String, String>,
    /// The names of the bridge's users, by their IDs.
    ghosts: HashMap<String, String>,
    /// The LIDs of phone numbers, and the other way round, as whatsmeow knows
    /// them.
    alternatives: HashMap<Jid, Jid>,
    /// The MXIDs of the bridge's users are this, their ID, and this.
    ghost_mxid: (String, String),
    /// The MXID that the bridge sends what has no sender with, like the
    /// messages of channels, if it has sent any.
    bot: Option<String>,
    /// The Matrix user that the WhatsApp account belongs to.
    login: Login,
}

struct Login {
    mxid: String,
    /// The account's phone number.
    phone: String,
    name: Option<String>,
}

impl Bridge {
    fn open(paths: &[String]) -> Result<Self> {
        let [current, ..] = paths else {
            bail!("no bridge database");
        };
        let mut messages: HashMap<_, Vec<_>> = HashMap::new();
        let mut ghost_mxid = None;
        let mut bot = None;
        for path in paths {
            let db = read_only(path)?;
            for row in db
                .prepare("SELECT id, mxid, sender_id, sender_mxid FROM message WHERE part_id = ''")?
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
            {
                let (id, event, sender_id, sender): (String, String, String, String) = row?;
                let key = id.rsplit_once(':').map_or(&*id, |(_, key)| key);
                if sender_id.is_empty() {
                    bot = Some(sender.clone());
                } else if ghost_mxid.is_none()
                    && let Some((prefix, suffix)) = sender.split_once(&sender_id)
                {
                    ghost_mxid = Some((prefix.to_owned(), suffix.to_owned()));
                }
                messages
                    .entry(key.to_owned())
                    .or_default()
                    .push(Sent { event, sender });
            }
        }
        let db = read_only(current)?;
        let rooms = db
            .prepare("SELECT id, mxid FROM portal WHERE mxid IS NOT NULL AND mxid != ''")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let ghosts = db
            .prepare("SELECT id, name FROM ghost")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut alternatives = HashMap::new();
        for pair in db
            .prepare("SELECT lid, pn FROM whatsmeow_lid_map")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        {
            let (lid, pn) = pair?;
            let lid = Jid {
                user: lid,
                server: "lid".into(),
            };
            let pn = Jid {
                user: pn,
                server: "s.whatsapp.net".into(),
            };
            alternatives.insert(lid.clone(), pn.clone());
            alternatives.insert(pn, lid);
        }
        let login = db.query_row(
            "SELECT user_mxid, id, nullif(remote_profile ->> 'name', '') FROM user_login",
            [],
            |row| {
                Ok(Login {
                    mxid: row.get(0)?,
                    phone: row.get(1)?,
                    name: row.get(2)?,
                })
            },
        )?;
        Ok(Self {
            messages,
            rooms,
            ghosts,
            alternatives,
            ghost_mxid: ghost_mxid.context("no message of a WhatsApp user in the bridge")?,
            bot,
            login,
        })
    }

    /// The ID of a user of the bridge, if the MXID is one.
    fn ghost_id<'b>(&self, mxid: &'b str) -> Option<&'b str> {
        let (prefix, suffix) = &self.ghost_mxid;
        mxid.strip_prefix(prefix.as_str())?
            .strip_suffix(suffix.as_str())
    }
}

/// The ID that the bridge gives a WhatsApp user (waid.MakeUserID).
fn user_id(jid: &Jid) -> String {
    match jid.server.as_str() {
        "lid" => format!("lid-{}", jid.user),
        "bot" => format!("bot-{}", jid.user),
        _ => jid.user.clone(),
    }
}

const EVENT: &str = "m.room.message";

/// Where the bridge keeps what it needs to get an attachment that it didn't
/// get later.
const FAILED: &str = "fi.mau.whatsapp.failed_media";

/// The size of WhatsApp's stickers.
const STICKER: i64 = 190;

/// The extension of a MIME type, as go.mau.fi/util's exmime and Go's mime
/// package have it.
fn extension(mimetype: &str) -> &'static str {
    match mimetype.split(';').next().unwrap_or_default() {
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/jpeg" => ".jpg",
        "image/tiff" => ".tiff",
        "image/heif" | "image/heic" => ".heic",
        "image/gif" => ".gif",
        "image/avif" => ".avif",
        "image/svg+xml" => ".svg",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/webm" | "video/webm" => ".webm",
        "audio/x-caf" => ".caf",
        "audio/mp4" => ".m4a",
        "video/mp4" => ".mp4",
        "video/mpeg" => ".mpeg",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "text/css" => ".css",
        "application/pdf" => ".pdf",
        "application/json" => ".json",
        "application/xml" => ".xml",
        "application/was" => ".zip",
        "application/wasm" => ".wasm",
        "text/javascript" => ".js",
        "video/lottie+json" => ".json",
        _ => "",
    }
}

/// A location as the bridge converts it (convertLocationMessage), or a live
/// one (convertLiveLocationMessage), without the thumbnail, which the history
/// doesn't have.
fn location(message: &Message) -> Content {
    let location = message.location.as_ref();
    let Some((latitude, longitude)) = location
        .map(|location| (location.latitude, location.longitude))
        .or((message.kind == 5).then_some((0.0, 0.0)))
    else {
        let caption = message.text.as_ref().filter(|caption| !caption.is_empty());
        let caption = caption
            .map(|caption| format!(": {caption}"))
            .unwrap_or_default();
        let body = format!(
            "Started sharing live location{caption}\n\nUse the WhatsApp app to see the location."
        );
        return Content::new("m.notice", body);
    };
    let maps = format!("https://maps.google.com/?q={latitude:.5},{longitude:.5}");
    let coordinates = format!(
        "{:.4}° {} {:.4}° {}",
        latitude.abs(),
        if latitude < 0.0 { 'S' } else { 'N' },
        longitude.abs(),
        if longitude < 0.0 { 'W' } else { 'E' }
    );
    let get = |field: fn(&Location) -> &Option<String>| {
        location
            .and_then(|location| field(location).clone())
            .filter(|value| !value.is_empty())
    };
    let mut content = match message.kind {
        5 => {
            let url = get(|location| &location.url).unwrap_or(maps);
            let name = get(|location| &location.name).unwrap_or(coordinates);
            let address = get(|location| &location.address).unwrap_or_default();
            let mut content =
                Content::new("m.location", format!("Location: {name}\n{address}\n{url}"));
            content.html = Some(format!(
                r#"Location: <a href="{}">{}</a><br>{}"#,
                escape(&url),
                escape(&name),
                escape(&address)
            ));
            content
        }
        _ => {
            const NOTE: &str = "Live updates are only visible in the WhatsApp app.";
            let mut body = format!("Live location: {coordinates}\n{maps}");
            let mut html = format!(
                r#"Live location: <a href="{}">{}</a>"#,
                escape(&maps),
                escape(&coordinates)
            );
            if let Some(caption) = message.text.as_ref().filter(|caption| !caption.is_empty()) {
                body = format!("{body}\n{caption}");
                html = format!("{html}<br>{}", escape(caption));
            }
            let mut content = Content::new("m.location", format!("{body}\n\n{NOTE}"));
            content.html = Some(format!("{html}<br><br>{NOTE}"));
            content
        }
    };
    let geo = format!("geo:{latitude:.5},{longitude:.5}");
    content.extra.insert("geo_uri".into(), geo.into());
    content
}

/// An album as the bridge converts it (convertAlbumMessage).
fn album(message: &Message) -> Content {
    let (images, videos) = message.album.unwrap_or_default();
    let parts: Vec<_> = [(images, "image"), (videos, "video")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, unit)| plural(count, unit))
        .collect();
    let description = match parts.is_empty() {
        true => String::new(),
        false => format!(" with {}", parts.join(" and ")),
    };
    Content::new("m.notice", format!("Sent an album{description}:"))
}

/// The metadata that WhatsApp keeps in a sticker's WebP file, with the types
/// that the bridge expects (StickerMetadata).
#[derive(Deserialize)]
struct StickerMetadata {
    #[serde(rename = "sticker-pack-id")]
    pack: Option<String>,
    #[serde(rename = "accessibility-text")]
    text: Option<String>,
    emojis: Option<Vec<String>>,
    #[serde(rename = "is-first-party-sticker")]
    _first_party: Option<i64>,
}

/// Gives a sticker the metadata in EXIF tag 0x5741 of its WebP file, as the
/// bridge does (fillWebPStickerInfo).
fn sticker(data: &[u8], body: &mut String, info: &mut Map<String, Value>) {
    let Some(metadata) = webp_chunk(data, b"EXIF")
        .and_then(|exif| exif_tag(exif, 0x5741))
        .and_then(|json| serde_json::from_slice::<StickerMetadata>(json).ok())
    else {
        return;
    };
    // StickerMetadata.ToMatrix
    let emojis = metadata.emojis.unwrap_or_default();
    if let Some(pack) = metadata.pack.filter(|pack| !pack.is_empty()) {
        let url = format!("https://wa.me/stickerpack/{pack}");
        let mut sticker = json!({"network": "whatsapp", "id": "", "pack_url": url});
        if let Some(emoji) = emojis.first().filter(|emoji| !emoji.is_empty()) {
            sticker["emoji"] = emoji.as_str().into();
        }
        info.insert("fi.mau.bridged_sticker".into(), sticker);
    }
    match metadata.text.filter(|text| !text.is_empty()) {
        Some(text) => *body = text,
        None if !emojis.is_empty() => *body = emojis.join(" "),
        None => {}
    }
}

/// A chunk of a WebP file (findWebPChunk).
fn webp_chunk<'d>(data: &'d [u8], kind: &[u8]) -> Option<&'d [u8]> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let mut pos = 12;
    while pos + 8 <= data.len() {
        let end = pos + 8 + u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
        let chunk = data.get(pos + 8..end)?;
        if &data[pos..pos + 4] == kind {
            return Some(chunk);
        }
        pos = end + end % 2;
    }
    None
}

/// A tag's value in the first IFD of EXIF data (findEXIFTagValue).
fn exif_tag(exif: &[u8], tag: usize) -> Option<&[u8]> {
    let little = match exif.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let int = |at: usize, len: usize| {
        let bytes = exif.get(at..at + len)?;
        let fold = |int, byte: &u8| int << 8 | *byte as usize;
        Some(match little {
            true => bytes.iter().rev().fold(0, fold),
            false => bytes.iter().fold(0, fold),
        })
    };
    if int(2, 2)? != 0x2A {
        return None;
    }
    let ifd = int(4, 4)?;
    let count = int(ifd, 2)?;
    if ifd + 2 + count * 12 > exif.len() {
        return None;
    }
    for entry in (0..count).map(|index| ifd + 2 + index * 12) {
        if int(entry, 2)? == tag {
            let size = int(entry + 4, 4)?;
            // Values of up to four bytes are in the entry.
            let start = match size {
                0..=4 => entry + 8,
                _ => int(entry + 8, 4)?,
            };
            return exif.get(start..start + size);
        }
    }
    None
}

/// variationselector.Add, which the bridge applies to reactions: the emoji
/// fully qualified, and with variation selectors after the characters that
/// show as emoji anyway.
fn variation_selectors(emoji: &str) -> String {
    /// The characters that fully qualified emoji have variation selectors
    /// after, from Unicode's emoji-test.txt.
    const QUALIFIED: &str = "#*0123456789©®‼⁉™ℹ↔↕↖↗↘↙↩↪⌨⏏⏭⏮⏯⏱⏲⏸⏹⏺Ⓜ▪▫▶◀◻◼☀☁☂☃☄☎☑☘☝☠☢☣☦☪☮☯☸☹☺♀♂♟♠♣♥♦♨♻♾⚒⚔⚕⚖⚗⚙⚛⚜⚠⚧⚰⚱⛈⛏⛑⛓⛩⛰⛱⛴⛷⛸⛹✂✈✉✌✍✏✒✔✖✝✡✳✴❄❇❣❤➡⤴⤵⬅⬆⬇〰〽㊗㊙🅰🅱🅾🅿🈂🈷🌡🌤🌥🌦🌧🌨🌩🌪🌫🌬🌶🍽🎖🎗🎙🎚🎛🎞🎟🏋🏌🏍🏎🏔🏕🏖🏗🏘🏙🏚🏛🏜🏝🏞🏟🏳🏵🏷🐿👁📽🕉🕊🕯🕰🕳🕴🕵🕶🕷🕸🕹🖇🖊🖋🖌🖍🖐🖥🖨🖱🖲🖼🗂🗃🗄🗑🗒🗓🗜🗝🗞🗡🗣🗨🗯🗳🗺🛋🛍🛎🛏🛠🛡🛢🛣🛤🛥🛩🛰🛳";
    /// The characters that show as emoji by default, but have variation
    /// sequences (emoji-variation-sequences.txt).
    static DEFAULT: LazyLock<Regex> = LazyLock::new(|| {
        let tones = "\u{FE0F}\u{FE0E}\u{200D}\u{1F3FB}-\u{1F3FF}";
        Regex::new(&format!("(^|[^\u{200D}])([⌚⌛⏩⏪⏫⏬⏰⏳◽◾☔☕♈♉♊♋♌♍♎♏♐♑♒♓♿⚓⚡⚪⚫⚽⚾⛄⛅⛎⛔⛪⛲⛳⛵⛺⛽✅✊✋✨❌❎❓❔❕❗➕➖➗➰➿⬛⬜⭐⭕🀄🈚🈯🌍🌎🌏🌕🌜🍸🎓🎧🎬🎭🎮🏂🏄🏆🏊🏠🏭🐈🐕🐟🐦👂👆👇👈👉👍👎👓👪👽💣💰💳💻💿📋📚📟📤📥📦📪📫📬📭📷📹📺📻🔈🔍🔒🔓🕐🕑🕒🕓🕔🕕🕖🕗🕘🕙🕚🕛🕜🕝🕞🕟🕠🕡🕢🕣🕤🕥🕦🕧😐🚇🚍🚑🚔🚘🚭🚲🚹🚺])([^{tones}]|$)")).unwrap()
    });
    let chars: Vec<_> = emoji.chars().filter(|char| *char != '\u{FE0F}').collect();
    let mut qualified = String::new();
    for (index, char) in chars.iter().enumerate() {
        qualified.push(*char);
        // The digits, # and * only in keycaps
        let keycap = chars.get(index + 1) == Some(&'\u{20E3}');
        if QUALIFIED.contains(*char) && (!char.is_ascii() || keycap) {
            qualified.push('\u{FE0F}');
        }
    }
    for modifier in [
        '\u{1F3FB}',
        '\u{1F3FC}',
        '\u{1F3FD}',
        '\u{1F3FE}',
        '\u{1F3FF}',
        '\u{FE0E}',
    ] {
        qualified = qualified.replace(&format!("\u{FE0F}{modifier}"), &modifier.to_string());
    }
    DEFAULT
        .replace_all(&qualified, "${1}${2}\u{FE0F}${3}")
        .into_owned()
}

/// exfmt.Pluralizable
fn plural(count: i64, unit: &str) -> String {
    match count {
        1 => format!("1 {unit}"),
        _ => format!("{count} {unit}s"),
    }
}

/// Whether a name is only a phone number.
fn is_number(name: &str) -> bool {
    name.strip_prefix('+')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// A duration as bridgev2's DisappearingMessageNotice has it.
fn duration(seconds: i64) -> String {
    let mut left = seconds;
    let mut parts = Vec::new();
    for (unit, name) in [
        (86400, "day"),
        (3600, "hour"),
        (60, "minute"),
        (1, "second"),
    ] {
        let value = left / unit;
        left %= unit;
        if value > 0 {
            parts.push(plural(value, name));
        }
    }
    match parts.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => "now".into(),
    }
}

/// An ID like those that Matrix gives events and rooms.
fn matrix_id(sigil: char, of: &str) -> String {
    format!("{sigil}{}", URL_SAFE_NO_PAD.encode(Sha256::digest(of)))
}

struct Event {
    room: String,
    sender: String,
    /// The sender's name, if the archive doesn't know it.
    name: String,
    kind: &'static str,
    content: Value,
}

/// A reaction or vote as the import would send it.
struct Responded<'a> {
    chat: i64,
    key: &'a str,
    time: i64,
    event: Event,
    /// The archived one from the bridge.
    archived: Option<String>,
}

struct Import<'a> {
    archive: &'a Archive,
    /// Where the import keeps files. None when comparing.
    files: Option<&'a Files>,
    /// The files of the attachments that the import has, by their SHA-256 in
    /// base64.
    local: HashMap<String, PathBuf>,
    backup: &'a Backup,
    bridge: &'a Bridge,
    /// The MXID that the bridge sends the user's own messages with.
    own: String,
    /// The user's own LID.
    own_lid: String,
    /// What the oldest bridged message of each chat and sender shows: the
    /// chats' rooms, and the senders' MXIDs, by their rows. Empty when
    /// comparing, which tests the rules.
    rooms: HashMap<i64, String>,
    senders: HashMap<i64, String>,
    /// The events of the imported messages, by their chats and key IDs.
    imported: HashMap<(i64, String), Sent>,
}

impl<'a> Import<'a> {
    fn new(
        archive: &'a Archive,
        files: Option<&'a Files>,
        backup: &'a Backup,
        bridge: &'a Bridge,
    ) -> Result<Self> {
        let own = backup
            .messages
            .iter()
            .filter(|message| message.from_me)
            .find_map(|message| bridge.messages.get(&message.key)?.first())
            .context("none of the user's own messages are bridged")?
            .sender
            .clone();
        let own_lid = bridge
            .ghost_id(&own)
            .and_then(|own| own.strip_prefix("lid-"))
            .with_context(|| format!("the user's own messages come from {own}, not a LID"))?
            .to_owned();
        Ok(Self {
            archive,
            files,
            local: HashMap::new(),
            backup,
            bridge,
            own,
            own_lid,
            rooms: HashMap::new(),
            senders: HashMap::new(),
            imported: HashMap::new(),
        })
    }

    /// The JID and the other one of the same user or chat, if the bridge or
    /// else the backup knows it.
    fn forms(&self, row: i64) -> Result<Vec<Jid>> {
        let jid = self.backup.jid(row)?;
        let other = match self.bridge.alternatives.get(jid) {
            Some(other) => Some(other.clone()),
            None => match self.backup.alternatives.get(&row) {
                Some(other) => Some(self.backup.jid(*other)?.clone()),
                None => None,
            },
        };
        Ok([jid.clone()].into_iter().chain(other).collect())
    }

    fn ghost(&self, jid: &Jid) -> String {
        let (prefix, suffix) = &self.bridge.ghost_mxid;
        format!("{prefix}{}{suffix}", user_id(jid))
    }

    /// The name of a WhatsApp user as the bridge shows it (its
    /// displayname_template), if the bridge or the backup knows one. The
    /// bridge names those that it knows no name of by their numbers, which
    /// the backup's names go before.
    fn name(&self, mxid: &str, row: i64) -> Result<Option<String>> {
        let forms = self.forms(row)?;
        let ghost = self
            .bridge
            .ghost_id(mxid)
            .and_then(|id| self.bridge.ghosts.get(id));
        Ok(ghost
            .filter(|name| !name.is_empty() && !is_number(name))
            .or_else(|| {
                forms
                    .iter()
                    .find_map(|jid| self.backup.names.get(&jid.string()))
            })
            .cloned()
            .or_else(|| {
                let phone = forms.iter().find(|jid| jid.server == "s.whatsapp.net");
                phone.map(|jid| format!("+{}", jid.user))
            }))
    }

    /// The MXID of the bridge's user for a WhatsApp user, as a row of `jid`.
    /// It names users by their LIDs if it knows them.
    fn user(&self, row: i64) -> Result<String> {
        if let Some(mxid) = self.senders.get(&row) {
            return Ok(mxid.clone());
        }
        let forms = self.forms(row)?;
        let lid = forms.iter().find(|jid| jid.server == "lid");
        Ok(self.ghost(lid.unwrap_or(&forms[0])))
    }

    /// The name that the bridge gives a WhatsApp user in system messages
    /// (historyName).
    fn history_name(&self, row: i64) -> Result<String> {
        let name = self.name(&self.user(row)?, row)?;
        Ok(name.unwrap_or_else(|| self.backup.jids[&row].user.clone()))
    }

    /// The room of a chat, the portal's if the bridge has one.
    fn room(&self, chat: i64) -> Result<String> {
        if let Some(room) = self.rooms.get(&chat) {
            return Ok(room.clone());
        }
        let forms = self.forms(self.backup.chats[&chat].jid)?;
        Ok(forms
            .iter()
            .find_map(|jid| self.bridge.rooms.get(&jid.string()).cloned())
            .unwrap_or_else(|| matrix_id('!', &forms[0].string())))
    }

    /// The MXID that the bridge sends a message with, and its name.
    fn sender(&self, message: &Message) -> Result<(String, String)> {
        let chat = self.backup.chats[&message.chat].jid;
        if self.backup.jid(chat)?.server == "newsletter" {
            let bot = self.bridge.bot.clone();
            let bot = bot.context("no message of the bridge's bot")?;
            return Ok((bot.clone(), bot));
        }
        if message.from_me {
            return Ok(self.own_and_name());
        }
        self.user_and_name(message.sender.unwrap_or(chat))
    }

    fn own_and_name(&self) -> (String, String) {
        let name = self.bridge.login.name.clone().unwrap_or_default();
        (self.own.clone(), name)
    }

    /// A system message as the bridge's history stubs have it, if they have
    /// it: the MXID and name of who it says changed something, or else of the
    /// user themselves, and its text. The phone keeps system messages as the
    /// user's own, and where WhatsApp has the one who did something. Where it
    /// has no one, the text names an unknown user.
    fn system(&self, message: &Message) -> Result<Option<((String, String), String)>> {
        let Some(system) = &message.system else {
            return Ok(None);
        };
        let names = |rows: &[i64]| -> Result<String> {
            let names: Vec<_> = rows
                .iter()
                .map(|row| self.history_name(*row))
                .collect::<Result<_>>()?;
            Ok(names.join(", "))
        };
        let actor = match system.action {
            // WhatsApp has no one for these.
            5 | 13 | 56 | 118 => None,
            10 => system.old_number,
            _ => message.sender,
        };
        let mut name = match actor {
            Some(row) => self.history_name(row)?,
            None => {
                let ghost = self
                    .bridge
                    .ghost_id(&self.own)
                    .and_then(|id| self.bridge.ghosts.get(id));
                ghost
                    .filter(|name| !name.is_empty())
                    .cloned()
                    .unwrap_or_else(|| self.own_lid.clone())
            }
        };
        let users = match (system.action, system.participants.as_slice()) {
            (5, _) => names(message.sender.as_slice())?,
            (_, []) => name.clone(),
            (_, participants) => names(participants)?,
        };
        // Without one, the user did it, unless the message isn't theirs, or it
        // adds, removes or promotes only the user.
        let mut about_user = matches!(system.action, 4 | 12 | 14 | 15);
        for row in &system.participants {
            about_user &= self.is_own(*row)?;
        }
        if actor.is_none() && (!message.from_me || about_user) {
            name = "Unknown user".into();
        }
        let text = message.text.clone().unwrap_or_default();
        let body = match system.action {
            1 => format!("{name} changed the group name to \"{text}\""),
            4 | 12 => format!("{name} added {users}"),
            5 | 13 => format!("{users} left"),
            6 => format!("{name} changed the group icon"),
            10 => format!("{name} changed their phone number"),
            11 if text.is_empty() => format!("{name} created the group"),
            11 => format!("{name} created the group \"{text}\""),
            14 => format!("{name} removed {users}"),
            15 => format!("{name} made {users} an admin"),
            20 => format!("{users} joined using the group's invite link"),
            27 if text.is_empty() => format!("{name} changed the group description"),
            27 => format!("{name} changed the group description to \"{text}\""),
            29 => format!(
                "{name} changed the group settings to allow only admins to edit the group info"
            ),
            30 => format!(
                "{name} changed the group settings to allow all members to edit the group info"
            ),
            32 => {
                format!("{name} changed the group settings to allow all members to send messages")
            }
            56 => match system.timer.unwrap_or_default() {
                0 => "Turned off disappearing messages".into(),
                seconds => format!(
                    "Set the disappearing message timer to {}",
                    duration(seconds)
                ),
            },
            91 | 92 => {
                format!("{name} changed the group settings to allow only admins to add members")
            }
            118 => "Pinned a message".into(),
            _ => return Ok(None),
        };
        let sender = match actor {
            Some(row) => self.user_and_name(row)?,
            None => self.own_and_name(),
        };
        Ok(Some((sender, body)))
    }

    /// Whether the bridge shows a message. It ignores system messages that it
    /// has no text for, albums that don't reply to anything, calls, the
    /// bundles of history that members share in groups, and who may share
    /// them.
    fn shown(&self, message: &Message) -> Result<bool> {
        Ok(match message.kind {
            7 => self.system(message)?.is_some(),
            99 => message.quoted.is_some(),
            90 | 112 | 117 => false,
            _ => true,
        })
    }

    /// A contact as the bridge converts it (convertContactMessage), or several
    /// (convertContactsArrayMessage).
    fn contact(&self, message: &Message) -> Result<Content> {
        let vcards = self
            .backup
            .vcards
            .get(&message.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut name = message.text.clone().unwrap_or_default();
        let vcard = match message.kind {
            4 => vcards.first().cloned().unwrap_or_default(),
            _ => {
                if name.is_empty() {
                    name = format!("{} contacts", vcards.len());
                }
                let vcards: Vec<_> = vcards.iter().map(|vcard| vcard.trim()).collect();
                vcards.join("\n")
            }
        };
        let filename = format!("{name}.vcf");
        let mut content = Content::new("m.file", filename.clone());
        content.filename = Some(filename);
        let info = json!({"mimetype": "text/vcard", "size": vcard.len()});
        content.extra.insert("info".into(), info);
        content
            .extra
            .insert("url".into(), self.store(vcard.as_bytes())?.into());
        Ok(content)
    }

    /// A poll as the bridge converts it (convertPollCreationMessage).
    fn poll(&self, message: &Message) -> Content {
        const NOTE: &str = "(This message is a poll. Please open WhatsApp to vote.)";
        let question = message.text.clone().unwrap_or_default();
        let options = self
            .backup
            .options
            .get(&message.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let list: Vec<_> = (options.iter().enumerate())
            .map(|(index, option)| format!("{}. {option}\n", index + 1))
            .collect();
        let body = format!("{question}\n\n{}\n\n{NOTE}", list.join("\n"));
        let items: String = (options.iter())
            .map(|option| format!("<li>{}</li>", text_to_html(option)))
            .collect();
        let html = format!(
            "<p>{}</p><ol>{items}</ol><p>{NOTE}</p>",
            text_to_html(&question)
        );
        let answers: Vec<_> = (options.iter())
            .map(|option| json!({"id": format!("{:x}", Sha256::digest(option)), "org.matrix.msc1767.text": option}))
            .collect();
        let selectable = message.selectable.unwrap_or_default();
        let mut content = Content::new("m.text", body.clone());
        content.html = Some(html.clone());
        content.extra = json!({
            "fi.mau.whatsapp.poll": {"option_names": options, "selectable_options_count": selectable},
            "org.matrix.msc1767.message": [
                {"mimetype": "text/html", "body": html},
                {"mimetype": "text/plain", "body": body},
            ],
            "org.matrix.msc3381.poll.start": {
                "kind": "org.matrix.msc3381.poll.disclosed",
                "max_selections": if selectable > 0 { selectable } else { options.len() as i64 },
                "question": {"org.matrix.msc1767.text": question},
                "answers": answers,
            },
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        content
    }

    fn user_and_name(&self, row: i64) -> Result<(String, String)> {
        let mxid = self.user(row)?;
        let name = self.name(&mxid, row)?;
        Ok((mxid, name.unwrap_or_else(|| "Unknown user".into())))
    }

    /// Whether a user is the one whose account it is.
    fn is_own(&self, row: i64) -> Result<bool> {
        Ok(self
            .forms(row)?
            .iter()
            .any(|jid| match jid.server.as_str() {
                "s.whatsapp.net" => jid.user == self.bridge.login.phone,
                "lid" => jid.user == self.own_lid,
                _ => false,
            }))
    }

    /// The chat and JSON of the bridged event of a message, if the archive
    /// has it.
    fn archived(&self, key: &str) -> Result<Option<(String, String)>> {
        for sent in self.bridge.messages.get(key).into_iter().flatten() {
            if let Some((chat, _, json)) = self.archive.event(&sent.event)? {
                return Ok(Some((chat, json)));
            }
        }
        Ok(None)
    }

    /// The event of a message that a message in a room replies to, if the
    /// bridge sent it, or the import.
    fn target(&self, room: &str, chat: i64, key: &str) -> Result<Option<Sent>> {
        for sent in self.bridge.messages.get(key).into_iter().flatten() {
            if self
                .archive
                .event(&sent.event)?
                .is_some_and(|(archived, _, _)| archived == room)
            {
                return Ok(Some(sent.clone()));
            }
        }
        Ok(self.imported.get(&(chat, key.to_owned())).cloned())
    }

    /// Learns the rooms and senders that the bridged messages show.
    fn learn(&mut self) -> Result<()> {
        let backup = self.backup;
        for message in &backup.messages {
            let Some((room, json)) = self.archived(&message.key)? else {
                continue;
            };
            self.rooms.entry(message.chat).or_insert(room);
            if message.kind == 0 && !message.from_me {
                let row = message.sender.unwrap_or(backup.chats[&message.chat].jid);
                let event: Value = serde_json::from_str(&json)?;
                if let Some(sender) = event["sender"].as_str() {
                    self.senders.entry(row).or_insert_with(|| sender.to_owned());
                }
            }
        }
        Ok(())
    }

    /// The message as the bridge would send it, if it can convert it yet,
    /// with its attachment if `attach` and the import has the file.
    fn convert(&self, message: &Message, attach: bool) -> Result<Option<Event>> {
        let room = self.room(message.chat)?;
        if !self.shown(message)? {
            return Ok(None);
        }
        // The history's stubs, which the bridge sends as they are.
        let stub = match (message.kind, message.call) {
            (7, _) => self.system(message)?,
            (10, Some((video, group))) => Some((
                self.sender(message)?,
                format!(
                    "Missed {}{} call",
                    if group { "group " } else { "" },
                    if video { "video" } else { "voice" }
                ),
            )),
            _ => None,
        };
        if let Some(((sender, name), body)) = stub {
            let mut content = Content::new("m.notice", body).json();
            content["com.beeper.disappearing_timer"] = json!({});
            return Ok(Some(Event {
                room,
                sender,
                name,
                kind: EVENT,
                content,
            }));
        }
        let (kind, mut content) = match message.kind {
            0 => (EVENT, {
                let text = message.text.clone().unwrap_or_default();
                let preview = message
                    .preview
                    .as_ref()
                    .and_then(|preview| preview.json(&text));
                let previews: Vec<_> = preview.into_iter().collect();
                let mut content = Content::new("m.text", text);
                content.parse_formatting();
                content
                    .extra
                    .insert("com.beeper.linkpreviews".into(), previews.into());
                content
            }),
            15 | 64 => (
                EVENT,
                Content::new(
                    "m.notice",
                    match message.revoked_by_admin || message.kind == 64 {
                        true => "This message was deleted by an admin.",
                        false => "This message was deleted.",
                    }
                    .into(),
                ),
            ),
            // View-once media
            42 | 43 => (
                EVENT,
                Content::new(
                    "m.notice",
                    format!(
                        "Failed to bridge {}, please view it on the WhatsApp app",
                        if message.kind == 42 {
                            "photo"
                        } else {
                            "video attachment"
                        }
                    ),
                ),
            ),
            1 | 2 | 3 | 9 | 13 | 20 => self.attachment(message, attach)?,
            4 | 14 => (EVENT, self.contact(message)?),
            5 | 16 => (EVENT, location(message)),
            66 => (EVENT, self.poll(message)),
            99 => (EVENT, album(message)),
            _ => return Ok(None),
        };
        for row in self.backup.mentions.get(&message.id).into_iter().flatten() {
            let jid = self.backup.jid(*row)?;
            let ghost = self.bridge.ghosts.get(&user_id(jid)).cloned();
            let login = &self.bridge.login;
            let (mxid, name) = match self.is_own(*row)? {
                true => (login.mxid.clone(), login.name.clone().or(ghost)),
                false => (self.ghost(jid), ghost),
            };
            content.mention(&jid.user, &mxid, &name.unwrap_or_default());
        }
        if message.forwarded {
            content.forwarded();
        }
        let reply = match &message.quoted {
            Some(key) => self.target(&room, message.chat, key)?,
            None => None,
        };
        if let Some(reply) = &reply
            && !content.mentions.contains(&reply.sender)
        {
            content.mentions.push(reply.sender.clone());
        }
        let mut content = content.json();
        content["com.beeper.disappearing_timer"] = match message.timer {
            Some(seconds) => json!({"type": "after_send", "timer": seconds * 1000}),
            None => json!({}),
        };
        if let Some(reply) = reply {
            content["m.relates_to"] = json!({"m.in_reply_to": {"event_id": reply.event}});
        }
        let (sender, name) = self.sender(message)?;
        Ok(Some(Event {
            room,
            sender,
            name,
            kind,
            content,
        }))
    }

    /// An attachment as the bridge converts it (convertMediaMessage), with its
    /// file if `attach` and the import has it, else as the notice that the bridge sends when
    /// WhatsApp no longer has it.
    fn attachment(&self, message: &Message, attach: bool) -> Result<(&'static str, Content)> {
        let media = message.media.as_ref();
        let get = |field: fn(&Media) -> Option<i64>| media.and_then(field).unwrap_or_default();
        let mimetype = media.and_then(|media| media.mimetype.clone());
        // The phone leaves out what most photos have.
        let mimetype = match (mimetype, message.kind) {
            (Some(mimetype), _) if !mimetype.is_empty() => mimetype,
            (_, 1) => "image/jpeg".into(),
            _ => String::new(),
        };
        let extension = extension(&mimetype);
        let (msgtype, description, filename, keys) = match message.kind {
            1 => ("m.image", "photo", format!("image{extension}"), "Image"),
            2 if message.voice => (
                "m.audio",
                "voice message",
                format!("Voice message{extension}"),
                "Audio",
            ),
            2 => (
                "m.audio",
                "audio attachment",
                format!("audio{extension}"),
                "Audio",
            ),
            3 | 13 => (
                "m.video",
                "video attachment",
                format!("video{extension}"),
                "Video",
            ),
            9 => (
                "m.file",
                "file attachment",
                media
                    .and_then(|media| media.name.clone())
                    .unwrap_or_default(),
                "Document",
            ),
            _ => ("", "sticker", format!("sticker{extension}"), "Image"),
        };
        let event = match message.kind {
            20 => "m.sticker",
            _ => EVENT,
        };
        // prepareMediaMessage
        let mut info = Map::new();
        if matches!(message.kind, 1 | 3 | 13 | 20) {
            let (mut width, mut height) = (get(|media| media.width), get(|media| media.height));
            // fixStickerDimensions
            if message.kind == 20 {
                (width, height) = match width.cmp(&height) {
                    Ordering::Equal => (STICKER, STICKER),
                    Ordering::Greater => (STICKER, height * STICKER / width),
                    Ordering::Less => (width * STICKER / height, STICKER),
                };
            }
            info.insert("w".into(), width.into());
            info.insert("h".into(), height.into());
        }
        let duration = get(|media| media.duration) * 1000;
        if matches!(message.kind, 2 | 3 | 13) {
            info.insert("duration".into(), duration.into());
        }
        info.insert("mimetype".into(), mimetype.as_str().into());
        info.insert("size".into(), get(|media| media.size).into());
        info.retain(|_, value| value != &json!(0) && value != &json!(""));
        let caption = match message.kind {
            2 | 20 => None,
            9 => media.and_then(|media| media.caption.clone()),
            _ => message.text.clone(),
        };
        let mut prepared = Content::new(msgtype, caption.unwrap_or_default());
        prepared.filename = Some(filename).filter(|name| !name.is_empty());
        prepared.extra.insert("info".into(), info.into());
        if message.kind == 2 {
            let waveform = media
                .and_then(|media| media.waveform.clone())
                .unwrap_or_default();
            prepared.extra.insert(
                "org.matrix.msc1767.audio".into(),
                json!({"duration": duration, "waveform": waveform}),
            );
            if message.voice {
                prepared
                    .extra
                    .insert("org.matrix.msc3245.voice".into(), json!({}));
            }
        }
        let mut extra = Map::new();
        if message.kind == 13 {
            for flag in ["gif", "loop", "autoplay", "hide_controls", "no_audio"] {
                extra.insert(format!("fi.mau.{flag}"), true.into());
            }
        }
        if prepared
            .filename
            .as_ref()
            .is_some_and(|name| *name != prepared.body)
        {
            prepared.parse_formatting();
        }
        if let Some(data) = attach.then(|| self.file(media)).transpose()?.flatten() {
            // reuploadWhatsAppAttachment
            if let Some(Value::Object(info)) = prepared.extra.get_mut("info") {
                if message.kind == 20 && mimetype == "image/webp" {
                    sticker(&data, &mut prepared.body, info);
                }
                info.extend(extra);
            }
            if message.kind == 20 {
                prepared.filename = None;
            }
            prepared
                .extra
                .insert("url".into(), self.store(&data)?.into());
            return Ok((event, prepared));
        }
        // makeMediaFailure, for media that WhatsApp no longer has
        let base64 = |value: Option<&[u8]>| value.map(|value| STANDARD.encode(value));
        let mut keys = json!({
            "key": base64(media.and_then(|media| media.key.as_deref())),
            "length": get(|media| media.size),
            "type": format!("WhatsApp {keys} Keys"),
            "sha256": media.and_then(|media| media.sha256.clone()),
            "enc_sha256": media.and_then(|media| media.enc_sha256.clone()),
        });
        if !mimetype.is_empty() {
            keys["mime_type"] = mimetype.into();
        }
        let mut failed = json!({
            "type": event,
            "content": prepared.fields(),
            "extra": {"info": extra},
            "type_description": description,
            "whatsapp_media": keys,
        });
        let mentions = self.backup.mentions.get(&message.id).into_iter().flatten();
        let mentioned: Vec<_> = mentions
            .map(|row| Ok(self.backup.jid(*row)?.string()))
            .collect::<Result<_>>()?;
        if !mentioned.is_empty() {
            failed["mentioned_jid"] = mentioned.into();
        }
        let mut notice = Content::new(
            "m.notice",
            format!(
                "Old {description}. Media will be requested from your phone automatically soon."
            ),
        );
        notice.extra.insert(FAILED.into(), failed);
        if let Some(html) = prepared.html.filter(|html| !html.is_empty()) {
            notice.ensure_html();
            notice.html = notice.html.map(|notice| format!("{notice}<br><br>{html}"));
            notice.body = format!("{}\n\n{}", notice.body, prepared.body);
        } else if !prepared.body.is_empty()
            && prepared.filename.is_some_and(|name| name != prepared.body)
        {
            notice.body = format!("{}\n\n{}", notice.body, prepared.body);
        }
        Ok((EVENT, notice))
    }

    /// An attachment's file, if the import has it.
    fn file(&self, media: Option<&Media>) -> Result<Option<Vec<u8>>> {
        let path = media
            .and_then(|media| media.sha256.as_ref())
            .and_then(|hash| self.local.get(hash));
        Ok(path.map(fs::read).transpose()?)
    }

    /// The archived edit of an event with an attachment that the bridge got
    /// from the phone after all, if there is one.
    fn retried(&self, event: &str) -> Result<Option<String>> {
        for edit in self.archive.edits(event)? {
            let json: Value = serde_json::from_str(&edit)?;
            if json["content"]["m.new_content"].get("url").is_some() {
                return Ok(Some(edit));
            }
        }
        Ok(None)
    }

    /// Keeps a file and gives its URL, or none when comparing, where the
    /// archived one stands in.
    fn store(&self, data: &[u8]) -> Result<String> {
        self.files
            .map_or(Ok(String::new()), |files| files.store(data))
    }

    /// The messages, the oldest first, with the times in milliseconds that
    /// the bridge gives them. Its history sync makes each message of a chat no
    /// newer than the next one that it shows, as WhatsApp has some messages
    /// far in the future.
    fn messages(&self) -> Result<Vec<(i64, &'a Message)>> {
        let mut messages: Vec<_> = self.backup.messages.iter().collect();
        messages.sort_by_key(|message| (message.chat, Reverse(message.sort)));
        let mut newer = None;
        let mut timed = Vec::new();
        for message in messages {
            let mut time = message.time / 1000 * 1000;
            if let Some((chat, newer)) = newer
                && chat == message.chat
            {
                time = time.min(newer);
            }
            if self.shown(message)? {
                newer = Some((message.chat, time));
            }
            timed.push((time, message));
        }
        timed.sort_by_key(|(time, message)| (*time, message.sort));
        Ok(timed)
    }

    /// The reactions and votes as the bridge sends them from the history
    /// (convertHistorySyncMessage, historySyncResponses), on the messages that
    /// the bridge or the import sent, with their chats, key IDs and times, and
    /// the archived ones.
    fn responses(&self, messages: &[(i64, &Message)]) -> Result<Vec<Responded<'a>>> {
        let messages: HashMap<_, _> = messages
            .iter()
            .map(|(time, message)| (message.id, (*time, *message)))
            .collect();
        let reactions = self.archive.reactions()?;
        let mut responded = Vec::new();
        for response in &self.backup.responses {
            let Some(&(time, message)) = messages.get(&response.message) else {
                continue;
            };
            let room = self.room(message.chat)?;
            let Some(target) = self.target(&room, message.chat, &message.key)? else {
                continue;
            };
            // historySyncKeySender
            let chat = self.backup.chats[&message.chat].jid;
            let row = match response.sender {
                Some(row) => row,
                None if matches!(
                    self.backup.jid(chat)?.server.as_str(),
                    "s.whatsapp.net" | "lid" | "bot"
                ) =>
                {
                    chat
                }
                None => continue,
            };
            let own = response.from_me || self.is_own(row)?;
            let (sender, name, senders) = match own {
                true => {
                    let (sender, name) = self.own_and_name();
                    (sender.clone(), name, vec![sender])
                }
                false => {
                    let sender = self.ghost(self.backup.jid(row)?);
                    let name = self
                        .name(&sender, row)?
                        .unwrap_or_else(|| "Unknown user".into());
                    let forms = self.forms(row)?;
                    (
                        sender,
                        name,
                        forms.iter().map(|jid| self.ghost(jid)).collect(),
                    )
                }
            };
            let (kind, content, time, archived) = match &response.answer {
                Answer::Reaction(emoji) => (
                    "m.reaction",
                    json!({"m.relates_to": {
                        "event_id": target.event,
                        "key": variation_selectors(emoji),
                        "rel_type": "m.annotation",
                    }}),
                    match response.time {
                        0 => time + 10,
                        time => time,
                    },
                    // WhatsApp keeps one reaction of each user.
                    (senders.into_iter())
                        .find_map(|sender| reactions.get(&(target.event.clone(), sender)).cloned()),
                ),
                Answer::Vote(options) => {
                    let answers: Vec<_> = (options.iter())
                        .map(|option| format!("{:x}", Sha256::digest(option)))
                        .collect();
                    (
                        "org.matrix.msc3381.poll.response",
                        json!({
                            "body": "",
                            "com.beeper.disappearing_timer": {},
                            "m.mentions": {},
                            "m.relates_to": {"event_id": target.event, "rel_type": "m.reference"},
                            "org.matrix.msc3381.poll.response": {"answers": answers},
                        }),
                        response.time,
                        self.archived(&response.key)?.map(|(_, json)| json),
                    )
                }
            };
            responded.push(Responded {
                chat: message.chat,
                key: &response.key,
                time,
                event: Event {
                    room,
                    sender,
                    name,
                    kind,
                    content,
                },
                archived,
            });
        }
        Ok(responded)
    }

    /// The edit with which the bridge shows an attachment that it got from the
    /// phone after all (MediaRetryToMatrix), for the notice of an attachment
    /// that WhatsApp no longer had, and the attachment's file.
    fn retry(&self, notice: &Value, data: &[u8]) -> Result<Event> {
        let failed = &notice["content"][FAILED];
        let mut content = failed["content"].clone();
        merge(&mut content, &failed["extra"]);
        let mut body = content["body"].as_str().unwrap_or_default().to_owned();
        if failed["type"] == "m.sticker" {
            let info = content["info"].as_object_mut();
            if let Some(info) =
                info.filter(|info| info.get("mimetype") == Some(&"image/webp".into()))
            {
                sticker(data, &mut body, info);
            }
            // An edit can't make a sticker an image event.
            content["msgtype"] = "m.image".into();
            content
                .as_object_mut()
                .map(|content| content.remove("filename"));
        }
        content["body"] = body.into();
        content["url"] = self.store(data)?.into();
        Ok(edit(notice, content))
    }

    /// An event as the import sends it, with an ID that it makes up from the
    /// chat and the key ID.
    fn json(&self, chat: i64, key: &str, time: i64, event: &Event) -> Result<(String, Value)> {
        let chat = self.backup.jid(self.backup.chats[&chat].jid)?.string();
        let id = matrix_id('$', &format!("{chat}:{key}"));
        let json = json!({
            "event_id": id,
            "room_id": event.room,
            "sender": event.sender,
            "type": event.kind,
            "origin_server_ts": time,
            "content": event.content,
        });
        Ok((id, json))
    }

    /// Imports the messages, reactions and votes that the archive doesn't
    /// have from the bridge, in the chats' rooms, or in rooms of their own for
    /// chats that the bridge doesn't have, and the attachments that the bridge
    /// didn't get. Says how many of each kind it imported.
    fn import(&mut self) -> Result<()> {
        self.learn()?;
        let mut names = HashMap::new();
        for (chat, sender, name) in self.archive.names()? {
            if is_number(&name) {
                continue;
            }
            names.insert(sender.clone(), name.clone());
            names.insert(format!("{chat} {sender}"), name);
        }
        let mut rooms: BTreeMap<String, (i64, Vec<(String, String)>)> = BTreeMap::new();
        let mut counts: BTreeMap<String, [usize; 3]> = BTreeMap::new();
        let mut add = |chat, event: &Event, json: Value| {
            let room = format!("{} {}", event.room, event.sender);
            let name = names
                .get(&room)
                .or_else(|| names.get(&event.sender))
                .unwrap_or(&event.name)
                .clone();
            // For the edits of the sender's events, which know no name.
            names.insert(room, name.clone());
            let (_, events) = rooms
                .entry(event.room.clone())
                .or_insert((chat, Vec::new()));
            events.push((name, json.to_string()));
        };
        let messages = self.messages()?;
        let mut missing = Vec::new();
        for &(time, message) in &messages {
            let count = counts.entry(message.kind.to_string()).or_default();
            if self.archived(&message.key)?.is_some() {
                count[0] += 1;
                continue;
            }
            let Some(event) = self.convert(message, true)? else {
                count[2] += 1;
                continue;
            };
            count[1] += 1;
            let (id, json) = self.json(message.chat, &message.key, time, &event)?;
            if json["content"].get(FAILED).is_some() {
                missing.push((message, unavailable(&json)));
            }
            add(message.chat, &event, json);
            let key = (message.chat, message.key.clone());
            self.imported.insert(
                key,
                Sent {
                    event: id,
                    sender: event.sender,
                },
            );
        }
        for response in self.responses(&messages)? {
            let count = counts.entry(response.event.kind.into()).or_default();
            if response.archived.is_some() {
                count[0] += 1;
                continue;
            }
            count[1] += 1;
            let (_, json) =
                self.json(response.chat, response.key, response.time, &response.event)?;
            add(response.chat, &response.event, json);
        }
        // The attachments that the bridge didn't get, as if it requested them
        // from the phone now: of the bridged messages those that the backup
        // has, and of the imported ones that the phone no longer has them.
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
        for (message, event) in missing {
            counts.entry("unavailable attachments".into()).or_default()[1] += 1;
            let (_, json) =
                self.json(message.chat, &format!("{}:retry", message.key), now, &event)?;
            add(message.chat, &event, json);
        }
        for &(_, message) in &messages {
            let Some((_, archived)) = self.archived(&message.key)? else {
                continue;
            };
            let archived: Value = serde_json::from_str(&archived)?;
            let id = archived["event_id"].as_str().unwrap_or_default();
            if archived["content"].get(FAILED).is_none() || self.retried(id)?.is_some() {
                continue;
            }
            let Some(data) = self.file(message.media.as_ref())? else {
                continue;
            };
            counts.entry("retried attachments".into()).or_default()[1] += 1;
            let event = self.retry(&archived, &data)?;
            let (_, json) =
                self.json(message.chat, &format!("{}:retry", message.key), now, &event)?;
            add(message.chat, &event, json);
        }
        let known = self.archive.chats()?;
        for (room, (chat, events)) in &rooms {
            if !known.iter().any(|known| known.id == *room) {
                self.archive.save_chat(
                    room,
                    &self.chat_name(*chat, &names)?,
                    Some("whatsapp"),
                    false,
                )?;
            }
            let events = events.iter();
            self.archive.store(
                room,
                events.map(|(name, json)| (name.as_str(), json.as_str())),
            )?;
        }
        println!("kind: bridged, imported, not convertible yet");
        for (kind, [bridged, imported, skipped]) in counts {
            println!("{kind}: {bridged}, {imported}, {skipped}");
        }
        println!(
            "{} rooms, {} new",
            rooms.len(),
            rooms
                .keys()
                .filter(|room| !known.iter().any(|known| known.id == **room))
                .count()
        );
        Ok(())
    }

    /// The name of a chat that the bridge doesn't have: its subject, or the
    /// name of the other one.
    fn chat_name(&self, chat: i64, names: &HashMap<String, String>) -> Result<String> {
        let chat = &self.backup.chats[&chat];
        if let Some(subject) = chat.subject.as_ref().filter(|subject| !subject.is_empty()) {
            return Ok(subject.clone());
        }
        let forms = self.forms(chat.jid)?;
        let lid = forms.iter().find(|jid| jid.server == "lid");
        let mxid = self.ghost(lid.unwrap_or(&forms[0]));
        match names.get(&mxid) {
            Some(name) => Ok(name.clone()),
            None => Ok(self
                .name(&mxid, chat.jid)?
                .unwrap_or_else(|| "Unknown user".into())),
        }
    }

    /// Converts the messages that the archive has from the bridge, and prints
    /// how they differ from the archived ones, by the kind of message and what
    /// differs.
    fn compare(&self) -> Result<()> {
        let mut differences: BTreeMap<(String, String), (usize, Vec<String>)> = BTreeMap::new();
        let mut counts: BTreeMap<String, [usize; 3]> = BTreeMap::new();
        let messages = self.messages()?;
        let mut pairs = Vec::new();
        for &(time, message) in &messages {
            let count = counts.entry(message.kind.to_string()).or_default();
            let Some((_, archived)) = self.archived(&message.key)? else {
                continue;
            };
            count[0] += 1;
            let attach = serde_json::from_str::<Value>(&archived)?["content"]
                .get("url")
                .is_some();
            let Some(event) = self.convert(message, attach)? else {
                continue;
            };
            count[1] += 1;
            pairs.push((
                message.kind.to_string(),
                message.key.as_str(),
                archived,
                self.json(message.chat, &message.key, time, &event)?.1,
            ));
        }
        for response in self.responses(&messages)? {
            let Some(archived) = response.archived else {
                continue;
            };
            let count = counts.entry(response.event.kind.into()).or_default();
            count[0] += 1;
            count[1] += 1;
            let (_, ours) =
                self.json(response.chat, response.key, response.time, &response.event)?;
            pairs.push((response.event.kind.into(), response.key, archived, ours));
        }
        for &(_, message) in &messages {
            let Some((_, archived)) = self.archived(&message.key)? else {
                continue;
            };
            let archived: Value = serde_json::from_str(&archived)?;
            let id = archived["event_id"].as_str().unwrap_or_default();
            if archived["content"].get(FAILED).is_none() {
                continue;
            }
            let Some(retried) = self.retried(id)? else {
                continue;
            };
            let count = counts.entry("retried attachments".into()).or_default();
            count[0] += 1;
            let Some(data) = self.file(message.media.as_ref())? else {
                continue;
            };
            count[1] += 1;
            let time = serde_json::from_str::<Value>(&retried)?["origin_server_ts"].as_i64();
            let ours = self
                .json(
                    message.chat,
                    &message.key,
                    time.unwrap_or_default(),
                    &self.retry(&archived, &data)?,
                )?
                .1;
            pairs.push((
                "retried attachments".into(),
                message.key.as_str(),
                retried,
                ours,
            ));
        }
        for &(_, message) in &messages {
            let Some((_, archived)) = self.archived(&message.key)? else {
                continue;
            };
            let archived: Value = serde_json::from_str(&archived)?;
            if archived["content"].get(FAILED).is_none() {
                continue;
            }
            for edit in self
                .archive
                .edits(archived["event_id"].as_str().unwrap_or_default())?
            {
                let json: Value = serde_json::from_str(&edit)?;
                let body = json["content"]["m.new_content"]["body"]
                    .as_str()
                    .unwrap_or_default();
                if body.starts_with("Failed to bridge media after re-requesting it from your phone: media no longer") {
                    let time = json["origin_server_ts"].as_i64().unwrap_or_default();
                    let ours = self.json(message.chat, &message.key, time, &unavailable(&archived))?.1;
                    let count = counts.entry("unavailable attachments".into()).or_default();
                    count[0] += 1;
                    count[1] += 1;
                    pairs.push(("unavailable attachments".into(), message.key.as_str(), edit, ours));
                }
            }
        }
        for (kind, key, archived, mut ours) in pairs {
            let count = counts.entry(kind.clone()).or_default();
            let archived: Value = serde_json::from_str(&archived)?;
            // The import keeps the files itself.
            for path in ["/content/url", "/content/m.new_content/url"] {
                if let (Some(url), Some(our)) = (archived.pointer(path), ours.pointer_mut(path)) {
                    *our = url.clone();
                }
            }
            let mut found = Vec::new();
            for key in ["room_id", "sender", "type", "origin_server_ts", "content"] {
                diff(key, &archived[key], &ours[key], &mut found);
            }
            if found.is_empty() {
                count[2] += 1;
            }
            for (path, archived, ours) in found {
                let (count, examples) = differences.entry((kind.clone(), path)).or_default();
                *count += 1;
                if examples.len() < 10 {
                    examples.push(format!(
                        "{key}: archived {} ours {}",
                        shorten(&archived),
                        shorten(&ours)
                    ));
                }
            }
        }
        println!("kind: bridged, converted, equal");
        for (kind, [bridged, converted, equal]) in counts {
            println!("{kind}: {bridged}, {converted}, {equal}");
        }
        for ((kind, path), (count, examples)) in differences {
            println!("\n{kind} {path}: {count}");
            for example in examples {
                println!("  {example}");
            }
        }
        Ok(())
    }
}

/// The edit with which the bridge says that the phone no longer has an
/// attachment (makeErrorEdit), for the notice of an attachment that WhatsApp
/// no longer had.
fn unavailable(notice: &Value) -> Event {
    let media = &notice["content"][FAILED]["content"];
    let text = |key| media[key].as_str().unwrap_or_default();
    let error = "media no longer available on phone";
    let mut content = Content::new(
        "m.notice",
        format!("Failed to bridge media after re-requesting it from your phone: {error}"),
    );
    if !text("formatted_body").is_empty() {
        content.ensure_html();
        content.body = format!("{}\n\n{}", content.body, text("body"));
        content.html = content
            .html
            .map(|html| format!("{html}<br><br>{}", text("formatted_body")));
    } else if text("body") != text("filename") && !text("filename").is_empty() {
        content.body = format!("{}\n\n{}", content.body, text("body"));
    }
    edit(notice, content.json())
}

/// An edit of an event, by its sender, as the bridge sends it
/// (MessageEventContent.SetEdit).
fn edit(event: &Value, mut content: Value) -> Event {
    content["m.mentions"] = json!({});
    let mut body = content["body"].as_str().unwrap_or_default().to_owned();
    if matches!(content["msgtype"].as_str(), Some("m.text" | "m.notice")) {
        body = format!("* {body}");
    }
    if body.len() > 100 {
        // Go cuts bytes, and its JSON has a replacement for each byte of a cut
        // character.
        let mut end = 50;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body = format!(
            "{}{}[edit fallback cut…]",
            &body[..end],
            "\u{FFFD}".repeat(50 - end)
        );
    }
    let mut edit = json!({
        "msgtype": content["msgtype"],
        "body": body,
        "m.mentions": {},
        "m.relates_to": {"event_id": event["event_id"], "rel_type": "m.replace"},
    });
    for key in ["url", "filename"] {
        if let Some(value) = content.get(key) {
            edit[key] = value.clone();
        }
    }
    edit["m.new_content"] = content;
    Event {
        room: event["room_id"].as_str().unwrap_or_default().into(),
        sender: event["sender"].as_str().unwrap_or_default().into(),
        name: "Unknown user".into(),
        kind: EVENT,
        content: edit,
    }
}

/// Merges an object into another, as mautrix-go's Content does with its Raw
/// part.
fn merge(into: &mut Value, from: &Value) {
    match (into, from) {
        (Value::Object(into), Value::Object(from)) => {
            for (key, value) in from {
                merge(into.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (into, from) => *into = from.clone(),
    }
}

fn shorten(value: &Value) -> String {
    let text = value.to_string();
    match text.char_indices().nth(300) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// Collects where two JSON values differ, by path.
fn diff(path: &str, archived: &Value, ours: &Value, found: &mut Vec<(String, Value, Value)>) {
    match (archived, ours) {
        (Value::Object(archived), Value::Object(ours)) => {
            for key in archived
                .keys()
                .chain(ours.keys().filter(|key| !archived.contains_key(*key)))
            {
                let missing = Value::Null;
                diff(
                    &format!("{path}.{key}"),
                    archived.get(key).unwrap_or(&missing),
                    ours.get(key).unwrap_or(&missing),
                    found,
                );
            }
        }
        (archived, ours) if archived != ours => {
            found.push((path.to_owned(), archived.clone(), ours.clone()))
        }
        _ => {}
    }
}

/// A message's content as mautrix-go's MessageEventContent has it while the
/// bridge converts it.
struct Content {
    msgtype: &'static str,
    body: String,
    /// The formatted body, in HTML.
    html: Option<String>,
    filename: Option<String>,
    mentions: Vec<String>,
    /// What only some kinds of message have.
    extra: Map<String, Value>,
}

impl Content {
    fn new(msgtype: &'static str, body: String) -> Self {
        Self {
            msgtype,
            body,
            html: None,
            filename: None,
            mentions: Vec::new(),
            extra: Map::new(),
        }
    }

    fn media(&self) -> bool {
        matches!(
            self.msgtype,
            "m.image" | "m.video" | "m.audio" | "m.file" | "m.sticker"
        )
    }

    /// MessageConverter.parseFormatting
    fn parse_formatting(&mut self) {
        let parsed = formatting_to_html(&self.body);
        if parsed != text_to_html(&self.body) {
            self.html = Some(parsed);
        }
    }

    /// MessageEventContent.EnsureHasHTML
    fn ensure_html(&mut self) {
        if self.media() && self.filename.as_ref().is_none_or(|name| *name == self.body) {
            self.filename = Some(mem::take(&mut self.body));
        }
        if self.html.as_ref().is_none_or(String::is_empty) {
            self.html = Some(text_to_html(&self.body));
        }
    }

    /// MessageConverter.addMentions, for one user
    fn mention(&mut self, user: &str, mxid: &str, name: &str) {
        self.ensure_html();
        self.mentions.push(mxid.to_owned());
        let text = format!("@{user}");
        self.body = self.body.replace(&text, name);
        let link = format!(
            r#"<a href="https://matrix.to/#/{mxid}">{}</a>"#,
            escape(name)
        );
        self.html = self.html.as_ref().map(|html| html.replace(&text, &link));
    }

    fn forwarded(&mut self) {
        const NOTICE: &str = "<p data-mx-forwarded-notice><em>↷ Forwarded</em></p>";
        let caption = self
            .filename
            .as_ref()
            .is_some_and(|name| *name != self.body);
        if self.media() && !caption {
            self.filename = Some(mem::replace(&mut self.body, "↷ Forwarded".into()));
            self.html = Some(NOTICE.into());
        } else if self.media() || matches!(self.msgtype, "m.text" | "m.notice" | "m.emote") {
            self.ensure_html();
            self.body = format!("↷ Forwarded\n\n{}", self.body);
            self.html = Some(format!("{NOTICE}{}", self.html.take().unwrap_or_default()));
        }
    }

    /// Without the mentions, which the bridge adds later.
    fn fields(&self) -> Map<String, Value> {
        let mut content = self.extra.clone();
        if !self.msgtype.is_empty() {
            content.insert("msgtype".into(), self.msgtype.into());
        }
        content.insert("body".into(), self.body.as_str().into());
        if let Some(html) = &self.html {
            content.insert("format".into(), "org.matrix.custom.html".into());
            content.insert("formatted_body".into(), html.as_str().into());
        }
        if let Some(filename) = &self.filename {
            content.insert("filename".into(), filename.as_str().into());
        }
        content
    }

    fn json(self) -> Value {
        let mut content = self.fields();
        let mut mentions = Map::new();
        if !self.mentions.is_empty() {
            mentions.insert("user_ids".into(), self.mentions.into());
        }
        content.insert("m.mentions".into(), mentions.into());
        content.into()
    }
}

/// Go's html.EscapeString
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('\'', "&#39;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
}

/// mautrix-go's event.TextToHTML
fn text_to_html(text: &str) -> String {
    escape(text).replace('\n', "<br/>")
}

/// Go's regexps have ASCII classes, and the bridge applies them in the order
/// of a Go map, which is random.
static INLINE: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
    let regex = |pattern: &str| Regex::new(pattern).unwrap();
    [
        (
            regex(r"([\t\n\f\r >~*]|^)_(.+?)_([^a-zA-Z0-9]|$)"),
            "${1}<em>${2}</em>${3}",
        ),
        (
            regex(r"([\t\n\f\r >_~]|^)\*(.+?)\*([^a-zA-Z0-9]|$)"),
            "${1}<strong>${2}</strong>${3}",
        ),
        (
            regex(r"([\t\n\f\r >_*]|^)~(.+?)~([^a-zA-Z0-9]|$)"),
            "${1}<del>${2}</del>${3}",
        ),
        (
            regex(r"([\t\n\f\r >_*~]|^)`(.+?)`([^a-zA-Z0-9]|$)"),
            "${1}<code>${2}</code>${3}",
        ),
    ]
});

static ORDERED_ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9]{1,2})\. ").unwrap());

/// parseWASubFormattingLineToHTML
fn line_to_html(line: &str) -> String {
    let mut html = escape(line);
    for (regex, replacement) in INLINE.iter() {
        html = regex.replace_all(&html, *replacement).into_owned();
    }
    html
}

/// parseWASubFormattingToHTML
fn lines_to_html(text: &str, output: &mut String) {
    let mut ordered: i64 = -1;
    let mut bulleted = false;
    let mut quote = false;
    fn close(output: &mut String, ordered: &mut i64, bulleted: &mut bool) {
        if *ordered >= 0 {
            *ordered = -1;
            output.push_str("</ol>");
        } else if *bulleted {
            *bulleted = false;
            output.push_str("</ul>");
        }
    }
    for (index, line) in text.split('\n').enumerate() {
        if index != 0 && ordered < 0 && !bulleted && !quote {
            output.push_str("<br>");
        }
        quote = false;
        if let Some(item) = line.strip_prefix("* ").or_else(|| line.strip_prefix("- ")) {
            if ordered >= 0 {
                ordered = -1;
                output.push_str("</ol>");
            }
            if !bulleted {
                output.push_str("<ul>");
                bulleted = true;
            }
            output.push_str(&format!("<li>{}</li>", line_to_html(item)));
        } else if let Some(found) = ORDERED_ITEM.captures(line) {
            if bulleted {
                output.push_str("</ul>");
                bulleted = false;
            }
            let number = &found[1];
            let index: i64 = number.parse().unwrap_or_default();
            if ordered < 0 {
                match index {
                    1 => output.push_str("<ol>"),
                    _ => output.push_str(&format!(r#"<ol start="{number}">"#)),
                }
                ordered = index - 1;
            }
            let item = line_to_html(&line[found[0].len()..]);
            match ordered + 1 == index {
                true => output.push_str(&format!("<li>{item}</li>")),
                false => output.push_str(&format!(r#"<li value="{number}">{item}</li>"#)),
            }
            ordered = index;
        } else if let Some(quoted) = line.strip_prefix("> ") {
            close(output, &mut ordered, &mut bulleted);
            output.push_str(&format!(
                "<blockquote>{}</blockquote>",
                line_to_html(quoted)
            ));
            quote = true;
        } else {
            close(output, &mut ordered, &mut bulleted);
            output.push_str(&line_to_html(line));
        }
    }
    close(output, &mut ordered, &mut bulleted);
}

/// parseWAFormattingToHTML, without inline links
fn formatting_to_html(text: &str) -> String {
    let mut output = String::new();
    let mut at = 0;
    while let Some(start) = text[at..].find("```").map(|start| at + start) {
        let Some(mut end) = text[start + 3..].find("```").map(|end| start + 3 + end + 3) else {
            break;
        };
        // An empty block can only be one that has ``` in it.
        if text[start + 3..end - 3].trim().is_empty() {
            let Some(next) = text[end..].find("```") else {
                break;
            };
            end += next + 3;
        }
        let prefix = &text[at..start];
        let code = &text[start + 3..end - 3];
        at = end;
        if !prefix.is_empty() {
            lines_to_html(prefix, &mut output);
        }
        match code.contains('\n') {
            true => output.push_str(&format!("<pre><code>{}</code></pre>", escape(code))),
            false => output.push_str(&format!("<code>{}</code>", escape(code))),
        }
    }
    if at < text.len() {
        lines_to_html(&text[at..], &mut output);
    }
    output
}
