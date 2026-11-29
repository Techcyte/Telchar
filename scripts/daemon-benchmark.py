#!/usr/bin/env python3
"""Four-mode benchmark, executed with the NixOS test driver's Machine interface."""

import csv
import json
import re
import shlex
import time
from pathlib import Path


def packet_totals(fields):
    totals = {"packets": 0, "frame_bytes": 0, "tcp_payload_bytes": 0}
    for row in csv.reader(fields.splitlines()):
        frame, _source, _destination, payload = row
        frame, payload = int(frame), int(payload)
        if frame < 0 or payload < 0:
            raise ValueError("negative packet length")
        totals["packets"] += 1
        totals["frame_bytes"] += frame
        totals["tcp_payload_bytes"] += payload
    return totals


def run_benchmark(
    clients,
    gateway,
    builder,
    cache,
    workload,
    shell,
    system,
    out_dir,
    revision,
    width=64,
    samples=1,
    matrix=False,
):
    quote = shlex.quote
    nix = "nix --extra-experimental-features nix-command --option builders '' "
    build_nix = nix + "--option substituters " + shlex.quote("http://cache:8080") + " "
    ssh = (
        "HOME=/root NIX_SSHOPTS='-4 -i /root/.ssh/telchar -o IdentitiesOnly=yes "
        "-o StrictHostKeyChecking=yes -o LogLevel=ERROR' "
    )
    results = []

    def decode_record(raw):
        try:
            return json.loads(raw)
        except json.JSONDecodeError as error:
            raise AssertionError("invalid benchmark JSON: " + raw) from error

    def query(statement, sample):
        command = (
            "sudo -u postgres psql -d telchar-ingress -At -v pattern="
            + quote("%daemon-benchmark-" + sample + "-%.drv")
            + " -f -"
        )
        return gateway.succeed(
            "printf '%s\\n' " + quote(statement) + " | " + command
        ).strip()

    for machine in [*clients, gateway, builder, cache]:
        machine.succeed("install -d /var/lib/daemon-benchmark")
    builder.succeed("chmod 1777 /var/lib/daemon-benchmark")
    cache.succeed("install -d /var/lib/daemon-benchmark/cache")
    cache.succeed(
        "python3 -m http.server 8080 --bind 0.0.0.0 "
        "--directory /var/lib/daemon-benchmark/cache "
        ">/var/lib/daemon-benchmark/cache.log 2>&1 </dev/null &"
    )
    cache.wait_for_open_port(8080)
    cache_ip = gateway.succeed(
        "getent ahostsv4 cache | cut -d' ' -f1 | sort -u"
    ).strip()
    builder_ip = gateway.succeed(
        "getent ahostsv4 builder | cut -d' ' -f1 | sort -u"
    ).strip()
    gateway_ip = (
        clients[0].succeed("getent ahostsv4 gateway | cut -d' ' -f1 | sort -u").strip()
    )
    for address in [cache_ip, builder_ip, gateway_ip]:
        assert len(address.splitlines()) == 1, address

    # Cache trust is confined to these disposable, trusted VM stores.
    for machine in [*clients, gateway, builder]:
        machine.succeed(
            "cp /etc/nix/nix.conf /run/benchmark-nix.conf; printf "
            + quote(
                "\nsubstituters = http://" + cache_ip + ":8080\nrequire-sigs = false\n"
            )
            + " >> /run/benchmark-nix.conf; ln -sfn /run/benchmark-nix.conf /etc/nix/nix.conf; "
            "systemctl restart nix-daemon.service"
        )
    gateway.succeed(
        "mkdir -p /run/systemd/system/telchar-daemon.service.d; printf "
        + quote('[Service]\nEnvironment="NIX_CONFIG=post-build-hook ="\n')
        + " > /run/systemd/system/telchar-daemon.service.d/benchmark.conf; "
        "systemctl daemon-reload; systemctl restart telchar-daemon.service"
    )
    gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
    gateway.succeed(
        "sed "
        + quote('s/address = "builder"/address = "' + builder_ip + '"/')
        + " /etc/telchar/telchar.toml > /run/benchmark-telchar.toml; "
        "ssh-keyscan -t ed25519 "
        + builder_ip
        + " >> /var/lib/telchar-static-ssh/known-hosts 2>/dev/null; "
        "printf '%s\\n' '[Service]' 'Environment=TELCHAR_CONFIG=/run/benchmark-telchar.toml' "
        "> /run/systemd/system/telchar-daemon.service.d/address.conf; "
        "systemctl daemon-reload; systemctl restart telchar-daemon.service"
    )
    gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")

    for client in clients:
        client.succeed(
            "ssh-keyscan -t ed25519 gateway builder > /root/.ssh/known_hosts 2>/dev/null"
        )
        public_key = client.succeed("cat /root/.ssh/telchar.pub").strip()
        builder.succeed(
            "printf '%s\n' "
            + quote(public_key)
            + " >> /var/lib/telchar-builder/.ssh/authorized_keys"
        )

    def instantiate(machine, sample, side, gated, graph_width, attribute):
        root = machine.succeed(
            "nix-instantiate --add-root /var/lib/daemon-benchmark/"
            + sample
            + "-"
            + side
            + "-"
            + attribute
            + ".drv "
            + quote(workload)
            + " --argstr shell "
            + quote(shell)
            + " --argstr system "
            + quote(system)
            + " --argstr sample "
            + quote(sample)
            + " --arg width "
            + str(graph_width)
            + " --argstr side "
            + side
            + " --arg gated "
            + ("true" if gated else "false")
            + " -A "
            + attribute
        ).strip()
        return machine.succeed("readlink -f " + quote(root)).strip()

    cells = (
        [("telchar-builders", slots, 8) for slots in [2, 8]]
        + [("telchar-store", 2, nodes) for nodes in [2, 8, 16]]
        if matrix
        else [
            (mode, 2, 8)
            for mode in [
                "daemon-store",
                "daemon-builders",
                "telchar-builders",
                "telchar-store",
            ]
        ]
    )
    for sample_index in range(samples):
        for mode, client_slots, graph_nodes in cells:
            if matrix:
                gateway.succeed(
                    "printf '%s\\n' "
                    + quote("direct_store_max_concurrent_nodes = " + str(graph_nodes))
                    + " > /run/matrix-telchar.toml; cat /run/benchmark-telchar.toml >> /run/matrix-telchar.toml; "
                    + "printf '%s\\n' '[Service]' 'Environment=TELCHAR_CONFIG=/run/matrix-telchar.toml' "
                    + "> /run/systemd/system/telchar-daemon.service.d/address.conf; "
                    + "systemctl daemon-reload; systemctl restart telchar-daemon.service"
                )
                gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
            for scenario in ["single"] if matrix else ["single", "overlap", "witness"]:
                concurrent = scenario != "single"
                gated = scenario == "witness"
                graph_width = 1 if gated else width
                sample = mode + "-" + str(sample_index) + "-" + scenario
                if matrix:
                    sample += "-slots" + str(client_slots) + "-nodes" + str(graph_nodes)
                prefix = "/var/lib/daemon-benchmark/" + sample
                active_clients = clients if concurrent else clients[:1]
                drvs = [
                    instantiate(client, sample, side, gated, graph_width, "root")
                    for client, side in zip(active_clients, ["a", "b"], strict=False)
                ]
                graphs = [
                    client.succeed("nix-store -qR " + quote(drv)).splitlines()
                    for client, drv in zip(active_clients, drvs, strict=True)
                ]
                drv_union = sorted(
                    {
                        path
                        for graph in graphs
                        for path in graph
                        if path.endswith(".drv")
                    }
                )
                cached_drv = instantiate(
                    cache, sample, "a", gated, graph_width, "cached"
                )
                cached_output = cache.succeed(
                    "nix-store -r --add-root "
                    + prefix
                    + "-cache-root "
                    + quote(cached_drv)
                    + " --option builders '' --option substituters ''"
                ).strip()
                cached_output = cache.succeed(
                    "readlink -f " + quote(cached_output)
                ).strip()
                cache.succeed(
                    nix
                    + "copy --to file:///var/lib/daemon-benchmark/cache "
                    + quote(cached_output)
                )
                outputs = {}
                for client, graph in zip(active_clients, graphs, strict=True):
                    for drv in graph:
                        if drv.endswith(".drv"):
                            outputs[drv] = client.succeed(
                                "nix-store -q --outputs " + quote(drv)
                            ).strip()
                # Cold means all graph outputs, including the cache hit, are absent.
                for machine in [*active_clients, gateway, builder]:
                    invalid = machine.succeed(
                        "nix-store --check-validity --print-invalid "
                        + " ".join(map(quote, outputs.values()))
                    ).splitlines()
                    assert set(invalid) == set(outputs.values()), (
                        machine.name,
                        invalid,
                    )

                captures = []
                endpoint = (
                    "ssh-ng://telchar-ingress@gateway"
                    if mode.startswith("telchar")
                    else "ssh-ng://telchar-builder@builder"
                )
                peer = gateway_ip if mode.startswith("telchar") else builder_ip
                for index, client in enumerate(active_clients):
                    client_ip = client.succeed(
                        "ip -4 -o addr show dev eth1 | awk '{print $4}' | cut -d/ -f1"
                    ).strip()
                    assert len(client_ip.splitlines()) == 1, client_ip
                    captures.append(
                        (
                            client,
                            "client-" + str(index),
                            "ip and host "
                            + peer
                            + " and host "
                            + client_ip
                            + " and tcp port 22",
                        )
                    )
                if mode.startswith("telchar"):
                    captures.append(
                        (
                            gateway,
                            "executor",
                            "ip and host " + builder_ip + " and tcp port 22",
                        )
                    )
                captures.append((cache, "cache", "ip and tcp port 8080"))
                for machine, label, capture_filter in captures:
                    path = prefix + "-" + label
                    machine.succeed(
                        "tcpdump --immediate-mode -n -U -s 54 -i eth1 -w "
                        + path
                        + ".pcap "
                        + quote(capture_filter)
                        + " 2>"
                        + path
                        + ".capture-log >/dev/null </dev/null & echo $! >"
                        + path
                        + ".pid"
                    )
                    machine.wait_until_succeeds(
                        "grep -q 'listening on' " + path + ".capture-log"
                    )

                # Include direct-store derivation upload in wall time and wire bytes.
                for client, drv in zip(active_clients, drvs, strict=True):
                    command = ssh + build_nix + "build --no-link --print-out-paths "
                    if mode.endswith("store"):
                        command = (
                            ssh
                            + nix
                            + "copy --to "
                            + endpoint
                            + " "
                            + quote(drv)
                            + " && "
                            + command
                            + "--store "
                            + endpoint
                            + " "
                        )
                    else:
                        command += (
                            "--max-jobs 0 --builders "
                            + quote(
                                endpoint
                                + " "
                                + system
                                + " - "
                                + str(client_slots)
                                + " 1"
                            )
                            + " "
                        )
                    command += quote(drv + "^*")
                    # A subprocess writes elapsed time even on build failure.
                    launch = (
                        "import json,subprocess,time; "
                        "start=time.monotonic(); "
                        "result=subprocess.run(" + repr(command) + ",shell=True); "
                        "open(" + repr(prefix + ".status") + ",'w').write(json.dumps({"
                        "'status':result.returncode,'wall_seconds':time.monotonic()-start})); "
                        "raise SystemExit(result.returncode)"
                    )
                    client.succeed(
                        "(python3 -c "
                        + quote(launch)
                        + " >"
                        + prefix
                        + ".out 2>"
                        + prefix
                        + ".err) >/dev/null 2>&1 </dev/null &"
                    )

                gate_seconds = 0
                witness = {}
                if gated:
                    gate_start = time.monotonic()
                    builder.wait_until_succeeds(
                        'test -n "$(find /var/lib/daemon-benchmark -name '
                        + quote(sample + "-shared-*.started")
                        + ' -print -quit)"'
                    )
                    if mode.startswith("telchar"):
                        # Two admitted requesters for one blocked shared node prove overlap.
                        statement = """
                            SELECT count(*) FROM build_requests
                            WHERE derivation_path LIKE :'pattern'
                              AND derivation_path LIKE '%-shared-%.drv'
                            GROUP BY derivation_path HAVING count(*) >= 2;
                        """
                        gateway.wait_until_succeeds(
                            "printf '%s\\n' "
                            + quote(statement)
                            + " | sudo -u postgres psql -d telchar-ingress -At -v pattern="
                            + quote("%daemon-benchmark-" + sample + "-%.drv")
                            + " -f - | grep -q ."
                        )
                    # Both requests make private progress while their common node is held.
                    builder.wait_until_succeeds(
                        "test -f "
                        + prefix
                        + "-a-0.started && test -f "
                        + prefix
                        + "-b-0.started"
                    )
                    if mode.startswith("telchar"):
                        witness["private_progress"] = decode_record(
                            query(
                                """
                            SELECT coalesce(json_agg(t), '[]'::json) FROM (
                                SELECT derivation_path,state,backend_kind,quota_subject,
                                       queue_position,started_at,completed_at
                                FROM shared_builds WHERE derivation_path LIKE :'pattern'
                            ) t;
                        """,
                                sample,
                            )
                        )
                    builder.succeed("touch " + prefix + ".release")
                    gate_seconds = time.monotonic() - gate_start

                client_results = []
                for client, drv in zip(active_clients, drvs, strict=True):
                    client.wait_until_succeeds(
                        "test -f " + prefix + ".status", timeout=900
                    )
                    result = decode_record(client.succeed("cat " + prefix + ".status"))
                    diagnostics = client.succeed("cat " + prefix + ".err")
                    print(sample + " " + client.name + " STDERR\n" + diagnostics)
                    assert result["status"] == 0, (result, diagnostics)
                    actual = client.succeed("cat " + prefix + ".out").strip()
                    assert actual == outputs[drv], (actual, outputs[drv])
                    destination = (
                        gateway
                        if mode == "telchar-store"
                        else builder
                        if mode == "daemon-store"
                        else client
                    )
                    destination.succeed("nix-store --verify-path " + quote(actual))
                    assert (
                        destination.succeed("cat " + quote(actual)).strip()
                        == "complete"
                    )
                    client.copy_from_machine(
                        prefix + ".err", sample + "-" + client.name + ".stderr"
                    )
                    client_results.append({"client": client.name, **result})

                wire = {}
                for machine, label, _capture_filter in captures:
                    path = prefix + "-" + label
                    machine.succeed("kill -INT $(cat " + path + ".pid)")
                    machine.wait_until_succeeds(
                        "grep -q 'packets dropped by kernel' " + path + ".capture-log"
                    )
                    diagnostics = machine.succeed("cat " + path + ".capture-log")
                    dropped = re.search(r"(\d+) packets dropped by kernel", diagnostics)
                    assert dropped and int(dropped[1]) == 0, diagnostics
                    fields = machine.succeed(
                        "tshark -n -r " + path + ".pcap -T fields -E separator=, "
                        "-e frame.len -e ip.src -e ip.dst -e tcp.len"
                    )
                    wire[label] = packet_totals(fields)
                    assert wire[label]["tcp_payload_bytes"] > 0, (
                        sample,
                        label,
                        diagnostics,
                    )
                    machine.copy_from_machine(
                        path + ".pcap", sample + "-" + label + ".pcap"
                    )
                database = {}
                if mode.startswith("telchar"):
                    statements = {
                        "builds": """
                            SELECT coalesce(json_agg(t), '[]'::json) FROM (
                                SELECT derivation_path,state,backend_kind,quota_subject,queue_position,
                                       created_at,started_at,completed_at FROM shared_builds
                                WHERE derivation_path LIKE :'pattern'
                            ) t;
                        """,
                        "attempts": """
                            SELECT coalesce(json_agg(t), '[]'::json) FROM (
                                SELECT derivation_path,ordinal,state,backend_kind,started_at,completed_at
                                FROM shared_build_attempts WHERE derivation_path LIKE :'pattern'
                            ) t;
                        """,
                        "requests": """
                            SELECT coalesce(json_agg(t), '[]'::json) FROM (
                                SELECT derivation_path,quota_subject,created_at FROM build_requests
                                WHERE derivation_path LIKE :'pattern'
                            ) t;
                        """,
                    }
                    database = {
                        name: decode_record(query(statement, sample))
                        for name, statement in statements.items()
                    }
                    expected = set(drv_union)
                    if mode == "telchar-builders":
                        expected.remove(cached_drv)
                    actual_attempts = {
                        row["derivation_path"] for row in database["attempts"]
                    }
                    assert actual_attempts == expected, {
                        "missing": sorted(expected - actual_attempts),
                        "unexpected": sorted(actual_attempts - expected),
                    }
                    assert len(database["attempts"]) == len(expected), {
                        "attempts": len(database["attempts"]),
                        "expected": len(expected),
                    }
                    assert all(
                        row["state"] == "succeeded"
                        and row["backend_kind"] == "static-ssh"
                        for row in database["attempts"]
                    ), database
                if gated:
                    # Count actual builder entries, not only durable claims.
                    entries = builder.succeed(
                        "wc -l /var/lib/daemon-benchmark/" + sample + "-*.started"
                    ).splitlines()
                    counts = [
                        int(line.split()[0])
                        for line in entries
                        if not line.endswith(" total")
                    ]
                    assert len(counts) == graph_width * 3 and all(
                        count == 1 for count in counts
                    ), entries
                cache_log = cache.succeed("cat /var/lib/daemon-benchmark/cache.log")
                cache_hash = cached_output.removeprefix("/nix/store/").split("-", 1)[0]
                assert cache_hash + ".narinfo" in cache_log, cache_log
                cache.copy_from_machine(
                    "/var/lib/daemon-benchmark/cache.log", sample + "-cache.log"
                )
                record = {
                    "mode": mode,
                    "sample": sample_index,
                    "client_slots": client_slots,
                    "graph_concurrency": graph_nodes,
                    "concurrent": concurrent,
                    "scenario": scenario,
                    "width": graph_width,
                    "graph_nodes": len(drv_union),
                    "cache_output": cached_output,
                    "clients": client_results,
                    "gate_seconds": gate_seconds,
                    "wire": wire,
                    "database": database,
                    "witness": witness,
                    "revision": revision,
                    "nix_version": clients[0].succeed("nix --version").strip(),
                }
                results.append(record)
                Path(out_dir, "daemon-benchmark.json").write_text(
                    json.dumps(results, indent=2) + "\n"
                )
                print(
                    "DAEMON_BENCHMARK "
                    + json.dumps(
                        {
                            key: value
                            for key, value in record.items()
                            if key not in {"database", "witness"}
                        }
                    )
                )
    return results
