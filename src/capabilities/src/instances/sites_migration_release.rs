//! Read-only source inventory and byte-verified copies into an exclusive staging bucket.
use std::collections::{BTreeMap, BTreeSet};

use pigeon_core::{
    Account,
    r2::{self, Manifest},
    sign::hex,
    site_publish::{self, Owner, Store},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use worker::{Error, Result};

// A synchronous phase owns a fixed subrequest and memory budget. Bigger inventories
// need an explicitly resumable migration that verifies checkpoints across requests.
const MAX_RELEASES: usize = 256;
const MAX_OBJECTS: usize = 1_000;
const MAX_OBJECT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_COPY_BYTES: u64 = 128 * 1024 * 1024;

/// Uploaded only with the approved private bucket as SITE. An accidental route
/// cannot expose staging data while the real serving Worker is unapproved.
pub const PREVIEW_MODULE: &str = include_str!("sites_migration_stage.js");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreMode {
    ReadOnly,
    Stage,
}

/// Bounded R2 operations against one exact linked account and bucket.
pub struct MigrationStore<'a> {
    account: &'a str,
    bearer: &'a str,
    bucket: &'a r2::Bucket,
    mode: StoreMode,
}

impl<'a> MigrationStore<'a> {
    pub fn new(account: &'a Account, bucket: &'a r2::Bucket, mode: StoreMode) -> Result<Self> {
        let bearer = account
            .bearer
            .as_deref()
            .ok_or_else(|| bad("site migration needs a linked account"))?;
        Ok(Self {
            account: &account.id,
            bearer,
            bucket,
            mode,
        })
    }
}

