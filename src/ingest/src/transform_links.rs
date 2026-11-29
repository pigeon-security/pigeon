//! Linking an original to the transcoded copy pigeon-cli's `transform` job made of it, from names
//! alone (docs/plans/transform-links.md).
//!
//! pigeon-cli ran two jobs over the originals. `deduplicate` wrote one copy per distinct content
//! to `<lower-case extension>/<sanitize_filename(basename)>`, adding `-2`, `-3`, … only when a
//! different file already held that name. `transform`, run with `--source source`, read
//! `source:<canonical extension>/` and wrote each output to
//! `<output extension>/<stem>-<sha256(source_path + "\u{1}" + relative_path)[..16]>.<output
//! extension>`. Video was re-encoded with varying thread counts, so outputs are not
//! byte-reproducible: the link is made by name. Everything here is ported from pigeon-cli
//! exactly (`core::data::{sanitize_filename, strict_stem, unique_path}`,
//! `transform::placement::group_key`, `transform::format::InputFileType`).
//!
//! The candidate made from the original's own name is *exact*; those with a collision suffix
//! (`-2` to `-5`) are *ambiguous*: another original with the same name may own them. A name hit
//! is exact only when no collision candidate of the same name was also found (then the plain
//! name may belong to the other original too).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::index::{MAX_PARAMS, Statement};
use crate::unchanged::sighting_id;

/// The digest's length in a transform output's name (pigeon-cli `NAME_HASH_HEX_LEN`).
pub const NAME_HASH_HEX_LEN: usize = 16;
/// `sanitize_filename`'s and `strict_stem`'s byte budget (pigeon-cli `MAX_FILENAME_LENGTH`).
pub const MAX_FILENAME_LENGTH: usize = 100;
/// The highest collision suffix tried: `-2` to this.
pub const MAX_SUFFIX: u32 = 5;
/// The alias pigeon-cli's transform runs read from: `--source source`.
pub const SOURCE_ALIAS: &str = "source";

/// pigeon-cli's `InputFileType`: the kinds `transform` read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Png,
    Jpeg,
    Heic,
    Mov,
    M4v,
    Mp4,
    Mp4Audio,
    Numbers,
    Xlsx,
    Xls,
    Csv,
    M4a,
    Mp3,
    Aac,
    Wav,
    Opus,
    Doc,
    Docx,
    Pages,
    Rtf,
    Pdf,
    Epub,
    Pptx,
    Key,
    Txt,
    Md,
    Rst,
    Textclipping,
    Tsv,
    Avif,
    Tif,
    Tiff,
    Webp,
    Ico,
    Icns,
    Procreate,
    Procreate2,
    Ai,
    Emz,
    Svg,
    Bmp,
    Eps,
    Ics,
    Vcf,
}

/// Every kind, in pigeon-cli's declaration order.
pub const KINDS: [InputKind; 44] = [
    InputKind::Png,
    InputKind::Jpeg,
    InputKind::Heic,
    InputKind::Mov,
    InputKind::M4v,
    InputKind::Mp4,
    InputKind::Mp4Audio,
    InputKind::Numbers,
    InputKind::Xlsx,
    InputKind::Xls,
    InputKind::Csv,
    InputKind::M4a,
    InputKind::Mp3,
    InputKind::Aac,
    InputKind::Wav,
    InputKind::Opus,
    InputKind::Doc,
    InputKind::Docx,
    InputKind::Pages,
    InputKind::Rtf,
    InputKind::Pdf,
    InputKind::Epub,
    InputKind::Pptx,
    InputKind::Key,
    InputKind::Txt,
    InputKind::Md,
    InputKind::Rst,
    InputKind::Textclipping,
    InputKind::Tsv,
    InputKind::Avif,
    InputKind::Tif,
    InputKind::Tiff,
    InputKind::Webp,
    InputKind::Ico,
    InputKind::Icns,
    InputKind::Procreate,
    InputKind::Procreate2,
    InputKind::Ai,
    InputKind::Emz,
    InputKind::Svg,
    InputKind::Bmp,
    InputKind::Eps,
    InputKind::Ics,
    InputKind::Vcf,
];

