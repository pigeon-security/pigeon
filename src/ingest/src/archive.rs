//! Zip archives, opened safely (decision 13.2): limits on depth, entries, member size, ratio
//! and total inflated bytes, counted on the bytes as they inflate; encrypted members not
//! opened; member names normalised and never used as paths.

use std::io::{Read, Seek};

use serde::{Deserialize, Serialize};

use crate::Error;

/// How many times its own size an archive may inflate to in all, nested archives included,
/// before it stops opening (`bomb_suspect`), when that is more than [`Limits::max_total_bytes`]
/// (docs/plans/ingest.md 13.2). Four: an archive of photos and videos, as a Google Takeout zip
/// is, stores its members about 1:1, and a nested zip counts twice (its own bytes as a member,
/// then its members'), so 4 leaves room for that and for documents and text that deflate 2 to 3
/// times, while an archive inflating to many times its size in small members (each under the
/// ratio check's floor) still stops. Bombs are caught member by member by the ratio check.
pub const EXPANSION_FACTOR: u64 = 4;

/// The limits for one top-level archive, nested archives included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Archives nested deeper than this are kept as files, not opened. The top level is depth 0.
    pub max_depth: u32,
    pub max_entries: u64,
    pub max_member_bytes: u64,
    /// Inflated over compressed, checked for members over [`Limits::ratio_floor`] bytes.
    pub max_ratio: u64,
    pub ratio_floor: u64,
    /// Inflated bytes in all: the floor of an archive's budget, see [`Limits::for_archive`].
    pub max_total_bytes: u64,
}

impl Limits {
    /// The limits a top-level archive of `compressed` bytes is opened under, in a spool that
    /// holds `capacity` bytes: its total inflated bytes may reach [`Limits::max_total_bytes`]
    /// (no more than the spool holds) or [`EXPANSION_FACTOR`] times the archive's own size,
    /// whichever is more. Members stream through the spool one at a time, each admitted before
    /// it is inflated, so the total bounds inflation, not the disk; it is still bounded by the
    /// spool, since an archive larger than the spool is never opened (`over_spool`).
    pub fn for_archive(&self, compressed: u64, capacity: u64) -> Limits {
        let mut limits = self.clone();
        limits.max_total_bytes = self
            .max_total_bytes
            .min(capacity)
            .max(compressed.saturating_mul(EXPANSION_FACTOR));
        limits
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_entries: 100_000,
            max_member_bytes: 8 << 30,
            max_ratio: 200,
            ratio_floor: 1 << 20,
            max_total_bytes: 32 << 30,
        }
    }
}

/// Why a file or member was treated specially. Serialised in snake case, joined by commas in
/// the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    Encrypted,
    UnsafePath,
    Symlink,
    BombSuspect,
    TooManyEntries,
    MemberTooLarge,
    DepthLimit,
    CrcMismatch,
    Unreadable,
    /// An archive type this runner does not open (tar, gzip, 7z, rar).
    NotOpened,
    /// Larger than the spool: hashed while streaming, not opened.
    OverSpool,
    /// Larger than the destination takes in this run (`job.skip_over`): not read, listed in
    /// the report.
    TooLarge,
    /// An original with an exact link to its pigeon-cli transform output, in a run that skips
    /// those (`transform_links.policy` `skip_transformed`): not read
    /// (docs/plans/transform-links.md).
    Transformed,
    /// A zip whose central directory names more entries than it can list (the same name twice:
    /// only the last is readable), so not every member was extracted. Added only in a run that
    /// does not keep archives, whose container is then kept whole (decision 13.2).
    DuplicateNames,
    /// A zip that fits the spool but whose walk does not: its own bytes and its largest member
    /// together are more than the spool holds. Kept whole and not opened, no member failing;
    /// a later run with more scratch can open it (`reopen_kept_archives`).
    OverScratch,
    /// The historical message was stored whole, but no MIME details could be extracted.
    ParseFailed,
    /// The historical message exceeded the live routing limit and used bounded I/O.
    OversizeStreamed,
}

impl Flag {
    /// Whether a zip's own line with this flag says it was kept whole, not opened completely, so
    /// a run with `reopen_kept_archives` reads and opens it again rather than skipping it as
    /// `unchanged` (docs/plans/ingest.md 13.2): it was not opened (`not_opened`, `over_spool`,
    /// `over_scratch`) or stopped part way (`bomb_suspect`, `too_many_entries`).
    pub fn reopens(self) -> bool {
        matches!(
            self,
            Flag::NotOpened
                | Flag::OverSpool
                | Flag::OverScratch
                | Flag::BombSuspect
                | Flag::TooManyEntries
        )
    }
}

