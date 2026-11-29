# Defines NixOS VM integration checks for module, ingress, backend, recovery, and artifact behavior.
{
  pkgs,
  nixosSystem,
  system,
  telchar,
  nomadWorker,
  telcharImage,
  nomadWorkerImage,
  telcharModule,
  exampleModule,
  nix236,
}:
let
  checkArgs = {
    inherit
      pkgs
      system
      telchar
      nomadWorker
      ;
    telcharModule = exampleModule;
  };
  standaloneModule = {
    imports = [
      exampleModule
      ../../examples/nixos/standalone.nix
    ];
  };
in
import ./nixos/oci.nix {
  inherit
    pkgs
    system
    telcharImage
    nomadWorkerImage
    ;
}
// {
  nixos-examples = import ./nixos/examples.nix {
    inherit pkgs nixosSystem telcharModule;
    sshForcedCommand = import ../ssh-forced-command.nix;
  };
  nixos-service-boundary = import ./nixos/service-boundary.nix {
    inherit pkgs nixosSystem telcharModule;
  };
  nixos-daemon-benchmark = import ./nixos/daemon-benchmark.nix checkArgs;
  nixos-daemon-benchmark-matrix = import ./nixos/daemon-benchmark.nix (
    checkArgs // { matrix = true; }
  );
  nixos-speculative-dependents = import ./nixos/speculative-dependents.nix checkArgs;
  nixos-nomad-speculative = import ./nixos/nomad-speculative.nix checkArgs;
  nixos-direct-store-example = import ./nixos/direct-store-example.nix checkArgs;
  nixos-cached-output = import ./nixos/cached-output.nix checkArgs;
  nixos-trivial-local = import ./nixos/trivial-local.nix checkArgs;
  nixos-export-connections = import ./nixos/export-connections.nix checkArgs;
  nixos-import-connections = import ./nixos/import-connections.nix checkArgs;
  nixos-query-trace = import ./nixos/import-connections.nix (checkArgs // { traceQueries = true; });
}
// import ./nixos/module.nix checkArgs
// import ./nixos/local.nix (checkArgs // { captureRequests = true; })
// {
  nixos-nix-2-36-local =
    (import ./nixos/local.nix (
      checkArgs
      // {
        clientPackage = nix236;
        captureRequests = true;
      }
    )).nixos-fixed-output-local;
  nixos-nix-2-36-remote-build =
    (import ./nixos/recovery.nix (checkArgs // { clientPackage = nix236; }))
    .nixos-remote-build-contract;
  nixos-nix-2-36-direct-store =
    (import ./nixos/static-ssh.nix (checkArgs // { clientPackage = nix236; }))
    .nixos-direct-store-dependencies;
}
// removeAttrs (import ./nixos/nomad.nix checkArgs) [ "nixos-nomad-fixture" ]
// {
  nixos-nomad-polling = import ./nixos/nomad-polling.nix checkArgs;
  nixos-worker-telemetry = import ./nixos/worker-telemetry.nix checkArgs;
  nixos-nomad-credential = import ./nixos/nomad-credential.nix {
    inherit
      pkgs
      system
      telchar
      standaloneModule
      ;
  };
  nixos-nomad-credential-reload = import ./nixos/nomad-credential-reload.nix {
    inherit
      pkgs
      system
      telchar
      standaloneModule
      ;
  };
}
// removeAttrs (import ./nixos/static-ssh.nix checkArgs) [ "nixos-static-ssh-fixture" ]
// {
  nixos-cascading = import ./nixos/cascading.nix checkArgs;
  nixos-speculative-benchmark = import ./nixos/speculative-benchmark.nix checkArgs;
}
// import ./nixos/recovery.nix checkArgs
// import ./nixos/transfer-benchmark.nix checkArgs