impl InputKind {
    /// The extensions of this kind, canonical first (pigeon-cli `extensions`).
    pub fn extensions(self) -> &'static [&'static str] {
        use InputKind::*;
        match self {
            Png => &["png"],
            Jpeg => &["jpg", "jpeg"],
            Heic => &["heic"],
            Mov => &["mov"],
            M4v => &["m4v"],
            Mp4 | Mp4Audio => &["mp4"],
            Numbers => &["numbers"],
            Xlsx => &["xlsx"],
            Xls => &["xls"],
            Csv => &["csv"],
            M4a => &["m4a"],
            Mp3 => &["mp3"],
            Aac => &["aac"],
            Wav => &["wav"],
            Opus => &["opus"],
            Doc => &["doc"],
            Docx => &["docx"],
            Pages => &["pages"],
            Rtf => &["rtf"],
            Pdf => &["pdf"],
            Epub => &["epub"],
            Pptx => &["pptx"],
            Key => &["key"],
            Txt => &["txt"],
            Md => &["md", "markdown", "mkd"],
            Rst => &["rst"],
            Textclipping => &["textclipping"],
            Tsv => &["tsv"],
            Avif => &["avif"],
            Tif => &["tif"],
            Tiff => &["tiff"],
            Webp => &["webp"],
            Ico => &["ico"],
            Icns => &["icns"],
            Procreate => &["procreate"],
            Procreate2 => &["procreate 2"],
            Ai => &["ai"],
            Emz => &["emz"],
            Svg => &["svg"],
            Bmp => &["bmp"],
            Eps => &["eps"],
            Ics => &["ics"],
            Vcf => &["vcf"],
        }
    }

    /// The prefix `--source source` read for this kind (pigeon-cli `canonical_extension`).
    pub fn canonical_extension(self) -> &'static str {
        self.extensions()[0]
    }

    /// The extension, and destination folder, of this kind's output (pigeon-cli
    /// `output_extension`).
    pub fn output_extension(self) -> &'static str {
        use InputKind::*;
        match self {
            Png | Jpeg | Heic => "jpg",
            Mov | M4v | Mp4 => "mp4",
            Mp4Audio | M4a | Mp3 | Aac | Wav | Opus => "opus",
            Numbers | Xlsx | Xls | Csv | Tsv => "csv",
            Doc | Docx | Pages | Rtf | Pdf | Epub | Pptx | Key => "pdf",
            Txt | Md | Rst | Textclipping | Ics | Vcf => "txt",
            Avif | Tif | Tiff | Webp | Bmp => "jpg",
            Ico | Icns | Procreate | Procreate2 => "png",
            Ai | Emz | Eps | Svg => "svg",
        }
    }

    /// Whether this kind went through `sheets` (and so `strict_stem`), and may have made one
    /// output per sheet (pigeon-cli `is_spreadsheet`).
    pub fn is_spreadsheet(self) -> bool {
        matches!(
            self,
            InputKind::Numbers | InputKind::Xlsx | InputKind::Xls | InputKind::Csv
        )
    }

    /// The kinds whose files carry extension `ext` (any case): two for `mp4` (video and audio),
    /// one for every other known extension, none for the rest.
    pub fn of_extension(ext: &str) -> Vec<InputKind> {
        let ext = ext.to_ascii_lowercase();
        KINDS
            .iter()
            .copied()
            .filter(|k| k.extensions().contains(&ext.as_str()))
            .collect()
    }
}

/// pigeon-cli `deduplicate::manifest::after_zip_separator`: the segment after the last `!`.
pub fn after_zip_separator(key: &str) -> &str {
    key.rsplit('!').next().unwrap_or(key)
}

