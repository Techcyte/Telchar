"""Real-daemon worker input-source checks using a 320-source cold workload."""


def run_input_sources(
    gateway, worker, client, backend, workload, cache_server, out_dir
):
    import json
    import re
    import shlex
    import time

    quote = shlex.quote
    system = "aarch64-linux" if backend == "ssh" else "x86_64-linux"
    config = (
        "/etc/telchar/telchar.toml" if backend == "ssh" else "/etc/telchar/nomad.toml"
    )
    live_config = (
        "/var/lib/telchar-import/telchar.toml"
        if backend == "nomad"
        else "/run/input-source.toml"
    )
    metric_node = gateway if backend == "ssh" else worker
    cache_ip = worker.succeed(
        "getent ahostsv4 stock-client | cut -d' ' -f1 | sort -u"
    ).strip()
    worker_ip = client.succeed(
        "getent ahostsv4 " + worker.name + " | cut -d' ' -f1 | sort -u"
    ).strip()
    client.succeed(
        "mkdir -p /var/lib/input-cache; echo hit > /run/cache-mode; mkfifo /run/cache-release"
    )
    client.succeed(
        "python3 " + cache_server + " >/var/lib/cache-server.log 2>&1 </dev/null &"
    )
    client.wait_for_open_port(8080)
    gateway.succeed(
        "mkdir -p /run/systemd/system/telchar-daemon.service.d; printf '[Service]\\nEnvironment=TELCHAR_CONFIG="
        + live_config
        + "\\n' > /run/systemd/system/telchar-daemon.service.d/input-source.conf; systemctl daemon-reload"
    )
    rows = []
    cases = [
        (mode, "hit", sample)
        for mode in ["gateway", "substituters"]
        for sample in range(3)
    ]
    cases += [
        ("substituters", fault, 0)
        for fault in ["miss", "error", "unreachable", "stall"]
    ]
    for case, (mode, fault, sample) in enumerate(cases):
        client.succeed(
            "echo "
            + fault
            + " > /run/cache-mode; rm -f /run/cache-stalled; : > /var/lib/cache-requests.jsonl"
        )
        drv = client.succeed(
            "nix-instantiate "
            + workload
            + " --argstr kind cold --argstr system "
            + system
            + " --arg sample "
            + str(44000 + case)
        ).strip()
        closure = client.succeed("nix-store -qR " + quote(drv)).splitlines()
        inputs = sorted(path for path in closure if "-transfer-input-" in path)
        assert len(inputs) == 320, len(inputs)
        # One exact admitted source is deliberately absent from the real cache.
        cached = [] if fault == "miss" else inputs[:-1]
        if cached:
            client.succeed(
                "nix --extra-experimental-features nix-command copy --to file:///var/lib/input-cache "
                + " ".join(map(quote, cached)),
                timeout=120,
            )
        info = json.loads(
            client.succeed(
                "nix --extra-experimental-features nix-command path-info --json "
                + " ".join(map(quote, inputs))
            )
        )
        sizes = {path: entry["narSize"] for path, entry in info.items()}
        invalid = worker.succeed(
            "nix-store --check-validity --print-invalid " + " ".join(map(quote, inputs))
        ).splitlines()
        assert sorted(invalid) == inputs, invalid
        # Gateway lookup stays reachable even in worker fault cases. Fresh output
        # misses cannot hide behind public-cache retry backoff.
        for node in [gateway, worker]:
            port = 9 if node == worker and fault == "unreachable" else 8080
            node.succeed(
                "test -f /run/original-nix.conf || cp /etc/nix/nix.conf /run/original-nix.conf; cp /run/original-nix.conf /run/input-nix.conf; printf '\\nsubstituters = http://"
                + cache_ip
                + ":"
                + str(port)
                + "\\nrequire-sigs = false\\nconnect-timeout = 1\\ndownload-attempts = 1\\n' >> /run/input-nix.conf; ln -sfn /run/input-nix.conf /etc/nix/nix.conf; systemctl restart nix-daemon"
            )
        if mode == "substituters" and fault == "hit":
            # Separate positive control: prove this same daemon can retrieve a
            # real source NAR before testing the typed substitution operation.
            control = client.succeed(
                "printf %s "
                + quote(str(case))
                + " > /run/input-cache-control; nix-store --add /run/input-cache-control"
            ).strip()
            client.succeed(
                "nix --extra-experimental-features nix-command copy --to file:///var/lib/input-cache "
                + quote(control)
            )
            worker.succeed("nix-store --realise " + quote(control))
        # Stop the previous gateway before clearing cumulative OTLP data; its
        # shutdown flush must not contaminate the next measurement epoch.
        gateway.succeed("systemctl stop telchar-daemon")
        # A fresh telemetry epoch per build; Nomad's exporter lives in each task.
        metric_node.succeed(
            "systemctl stop input-collector; rm -f /var/lib/input-source-metrics.jsonl; systemctl start input-collector"
        )
        policy_table = (
            r"\[\[backends.ssh\]\]"
            if backend == "ssh"
            else r"\[backends.nomad.nomad-primary\]"
        )
        gateway.succeed(
            "sed -e '/"
            + policy_table
            + '/a input_source = "'
            + mode
            + "\"' -e '/"
            + policy_table
            + "/a input_substitution_timeout_seconds = "
            + ("60" if fault == "hit" else "2")
            + "' "
            + config
            + " > "
            + live_config
            + "; systemctl restart telchar-daemon"
        )
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock", timeout=20)
        cursor = json.loads(
            gateway.succeed("journalctl -u telchar-daemon -n1 -o json")
        )["__CURSOR"]
        output = client.succeed("nix-store -q --outputs " + quote(drv)).strip()
        build = (
            "HOME=/root NIX_CONFIG='substituters =\nbuilders =\npost-build-hook =' NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null' nix --extra-experimental-features nix-command build --no-link --print-out-paths --max-jobs 0 --builders 'ssh-ng://telchar-ingress@gateway "
            + system
            + " - 1 1' "
            + quote(drv + "^*")
        )
        started = time.monotonic()
        client.succeed(
            "( date +%s%N > /run/input-build.started; "
            + build
            + " > /var/lib/input-build.out 2> /var/lib/input-build.err; status=$?; date +%s%N > /run/input-build.finished; echo $status > /run/input-build.status ) </dev/null >/var/lib/input-build-shell.log 2>&1 &"
        )
        if fault == "stall":
            client.wait_until_succeeds("test -e /run/cache-stalled", timeout=30)
            # Hold a real NAR response past the 2s policy deadline. Completion
            # must not need cache release (including daemon-side path locks).
            try:
                client.wait_until_succeeds(
                    "test -f /run/input-build.status", timeout=20
                )
            finally:
                client.succeed("printf release > /run/cache-release &")
        else:
            client.wait_until_succeeds("test -f /run/input-build.status", timeout=120)
        observation_wall = time.monotonic() - started
        wall = (
            int(client.succeed("cat /run/input-build.finished"))
            - int(client.succeed("cat /run/input-build.started"))
        ) / 1e9
        status = client.succeed(
            "cat /run/input-build.status; rm /run/input-build.status"
        ).strip()
        assert status == "0", client.succeed("cat /var/lib/input-build.err")
        assert client.succeed("cat /var/lib/input-build.out").strip() == output
        gateway.succeed(
            "nix-store --verify-path "
            + quote(output)
            + "; test $(cat "
            + quote(output)
            + ") = transfer-ok"
        )
        # Flush the gateway before reading source counters. This also avoids
        # treating an intermediate cumulative export as a complete measurement.
        gateway.succeed("systemctl stop telchar-daemon")
        # Wait on exported data, not a fixed sleep. Worker flushes on exit;
        # gateway's periodic reader exports once per second.
        metric_node.wait_until_succeeds(
            "grep -q 'telchar.backend.input.nar_bytes' /var/lib/input-source-metrics.jsonl",
            timeout=30,
        )
        # The file exporter may be appending a JSON record after the first
        # metric becomes visible. Stop/flush before taking the snapshot.
        metric_node.succeed(
            "systemctl stop input-collector; sync -f /var/lib/input-source-metrics.jsonl"
        )
        # Copy large OTLP records through the driver shared filesystem, not
        # the command backdoor's stdout stream; verify every byte before parse.
        import hashlib

        metrics_name = backend + "-" + str(case) + "-metrics.jsonl"
        metric_node.succeed(
            "cp /var/lib/input-source-metrics.jsonl /tmp/shared/"
            + metrics_name
            + "; sync -f /tmp/shared/"
            + metrics_name
        )
        metrics_bytes = (metric_node.shared_dir / metrics_name).read_bytes()
        expected_hash = metric_node.succeed(
            "sha256sum /var/lib/input-source-metrics.jsonl"
        ).split()[0]
        assert hashlib.sha256(metrics_bytes).hexdigest() == expected_hash, (
            "metrics copy checksum mismatch"
        )
        (out_dir / metrics_name).write_bytes(metrics_bytes)
        records = [json.loads(line) for line in metrics_bytes.decode().splitlines()]
        counts = {}
        for record in records:
            for resource in record.get("resourceMetrics", []):
                for scope in resource.get("scopeMetrics", []):
                    for metric in scope.get("metrics", []):
                        if metric["name"] not in [
                            "telchar.backend.input.paths",
                            "telchar.backend.input.nar_bytes",
                        ]:
                            continue
                        for point in metric["sum"]["dataPoints"]:
                            attrs = {
                                a["key"]: a["value"]["stringValue"]
                                for a in point["attributes"]
                            }
                            key = metric["name"] + ":" + attrs["source"]
                            counts[key] = max(counts.get(key, 0), int(point["asInt"]))
        journal = gateway.succeed(
            "journalctl --sync; journalctl -u telchar-daemon --after-cursor="
            + quote(cursor)
            + " -o cat"
        )
        exported = []
        for line in journal.splitlines():
            if (
                'event="store.daemon.nar_from_path.completed"' in line
                and "success=true" in line
            ):
                path = re.search(r"path=(/nix/store/\S+)", line)
                size = re.search(r"nar_size=(\d+)", line)
                assert path and size, line
                if path[1] in sizes:
                    exported.append((path[1], int(size[1])))
        print(worker.succeed("journalctl -u nix-daemon -n200 -o cat"))
        requests_text = client.succeed("cat /var/lib/cache-requests.jsonl")
        print("INPUT_CACHE_REQUESTS " + requests_text)
        (out_dir / (backend + "-" + str(case) + "-journal.txt")).write_text(journal)
        (out_dir / (backend + "-" + str(case) + "-metrics.json")).write_text(
            json.dumps(records, indent=2)
        )
        (out_dir / (backend + "-" + str(case) + "-cache.jsonl")).write_text(
            requests_text
        )
        if backend == "nomad":
            print(
                worker.succeed(
                    "find /var/lib/nomad/alloc -name 'build.stderr.*' -exec cat {} +"
                )
            )
        expected = [inputs[-1]] if mode == "substituters" and fault == "hit" else inputs
        assert sorted(path for path, _ in exported) == sorted(expected), (
            exported,
            expected,
        )
        assert sum(size for _, size in exported) == sum(
            sizes[path] for path in expected
        )
        # Source counters also include any missing runtime closure, not just
        # the 320 sample paths. Those runtimes are already valid in VM images.
        assert counts.get("telchar.backend.input.paths:gateway", 0) == len(expected), (
            counts
        )
        assert counts.get("telchar.backend.input.nar_bytes:gateway", 0) == sum(
            sizes[path] for path in expected
        ), counts
        if mode == "substituters" and fault == "hit":
            assert counts["telchar.backend.input.paths:substituters"] == 319, counts
            assert counts["telchar.backend.input.nar_bytes:substituters"] == sum(
                sizes[path] for path in cached
            ), counts
        else:
            assert counts.get("telchar.backend.input.paths:substituters", 0) == 0, (
                counts
            )
        requests = [
            json.loads(line)
            for line in client.succeed("cat /var/lib/cache-requests.jsonl").splitlines()
        ]
        if mode == "substituters" and fault == "hit":
            assert any(
                r["peer"] == worker_ip
                and "GET /nar/" in r["message"]
                and "200" in r["message"]
                for r in requests
            ), requests
        row = {
            "backend": backend,
            "input_source": mode,
            "cache": fault,
            "sample": sample,
            "wall_seconds": wall,
            "completion_observation_seconds": observation_wall,
            "gateway_sample_nar_bytes": sum(size for _, size in exported),
            "gateway_sample_paths": len(exported),
            "counters": counts,
        }
        rows.append(row)
        print("INPUT_SOURCE " + json.dumps(row, sort_keys=True))
        (out_dir / (backend + "-" + str(case) + "-journal.txt")).write_text(journal)
        (out_dir / (backend + "-" + str(case) + "-cache.json")).write_text(
            json.dumps(requests, indent=2)
        )
    (out_dir / ("input-source-" + backend + ".json")).write_text(
        json.dumps(rows, indent=2)
    )
