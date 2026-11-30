# Separate stores and a FIFO-held parent transfer qualify early dependent execution.
{ pkgs, telchar, ... }:
let
  gatedTelchar = telchar.overrideAttrs (previous: {
    postPatch = (previous.postPatch or "") + ''
      ${pkgs.python3}/bin/python3 ${../../../tests/nixos/speculative-transfer-gate.py} .
    '';
  });
  harness = import ../../../tests/nixos/lib.nix {
    inherit pkgs;
    telchar = gatedTelchar;
  };
  hook = pkgs.writeShellScript "record-build-outputs" ''
    ${pkgs.coreutils}/bin/cat >> /var/lib/telchar-gates/published
  '';
  workload = pkgs.writeText "speculative-chain.nix" ''
    { sample }:
    let
      parent = derivation {
        name = "''${sample}-speculative-parent";
        system = "aarch64-linux";
        builder = builtins.storePath "${pkgs.runtimeShell}";
        args = [ "-c" "printf parent > $out" ];
      };
      child = derivation {
      name = "''${sample}-speculative-child";
      system = "aarch64-linux";
      builder = builtins.storePath "${pkgs.runtimeShell}";
      inherit parent;
      args = [ "-c" "set -eu; read value < $parent || test -n \"$value\"; test \"$value\" = parent; printf started > /var/lib/telchar-gates/child-started; ''${if sample == "discard-running" then "read release < /var/lib/telchar-gates/child-release;" else ""} printf child > $out" ];
      };
    in if sample == "chain" || sample == "discard-chain" then derivation {
      name = "''${sample}-speculative-grandchild";
      system = "aarch64-linux";
      builder = builtins.storePath "${pkgs.runtimeShell}";
      inherit child;
      args = [ "-c" "set -eu; read value < $child || test -n \"$value\"; test \"$value\" = child; printf started > /var/lib/telchar-gates/grandchild-started; printf grandchild > $out" ];
    } else child
  '';
