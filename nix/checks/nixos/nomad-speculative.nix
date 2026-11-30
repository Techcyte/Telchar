{
  pkgs,
  telchar,
  nomadWorker,
  ...
}:
let
  gateway = telchar.overrideAttrs (previous: {
    postPatch = (previous.postPatch or "") + ''
      ${pkgs.python3}/bin/python3 ${../../../tests/nixos/nomad-transfer-gate.py} .
    '';
  });
  harness = import ../../../tests/nixos/lib.nix {
    inherit pkgs;
    telchar = gateway;
  };
  workload = pkgs.writeText "nomad-speculative-chain.nix" ''
    { sample }:
    let reference = builtins.toFile "''${sample}-closure-reference" "reference";
    parent = derivation {
      name = "''${sample}-speculative-parent";
      system = builtins.currentSystem;
      builder = builtins.storePath "${pkgs.runtimeShell}";
      inherit reference;
      args = [ "-c" "printf '%s' $reference > $out" ];
    };
    in derivation {
      name = "''${sample}-speculative-child";
      system = builtins.currentSystem;
      builder = builtins.storePath "${pkgs.runtimeShell}";
      inherit parent;
      args = [ "-c" "set -eu; read path < $parent || test -n \"$path\"; read value < $path || test -n \"$value\"; test \"$value\" = reference; printf '%s' $path > $out" ];
    }
  '';