/// Whether `head` starts like a zip archive (a local file header or an empty archive's end
/// record).
pub fn is_zip(head: &[u8]) -> bool {
    head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06")
}

/// One entry of an archive's central directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Its position in the central directory, from 0.
    pub index: u64,
    /// The name as stored, escaped for display (no control characters).
    pub raw_name: String,
    /// The normalised path: `\` to `/`, no leading `/` or drive, no `.` or `..` segments.
    pub path: String,
    pub declared_size: u64,
    pub compressed_size: u64,
    pub is_dir: bool,
    /// Flags from the directory alone: `encrypted`, `unsafe_path`, `symlink`.
    pub flags: Vec<Flag>,
}

/// The inflated bytes budget shared by an archive and the archives nested in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Budget {
    pub limits: Limits,
    /// Inflated bytes used so far.
    pub used: u64,
    /// Entries seen so far.
    pub entries: u64,
}

impl Budget {
    /// A fresh budget under `limits`.
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            used: 0,
            entries: 0,
        }
    }
}

impl Budget {
    /// Counts one more entry opened. Answers `TooManyEntries` when the limit is already reached.
    pub fn take_entry(&mut self) -> Result<(), Flag> {
        if self.entries >= self.limits.max_entries {
            return Err(Flag::TooManyEntries);
        }
        self.entries += 1;
        Ok(())
    }
}

/// An open zip archive. The `zip` crate keeps one entry per name, so when a directory holds the
/// same name twice only one of them is listed (the later data wins).
pub struct Zip<R: Read + Seek> {
    archive: zip::ZipArchive<R>,
    entries: Vec<Entry>,
    /// The central directory names entries it cannot list (or its count could not be read).
    hides: bool,
}

/// The AES extra field id, which marks an encrypted member.
const AES_EXTRA_ID: u16 = 0x9901;

/// Whether an extra-field block holds a field with id `want`.
fn has_extra(mut extra: &[u8], want: u16) -> bool {
    while extra.len() >= 4 {
        let id = u16::from_le_bytes([extra[0], extra[1]]);
        let len = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
        if id == want {
            return true;
        }
        match extra.get(4 + len..) {
            Some(rest) => extra = rest,
            None => return false,
        }
    }
    false
}

/// Normalises a stored member name (decision 13.2): `\` to `/`, no leading `/` or drive letter,
/// no `.` or `..` segments. Answers the path and whether the name was unsafe: it needed any of
/// that, or holds a NUL or another control character.
pub fn safe_path(raw: &str) -> (String, bool) {
    let flat = raw.replace('\\', "/");
    let mut rest = flat.as_str();
    let b = rest.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        rest = &rest[2..];
    }
    let parts: Vec<&str> = rest
        .split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    let path = parts.join("/");
    let trimmed = raw.strip_suffix('/').unwrap_or(raw);
    let unsafe_path = path != trimmed || raw.chars().any(|c| c.is_control());
    (path, unsafe_path)
}

