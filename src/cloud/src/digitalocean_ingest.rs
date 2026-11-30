//! DigitalOcean resources owned by a single bounded ingest job.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Error, Result};

use crate::digitalocean_spaces::REGIONS;
use crate::transport::{HttpRequest, HttpResponse, Transport};

const DROPLETS: &str = "https://api.digitalocean.com/v2/droplets";
const VOLUMES: &str = "https://api.digitalocean.com/v2/volumes";
/// DigitalOcean's size list, read whole: about 150 sizes, under one page of 200.
const SIZE_LIST: &str = "https://api.digitalocean.com/v2/sizes?per_page=200";
const TAG: &str = "pigeon-ingest";
const NAME_PREFIX: &str = "pigeon-ingest-";

/// The default Droplet size: the only one a plan without `size` uses.
pub const SIZE: &str = "s-4vcpu-8gb";
pub const IMAGE: &str = "ubuntu-24-04-x64";
pub const VOLUME_FILESYSTEM: &str = "ext4";

/// A Droplet size an ingest run may use, as DigitalOcean lists it (`GET /v2/sizes`): its slug,
/// vCPUs, memory (MiB), local disk (GB) and list price an hour in US dollars. A plan for any
/// size but the default reads DigitalOcean's own size list ([`offered`]) and refuses a size the
/// list does not have, does not offer in the run's region, or offers with less disk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub slug: &'static str,
    pub vcpus: u16,
    pub memory_mib: u32,
    pub disk_gb: u32,
    pub usd_hourly: f64,
}

/// The sizes an ingest run may ask for: the default, and the Basic Premium Intel sizes.
pub const SIZES: &[Size] = &[
    Size {
        slug: SIZE,
        vcpus: 4,
        memory_mib: 8192,
        disk_gb: 160,
        usd_hourly: 0.07143,
    },
    Size {
        slug: "s-2vcpu-8gb-160gb-intel",
        vcpus: 2,
        memory_mib: 8192,
        disk_gb: 160,
        usd_hourly: 0.07143,
    },
    Size {
        slug: "s-4vcpu-8gb-240gb-intel",
        vcpus: 4,
        memory_mib: 8192,
        disk_gb: 240,
        usd_hourly: 0.09524,
    },
    Size {
        slug: "s-4vcpu-16gb-320gb-intel",
        vcpus: 4,
        memory_mib: 16384,
        disk_gb: 320,
        usd_hourly: 0.14286,
    },
    Size {
        slug: "s-8vcpu-16gb-480gb-intel",
        vcpus: 8,
        memory_mib: 16384,
        disk_gb: 480,
        usd_hourly: 0.19048,
    },
    Size {
        slug: "s-8vcpu-32gb-640gb-intel",
        vcpus: 8,
        memory_mib: 32768,
        disk_gb: 640,
        usd_hourly: 0.28571,
    },
];

/// The allowed size named `slug`.
pub fn size(slug: &str) -> Option<&'static Size> {
    SIZES.iter().find(|size| size.slug == slug)
}

/// What DigitalOcean's size list says of one size.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Offered {
    pub slug: String,
    pub vcpus: u64,
    pub memory_mib: u64,
    pub disk_gb: u64,
    pub usd_hourly: f64,
    pub usd_monthly: f64,
    pub available: bool,
    /// The region asked about is among the size's regions.
    pub in_region: bool,
}

fn lower_hex(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn run_id_valid(id: &str) -> bool {
    id.len() == 32 && lower_hex(id.as_bytes())
}

fn name_valid(name: &str) -> bool {
    name.strip_prefix(NAME_PREFIX).is_some_and(run_id_valid)
}

fn uuid_valid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                lower_hex(&[byte])
            }
        })
}

fn canonical_id(path: &str) -> bool {
    let Some(id) = path.strip_prefix('/') else {
        return false;
    };
    id.parse::<u64>()
        .is_ok_and(|number| number > 0 && id == number.to_string())
}

