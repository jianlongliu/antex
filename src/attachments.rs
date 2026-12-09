//! Pasted images: opencode's inline `data:` URL → Ante's `@path` mention.
//!
//! opencode hands a pasted image over in the prompt body's `files`, as a
//! `data:` URL. Ante's protocol takes text and nothing else. What Ante *does*
//! resolve is an `@path` mention of an image file — its own TUI and its ACP
//! front end both deliver images that way — so the shim writes each pasted
//! image into Ante's paste cache and appends the mention to the text it sends.
//!
//! Ante drops an attachment whose base64 passes its cap instead of shrinking
//! it, which reads to the model as "no image", so anything oversized is
//! re-encoded here first. `MAX_STAGED_BYTES` is the byte budget the encoded
//! image has to fit in; 160 KB of bytes is ~213 KB of base64, under the ~240 KB
//! Ante accepts.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use image::ImageEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use serde_json::{Value, json};

/// Ante's paste cache: the directory its own TUI pastes into, and the one its
/// ACP front end writes to. A mention of a file here is read as an attachment
/// rather than as text, and Ante's own housekeeping owns the directory.
pub fn paste_cache() -> PathBuf {
    std::env::temp_dir().join("ante-paste-cache")
}

/// The encoded image has to fit this. Ante attaches a mentioned image only up
/// to its own cap and otherwise substitutes a "too large" notice.
const MAX_STAGED_BYTES: usize = 160 * 1024;
/// A pasted file beyond this is a mistake, not an attachment.
const MAX_RAW_BYTES: usize = 20 * 1024 * 1024;
/// Long edge to shrink to: enough detail for a vision model, cheap in tokens.
const MAX_EDGE: u32 = 1568;
/// Every path the shim stages starts with this, so a logged message can be told
/// apart from one the user typed.
const STAGE_PREFIX: &str = "antex-";

/// Stage a prompt's attachments. Answers the text to hand Ante — the user's own,
/// plus one `@path` mention per staged file — the attachment list to echo back,
/// which is what the client renders (its optimistic copy carries no file bodies:
/// those are server-loaded in opencode), and a notice naming every attachment
/// the reason each attachment that had to be dropped was dropped for.
///
/// The reasons are handed back rather than folded in here because they have two
/// audiences: the model, which should not answer as if it had seen the image it
/// is told about, and the user, who gets a shell card (`crate::osd_notice`) —
/// a failed response reaches the client as a bare status code
/// (`client/src/promise/generated/client.ts`), so it cannot carry a sentence.
pub fn stage(text: &str, files: &[Value]) -> (String, Vec<Value>, Vec<String>) {
    stage_with_roots(text, files, &[], true)
}

/// Stage attachments while keeping `file://` reads inside `roots`. The plain
/// [`stage`] entry is the unrestricted form used by tests; production callers
/// pass the session directory and the temp/cache roots, with `allow_any` only
/// when the operator opted in.
pub fn stage_with_roots(
    text: &str,
    files: &[Value],
    roots: &[PathBuf],
    allow_any: bool,
) -> (String, Vec<Value>, Vec<String>) {
    let mut sent = text.to_string();
    let mut echo = Vec::new();
    let mut dropped = Vec::new();
    for file in files {
        match stage_one(file, roots, allow_any) {
            Ok(Some((entry, mention))) => {
                if let Some(mention) = mention {
                    sent.push(' ');
                    sent.push_str(&mention);
                }
                echo.push(entry);
            }
            Ok(None) => {}
            Err(err) => {
                crate::log_line(&format!("attachments: 附件被丢弃：{err}"));
                dropped.push(err);
            }
        }
    }
    (sent, echo, dropped)
}

