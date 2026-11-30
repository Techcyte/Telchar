# Isolated transport measurements; no production transfer configuration changes.
{
  pkgs,
  telchar,
  nomadWorker,
  ...
}:
let
  instrument =
    package:
    package.overrideAttrs (previous: {
      postPatch = (previous.postPatch or "") + ''
        ${pkgs.python3}/bin/python3 ${../../../tests/nixos/transfer-instrument.py} .
      '';
    });
  harness = import ../../../tests/nixos/lib.nix {
    inherit pkgs;
    telchar = instrument telchar;
  };
  workload = pkgs.writeText "transfer-workload.nix" ''
    { kind, system, sample, index ? 0, dependency ? "" }:
    let
      inputs = builtins.genList (n:
        builtins.toFile "transfer-input-''${toString sample}-''${toString n}"
          (builtins.concatStringsSep "" (builtins.genList (_: "transfer-payload-''${toString n}\n") 1024))
      ) 320;
    in derivation {
      name = "transfer-''${kind}-''${toString sample}-''${toString index}";
      inherit system;
      builder = builtins.storePath "${pkgs.runtimeShell}";
      inputPaths = if kind == "cold" then inputs else [];
      outputs = if kind == "multi" then [ "out" "dev" "doc" "data" ] else [ "out" ];
      previous = if dependency == "" then "" else builtins.storePath dependency;
      args = [ "-c" "printf 'benchmark-shell-start %s\\n' $EPOCHREALTIME >&2; for path in $inputPaths; do test -s $path || exit 1; done; if test -n \"$previous\"; then read value < $previous; fi; printf 'transfer-ok\\n' > $out; if test -n \"$dev\"; then printf 'transfer-ok\\n' > $dev; printf 'transfer-ok\\n' > $doc; printf 'transfer-ok\\n' > $data; fi; printf 'benchmark-shell-finish %s\\n' $EPOCHREALTIME >&2" ];
    }
  '';
  inputWorker = pkgs.writeShellScriptBin "telchar-nomad-worker" ''
    export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
    export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
    exec ${nomadWorker}/bin/telchar-nomad-worker
  '';
  collectorConfig = pkgs.writeText "input-source-collector.yaml" ''
    receivers:
      otlp:
        protocols:
          http:
            endpoint: 127.0.0.1:4318
    exporters:
      file:
        path: /var/lib/input-source-metrics.jsonl
    service:
      pipelines:
        metrics:
          receivers: [otlp]
          exporters: [file]
  '';
  inputInstruments = {
    nix.settings.substituters = pkgs.lib.mkForce [ ];
    environment.systemPackages = [ pkgs.python3 ];
    systemd.services.telchar-daemon.environment = {
      RUST_LOG = "info,telchar=debug";
      OTEL_EXPORTER_OTLP_PROTOCOL = "http/protobuf";
      OTEL_EXPORTER_OTLP_ENDPOINT = pkgs.lib.mkForce "http://127.0.0.1:4318";
    };
    systemd.services.input-collector = {
      serviceConfig.ExecStart = "${pkgs.opentelemetry-collector}/bin/otelcol --config ${collectorConfig}";
    };
  };
  inputScript = backend: ''
    backend = "${backend}"
    worker = ${if backend == "nomad" then "nomad_client" else "builder"}
    workload_file = "${workload}"
    cache_server = "${../../../tests/nixos/input-source-cache.py}"
    ${builtins.readFile ../../../tests/nixos/input-source.py}
    run_input_sources(gateway, worker, stock_client, backend, workload_file, cache_server, driver.out_dir)
  '';
  instruments = {
    systemd.services.telchar-daemon.environment.RUST_LOG =
      "info,telchar=trace,nix_worker_protocol=info";
    nix.settings.substituters = pkgs.lib.mkForce [ ];
    services.journald.extraConfig = "RateLimitIntervalSec=0";
    environment.systemPackages = [
      pkgs.iproute2
      pkgs.tcpdump
      pkgs.tshark
      pkgs.python3
      pkgs.zstd
    ];
  };
  script = backend: ''
    backend = "${backend}"
    workload_file = "${workload}"
    worker = ${if backend == "nomad" then "nomad_client" else "builder"}
    port = 7443 if backend == "nomad" else 22
    ${builtins.readFile ../../../tests/nixos/transfer-benchmark.py}
    run_benchmark(gateway, worker, stock_client, backend, workload_file, port, driver.out_dir, "none")
    ${pkgs.lib.optionalString (backend == "nomad") ''
      for codec in ["none", "zstd"]:
          for latency in [0, 50]:
              gateway.succeed("sed '/system = /a transfer_compression = \\\"" + codec + "\\\"' /etc/telchar/nomad.toml > /var/lib/telchar-import/telchar.toml; systemctl restart telchar-daemon.service")
              gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
              run_benchmark(gateway, worker, stock_client, backend, workload_file, port, driver.out_dir, codec + "-" + str(latency), latency)
    ''}
    print(stock_client.succeed("${pkgs.python3}/bin/python3 ${../../../tests/nixos/transfer-compression.py} ${pkgs.hello}", timeout=600))
    stock_client.succeed("mkdir -p /var/lib/transfer-cache; nix --extra-experimental-features nix-command copy --to file:///var/lib/transfer-cache ${pkgs.hello}")
    stock_client.succeed("${pkgs.python3}/bin/python3 -m http.server 8080 --bind 0.0.0.0 --directory /var/lib/transfer-cache >/run/transfer-cache.log 2>&1 </dev/null &")
    stock_client.wait_for_open_port(8080)
    cache_ip = gateway.succeed("getent ahostsv4 stock-client | cut -d' ' -f1 | sort -u").strip()
    for node in [gateway, worker]:
        node.succeed("cp /etc/nix/nix.conf /run/cache-nix.conf; printf '\\nsubstituters = http://" + cache_ip + ":8080\\nrequire-sigs = false\\n' >> /run/cache-nix.conf; ln -sfn /run/cache-nix.conf /etc/nix/nix.conf; systemctl restart nix-daemon.service")
    run_benchmark(gateway, worker, stock_client, backend, workload_file, port, driver.out_dir, "cache")
    import time
    for node in [gateway, worker]:
        start = time.monotonic()
        node.succeed("nix-store --realise ${pkgs.hello}")
        print("CACHE_HIT " + backend + " " + node.name + " " + str(time.monotonic() - start))
    print("CACHE_REQUESTS " + backend + " " + stock_client.succeed("cat /run/transfer-cache.log"))
  '';
