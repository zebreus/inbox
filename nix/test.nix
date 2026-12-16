# A homeserver with a user whose name makes it look like a WhatsApp bridge's,
# and the inbox. The user talks to the inbox like a bridge does.
module: {
  name = "inbox";

  nodes.server =
    { lib, pkgs, ... }:
    {
      imports = [ module ];
      virtualisation.memorySize = 2048;
      environment.systemPackages = [ pkgs.jq ];

      services.matrix-synapse = {
        enable = true;
        settings = {
          server_name = "example.org";
          database.name = "sqlite3";
          registration_shared_secret = "registration";
          experimental_features.msc2815_enabled = true;
        };
      };

      services.inbox = {
        enable = true;
        homeserver = "http://127.0.0.1:8008";
        userId = "@inbox:example.org";
        listen = "127.0.0.1:8080";
        # Nothing answers there: the test doesn't link.
        bridges.whatsapp = "http://127.0.0.1:1/_matrix/provision/whatsapp";
        passwordFile = pkgs.writeText "password" "inbox-password";
        # page-password
        pagePasswordHashFile = pkgs.writeText "hash" "$2b$05$ZU0m2hNY8u06PzBv1KPs7u13crxNWY0Phr5H70/Qx9iIhTVCfYF8u";
        environmentFile = pkgs.writeText "environment" "INBOX_TOKEN=api-token";
      };
      # Its first start logs in, which needs its user.
      systemd.services.inbox.wantedBy = lib.mkForce [ ];
    };

  testScript = ''
    import json
    import shlex
    from itertools import count
    from urllib.parse import quote


    def curl(*arguments):
        command = ["curl", "--silent", "--show-error", "--fail-with-body", *arguments]
        return server.succeed(shlex.join(command))


    def matrix(method, path, body, token=None):
        url = f"http://127.0.0.1:8008/_matrix/client/v3/{path}"
        headers = ["-H", f"Authorization: Bearer {token}"] if token else []
        return json.loads(curl("-X", method, *headers, "--data", json.dumps(body), url))


    transactions = count()


    def send(kind, content):
        path = f"rooms/{room}/send/{kind}/{next(transactions)}"
        return matrix("PUT", path, content, alice)["event_id"]


    def inbox(path):
        url = f"http://127.0.0.1:8080/api/{path}"
        return curl("-H", "Authorization: Bearer api-token", url)


    def wait_for(path, condition):
        url = f"http://127.0.0.1:8080/api/{path}"
        server.wait_until_succeeds(
            f"curl -sf -H 'Authorization: Bearer api-token' {shlex.quote(url)}"
            f" | jq -e {shlex.quote(condition)}"
        )


    server.wait_for_unit("matrix-synapse.service")
    server.wait_for_open_port(8008)
    for user, password, admin in [
        ("inbox", "inbox-password", "--admin"),
        ("whatsapp_alice", "alice-password", "--no-admin"),
    ]:
        server.succeed(
            f"matrix-synapse-register_new_matrix_user -u {user} -p {password} {admin}"
        )
    login = {
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": "whatsapp_alice"},
        "password": "alice-password",
    }
    alice = matrix("POST", "login", login)["access_token"]
    room = matrix("POST", "createRoom", {"name": "Alice", "preset": "private_chat"}, alice)["room_id"]
    chat = quote(room, safe="")
    messages = f"chats/{chat}/messages"

    with subtest("it archives what came before it joined, even if it was deleted"):
        hello = send("m.room.message", {"msgtype": "m.text", "body": "hello"})
        secret = send("m.room.message", {"msgtype": "m.text", "body": "secret"})
        matrix("PUT", f"rooms/{room}/redact/{secret}/{next(transactions)}", {}, alice)
        matrix("POST", f"rooms/{room}/invite", {"user_id": "@inbox:example.org"}, alice)
        server.systemctl("start inbox.service")
        server.wait_for_open_port(8080)
        wait_for(messages, ".messages | length == 2")
        archived = json.loads(inbox(messages))["messages"]
        assert [message["content"]["body"] for message in archived] == ["hello", "secret"]
        assert [message["gone"] for message in archived] == [None, "deleted"]
        assert json.loads(inbox("chats")) == [
            {"id": room, "name": "Alice", "network": "whatsapp", "last": archived[1]["time"]}
        ]

    with subtest("it keeps edits, reactions and files"):
        edit = {
            "msgtype": "m.text",
            "body": "* hello again",
            "m.new_content": {"msgtype": "m.text", "body": "hello again"},
            "m.relates_to": {"rel_type": "m.replace", "event_id": hello},
        }
        send("m.room.message", edit)
        reaction = {"rel_type": "m.annotation", "event_id": hello, "key": "👍"}
        send("m.reaction", {"m.relates_to": reaction})
        uploaded = json.loads(curl(
            "-H", f"Authorization: Bearer {alice}",
            "-H", "Content-Type: text/plain",
            "--data-binary", "the notes",
            "http://127.0.0.1:8008/_matrix/media/v3/upload?filename=notes.txt",
        ))["content_uri"]
        notes = send("m.room.message", {
            "msgtype": "m.file",
            "body": "notes.txt",
            "url": uploaded,
            "info": {"mimetype": "text/plain"},
        })
        wait_for(messages, ".messages | length == 3")
        archived = json.loads(inbox(messages))["messages"]
        assert archived[0]["edits"] == [edit["m.new_content"]]
        assert [related["content"]["m.relates_to"] for related in archived[0]["related"]] == [reaction]
        assert inbox(f"files/{quote(notes)}") == "the notes"
        found = json.loads(inbox("search?q=again"))["messages"]
        assert [message["id"] for message in found] == [hello]

    with subtest("it keeps its session and the chats that the bridge deletes"):
        server.systemctl("restart inbox.service")
        kick = {"user_id": "@inbox:example.org", "reason": "Deleting portal"}
        matrix("POST", f"rooms/{room}/kick", kick, alice)
        wait_for("chats", '.[0].name == "Alice (deleted)"')
        assert len(json.loads(inbox(messages))["messages"]) == 3

    with subtest("the API only answers to its token"):
        server.fail("curl -sf http://127.0.0.1:8080/api/chats")
        server.fail("curl -sf -H 'Authorization: Bearer wrong' http://127.0.0.1:8080/api/chats")

    with subtest("the page wants its own password, and only from itself"):
        assert 'type="password"' in curl("http://127.0.0.1:8080/")
        page = "-H 'Sec-Fetch-Site: same-origin' http://127.0.0.1:8080/login"
        server.fail(f"curl -sf --data password=wrong {page}")
        server.fail("curl -sf --data password=page-password http://127.0.0.1:8080/login")
        server.succeed(f"curl -sf -D - --data password=page-password {page} | grep -i '^set-cookie: session='")
  '';
}
