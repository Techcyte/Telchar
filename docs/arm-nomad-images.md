# ARM64 Nomad worker image

The flake exports ARM worker binary and OCI packages from `nix/packages.nix`.
Build the image on a native ARM builder:

```sh
nix build -L --no-link --builders '' .#packages.aarch64-linux.telchar-nomad-worker-oci
```

Native ARM CI scans and publishes
`ghcr.io/techcyte/telchar-nomad-worker:<version>-arm64` (`main-arm64` for main).
Unsuffixed tags are x86; there is no multiarch manifest. Deploy a verified
immutable digest, not a guessed digest.

This image is the allocation-side worker, not an EC2 boot image. The ARM Nomad
EC2 host AMI definition belongs to telchar-gateway at
`nix/images/telchar-nomad-arm-ami.nix`. Host enrollment, disks, instance roles,
Spot lifecycle and scaling belong to deployment infrastructure.