/// Pull `(bytes, mime)` out of whatever shape the client sent.
///
/// 2.0.x sent `{uri: "data:<mime>;base64,<data>", name}` and that is what this
/// used to read. 2.2.5 sends `{data, mime, source, mention}`, where `source` is
/// `{type:"inline"}` for a paste or `{type:"uri", uri}` for a file the client
/// left on disk — so the payload moved out of `uri` and the old reader matched
/// nothing, silently dropping every pasted image (2026-11-02).
fn payload(file: &Value) -> Option<(String, String)> {
    let name = file.get("name").and_then(Value::as_str).unwrap_or("");

    // 2.2.5: `data` holds raw base64 and `mime` names the type beside it.
    if let Some(data) = file.get("data").and_then(Value::as_str).filter(|d| !d.is_empty()) {
        let mime = file
            .get("mime")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or("application/octet-stream");
        // `data` is a payload, not a data: URL; wrap it so `decode_data_url`
        // stays the single decoder for both shapes.
        return Some((format!("{mime};base64,{data}"), mime.to_string()));
    }

    // 2.2.5: a remote/local server gets `source: {type:"uri", uri}` instead.
    let uri = file
        .get("uri")
        .and_then(Value::as_str)
        .or_else(|| {
            file.get("source")
                .and_then(|s| s.get("uri"))
                .and_then(Value::as_str)
        })
        .filter(|uri| !uri.is_empty())?;

    let rest = uri.strip_prefix("data:")?;
    let mime = rest.split([';', ',']).next().unwrap_or("application/octet-stream");
    let _ = name;
    Some((rest.to_string(), mime.to_string()))
}

/// `Ok(None)` is "nothing to do with this one" — a URI we are not meant to
/// fetch, or a file type Ante has no way to read. `Err` is worth a log line.
fn stage_one(
    file: &Value,
    roots: &[PathBuf],
    allow_any: bool,
) -> Result<Option<(Value, Option<String>)>, String> {
    let Some((rest, _uri_mime)) = payload(file) else {
        // Not an inline payload: a `file://` URL the client already mentions in
        // the text, which Ante reads on its own.
        let name = file.get("name").and_then(Value::as_str).unwrap_or("");
        let path = file
            .get("uri")
            .and_then(Value::as_str)
            .or_else(|| {
                file.get("source")
                    .and_then(|s| s.get("uri"))
                    .and_then(Value::as_str)
            })
            .and_then(file_path);
        return match path {
            Some(path) => stage_local(Path::new(&path), name, roots, allow_any),
            None => Ok(None),
        };
    };
    let name = file.get("name").and_then(Value::as_str).unwrap_or("");
    let (mime, bytes) = decode_data_url(&rest, name)?;
    if bytes.len() > MAX_RAW_BYTES {
        return Err(format!("{name} is over {} MB", MAX_RAW_BYTES / 1024 / 1024));
    }
    match kind(&mime) {
        // A pasted image travels as a mention: Ante turns that into an image
        // attachment, which is the only channel its protocol has.
        Kind::Image => {
            let Some(prepared) = prepare(bytes, &mime) else {
                return Err(format!("{name} is not a decodable image"));
            };
            let path = write_staged(&prepared, name)?;
            let entry = entry(&prepared.bytes, &prepared.mime, name, None);
            Ok(Some((entry, Some(mention(&path)))))
        }
        // Text and PDFs: Ante reads a mention of these as file content, so the
        // same mention is all that is needed.
        Kind::Text => {
            let ext = extension(&mime);
            let path = write_raw(&bytes, ext, name, "file")?;
            let entry = entry(&bytes, &mime, name, None);
            Ok(Some((entry, Some(mention(&path)))))
        }
        Kind::Other => Err(format!("{name} has type {mime}, which Ante cannot read")),
    }
}

/// A `file://` attachment: no mention to add, but the client still wants the
/// body echoed back so the transcript can draw it.
fn stage_local(
    path: &Path,
    name: &str,
    roots: &[PathBuf],
    allow_any: bool,
) -> Result<Option<(Value, Option<String>)>, String> {
    if !allow_any && !path_is_under_roots(path, roots) {
        return Err(format!(
            "{} is outside the attachment roots",
            path.display()
        ));
    }
    // Check the size before reading: `std::fs::read` used to pull a 2 GB file
    // into memory just to reject it for being over 20 MB. The post-read check
    // stays for the file growing between the two calls.
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_RAW_BYTES as u64 => {
            return Err(format!(
                "{} is over {} MB",
                path.display(),
                MAX_RAW_BYTES / 1024 / 1024
            ));
        }
        Ok(_) => {}
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) if bytes.len() <= MAX_RAW_BYTES => bytes,
        Ok(_) => {
            return Err(format!(
                "{} is over {} MB",
                path.display(),
                MAX_RAW_BYTES / 1024 / 1024
            ));
        }
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    let label = if name.is_empty() {
        &basename(path)
    } else {
        name
    };
    let mime = mime_for(path);
    let entry = if mime.starts_with("image/") && mime != "image/svg+xml" {
        let Some(prepared) = prepare(bytes, &mime) else {
            return Err(format!("{label} is not a decodable image"));
        };
        entry(&prepared.bytes, &prepared.mime, label, Some(uri_of(path)))
    } else {
        entry(&bytes, &mime, label, Some(uri_of(path)))
    };
    Ok(Some((entry, None)))
}

