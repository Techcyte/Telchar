# Four SSH transport modes share one executor and a reachable local binary cache.
{
  pkgs,
  telchar,
  matrix ? false,
  ...
}:
let
  harness = import ../../../tests/nixos/lib.nix { inherit pkgs telchar; };
  tools = {
    environment.systemPackages = [
      pkgs.python3
      pkgs.tcpdump
      pkgs.tshark
    ];
    virtualisation.memorySize = 2048;
    virtualisation.diskSize = 8192;
    nix.settings = {
      substituters = pkgs.lib.mkForce [ ];
      max-jobs = 2;
    };
  };
  revision = builtins.hashString "sha256" (
    builtins.readFile ../../../scripts/daemon-benchmark.py
    + builtins.readFile ../../../scripts/daemon-benchmark-workload.nix
  );
in
harness.mkStaticSshBuildTest {
  name = "telchar-daemon-benchmark${pkgs.lib.optionalString matrix "-matrix"}";
  backendCapacity = 2;
  gatewayConfig.environment.etc."telchar/telchar.toml".text = pkgs.lib.mkForce ''
    [[backends.ssh]]
    system = "${pkgs.stdenv.hostPlatform.system}"
    maximum_concurrent_builds = 2
    ssh_user = "telchar-builder"
    identity_file = "/var/lib/telchar-static-ssh/identity"
    known_hosts_file = "/var/lib/telchar-static-ssh/known-hosts"

    [backends.ssh.builders]
    source = "static"

    [backends.ssh.builders.builder]
    address = "builder"
  '';
  builderConfig = {
    nix.settings.extra-sandbox-paths = [ "/var/lib/daemon-benchmark" ];
    systemd.tmpfiles.rules = [ "d /var/lib/daemon-benchmark 1777 root root -" ];
  };
  extraNodes = {
    second-client = {
      imports = [ tools ];
      system.stateVersion = "26.05";
      networking.firewall.enable = false;
      environment.systemPackages = [ pkgs.openssh ];
    };
    cache = {
      imports = [ tools ];
      system.stateVersion = "26.05";
      networking.firewall.enable = false;
    };
  };
  nodeModules = {
    stock-client = tools;
    gateway = tools;
    builder = tools;
  };
  testScript = ''
    import importlib.util
    spec = importlib.util.spec_from_file_location("daemon_benchmark", "${../../../scripts/daemon-benchmark.py}")
    assert spec is not None and spec.loader is not None
    benchmark = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(benchmark)
    # The fixture maps authorized keys to one subject; this measures request
    # fairness, not quota rotation between distinct authenticated subjects.
    second_client.succeed("mkdir -p /root/.ssh; ssh-keygen -q -t ed25519 -N \"\" -f /root/.ssh/telchar")
    public_key = second_client.succeed("cat /root/.ssh/telchar.pub").strip()
    import shlex
    gateway.succeed("printf 'command=\"/etc/telchar/forced-command\",restrict %s\\n' " + shlex.quote(public_key) + " >> /var/lib/telchar-ingress/.ssh/authorized_keys")
    benchmark.run_benchmark(
        [stock_client, second_client], gateway, builder, cache,
        "${../../../scripts/daemon-benchmark-workload.nix}", "${pkgs.runtimeShell}",
        "${pkgs.stdenv.hostPlatform.system}", driver.out_dir, "${revision}", matrix=${
          if matrix then "True" else "False"
        },
    )
  '';
}