/// Escapes control characters for display, so a raw name is safe to print and store.
fn escape_name(raw: &str) -> String {
    raw.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

impl<R: Read + Seek> Zip<R> {
    /// Reads the central directory. An unreadable one is an [`Error::Archive`]; the caller keeps
    /// the archive as a file with flag `unreadable`.
    pub fn open(mut reader: R) -> Result<Self, Error> {
        let declared = directory_count(&mut reader);
        reader.seek(std::io::SeekFrom::Start(0))?;
        let mut archive =
            zip::ZipArchive::new(reader).map_err(|e| Error::Archive(e.to_string()))?;
        let mut entries = Vec::with_capacity(archive.len());
        for i in 0..archive.len() {
            let f = archive
                .by_index_raw(i)
                .map_err(|e| Error::Archive(e.to_string()))?;
            let name = f.name().to_string();
            let (path, unsafe_path) = safe_path(&name);
            let mut flags = Vec::new();
            if f.encrypted() || f.extra_data().is_some_and(|x| has_extra(x, AES_EXTRA_ID)) {
                flags.push(Flag::Encrypted);
            }
            if unsafe_path {
                flags.push(Flag::UnsafePath);
            }
            if f.is_symlink() {
                flags.push(Flag::Symlink);
            }
            entries.push(Entry {
                index: i as u64,
                raw_name: escape_name(&name),
                path,
                declared_size: f.size(),
                compressed_size: f.compressed_size(),
                is_dir: f.is_dir(),
                flags,
            });
        }
        let hides = declared != Some(entries.len() as u64);
        Ok(Self {
            archive,
            entries,
            hides,
        })
    }

    /// Whether some entry of the central directory is not among [`Zip::entries`]: its name
    /// repeats an earlier one, so its bytes cannot be extracted (or the directory's own count
    /// could not be read). Such an archive is never complete without its own bytes.
    pub fn hides_entries(&self) -> bool {
        self.hides
    }

    /// The entries, in directory order.
    pub fn entries(&self) -> Vec<Entry> {
        self.entries.clone()
    }

    /// The largest declared size among the entries that would be extracted (not directories,
    /// encrypted members or symlinks): the spool room its walk needs for one member at once.
    pub fn largest_member(&self) -> u64 {
        self.entries
            .iter()
            .filter(|e| {
                !e.is_dir
                    && !e
                        .flags
                        .iter()
                        .any(|f| matches!(f, Flag::Encrypted | Flag::Symlink))
            })
            .map(|e| e.declared_size)
            .max()
            .unwrap_or(0)
    }

    /// Inflates entry `index` into `out`, charging `budget`. Answers the bytes written, or the
    /// flag that stopped it (`member_too_large`, `bomb_suspect`, `crc_mismatch`, `encrypted`,
    /// `symlink`, `too_many_entries`); when a flag stops it, what was written to `out` must be
    /// discarded. Encrypted members and symlinks are never read. Each call counts one entry
    /// against the budget. A bad `index` or a directory is an [`Error::Archive`]; a failing
    /// `out` is an [`Error::Io`]. A member that cannot be inflated is `crc_mismatch`.
    pub fn extract(
        &mut self,
        index: u64,
        budget: &mut Budget,
        out: &mut dyn std::io::Write,
    ) -> Result<Result<u64, Flag>, Error> {
        let entry = usize::try_from(index)
            .ok()
            .and_then(|i| self.entries.get(i))
            .ok_or_else(|| Error::Archive(format!("no entry {index}")))?;
        if entry.is_dir {
            return Err(Error::Archive(format!("entry {index} is a directory")));
        }
        if entry.flags.contains(&Flag::Encrypted) {
            return Ok(Err(Flag::Encrypted));
        }
        if entry.flags.contains(&Flag::Symlink) {
            return Ok(Err(Flag::Symlink));
        }
        let compressed = entry.compressed_size.max(1);
        if let Err(flag) = budget.take_entry() {
            return Ok(Err(flag));
        }
        let limits = budget.limits.clone();
        let mut file = match self.archive.by_index(index as usize) {
            Ok(f) => f,
            Err(zip::result::ZipError::UnsupportedArchive(_)) => return Ok(Err(Flag::Encrypted)),
            Err(_) => return Ok(Err(Flag::CrcMismatch)),
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut member: u64 = 0;
        loop {
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return Ok(Err(Flag::CrcMismatch));
                }
                Err(e) => return Err(Error::Io(e.to_string())),
            };
            member += n as u64;
            budget.used = budget.used.saturating_add(n as u64);
            if member > limits.max_member_bytes {
                return Ok(Err(Flag::MemberTooLarge));
            }
            if budget.used > limits.max_total_bytes {
                return Ok(Err(Flag::BombSuspect));
            }
            if member > limits.ratio_floor && member / compressed > limits.max_ratio {
                return Ok(Err(Flag::BombSuspect));
            }
            out.write_all(&buf[..n])?;
        }
        Ok(Ok(member))
    }
}