/// A `file://` path is readable only when it resolves inside one of `roots`
/// and does not pass through a known secret-bearing directory. Canonicalizing
/// both sides makes a symlink inside a root that points outside fail the test.
fn path_is_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    if path
        .components()
        .any(|component| is_sensitive_component(component.as_os_str()))
    {
        return false;
    }
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    roots.iter().any(|root| {
        root.canonicalize()
            .is_ok_and(|root| path.starts_with(root))
    })
}

fn is_sensitive_component(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".ssh"
            | ".aws"
            | ".gnupg"
            | ".config"
            | ".ante"
            | ".kube"
            | ".docker"
            | ".password-store"
            | ".git-credentials"
            | ".netrc"
            | "keychains"
            | "id_rsa"
            | "id_ed25519"
    ) || name == ".env"
        || name.starts_with(".env.")
}

/// The attachment object the client expects: `data`/`mime`/`source` are
/// required, `name` is what its chip renders.
fn entry(bytes: &[u8], mime: &str, name: &str, uri: Option<String>) -> Value {
    let source = match uri {
        Some(uri) => json!({ "type": "uri", "uri": uri }),
        None => json!({ "type": "inline" }),
    };
    let mut value = json!({ "data": encode(bytes), "mime": mime, "source": source });
    if !name.is_empty() {
        value["name"] = json!(name);
    }
    value
}

enum Kind {
    Image,
    Text,
    Other,
}

fn kind(mime: &str) -> Kind {
    if mime.starts_with("image/") && mime != "image/svg+xml" {
        Kind::Image
    } else if mime == "application/pdf"
        || mime.starts_with("text/")
        || matches!(
            mime,
            "image/svg+xml" | "application/json" | "application/xml"
        )
    {
        Kind::Text
    } else {
        Kind::Other
    }
}

struct Prepared {
    bytes: Vec<u8>,
    mime: &'static str,
    ext: &'static str,
}

/// An image, re-encoded if Ante would refuse it as-is. `None` means it could not
/// be decoded at all — a corrupt paste, which there is no point forwarding.
fn prepare(bytes: Vec<u8>, mime: &str) -> Option<Prepared> {
    if bytes.len() <= MAX_STAGED_BYTES
        && let Some((mime, ext)) = still_image(mime)
    {
        return Some(Prepared { bytes, mime, ext });
    }
    let decoded = image::load_from_memory(&bytes).ok()?;
    let prefer_png =
        matches!(mime, "image/png" | "image/gif" | "image/bmp") || decoded.color().has_alpha();
    shrink(decoded, prefer_png)
}

/// Formats Ante takes unchanged, with the extension to write them under.
fn still_image(mime: &str) -> Option<(&'static str, &'static str)> {
    Some(match mime {
        "image/png" => ("image/png", "png"),
        "image/jpeg" => ("image/jpeg", "jpg"),
        "image/gif" => ("image/gif", "gif"),
        "image/webp" => ("image/webp", "webp"),
        _ => return None,
    })
}