/// pigeon-cli `core::data::sanitize_filename`: the final path component, its length capped at
/// [`MAX_FILENAME_LENGTH`] bytes keeping a short extension, or `file`.
pub fn sanitize_filename(name: &str) -> String {
    let base = match Path::new(name).file_name().and_then(|f| f.to_str()) {
        Some(base) if !base.is_empty() => base,
        _ => return "file".to_string(),
    };
    truncate_preserving_extension(base, MAX_FILENAME_LENGTH)
}

fn truncate_preserving_extension(name: &str, max_len: usize) -> String {
    if name.len() <= max_len {
        return name.to_string();
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() + 1 < max_len
    {
        return format!(
            "{}.{ext}",
            truncate_at_char_boundary(stem, max_len - ext.len() - 1)
        );
    }
    truncate_at_char_boundary(name, max_len)
}

fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// pigeon-cli `core::data::strict_stem`: the final path component reduced to `[A-Za-z0-9._-]`,
/// for spreadsheet kinds.
pub fn strict_stem(name: &str) -> String {
    let base = match Path::new(name).file_name().and_then(|f| f.to_str()) {
        Some(base) if !base.is_empty() => base,
        _ => return "file".to_string(),
    };
    slugify(base, MAX_FILENAME_LENGTH, "file")
}

fn slugify(name: &str, max_len: usize, fallback: &str) -> String {
    let mut slug = String::with_capacity(name.len().min(max_len));
    let mut pending_separator = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            if pending_separator && !slug.is_empty() {
                slug.push('-');
            }
            pending_separator = false;
            if slug.len() >= max_len {
                break;
            }
            slug.push(ch);
        } else {
            pending_separator = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    trimmed.to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// pigeon-cli `transform::placement::group_key`: an output's name without its extension.
pub fn group_key(source_path: &str, relative_path: &str, kind: InputKind) -> String {
    let raw_stem = Path::new(relative_path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("file");
    let stem = if kind.is_spreadsheet() {
        strict_stem(raw_stem)
    } else {
        sanitize_filename(raw_stem)
    };
    let digest = sha256_hex(format!("{source_path}\u{1}{relative_path}").as_bytes());
    format!("{stem}-{}", &digest[..NAME_HASH_HEX_LEN])
}

/// pigeon-cli `transform::placement::compute_destination_name`: a single output's file name.
pub fn destination_name(source_path: &str, relative_path: &str, kind: InputKind) -> String {
    format!(
        "{}.{}",
        group_key(source_path, relative_path, kind),
        kind.output_extension()
    )
}

/// pigeon-cli `core::data::unique_path`'s `n`th name for `name` (`n` from 2): `-n` before the
/// extension.
pub fn suffixed(name: &str, n: u32) -> String {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("file");
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => format!("{stem}-{n}.{ext}"),
        None => format!("{stem}-{n}"),
    }
}

/// One place pigeon-cli's transform may have written an original's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The output's key in a transform bucket: `<output extension>/<name>`.
    pub key: String,
    /// The original's name in `deduplicate`'s output (`relative_path` to `transform`).
    pub relative_path: String,
    /// `source:<folder>/`.
    pub source_path: String,
    /// 1 for the original's own name, else the collision suffix (2 to [`MAX_SUFFIX`]).
    pub suffix: u32,
    pub kind: InputKind,
}

/// The candidate transform keys of the original at `key`, the plain name's first. None when its
/// extension is no kind `transform` read.
///
/// The source folder is the canonical extension (what `--source source` read); when the
/// original's own lower-case extension differs (`jpeg`, `markdown`, `mkd`), that folder (where
/// `deduplicate` put it, and so what an explicit `--source source:jpeg/` would have read) is a
/// candidate too. An `mp4` is a candidate both as video (`mp4/`) and as audio (`opus/`).
/// Spreadsheets with more than one sheet were written as `<group>-NNofTT-<sheet>.csv`, which no
/// name alone predicts: only the single-output name is a candidate.
pub fn candidates(key: &str) -> Vec<Candidate> {
    let tail = after_zip_separator(key);
    let original = Path::new(tail)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(tail);
    let Some(ext) = Path::new(original).extension().and_then(|e| e.to_str()) else {
        return Vec::new();
    };
    let kinds = InputKind::of_extension(ext);
    let Some(first) = kinds.first() else {
        return Vec::new();
    };
    let lower = ext.to_ascii_lowercase();
    let mut folders = vec![first.canonical_extension().to_string()];
    if lower != folders[0] {
        folders.push(lower);
    }
    let plain = sanitize_filename(original);
    let mut out = Vec::new();
    for suffix in 1..=MAX_SUFFIX {
        let relative_path = if suffix == 1 {
            plain.clone()
        } else {
            suffixed(&plain, suffix)
        };
        for folder in &folders {
            let source_path = format!("{SOURCE_ALIAS}:{folder}/");
            for kind in &kinds {
                let key = format!(
                    "{}/{}",
                    kind.output_extension(),
                    destination_name(&source_path, &relative_path, *kind)
                );
                if out.iter().all(|c: &Candidate| c.key != key) {
                    out.push(Candidate {
                        key,
                        relative_path: relative_path.clone(),
                        source_path: source_path.clone(),
                        suffix,
                        kind: *kind,
                    });
                }
            }
        }
    }
    out
}

/// How sure a link is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    /// The original's own name, and no collision of that name was found.
    Exact,
    /// A collision name, or the own name while a collision of it also exists.
    Ambiguous,
}

