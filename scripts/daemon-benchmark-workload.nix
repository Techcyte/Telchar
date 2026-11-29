# Equal graph shapes use distinct names so consecutive measurements remain cold.
{
  shell,
  system,
  sample,
  width ? 64,
  side ? "a",
  gated ? false,
}:
let
  make =
    suffix: dependencies: command:
    derivation {
      name = "daemon-benchmark-${sample}-${suffix}";
      inherit system;
      builder = builtins.storePath shell;
      inputs = dependencies;
      args = [
        "-c"
        (
          ''
            set -eu
            for input in $inputs; do test -s "$input"; done
          ''
          + command
        )
      ];
    };
  payload = builtins.toFile "daemon-benchmark-${sample}-payload" (
    builtins.concatStringsSep "" (builtins.genList (n: "cache-payload-${toString n}\n") 65536)
  );
  cached = make "cached" [ payload ] ''printf 'cached\n' > "$out"'';
  leaf =
    group: index:
    make "${group}-${toString index}" [ cached ] (
      (
        if gated then
          ''
            printf 'started\n' >> /var/lib/daemon-benchmark/${sample}-${group}-${toString index}.started
            if [ '${group}' = shared ]; then
              while [ ! -e /var/lib/daemon-benchmark/${sample}.release ]; do :; done
            fi
          ''
        else
          ""
      )
      + ''printf '%s\n' "$name" > "$out"''
    );
  shared = builtins.genList (leaf "shared") width;
  private = builtins.genList (leaf side) width;
  root = make "root-${side}" (shared ++ private) ''printf 'complete\n' > "$out"'';
in
{
  inherit root cached;
}