/// Down the ladder until the encoded image fits the budget: fewer pixels first,
/// then a lower JPEG quality. PNG is tried first for sources that were PNG —
/// screenshots and text keep their edges that way — and JPEG for photographs.
fn shrink(img: DynamicImage, prefer_png: bool) -> Option<Prepared> {
    let (width, height) = (img.width(), img.height());
    let long_edge = width.max(height);
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    if long_edge <= MAX_EDGE {
        sizes.push((width, height));
    }
    for edge in [MAX_EDGE, 1280, 1024, 800, 640, 512] {
        if edge >= long_edge {
            continue;
        }
        let scale = edge as f32 / long_edge as f32;
        let size = (
            ((width as f32 * scale).round() as u32).max(1),
            ((height as f32 * scale).round() as u32).max(1),
        );
        if !sizes.contains(&size) {
            sizes.push(size);
        }
    }
    let attempts: &[(bool, u8)] = if prefer_png {
        &[(false, 0), (true, 88), (true, 76), (true, 64), (true, 52)]
    } else {
        &[(true, 88), (true, 76), (true, 64), (true, 52), (false, 0)]
    };
    for (target_w, target_h) in sizes {
        let frame = if (target_w, target_h) == (width, height) {
            img.clone()
        } else {
            img.resize(target_w, target_h, FilterType::Lanczos3)
        };
        for &(as_jpeg, quality) in attempts {
            let encoded = if as_jpeg {
                encode_jpeg(&frame, quality)
            } else {
                encode_png(&frame)
            };
            let Some(bytes) = encoded else { continue };
            if bytes.len() <= MAX_STAGED_BYTES {
                return Some(if as_jpeg {
                    Prepared {
                        bytes,
                        mime: "image/jpeg",
                        ext: "jpg",
                    }
                } else {
                    Prepared {
                        bytes,
                        mime: "image/png",
                        ext: "png",
                    }
                });
            }
        }
    }
    None
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    Some(out)
}

fn encode_png(img: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Write a staged file into the paste cache. The stamp leads — it is what makes
/// the name unique, and putting it first keeps the original name (which may
/// itself end in digits) readable on replay.
fn write_staged(prepared: &Prepared, name: &str) -> Result<PathBuf, String> {
    write_raw(&prepared.bytes, prepared.ext, name, "image")
}

fn write_raw(bytes: &[u8], ext: &str, name: &str, fallback: &str) -> Result<PathBuf, String> {
    let stem = sanitize(name, fallback);
    let file = format!("{STAGE_PREFIX}{}-{stem}.{ext}", stamp());
    let path = paste_cache().join(&file);
    write_file(&path, bytes)?;
    // A durable copy next to Ante's home: the cache directory is temporary by
    // design, and a mention whose file is gone degrades back to plain text when
    // the session is reopened — the image then silently disappears from the
    // transcript instead of being lost only from the model's view.
    if let Err(err) = write_file(&archive_dir().join(&file), bytes) {
        crate::log_line(&format!("attachments: 归档副本写入失败：{err}"));
    } else {
        prune_archive();
    }
    Ok(path)
}

/// Where staged attachments are kept so a reopened session can still show them.
/// `~/.ante/attachments`, alongside the transcripts that mention them.
fn archive_dir() -> PathBuf {
    crate::ante_home().join("attachments")
}

/// How long an archived attachment is worth keeping. Old enough for any session
/// a person still reads, bounded so the directory cannot grow forever.
const ARCHIVE_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// Sweep the archive at most once an hour per process. Doing it on every write
/// would walk the directory for each pasted image; doing it once per process
/// (the earlier shape) never runs at all when the app restarts often.
fn prune_archive() {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let Ok(mut last) = LAST.lock() else { return };
    if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(3600)) {
        return;
    }
    *last = Some(std::time::Instant::now());
    drop(last);
    let Ok(entries) = std::fs::read_dir(archive_dir()) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else { continue };
        let Ok(age) = now.duration_since(modified) else { continue };
        if age.as_secs() > ARCHIVE_TTL_SECS {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    }
    std::fs::write(path, bytes).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    Ok(path.to_path_buf())
}

/// Ante reads a mention up to the next unescaped whitespace, so a path with a
/// space in it has to escape them.
fn mention(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut token = String::from("@");
    for ch in text.chars() {
        if ch.is_whitespace() {
            token.push('\\');
        }
        token.push(ch);
    }
    token
}

fn sanitize(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').trim_matches('_');
    let stem = trimmed.split('.').next().unwrap_or("").trim_matches('_');
    if stem.is_empty() {
        fallback.to_string()
    } else {
        stem.chars().take(40).collect()
    }
}

