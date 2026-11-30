{ pkgs, telchar, ... }:
let
  lib = pkgs.lib;
  harness = import ../../../tests/nixos/lib.nix { inherit pkgs telchar; };
  # Instantiate actual pinned nixpkgs builders in the disposable client. Putting
  # .drv paths in a VM closure makes closure-info follow their unbuilt outputs.
  fixtureExpression = pkgs.writeText "t47-fixtures.nix" ''
    let
      pkgs = import ${pkgs.path} { config = {}; };
      variants = [ "on-direct" "on-builders" "off-direct" "off-builders" ];
    in pkgs.lib.genAttrs variants (tag:
      let
        text = pkgs.writeText "t47-write-fresh-''${tag}" "t47-''${tag}\n";
        command = pkgs.runCommandLocal "t47-command-fresh-''${tag}" {} "printf t47-''${tag} > $out";
        nodes = builtins.genList (i:
          pkgs.writeText "t47-graph-fresh-''${tag}-''${toString i}" "node-''${tag}-''${toString i}\n"
        ) 24;
        graph = pkgs.runCommandLocal "t47-graph-root-fresh-''${tag}" { inherit nodes; } "for p in $nodes; do cat $p; done > $out";
      in { write = text; run = command; inherit graph; })
  '';
  config = ''
    route_trivial_local = true
    local_trivial_backend = "local"
    local_trivial_slots = 1

    [backends.local]
    name = "local"
    system = "x86_64-linux"
    supported_features = ["local-only"]
    maximum_concurrent_builds = 1
    trivial_only = false
    selection_priority = 1

    [[backends.ssh]]
    system = "x86_64-linux"
    supported_features = ["remote-only"]
    maximum_concurrent_builds = 4
    selection_priority = 100
    ssh_user = "telchar-builder"
    identity_file = "/var/lib/telchar-static-ssh/identity"
    known_hosts_file = "/var/lib/telchar-static-ssh/known-hosts"
    [backends.ssh.builders]
    source = "static"
    [backends.ssh.builders.builder]
    address = "builder"
  '';
in
harness.mkStaticSshBuildTest {
  name = "telchar-trivial-local";
  builderSystem = "x86_64-linux";
  backendCapacity = 4;
  gatewayConfig = {
    environment.etc."telchar/telchar.toml".text = lib.mkForce config;
    nix.settings = {
      max-jobs = 4;
      system-features = lib.mkForce [ "local-only" ];
      extra-sandbox-paths = [ "/run/t47-gates" ];
      substituters = lib.mkForce [ ];
    };
    systemd.tmpfiles.rules = [ "d /run/t47-gates 0777 root root -" ];
    environment.etc."telchar/frontend.toml".source = ../../../deploy/ssh/frontend.toml;
    environment.systemPackages = [
      pkgs.python3
      (pkgs.writeShellScriptBin "telchar-ssh-ingress" (
        builtins.readFile ../../../deploy/ssh/telchar-ssh-ingress.sh
      ))
      (pkgs.writeShellScriptBin "telchar-ssh-forced-command" (
        builtins.readFile ../../../deploy/ssh/telchar-ssh-forced-command.sh
      ))
    ];
    systemd.services.t47-ssh-ingress = {
      environment = {
        PATH = lib.mkForce "/run/current-system/sw/bin";
        TELCHAR_IPC_SOCKET = "/run/telchar/daemon.sock";
        TELCHAR_SSH_HOST_KEY_FILE = "/etc/ssh/ssh_host_ed25519_key";
        TELCHAR_SSH_AUTHORIZED_KEYS_FILE = "/var/lib/telchar-ingress/.ssh/authorized_keys";
        TELCHAR_SSHD_CONFIG = "/etc/t47-sshd.conf";
      };
      serviceConfig.ExecStart = "/run/current-system/sw/bin/telchar-ssh-ingress";
    };
    environment.etc."t47-sshd.conf".text = ''
      Port 2222
      ListenAddress 0.0.0.0
      PidFile /run/t47-sshd.pid
      PasswordAuthentication no
      KbdInteractiveAuthentication no
      UsePAM yes
      ExposeAuthInfo yes
      AllowUsers telchar-ingress
      DisableForwarding yes
      ForceCommand ${pkgs.coreutils}/bin/env TELCHAR_PROGRAM=${telchar}/bin/telchar /run/current-system/sw/bin/telchar-ssh-forced-command
    '';
  };
  builderConfig.nix.settings = {
    max-jobs = 4;
    system-features = lib.mkForce [ "remote-only" ];
    substituters = lib.mkForce [ ];
  };
  nodeModules.stock-client = {
    system.extraDependencies = [
      pkgs.stdenvNoCC
      pkgs.path
    ];
    nix.settings.substituters = lib.mkForce [ ];
  };
  nodeModules.gateway.system.extraDependencies = [ pkgs.stdenvNoCC ];
  nodeModules.builder.system.extraDependencies = [ pkgs.stdenvNoCC ];
  testScript = ''
    fixture_expression = "${fixtureExpression}"
    fixture_shell = "${pkgs.runtimeShell}"
    fixture_tools = "${pkgs.coreutils}"
    ${builtins.readFile ../../../tests/nixos/trivial-local.py}
    qualify_trivial_local(gateway, builder, stock_client, fixture_expression, fixture_shell, fixture_tools)
  '';
}
