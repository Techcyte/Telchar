# Executed inside the NixOS test driver with separate client/gateway/worker stores.
def run_benchmark(
    gateway,
    worker,
    stock_client,
    backend,
    workload_file,
    port,
    out_dir,
    variant,
    added_rtt_ms=50,
):
    import json
    import re
    import shlex
    import time
    from collections import Counter

    quote = shlex.quote
    results = []
    gateway.succeed("install -d /var/lib/transfer-evidence; df -h /run /var/lib/transfer-evidence")

    # Delay only the worker transport, not ingress, PostgreSQL or Nomad scheduling.
    worker_ip = gateway.succeed(
        "getent ahostsv4 " + worker.name + " | cut -d' ' -f1 | sort -u"
    ).strip()
    gateway_ip = (
        "192.168.1.3"
        if backend == "nomad"
        else worker.succeed("getent ahostsv4 gateway | cut -d' ' -f1 | sort -u").strip()
    )
    assert len(worker_ip.splitlines()) == 1, worker_ip
    assert len(gateway_ip.splitlines()) == 1, gateway_ip
    if backend == "ssh":
        gateway.succeed(
            'sed \'s/address = "builder"/address = "'
            + worker_ip
            + "\"/' /etc/telchar/telchar.toml > /run/transfer-benchmark.toml"
        )
        gateway.succeed(
            "ssh-keyscan -t ed25519 "
            + worker_ip
            + " >> /var/lib/telchar-static-ssh/known-hosts 2>/run/transfer-keyscan.stderr"
        )
        gateway.succeed("mkdir -p /run/systemd/system/telchar-daemon.service.d")
        gateway.succeed(
            "printf '[Service]\\nEnvironment=TELCHAR_CONFIG=/run/transfer-benchmark.toml\\n'"
            + " > /run/systemd/system/telchar-daemon.service.d/benchmark.conf"
        )
        gateway.succeed("systemctl daemon-reload; systemctl restart telchar-daemon")
        gateway.wait_until_succeeds("test -S /run/telchar/daemon.sock")
    for machine, peer_ip in [(gateway, worker_ip), (worker, gateway_ip)]:
        machine.succeed(
            "tc qdisc replace dev eth1 root handle 1: prio priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0"
        )
        machine.succeed(
            "tc qdisc replace dev eth1 parent 1:3 handle 30: netem delay "
            + str(added_rtt_ms / 2)
            + "ms"
        )
        for field in ["sport", "dport"]:
            machine.succeed(
                "tc filter add dev eth1 protocol ip parent 1: prio 1 u32 "
                "match ip protocol 6 0xff match ip dst "
                + peer_ip
                + "/32 match ip "
                + field
                + " "
                + str(port)
                + " 0xffff flowid 1:3"
            )
        print(machine.name + " NETEM " + machine.succeed("tc -s qdisc show dev eth1"))

    ssh_options = "-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null"
    system = "aarch64-linux" if backend == "ssh" else "x86_64-linux"
    for machine in [gateway, worker]:
        print(
            "DAEMON_CONFIG "
            + backend
            + " "
            + machine.name
            + " "
            + machine.succeed("cat /etc/nix/nix.conf")
        )
    previous = ""
    for sample, kind, index in [
        (s, k, i)
        for s in range(5)
        for k, i in [("cold", 0)] + [("chain", i) for i in range(8)] + [("multi", 0)]
    ]:
        if kind == "cold":
            previous = ""
        sample_id = sample + (
            0
            if variant == "none"
            else 100
            if variant == "cache"
            else sum(variant.encode()) * 100
        )
        instantiate = (
            "nix-instantiate "
            + workload_file
            + " --argstr kind "
            + kind
            + " --argstr system "
            + system
            + " --arg sample "
            + str(sample_id)
            + " --arg index "
            + str(index)
            + " --argstr dependency "
            + quote(previous)
        )
        drv = stock_client.succeed(instantiate).strip()
        closure = stock_client.succeed("nix-store -qR " + quote(drv)).splitlines()
        inputs = [path for path in closure if "-transfer-input-" in path]
        if kind == "cold":
            assert len(inputs) == 320, len(inputs)
            # These fresh source paths cannot be present in a worker VM image.
            worker.fail("nix-store --check-validity " + quote(inputs[0]))
        input_closure = [path for path in closure if path != drv]
        missing_inputs = worker.succeed(
            "nix-store --check-validity --print-invalid "
            + " ".join(map(quote, input_closure))
        ).splitlines()
        missing_count = len(missing_inputs)
        outputs = stock_client.succeed(
            "nix-store -q --outputs " + quote(drv)
        ).splitlines()
        output = outputs[0]
        for path in outputs:
            gateway.fail("nix-store --check-validity " + quote(path))
        capture = (
            "/var/lib/transfer-evidence/transfer-fields-"
            + variant
            + "-"
            + str(sample)
            + "-"
            + kind
            + "-"
            + str(index)
        )
        cursor = json.loads(
            gateway.succeed("journalctl -u telchar-daemon -n 1 -o json")
        )["__CURSOR"]
        # IPv4 Ethernet headers only; snaplen excludes credentials and NAR bodies.
        gateway.succeed(
            "tcpdump --immediate-mode -n -U -s 54 -i eth1 -w "
            + capture
            + ".pcap "
            + quote("ip and host " + worker_ip + " and tcp port " + str(port))
            + " 2> "
            + capture
            + ".stderr > /dev/null < /dev/null & echo $! > /run/transfer-capture.pid"
        )
        gateway.wait_until_succeeds(
            "grep -q 'listening on' "
            + capture
            + ".stderr || { cat "
            + capture
            + ".stderr >&2; exit 1; }",
            timeout=15,
        )

        def cpu_seconds(machine):
            return float(
                machine.succeed(
                    "awk '/^cpu / {print ($2+$3+$4+$7+$8+$9)/100}' /proc/stat"
                ).strip()
            )

        cpu_before = [cpu_seconds(machine) for machine in [gateway, worker]]
        started = time.monotonic()
        command = (
            "HOME=/root NIX_CONFIG='substituters =\nbuilders =\npost-build-hook =' NIX_SSHOPTS="
            + quote(ssh_options)
            + " nix --extra-experimental-features nix-command build --no-link --print-out-paths"
            + " --max-jobs 0 --builders 'ssh-ng://telchar-ingress@gateway "
            + system
            + " - 1 1' "
            + quote(drv + "^*")
        )
        actual = stock_client.succeed(command, timeout=600).strip()
        elapsed = time.monotonic() - started
        cpu_used = [
            cpu_seconds(machine) - before
            for machine, before in zip([gateway, worker], cpu_before, strict=True)
        ]
        assert set(actual.splitlines()) == set(outputs), (actual, outputs)
        for path in outputs:
            gateway.succeed("nix-store --verify-path " + quote(path))
            assert gateway.succeed("cat " + quote(path)).strip() == "transfer-ok"
        gateway.succeed("kill -INT $(cat /run/transfer-capture.pid)")
        gateway.wait_until_fails("kill -0 $(cat /run/transfer-capture.pid) 2>/dev/null")
        diagnostics = gateway.succeed("cat " + capture + ".stderr")
        print(diagnostics)
        dropped = re.search(r"(\d+) packets dropped by kernel", diagnostics)
        assert dropped and int(dropped[1]) == 0, diagnostics
        fields = gateway.succeed(
            "tshark -n -r "
            + capture
            + ".pcap -T fields -E separator=, -e frame.len -e ip.src -e tcp.len -e tcp.stream"
        )
        journal_file = capture + "-journal.jsonl"
        print(gateway.succeed("df -h /run /var/lib/transfer-evidence"))
        gateway.succeed(
            "journalctl --sync; journalctl -u telchar-daemon --after-cursor="
            + quote(cursor)
            + " --all -o json > "
            + quote(journal_file)
        )
        journal_name = journal_file.rsplit("/", 1)[-1]
        # NixOS test-driver mount shared with this disposable VM only.
        shared_journal = "/tmp/shared/" + journal_name  # noqa: S108
        gateway.succeed(
            "cp "
            + quote(journal_file)
            + " "
            + quote(shared_journal)
            + "; sync -f "
            + quote(shared_journal)
        )
        import hashlib
        import shutil

        expected_hash = gateway.succeed("sha256sum " + quote(journal_file)).split()[0]
        shared_path = gateway.shared_dir / journal_name
        assert hashlib.sha256(shared_path.read_bytes()).hexdigest() == expected_hash, (
            "journal copy checksum mismatch"
        )
        journal_destination = out_dir / "journals" / journal_name
        journal_destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(shared_path, journal_destination)
        with open(journal_destination) as journal:
            messages = [json.loads(line)["MESSAGE"] for line in journal]
        operations = Counter()
        tlnw = Counter()
        for message in messages:
            if (
                'event="benchmark.operation"' in message
                and 'stage="completed"' in message
                and "succeeded=true" in message
                and "WorkerStream" in message
            ):
                match = re.search(r'operation="([^"]+)"', message)
                assert match, message
                operations[match[1]] += 1
            if 'event="benchmark.tlnw"' in message:
                stage = re.search(r'stage="([^"]+)"', message)
                kind_match = re.search(r"kind=(\w+)", message)
                assert stage and kind_match, message
                kinds = {
                    1: "Authenticate",
                    2: "InputManifest",
                    3: "ValidPaths",
                    4: "InputRequest",
                    5: "InputNar",
                    6: "BuildStarted",
                    7: "LogChunk",
                    8: "OutputMetadata",
                    9: "OutputNar",
                    10: "OutputReceipt",
                    11: "BuildResult",
                }
                tlnw[stage[1] + ":" + kinds[int(kind_match[1])]] += 1
        with open(
            out_dir
            / (
                backend
                + "-"
                + variant
                + "-"
                + str(sample)
                + "-"
                + kind
                + "-"
                + str(index)
                + "-events.json"
            ),
            "w",
        ) as events:
            json.dump(messages, events, indent=2)
        print(
            "TRANSFER_EVENTS "
            + json.dumps(
                {
                    "backend": backend,
                    "variant": variant,
                    "sample": sample,
                    "workload": kind,
                    "index": index,
                    "events": [
                        m
                        for m in messages
                        if "benchmark.tlnw" not in m and "benchmark.operation" not in m
                    ],
                }
            )
        )
        wire_bytes = 0
        payload_bytes = 0
        direction_changes = 0
        last_direction = {}
        for line in fields.splitlines():
            length, source, payload, stream = line.split(",")
            wire_bytes += int(length)
            if payload and int(payload):
                payload_bytes += int(payload)
                if stream in last_direction and last_direction[stream] != source:
                    direction_changes += 1
                last_direction[stream] = source
        assert wire_bytes > 0 and payload_bytes > 0, "worker transport capture is empty"
        row = {
            "backend": backend,
            "variant": variant,
            "sample": sample,
            "worker_operations": dict(operations),
            "tlnw_messages": dict(tlnw),
            "packets_dropped": int(dropped[1]),
            "workload": kind,
            "index": index,
            "added_rtt_ms": added_rtt_ms,
            "wall_seconds": elapsed,
            "gateway_machine_cpu_seconds": cpu_used[0],
            "worker_machine_cpu_seconds": cpu_used[1],
            "cpu_measurement": "VM-wide user/nice/system/irq/softirq/steal jiffies during build; not isolated codec CPU",
            "input_closure_paths": len(input_closure),
            "output_count": len(outputs),
            "missing_input_paths_before_build": missing_count,
            "measured_exchanges": sum(
                v for k, v in operations.items() if k != "connect_with_store_directory"
            )
            if backend == "ssh"
            else tlnw["received:InputRequest"] + tlnw["encoded:OutputReceipt"],
            "completion_count_method": "successful actual worker operations or received TLNW batch request plus output receipts; handshake/messages reported separately",
            "fresh_source_paths": len(inputs),
            "link_bytes_bidirectional": wire_bytes,
            "tcp_payload_bytes_bidirectional": payload_bytes,
            "payload_direction_changes": direction_changes,
            "tcp_streams": len(last_direction),
        }
        results.append(row)
        print("TRANSFER_BENCHMARK " + json.dumps(row, sort_keys=True))
        if kind == "chain":
            previous = output

    with open(
        out_dir / ("transfer-" + backend + "-" + variant + ".json"), "w"
    ) as destination:
        json.dump(results, destination, indent=2)