/// A transform output the index holds a stored sighting of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub bucket: String,
    pub key: String,
    pub sha256: String,
    pub size: u64,
}

/// An original's link to a transform output, as its manifest line records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub bucket: String,
    pub key: String,
    /// The transform output's blob.
    pub sha256: String,
    pub size: u64,
    pub strength: Strength,
}

/// The links of the original at `key` from the outputs `found` among its candidates (in any
/// order; others are ignored): exact first, then by bucket and key.
pub fn links(key: &str, found: &[Found]) -> Vec<Link> {
    let cands = candidates(key);
    let hit = |c: &Candidate| found.iter().any(|f| f.key == c.key);
    // A collision name of the same (source folder) was also written: the plain name may be the
    // other original's.
    let collided = |plain: &Candidate| {
        cands.iter().any(|c| {
            c.suffix > 1 && c.source_path == plain.source_path && c.kind == plain.kind && hit(c)
        })
    };
    let mut out: Vec<Link> = Vec::new();
    for c in &cands {
        let strength = if c.suffix == 1 && !collided(c) {
            Strength::Exact
        } else {
            Strength::Ambiguous
        };
        for f in found.iter().filter(|f| f.key == c.key) {
            if out.iter().any(|l| l.bucket == f.bucket && l.key == f.key) {
                continue;
            }
            out.push(Link {
                bucket: f.bucket.clone(),
                key: f.key.clone(),
                sha256: f.sha256.clone(),
                size: f.size,
                strength,
            });
        }
    }
    out.sort_by(|a, b| {
        (a.strength != Strength::Exact, &a.bucket, &a.key).cmp(&(
            b.strength != Strength::Exact,
            &b.bucket,
            &b.key,
        ))
    });
    out
}

/// What a run found for an original: an exact link, only ambiguous ones, or none.
pub fn strength(links: &[Link]) -> Option<Strength> {
    if links.iter().any(|l| l.strength == Strength::Exact) {
        Some(Strength::Exact)
    } else if links.is_empty() {
        None
    } else {
        Some(Strength::Ambiguous)
    }
}

// ---- the job option and the index lookup ----

/// What a run does with an original whose transform exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// Read and copy it as before, and record the link.
    #[default]
    Link,
    /// Do not read an original with an exact link: record it skipped with flag `transformed`.
    /// Ambiguous ones are read.
    SkipTransformed,
}

/// A transform bucket as an earlier run of this instance ingested it: its sightings' account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransformSource {
    pub account: String,
    pub bucket: String,
}