fn stamp() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{nanos}-{}", std::process::id())
}

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// `data:` payload → its mime and bytes. Only the base64 form is produced by the
/// client, but the URL-encoded form costs nothing to accept.
fn decode_data_url(rest: &str, label: &str) -> Result<(String, Vec<u8>), String> {
    let (meta, payload) = rest
        .split_once(',')
        .ok_or_else(|| format!("the data URL for {label} carries no payload"))?;
    let mime = meta.split(';').next().unwrap_or("").to_string();
    if meta
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload.trim())
            .map_err(|err| format!("cannot decode the base64 for {label}: {err}"))?;
        return Ok((mime, bytes));
    }
    Ok((mime, percent_decode(payload).into_bytes()))
}

/// The local path a `file://` URI names, percent-decoded.
fn file_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    (authority.is_empty() || authority == "localhost").then(|| percent_decode(path))
}

fn percent_decode(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                i += 3;
            }
            None => {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn uri_of(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn basename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "application/pdf" => "pdf",
        "application/json" => "json",
        "application/xml" => "xml",
        "image/svg+xml" => "svg",
        _ => "txt",
    }
}

fn mime_for(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "md" => "text/markdown",
        "txt" | "log" | "rs" | "ts" | "tsx" | "js" | "py" | "sh" | "toml" | "yaml" | "yml" => {
            "text/plain"
        }
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Ante appends what it loaded for a mention — the mentioned folder's listing —
/// to the message it echoes back. The transcript shows the message the user
/// wrote, not that expansion.
pub fn strip_expansion(echoed: &str) -> &str {
    match echoed.find("\n\n<folder-structure>") {
        Some(at) => &echoed[..at],
        None => echoed,
    }
}

/// A message as Ante recorded it → what the transcript should show: the staged
/// mentions turn back into attachments (when their file is still in the cache)
/// and drop out of the text; the expansion never had a place in it.
pub fn from_log(recorded: &str) -> (String, Vec<Value>) {
    let text = strip_expansion(recorded);
    let bytes = text.as_bytes();
    let mut shown = String::with_capacity(text.len());
    let mut files = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            shown.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let token = &text[start..i];
        match restore(token) {
            Some(entry) => files.push(entry),
            None => shown.push_str(token),
        }
    }
    (shown.trim_end().to_string(), files)
}

/// One token, if it is a mention the shim staged and the file can still be read.
///
/// The mention names the paste cache, which is temporary. When that file is
/// gone, the archived copy under the same name is used instead — that is what
/// keeps a reopened session's images in the transcript.
fn restore(token: &str) -> Option<Value> {
    let path = PathBuf::from(token.strip_prefix('@')?.replace("\\ ", " "));
    let name = basename(&path);
    if !name.starts_with(STAGE_PREFIX) {
        return None;
    }
    let (bytes, mime) = match std::fs::read(&path) {
        Ok(bytes) => (bytes, mime_for(&path)),
        Err(_) => {
            let archived = archive_dir().join(&name);
            let bytes = std::fs::read(&archived).ok()?;
            (bytes, mime_for(&archived))
        }
    };
    let mut entry = entry(&bytes, &mime, &original_name(&path), None);
    entry["mime"] = json!(mime);
    Some(entry)
}

