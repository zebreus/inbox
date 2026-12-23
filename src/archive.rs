//! Every event of the chats, in SQLite. Nothing in it is ever deleted, and
//! nothing changes but encrypted events, which their decrypted versions
//! replace. Edits, reactions, votes and redactions are events of their own,
//! which the queries apply to the messages that they belong to.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Params, params, params_from_iter, types::Value};
use serde::Serialize;
use serde_json::value::RawValue;

const SCHEMA: &str = r#"
    PRAGMA journal_mode = WAL;
    CREATE TABLE IF NOT EXISTS chats (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        network TEXT,
        deleted INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS events (
        chat TEXT NOT NULL REFERENCES chats,
        -- The sender's name then.
        sender TEXT NOT NULL,
        -- As the homeserver hands it out, decrypted.
        json TEXT NOT NULL,
        -- The rest is from the JSON, for queries.
        id TEXT NOT NULL AS (json ->> 'event_id') STORED,
        type TEXT NOT NULL AS (json ->> 'type') STORED,
        state_key TEXT AS (json ->> 'state_key') STORED,
        time INTEGER NOT NULL AS (json ->> 'origin_server_ts') STORED,
        -- What an edit, reaction, vote or redaction is about.
        target TEXT AS (coalesce(
            json ->> '$.content."m.relates_to".event_id',
            json ->> 'redacts',
            json ->> '$.content.redacts'
        )) STORED,
        relation TEXT AS (json ->> '$.content."m.relates_to".rel_type') STORED,
        -- What search looks at, as of this version of a message.
        text TEXT AS (concat_ws(' ',
            coalesce(json ->> '$.content."m.new_content".body', json ->> '$.content.body'),
            coalesce(json ->> '$.content."m.new_content".filename', json ->> '$.content.filename')
        )) STORED
    );
    CREATE UNIQUE INDEX IF NOT EXISTS events_by_id ON events (id);
    CREATE INDEX IF NOT EXISTS events_by_chat ON events (chat, time);
    CREATE INDEX IF NOT EXISTS events_by_time ON events (time);
    CREATE INDEX IF NOT EXISTS events_by_target ON events (target);
"#;

/// The events that are messages of their own: no state, and nothing that
/// belongs to another message, like edits, reactions, votes or redactions.
/// Those that were redacted before the inbox saw them lost what they belonged
/// to, so their types decide.
const MESSAGES: &str = "state_key IS NULL AND (relation IS NULL OR relation = 'm.thread')
    AND type NOT IN ('m.room.redaction', 'm.reaction',
        'org.matrix.msc3381.poll.response', 'org.matrix.msc3381.poll.end')";

/// A message's cursor, and the message with what belongs to it, as JSON.
const MESSAGE: &str = r#"rowid, json_object(
    'id', id,
    'chat', chat,
    'sender', sender,
    -- Who it is, for /people.
    'sender_id', json ->> 'sender',
    'time', time,
    'type', type,
    'content', json -> 'content',
    -- The contents that edits replaced it with, the oldest first.
    'edits', (SELECT json_group_array(edit.json -> '$.content."m.new_content"'
            ORDER BY edit.time, edit.rowid)
        FROM events AS edit WHERE edit.target = events.id AND edit.relation = 'm.replace'),
    'gone', (SELECT iif(redaction.json ->> '$.content.reason' = 'Message disappeared',
            'disappeared', 'deleted')
        FROM events AS redaction
        WHERE redaction.target = events.id AND redaction.type = 'm.room.redaction'),
    'reply_to', (SELECT json_object('sender', replied.sender, 'sender_id', replied.json ->> 'sender',
            'body', replied.json ->> '$.content.body')
        FROM events AS replied
        WHERE replied.id = events.json ->> '$.content."m.relates_to"."m.in_reply_to".event_id'),
    -- Reactions, votes and the like, unless they were taken back.
    'related', (SELECT json_group_array(json_object('sender', related.sender,
            'sender_id', related.json ->> 'sender', 'time', related.time,
            'type', related.type, 'content', related.json -> 'content')
            ORDER BY related.time, related.rowid)
        FROM events AS related
        WHERE related.target = events.id AND related.relation IN ('m.annotation', 'm.reference')
        AND NOT EXISTS (SELECT TRUE FROM events AS redaction
            WHERE redaction.target = related.id AND redaction.type = 'm.room.redaction'))
)"#;

