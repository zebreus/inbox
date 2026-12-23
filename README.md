# inbox

The inbox archives every chat that Matrix bridges deliver to one Matrix user, and serves the chats read-only over an HTTP API. It is made for an assistant like [Hermes](https://github.com/NousResearch/hermes-agent), which can then read your Signal or WhatsApp chats without being able to send. A small web page links your accounts through the bridges. The page can also connect your own Matrix accounts, whose chats the inbox then archives too.

The bridges are [mautrix](https://docs.mau.fi/bridges/) bridges (bridgev2), like mautrix-whatsapp and mautrix-signal. They put each chat in a Matrix room with the inbox's user. The inbox joins these rooms, stores their events in SQLite, and decrypts them with [matrix-sdk](https://github.com/matrix-org/matrix-rust-sdk).

## No message is lost

The archive only adds events. It never deletes or changes a stored event, except that a decrypted event replaces its encrypted version.

- **Edits**: the API shows the first version of a message and all later versions.
- **Deleted and disappearing messages**: the bridges redact them in Matrix. The archive keeps the message and marks it `deleted` or `disappeared`. If a message was already redacted when the inbox first saw it, the inbox gets the content from the homeserver through [MSC2815](https://github.com/matrix-org/matrix-spec-proposals/pull/2815).
- **Reactions and poll votes**: the API shows them with their message. When someone takes a reaction or vote back, the API stops showing it.
- **Deleted chats**: when a bridge deletes a chat, it removes the inbox from the room. The archive keeps the chat and adds " (deleted)" to its name.
- **Encrypted events**: the inbox decrypts events when their keys arrive, also if the keys arrive later than the events.
- **Downtime**: when the inbox starts, it gets everything that the chats received while it was stopped.

The inbox can only keep what the bridges send to Matrix. For example, mautrix-whatsapp sends only the start of a live location, and the history that the bridges backfill can be incomplete. For WhatsApp, a backup of the phone can add the rest: see [WhatsApp backups](#whatsapp-backups).

## WhatsApp backups

WhatsApp gives mautrix-whatsapp only a part of the history that the phone has. `inbox import-whatsapp` adds the rest from a backup of the phone. It needs the backup's `msgstore.db` and `wa.db`, decrypted, and the `WhatsApp` folder that contains `Media`. It also needs the bridge's database, which tells it which messages Matrix has already, the rooms of the chats, and the names of the people.

```sh
systemctl stop inbox
STATE_DIRECTORY=/var/lib/inbox inbox import-whatsapp msgstore.db wa.db WhatsApp mautrix-whatsapp.db
systemctl start inbox
```

The import adds the messages, reactions and poll votes that the archive doesn't have. It writes them as the events that mautrix-whatsapp would send, with event IDs of its own. Chats that the bridge doesn't have get rooms of their own in the archive. The inbox keeps the files of these messages in `files` in its state directory. Their messages point to them with `inbox://` URLs, and `/api/files` serves them.

For bridged messages whose file the bridge didn't get, the import adds the file from the backup as an edit, as the bridge does when the phone sends the file again. For imported messages whose file the backup doesn't have, it adds the edit that says that the phone no longer has the file. When the import runs again, it adds nothing twice.

With `--compare` before the paths, the import doesn't change the archive. It converts the messages that the bridge delivered, and shows how they differ from the archived events.

## Homeserver

To get the content of messages that were redacted before the inbox saw them, the inbox needs [Synapse](https://github.com/element-hq/synapse) with this configuration:

```yaml
experimental_features:
  # Lets admins read redacted events.
  msc2815_enabled: true
# How long Synapse keeps the content of redacted events. The default is 7 days.
# null keeps it forever. The NixOS module drops null values: use a long
# period like 1000y there.
redaction_retention_period: null
```

The inbox's user must also be a server admin, because MSC2815 shows redacted content only to admins. Without this, the inbox works with any homeserver, but it cannot get the content of messages that were redacted before it saw them.

## Bridges

Give the inbox's user the `user` permission on each bridge. The inbox uses the bridges' provisioning APIs, with its Matrix access token, to link and unlink accounts. The provisioning API is at `/_matrix/provision` on the bridge's appservice address. A reverse proxy can make it available at another URL.

### People

`/api/people/{id}` shows what someone shows of themselves on their network now: their name and picture, their phone number and the like, and what they say about themselves. The `id` is the `sender_id` of their messages. The inbox reads it from the profile that the bridge gives their Matrix user. Name and picture are always there. For the rest, set this in the bridges' configuration:

```yaml
bridge:
  phone_numbers_in_profile: true
matrix:
  ghost_extra_profile_info: true
```

What people say about themselves is only in the profiles with the bridges of [zebreus/mautrix-signal](https://github.com/zebreus/mautrix-signal) and [zebreus/mautrix-whatsapp](https://github.com/zebreus/mautrix-whatsapp), in the profile fields `us.zebre.about` and `us.zebre.about_emoji`.

Without more configuration, Synapse shows these profiles to everyone who asks, also to other servers and to clients that aren't logged in. Set `require_auth_for_profile_requests: true`, or `limit_profile_requests_to_users_who_share_rooms: true` if others have accounts on the server. To keep the profiles from other servers, block `/_matrix/federation/v1/query/profile` for the bridges' users in the reverse proxy, or set `allow_profile_lookup_over_federation: false`.

### Matrix IDs

The inbox identifies a bridge's users by their Matrix IDs. Each ID must start with the bridge's name, for example `@whatsapp_4915…` or `@whatsappbot` for the bridge `whatsapp`, and must be on the inbox's homeserver. These are the mautrix defaults. The inbox joins only the rooms that these users invite it to.

## Matrix accounts

The page connects a Matrix account with its homeserver URL, user ID and password. The inbox logs in as a new session called `inbox`, and does not keep the password. It archives all of the account's rooms with their full history, like the bridges' chats, but it does not join the rooms that the account is invited to.

To read encrypted rooms, verify the session: press **Verify with emoji**, accept the request in another session of the account, for example in Element, and compare the emoji. After the verification, the other session shares the key of the account's key backup, and the inbox gets the keys of older messages from the backup. The other session also shares the account's cross-signing keys, because matrix-sdk asks for all secrets after a verification. Someone with the state directory can thus verify sessions as the account.

**Disconnect** logs the session out and deletes its keys. The archive keeps the chats.

## NixOS

The flake has an overlay with the packages `inbox` and `inbox-hermes-skill`, and a NixOS module, which uses `pkgs.inbox`:

```nix
{
  inputs.inbox = {
    url = "github:zebreus/inbox";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, inbox, ... }: {
    nixosConfigurations.example = nixpkgs.lib.nixosSystem {
      modules = [
        inbox.nixosModules.default
        {
          nixpkgs.overlays = [ inbox.overlays.default ];
          services.inbox = {
            enable = true;
            homeserver = "https://matrix.example.org";
            userId = "@inbox:example.org";
            bridges = {
              signal = "https://matrix.example.org/_matrix/provision/signal";
              whatsapp = "https://matrix.example.org/_matrix/provision/whatsapp";
            };
            passwordFile = "/run/secrets/inbox-password";
            pagePasswordHashFile = "/run/secrets/inbox-page-password-hash";
            # INBOX_TOKEN=…
            environmentFile = "/run/secrets/inbox-environment";
          };
        }
      ];
    };
  };
}
```

The service runs as the user `inbox` and keeps its state in `/var/lib/inbox`. It listens on `[::1]:8080`. Put a reverse proxy with TLS in front of it: the linking page's session cookie needs HTTPS.

## Configuration

Without the module, set these environment variables:

| Variable | Value |
| --- | --- |
| `INBOX_HOMESERVER` | The URL of the homeserver's client API. |
| `INBOX_USER` | The inbox's Matrix user ID. |
| `INBOX_LISTEN` | The address and port to listen on, like `[::1]:8080`. |
| `INBOX_BRIDGES` | The bridges, separated by spaces, as `name=URL` with the URL of the provisioning API, without `/v3`. |
| `INBOX_TOKEN` | The API's bearer token. |
| `STATE_DIRECTORY` | The directory for the Matrix sessions, the encryption keys and the archive. The connected Matrix accounts are in `accounts`. |
| `CREDENTIALS_DIRECTORY` | The directory with the files `password` (the Matrix user's password) and `page-password-hash` (a bcrypt hash of the linking page's password). |

systemd sets the last two for a service with `StateDirectory=` and `LoadCredential=`. The inbox uses the password only for its first login. After that, it uses the session in the state directory.

## API

Each request needs the header `Authorization: Bearer $INBOX_TOKEN`.

| Request | Response |
| --- | --- |
| `GET /api/chats` | The chats, the chat with the latest message first: `id`, `name`, `network` (the bridge, or `null` for a Matrix room) and `last` (the time of the last message). |
| `GET /api/chats/{id}/messages?limit=50&from=…` | The last messages of a chat, the oldest first. |
| `GET /api/search?q=…&limit=20&from=…` | The messages in all chats that contain all of the words in their text or file name, in any version, the latest first. |
| `GET /api/files/{id}` | The file of a message, as of its latest edit, decrypted. |
| `GET /api/people/{id}` | Someone who writes, by their `sender_id`, as they show themselves now: `network`, `name`, `avatar` (whether they have a picture), `identifiers` (like `tel:+49…`), `about` and `about_emoji`. See [People](#people). |
| `GET /api/people/{id}/avatar` | Their picture. |

Messages and search return `{"messages": […], "from": …}`. To get the next page, send `from` again. When `from` is `null`, there are no more messages. Each message has these fields:

| Field | Value |
| --- | --- |
| `id`, `chat`, `type` | The Matrix event ID, room ID and event type. |
| `sender` | The sender's display name at the time of the message. |
| `sender_id` | The sender's Matrix user ID, for `/api/people`. |
| `time` | Milliseconds since 1970. |
| `content` | The event's content, as the sender first sent it. |
| `edits` | The contents of the later versions, the oldest first. |
| `gone` | `deleted`, `disappeared` or `null`. |
| `reply_to` | The `sender`, `sender_id` and `body` of the message that this message replies to, or `null`. |
| `related` | The reactions, poll votes and other events about the message, with `sender`, `sender_id`, `time`, `type` and `content`. |

## Linking page

At `/`, after a login with the page's password, the page shows the accounts that each bridge has linked. It can link more accounts with a QR code, and unlink them. It also connects, verifies and disconnects [Matrix accounts](#matrix-accounts). The page only accepts buttons that are pressed on the page itself.

## Hermes skill

The skill `inbox` in [skill](skill) lets [Hermes](https://github.com/NousResearch/hermes-agent) read the chats through the API. The package `inbox-hermes-skill` is a directory with this skill. Add the package to `skills.external_dirs` in Hermes' configuration, or copy the skill to `$HERMES_HOME/skills`. Then give Hermes the environment variables `INBOX_URL` (the inbox's URL, without `/api`) and `INBOX_TOKEN`. The skill shows times in the system's time zone.

## Development

```sh
nix develop   # cargo, clippy, rustfmt and the libraries
cargo test
nix flake check   # also runs a NixOS test with Synapse
nix fmt
```

## License

[AGPL-3.0-or-later](LICENSE)