/// The job option (`JobSpec::transform_links`), resolved and approved at plan time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransformLinks {
    pub sources: Vec<TransformSource>,
    #[serde(default)]
    pub policy: Policy,
}

/// Most original keys in one `transform-links` request.
pub const MANY: usize = 100;
/// The largest `transform-links` request and reply bodies.
pub const MANY_BODY: u64 = 256 * 1024;
pub const MANY_REPLY: u64 = 1024 * 1024;
/// Most transform sources a job may name.
pub const MAX_SOURCES: usize = 8;

/// A `transform-links` request: keys of the run's own source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinksMany {
    pub keys: Vec<String>,
}

/// A `transform-links` reply: for each key in order, the transform outputs found among its
/// candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinksReply {
    pub found: Vec<Vec<Found>>,
}

/// Whether a request is well formed: 1 to [`MANY`] distinct non-empty keys.
pub fn valid_request(request: &LinksMany) -> bool {
    let mut seen = std::collections::HashSet::new();
    (1..=MANY).contains(&request.keys.len())
        && request
            .keys
            .iter()
            .all(|key| !key.is_empty() && seen.insert(key.as_str()))
}

/// Whether a job's option is well formed: 1 to [`MAX_SOURCES`] distinct sources.
pub fn valid_option(option: &TransformLinks) -> bool {
    let mut seen = std::collections::HashSet::new();
    (1..=MAX_SOURCES).contains(&option.sources.len())
        && option.sources.iter().all(|s| {
            !s.account.is_empty()
                && !s.bucket.is_empty()
                && seen.insert((s.account.as_str(), s.bucket.as_str()))
        })
}

/// `data_ingest_plan`'s `transform_links` argument (`{buckets: [..], policy}`) resolved against
/// the instance's live runs, `(bucket, source account)` each: every account that ingested each
/// named bucket is a source. None when the argument is absent or null. A bucket no live run
/// ingested is refused: its outputs are not in the index.
pub fn resolve(
    arg: Option<&Value>,
    live_runs: &[(String, String)],
) -> Result<Option<TransformLinks>, String> {
    let Some(arg) = arg.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let shape = "transform_links takes {\"buckets\": [transform bucket names], \"policy\": \"link\" or \"skip_transformed\"}";
    let Some(object) = arg.as_object() else {
        return Err(shape.into());
    };
    if object.keys().any(|k| k != "buckets" && k != "policy") {
        return Err(shape.into());
    }
    let policy = match object.get("policy").map(|p| p.as_str()) {
        None | Some(Some("link")) => Policy::Link,
        Some(Some("skip_transformed")) => Policy::SkipTransformed,
        _ => return Err(shape.into()),
    };
    let Some(buckets) = object.get("buckets").and_then(Value::as_array) else {
        return Err(shape.into());
    };
    let mut names: Vec<&str> = Vec::new();
    for b in buckets {
        match b.as_str().filter(|s| !s.is_empty()) {
            Some(name) if !names.contains(&name) => names.push(name),
            _ => return Err(shape.into()),
        }
    }
    if names.is_empty() {
        return Err(shape.into());
    }
    let mut sources = Vec::new();
    for name in names {
        let before = sources.len();
        for (bucket, account) in live_runs {
            if bucket == name
                && !account.is_empty()
                && !sources
                    .iter()
                    .any(|s: &TransformSource| s.bucket == *bucket && s.account == *account)
            {
                sources.push(TransformSource {
                    account: account.clone(),
                    bucket: bucket.clone(),
                });
            }
        }
        if sources.len() == before {
            return Err(format!(
                "transform bucket `{name}` was not ingested by a live run of this instance, so the \
                 index holds none of its outputs"
            ));
        }
    }
    let option = TransformLinks { sources, policy };
    if !valid_option(&option) {
        return Err(format!(
            "transform_links names at most {MAX_SOURCES} bucket and account pairs"
        ));
    }
    Ok(Some(option))
}