/// `antex-1759253000123456789-1234-clipboard.png` → `clipboard.png`: the stamp
/// leads the name, so the original — digits and all — is what follows it.
fn original_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let rest = stem.strip_prefix(STAGE_PREFIX).unwrap_or(stem);
    let slug = rest
        .splitn(3, '-')
        .nth(2)
        .filter(|slug| !slug.is_empty())
        .unwrap_or("attachment");
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => format!("{slug}.{ext}"),
        None => slug.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut img = image::RgbImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            // Noise, so the encoding has nothing to hide behind.
            *pixel = image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x * y) % 239) as u8]);
        }
        encode_png(&DynamicImage::ImageRgb8(img)).expect("encode png")
    }

    fn data_url(mime: &str, bytes: &[u8]) -> Value {
        json!({ "uri": format!("data:{mime};base64,{}", encode(bytes)), "name": "clipboard" })
    }

    #[test]
    fn an_image_becomes_a_mention_and_an_entry() {
        let (sent, echo, dropped) = stage("看这张图", &[data_url("image/png", &png(64, 48))]);
        assert!(dropped.is_empty(), "nothing was dropped");
        let token = sent.split_whitespace().last().expect("mention");
        assert!(token.starts_with("@/"), "{token}");
        let path = PathBuf::from(token.trim_start_matches('@'));
        assert!(path.exists(), "{}", path.display());
        let staged = basename(&path);
        assert!(
            staged.starts_with(STAGE_PREFIX) && staged.ends_with("-clipboard.png"),
            "{staged}"
        );
        assert_eq!(echo.len(), 1);
        assert_eq!(echo[0]["mime"], "image/png");
        assert_eq!(echo[0]["name"], "clipboard");
        assert_eq!(echo[0]["source"], json!({ "type": "inline" }));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(echo[0]["data"].as_str().expect("data"))
            .expect("base64");
        assert_eq!(decoded, std::fs::read(&path).expect("read staged"));
        let _ = std::fs::remove_file(&path);
    }

    /// 2.2.5 moved the payload: `uri` became `data` + `mime` + `source`, and
    /// the old reader matched nothing, so every pasted image was dropped
    /// without a word (2026-11-02). Both shapes must stage the same way.
    #[test]
    fn the_newer_attachment_shape_stages_like_the_old_one() {
        let bytes = png(32, 32);
        let legacy = stage("看图", &[data_url("image/png", &bytes)]);

        let newer = json!({
            "data": encode(&bytes),
            "mime": "image/png",
            "source": { "type": "inline" },
            "name": "clipboard",
            "mention": { "start": 0, "end": 2, "text": "看图" },
        });
        let (sent, echo, dropped) = stage("看图", &[newer]);

        assert!(dropped.is_empty(), "the 2.2.5 shape must not be dropped: {dropped:?}");
        assert_eq!(echo.len(), 1, "the attachment has to be echoed back");
        assert_eq!(echo[0]["mime"], "image/png");
        assert_eq!(echo[0]["source"], json!({ "type": "inline" }));
        let token = sent.split_whitespace().last().expect("mention");
        assert!(token.starts_with("@/"), "Ante only takes images by mention: {token}");

        // Same content in, same size out: neither path may mangle the bytes.
        let old = base64::engine::general_purpose::STANDARD
            .decode(legacy.1[0]["data"].as_str().expect("legacy data"))
            .expect("base64");
        let new = base64::engine::general_purpose::STANDARD
            .decode(echo[0]["data"].as_str().expect("new data"))
            .expect("base64");
        assert_eq!(old, new);

        for sent in [legacy.0, sent] {
            if let Some(token) = sent.split_whitespace().last()
                && let Some(path) = token.strip_prefix('@')
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[test]
    fn an_oversized_image_is_shrunk_under_the_budget() {
        let big = png(3000, 2000);
        assert!(big.len() > MAX_STAGED_BYTES);
        let prepared = prepare(big, "image/png").expect("prepared");
        assert!(
            prepared.bytes.len() <= MAX_STAGED_BYTES,
            "{}",
            prepared.bytes.len()
        );
        let decoded = image::load_from_memory(&prepared.bytes).expect("decodes");
        assert!(decoded.width().max(decoded.height()) <= MAX_EDGE);
    }

    #[test]
    fn a_path_with_spaces_is_escaped_in_the_mention() {
        assert_eq!(mention(Path::new("/tmp/a b/c.png")), "@/tmp/a\\ b/c.png");
    }

    #[test]
    fn a_file_uri_is_echoed_but_not_mentioned() {
        let path = paste_cache().join("antex-test-local.png");
        std::fs::create_dir_all(paste_cache()).expect("cache dir");
        std::fs::write(&path, png(32, 32)).expect("write");
        let file = json!({ "uri": uri_of(&path) });
        let (sent, echo, _) = stage("看图", std::slice::from_ref(&file));
        assert_eq!(sent, "看图");
        assert_eq!(echo.len(), 1);
        assert_eq!(echo[0]["source"]["type"], "uri");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_file_uri_outside_the_roots_is_dropped() {
        let root = std::env::temp_dir().join(format!("antex-attach-root-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("antex-attach-outside-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("root");
        std::fs::create_dir_all(&outside).expect("outside");
        let inside = root.join("inside.png");
        let outside_file = outside.join("outside.png");
        std::fs::write(&inside, png(32, 32)).expect("inside");
        std::fs::write(&outside_file, png(32, 32)).expect("outside");
        let files = [
            json!({ "uri": uri_of(&inside) }),
            json!({ "uri": uri_of(&outside_file) }),
        ];
        let (_, echo, dropped) = stage_with_roots("看图", &files, &[root.clone()], false);
        assert_eq!(echo.len(), 1, "the in-root file is still attached");
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].contains("outside the attachment roots"), "{:?}", dropped);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_sensitive_path_is_never_an_attachment() {
        let root = std::env::temp_dir().join(format!("antex-attach-secret-{}", std::process::id()));
        let secret = root.join(".ssh");
        std::fs::create_dir_all(&secret).expect("secret dir");
        let key = secret.join("id_rsa");
        std::fs::write(&key, png(32, 32)).expect("key");
        let file = json!({ "uri": uri_of(&key) });
        let (_, echo, dropped) = stage_with_roots("看图", &[file], &[root.clone()], false);
        assert!(echo.is_empty());
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].contains("outside the attachment roots"), "{:?}", dropped);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dropped_attachment_says_so_in_the_message() {
        // Nothing else carries the reason: the client keeps only the status code
        // of a failed response, so the sentence has to travel in the text.
        let file = json!({ "uri": "data:application/zip;base64,AAAA", "name": "a.zip" });
        let (sent, echo, dropped) = stage("附件", std::slice::from_ref(&file));
        assert_eq!(sent, "附件", "the caller adds the notice, not `stage`");
        assert_eq!(dropped.len(), 1);
        let reason = &dropped[0];
        assert!(reason.contains("a.zip") && reason.contains("Ante cannot read"), "{reason}");
        assert!(!sent.contains('@'), "no mention for something Ante cannot read");
        assert!(echo.is_empty());
    }

    #[test]
    fn a_logged_message_comes_back_as_text_plus_attachment() {
        let mut file = data_url("image/png", &png(64, 48));
        file["name"] = json!("ANTEX-42");
        let (sent, _, _) = stage("看这张图", std::slice::from_ref(&file));
        let token = sent.split_whitespace().last().expect("mention").to_string();
        let recorded = format!("{sent}\n\n<folder-structure>\n- /tmp/\n  - x.png\n\n");
        let (shown, files) = from_log(&recorded);
        assert_eq!(shown, "看这张图");
        assert_eq!(files.len(), 1);
        // The stamp leads the staged name, so a name that ends in digits survives.
        assert_eq!(files[0]["name"], "ANTEX-42.png");
        assert_eq!(files[0]["mime"], "image/png");
        let path = PathBuf::from(token.trim_start_matches('@'));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn an_image_survives_the_cache_being_swept() {
        // `/tmp` is temporary: a reopened session has to fall back to the copy
        // archived under Ante's home, or the transcript silently loses the image.
        // The archive is under `ANTE_HOME`, so this test owns the variable for
        // its duration and keeps the rest of the suite from moving it.
        let home = std::env::temp_dir().join(format!("antex-attachment-archive-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("temp home");
        let _guard = crate::ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &home) };

        let mut file = data_url("image/png", &png(64, 48));
        file["name"] = json!("clipboard");
        let (sent, _, _) = stage("看这张图", std::slice::from_ref(&file));
        let token = sent.split_whitespace().last().expect("mention").to_string();
        let path = PathBuf::from(token.trim_start_matches('@'));
        assert!(path.exists(), "the cache copy is what Ante reads");
        std::fs::remove_file(&path).expect("clear the cache copy");

        let (shown, files) = from_log(&sent);
        assert_eq!(shown, "看这张图");
        assert_eq!(files.len(), 1, "the archived copy still comes back");
        assert!(files[0]["mime"].as_str().unwrap_or("").starts_with("image/"));
        assert!(files[0]["data"].as_str().unwrap_or("").len() > 100);

        let archived = archive_dir().join(basename(&path));
        let _ = std::fs::remove_file(archived);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_mention_the_user_typed_is_left_alone() {
        let (shown, files) = from_log("看看 @src/main.rs 里的这段");
        assert_eq!(shown, "看看 @src/main.rs 里的这段");
        assert!(files.is_empty());
    }

    #[test]
    fn the_expansion_is_stripped_for_matching() {
        let sent = "看图 @/tmp/ante-paste-cache/antex-clipboard-1-2.png";
        let echoed = format!("{sent}\n\n<folder-structure>\n- /tmp/\n\n");
        assert_eq!(strip_expansion(&echoed), sent);
    }
}