/// The number of entries the end of central directory record declares (the zip64 record's,
/// when there is one), as the zip reader takes it; None when it cannot be read.
fn directory_count<R: Read + Seek>(r: &mut R) -> Option<u64> {
    use std::io::SeekFrom;
    let len = r.seek(SeekFrom::End(0)).ok()?;
    let tail_len = len.min(22 + 0xFFFF);
    let start = len - tail_len;
    r.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = vec![0u8; usize::try_from(tail_len).ok()?];
    r.read_exact(&mut tail).ok()?;
    // The last record whose comment ends the file exactly, else the last record.
    let mut found = None;
    for i in (0..=tail.len().checked_sub(22)?).rev() {
        if &tail[i..i + 4] != b"PK\x05\x06" {
            continue;
        }
        let comment = usize::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]));
        if i + 22 + comment == tail.len() {
            found = Some(i);
            break;
        }
        found.get_or_insert(i);
    }
    let i = found?;
    let plain = u64::from(u16::from_le_bytes([tail[i + 8], tail[i + 9]]));
    // A zip64 locator just before the record points at the zip64 record.
    let at = start + i as u64;
    if at >= 20 {
        r.seek(SeekFrom::Start(at - 20)).ok()?;
        let mut loc = [0u8; 20];
        r.read_exact(&mut loc).ok()?;
        if &loc[..4] == b"PK\x06\x07" {
            let mut off = [0u8; 8];
            off.copy_from_slice(&loc[8..16]);
            r.seek(SeekFrom::Start(u64::from_le_bytes(off))).ok()?;
            let mut rec = [0u8; 40];
            r.read_exact(&mut rec).ok()?;
            if &rec[..4] != b"PK\x06\x06" {
                return None;
            }
            let mut n = [0u8; 8];
            n.copy_from_slice(&rec[32..40]);
            return Some(u64::from_le_bytes(n));
        }
    }
    Some(plain)
}

/// A zip that is a document or package format (docs/plans/ingest-archives.md): kept whole as a
/// file and never opened, because its members are the format's own parts, not files anyone
/// stored. Serialised in snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    /// An Open Packaging Conventions package (`[Content_Types].xml` at the root): Office
    /// documents (`.docx`, `.xlsx`, `.pptx` and their macro and template variants), `.vsix`,
    /// `.nupkg`, `.3mf`, `.xps`.
    Office,
    /// A first member named `mimetype` holding a media type: OpenDocument (`.odt`, `.ods`,
    /// `.odp`, `.odg`), `.epub` and their kin.
    OpenDocument,
    /// Pages, Numbers and Keynote.
    Iwork,
    /// A Java archive: `.jar`, `.war`, `.ear`.
    Java,
    /// An Android package: `.apk`, `.aab`.
    Android,
    /// An iOS app: `.ipa`.
    Ios,
    /// A Python wheel: `.whl`.
    Wheel,
    /// A browser extension: `.xpi`, `.crx`.
    Browser,
}

/// Why a zip was kept whole rather than opened, in its manifest line beside flag `not_opened`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotOpenedReason {
    /// A document or package format ([`Container`]): not a problem, nothing was missed.
    DocumentContainer,
}

/// The `not_opened` note of a manifest line: why a zip was kept whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotOpened {
    pub reason: NotOpenedReason,
    pub format: Container,
}

/// What [`classify`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    pub container: Container,
    /// The format's media type, when known (else the sniffed `application/zip` stays).
    pub mime: Option<String>,
    /// A document a person writes (kind `document`), not a software package (kind `archive`).
    pub document: bool,
}

/// The lowercase extension of the last segment of `name`, or empty.
pub fn extension(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match last.rfind('.') {
        Some(i) if i > 0 => last[i + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// The media type of an Office Open XML file with extension `ext`, if it names one.
fn office_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "dotx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
        "docm" => "application/vnd.ms-word.document.macroenabled.12",
        "dotm" => "application/vnd.ms-word.template.macroenabled.12",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xltx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
        "xlsm" => "application/vnd.ms-excel.sheet.macroenabled.12",
        "xltm" => "application/vnd.ms-excel.template.macroenabled.12",
        "xlsb" => "application/vnd.ms-excel.sheet.binary.macroenabled.12",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "potx" => "application/vnd.openxmlformats-officedocument.presentationml.template",
        "ppsx" => "application/vnd.openxmlformats-officedocument.presentationml.slideshow",
        "pptm" => "application/vnd.ms-powerpoint.presentation.macroenabled.12",
        "potm" => "application/vnd.ms-powerpoint.template.macroenabled.12",
        "ppsm" => "application/vnd.ms-powerpoint.slideshow.macroenabled.12",
        "vsdx" => "application/vnd.ms-visio.drawing",
        "3mf" => "model/3mf",
        "xps" => "application/oxps",
        _ => return None,
    })
}

