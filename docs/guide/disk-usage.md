# Disk usage and cleanup

Swing is disk-hungry during development. Expect multiple gigabytes even for a
small test project, and more if you rebuild the disk image repeatedly.

## Where the space goes

Data defaults to `$XDG_DATA_HOME/swing` (often `~/.local/share/swing`). The
development helper `scripts/dev-env.sh` uses `~/swing-dev` instead. Override the
location with `--data-dir` or `SWING_DATA_DIR`.

```text
<data-dir>/
├── nix/          # managed Nix store, database, logs, and built disk images
├── workspaces/   # per-container project files
├── run/          # per-container runtime dirs, session stores, executor logs
├── images/       # tiny pointer files for cached disk images
├── vms/          # VM overlay disks, OVMF vars, serial and QEMU logs
├── builds/       # build state
├── cache/        # cached inputs
└── log/          # logs
```

The largest consumers are usually:

- **Disk images in the Nix store.** The current raw image is about 4.4 GB.
  Each image build with changed inputs can add another full image, because the
  image is a content-addressed store path. The files under `images/` only point
  at those store paths; deleting them does not free the image.
- **The base Nix store.** Bootstrapping and promoted packages stay in
  `nix/store` and are shared by containers.
- **VM overlay disks.** A virtual node gets an ephemeral qcow2 disk under
  `vms/<id>/`. It grows with writes and is removed when the node is destroyed.
- **Workspaces.** Project files live under `workspaces/<id>/`.
- **Session stores.** Physical-node containers get a writable per-container
  Nix session under `run/<id>/nix/`. The store paths are shared, but the
  database and logs are copies.

A few builds, several VM boots, and a few projects can easily add up to tens of
gigabytes.

## What cleanup exists today

- Destroying a container stops it and removes its runtime directory.
- Destroying a virtual node stops the VM and removes its overlay directory.
- Destroying a container does **not** currently remove its physical workspace.
  Treat that directory as data you must back up or remove yourself; this is a
  current cleanup limitation, not a guarantee that the workspace will be
  reclaimed.
- There is **no automatic garbage collection** for unused disk images, Nix store
  paths, old workspaces, or crash residue.
- Deleting the files under `images/` does not free disk images in the Nix store.
- Do not delete individual paths under `nix/store` by hand; the Nix database
  will no longer match the store.

Inspect usage with:

```sh
DATA_DIR="${SWING_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/swing}"
du -sh "$DATA_DIR"
du -sh "$DATA_DIR"/* | sort -h
```

## The reliable reset

For the current prototype, the simplest complete cleanup is to stop Swing and
remove the whole data directory:

```sh
# Stop Swing first.
DATA_DIR="${SWING_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/swing}"
rm -rf "$DATA_DIR"
```

This deletes:

- all workspaces and uncommitted project files in them
- the managed Nix store and base packages
- all built disk images
- all VM overlays and logs
- cached inputs and runtime state

Back up any workspace you need first. The next start will need to bootstrap the
store and build or select a disk image again.

If you want to preserve the data for later inspection, move it aside instead:

```sh
DATA_DIR="${SWING_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/swing}"
mv "$DATA_DIR" "$DATA_DIR.old"
```

## What is planned

Automatic storage management is still a TODO:

- garbage-collect unused disk images and Nix store paths
- remove stale workspaces, runtime dirs, VM overlays, and logs
- show disk usage in the UI
- offer an explicit cleanup action with clear consequences