impl Store for MigrationStore<'_> {
    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        r2::list_one_page_with(self.bearer, self.account, self.bucket, prefix).await
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let limit = if key == r2::LIVE {
            128
        } else if key.starts_with("release-meta/") {
            512 * 1024
        } else if key.starts_with("deploys/") {
            2 * 1024 * 1024
        } else {
            MAX_OBJECT_BYTES as usize
        };
        r2::get_bounded_with(self.bearer, self.account, self.bucket, key, limit).await
    }

    async fn put(&self, key: &str, content_type: &str, body: Vec<u8>) -> Result<()> {
        if self.mode == StoreMode::ReadOnly {
            return Err(bad("the migration source bucket is read-only"));
        }
        r2::put_with(
            self.bearer,
            self.account,
            self.bucket,
            key,
            content_type,
            body,
        )
        .await
    }

    async fn put_objects(&self, _objects: Vec<r2::ObjectWrite>) -> Result<()> {
        Err(bad("site migration uses individually verified writes"))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub live_release: String,
    pub drill_release: Option<String>,
    pub digest: String,
    pub releases: usize,
    pub blobs: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CopyReport {
    pub snapshot: Snapshot,
    pub written: usize,
    pub reused: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DrillReport {
    pub published: String,
    pub rollback: String,
    pub published_root_sha256: String,
    pub rollback_root_sha256: String,
}

struct Inventory {
    snapshot: Snapshot,
    pointer: Vec<u8>,
    objects: BTreeMap<String, Object>,
}

struct Object {
    digest: String,
    bytes: u64,
    content_type: String,
}

fn bad(reason: impl Into<String>) -> Error {
    Error::RustError(reason.into())
}

fn sha(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn release_ids(keys: Vec<String>, prefix: &str) -> Result<BTreeSet<String>> {
    if keys.len() > MAX_RELEASES {
        return Err(bad("release inventory exceeds the migration budget"));
    }
    let ids = keys
        .iter()
        .map(|key| {
            key.strip_prefix(prefix)
                .and_then(|key| key.strip_suffix(".json"))
                .filter(|id| site_publish::is_release_id(id))
                .map(str::to_owned)
                .ok_or_else(|| bad(format!("unexpected migration release key {key}")))
        })
        .collect::<Result<BTreeSet<_>>>()?;
    if ids.len() != keys.len() {
        return Err(bad("duplicate release keys in the source inventory"));
    }
    Ok(ids)
}

async fn required<S: Store>(store: &S, key: &str) -> Result<Vec<u8>> {
    let bytes = store
        .get(key)
        .await?
        .ok_or_else(|| bad(format!("missing migration object {key}")))?;
    if bytes.len() as u64 > MAX_OBJECT_BYTES {
        return Err(bad(format!(
            "migration object {key} exceeds the byte limit"
        )));
    }
    Ok(bytes)
}

fn insert_release_file(objects: &mut BTreeMap<String, Object>, key: String, bytes: &[u8]) {
    objects.insert(
        key,
        Object {
            digest: sha(bytes),
            bytes: bytes.len() as u64,
            content_type: "application/json".into(),
        },
    );
}

fn verify_blob_entry(entry: &r2::Entry) -> Result<()> {
    if entry.blob.len() != 64
        || !entry
            .blob
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || entry.size > MAX_OBJECT_BYTES
    {
        return Err(bad("release contains an invalid or oversized blob"));
    }
    Ok(())
}

fn insert_blob(objects: &mut BTreeMap<String, Object>, entry: &r2::Entry) -> Result<()> {
    verify_blob_entry(entry)?;
    let blob = objects
        .entry(r2::blob_key(&entry.blob))
        .or_insert_with(|| Object {
            digest: entry.blob.clone(),
            bytes: entry.size,
            content_type: entry.content_type.clone(),
        });
    if blob.bytes != entry.size {
        return Err(bad("a shared blob has conflicting manifest sizes"));
    }
    if objects.len() >= MAX_OBJECTS {
        return Err(bad("release objects exceed the migration budget"));
    }
    Ok(())
}

fn verify_release(
    release: &str,
    owner: &Owner<'_>,
    manifest: &Manifest,
    provenance: &Value,
) -> Result<()> {
    if provenance["instance"] != owner.instance
        || provenance["site"] != owner.site
        || provenance["base_url"] != owner.base_url
        || site_publish::release_id(provenance, manifest) != release
    {
        return Err(bad(format!(
            "release {release} differs from the approved publishing identity"
        )));
    }
    Ok(())
}

fn legacy_commit_manifest(key: &str) -> bool {
    key.strip_prefix("deploys/")
        .and_then(|id| id.strip_suffix(".json"))
        .is_some_and(|id| {
            id.len() == 40
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

async fn inventory<S: Store>(
    store: &S,
    owner: &Owner<'_>,
    allow_legacy_commits: bool,
) -> Result<Inventory> {
    let pointer = required(store, r2::LIVE).await?;
    let live_release = std::str::from_utf8(&pointer)
        .map_err(|_| bad("invalid live pointer"))?
        .trim();
    let mut manifests = store.list("deploys/").await?;
    // The earlier publisher stored bare Git commit manifests without provenance.
    // Only immutable releases with matching provenance are eligible to stage.
    if allow_legacy_commits {
        manifests.retain(|key| !legacy_commit_manifest(key));
    }
    let ids = release_ids(manifests, "deploys/")?;
    let metadata = release_ids(store.list("release-meta/").await?, "release-meta/")?;
    if ids != metadata || !ids.contains(live_release) {
        return Err(bad(
            "source release inventory is incomplete or has no immutable live release",
        ));
    }
    let mut objects = BTreeMap::new();
    for release in &ids {
        let manifest_key = r2::manifest_key(release);
        let metadata_key = site_publish::release_key(release);
        let manifest_bytes = required(store, &manifest_key).await?;
        let metadata_bytes = required(store, &metadata_key).await?;
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes)?;
        let provenance: Value = serde_json::from_slice(&metadata_bytes)?;
        verify_release(release, owner, &manifest, &provenance)?;
        insert_release_file(&mut objects, manifest_key, &manifest_bytes);
        insert_release_file(&mut objects, metadata_key, &metadata_bytes);
        for entry in manifest.values() {
            insert_blob(&mut objects, entry)?;
        }
        if objects.len() >= MAX_OBJECTS {
            return Err(bad("release objects exceed the migration budget"));
        }
    }
    let mut digest = Sha256::new();
    digest.update(sha(&pointer));
    for (key, object) in &objects {
        digest.update(key.as_bytes());
        digest.update([0]);
        digest.update(object.digest.as_bytes());
        digest.update(object.bytes.to_be_bytes());
    }
    let bytes = objects.values().map(|object| object.bytes).sum::<u64>() + pointer.len() as u64;
    if bytes > MAX_COPY_BYTES {
        return Err(bad("release bytes exceed the migration budget"));
    }
    let snapshot = Snapshot {
        live_release: live_release.to_owned(),
        drill_release: ids.iter().find(|id| id.as_str() != live_release).cloned(),
        digest: hex(&digest.finalize()),
        releases: ids.len(),
        blobs: objects.len() - 2 * ids.len(),
        bytes,
    };
    Ok(Inventory {
        snapshot,
        pointer,
        objects,
    })
}

/// A verified response candidate for an authenticated, operator-only preview.
/// The caller decides whether to return bytes or just integrity metadata.
#[derive(Debug)]
pub struct PreviewFile {
    pub status: u16,
    pub entry: r2::Entry,
    pub body: Vec<u8>,
    pub release: String,
    pub commit: Option<String>,
}

/// Resolve a URL pathname exactly as Sites does, using the approved staging
/// release only. Read and verify bytes directly from the private bucket.
pub async fn preview_file<S: Store>(
    staged: &S,
    owner: &Owner<'_>,
    reviewed_release: &str,
    raw_path: &str,
) -> Result<Option<PreviewFile>> {
    if !site_publish::is_release_id(reviewed_release) || !raw_path.starts_with('/') {
        return Err(bad("invalid preview release or URL path"));
    }
    let path = site_publish::decode_path(raw_path).ok_or_else(|| bad("invalid preview path"))?;
    let pointer = required(staged, r2::LIVE).await?;
    if std::str::from_utf8(&pointer).map(str::trim).ok() != Some(reviewed_release) {
        return Err(bad("staged preview release changed"));
    }
    let manifest: Manifest =
        serde_json::from_slice(&required(staged, &r2::manifest_key(reviewed_release)).await?)?;
    let provenance: Value = serde_json::from_slice(
        &required(staged, &site_publish::release_key(reviewed_release)).await?,
    )?;
    verify_release(reviewed_release, owner, &manifest, &provenance)?;
    let Some((status, _, entry)) = site_publish::pick(&manifest, &path) else {
        return Ok(None);
    };
    verify_blob_entry(entry)?;
    let body = required(staged, &r2::blob_key(&entry.blob)).await?;
    if body.len() as u64 != entry.size || sha(&body) != entry.blob {
        return Err(bad("staged preview response failed content verification"));
    }
    Ok(Some(PreviewFile {
        status,
        entry: entry.clone(),
        body,
        release: reviewed_release.to_owned(),
        commit: provenance["commit"].as_str().map(str::to_owned),
    }))
}

/// Review bytes recorded in release identities and the exact source release inventory.
/// Blob bodies are verified during `copy` before a destination pointer is written.
pub async fn snapshot<S: Store>(source: &S, owner: &Owner<'_>) -> Result<Snapshot> {
    Ok(inventory(source, owner, true).await?.snapshot)
}

async fn stage<D: Store>(
    destination: &D,
    key: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> Result<bool> {
    if let Some(existing) = destination.get(key).await? {
        if existing != bytes {
            return Err(bad(format!(
                "destination already contains different bytes at {key}"
            )));
        }
        return Ok(false);
    }
    // The caller holds the exclusive staging reservation. Store cannot issue conditional puts.
    let digest = sha(&bytes);
    let len = bytes.len();
    destination.put(key, content_type, bytes).await?;
    let stored = required(destination, key).await?;
    if stored.len() != len || sha(&stored) != digest {
        return Err(bad(format!("destination verification failed for {key}")));
    }
    Ok(true)
}

/// Copy one reviewed snapshot into an exclusive, non-serving staging bucket. The source is
/// read-only. Existing identical bytes make retries idempotent; conflicting data stops safely.
/// The staged pointer is written only after readback verification and an unchanged source check.
pub async fn copy<S: Store, D: Store>(
    source: &S,
    destination: &D,
    owner: &Owner<'_>,
    reviewed: &Snapshot,
) -> Result<CopyReport> {
    let reviewed_source = inventory(source, owner, true).await?;
    if reviewed_source.snapshot != *reviewed {
        return Err(bad("source release inventory changed since review"));
    }
    for prefix in ["blobs/", "deploys/", "release-meta/"] {
        if destination
            .list(prefix)
            .await?
            .iter()
            .any(|key| !reviewed_source.objects.contains_key(key))
        {
            return Err(bad(
                "destination already contains a different release inventory",
            ));
        }
    }
    if destination
        .get(r2::LIVE)
        .await?
        .is_some_and(|live| live != reviewed_source.pointer)
    {
        return Err(bad("destination already has a different live pointer"));
    }
    let mut written = 0;
    for (key, object) in &reviewed_source.objects {
        let bytes = required(source, key).await?;
        if bytes.len() as u64 != object.bytes || sha(&bytes) != object.digest {
            return Err(bad(format!("source content verification failed for {key}")));
        }
        written += usize::from(stage(destination, key, &object.content_type, bytes).await?);
    }
    if inventory(source, owner, true).await?.snapshot != *reviewed {
        return Err(bad("source release inventory changed during copy"));
    }
    written +=
        usize::from(stage(destination, r2::LIVE, "text/plain", reviewed_source.pointer).await?);
    Ok(CopyReport {
        snapshot: reviewed.clone(),
        written,
        reused: reviewed_source.objects.len() + 1 - written,
    })
}

async fn checked_root<S: Store>(store: &S, owner: &Owner<'_>, release: &str) -> Result<String> {
    let root = preview_file(store, owner, release, "/")
        .await?
        .filter(|file| file.status == 200)
        .ok_or_else(|| {
            bad(format!(
                "staged release {release} has no verified root page"
            ))
        })?;
    Ok(root.entry.blob)
}

/// Rehearse changing and rolling back the live pointer in the private staging
/// bucket. The caller holds its exclusive reservation throughout the drill.
pub async fn drill<S: Store>(
    staged: &S,
    owner: &Owner<'_>,
    reviewed: &Snapshot,
) -> Result<DrillReport> {
    let initial = inventory(staged, owner, false).await?;
    if initial.snapshot != *reviewed {
        return Err(bad("the private stage changed since review"));
    }
    let alternate = reviewed
        .drill_release
        .as_deref()
        .ok_or_else(|| bad("a staged publish and rollback drill needs a second release"))?;
    let initial_root = checked_root(staged, owner, &reviewed.live_release).await?;
    let publication = async {
        site_publish::activate(staged, alternate, None).await?;
        checked_root(staged, owner, alternate).await
    }
    .await;
    // After an ambiguous write failure, recover only from the exact pointer the
    // drill attempted to set. Leave an unrelated pointer for operator review.
    let restoration = async {
        let pointer = required(staged, r2::LIVE).await?;
        if pointer == alternate.as_bytes() {
            staged
                .put(r2::LIVE, "text/plain", initial.pointer.clone())
                .await?;
        } else if pointer != initial.pointer {
            return Err(bad("the staging pointer changed outside this drill"));
        }
        if required(staged, r2::LIVE).await? != initial.pointer
            || checked_root(staged, owner, &reviewed.live_release).await? != initial_root
        {
            return Err(bad(
                "the restored staging pointer or root did not match review",
            ));
        }
        Ok(())
    }
    .await;
    if let Err(error) = restoration {
        return Err(bad(format!(
            "staged drill could not confirm restoration: {error}"
        )));
    }
    let published_root_sha256 = publication.map_err(|error| {
        bad(format!(
            "staged publish failed; the reviewed pointer was restored: {error}"
        ))
    })?;
    Ok(DrillReport {
        published: alternate.to_owned(),
        rollback: reviewed.live_release.clone(),
        published_root_sha256,
        rollback_root_sha256: initial_root,
    })
}