/// The media type held by a first member named `mimetype` (OpenDocument, EPUB), if it holds a
/// plausible one: `type/subtype` in lowercase ASCII, at most 128 bytes.
fn first_mimetype<R: Read + Seek>(archive: &mut zip::ZipArchive<R>) -> Option<String> {
    if archive.name_for_index(0) != Some("mimetype") {
        return None;
    }
    let mut f = archive.by_index(0).ok()?;
    if f.size() > 128 {
        return None;
    }
    let mut body = Vec::new();
    f.by_ref().take(129).read_to_end(&mut body).ok()?;
    let text = std::str::from_utf8(&body).ok()?.trim().to_ascii_lowercase();
    let (kind, sub) = text.split_once('/')?;
    let ok = |s: &str, extra: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || extra.as_bytes().contains(&b))
    };
    (ok(kind, "-") && ok(sub, ".+-")).then_some(text)
}

/// Whether a zip named `name` is a document or package format, and which
/// (docs/plans/ingest-archives.md). Decided by content first: a signature only these formats
/// carry (`[Content_Types].xml` at the root, a first member `mimetype` holding a media type,
/// `Index/Document.iwa`) is enough whatever the name, so a misnamed document is still kept
/// whole. Weaker signatures (`META-INF/MANIFEST.MF`, `AndroidManifest.xml`, `Payload/`, a
/// `.dist-info/WHEEL`, `manifest.json`) count only with the format's extension. A name alone
/// never is: a real zip renamed `.docx` is opened. None when it is an ordinary zip, or its
/// directory cannot be read (the caller then finds it unreadable as before).
pub fn classify<R: Read + Seek>(reader: R, name: &str) -> Option<Classified> {
    let mut archive = zip::ZipArchive::new(reader).ok()?;
    let ext = extension(name);
    let found = |container: Container, mime: Option<&str>, document: bool| {
        Some(Classified {
            container,
            mime: mime.map(str::to_string),
            document,
        })
    };
    let has = |a: &zip::ZipArchive<R>, n: &str| a.index_for_name(n).is_some();
    let any = |a: &zip::ZipArchive<R>, f: &dyn Fn(&str) -> bool| a.file_names().any(f);
    if has(&archive, "[Content_Types].xml") {
        let mime = office_mime(&ext).or_else(|| {
            [
                (
                    "word/document.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                ),
                (
                    "xl/workbook.xml",
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                ),
                (
                    "ppt/presentation.xml",
                    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                ),
            ]
            .into_iter()
            .find(|(part, _)| has(&archive, part))
            .map(|(_, mime)| mime)
        });
        let package = matches!(ext.as_str(), "nupkg" | "snupkg" | "vsix");
        return found(Container::Office, mime, !package);
    }
    if let Some(mime) = first_mimetype(&mut archive) {
        return Some(Classified {
            container: Container::OpenDocument,
            mime: Some(mime),
            document: true,
        });
    }
    let iwork_mime = |ext: &str| match ext {
        "pages" => Some("application/vnd.apple.pages"),
        "numbers" => Some("application/vnd.apple.numbers"),
        "key" => Some("application/vnd.apple.keynote"),
        _ => None,
    };
    if has(&archive, "Index/Document.iwa") {
        return found(Container::Iwork, iwork_mime(&ext), true);
    }
    match ext.as_str() {
        "pages" | "numbers" | "key"
            if ["index.xml", "index.xml.gz", "index.apxl", "index.apxl.gz"]
                .iter()
                .any(|n| has(&archive, n)) =>
        {
            found(Container::Iwork, iwork_mime(&ext), true)
        }
        "jar" | "war" | "ear" if has(&archive, "META-INF/MANIFEST.MF") => {
            found(Container::Java, Some("application/java-archive"), false)
        }
        "apk" if has(&archive, "AndroidManifest.xml") => found(
            Container::Android,
            Some("application/vnd.android.package-archive"),
            false,
        ),
        "aab"
            if has(&archive, "BundleConfig.pb")
                || has(&archive, "base/manifest/AndroidManifest.xml") =>
        {
            found(Container::Android, None, false)
        }
        "ipa" if any(&archive, &|n| n.starts_with("Payload/")) => {
            found(Container::Ios, None, false)
        }
        "whl" if any(&archive, &|n| n.ends_with(".dist-info/WHEEL")) => {
            found(Container::Wheel, None, false)
        }
        "xpi" | "crx" if has(&archive, "manifest.json") || has(&archive, "install.rdf") => {
            let mime = (ext == "xpi").then_some("application/x-xpinstall");
            found(Container::Browser, mime, false)
        }
        _ => None,
    }
}