/// The approval's line for a job's option.
pub fn plan_line(option: &TransformLinks) -> String {
    let sources: Vec<String> = option
        .sources
        .iter()
        .map(|s| format!("{} ({})", s.bucket, s.account))
        .collect();
    let what = match option.policy {
        Policy::Link => "read and copy every original as usual and record each link",
        Policy::SkipTransformed => {
            "leave unread (skipped, flag transformed) each original with an exact link; read \
             ambiguous ones and record their links"
        }
    };
    format!(
        "Link originals by name to their pigeon-cli transform outputs indexed from {}: {what}.",
        sources.join(", ")
    )
}

/// The estimate's note for `skip_transformed`.
pub const SKIP_NOTE: &str = "Originals with an exact transform link are skipped unread; how many is unknown until the run, so the estimate counts every object.";

/// Every candidate sighting id of `keys` in `sources`, with its bucket and key.
fn asked(sources: &[TransformSource], keys: &[String]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for key in keys {
        for c in candidates(key) {
            for s in sources {
                let id = sighting_id(&s.account, &s.bucket, &c.key);
                if seen.insert(id.clone()) {
                    out.push((id, s.bucket.clone(), c.key.clone()));
                }
            }
        }
    }
    out
}

/// The statements that find the stored top-level sightings, by id, of every candidate of `keys`
/// in `sources`, at most [`MAX_PARAMS`] parameters each.
pub fn statements(sources: &[TransformSource], keys: &[String]) -> Vec<Statement> {
    asked(sources, keys)
        .chunks(MAX_PARAMS)
        .map(|chunk| Statement {
            sql: format!(
                "SELECT s.id, s.bucket, s.key, s.sha256, s.size FROM index_sightings s \
WHERE s.id IN ({}) AND s.depth = 0 AND s.decision IN ('upload', 'duplicate') AND s.sha256 != ''",
                vec!["?"; chunk.len()].join(", ")
            ),
            params: chunk.iter().map(|(id, _, _)| json!(id)).collect(),
        })
        .collect()
}

/// The `index_hints` row (`a, b, kind, score, run`) that records manifest line `l`'s link `t`:
/// `a` is the original's SHA-256 when it was read, else `sighting:<line id>`; `b` the transform
/// output's SHA-256; `kind` `transform_exact` or `transform_ambiguous`.
pub fn hint_row(l: &crate::manifest::ManifestLine, t: &Link, run: &str) -> Vec<Value> {
    let a = if l.sha256.is_empty() {
        format!("sighting:{}", l.id)
    } else {
        l.sha256.clone()
    };
    let (kind, score) = match t.strength {
        Strength::Exact => ("transform_exact", 1.0),
        Strength::Ambiguous => ("transform_ambiguous", 0.5),
    };
    vec![
        json!(a),
        json!(t.sha256),
        json!(kind),
        json!(score),
        json!(run),
    ]
}

/// The reply for `keys` from the rows of [`statements`] (`id, bucket, key, sha256, size`), in
/// `keys` order.
pub fn reply(sources: &[TransformSource], keys: &[String], rows: &[Value]) -> LinksReply {
    let mut by_id = std::collections::HashMap::new();
    for row in rows {
        let size = row["size"]
            .as_u64()
            .or_else(|| row["size"].as_f64().map(|f| f as u64));
        let (Some(id), Some(bucket), Some(key), Some(sha256), Some(size)) = (
            row["id"].as_str(),
            row["bucket"].as_str(),
            row["key"].as_str(),
            row["sha256"].as_str(),
            size,
        ) else {
            continue;
        };
        by_id.insert(
            id.to_string(),
            Found {
                bucket: bucket.into(),
                key: key.into(),
                sha256: sha256.into(),
                size,
            },
        );
    }
    LinksReply {
        found: keys
            .iter()
            .map(|key| {
                asked(sources, std::slice::from_ref(key))
                    .into_iter()
                    .filter_map(|(id, _, _)| by_id.get(&id).cloned())
                    .collect()
            })
            .collect(),
    }
}