in
harness.mkStaticSshBuildTest {
  name = "telchar-speculative-ssh-dependents";
  builderSystem = "aarch64-linux";
  backendCapacity = 3;
  builderConfig = {
    nix.settings.max-jobs = 3;
    nix.settings.extra-sandbox-paths = [ "/var/lib/telchar-gates" ];
    systemd.tmpfiles.rules = [ "d /var/lib/telchar-gates 1777 root root -" ];
  };
  gatewayConfig = {
    environment.etc."telchar/record-build-outputs".source = hook;
    systemd.tmpfiles.rules = [ "d /var/lib/telchar-gates 0700 telchar-ingress telchar -" ];
  };
  testScript = ''
    import shlex
    quote = shlex.quote
    ssh = "HOME=/root NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR' "
    nix = ssh + "nix --extra-experimental-features nix-command --option substituters \"\" "
    store = "ssh-ng://telchar-ingress@gateway"
    query = "sudo -u postgres psql -d telchar-ingress -Atc "
    for sample in ["enabled", "disabled", "saturated", "chain", "timeout", "promotion", "discard", "discard-running", "discard-chain", "discard-keep-going", "discard-stop", "discard-cancel", "restart", "restart-wait", "restart-discard"]:
        print("SPECULATIVE_SAMPLE " + sample, flush=True)
        enabled = sample != "disabled"
        failed = sample.startswith("discard")
        gateway.succeed("systemctl stop telchar-daemon; cp /etc/telchar/telchar.toml /var/lib/telchar-gates/config-base")
        gateway.succeed("printf 'direct_store_speculative_dependents = " + str(enabled).lower() + "\\n' > /var/lib/telchar-gates/config; cat /var/lib/telchar-gates/config-base >> /var/lib/telchar-gates/config; cp /var/lib/telchar-gates/config /var/lib/telchar-gates/config-base")
        gateway.succeed("mkdir -p /run/systemd/system/telchar-daemon.service.d; printf '[Service]\\nEnvironment=TELCHAR_CONFIG=/var/lib/telchar-gates/config\\n' > /run/systemd/system/telchar-daemon.service.d/speculative.conf; systemctl daemon-reload; rm -f /var/lib/telchar-gates/parent-collecting /var/lib/telchar-gates/parent-release; mkfifo /var/lib/telchar-gates/parent-release; chown telchar-ingress:telchar /var/lib/telchar-gates/config /var/lib/telchar-gates/parent-release; systemctl start telchar-daemon")
        policy = {
            "discard-keep-going": 'direct_store_keep_going = true\\n',
            "discard-stop": 'direct_store_continue_after_failure = false\\n',
            "discard-cancel": 'running_disconnect_policy = "cancel-running"\\n',
        }.get(sample, "")
        if policy:
            gateway.succeed("systemctl stop telchar-daemon; printf %b " + quote(policy) + " > /var/lib/telchar-gates/policy; cat /var/lib/telchar-gates/config >> /var/lib/telchar-gates/policy; cp /var/lib/telchar-gates/policy /var/lib/telchar-gates/config; chown telchar-ingress:telchar /var/lib/telchar-gates/config; systemctl start telchar-daemon")
        if sample == "saturated":
            gateway.succeed("systemctl stop telchar-daemon; sed -i 's/maximum_concurrent_builds = 3/maximum_concurrent_builds = 1/' /var/lib/telchar-gates/config; systemctl start telchar-daemon")
        gateway.succeed("systemctl stop telchar-daemon; printf '\\n[post_build_hook]\\nexecutable = \"${hook}\"\\n' >> /var/lib/telchar-gates/config; systemctl start telchar-daemon")
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
        gateway.succeed("rm -f /var/lib/telchar-gates/fail-parent /var/lib/telchar-gates/expire-promotion /var/lib/telchar-gates/promotion-ready /var/lib/telchar-gates/promotion-release")
        if sample == "promotion":
            gateway.succeed("touch /var/lib/telchar-gates/expire-promotion; mkfifo /var/lib/telchar-gates/promotion-release; chown telchar-ingress:telchar /var/lib/telchar-gates/promotion-release")
        if failed:
            gateway.succeed("touch /var/lib/telchar-gates/fail-parent")
        builder.succeed("rm -f /var/lib/telchar-gates/child-started /var/lib/telchar-gates/grandchild-started")
        if sample == "discard-running":
            builder.succeed("mkfifo /var/lib/telchar-gates/child-release; chmod 666 /var/lib/telchar-gates/child-release")
        child = stock_client.succeed("nix-instantiate ${workload} --argstr sample " + sample).strip()
        graph = stock_client.succeed("nix-store -qR " + quote(child)).splitlines()
        parent = next(path for path in graph if path.endswith("-speculative-parent.drv"))
        parent_output = stock_client.succeed("nix-store -q --outputs " + quote(parent)).strip()
        child_output = stock_client.succeed("nix-store -q --outputs " + quote(child)).strip()
        stock_client.succeed(nix + "copy --to " + store + " " + quote(child))
        command = nix + "build --store " + store + " --no-link " + quote(child + "^*")
        stock_client.succeed("(status=0; " + command + " >/tmp/" + sample + ".out 2>/tmp/" + sample + ".err || status=$?; echo $status >/tmp/" + sample + ".status) >/tmp/" + sample + ".launch 2>&1 &")
        gateway.wait_until_succeeds("test -e /var/lib/telchar-gates/parent-collecting")
        gateway.succeed(query + quote("select state from shared_builds where derivation_path = '" + parent + "'") + " | grep -qx collecting")
        gateway.fail("nix-store --check-validity " + quote(parent_output))
        if enabled and sample != "saturated":
            builder.wait_until_succeeds("test -e /var/lib/telchar-gates/child-started")
            if sample == "discard-running":
                gateway.succeed(query + quote("select state from shared_builds where derivation_path = '" + child + "'") + " | grep -qx running")
                gateway.succeed("printf release > /var/lib/telchar-gates/parent-release")
                stock_client.wait_until_succeeds("test -e /tmp/" + sample + ".status", timeout=60)
                stock_client.succeed("test $(cat /tmp/" + sample + ".status) -ne 0; grep -q 'BuildDerivation execution failed' /tmp/" + sample + ".err")
                gateway.succeed(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "' and state = 'failed' and failure_classification = 'dependency-failure'") + " | grep -qx 1")
                assert child_output not in gateway.succeed("nix-store --gc --print-roots")
                gateway.fail("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published")
                gateway.succeed(query + quote("select count(*) from output_producers where store_path = '" + child_output + "'") + " | grep -qx 0")
                gateway.fail("nix-store --check-validity " + quote(child_output))
                continue
            gateway.wait_until_succeeds(query + quote("select state from shared_builds where derivation_path = '" + child + "'") + " | grep -qx provisional")
            gateway.succeed("nix-store --check-validity " + quote(child_output))
            stock_client.fail(nix + "path-info --store " + store + " " + quote(child_output))
            if sample == "enabled":
                stock_client.succeed("${pkgs.python3}/bin/python3 ${../../../tests/nixos/provisional-ensure-path.py} " + quote(child_output))
            missing = stock_client.succeed(command + " --dry-run 2>&1")
            assert child in missing, missing
            roots = gateway.succeed("nix-store --gc --print-roots")
            assert child_output not in roots, roots
            gateway.fail("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published")
            gateway.succeed(query + quote("select count(*) from store_leases where store_path = '" + child_output + "' and purpose = 'output'") + " | grep -qx 0")
            gateway.succeed(query + quote("select count(*) from output_producers where store_path = '" + child_output + "'") + " | grep -qx 0")
            if sample == "chain":
                descendant = stock_client.succeed("nix-instantiate --expr " + quote('let dep = import ${workload} { sample = "chain"; }; in derivation { name = "descendant-plan"; system = "aarch64-linux"; builder = "${pkgs.runtimeShell}"; inherit dep; args = [ "-c" "printf descendant > $out" ]; }')).strip()
                stock_client.succeed(nix + "copy --to " + store + " " + quote(descendant))
                descendant_plan = stock_client.succeed(nix + "build --store " + store + " --no-link --dry-run " + quote(descendant + "^*") + " 2>&1")
                assert child in descendant_plan, descendant_plan
            if sample in ["chain", "discard-chain"]:
                middle = next(path for path in graph if path.endswith("-speculative-child.drv"))
                builder.succeed("test -e /var/lib/telchar-gates/grandchild-started")
                gateway.succeed(query + quote("select state from shared_builds where derivation_path = '" + middle + "'") + " | grep -qx provisional")
                middle_output = stock_client.succeed("nix-store -q --outputs " + quote(middle)).strip()
                assert middle_output not in roots, roots
                gateway.succeed(query + quote("select count(*) from output_producers where store_path = '" + middle_output + "'") + " | grep -qx 0")
            if sample == "enabled":
                stock_client.succeed("(status=0; " + command + " >/tmp/follower.out 2>/tmp/follower.err || status=$?; echo $status >/tmp/follower.status) >/tmp/follower.launch 2>&1 &")
                stock_client.wait_until_succeeds("grep -q 'identical build already in progress' /tmp/follower.err", timeout=60)
                stock_client.fail("test -e /tmp/follower.status")
                roots = gateway.succeed("nix-store --gc --print-roots")
                assert child_output not in roots, roots
            stock_client.fail("test -e /tmp/" + sample + ".status")
        else:
            builder.fail("test -e /var/lib/telchar-gates/child-started")
            gateway.succeed(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "'") + " | grep -qx 0")
        if sample == "timeout":
            gateway.succeed(query + quote("update speculative_deadlines set deadline = clock_timestamp() - interval '1 second' where attempt_id in (select attempt_id from shared_build_attempts where derivation_path = '" + child + "')"))
            gateway.wait_until_succeeds(query + quote("select state from shared_builds where derivation_path = '" + child + "' and failure_classification = 'timeout'") + " | grep -qx failed")
            gateway.fail("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published")
            roots = gateway.succeed("nix-store --gc --print-roots")
            assert child_output not in roots, roots
        if sample in ["restart", "restart-wait", "restart-discard"]:
            deadline = gateway.succeed(query + quote("select deadline::text from speculative_deadlines d join shared_build_attempts a using (attempt_id) where a.derivation_path = '" + child + "'")).strip()
            gateway.succeed("systemctl stop --no-block telchar-daemon")
            kill_status, kill_output = gateway.execute("systemctl kill --kill-whom=all --signal=SIGKILL telchar-daemon 2>&1")
            if kill_status != 0:
                assert any(message in kill_output for message in ["No such process", "not running", "not loaded"]), kill_output
            gateway.wait_until_succeeds("test $(systemctl show -p ActiveState --value telchar-daemon) = inactive || test $(systemctl show -p ActiveState --value telchar-daemon) = failed")
            if sample == "restart-discard":
                builder.succeed("nsenter -t $(systemctl show -p MainPID --value nix-daemon) -m -- sh -c " + quote("chmod u+w " + quote(parent_output) + "; printf corrupt > " + quote(parent_output)))
            if sample == "restart-wait":
                gateway.succeed("mkfifo /var/lib/telchar-gates/recovery-release; chown telchar-ingress:telchar /var/lib/telchar-gates/recovery-release")
            gateway.succeed("systemctl start --no-block telchar-daemon")
            if sample == "restart-wait":
                gateway.wait_until_succeeds("test -e /var/lib/telchar-gates/recovery-waiting", timeout=60)
                gateway.succeed(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "' and state = 'provisional'") + " | grep -qx 1")
                assert gateway.succeed(query + quote("select deadline::text from speculative_deadlines d join shared_build_attempts a using (attempt_id) where a.derivation_path = '" + child + "'")).strip() == deadline
                assert child_output not in gateway.succeed("nix-store --gc --print-roots")
                gateway.fail("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published")
                gateway.succeed("printf release > /var/lib/telchar-gates/recovery-release")
            try:
                gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock", timeout=60)
            except Exception:
                print(gateway.succeed("journalctl -u telchar-daemon --no-pager -n 100"))
                raise
            if sample == "restart-discard":
                gateway.wait_until_succeeds(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "' and state = 'failed' and failure_classification = 'dependency-failure'") + " | grep -qx 1", timeout=60)
                roots = gateway.succeed("nix-store --gc --print-roots")
                assert child_output not in roots, roots
                gateway.succeed(query + quote("select count(*) from output_producers where store_path = '" + child_output + "'") + " | grep -qx 0")
                gateway.fail("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published")
                stock_client.wait_until_succeeds("test -e /tmp/" + sample + ".status", timeout=60)
                stock_client.succeed("test $(cat /tmp/" + sample + ".status) -ne 0")
                gateway.succeed("nix-store --gc")
                gateway.fail("nix-store --check-validity " + quote(child_output))
                continue
            gateway.wait_until_succeeds(query + quote("select count(*) from shared_builds where derivation_path in ('" + parent + "','" + child + "') and state = 'succeeded'") + " | grep -qx 2", timeout=60)
            assert gateway.succeed(query + quote("select deadline::text from speculative_deadlines d join shared_build_attempts a using (attempt_id) where a.derivation_path = '" + child + "'")).strip() == deadline
            stock_client.wait_until_succeeds("test -e /tmp/" + sample + ".status", timeout=60)
            stock_client.succeed("test $(cat /tmp/" + sample + ".status) -ne 0")
            stock_client.succeed(command)
            gateway.succeed("nix-store --verify-path " + quote(parent_output) + " " + quote(child_output))
            gateway.wait_until_succeeds("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published", timeout=60)
            continue
        gateway.succeed("printf release > /var/lib/telchar-gates/parent-release")
        if sample == "promotion":
            gateway.wait_until_succeeds("test -e /var/lib/telchar-gates/promotion-ready")
            gateway.succeed(query + quote("update speculative_deadlines set deadline = clock_timestamp() - interval '1 second' where attempt_id in (select attempt_id from shared_build_attempts where derivation_path = '" + child + "')"))
            gateway.succeed("printf release > /var/lib/telchar-gates/promotion-release")
        try:
            stock_client.wait_until_succeeds("test -e /tmp/" + sample + ".status", timeout=60)
        except Exception:
            print(gateway.succeed("journalctl -u telchar-daemon --no-pager -n 100"))
            print(gateway.succeed(query + quote("select derivation_path,state,failure_classification from shared_builds")))
            print(stock_client.succeed("cat /tmp/" + sample + ".err"))
            raise
        if failed or sample in ["timeout", "promotion"]:
            stock_client.succeed("test $(cat /tmp/" + sample + ".status) -ne 0")
            expected_error = "BuildDerivation execution failed" if failed else "speculative build deadline expired"
            stock_client.succeed("grep -F " + quote(expected_error) + " /tmp/" + sample + ".err")
            classification = "dependency-failure" if failed else "timeout"
            gateway.wait_until_succeeds(query + quote("select count(*) from shared_builds where derivation_path = '" + child + "' and state = 'failed' and failure_classification = '" + classification + "'") + " | grep -qx 1")
            roots = gateway.succeed("nix-store --gc --print-roots")
            assert child_output not in roots, roots
            gateway.succeed(query + quote("select count(*) from output_producers where store_path = '" + child_output + "'") + " | grep -qx 0")
            if sample == "discard-chain":
                gateway.wait_until_succeeds(query + quote("select count(*) from shared_builds where derivation_path = '" + middle + "' and state = 'failed' and failure_classification = 'dependency-failure'") + " | grep -qx 1", timeout=60)
                assert middle_output not in gateway.succeed("nix-store --gc --print-roots")
                gateway.fail("grep -F " + quote(middle_output) + " /var/lib/telchar-gates/published")
                gateway.succeed(query + quote("select count(*) from output_producers where store_path = '" + middle_output + "'") + " | grep -qx 0")
            gateway.succeed("nix-store --gc")
            gateway.fail("nix-store --check-validity " + quote(child_output))
            if sample == "discard-chain":
                gateway.fail("nix-store --check-validity " + quote(middle_output))
        else:
            stock_client.succeed("test $(cat /tmp/" + sample + ".status) -eq 0 || { cat /tmp/" + sample + ".err >&2; exit 1; }")
            gateway.succeed(query + quote("select count(*) from shared_builds where derivation_path in ('" + parent + "','" + child + "') and state = 'succeeded'") + " | grep -qx 2")
            gateway.succeed("nix-store --verify-path " + quote(parent_output) + " " + quote(child_output))
            gateway.wait_until_succeeds("grep -F " + quote(child_output) + " /var/lib/telchar-gates/published")
            if sample == "enabled":
                stock_client.wait_until_succeeds("test -e /tmp/follower.status")
                stock_client.succeed("test $(cat /tmp/follower.status) -eq 0 || { cat /tmp/follower.err >&2; exit 1; }")
  '';
}