in
harness.mkNomadGatewayTest {
  name = "telchar-nomad-speculative-dependents";
  worker = nomadWorker;
  nodeModules.gateway.systemd.tmpfiles.rules = [
    "d /var/lib/telchar-gates 0700 telchar-ingress telchar -"
  ];
  testScript = ''
    import shlex
    quote = shlex.quote
    gateway.succeed("systemctl stop telchar-daemon; sed -i 's/maximum_concurrent_builds = 1/maximum_concurrent_builds = 2/' /var/lib/telchar-import/telchar.toml; cp /var/lib/telchar-import/telchar.toml /var/lib/telchar-gates/config-base")
    for sample in ["shared", "nonshared", "withdraw", "validated"]:
        gateway.succeed("systemctl stop telchar-daemon; cp /var/lib/telchar-gates/config-base /var/lib/telchar-import/telchar.toml; rm -f /var/lib/telchar-gates/parent-collecting /var/lib/telchar-gates/parent-release; mkfifo /var/lib/telchar-gates/parent-release; chown telchar-ingress:telchar /var/lib/telchar-gates/parent-release")
        if sample != "nonshared":
            gateway.succeed("sed -i '/maximum_concurrent_builds = 2/a shared_node_store = true' /var/lib/telchar-import/telchar.toml")
        if sample == "withdraw":
            gateway.succeed("sed -i 's/poll_interval_seconds = 1/poll_interval_seconds = 60/' /var/lib/telchar-import/telchar.toml")
        if sample == "validated":
            gateway.succeed("sed -i '/shared_node_store = true/a speculative_placement_timeout_seconds = 120' /var/lib/telchar-import/telchar.toml")
        gateway.succeed("systemctl start telchar-daemon")
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
        child = stock_client.succeed("nix-instantiate ${workload} --argstr sample " + sample).strip()
        parent = next(path for path in stock_client.succeed("nix-store -qR " + quote(child)).splitlines() if path.endswith("-speculative-parent.drv"))
        child_output = stock_client.succeed("nix-store -q --outputs " + quote(child)).strip()
        nix = "HOME=/root NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR' nix --extra-experimental-features nix-command --option substituters \"\" "
        store = "ssh-ng://telchar-ingress@gateway"
        stock_client.succeed(nix + "copy --to " + store + " " + quote(child))
        stock_client.succeed("rm -f /tmp/chain.status")
        stock_client.succeed("(status=0; " + nix + "build --store " + store + " --no-link " + quote(child + "^*") + " >/tmp/chain.out 2>/tmp/chain.err || status=$?; echo $status >/tmp/chain.status) >/tmp/chain.launch 2>&1 &")
        query = "sudo -u postgres psql -d telchar-ingress -Atc "
        gateway.wait_until_succeeds("test -e /var/lib/telchar-gates/parent-collecting", timeout=60)
        if sample == "shared":
            try:
                gateway.wait_until_succeeds(query + quote("select state from shared_builds where derivation_path = '" + child + "'") + " | grep -qx provisional", timeout=60)
            except Exception:
                print(gateway.succeed("journalctl -u telchar-daemon --no-pager -n 100"))
                print(stock_client.succeed("cat /tmp/chain.err"))
                raise
            gateway.succeed(query + quote("select state from shared_builds where derivation_path = '" + parent + "'") + " | grep -qx collecting")
            reference = next(path for path in stock_client.succeed("nix-store -qR " + quote(child)).splitlines() if path.endswith("-closure-reference"))
            parent_output = stock_client.succeed("nix-store -q --outputs " + quote(parent)).strip()
            gateway.fail("nix-store --check-validity " + quote(parent_output))
            assert reference in gateway.succeed("nix-store -q --references " + quote(child_output)), "child must retain indirect parent reference"
            roots = gateway.succeed("nix-store --gc --print-roots")
            assert child_output not in roots, roots
            stock_client.fail("test -e /tmp/chain.status")
            job = gateway.succeed(query + quote("select backend_execution_id from shared_builds where derivation_path = '" + child + "'")).strip()
            spec = json.loads(nomad_server.succeed("nomad job inspect -namespace telchar -json " + quote(job)))
            node = gateway.succeed(query + quote("select producer_location from shared_build_attempts where derivation_path = '" + parent + "'")).strip()
            assert any(item.get("LTarget") == "$" + "{node.unique.id}" and item.get("RTarget") == node for item in spec["Constraints"]), spec
        elif sample in ["withdraw", "validated"]:
            gateway.wait_until_succeeds(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "' and state = 'running' and backend_execution_id is not null") + " | grep -qx 1", timeout=30)
            pending_job = gateway.succeed(query + quote("select backend_execution_id from shared_builds where derivation_path = '" + child + "'")).strip()
            pending = json.loads(nomad_server.succeed("nomad job inspect -namespace telchar -json " + quote(pending_job)))
            assert any(item.get("RTarget") == "unavailable-qualification-node" for item in pending["Constraints"]), pending
            if sample == "validated":
                gateway.succeed("printf release > /var/lib/telchar-gates/parent-release")
            gateway.wait_until_succeeds(query + quote("select count(*) from shared_build_attempts a join shared_build_attempt_outcomes o using (attempt_id) where a.derivation_path = '" + child + "' and o.classification = 'speculative-placement-withdrawn'") + " | grep -qx 1", timeout=30)
            stopped = json.loads(nomad_server.succeed("nomad job inspect -namespace telchar -json " + quote(pending_job)))
            assert stopped["Stop"], stopped
            if sample == "withdraw":
                stock_client.fail("test -e /tmp/chain.status")
            gateway.succeed(query + quote("select count(*) from nomad_execution_obligations o join shared_build_attempts a using (attempt_id) where a.derivation_path = '" + child + "' and a.backend_execution_id = '" + pending_job + "' and o.resolved_at is null") + " | grep -qx 0")
        else:
            gateway.succeed(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "'") + " | grep -qx 0")
        if sample != "validated":
            gateway.succeed("printf release > /var/lib/telchar-gates/parent-release")
        stock_client.wait_until_succeeds("test -e /tmp/chain.status", timeout=60)
        stock_client.succeed("test $(cat /tmp/chain.status) -eq 0 || { cat /tmp/chain.err >&2; exit 1; }")
        gateway.succeed("nix-store --verify-path " + quote(child_output))
        if sample in ["withdraw", "validated"]:
            job = gateway.succeed(query + quote("select backend_execution_id from shared_builds where derivation_path = '" + child + "'")).strip()
            assert job != pending_job
            placed = json.loads(nomad_server.succeed("nomad job inspect -namespace telchar -json " + quote(job)))
            assert not any(item.get("LTarget") == "$" + "{node.unique.id}" for item in (placed["Constraints"] or [])), placed
  '';
}
