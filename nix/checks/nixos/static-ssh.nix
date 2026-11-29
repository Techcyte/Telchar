# Defines static SSH fixture, backend, and gateway checks.
{
  pkgs,
  telchar,
  clientPackage ? pkgs.nix,
  ...
}:
{
  nixos-static-ssh-fixture =
    let
      harness = import ../../../tests/nixos/lib.nix {
        inherit pkgs;
        telchar = telchar;
      };
    in
    harness.mkStaticSshFixtureTest {
      name = "telchar-nixos-static-ssh-fixture";
      testScript = ''
        start_all()
      '';
    };
  nixos-static-ssh-build =
    let
      harness = import ../../../tests/nixos/lib.nix {
        inherit pkgs;
        telchar = telchar;
      };
      remoteOnlyDerivation = pkgs.writeText "telchar-static-ssh-build.nix" ''
        { sample ? 0 }:
        let
          dependency = builtins.toFile "telchar-cold-dependency" "static-ssh-source";
          candidates = builtins.genList (index:
            builtins.toFile "telchar-cold-parent-''${toString index}" dependency
          ) 64;
          parent = builtins.head (builtins.filter (path: builtins.lessThan path dependency) candidates);
        in derivation {
          name = "telchar-static-ssh-build-''${toString sample}";
          system = "aarch64-linux";
          builder = builtins.storePath "${pkgs.runtimeShell}";
          input = parent;
          args = [ "-c" "printf 'static-ssh-build-log\\n' >&2; read dependency < $input || test -n \"$dependency\"; read content < $dependency || test -n \"$content\"; printf '%s' \"$content\" > $out" ];
        }
      '';
    in
    harness.mkStaticSshBuildTest {
      name = "telchar-nixos-static-ssh-build";
      builderSystem = "aarch64-linux";
      testScript = ''
        stock_client.succeed("cp ${remoteOnlyDerivation} /tmp/static-ssh-build.nix")
        derivation_path = stock_client.succeed("nix-instantiate /tmp/static-ssh-build.nix").strip()
        gateway.succeed("test \"$(nix-instantiate ${remoteOnlyDerivation})\" = '" + derivation_path + "'")
        inputs = stock_client.succeed("nix-store -q --references '" + derivation_path + "'").splitlines()
        parent = next(path for path in inputs if "-telchar-cold-parent-" in path)
        dependency = stock_client.succeed("cat '" + parent + "'").strip()
        assert parent < dependency, "fixture must stage referrer before dependency in lexical order"
        for path in [parent, dependency]:
            builder.fail("nix-store --check-validity '" + path + "'")
        stock_client.succeed("HOME=/root NIX_CONFIG='substituters =' NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null' timeout -s KILL 20 nix --extra-experimental-features nix-command build --no-link --print-build-logs --print-out-paths --max-jobs 0 --builders 'ssh-ng://telchar-ingress@gateway aarch64-linux' --file /tmp/static-ssh-build.nix > /tmp/static-ssh-build.out 2>&1 || { cat /tmp/static-ssh-build.out >&2; exit 1; }")
        stock_client.succeed("grep -Fq 'static-ssh-build-log' /tmp/static-ssh-build.out")
        gateway.wait_until_succeeds("sudo -u telchar-ingress psql -At -d telchar-ingress -c \"SELECT count(*) FROM attempt_log_archives l JOIN shared_build_attempts a USING (attempt_id) WHERE a.derivation_path = '" + derivation_path + "' AND l.state = 'available' AND l.complete\" | grep -qx 1")
        log_path = gateway.succeed("sudo -u telchar-ingress psql -At -d telchar-ingress -c \"SELECT l.object_key FROM attempt_log_archives l JOIN shared_build_attempts a USING (attempt_id) WHERE a.derivation_path = '" + derivation_path + "'\"").strip()
        gateway.succeed("${pkgs.zstd}/bin/zstd -dc '" + log_path + "' | grep -Fq static-ssh-build-log")
        output_path = stock_client.succeed("tail -n 1 /tmp/static-ssh-build.out").strip()
        stock_client.succeed("test \"$(cat " + output_path + ")\" = static-ssh-source")
        builder.succeed("grep -Eq '^original_command=nix-daemon --stdio' /var/lib/telchar-builder/forced-command-evidence")
        gateway.succeed("nix-store --verify-path '" + output_path + "'")
        import shlex
        def build_sample(sample, success=True):
            drv = stock_client.succeed("nix-instantiate /tmp/static-ssh-build.nix --arg sample " + str(sample)).strip()
            command = "HOME=/root NIX_CONFIG='substituters =' NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null' timeout 60 nix --extra-experimental-features nix-command build --no-link --print-out-paths --max-jobs 0 --builders 'ssh-ng://telchar-ingress@gateway aarch64-linux' " + shlex.quote(drv + "^*")
            if success:
                output = stock_client.succeed(command).strip()
                gateway.succeed("nix-store --verify-path " + shlex.quote(output))
                assert stock_client.succeed("cat " + shlex.quote(output)).strip() == "static-ssh-source"
            else:
                stock_client.fail(command)
        # Authorized-key removal does not terminate authenticated connections.
        # A successful build here exercises reuse through the real SSH server.
        builder.succeed("cp /var/lib/telchar-builder/.ssh/authorized_keys /run/authorized-keys; truncate -s 0 /var/lib/telchar-builder/.ssh/authorized_keys")
        build_sample(1)
        gateway.succeed("sudo -u telchar-ingress ssh-keygen -q -t ed25519 -N \"\" -f /var/lib/telchar-static-ssh/identity-rotation")
        rotated_key = gateway.succeed("cat /var/lib/telchar-static-ssh/identity-rotation.pub").strip()
        builder.succeed("printf 'command=\"/etc/telchar-static-ssh/forced-command\",restrict %s\\n' " + shlex.quote(rotated_key) + " > /var/lib/telchar-builder/.ssh/authorized_keys")
        gateway.succeed("mv /var/lib/telchar-static-ssh/identity-rotation /var/lib/telchar-static-ssh/identity; mv /var/lib/telchar-static-ssh/identity-rotation.pub /var/lib/telchar-static-ssh/identity.pub")
        build_sample(2)
        gateway.succeed("cp /var/lib/telchar-static-ssh/known-hosts /run/known-hosts; truncate -s 0 /var/lib/telchar-static-ssh/known-hosts")
        build_sample(3, success=False)
        gateway.succeed("cat /run/known-hosts > /var/lib/telchar-static-ssh/known-hosts")
        build_sample(4)
        # Kill only fixture-owned remote stdio daemons while no build is active.
        builder.succeed("ps -eo pid,user,args; pkill -f '^/nix/store/[^ ]+/bin/nix-daemon --stdio$'")
        build_sample(5)
      '';
    };
  nixos-direct-store-dependencies =
    let
      harness = import ../../../tests/nixos/lib.nix {
        inherit pkgs telchar clientPackage;
      };
      derivations = pkgs.writeText "telchar-direct-store-dependencies.nix" ''
        { name ? "direct", fail ? false }:
        let
          make = suffix: inputs: command: derivation ({
            name = "telchar-''${name}-''${suffix}";
            system = "aarch64-linux";
            builder = builtins.storePath "${pkgs.runtimeShell}";
            args = [ "-c" command ];
          } // inputs);
          leaf = make "leaf" {} (if fail then "exit 7" else "printf leaf > $out");
          middle = make "middle" { inherit leaf; } "read value < $leaf; printf '%s-middle' $value > $out";
        in make "root" { inherit leaf middle; } "read value < $middle; printf '%s-root' $value > $out"
      '';
      multipleDerivations = pkgs.writeText "telchar-direct-store-multiple.nix" ''
        { name, fail ? false }:
        let
          make = suffix: inputs: command: derivation ({
            name = "telchar-multiple-''${name}-''${suffix}";
            system = "aarch64-linux";
            builder = builtins.storePath "${pkgs.runtimeShell}";
            args = [ "-c" command ];
          } // inputs);
          leaf = make "leaf" {} "printf leaf > $out";
          first = make "first" { inherit leaf; } (if fail then "exit 7" else "printf first > $out");
          second = make "second" { inherit leaf first; } "printf second > $out";
          unrelated = make "unrelated" { inherit leaf; } (if fail then "while [ ! -e /var/lib/telchar-gates/''${name}-release ]; do :; done; printf unrelated > $out" else "printf unrelated > $out");
        in [ first second unrelated ]
      '';
      # Three ready leaves exceed the session cap of two. Builder-written gates
      # distinguish actual Nix execution from database admission alone.
      wideGraph = pkgs.writeText "telchar-direct-store-wide.nix" ''
        let
          make = suffix: inputs: command: derivation ({
            name = "telchar-wide-''${suffix}";
            system = "aarch64-linux";
            builder = builtins.storePath "${pkgs.runtimeShell}";
            args = [ "-c" command ];
          } // inputs);
          leaf = index: make "leaf-''${toString index}" {} "set -eu; printf started > /var/lib/telchar-gates/wide/leaf-''${toString index}.started; while [ ! -e /var/lib/telchar-gates/wide/leaves-release ]; do :; done; printf 'leaf-''${toString index}\\n' > $out";
          leaves = builtins.genList leaf 3;
        in make "root" {
          first = builtins.elemAt leaves 0;
          second = builtins.elemAt leaves 1;
          third = builtins.elemAt leaves 2;
        } "set -eu; read a < $first; read b < $second; read c < $third; test \"$a $b $c\" = 'leaf-0 leaf-1 leaf-2'; printf started > /var/lib/telchar-gates/wide/root.started; while [ ! -e /var/lib/telchar-gates/wide/root-release ]; do :; done; printf wide-complete > $out"
      '';
      multipleFlake = pkgs.writeTextDir "flake.nix" ''
        {
          outputs = { self }: let
            targets = import ${multipleDerivations} { name = "eval-store"; };
          in {
            packages.x86_64-linux.a = builtins.elemAt targets 0;
            packages.x86_64-linux.b = builtins.elemAt targets 2;
          };
        }
      '';
    in
    harness.mkStaticSshBuildTest {
      name = "telchar-nixos-direct-store-dependencies";
      # The builder accepts an ARM platform label using x86 executables.
      builderSystem = "aarch64-linux";
      # Spare backend capacity ensures the graph cap, not the executor, limits
      # the first wave. Each assigned BuildDerivation uses its own connection.
      backendCapacity = 3;
      gatewayConfig.environment.etc."telchar/telchar.toml".text = pkgs.lib.mkBefore ''
        direct_store_max_concurrent_nodes = 2
      '';
      builderConfig = {
        nix.settings.max-jobs = 3;
        nix.settings.extra-sandbox-paths = [ "/var/lib/telchar-gates" ];
        systemd.tmpfiles.rules = [ "d /var/lib/telchar-gates 0755 root root -" ];
      };
      testScript = ''
        import shlex
        stock_client.succeed("nix --version | grep -Fx 'nix (Nix) ${clientPackage.version}'")
        ssh = "HOME=/root NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR' "
        store = "ssh-ng://telchar-ingress@gateway"
        nix = ssh + "timeout 90 nix --extra-experimental-features nix-command --option substituters \"\" "
        builder.succeed("install -d -m 1777 /var/lib/telchar-gates/wide")
        wide_drv = stock_client.succeed("nix-instantiate ${wideGraph}").strip()
        wide_drvs = [path for path in stock_client.succeed("nix-store -qR " + shlex.quote(wide_drv)).splitlines() if path.endswith(".drv")]
        assert len(wide_drvs) == 4, wide_drvs
        wide_outputs = {path: stock_client.succeed("nix-store -q --outputs " + shlex.quote(path)).strip() for path in wide_drvs}
        for output in wide_outputs.values():
            gateway.fail("nix-store --check-validity " + shlex.quote(output))
            builder.fail("nix-store --check-validity " + shlex.quote(output))
        stock_client.succeed(nix + "copy --to " + store + " " + shlex.quote(wide_drv))
        wide_command = ssh + "timeout 180 nix --extra-experimental-features nix-command --option substituters \"\" build --store " + store + " --no-link --print-out-paths " + shlex.quote(wide_drv + "^*")
        stock_client.succeed("(" + wide_command + " >/tmp/wide.out 2>/tmp/wide.err; echo $? >/tmp/wide.status) >/tmp/wide-launch.out 2>&1 &")
        wide_query = "sudo -u postgres psql -d telchar-ingress -Atc "
        running_leaves = wide_query + shlex.quote("select count(*) from shared_builds where derivation_path like '%telchar-wide-leaf-%.drv' and state = 'running'") + " | grep -qx 2"
        # Both Nix builders must be inside their gates while the third ready
        # leaf and the dependent root remain unstarted, before any release.
        gateway.wait_until_succeeds(running_leaves)
        builder.wait_until_succeeds("test $(find /var/lib/telchar-gates/wide -name 'leaf-*.started' | wc -l) -eq 2")
        gateway.succeed(running_leaves)
        gateway.succeed(wide_query + shlex.quote("select count(*) from shared_builds where derivation_path like '%telchar-wide-leaf-%.drv'") + " | grep -qx 2")
        gateway.succeed(wide_query + shlex.quote("select count(*) from shared_builds where derivation_path like '%telchar-wide-root.drv'") + " | grep -qx 0")
        builder.succeed("test ! -e /var/lib/telchar-gates/wide/root.started; test $(find /var/lib/telchar-gates/wide -name 'leaf-*.started' | wc -l) -eq 2")
        stock_client.fail("test -e /tmp/wide.status")
        builder.succeed("touch /var/lib/telchar-gates/wide/leaves-release")
        builder.wait_until_succeeds("test -e /var/lib/telchar-gates/wide/root.started")
        builder.succeed("test $(find /var/lib/telchar-gates/wide -name 'leaf-*.started' | wc -l) -eq 3")
        gateway.succeed(wide_query + shlex.quote("select count(*) from shared_builds where derivation_path like '%telchar-wide-leaf-%.drv' and state = 'succeeded'") + " | grep -qx 3")
        gateway.succeed(wide_query + shlex.quote("select count(*) from shared_builds where derivation_path like '%telchar-wide-root.drv' and state = 'running'") + " | grep -qx 1")
        stock_client.fail("test -e /tmp/wide.status")
        builder.succeed("touch /var/lib/telchar-gates/wide/root-release")
        stock_client.wait_until_succeeds("test -e /tmp/wide.status")
        stock_client.succeed("test $(cat /tmp/wide.status) -eq 0 || { cat /tmp/wide.err >&2; exit 1; }")
        gateway.succeed("test $(cat " + shlex.quote(wide_outputs[wide_drv]) + ") = wide-complete")
        for output in wide_outputs.values():
            gateway.succeed("nix-store --verify-path " + shlex.quote(output))
        gateway.succeed(wide_query + shlex.quote("select count(*) from shared_build_attempts where derivation_path like '%telchar-wide-%.drv'") + " | grep -qx 4")
        roots = {}
        for mode in ["direct", "build-paths", "builders", "failed", "build-paths-failed"]:
            drv = stock_client.succeed("nix-instantiate ${derivations} --argstr name " + mode + " --arg fail " + ("true" if mode.endswith("failed") else "false")).strip()
            roots[mode] = drv
            graph = stock_client.succeed("nix-store -qR " + shlex.quote(drv)).splitlines()
            drvs = [path for path in graph if path.endswith(".drv")]
            assert len(drvs) == 3, drvs
            outputs = {path: stock_client.succeed("nix-store -q --outputs " + shlex.quote(path)).strip() for path in drvs}
            for output in outputs.values():
                gateway.fail("nix-store --check-validity " + shlex.quote(output))
                builder.fail("nix-store --check-validity " + shlex.quote(output))
            if mode != "builders":
                stock_client.succeed(nix + "copy --to " + store + " " + shlex.quote(drv))
            command = nix + "build --no-link --print-out-paths "
            if mode == "builders":
                command += "--max-jobs 0 --builders '" + store + " aarch64-linux' "
            else:
                command += "--store " + store + " "
            if mode.startswith("build-paths"):
                command = ssh + "timeout 90 nix-store --option substituters \"\" --store " + store + " --realise " + shlex.quote(drv)
            else:
                command += shlex.quote(drv + "^*")
            command += " > /tmp/" + mode + ".out 2>/tmp/" + mode + ".err"
            if mode.endswith("failed"):
                stock_client.fail(command)
                for path, output in outputs.items():
                    gateway.fail("nix-store --check-validity " + shlex.quote(output))
                gateway.succeed("sudo -u postgres psql -d telchar-ingress -Atc \"select count(*) from shared_builds where derivation_path like '%telchar-" + mode + "-leaf.drv' and state = 'failed'\" | grep -qx 1")
                gateway.succeed("sudo -u postgres psql -d telchar-ingress -Atc \"select count(*) from shared_builds where derivation_path like '%telchar-" + mode + "-root.drv' or derivation_path like '%telchar-" + mode + "-middle.drv'\" | grep -qx 0")
            else:
                stock_client.succeed(command + " || { cat /tmp/" + mode + ".err >&2; exit 1; }")
                root = outputs[drv]
                gateway.succeed("test \"$(cat " + shlex.quote(root) + ")\" = leaf-middle-root")
                for path, output in outputs.items():
                    gateway.succeed("nix-store --verify-path " + shlex.quote(output))
                gateway.succeed("sudo -u postgres psql -d telchar-ingress -Atc \"select count(*) from shared_build_attempts join shared_builds using (derivation_path) where derivation_path like '%telchar-" + mode + "-%' and shared_builds.state = 'succeeded' and shared_builds.backend_kind = 'static-ssh'\" | grep -qx 3")
        for mode in ["success", "stop", "keep"]:
            targets = stock_client.succeed("nix-instantiate ${multipleDerivations} --argstr name " + mode + " --arg fail " + ("false" if mode == "success" else "true")).splitlines()
            assert len(targets) == 3, targets
            outputs = [stock_client.succeed("nix-store -q --outputs " + shlex.quote(path)).strip() for path in targets]
            for output in outputs:
                gateway.fail("nix-store --check-validity " + shlex.quote(output))
                builder.fail("nix-store --check-validity " + shlex.quote(output))
            stock_client.succeed(nix + "copy --to " + store + " " + " ".join(map(shlex.quote, targets)))
            command = nix + "build --store " + store + " --no-link --print-out-paths " + ("--keep-going " if mode == "keep" else "") + " ".join(shlex.quote(path + "^*") for path in targets)
            command += " >/tmp/multiple-" + mode + ".out 2>/tmp/multiple-" + mode + ".err"
            if mode == "success":
                stock_client.succeed(command + " || { cat /tmp/multiple-success.err >&2; exit 1; }")
                for output in outputs:
                    stock_client.succeed(nix + "copy --no-check-sigs --from " + store + " " + shlex.quote(output))
                    stock_client.succeed("nix-store --verify-path " + shlex.quote(output))
            else:
                stock_client.fail(command)
                gateway.fail("nix-store --check-validity " + shlex.quote(outputs[0]))
                gateway.fail("nix-store --check-validity " + shlex.quote(outputs[1]))
                # The client has exited before the background gate opens.
                gateway.fail("nix-store --check-validity " + shlex.quote(outputs[2]))
                builder.succeed("touch /var/lib/telchar-gates/" + mode + "-release")
                gateway.wait_until_succeeds("nix-store --verify-path " + shlex.quote(outputs[2]))
                stock_client.succeed(nix + "copy --no-check-sigs --from " + store + " " + shlex.quote(outputs[2]))
                stock_client.succeed("nix-store --verify-path " + shlex.quote(outputs[2]))
            gateway.succeed("sudo -u postgres psql -d telchar-ingress -Atc \"select count(*) from shared_build_attempts where derivation_path like '%telchar-multiple-" + mode + "-leaf.drv'\" | grep -qx 1")
        eval_outputs = stock_client.succeed(nix + "--extra-experimental-features flakes build --impure --eval-store auto --store " + store + " --no-link --print-out-paths ${multipleFlake}#a ${multipleFlake}#b").splitlines()
        assert len(eval_outputs) == 2, eval_outputs
        for output in eval_outputs:
            gateway.succeed("nix-store --verify-path " + shlex.quote(output))
        stock_client.succeed(ssh + "timeout 90 nix-store --store " + store + " --realise " + shlex.quote(roots["build-paths"]))
        gateway.succeed("systemctl restart telchar-daemon.service")
        gateway.wait_for_unit("telchar-daemon.service")
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
        stock_client.succeed(nix + "build --store " + store + " --no-link " + shlex.quote(roots["direct"] + "^*") + " >/tmp/reuse.out 2>/tmp/reuse.err || { cat /tmp/reuse.err >&2; exit 1; }")
      '';
    };
  nixos-static-ssh-gateway =
    let
      harness = import ../../../tests/nixos/lib.nix {
        inherit pkgs;
        telchar = telchar;
      };
      gatewayDerivations = pkgs.writeText "telchar-static-ssh-gateway.nix" ''
        let
          make = name: feature: derivation {
            inherit name;
            system = builtins.currentSystem;
            builder = builtins.storePath "${pkgs.runtimeShell}";
            args = [ "-c" "printf '%s-start\\n' \"$name\" >&2; ${pkgs.coreutils}/bin/sleep 2; printf '%s' \"$name\" > $out" ];
            requiredSystemFeatures = feature;
          };
        in
        {
          shared = make "telchar-static-ssh-shared" [ ];
          first = make "telchar-static-ssh-first" [ "primary" ];
          second = make "telchar-static-ssh-second" [ "secondary" ];
        }
      '';
    in
    harness.mkStaticSshGatewayTest {
      name = "telchar-nixos-static-ssh-gateway";
      testScript = ''
        stock_client.succeed("cp ${gatewayDerivations} /tmp/telchar-static-ssh-gateway.nix")
        shared_path = stock_client.succeed("nix-instantiate /tmp/telchar-static-ssh-gateway.nix -A shared").strip()
        stock_client.succeed("ln -s '" + shared_path + "' /tmp/shared-drv-root")
        ssh_options = "NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null'"
        shared_export = stock_client.succeed("nix-store --export '" + shared_path + "' | ${pkgs.coreutils}/bin/base64 -w0").strip()
        gateway.succeed("printf '%s' '" + shared_export + "' | ${pkgs.coreutils}/bin/base64 -d | nix-store --import >/dev/null")
        build = "HOME=/root NIX_CONFIG='substituters =' " + ssh_options + " nix --extra-experimental-features nix-command build --no-link --print-out-paths --max-jobs 0 --builders 'ssh-ng://telchar-ingress@gateway ${pkgs.stdenv.hostPlatform.system} - 2 1 primary,secondary'"
        status, output = stock_client.execute("(" + build + " '" + shared_path + "^*' > /tmp/shared-a.out 2>&1) & a=$!; (" + build + " '" + shared_path + "^*' > /tmp/shared-b.out 2>&1) & b=$!; status=0; wait $a || status=1; wait $b || status=1; test $status -eq 0 || { cat /tmp/shared-a.out /tmp/shared-b.out >&2; exit 1; }")
        if status != 0:
            raise Exception("concurrent shared builds failed: " + output)
        shared_a = stock_client.succeed("nix-store -q --outputs '" + shared_path + "'").strip()
        shared_b = shared_a
        assert shared_a == shared_b
        stock_client.succeed("test \"$(cat '" + shared_a + "')\" = telchar-static-ssh-shared")
        gateway.succeed("sudo -u postgres psql -d telchar-ingress -Atc \"select count(*) from shared_build_attempts join shared_builds using (derivation_path) where expected_outputs::text like '%" + shared_a + "%'\" | grep -qx 1")
        first_drv = stock_client.succeed("nix-instantiate /tmp/telchar-static-ssh-gateway.nix -A first").strip()
        second_drv = stock_client.succeed("nix-instantiate /tmp/telchar-static-ssh-gateway.nix -A second").strip()
        distinct_export = stock_client.succeed("nix-store --export '" + first_drv + "' '" + second_drv + "' | ${pkgs.coreutils}/bin/base64 -w0").strip()
        gateway.succeed("printf '%s' '" + distinct_export + "' | ${pkgs.coreutils}/bin/base64 -d | nix-store --import >/dev/null")
        primary_connections = int(builder_primary.succeed("grep -c '^original_command=nix-daemon --stdio' /var/lib/telchar-builder/forced-command-evidence").strip())
        secondary_connections = int(builder_secondary.succeed("grep -c '^original_command=nix-daemon --stdio' /var/lib/telchar-builder/forced-command-evidence").strip())
        assert primary_connections >= 1
        assert secondary_connections >= 1
        stock_client.succeed("(" + build + " '" + first_drv + "^*' > /tmp/first.out 2>&1) & echo $! > /tmp/first.pid; (" + build + " '" + second_drv + "^*' > /tmp/second.out 2>&1) & echo $! > /tmp/second.pid; status=0; wait $(cat /tmp/first.pid) || status=1; wait $(cat /tmp/second.pid) || status=1; test $status -eq 0 || { cat /tmp/first.out /tmp/second.out >&2; exit 1; }")
        first_output = stock_client.succeed("nix-store -q --outputs '" + first_drv + "'").strip()
        second_output = stock_client.succeed("nix-store -q --outputs '" + second_drv + "'").strip()
        stock_client.succeed("test \"$(cat '" + first_output + "')\" = telchar-static-ssh-first")
        stock_client.succeed("test \"$(cat '" + second_output + "')\" = telchar-static-ssh-second")
        builder_primary.succeed("test $(grep -c '^original_command=nix-daemon --stdio' /var/lib/telchar-builder/forced-command-evidence) -eq " + str(primary_connections + 1))
        builder_secondary.succeed("test $(grep -c '^original_command=nix-daemon --stdio' /var/lib/telchar-builder/forced-command-evidence) -eq " + str(secondary_connections + 1))
        gateway.succeed("nix-store --verify-path '" + shared_a + "' && nix-store --verify-path '" + first_output + "' && nix-store --verify-path '" + second_output + "'")
      '';
    };
}
