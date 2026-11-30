# Stock-client qualification on independent disposable VM stores.
def qualify_trivial_local(
    gateway, builder, stock_client, fixture_expression, fixture_shell, fixture_tools
):
    # Runs after mkStaticSshBuildTest provisions keys and starts the gateway.
    import hashlib
    import json
    import shlex

    q = shlex.quote
    store = "ssh-ng://telchar-ingress@gateway"
    ssh_opts = "-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null"
    # Use the separately shipped OCI shell adapters for the entire qualification,
    # not the Nix-generated forced command. Its frontend config is independent.
    gateway.succeed(
        'sed -i \'s/command="[^"]*",restrict /restrict /\' /var/lib/telchar-ingress/.ssh/authorized_keys; systemctl start t47-ssh-ingress'
    )
    gateway.wait_for_open_port(2222)
    ssh_opts += " -p 2222"
    fixtures = {
        tag: {
            key: stock_client.succeed(
                "nix-instantiate " + q(fixture_expression) + " -A " + q(tag + "." + key)
            ).strip()
            for key in ["write", "run", "graph"]
        }
        for tag in ["on-direct", "on-builders", "off-direct", "off-builders"]
    }
    base = (
        "HOME=/root NIX_CONFIG="
        + q("substituters =\npost-build-hook =\n")
        + " NIX_SSHOPTS="
        + q(ssh_opts)
        + " timeout -s KILL 180 nix --extra-experimental-features nix-command build"
        + " --no-link --print-out-paths --print-build-logs "
    )
    serial = 0
    all_releases = []

    def sql(statement):
        return gateway.succeed(
            "sudo -u postgres psql -d telchar-ingress -v ON_ERROR_STOP=1 -Atc "
            + q(statement)
        ).strip()

    def lit(value):
        return "'" + value.replace("'", "''") + "'"

    def wait_sql(statement, expected):
        gateway.wait_until_succeeds(
            'test "$(sudo -u postgres psql -d telchar-ingress -v ON_ERROR_STOP=1 -Atc '
            + q(statement)
            + ')" = '
            + q(str(expected)),
            timeout=60,
        )

    def outputs(drv):
        return stock_client.succeed("nix-store -q --outputs " + q(drv)).splitlines()

    def fresh(drv):
        for path in outputs(drv):
            gateway.fail("nix-store --check-validity " + q(path))
            builder.fail("nix-store --check-validity " + q(path))
            stock_client.fail("nix-store --check-validity " + q(path))

    def prepare(drv):
        # Copy the entire drv closure, not realized fixture outputs. Direct-store
        # BuildPaths needs dependency drvs too; build prerequisites are VM inputs.
        stock_client.succeed(
            "NIX_SSHOPTS="
            + q(ssh_opts)
            + " nix --extra-experimental-features nix-command copy --to "
            + q(store)
            + " "
            + q(drv)
        )

    def launch(drv, mode):
        nonlocal serial
        serial += 1
        prefix = "/tmp/t47-client-" + str(serial)
        route = (
            "--store " + store
            if mode == "direct"
            else "--max-jobs 0 --builders "
            + q(store + " x86_64-linux - 8 1 local-only,remote-only")
        )
        cmd = base + route + " " + q(drv + "^*")
        stock_client.succeed(
            "(s=0; start=$(date +%s%N); "
            + cmd
            + " >"
            + prefix
            + ".out 2>"
            + prefix
            + ".err || s=$?; echo $(($(date +%s%N)-start)) >"
            + prefix
            + ".nanoseconds; echo $s >"
            + prefix
            + ".status) </dev/null >/dev/null 2>&1 &"
        )
        return prefix

    def finish(handle, drv, placement):
        stock_client.wait_for_file(handle + ".status", timeout=180)
        stock_client.succeed(
            "test $(cat "
            + handle
            + ".status) -eq 0 || { cat "
            + handle
            + ".out "
            + handle
            + ".err >&2; exit 1; }"
        )
        actual = stock_client.succeed("cat " + handle + ".out").splitlines()
        assert set(actual) == set(outputs(drv)), (actual, outputs(drv))
        for path in actual:
            gateway.succeed("nix-store --verify-path " + q(path))
        if placement == "local":
            for path in actual:
                builder.fail("nix-store --check-validity " + q(path))
        assert (
            sql(
                "select state || ':' || backend_kind from shared_builds where derivation_path="
                + lit(drv)
            )
            == "succeeded:" + placement
        )

    def instantiate(name, trivial=False, structured=False, feature=None, gate=False):
        # JSON strings are also valid Nix strings for these controlled values.
        attrs = [
            "name = " + json.dumps(name) + ";",
            'system = "x86_64-linux";',
            "builder = builtins.storePath " + json.dumps(fixture_shell) + ";",
            "tools = builtins.storePath " + json.dumps(fixture_tools) + ";",
        ]
        if trivial:
            attrs.append("preferLocalBuild = true;")
        if structured:
            attrs.append("__structuredAttrs = true;")
        if feature:
            attrs.append("requiredSystemFeatures = [ " + json.dumps(feature) + " ];")
        script = ""
        if structured:
            script += "source .attrs.sh; out=${outputs[out]}; "
        if gate:
            root = "/run/t47-gates/" + name
            release = root + ".release"
            all_releases.append(release)
            script += (
                "printf started > "
                + root
                + ".started; while ! test -e "
                + release
                + "; do $tools/bin/sleep 0.1; done; "
            )
        script += "printf '%s\\n' " + name + ' > "$out"'
        attrs.append(
            'args = [ "-c" ' + json.dumps(script).replace("${", "\\${") + " ];"
        )
        expression = "derivation { " + " ".join(attrs) + " }"
        path = "/tmp/" + name + ".nix"
        stock_client.succeed("printf %s " + q(expression) + " > " + path)
        return stock_client.succeed("nix-instantiate " + path).strip()

    def started(name):
        gateway.wait_for_file("/run/t47-gates/" + name + ".started", timeout=60)

    def release(name):
        gateway.succeed("touch /run/t47-gates/" + name + ".release")

    def state(drv):
        return "select state from shared_builds where derivation_path=" + lit(drv)

    def run_fresh(drv, mode, placement):
        fresh(drv)
        prepare(drv)
        finish(launch(drv, mode), drv, placement)

    # Fixed-output builtin fetchurl performs HTTP on the disposable VM network.
    # No external network or production service is contacted.
    payload = b"t47 deterministic fetchurl payload\n"
    digest = hashlib.sha256(payload).hexdigest()
    gateway.succeed(
        "mkdir -p /run/t47-http; printf %s "
        + q(payload.decode())
        + " > /run/t47-http/payload"
    )
    gateway.succeed(
        "python3 -m http.server 8080 --bind 0.0.0.0 --directory /run/t47-http >/tmp/t47-http.log 2>&1 </dev/null &"
    )
    gateway.wait_for_open_port(8080)

    def builtin_drv(tag):
        expression = (
            "derivation { name = "
            + json.dumps("t47-fetch-" + tag)
            + '; system = "builtin"; builder = "builtin:fetchurl"; '
            + 'url = "http://gateway:8080/payload"; outputHashMode = "flat"; '
            + 'outputHashAlgo = "sha256"; outputHash = '
            + json.dumps(digest)
            + "; }"
        )
        path = "/tmp/fetch-" + tag + ".nix"
        stock_client.succeed("printf %s " + q(expression) + " > " + path)
        return stock_client.succeed("nix-instantiate " + path).strip()

    try:
        for mode in ["direct", "builders"]:
            tag = "on-" + mode
            heavy_name = "t47-heavy-" + tag
            queued_name = "t47-ordinary-queued-" + tag
            first_name = "t47-trivial-first-" + tag
            next_name = "t47-trivial-next-" + tag
            heavy = instantiate(heavy_name, feature="local-only", gate=True)
            ordinary = instantiate(queued_name, feature="local-only", gate=True)
            first = instantiate(first_name, trivial=True, gate=True)
            next_drv = instantiate(next_name, trivial=True, gate=True)
            for drv in [heavy, ordinary, first, next_drv]:
                fresh(drv)
                prepare(drv)
            h = launch(heavy, mode)
            started(heavy_name)
            wait_sql(state(heavy), "running")
            o = launch(ordinary, mode)
            wait_sql(state(ordinary), "running")
            a = launch(first, mode)
            started(first_name)
            wait_sql(state(first), "running")
            b = launch(next_drv, mode)
            wait_sql(state(next_drv), "running")
            gateway.succeed("test ! -e /run/t47-gates/" + next_name + ".started")
            gateway.succeed("test ! -e /run/t47-gates/" + queued_name + ".started")
            # running records include permit waiters; only started files attest builders.
            for _ in range(5):
                assert sql(state(next_drv)) == "running"
                gateway.succeed(
                    "test ! -e /run/t47-gates/"
                    + next_name
                    + ".started; test ! -e /run/t47-gates/"
                    + queued_name
                    + ".started"
                )
            # Slot release starts next trivial, still without releasing ordinary capacity.
            release(first_name)
            finish(a, first, "local")
            started(next_name)
            assert sql(state(heavy)) == "running"
            assert sql(state(ordinary)) == "running"
            release(next_name)
            finish(b, next_drv, "local")
            gateway.succeed("test ! -e /run/t47-gates/" + queued_name + ".started")
            release(heavy_name)
            finish(h, heavy, "local")
            started(queued_name)
            release(queued_name)
            finish(o, ordinary, "local")
            for key in ["write", "run"]:
                run_fresh(fixtures[tag][key], mode, "local")
            run_fresh(
                instantiate("t47-structured-" + tag, trivial=True, structured=True),
                mode,
                "local",
            )
            run_fresh(
                instantiate(
                    "t47-structured-remote-" + tag,
                    trivial=True,
                    structured=True,
                    feature="remote-only",
                ),
                mode,
                "static-ssh",
            )
            run_fresh(builtin_drv(tag), mode, "local")
            run_fresh(instantiate("t47-remote-ordinary-" + tag), mode, "static-ssh")
            run_fresh(
                instantiate(
                    "t47-remote-incompatible-" + tag,
                    trivial=True,
                    feature="remote-only",
                ),
                mode,
                "static-ssh",
            )

        name = "t47-coalesced-direct"
        drv = instantiate(name, trivial=True, gate=True)
        fresh(drv)
        prepare(drv)
        leader = launch(drv, "direct")
        started(name)
        follower = launch(drv, "direct")
        wait_sql(
            "select count(*) from request_attachments a join build_requests r on a.request_id=r.request_id where r.derivation_path="
            + lit(drv),
            2,
        )
        assert (
            sql(
                "select count(*) from shared_build_attempts where derivation_path="
                + lit(drv)
            )
            == "1"
        )
        release(name)
        finish(leader, drv, "local")
        finish(follower, drv, "local")
        assert (
            sql(
                "select count(*) from shared_build_attempts where derivation_path="
                + lit(drv)
            )
            == "1"
        )

        # Local is free and higher priority, but ordinary work must remain remote.
        gateway.succeed(
            "sed -e 's/^trivial_only = false$/trivial_only = true/' "
            "-e 's/^selection_priority = 1$/selection_priority = 1000/' "
            "/etc/telchar/telchar.toml > /var/lib/telchar-import/t47-only.toml"
        )
        gateway.succeed(
            "python3 -c "
            + q(
                "import tomllib; c=tomllib.load(open('/var/lib/telchar-import/t47-only.toml', 'rb')); "
                "assert c['backends']['local']['trivial_only'] is True; "
                "assert c['backends']['local']['selection_priority'] == 1000; "
                "assert c['backends']['ssh'][0]['selection_priority'] == 100"
            )
        )
        gateway.succeed(
            "mkdir -p /run/systemd/system/telchar-daemon.service.d; printf '%s\\n' '[Service]' 'Environment=TELCHAR_CONFIG=/var/lib/telchar-import/t47-only.toml' > /run/systemd/system/telchar-daemon.service.d/t47.conf; systemctl daemon-reload; systemctl restart telchar-daemon.service"
        )
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
        for mode in ["direct", "builders"]:
            run_fresh(instantiate("t47-only-ordinary-" + mode), mode, "static-ssh")
            run_fresh(
                instantiate("t47-only-trivial-" + mode, trivial=True), mode, "local"
            )
        # Restore default false for the original paired graph benchmark.
        gateway.succeed(
            "rm /run/systemd/system/telchar-daemon.service.d/t47.conf; systemctl daemon-reload; systemctl restart telchar-daemon.service"
        )
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")

        # Fresh many-trivial graph per mode/policy. DB placement, no timing thresholds.
        for policy in ["on", "off"]:
            if policy == "off":
                gateway.succeed(
                    "sed 's/^route_trivial_local = true$/route_trivial_local = false/' /etc/telchar/telchar.toml > /var/lib/telchar-import/t47-off.toml"
                )
                # The existing systemd unit captures TELCHAR_CONFIG, so use a runtime drop-in.
                gateway.succeed(
                    "mkdir -p /run/systemd/system/telchar-daemon.service.d; printf '%s\\n' '[Service]' 'Environment=TELCHAR_CONFIG=/var/lib/telchar-import/t47-off.toml' > /run/systemd/system/telchar-daemon.service.d/t47.conf; systemctl daemon-reload; systemctl restart telchar-daemon.service"
                )
                gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
            placement = "local" if policy == "on" else "static-ssh"
            for mode in ["direct", "builders"]:
                tag = policy + "-" + mode
                if policy == "off":
                    for key in ["write", "run"]:
                        run_fresh(fixtures[tag][key], mode, placement)
                    run_fresh(
                        instantiate(
                            "t47-structured-" + tag, trivial=True, structured=True
                        ),
                        mode,
                        placement,
                    )
                    run_fresh(builtin_drv(tag), mode, placement)
                graph = fixtures[tag]["graph"]
                closure = stock_client.succeed("nix-store -qR " + q(graph)).splitlines()
                graph_drvs = [
                    p for p in closure if p.endswith(".drv") and "-t47-graph-" in p
                ]
                assert len(graph_drvs) == 25, graph_drvs
                for d in graph_drvs:
                    fresh(d)
                prepare(graph)
                handle = launch(graph, mode)
                finish(handle, graph, placement)
                elapsed = (
                    int(stock_client.succeed("cat " + handle + ".nanoseconds").strip())
                    / 1e9
                )
                for d in graph_drvs:
                    assert (
                        sql(
                            "select state || ':' || backend_kind from shared_builds where derivation_path="
                            + lit(d)
                        )
                        == "succeeded:" + placement
                    )
                print(
                    "T47_GRAPH "
                    + json.dumps(
                        dict(
                            policy=policy,
                            mode=mode,
                            derivations=len(graph_drvs),
                            seconds=elapsed,
                        )
                    )
                )
    finally:
        # Free every possibly started blocked build before surfacing an assertion failure.
        for path in all_releases:
            gateway.succeed("touch " + q(path))
        print(gateway.succeed("journalctl -u telchar-daemon.service -n 250 --no-pager"))
        print(
            stock_client.succeed(
                "for f in /tmp/t47-client-*.err /tmp/t47-client-*.status; do test ! -f $f || { echo ===$f; cat $f; }; done"
            )
        )
