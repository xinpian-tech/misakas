{ self ? null }:
{ config, lib, pkgs, ... }:

let
  cfg = config.services.misakas;
  dirCfg = config.services.misaka-directory;

  defaultPkg =
    if self != null then
      self.packages.${pkgs.stdenv.hostPlatform.system}.misakas
    else
      pkgs.misakas;

  formatHost =
    host:
    if lib.hasInfix ":" host && !(lib.hasPrefix "[" host) then "[${host}]" else host;

  localConnectHost =
    host:
    if host == "0.0.0.0" then
      "127.0.0.1"
    else if host == "::" || host == "[::]" then
      "[::1]"
    else
      formatHost host;

  isLoopback =
    host:
    host == "127.0.0.1"
    || host == "::1"
    || host == "[::1]"
    || lib.hasPrefix "127." host;

  mkExecStart =
    { name, bin, tokenFile }:
    if tokenFile == null then
      bin
    else
      "${pkgs.writeShellScript name ''
        set -eu
        if [ -n "''${CREDENTIALS_DIRECTORY:-}" ] && [ -r "$CREDENTIALS_DIRECTORY/worker-token" ]; then
          MISAKAS_WORKER_TOKEN="$(${pkgs.coreutils}/bin/tr -d '\r\n' < "$CREDENTIALS_DIRECTORY/worker-token")"
          export MISAKAS_WORKER_TOKEN
        fi
        exec ${lib.escapeShellArg bin}
      ''}";

  anySiteUnitEnabled =
    cfg.enable
    || cfg.mekaWorker.enable
    || (enabledCodexWorkers != { });

  enabledCodexWorkers = lib.filterAttrs (_: w: w.enable) cfg.codexWorkers;

  anyUsesDefaultCodexDir = lib.any (
    w: lib.hasPrefix "${cfg.stateDir}/codex/" w.codexHome
  ) (lib.attrValues enabledCodexWorkers);

  usesDefaultMisakasUser =
    (anySiteUnitEnabled && cfg.user == "misakas")
    || lib.any (w: w.user == "misakas") (lib.attrValues enabledCodexWorkers);

  usesDefaultMisakasGroup =
    (anySiteUnitEnabled && cfg.group == "misakas")
    || lib.any (w: w.group == "misakas") (lib.attrValues enabledCodexWorkers);

  effectiveDatabaseUrl =
    if cfg.database.url != null then
      cfg.database.url
    else if cfg.database.createLocally then
      "host=/run/postgresql user=${cfg.database.user} dbname=${cfg.database.name}"
    else
      null;

  needsDbOwnerInit =
    cfg.enable && cfg.database.createLocally && cfg.database.user != cfg.database.name;

  codexWorkerSubmodule =
    { name, config, ... }:
    let
      wcfg = config;
    in
    {
      options = {
        enable = lib.mkOption {
          type = lib.types.bool;
          default = true;
          description = "Whether to enable this Codex worker instance (`misaka-codex-${name}.service`).";
        };

        harnessName = lib.mkOption {
          type = lib.types.str;
          default = "codex-${name}";
          description = ''
            Explicit harness / account queue name advertised by this worker (`MISAKAS_HARNESS_NAME`).
            Distinct names isolate dedicated accounts so work never silently crosses accounts.
          '';
        };

        workerId = lib.mkOption {
          type = lib.types.str;
          default = "codex-${name}-${cfg.siteId}";
          defaultText = lib.literalExpression ''"codex-<name>-''${config.services.misakas.siteId}"'';
          description = "Worker identifier reported to the Misakas server (`MISAKAS_WORKER_ID`).";
        };

        conversationAddress = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Optional `local@site` filter restricting this worker to one conversation (`MISAKAS_CONVERSATION_ADDRESS`).";
        };

        serverUrl = lib.mkOption {
          type = lib.types.str;
          default = "http://${localConnectHost cfg.listenAddress}:${toString cfg.port}";
          defaultText = lib.literalExpression ''"http://<listenAddress>:<port>"'';
          description = "Misakas HTTP base URL polled by this worker (`MISAKAS_SERVER_URL`).";
        };

        codexPackage = lib.mkOption {
          type = lib.types.nullOr lib.types.package;
          default = pkgs.codex;
          defaultText = lib.literalExpression "pkgs.codex";
          description = "Codex CLI package added to `PATH` and used as default `codexBin`. Set to `null` if providing a custom `codexBin`.";
        };

        codexBin = lib.mkOption {
          type = lib.types.str;
          default =
            if wcfg.codexPackage != null then
              "${wcfg.codexPackage}/bin/codex"
            else
              "codex";
          defaultText = lib.literalExpression ''"''${codexPackage}/bin/codex"'';
          description = "Executable invoked by `misaka-codex` (`MISAKAS_CODEX_BIN`).";
        };

        codexHome = lib.mkOption {
          type = lib.types.str;
          default = "${cfg.stateDir}/codex/${name}";
          defaultText = lib.literalExpression ''"''${config.services.misakas.stateDir}/codex/<name>"'';
          description = "Isolated `CODEX_HOME` directory holding this account's OpenAI credentials and Codex threads.";
        };

        workingDirectory = lib.mkOption {
          type = lib.types.str;
          default = cfg.workingDirectory;
          defaultText = lib.literalExpression "config.services.misakas.workingDirectory";
          description = "Working directory passed to `misaka-codex` and Codex sessions.";
        };

        user = lib.mkOption {
          type = lib.types.str;
          default = cfg.user;
          defaultText = lib.literalExpression "config.services.misakas.user";
          description = "Unix user running this Codex worker instance.";
        };

        group = lib.mkOption {
          type = lib.types.str;
          default = cfg.group;
          defaultText = lib.literalExpression "config.services.misakas.group";
          description = "Unix group running this Codex worker instance.";
        };

        renewIntervalMs = lib.mkOption {
          type = lib.types.nullOr lib.types.ints.positive;
          default = null;
          description = "Optional lease renewal interval in milliseconds (`MISAKAS_RENEW_INTERVAL_MS`).";
        };

        pollIntervalMs = lib.mkOption {
          type = lib.types.nullOr lib.types.ints.positive;
          default = null;
          description = "Optional worker claim poll interval in milliseconds (`MISAKAS_POLL_INTERVAL_MS`).";
        };

        workerTokenFile = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = cfg.workerTokenFile;
          defaultText = lib.literalExpression "config.services.misakas.workerTokenFile";
          description = "Bearer token file path for this worker (defaults to `services.misakas.workerTokenFile`).";
        };

        environmentFile = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = cfg.environmentFile;
          defaultText = lib.literalExpression "config.services.misakas.environmentFile";
          description = "EnvironmentFile for this worker (defaults to `services.misakas.environmentFile`).";
        };

        extraPackages = lib.mkOption {
          type = lib.types.listOf lib.types.package;
          default = [
            pkgs.bubblewrap
            pkgs.git
          ];
          defaultText = lib.literalExpression "[ pkgs.bubblewrap pkgs.git ]";
          description = "Runtime helper packages exposed on `PATH` to this Codex worker.";
        };

        extraEnvironment = lib.mkOption {
          type = lib.types.attrsOf lib.types.str;
          default = { };
          description = "Additional environment variables passed to `misaka-codex-${name}.service`.";
        };
      };
    };
