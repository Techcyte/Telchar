# Exercises the operator-facing example with independent client, gateway and builder stores.
{ pkgs, telchar, ... }:
let
  harness = import ../../../tests/nixos/lib.nix { inherit pkgs telchar; };
  wrapper = ../../../examples/direct-store/build;
  flake = pkgs.writeTextDir "flake.nix" ''
    {
      outputs = { self }: let
        make = name: derivation {
          inherit name;
          system = "x86_64-linux";
          builder = builtins.storePath "${pkgs.runtimeShell}";
          args = [ "-c" "printf '%s' $name > $out" ];
        };
      in {
        packages.x86_64-linux.first = make "example-first";
        packages.x86_64-linux.second = make "example-second";
        packages.x86_64-linux.failure = derivation {
          name = "example-failure";
          system = "x86_64-linux";
          builder = builtins.storePath "${pkgs.runtimeShell}";
          args = [ "-c" "exit 7" ];
        };
      };
    }
  '';
in
harness.mkStaticSshBuildTest {
  name = "telchar-nixos-direct-store-example";
  testScript = ''
    import shlex
    stock_client.succeed("install -m755 ${wrapper} /tmp/direct-store-build")
    stock_client.succeed("ssh-keyscan -t ed25519 gateway > /root/.ssh/known_hosts 2>/dev/null")
    ssh = "HOME=/root NIX_CONFIG='experimental-features = nix-command flakes\nsubstituters =' NIX_SSHOPTS='-i /root/.ssh/telchar -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes' "
    store = "ssh-ng://telchar-ingress@gateway"
    command = ssh + "timeout 90 /tmp/direct-store-build "
    targets = " --impure ${flake}#first ${flake}#second"
    outputs = stock_client.succeed(command + store + targets).splitlines()
    assert len(outputs) == 2 and len(set(outputs)) == 2, outputs
    for output in outputs:
        gateway.succeed("nix-store --verify-path " + shlex.quote(output))
        stock_client.fail("nix-store --check-validity " + shlex.quote(output))
    stock_client.fail(command + "--copy-back " + store + targets + " >/tmp/unsigned-paths 2>/tmp/unsigned-error")
    stock_client.succeed("test ! -s /tmp/unsigned-paths")
    unsigned_error = stock_client.succeed("cat /tmp/unsigned-error")
    assert "signature" in unsigned_error, unsigned_error
    # A build failure must propagate without printing successful output paths.
    stock_client.fail(command + store + " --impure ${flake}#failure >/tmp/failed-paths 2>/tmp/failed-error")
    stock_client.succeed("test ! -s /tmp/failed-paths")
    failure = stock_client.succeed("cat /tmp/failed-error")
    assert "example-failure" in failure and "failed" in failure, failure
    # Explicit signing also covers outputs imported before the key was configured.
    gateway.succeed("install -d -m700 /var/lib/nix-signing; nix-store --generate-binary-cache-key example.test-1 /var/lib/nix-signing/key /var/lib/nix-signing/key.pub")
    public_key = gateway.succeed("cat /var/lib/nix-signing/key.pub").strip()
    gateway.succeed("cp /etc/nix/nix.conf /tmp/nix.conf; cp --remove-destination /tmp/nix.conf /etc/nix/nix.conf")
    gateway.succeed("printf '\\nsecret-key-files = /var/lib/nix-signing/key\\n' >> /etc/nix/nix.conf; systemctl restart nix-daemon.service")
    gateway.succeed("nix --extra-experimental-features nix-command store sign --key-file /var/lib/nix-signing/key " + " ".join(map(shlex.quote, outputs)))
    gateway.succeed("nix-store --generate-binary-cache-key builder.test-1 /var/lib/nix-signing/builder-key /var/lib/nix-signing/builder-key.pub")
    gateway.succeed("nix --extra-experimental-features nix-command store sign --key-file /var/lib/nix-signing/builder-key " + " ".join(map(shlex.quote, outputs)))
    stock_client.succeed("cp /etc/nix/nix.conf /tmp/nix.conf; cp --remove-destination /tmp/nix.conf /etc/nix/nix.conf")
    stock_client.succeed("printf '\\ntrusted-public-keys = %s\\n' " + shlex.quote(public_key) + " >> /etc/nix/nix.conf; systemctl restart nix-daemon.service")
    copied = stock_client.succeed(command + "--copy-back " + store + targets).splitlines()
    assert copied == outputs, (copied, outputs)
    for output in copied:
        stock_client.succeed("nix-store --verify-path " + shlex.quote(output))
        content = stock_client.succeed("cat " + shlex.quote(output)).strip()
        assert content in ["example-first", "example-second"], content
        signatures = stock_client.succeed("nix --extra-experimental-features nix-command path-info --sigs " + shlex.quote(output))
        assert "example.test-1:" in signatures and "builder.test-1:" in signatures, signatures
  '';
}