pub(crate) fn allowed(method: &str, url: &str) -> bool {
    if url == SIZE_LIST {
        return method == "GET";
    }
    if let Some(path) = url.strip_prefix(DROPLETS) {
        // DigitalOcean's list filters `tag_name` and `name` cannot be combined: look up by
        // exact name, then require the tag on the row. A single Droplet is read by its ID.
        return method == "GET"
            && (path
                .strip_prefix("?name=")
                .and_then(|rest| rest.strip_suffix("&per_page=2"))
                .is_some_and(name_valid)
                || canonical_id(path));
    }
    let Some(path) = url.strip_prefix(VOLUMES) else {
        return false;
    };
    match method {
        "POST" => {
            path.is_empty()
                || path
                    .strip_prefix('/')
                    .and_then(|rest| rest.strip_suffix("/actions"))
                    .is_some_and(uuid_valid)
        }
        "DELETE" => path.strip_prefix('/').is_some_and(uuid_valid),
        "GET" => {
            path.strip_prefix('/').is_some_and(uuid_valid)
                || path.strip_prefix("?name=").is_some_and(|query| {
                    query.split_once("&region=").is_some_and(|(name, rest)| {
                        name_valid(name)
                            && rest
                                .strip_suffix("&per_page=2")
                                .is_some_and(|region| REGIONS.contains(&region))
                    })
                })
        }
        _ => false,
    }
}

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

/// A run has one resource name in its approved region. Neither ID alone authorizes deletion.
pub struct Target<'a> {
    name: String,
    region: &'a str,
}

impl<'a> Target<'a> {
    pub fn new(run_id: &str, region: &'a str) -> Result<Self> {
        if !run_id_valid(run_id) || !REGIONS.contains(&region) {
            return Err(bad("Invalid DigitalOcean ingest resource identity."));
        }
        Ok(Self {
            name: format!("{NAME_PREFIX}{run_id}"),
            region,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        format!("Pigeon ingest scratch for {}", self.name)
    }
}

/// A create request is sent once. An ambiguous result requires reconciliation by identity.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Created<T> {
    Accepted(T),
    /// Refused before or without a provider reason (a local check, or an older broker).
    Rejected(u16),
    /// The provider refused it and said why: its error id and message, never a request body.
    Refused {
        status: u16,
        reason: String,
    },
    Unknown,
}

/// Where attaching a run's volume to its Droplet stands.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attachment {
    /// The provider reports the volume attached to exactly the run's Droplet.
    Attached,
    /// An attach was requested, or one is still in progress; look again later.
    Requested,
    /// The provider refused the attach and said why.
    Refused { status: u16, reason: String },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    Absent,
    Requested,
    Attached,
}

async fn request(
    transport: &dyn Transport,
    token: &str,
    method: &str,
    url: String,
    body: Option<Value>,
) -> Result<HttpResponse> {
    transport
        .send(HttpRequest {
            method: method.into(),
            url,
            headers: vec![
                ("Authorization".into(), format!("Bearer {token}")),
                ("Content-Type".into(), "application/json".into()),
            ],
            body: body.map_or_else(String::new, |value| value.to_string()),
        })
        .await
        .map_err(|_| bad("DigitalOcean ingest request failed."))
}

fn read(response: &HttpResponse) -> Result<Value> {
    serde_json::from_str(&response.body).map_err(|_| bad("Invalid DigitalOcean ingest response."))
}

/// The provider's own reason for a refusal: its error `id` and `message`, printable ASCII only
/// and at most 240 bytes, so a refusal can say why without carrying anything else.
pub fn reason(body: &str) -> String {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let id = value["id"].as_str().unwrap_or_default();
    let message = value["message"].as_str().unwrap_or_default();
    let joined = match (id.is_empty(), message.is_empty()) {
        (false, false) => format!("{id}: {message}"),
        (false, true) => id.to_owned(),
        (true, false) => message.to_owned(),
        (true, true) => String::new(),
    };
    let mut clean: String = joined
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    if clean.len() > 240 {
        clean.truncate(240);
    }
    clean.trim().to_owned()
}

