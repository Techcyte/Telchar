# Cold long-chain comparison with explicit disposable validation delay.
{ pkgs, telchar, ... }:
let
  harness = import ../../../tests/nixos/lib.nix {
    inherit pkgs;
    telchar = telchar.overrideAttrs (previous: {
      postPatch = (previous.postPatch or "") + ''
        ${pkgs.python3}/bin/python3 ${../../../tests/nixos/speculative-benchmark-delay.py} .
      '';
    });
  };
  workload = pkgs.writeText "speculative-benchmark.nix" ''
    { sample }:
    let
      node = index: dependency: derivation {
        name = "speculation-''${sample}-''${toString index}";
        system = "aarch64-linux";
        builder = builtins.storePath "${pkgs.runtimeShell}";
        inherit dependency;
        args = [ "-c" "set -eu; if test -n \"$dependency\"; then test -s $dependency; fi; printf chain > $out" ];
      };
    in builtins.foldl' (previous: index: node index previous) "" (builtins.genList (n: n) 8)
  '';
in
harness.mkStaticSshBuildTest {
  name = "telchar-speculative-long-chain-benchmark";
  builderSystem = "aarch64-linux";
  backendCapacity = 8;
  builderConfig.nix.settings.max-jobs = 8;
  testScript = ''
    import json
    import shlex
    import time
    from pathlib import Path
    quote = shlex.quote
    ssh = "HOME=/root NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR' "
    nix = ssh + 'nix --extra-experimental-features nix-command --option substituters "" '
    store = "ssh-ng://telchar-ingress@gateway"
    query = "sudo -u postgres psql -d telchar-ingress -Atc "
    rows = []
    for enabled in [False, True]:
        gateway.succeed("systemctl stop telchar-daemon; printf 'direct_store_speculative_dependents = " + str(enabled).lower() + "\\n' > /run/speculative-benchmark.toml; cat /etc/telchar/telchar.toml >> /run/speculative-benchmark.toml; chmod 644 /run/speculative-benchmark.toml")
        gateway.succeed("mkdir -p /run/systemd/system/telchar-daemon.service.d; printf '[Service]\\nEnvironment=TELCHAR_CONFIG=/run/speculative-benchmark.toml\\n' > /run/systemd/system/telchar-daemon.service.d/benchmark.conf; systemctl daemon-reload; systemctl start telchar-daemon")
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
        for sample in range(3):
            label = str(enabled).lower() + "-" + str(sample)
            drv = stock_client.succeed("nix-instantiate ${workload} --argstr sample " + label).strip()
            outputs = stock_client.succeed("nix-store -q --outputs " + quote(drv)).splitlines()
            gateway.fail("nix-store --check-validity " + quote(outputs[0]))
            stock_client.succeed(nix + "copy --to " + store + " " + quote(drv))
            started = time.monotonic()
            stock_client.succeed(nix + "build --store " + store + " --no-link " + quote(drv + "^*"), timeout=180)
            elapsed = time.monotonic() - started
            pattern = "%speculation-" + label + "-%"
            counts = gateway.succeed(query + quote("select count(*) from shared_builds where derivation_path like '" + pattern + "' and state = 'succeeded'")).strip()
            assert counts == "8", counts
            overlap = gateway.succeed(query + quote("select count(*) from provisional_prerequisites p join shared_build_attempts a on a.attempt_id = p.attempt_id where a.derivation_path like '" + pattern + "'")).strip()
            assert (int(overlap) > 0) == enabled, overlap
            rows.append(dict(enabled=enabled, sample=sample, nodes=8, seconds=elapsed, prerequisite_links=int(overlap), validation_delay_seconds=1))
            print("SPECULATIVE_BENCHMARK " + json.dumps(rows[-1]))
    Path(driver.out_dir, "speculative-benchmark.json").write_text(json.dumps(rows, indent=2))
  '';
}
