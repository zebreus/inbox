{ config, lib, ... }:
let
  cfg = config.services.inbox;
  inherit (lib) mkOption types;
in
{
  options.services.inbox = {
    enable = lib.mkEnableOption "the inbox, which archives the chats that Matrix bridges deliver to a user and serves them read-only";

    package = mkOption {
      type = types.package;
      description = "The inbox package.";
    };

    homeserver = mkOption {
      type = types.str;
      example = "https://matrix.example.org";
      description = "The URL of the homeserver's client API.";
    };

    userId = mkOption {
      type = types.str;
      example = "@inbox:example.org";
      description = ''
        The Matrix user that the bridges deliver the chats to. To archive
        messages that were deleted before the inbox saw them, it must be an
        admin of the homeserver (see the README).
      '';
    };

    listen = mkOption {
      type = types.str;
      default = "[::1]:8080";
      description = ''
        The address and port of the API and the linking page. The page's
        session cookie needs HTTPS, so put a reverse proxy with TLS in front.
      '';
    };

    bridges = mkOption {
      type = types.attrsOf types.str;
      default = { };
      example = {
        whatsapp = "https://matrix.example.org/_matrix/provision/whatsapp";
      };
      description = ''
        The provisioning APIs of the bridges, without /v3, by the bridges'
        names. The Matrix IDs of a bridge's users must start with its name, like
        `@whatsapp_…` or `@whatsappbot`: the inbox only joins the chats that
        they invite it to.
      '';
    };

    passwordFile = mkOption {
      type = types.path;
      description = ''
        A file with the Matrix user's password, for the first login. Later
        starts use the session in the state directory.
      '';
    };

    pagePasswordHashFile = mkOption {
      type = types.path;
      description = ''
        A file with the bcrypt hash of the linking page's password, for example
        from `mkpasswd -m bcrypt`.
      '';
    };

    environmentFile = mkOption {
      type = types.path;
      description = "An environment file with `INBOX_TOKEN=`, the API's bearer token.";
    };
  };

  config = lib.mkIf cfg.enable {
    users.users.inbox = {
      isSystemUser = true;
      group = "inbox";
    };
    users.groups.inbox = { };

    systemd.services.inbox = {
      description = "Archive of bridged Matrix chats";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      environment = {
        INBOX_HOMESERVER = cfg.homeserver;
        INBOX_USER = cfg.userId;
        INBOX_LISTEN = cfg.listen;
        INBOX_BRIDGES = lib.concatStringsSep " " (
          lib.mapAttrsToList (name: url: "${name}=${url}") cfg.bridges
        );
      };
      serviceConfig = {
        ExecStart = lib.getExe cfg.package;
        User = "inbox";
        Group = "inbox";
        # The Matrix session, its keys, and the archive.
        StateDirectory = "inbox";
        StateDirectoryMode = "0700";
        LoadCredential = [
          "password:${cfg.passwordFile}"
          "page-password-hash:${cfg.pagePasswordHashFile}"
        ];
        EnvironmentFile = cfg.environmentFile;
        Restart = "always";
        RestartSec = 5;

        LockPersonality = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateTmp = true;
        PrivateUsers = true;
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHome = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectSystem = "strict";
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" ];
        UMask = "0077";
      };
    };
  };
}