fn outcome<T>(
    result: Result<HttpResponse>,
    accepted: u16,
    identify: impl FnOnce(&Value) -> Option<T>,
) -> Created<T> {
    let Ok(response) = result else {
        return Created::Unknown;
    };
    match response.status {
        status if status == accepted => read(&response)
            .ok()
            .and_then(|value| identify(&value))
            .map_or(Created::Unknown, Created::Accepted),
        status @ (400 | 401 | 403 | 404 | 422) => Created::Refused {
            status,
            reason: reason(&response.body),
        },
        _ => Created::Unknown,
    }
}

fn identifies(row: &Value, target: &Target<'_>) -> bool {
    row["name"].as_str() == Some(target.name())
        && row["region"]["slug"].as_str() == Some(target.region)
}

fn volume_id<'a>(row: &'a Value, target: &Target<'_>) -> Option<&'a str> {
    if !identifies(row, target) || row["description"].as_str() != Some(&target.description()) {
        return None;
    }
    row["id"].as_str().filter(|id| uuid_valid(id))
}

fn droplet_id(row: &Value, target: &Target<'_>) -> Option<u64> {
    if !identifies(row, target)
        || !row["tags"]
            .as_array()?
            .iter()
            .any(|tag| tag.as_str() == Some(TAG))
    {
        return None;
    }
    row["id"].as_u64().filter(|id| *id > 0)
}

pub async fn create_volume(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    gib: u16,
) -> Created<String> {
    if !(1..=1024).contains(&gib) {
        return Created::Rejected(400);
    }
    let body = json!({
        "name": target.name(),
        "description": target.description(),
        "region": target.region,
        "size_gigabytes": gib,
        "filesystem_type": VOLUME_FILESYSTEM,
    });
    let response = request(transport, token, "POST", VOLUMES.into(), Some(body)).await;
    outcome(response, 201, |value| {
        volume_id(&value["volume"], target).map(str::to_owned)
    })
}

/// Creates the run's Droplet with no volume: a team with no Droplet may not create a volume
/// (DigitalOcean answers 422), so the volume is created and attached after the Droplet.
/// `size_slug` must be one of [`SIZES`]; any other is refused before a request is sent.
pub async fn create_droplet(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    size_slug: &str,
    script: &str,
) -> Created<u64> {
    if size(size_slug).is_none() {
        return Created::Rejected(400);
    }
    let body = json!({
        "name": target.name(),
        "region": target.region,
        "size": size_slug,
        "image": IMAGE,
        "tags": [TAG],
        "backups": false,
        "ipv6": false,
        "monitoring": false,
        "user_data": script,
    });
    let response = request(transport, token, "POST", DROPLETS.into(), Some(body)).await;
    outcome(response, 202, |value| droplet_id(&value["droplet"], target))
}

