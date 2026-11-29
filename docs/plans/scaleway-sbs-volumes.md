# Scaleway SBS volumes for the ingest runner

Status: built on `claude/scaleway-sbs-volumes`; reaches an instance after its data plan/apply.

## Problem

The broker's create-server call failed in `fr-par-1`:

```
invalid_arguments: volumes.0.volume_type constraint cannot create a raw SBS volume, provide a
volume id or an image; volumes.1.volume_type constraint cannot create a raw SBS volume, ...
```

The body asked the Instance API to make both SBS (Block Storage) volumes inline, each with a
`name`, `boot` and `size`, from the image label `ubuntu_noble`.

## What Scaleway accepts

From the Scaleway SDK and tools (the API docs host was not reachable from the session):

- The Instance API cannot create an empty SBS volume alongside a server. The CLI says so in
  `BuildPreCreationVolumesSetup` ("Instance API does not support SBS volumes creation alongside
  the server, they must be created before then imported"): it makes each extra volume with
  Block Storage `CreateVolume` (`name`, `project_id`, `from_empty: {size}`, `tags`,
  optional `perf_iops`), then attaches it as `{"id": ..., "volume_type": "sbs_volume"}`
  (`buildImportedVolume`). Terraform's `additional_volume_ids` attach the same way.
- An SBS root from an image is `volumes["0"] = {"volume_type": "sbs_volume", "size": <bytes>}`.
  Terraform's `prepareRootVolume` and `UnknownVolume.VolumeTemplate` give it no name ("when
  creating an instance from an image, volume should not have a name") and the CLI's
  `buildNewVolume` sends only type and size. A size can be set at create.
- Both tools resolve an image label to a local image ID before creating, through Marketplace
  `GET /marketplace/v2/local-images?image_label=…&zone=…&type=instance_sbs`, and keep the one
  whose `compatible_commercial_types` holds the server type (`GetLocalImageByLabel`). The CLI
  defaults to `instance_sbs`; `instance_local` images boot from local SSD.
- Block Storage volumes go `creating` → `available`; Terraform waits for `available` before it
  uses one.
- Deleting a server does not delete its SBS volumes; they are deleted through Block Storage.

## Design

The broker's `launch` (`src/data-worker/src/scaleway_compute.rs`), in order:

1. claim the run's ownership record (unchanged);
2. resolve `ubuntu_noble` to its `instance_sbs` image for `POP2-4C-16G` in the zone;
3. create the scratch volume (`scaleway_scratch_volume_body`: the run-owned name
   `<run tag>-scratch`, the project, `from_empty` 200 GB, tags `pigeon-ingest` and the run
   tag) and check its answer (`scaleway_scratch_volume_id`);
4. record the volume ID in `BrokerRun.volumes` before any server exists;
5. wait (up to about 20 s) for the volume to be `available`;
6. create the server (`scaleway_server_body`): the image ID, root
   `{"size": 40 GB, "volume_type": "sbs_volume"}`, scratch `{"id", "volume_type"}`. A 4xx
   refusal means no server: the broker deletes the unattached volume at once, and the record
   still owns its ID. Any other failure is ambiguous and left to cleanup;
7. record the server and its volumes (the root's ID comes from the server answer), check the
   server attached the scratch volume, then user data and power-on as before.

The bootstrap still mounts `/dev/disk/by-id/scsi-0SCW_sbs_volume-<id>`; the ID is now the Block
Storage answer's, which is the same ID the Instance API shows.

Cleanup is unchanged: delete the server, then each owned volume through Block Storage, plus any
found by the two run-owned names. A never-attached volume deletes directly. Because the SBS
root takes no run-owned name, a recovery (`scw_find_created`) now writes what it found back to
the record, so the root's ID survives the server's deletion.

`check` now also lists Block Storage volumes, so a key without Block Storage access fails at
check, not mid-launch. The key needs `InstancesFullAccess` and `BlockStorageFullAccess` on the
project, as the console already asks; Marketplace's local-image list needs no extra set.

## Phases

| Phase | What | State |
| --- | --- | --- |
| 1 | Builders, broker order, recovery write-back, smoke tests | Built |
| 2 | willowgraysen data plan/apply (the person's passkey), then a dry run | Waits for the person |