/// Those older than the message with the cursor in ?1, if there is one.
const BEFORE: &str =
    "(?1 IS NULL OR (time, rowid) < (SELECT time, rowid FROM events WHERE rowid = ?1))";

pub struct Archive(Mutex<Connection>);

#[derive(Debug, Serialize)]
pub struct Chat {
    pub id: String,
    /// Ends with " (deleted)" once the inbox is no longer in the chat.
    pub name: String,
    /// The bridge that the chat comes from.
    pub network: Option<String>,
    /// When the last message came, in milliseconds since 1970.
    pub last: Option<i64>,
}

/// Messages as JSON, and the cursor for the messages before them, if there
/// may be any.
#[derive(Debug, Serialize)]
pub struct Page {
    pub messages: Vec<Box<RawValue>>,
    pub from: Option<i64>,
}

impl Archive {
    /// Opens the archive at a path, or ":memory:" for one that is gone when
    /// closed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self(Mutex::new(db)))
    }

    /// Each query is complete on its own, so a panic during one leaves nothing
    /// broken behind.
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a chat that the inbox is in, or that it left. The bridges only
    /// make it leave when they delete a chat, which then keeps its last name.
    pub fn save_chat(&self, id: &str, name: &str, network: Option<&str>, left: bool) -> Result<()> {
        self.db().execute(
            "INSERT INTO chats (id, name, network, deleted) VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT (id) DO UPDATE SET name = iif(?4, name, ?2), deleted = ?4",
            params![id, name, network, left],
        )?;
        Ok(())
    }

    /// An event's chat, its sender's name and its JSON.
    pub fn event(&self, id: &str) -> Result<Option<(String, String, String)>> {
        Ok(self
            .db()
            .query_row(
                "SELECT chat, sender, json FROM events WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    /// The chat, the sender's MXID and the sender's name of each event, the
    /// oldest first.
    pub fn names(&self) -> Result<Vec<(String, String, String)>> {
        Ok(self
            .db()
            .prepare("SELECT chat, json ->> 'sender', sender FROM events ORDER BY time, rowid")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?)
    }

    /// The reactions, by the events that they react to and their senders.
    pub fn reactions(&self) -> Result<HashMap<(String, String), String>> {
        Ok(self
            .db()
            .prepare(
                "SELECT target, json ->> 'sender', json FROM events
                WHERE type = 'm.reaction' AND target IS NOT NULL",
            )?
            .query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
            .collect::<Result<_, _>>()?)
    }

    /// The edits of an event, the oldest first.
    pub fn edits(&self, event: &str) -> Result<Vec<String>> {
        Ok(self
            .db()
            .prepare(
                "SELECT json FROM events WHERE target = ?1 AND relation = 'm.replace'
                ORDER BY time, rowid",
            )?
            .query_map([event], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn contains(&self, event: &str) -> Result<bool> {
        Ok(self.db().query_row(
            "SELECT EXISTS (SELECT TRUE FROM events WHERE id = ?1)",
            [event],
            |row| row.get(0),
        )?)
    }

    /// Stores events of a chat, each with its sender's name, the oldest first.
    /// It stores all or none of them, and skips those that it has.
    pub fn store<'a>(
        &self,
        chat: &str,
        events: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let mut db = self.db();
        let transaction = db.transaction()?;
        for (sender, json) in events {
            transaction.execute(
                "INSERT OR IGNORE INTO events (chat, sender, json) VALUES (?1, ?2, ?3)",
                params![chat, sender, json],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// The chat's events that are still encrypted.
    pub fn encrypted(&self, chat: &str) -> Result<Vec<String>> {
        Ok(self
            .db()
            .prepare(
                "SELECT json FROM events WHERE chat = ?1 AND type = 'm.room.encrypted'
                AND json -> '$.content.ciphertext' IS NOT NULL",
            )?
            .query_map([chat], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Replaces a stored event with its decrypted version.
    pub fn decrypted(&self, json: &str) -> Result<()> {
        self.db().execute(
            "UPDATE events SET json = ?1 WHERE id = ?1 ->> 'event_id'",
            [json],
        )?;
        Ok(())
    }

    /// The chats, the one with the latest message first.
    pub fn chats(&self) -> Result<Vec<Chat>> {
        Ok(self
            .db()
            .prepare(&format!(
                "SELECT id, name || iif(deleted, ' (deleted)', ''), network,
                    (SELECT time FROM events WHERE chat = chats.id AND {MESSAGES}
                    ORDER BY time DESC LIMIT 1) AS last
                FROM chats WHERE EXISTS (SELECT 1 FROM events WHERE chat = chats.id)
                ORDER BY last DESC"
            ))?
            .query_map([], |row| {
                Ok(Chat {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    network: row.get(2)?,
                    last: row.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    /// The last messages of a chat before the cursor, the oldest first, if the
    /// archive knows the chat.
    pub fn messages(&self, chat: &str, limit: u16, from: Option<i64>) -> Result<Option<Page>> {
        let db = self.db();
        let known: bool = db.query_row(
            "SELECT EXISTS (SELECT TRUE FROM chats WHERE id = ?1)",
            [chat],
            |row| row.get(0),
        )?;
        if !known {
            return Ok(None);
        }
        let mut page = page(
            &db,
            &format!(
                "SELECT {MESSAGE} FROM events WHERE chat = ?2 AND {MESSAGES} AND {BEFORE}
                ORDER BY time DESC, rowid DESC LIMIT ?3"
            ),
            params![from, chat, limit],
            limit,
        )?;
        page.messages.reverse();
        Ok(Some(page))
    }

    /// The messages of all chats before the cursor that have all of these
    /// words in their text or file name, in any of their versions, the latest
    /// first. The case of letters other than ASCII ones counts.
    pub fn search(&self, words: &str, limit: u16, from: Option<i64>) -> Result<Page> {
        let mut values = vec![Value::from(from), Value::from(limit)];
        values.extend(words.split_whitespace().map(|word| {
            let escaped = word
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            Value::from(format!("%{escaped}%"))
        }));
        let matching: String = (3..=values.len())
            .map(|index| format!(" AND text LIKE ?{index} ESCAPE '\\'"))
            .collect();
        page(
            &self.db(),
            &format!(
                "SELECT {MESSAGE} FROM events WHERE {MESSAGES} AND {BEFORE}
                AND id IN (SELECT iif(relation = 'm.replace', target, id) FROM events
                    WHERE TRUE{matching})
                ORDER BY time DESC, rowid DESC LIMIT ?2"
            ),
            params_from_iter(values),
            limit,
        )
    }

    /// The content of an event, as of its latest edit.
    pub fn content(&self, event: &str) -> Result<Option<String>> {
        Ok(self
            .db()
            .query_row(
                r#"SELECT coalesce(
                    (SELECT edit.json -> '$.content."m.new_content"' FROM events AS edit
                    WHERE edit.target = events.id AND edit.relation = 'm.replace'
                    ORDER BY edit.time DESC, edit.rowid DESC LIMIT 1),
                    json -> 'content')
                FROM events WHERE id = ?1"#,
                [event],
                |row| row.get(0),
            )
            .optional()?)
    }
}

/// The messages that a query with MESSAGE selects, and the cursor of the last
/// one if the page is full.
fn page(db: &Connection, query: &str, values: impl Params, limit: u16) -> Result<Page> {
    let rows = db
        .prepare(query)?
        .query_map(values, |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let from = rows
        .last()
        .filter(|_| rows.len() == usize::from(limit))
        .map(|(cursor, _)| *cursor);
    let messages = rows
        .into_iter()
        .map(|(_, message)| RawValue::from_string(message))
        .collect::<Result<_, _>>()?;
    Ok(Page { messages, from })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const CHAT: &str = "!chat";

    /// An archive with the chat and these events, from Alice.
    fn archive(events: &[Value]) -> Archive {
        let archive = Archive::open(":memory:").unwrap();
        archive
            .save_chat(CHAT, "Chat", Some("signal"), false)
            .unwrap();
        store(&archive, events);
        archive
    }

    fn store(archive: &Archive, events: &[Value]) {
        let events: Vec<_> = events.iter().map(Value::to_string).collect();
        archive
            .store(CHAT, events.iter().map(|json| ("Alice", json.as_str())))
            .unwrap();
    }

    /// An event with the ID $ followed by the name.
    fn event(name: &str, time: i64, kind: &str, content: Value) -> Value {
        json!({
            "event_id": format!("${name}"),
            "sender": "@alice:example.org",
            "origin_server_ts": time,
            "type": kind,
            "content": content,
        })
    }

    fn text(name: &str, time: i64, body: &str) -> Value {
        event(
            name,
            time,
            "m.room.message",
            json!({"msgtype": "m.text", "body": body}),
        )
    }

    fn relation(kind: &str, to: &str) -> Value {
        json!({"rel_type": kind, "event_id": format!("${to}")})
    }

    fn edit(name: &str, time: i64, of: &str, body: &str) -> Value {
        event(
            name,
            time,
            "m.room.message",
            json!({
                "msgtype": "m.text",
                "body": format!("* {body}"),
                "m.new_content": {"msgtype": "m.text", "body": body},
                "m.relates_to": relation("m.replace", of),
            }),
        )
    }

    fn reaction(name: &str, time: i64, to: &str, key: &str) -> Value {
        let mut relation = relation("m.annotation", to);
        relation["key"] = key.into();
        event(name, time, "m.reaction", json!({"m.relates_to": relation}))
    }

    fn redaction(name: &str, time: i64, of: &str, reason: &str) -> Value {
        let content = json!({"redacts": format!("${of}"), "reason": reason});
        event(name, time, "m.room.redaction", content)
    }

    fn json(page: Page) -> Vec<Value> {
        let messages = page.messages.iter();
        messages
            .map(|message| serde_json::from_str(message.get()).unwrap())
            .collect()
    }

    fn messages(archive: &Archive) -> Vec<Value> {
        json(archive.messages(CHAT, 50, None).unwrap().unwrap())
    }

    fn found(archive: &Archive, words: &str) -> Vec<Value> {
        let found = json(archive.search(words, 50, None).unwrap());
        found
            .into_iter()
            .map(|message| message["id"].clone())
            .collect()
    }

    #[test]
    fn edits_keep_every_version() {
        let archive = archive(&[
            text("a", 1, "helo"),
            edit("b", 2, "a", "hello"),
            edit("c", 3, "a", "hello!"),
        ]);
        let messages = messages(&archive);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"]["body"], "helo");
        assert_eq!(messages[0]["sender_id"], "@alice:example.org");
        let edits = messages[0]["edits"].as_array().unwrap();
        let bodies: Vec<_> = edits.iter().map(|edit| edit["body"].as_str()).collect();
        assert_eq!(bodies, [Some("hello"), Some("hello!")]);
        let content: Value =
            serde_json::from_str(&archive.content("$a").unwrap().unwrap()).unwrap();
        assert_eq!(content["body"], "hello!");
    }

    #[test]
    fn deleted_messages_stay() {
        let archive = archive(&[
            text("a", 1, "deleted"),
            text("b", 2, "disappeared"),
            redaction("c", 3, "a", "Deleted by sender"),
            redaction("d", 4, "b", "Message disappeared"),
        ]);
        let messages = messages(&archive);
        assert_eq!(messages.len(), 2);
        for message in messages {
            assert_eq!(message["content"]["body"], message["gone"]);
        }
    }

    #[test]
    fn taken_back_reactions_are_left_out() {
        let archive = archive(&[
            text("a", 1, "hi"),
            reaction("b", 2, "a", "👍"),
            reaction("c", 3, "a", "❤️"),
            redaction("d", 4, "c", ""),
            // Redacted before the inbox saw it: nothing tells what it was about.
            event("e", 5, "m.reaction", json!({})),
        ]);
        let messages = messages(&archive);
        assert_eq!(messages.len(), 1);
        let related = messages[0]["related"].as_array().unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0]["content"]["m.relates_to"]["key"], "👍");
        assert_eq!(related[0]["sender_id"], "@alice:example.org");
    }

    #[test]
    fn replies_show_what_they_answer() {
        let reply = json!({
            "msgtype": "m.text",
            "body": "fine",
            "m.relates_to": {"m.in_reply_to": {"event_id": "$a"}},
        });
        let archive = archive(&[
            text("a", 1, "how are you?"),
            event("b", 2, "m.room.message", reply),
        ]);
        let messages = messages(&archive);
        assert_eq!(messages[0]["reply_to"], Value::Null);
        let reply_to = json!({
            "sender": "Alice",
            "sender_id": "@alice:example.org",
            "body": "how are you?",
        });
        assert_eq!(messages[1]["reply_to"], reply_to);
    }

    #[test]
    fn threads_are_messages_but_state_is_not() {
        let mut member = event("b", 2, "m.room.member", json!({"membership": "join"}));
        member["state_key"] = "@alice:example.org".into();
        let mut in_thread = text("c", 3, "in a thread");
        in_thread["content"]["m.relates_to"] = relation("m.thread", "a");
        let archive = archive(&[text("a", 1, "root"), member, in_thread]);
        let ids: Vec<_> = messages(&archive)
            .into_iter()
            .map(|m| m["id"].clone())
            .collect();
        assert_eq!(ids, ["$a", "$c"]);
    }

    #[test]
    fn pages_go_back_from_the_latest() {
        let archive = archive(&[
            text("a", 1, "first"),
            text("b", 2, "second"),
            text("c", 2, "third, as fast"),
            text("d", 3, "fourth"),
        ]);
        let mut ids = Vec::new();
        let mut from = None;
        loop {
            let page = archive.messages(CHAT, 3, from).unwrap().unwrap();
            from = page.from;
            let page: Vec<_> = json(page).into_iter().map(|m| m["id"].clone()).collect();
            ids.push(page);
            if from.is_none() {
                break;
            }
        }
        assert_eq!(ids, [vec!["$b", "$c", "$d"], vec!["$a"]]);
    }

    #[test]
    fn search_finds_every_version_and_file_names() {
        let file = json!({"msgtype": "m.file", "body": "the report", "filename": "100%_done.pdf"});
        let archive = archive(&[
            text("a", 1, "lunch at noon"),
            edit("b", 2, "a", "Lunch at one"),
            event("c", 3, "m.room.message", file),
            text("d", 4, "100 percent done"),
        ]);
        assert_eq!(found(&archive, "noon"), ["$a"]);
        assert_eq!(found(&archive, "LUNCH one"), ["$a"]);
        assert_eq!(found(&archive, "100%_"), ["$c"]);
        assert_eq!(found(&archive, "done"), ["$d", "$c"]);
        assert!(found(&archive, "lunch done").is_empty());
    }

    #[test]
    fn storing_again_changes_nothing() {
        let events = [text("a", 1, "once")];
        let archive = archive(&events);
        store(&archive, &events);
        assert_eq!(messages(&archive).len(), 1);
        assert!(archive.contains("$a").unwrap());
        assert!(!archive.contains("$b").unwrap());
    }

    #[test]
    fn deleted_chats_keep_their_names() {
        let archive = archive(&[text("a", 1, "older")]);
        archive.save_chat("!empty", "Empty", None, true).unwrap();
        archive.save_chat("!newer", "Newer", None, false).unwrap();
        archive
            .store("!newer", [("Bob", &*text("b", 2, "newer").to_string())])
            .unwrap();
        archive
            .save_chat("!newer", "Empty room", None, true)
            .unwrap();
        let chats = archive.chats().unwrap();
        let names: Vec<_> = chats.iter().map(|chat| chat.name.as_str()).collect();
        assert_eq!(names, ["Newer (deleted)", "Chat"]);
        assert_eq!(chats[1].last, Some(1));
        assert!(archive.messages("!unknown", 50, None).unwrap().is_none());
    }

    #[test]
    fn decrypted_events_replace_encrypted_ones() {
        let encrypted = json!({"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "…"});
        let archive = archive(&[event("a", 1, "m.room.encrypted", encrypted)]);
        assert_eq!(archive.encrypted(CHAT).unwrap().len(), 1);
        archive
            .decrypted(&text("a", 1, "readable").to_string())
            .unwrap();
        assert!(archive.encrypted(CHAT).unwrap().is_empty());
        assert_eq!(messages(&archive)[0]["content"]["body"], "readable");
    }
}