/// Attaches the run's volume to the run's Droplet, after reading the volume: attached to that
/// Droplet is done, attached anywhere else is an error, and otherwise one attach is requested.
/// Repeating it is safe: an attach creates nothing, and an attached volume is never re-sent.
pub async fn attach_volume(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    volume: &str,
    droplet: u64,
) -> Result<Attachment> {
    if !uuid_valid(volume) || droplet == 0 {
        return Err(bad("Invalid DigitalOcean ingest attachment."));
    }
    let url = format!("{VOLUMES}/{volume}");
    let response = request(transport, token, "GET", url.clone(), None).await?;
    if response.status != 200 {
        return Err(bad(format!(
            "DigitalOcean ingest volume lookup returned HTTP {}.",
            response.status
        )));
    }
    let body = read(&response)?;
    let row = &body["volume"];
    if volume_id(row, target) != Some(volume) {
        return Err(bad(
            "Could not verify DigitalOcean ingest Volume ownership.",
        ));
    }
    let attached: Vec<u64> = row["droplet_ids"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    match attached.as_slice() {
        [] => {}
        [only] if *only == droplet => return Ok(Attachment::Attached),
        _ => {
            return Err(bad(
                "The DigitalOcean ingest volume is attached to another Droplet.",
            ));
        }
    }
    let body = json!({"type": "attach", "droplet_id": droplet, "region": target.region});
    let response = request(
        transport,
        token,
        "POST",
        format!("{url}/actions"),
        Some(body),
    )
    .await?;
    Ok(match response.status {
        200..=299 => Attachment::Requested,
        status @ (400 | 401 | 403 | 404 | 422) => Attachment::Refused {
            status,
            reason: reason(&response.body),
        },
        status => {
            return Err(bad(format!(
                "DigitalOcean ingest volume attach returned HTTP {status}."
            )));
        }
    })
}

fn unique<T>(
    response: &HttpResponse,
    key: &str,
    identify: impl Fn(&Value) -> Option<T>,
) -> Result<Option<T>> {
    if response.status != 200 {
        return Err(bad(format!(
            "DigitalOcean ingest resource lookup returned HTTP {}.",
            response.status
        )));
    }
    let body = read(response)?;
    let rows = body[key]
        .as_array()
        .ok_or_else(|| bad("DigitalOcean ingest resource list was missing."))?;
    let mut found = rows.iter().filter_map(identify);
    let one = found.next();
    if !body["links"]["pages"]["next"].is_null() || found.next().is_some() {
        return Err(bad("DigitalOcean ingest resource identity was ambiguous."));
    }
    Ok(one)
}

pub async fn find_volume(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
) -> Result<Option<String>> {
    let url = format!(
        "{VOLUMES}?name={}&region={}&per_page=2",
        target.name(),
        target.region
    );
    let response = request(transport, token, "GET", url, None).await?;
    unique(&response, "volumes", |row| {
        volume_id(row, target).map(str::to_owned)
    })
}

pub async fn find_droplet(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
) -> Result<Option<u64>> {
    let url = format!("{DROPLETS}?name={}&per_page=2", target.name());
    let response = request(transport, token, "GET", url, None).await?;
    unique(&response, "droplets", |row| droplet_id(row, target))
}

async fn delete(transport: &dyn Transport, token: &str, url: String) -> Result<Removal> {
    let response = request(transport, token, "DELETE", url, None).await?;
    match response.status {
        204 | 404 => Ok(Removal::Requested),
        status => Err(bad(format!(
            "DigitalOcean ingest resource deletion returned HTTP {status}."
        ))),
    }
}

pub async fn remove_droplet(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    id: u64,
) -> Result<Removal> {
    let path = format!("/{id}");
    if !canonical_id(&path) {
        return Err(bad("Invalid DigitalOcean Droplet ID."));
    }
    let url = format!("{DROPLETS}{path}");
    let response = request(transport, token, "GET", url.clone(), None).await?;
    match response.status {
        404 => Ok(Removal::Absent),
        200 if droplet_id(&read(&response)?["droplet"], target) == Some(id) => {
            delete(transport, token, url).await
        }
        _ => Err(bad(
            "Could not verify DigitalOcean ingest Droplet ownership.",
        )),
    }
}

/// Whether Droplet `id` exists and is the run's own (name, region and tag), read by its ID.
pub async fn owns_droplet(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    id: u64,
) -> Result<bool> {
    if id == 0 {
        return Err(bad("Invalid DigitalOcean Droplet ID."));
    }
    let response = request(transport, token, "GET", format!("{DROPLETS}/{id}"), None).await?;
    match response.status {
        404 => Ok(false),
        200 => Ok(droplet_id(&read(&response)?["droplet"], target) == Some(id)),
        status => Err(bad(format!(
            "DigitalOcean ingest Droplet lookup returned HTTP {status}."
        ))),
    }
}

/// Check a bootstrap request against the exact owned Droplet's public IPv4 address.
pub async fn public_ipv4(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    id: u64,
) -> Result<Option<std::net::Ipv4Addr>> {
    if id == 0 {
        return Err(bad("Invalid DigitalOcean Droplet ID."));
    }
    let response = request(transport, token, "GET", format!("{DROPLETS}/{id}"), None).await?;
    if response.status != 200 {
        return Ok(None);
    }
    let body = read(&response)?;
    let droplet = &body["droplet"];
    if droplet_id(droplet, target) != Some(id) {
        return Err(bad(
            "Could not verify DigitalOcean ingest Droplet ownership.",
        ));
    }
    let mut public = droplet["networks"]["v4"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|network| network["type"].as_str() == Some("public"))
        .filter_map(|network| network["ip_address"].as_str()?.parse().ok());
    let address = public.next();
    if public.next().is_some() {
        return Err(bad("DigitalOcean returned ambiguous public addresses."));
    }
    Ok(address)
}

/// A volume is deleted only after the provider reports it detached. A later GET confirms absence.
pub async fn remove_volume(
    transport: &dyn Transport,
    token: &str,
    target: &Target<'_>,
    id: &str,
) -> Result<Removal> {
    if !uuid_valid(id) {
        return Err(bad("Invalid DigitalOcean Volume ID."));
    }
    let url = format!("{VOLUMES}/{id}");
    let response = request(transport, token, "GET", url.clone(), None).await?;
    match response.status {
        404 => Ok(Removal::Absent),
        200 => {
            let body = read(&response)?;
            let row = &body["volume"];
            if volume_id(row, target) != Some(id) {
                return Err(bad(
                    "Could not verify DigitalOcean ingest Volume ownership.",
                ));
            }
            if !row
                .get("droplet_ids")
                .is_some_and(|ids| ids.is_null() || ids.as_array().is_some_and(Vec::is_empty))
            {
                return Ok(Removal::Attached);
            }
            delete(transport, token, url).await
        }
        _ => Err(bad(
            "Could not verify DigitalOcean ingest Volume ownership.",
        )),
    }
}

/// Reads DigitalOcean's size list for one allowed size, as offered in `region`: `None` when the
/// list does not have it. Only a size in [`SIZES`], in a known region, is asked about.
pub async fn offered(
    transport: &dyn Transport,
    token: &str,
    slug: &str,
    region: &str,
) -> Result<Option<Offered>> {
    if size(slug).is_none() || !REGIONS.contains(&region) {
        return Err(bad("Invalid DigitalOcean ingest size."));
    }
    let response = request(transport, token, "GET", SIZE_LIST.into(), None).await?;
    if response.status != 200 {
        return Err(bad(format!(
            "DigitalOcean size list returned HTTP {}.",
            response.status
        )));
    }
    let body = read(&response)?;
    let rows = body["sizes"]
        .as_array()
        .ok_or_else(|| bad("DigitalOcean size list was missing."))?;
    let Some(row) = rows.iter().find(|row| row["slug"].as_str() == Some(slug)) else {
        if !body["links"]["pages"]["next"].is_null() {
            return Err(bad("DigitalOcean size list has more than one page."));
        }
        return Ok(None);
    };
    let number = |field: &str| row[field].as_u64().unwrap_or_default();
    Ok(Some(Offered {
        slug: slug.to_owned(),
        vcpus: number("vcpus"),
        memory_mib: number("memory"),
        disk_gb: number("disk"),
        usd_hourly: row["price_hourly"].as_f64().unwrap_or_default(),
        usd_monthly: row["price_monthly"].as_f64().unwrap_or_default(),
        available: row["available"].as_bool().unwrap_or(false),
        in_region: row["regions"]
            .as_array()
            .is_some_and(|regions| regions.iter().any(|r| r.as_str() == Some(region))),
    }))
}