in
{
  options.services.misakas = {
    enable = lib.mkEnableOption "Misakas federation site server";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPkg;
      defaultText = lib.literalExpression "pkgs.misakas";
      description = "The Misakas package providing `misakas`, `misaka-codex`, `misaka-meka`, and `misaka-directory`.";
    };

    listenAddress = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = "IP address for the Misakas HTTP server to bind to.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 8787;
      description = "TCP port for the Misakas HTTP server.";
    };

    allowNonLoopback = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Allow binding to a non-loopback address (`MISAKAS_FEDERATION_ALLOW_NON_LOOPBACK=1`).
        Required for multi-host or multi-VM federation where peer sites reach `/fed/v1/*`.
      '';
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether to open `services.misakas.port` in the NixOS firewall.";
    };

    siteId = lib.mkOption {
      type = lib.types.str;
      default = "local";
      description = "Federation site identifier (`MISAKAS_SITE_ID`, e.g. `workstation` or `site-a`).";
    };

    instanceId = lib.mkOption {
      type = lib.types.str;
      default = cfg.siteId;
      defaultText = lib.literalExpression "config.services.misakas.siteId";
      description = "Instance identifier recorded in the legacy prompt journal (`MISAKAS_INSTANCE_ID`).";
    };

    siteEndpoint = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "http://site-a.internal:8787";
      description = "Reachable HTTP base URL advertised to peer federation sites (`MISAKAS_SITE_ENDPOINT`).";
    };

    directoryUrl = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "http://127.0.0.1:8700";
      description = "Shared federation directory base URL (`MISAKAS_DIRECTORY_URL`).";
    };

    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/misakas";
      description = "State directory storing the site Ed25519 keypair and local runtime state (`MISAKAS_STATE_DIR`).";
    };

    workingDirectory = lib.mkOption {
      type = lib.types.str;
      default = cfg.stateDir;
      defaultText = lib.literalExpression "config.services.misakas.stateDir";
      description = "Working directory for `misakas.service`.";
    };

    studioDist = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Optional path to prebuilt `studio/dist` static assets (`MISAKAS_STUDIO_DIST`).";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "misakas";
      description = "Unix user account running `misakas` and its local worker services.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "misakas";
      description = "Unix group running `misakas` and its local worker services.";
    };

    workerTokenFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Runtime path to a file containing the raw bearer token shared between the Misakas site
        server and its HTTP workers (`MISAKAS_WORKER_TOKEN`). Loaded via systemd `LoadCredential`
        so secrets are not written into `/nix/store`.
      '';
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Runtime path to a systemd `EnvironmentFile` (`KEY=VALUE` lines) for passing secrets such as
        `MISAKAS_WORKER_TOKEN`, `MISAKAS_DATABASE_URL`, `MISAKAS_MEKA_TOKEN`, or provider keys.
      '';
    };

    extraEnvironment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Additional environment variables passed to `misakas.service`.";
    };

    autoCompact = {
      maxTurns = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = "Optional automatic compaction threshold by uncompacted completed turns (`MISAKAS_AUTO_COMPACT_MAX_TURNS`).";
      };

      maxChars = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = "Optional automatic compaction threshold by uncompacted canonical history characters (`MISAKAS_AUTO_COMPACT_MAX_CHARS`).";
      };
    };

    database = {
      createLocally = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether to enable a local PostgreSQL service on this host and provision the
          database and peer-authenticated role automatically.
        '';
      };

      name = lib.mkOption {
        type = lib.types.str;
        default = "misakas";
        description = "PostgreSQL database name when `createLocally = true`.";
      };

      user = lib.mkOption {
        type = lib.types.str;
        default = cfg.user;
        defaultText = lib.literalExpression "config.services.misakas.user";
        description = "PostgreSQL role name used by `misakas.service`.";
      };

      url = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "postgres://misakas@127.0.0.1:5432/misakas";
        description = ''
          Explicit `MISAKAS_DATABASE_URL`. When `null` and `createLocally = true`, defaults to
          local Unix socket peer authentication (`host=/run/postgresql user=<database.user> dbname=<database.name>`).
        '';
      };
    };

    codexWorkers = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule codexWorkerSubmodule);
      default = { };
      description = ''
        Dedicated `misaka-codex-<name>` worker instances, each isolated with its own `CODEX_HOME`,
        explicit `harnessName`, and optional Unix user/bwrap wrapper.
      '';
    };

    mekaWorker = {
      enable = lib.mkEnableOption "Misakas Meka worker adapter (`misaka-meka`)";

      harnessName = lib.mkOption {
        type = lib.types.str;
        default = "meka";
        description = "Harness name advertised to the Misakas server (`MISAKAS_HARNESS_NAME`).";
      };

      workerId = lib.mkOption {
        type = lib.types.str;
        default = "meka-${cfg.siteId}";
        defaultText = lib.literalExpression ''"meka-''${config.services.misakas.siteId}"'';
        description = "Worker identifier reported to the Misakas server (`MISAKAS_WORKER_ID`).";
      };

      conversationAddress = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional `local@site` filter restricting `misaka-meka` to one conversation (`MISAKAS_CONVERSATION_ADDRESS`).";
      };

      serverUrl = lib.mkOption {
        type = lib.types.str;
        default = "http://${localConnectHost cfg.listenAddress}:${toString cfg.port}";
        defaultText = lib.literalExpression ''"http://<listenAddress>:<port>"'';
        description = "Misakas HTTP base URL polled by `misaka-meka` (`MISAKAS_SERVER_URL`).";
      };

      mekaUrl = lib.mkOption {
        type = lib.types.str;
        default = "http://127.0.0.1:4100";
        description = "Meka HTTP service base URL (`MISAKAS_MEKA_URL`).";
      };

      profile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional Meka profile name (`MISAKAS_MEKA_PROFILE`).";
      };

      permission = lib.mkOption {
        type = lib.types.str;
        default = "read";
        description = "Default Meka permission mode (`MISAKAS_MEKA_PERMISSION`).";
      };

      workingDirectory = lib.mkOption {
        type = lib.types.str;
        default = cfg.workingDirectory;
        defaultText = lib.literalExpression "config.services.misakas.workingDirectory";
        description = "Working directory passed to `misaka-meka`.";
      };

      renewIntervalMs = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = "Optional lease renewal interval in milliseconds (`MISAKAS_RENEW_INTERVAL_MS`).";
      };

      pollIntervalMs = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = "Optional worker claim poll interval in milliseconds (`MISAKAS_POLL_INTERVAL_MS`).";
      };

      workerTokenFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = cfg.workerTokenFile;
        defaultText = lib.literalExpression "config.services.misakas.workerTokenFile";
        description = "Bearer token file path for `misaka-meka` (defaults to `services.misakas.workerTokenFile`).";
      };

      environmentFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = cfg.environmentFile;
        defaultText = lib.literalExpression "config.services.misakas.environmentFile";
        description = "EnvironmentFile for `misaka-meka` (defaults to `services.misakas.environmentFile`).";
      };

      afterServices = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Additional systemd units that `misaka-meka.service` should order after and want.";
      };

      extraEnvironment = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        description = "Additional environment variables passed to `misaka-meka.service`.";
      };
    };
  };

  options.services.misaka-directory = {
    enable = lib.mkEnableOption "Misakas shared federation directory service";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPkg;
      defaultText = lib.literalExpression "pkgs.misakas";
      description = "The Misakas package providing `misaka-directory`.";
    };

    listenAddress = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = "IP address for `misaka-directory` to bind to.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 8700;
      description = "TCP port for `misaka-directory`.";
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether to open `services.misaka-directory.port` in the NixOS firewall.";
    };

    extraEnvironment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Additional environment variables passed to `misaka-directory.service`.";
    };
  };

  config = {
    assertions =
      [
        {
          assertion = cfg.enable -> (isLoopback cfg.listenAddress || cfg.allowNonLoopback);
          message = ''
            services.misakas.listenAddress (${cfg.listenAddress}) is not a loopback address.
            Set services.misakas.allowNonLoopback = true to expose Misakas outside localhost.
          '';
        }
        {
          assertion =
            (cfg.enable && cfg.database.createLocally && cfg.database.url == null)
            -> (cfg.database.user == cfg.user);
          message = ''
            Local PostgreSQL peer authentication requires services.misakas.database.user
            (${cfg.database.user}) to match services.misakas.user (${cfg.user}), or set
            services.misakas.database.url explicitly.
          '';
        }
      ]
      ++ lib.flatten (
        lib.mapAttrsToList (name: wcfg: [
          {
            assertion = wcfg.codexBin != "";
            message = "services.misakas.codexWorkers.${name}.codexBin must not be empty.";
          }
          {
            assertion = wcfg.harnessName != "";
            message = "services.misakas.codexWorkers.${name}.harnessName must not be empty.";
          }
        ]) enabledCodexWorkers
      );

    users.users.misakas = lib.mkIf usesDefaultMisakasUser {
      isSystemUser = true;
      group = cfg.group;
      home = cfg.stateDir;
      createHome = true;
    };

    users.groups.misakas = lib.mkIf usesDefaultMisakasGroup { };

    systemd.tmpfiles.rules =
      lib.optional (cfg.enable && cfg.stateDir != "/var/lib/misakas")
        "d '${cfg.stateDir}' 0750 ${cfg.user} ${cfg.group} -"
      ++ lib.optional anyUsesDefaultCodexDir
        "d '${cfg.stateDir}/codex' 0755 ${cfg.user} ${cfg.group} -"
      ++ lib.mapAttrsToList (
        _: wcfg: "d '${wcfg.codexHome}' 0700 ${wcfg.user} ${wcfg.group} -"
      ) enabledCodexWorkers;

    services.postgresql = lib.mkIf (cfg.enable && cfg.database.createLocally) {
      enable = true;
      ensureDatabases = [ cfg.database.name ];
      ensureUsers = [
        {
          name = cfg.database.user;
          ensureDBOwnership = cfg.database.user == cfg.database.name;
        }
      ];
    };

    systemd.services = lib.mkMerge [
      {
        misakas-db-init = lib.mkIf needsDbOwnerInit {
          description = "Ensure Misakas PostgreSQL database ownership";
          after = [ "postgresql.target" ];
          requires = [ "postgresql.target" ];
          before = [ "misakas.service" ];
          wantedBy = [ "misakas.service" ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            User = config.services.postgresql.superUser;
            Group = config.services.postgresql.superUser;
          };
          script = ''
            ${config.services.postgresql.finalPackage}/bin/psql \
              -d postgres \
              -v ON_ERROR_STOP=1 \
              -v db=${lib.escapeShellArg cfg.database.name} \
              -v owner=${lib.escapeShellArg cfg.database.user} \
              <<'SQL'
            ALTER DATABASE :"db" OWNER TO :"owner";
            SQL
          '';
        };

        misakas = lib.mkIf cfg.enable {
          description = "Misakas federation site server (${cfg.siteId})";
          after =
            [ "network-online.target" ]
            ++ lib.optional cfg.database.createLocally "postgresql.target"
            ++ lib.optional needsDbOwnerInit "misakas-db-init.service"
            ++ lib.optional dirCfg.enable "misaka-directory.service";
          wants =
            [ "network-online.target" ]
            ++ lib.optional dirCfg.enable "misaka-directory.service";
          requires =
            lib.optional cfg.database.createLocally "postgresql.target"
            ++ lib.optional needsDbOwnerInit "misakas-db-init.service";
          wantedBy = [ "multi-user.target" ];
          environment =
            {
              MISAKAS_LISTEN_ADDR = "${formatHost cfg.listenAddress}:${toString cfg.port}";
              MISAKAS_SITE_ID = cfg.siteId;
              MISAKAS_INSTANCE_ID = cfg.instanceId;
              MISAKAS_STATE_DIR = cfg.stateDir;
            }
            // lib.optionalAttrs cfg.allowNonLoopback {
              MISAKAS_FEDERATION_ALLOW_NON_LOOPBACK = "1";
            }
            // lib.optionalAttrs (cfg.siteEndpoint != null) {
              MISAKAS_SITE_ENDPOINT = cfg.siteEndpoint;
            }
            // lib.optionalAttrs (cfg.directoryUrl != null) {
              MISAKAS_DIRECTORY_URL = cfg.directoryUrl;
            }
            // lib.optionalAttrs (effectiveDatabaseUrl != null) {
              MISAKAS_DATABASE_URL = effectiveDatabaseUrl;
            }
            // lib.optionalAttrs (cfg.studioDist != null) {
              MISAKAS_STUDIO_DIST = toString cfg.studioDist;
            }
            // lib.optionalAttrs (cfg.autoCompact.maxTurns != null) {
              MISAKAS_AUTO_COMPACT_MAX_TURNS = toString cfg.autoCompact.maxTurns;
            }
            // lib.optionalAttrs (cfg.autoCompact.maxChars != null) {
              MISAKAS_AUTO_COMPACT_MAX_CHARS = toString cfg.autoCompact.maxChars;
            }
            // cfg.extraEnvironment;
          serviceConfig =
            {
              User = cfg.user;
              Group = cfg.group;
              WorkingDirectory = cfg.workingDirectory;
              ExecStart = mkExecStart {
                name = "misakas-start";
                bin = "${cfg.package}/bin/misakas";
                tokenFile = cfg.workerTokenFile;
              };
              Restart = "on-failure";
              RestartSec = "1s";
            }
            // lib.optionalAttrs (cfg.stateDir == "/var/lib/misakas") {
              StateDirectory = "misakas";
              StateDirectoryMode = "0750";
            }
            // lib.optionalAttrs (cfg.workerTokenFile != null) {
              LoadCredential = "worker-token:${cfg.workerTokenFile}";
            }
            // lib.optionalAttrs (cfg.environmentFile != null) {
              EnvironmentFile = cfg.environmentFile;
            };
        };

        misaka-meka = lib.mkIf cfg.mekaWorker.enable {
          description = "Misakas Meka worker adapter (${cfg.siteId})";
          after =
            [ "network-online.target" ]
            ++ lib.optional cfg.enable "misakas.service"
            ++ cfg.mekaWorker.afterServices;
          wants =
            [ "network-online.target" ]
            ++ lib.optional cfg.enable "misakas.service"
            ++ cfg.mekaWorker.afterServices;
          wantedBy = [ "multi-user.target" ];
          environment =
            {
              MISAKAS_SERVER_URL = cfg.mekaWorker.serverUrl;
              MISAKAS_HARNESS_NAME = cfg.mekaWorker.harnessName;
              MISAKAS_MEKA_URL = cfg.mekaWorker.mekaUrl;
              MISAKAS_WORKER_ID = cfg.mekaWorker.workerId;
              MISAKAS_MEKA_PERMISSION = cfg.mekaWorker.permission;
            }
            // lib.optionalAttrs (cfg.mekaWorker.conversationAddress != null) {
              MISAKAS_CONVERSATION_ADDRESS = cfg.mekaWorker.conversationAddress;
            }
            // lib.optionalAttrs (cfg.mekaWorker.profile != null) {
              MISAKAS_MEKA_PROFILE = cfg.mekaWorker.profile;
            }
            // lib.optionalAttrs (cfg.mekaWorker.renewIntervalMs != null) {
              MISAKAS_RENEW_INTERVAL_MS = toString cfg.mekaWorker.renewIntervalMs;
            }
            // lib.optionalAttrs (cfg.mekaWorker.pollIntervalMs != null) {
              MISAKAS_POLL_INTERVAL_MS = toString cfg.mekaWorker.pollIntervalMs;
            }
            // cfg.mekaWorker.extraEnvironment;
          serviceConfig =
            {
              User = cfg.user;
              Group = cfg.group;
              WorkingDirectory = cfg.mekaWorker.workingDirectory;
              ExecStart = mkExecStart {
                name = "misaka-meka-start";
                bin = "${cfg.package}/bin/misaka-meka";
                tokenFile = cfg.mekaWorker.workerTokenFile;
              };
              Restart = "on-failure";
              RestartSec = "1s";
              NoNewPrivileges = true;
              PrivateTmp = true;
            }
            // lib.optionalAttrs (cfg.mekaWorker.workerTokenFile != null) {
              LoadCredential = "worker-token:${cfg.mekaWorker.workerTokenFile}";
            }
            // lib.optionalAttrs (cfg.mekaWorker.environmentFile != null) {
              EnvironmentFile = cfg.mekaWorker.environmentFile;
            };
        };

        misaka-directory = lib.mkIf dirCfg.enable {
          description = "Misakas shared federation directory";
          after = [ "network-online.target" ];
          wants = [ "network-online.target" ];
          wantedBy = [ "multi-user.target" ];
          environment =
            {
              MISAKAS_DIRECTORY_LISTEN_ADDR = "${formatHost dirCfg.listenAddress}:${toString dirCfg.port}";
            }
            // dirCfg.extraEnvironment;
          serviceConfig = {
            DynamicUser = true;
            ExecStart = "${dirCfg.package}/bin/misaka-directory";
            Restart = "on-failure";
            RestartSec = "1s";
            NoNewPrivileges = true;
            PrivateTmp = true;
            ProtectSystem = "strict";
            ProtectHome = true;
            RestrictAddressFamilies = [
              "AF_INET"
              "AF_INET6"
            ];
          };
        };
      }
      (lib.mapAttrs' (
        name: wcfg:
        lib.nameValuePair "misaka-codex-${name}" {
          description = "Misakas Codex worker adapter (${name} / ${cfg.siteId})";
          after = [ "network-online.target" ] ++ lib.optional cfg.enable "misakas.service";
          wants = [ "network-online.target" ] ++ lib.optional cfg.enable "misakas.service";
          wantedBy = [ "multi-user.target" ];
          path =
            lib.optional (wcfg.codexPackage != null) wcfg.codexPackage
            ++ wcfg.extraPackages;
          environment =
            {
              MISAKAS_SERVER_URL = wcfg.serverUrl;
              MISAKAS_HARNESS_NAME = wcfg.harnessName;
              MISAKAS_WORKER_ID = wcfg.workerId;
              MISAKAS_CODEX_BIN = wcfg.codexBin;
              CODEX_HOME = wcfg.codexHome;
            }
            // lib.optionalAttrs (wcfg.conversationAddress != null) {
              MISAKAS_CONVERSATION_ADDRESS = wcfg.conversationAddress;
            }
            // lib.optionalAttrs (wcfg.renewIntervalMs != null) {
              MISAKAS_RENEW_INTERVAL_MS = toString wcfg.renewIntervalMs;
            }
            // lib.optionalAttrs (wcfg.pollIntervalMs != null) {
              MISAKAS_POLL_INTERVAL_MS = toString wcfg.pollIntervalMs;
            }
            // wcfg.extraEnvironment;
          serviceConfig =
            {
              User = wcfg.user;
              Group = wcfg.group;
              WorkingDirectory = wcfg.workingDirectory;
              ExecStart = mkExecStart {
                name = "misaka-codex-${name}-start";
                bin = "${cfg.package}/bin/misaka-codex";
                tokenFile = wcfg.workerTokenFile;
              };
              Restart = "on-failure";
              RestartSec = "1s";
            }
            // lib.optionalAttrs (wcfg.workerTokenFile != null) {
              LoadCredential = "worker-token:${wcfg.workerTokenFile}";
            }
            // lib.optionalAttrs (wcfg.environmentFile != null) {
              EnvironmentFile = wcfg.environmentFile;
            };
        }
      ) enabledCodexWorkers)
    ];

    networking.firewall.allowedTCPPorts =
      lib.optional (cfg.enable && cfg.openFirewall) cfg.port
      ++ lib.optional (dirCfg.enable && dirCfg.openFirewall) dirCfg.port;
  };
}