in
{
  nixos-input-source-ssh = harness.mkStaticSshBuildTest {
    name = "telchar-input-source-ssh";
    builderSystem = "aarch64-linux";
    nodeModules = {
      gateway = inputInstruments;
      builder = inputInstruments;
      stock-client.environment.systemPackages = [ pkgs.python3 ];
    };
    testScript = inputScript "ssh";
  };
  nixos-input-source-nomad = harness.mkNomadGatewayTest {
    name = "telchar-input-source-nomad";
    worker = inputWorker;
    nodeModules = {
      gateway = inputInstruments;
      nomad-client = inputInstruments;
      stock-client.environment.systemPackages = [ pkgs.python3 ];
    };
    testScript = inputScript "nomad";
  };
  nixos-transfer-benchmark-nomad = harness.mkNomadGatewayTest {
    name = "telchar-transfer-benchmark-nomad";
    worker = instrument nomadWorker;
    nodeModules = {
      gateway = instruments;
      nomad-client = instruments;
      stock-client = {
        system.extraDependencies = [ pkgs.hello ];
      };
    };
    testScript = script "nomad";
  };
  nixos-transfer-benchmark-ssh = harness.mkStaticSshBuildTest {
    name = "telchar-transfer-benchmark-ssh";
    builderSystem = "aarch64-linux";
    nodeModules = {
      gateway = instruments;
      builder = instruments;
      stock-client = {
        system.extraDependencies = [ pkgs.hello ];
      };
    };
    testScript = script "ssh";
  };
}
