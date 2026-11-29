//! Media extraction (M4.2): every file a message references is copied
//! into the content-addressed `media/` store, linked from the message's
//! `raw_json` — and every reference whose file is absent is recorded as
//! an explicit **missing** entry, so the archive never silently drops a
//! reference it could not preserve.
//!
//! Store layout: `<data_dir>/media/<sha256-hex>.<ext>` — the file name is the
//! SHA-256 of the contents, so identical files (re-imports, the same photo
//! in two chats) are stored once and never duplicated. Writes go through
//! the M4.1 stage → promote → reference lifecycle of
//! [`crate::object_store`] (staging lives under `media/.staging/`, never
//! visible as objects; see that module for the crash-safety contract and
//! the reconciliation tool). `raw_json` keeps
//! the original display name, kind, size, and the store-relative path:
//!
//! ```json
//! { "media": [ { "sha256": "…", "path": "media/<sha256>.<ext>",
//!                "name": "photo_1@01-11-2023.jpg", "kind": "image",
//!                "size": 12345 },
//!              { "name": "photo_2@01-11-2023.jpg", "kind": "image",
//!                "missing": true, "reason": "not-in-export" } ] }
//! ```
//!
//! A missing entry carries no digest and no path — it says exactly what
//! the archive knows: this message referenced a file with this name,
//! and the bytes are not preserved. Re-importing the export with its
//! files backfills the real entry in place of the missing one
//! (see [`crate::storage::Storage::attach_media`]).
//!
//! The chat passes are post-processing steps over collected messages:
//! the parsers stay untouched. Email attachment bytes are decoded by
//! the mail parser ([`crate::mail`]) and staged here through
//! [`MailMedia`] (the IMAP sync path) or the bounded mail pass (mbox).
//! Files that sit in an export tree but belong to no message are
//! stored too when the import picked the whole tree (directory or
//! `.zip` picks — never a bare export file, whose parent directory is
//! not asserted as export content) and registered in the `media_objects`
//! registry so they are referenced, visible, and re-import-safe.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::import_bounds::{safe_child, walk_bounded, ImportBounds, WalkedFile};
use crate::message::NewMessage;
use crate::object_store::{Capacity, ObjectStore};
use crate::{Error, Result};

/// Why a referenced file was not preserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingReason {
    /// The reference resolved to no file inside the export tree (a
    /// text-only export, a bare `result.json`, a path escape).
    NotInExport,
    /// The file exists but its bytes could not be read or staged.
    Unreadable,
    /// The file exists and is readable, but the import's media budget
    /// ran out before it could be staged.
    Budget,
}

impl MissingReason {
    fn as_str(self) -> &'static str {
        match self {
            MissingReason::NotInExport => "not-in-export",
            MissingReason::Unreadable => "unreadable",
            MissingReason::Budget => "budget-exceeded",
        }
    }
}

/// The honest missing reason for a failed store: a budget-bound refusal
/// is not unreadability.
///
/// This is the one rule every store-failure arm applies — the message
/// passes' `Err` arms ([`extract_telegram`], [`extract_messenger`],
/// [`extract_whatsapp`], [`MailMedia::store_message`] record it as a
/// `reason` on a missing `media` entry) and the unlinked pass's `Err`
/// arm ([`extract_unlinked`] counts it into `unlinked_dropped`, since
/// there is no message to carry an entry). The mapping is asserted for
/// all of them by the budget-exhaustion and unreadable-file invariant
/// tests in `tests/media_extract.rs`: a budget refusal is always
/// `budget-exceeded`, anything else is `unreadable`, and the two are
/// never confused.
fn missing_reason(err: &Error) -> MissingReason {
    match err {
        Error::ImportBounds(_) => MissingReason::Budget,
        _ => MissingReason::Unreadable,
    }
}

/// How the extraction pass went, for the import status line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSummary {
    /// Messages that referenced at least one media file.
    pub referenced: u64,
    /// Files newly written into the store.
    pub stored: u64,
    /// Files whose content was already in the store (hash match).
    pub deduped: u64,
    /// Referenced files not present in the export (text-only exports,
    /// bare `result.json`, path escapes). Each is recorded as a missing
    /// `media` entry on its message, not dropped silently.
    pub missing: u64,
    /// Messages whose `raw_json` media links were written or backfilled.
    /// Filled by [`crate::ingest::ingest_collected`].
    pub linked: u64,
    /// Export-tree files no message references, newly stored (M4.2;
    /// directory and `.zip` picks only).
    #[serde(default)]
    pub unlinked: u64,
    /// Unlinked files whose content was already in the store.
    #[serde(default)]
    pub unlinked_deduped: u64,
    /// Unlinked files skipped because the media budget ran out (their
    /// bytes never entered the store; a re-import with fresh budget
    /// stores them).
    #[serde(default)]
    pub unlinked_dropped: u64,
    /// 1 when the unlinked pass's tree walk failed (import bounds or
    /// I/O): the tree was not fully walked, so the unlinked counts
    /// understate the export and a re-import may still find files.
    #[serde(default)]
    pub unlinked_walk_failed: u64,
}

/// The `raw_json` `media` array element (also the IPC shape the frontend
/// renders in the detail view).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MediaEntry {
    pub sha256: String,
    /// Store-relative path, `media/<sha256>.<ext>`.
    pub path: String,
    /// Original file name from the export.
    pub name: String,
    /// `image`, `video`, `audio`, `sticker`, `document`, …
    pub kind: String,
    /// File size in bytes.
    pub size: u64,
}

/// One unlinked object staged for the `media_objects` registry (M4.2):
/// the digest and provenance of a file that sits in the export tree but
/// belongs to no message. Registered by the registry commit that
/// follows the import's final batch — its own transaction, so a crash
/// between the two leaves stored but unregistered objects until a
/// re-import re-registers them — and reconciliation counts it as
/// referenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlinkedObject {
    pub sha256: String,
    pub size: u64,
    /// Original file name from the export tree.
    pub name: String,
    /// Coarse kind, from the file's extension.
    pub kind: String,
}

/// Copy `src` into the content-addressed store at `data_dir/media/`
/// under the M4.1 lifecycle: stage into `media/.staging/` while hashing
/// (bytes charged against `budget`), then atomically promote to
/// `media/<sha256>.<ext>` (`rename(2)`), then — the caller's step — the
/// digest is referenced from the message's `raw_json` when the ingest
/// batch commits. A crash at any point leaves no half-written object
/// visible and no dangling reference (see [`crate::object_store`]).
///
/// The hash is the content's identity: if any file named `<sha256>.*`
/// is already in the store — under this extension or another — it is
/// reused (and the budget refunded), so identical files (re-imports,
/// the same photo in two chats, the same bytes under `photo.jpg` and
/// `photo.jpeg`) are stored once. The stored object is a byte-exact
/// copy of the input (input-original preservation); `path` is relative
/// to `data_dir` (`media/<sha256>.<ext>`), so it stays valid wherever
/// app-data lives. Returns the store entry with the original display
/// name and kind plus whether this call wrote the file (`false` =
/// identical content was already stored).
pub fn store(
    data_dir: &Path,
    src: &Path,
    display_name: &str,
    kind: &str,
    budget: &mut Capacity,
) -> Result<(MediaEntry, bool)> {
    let object_store = ObjectStore::new(data_dir);
    let ext = sanitize_extension(display_name);
    let staged = object_store.stage(src, &ext, budget)?;
    let object = object_store.promote(staged, budget)?;
    Ok((
        MediaEntry {
            sha256: object.sha256,
            path: object.path,
            name: display_name.to_string(),
            kind: kind.to_string(),
            size: object.size,
        },
        object.written,
    ))
}

/// Lowercase extension of a display name, kept when alphanumeric and
/// reasonably short; anything else (no extension, weird suffixes)
/// becomes `bin` (the rule lives in
/// [`object_store::sanitize_ext`](crate::object_store::sanitize_ext)).
fn sanitize_extension(name: &str) -> String {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    crate::object_store::sanitize_ext(ext)
}

/// The kind of a media file, from the export's own hint (WhatsApp
/// placeholder kind, Telegram `media_type`) with the file extension as
/// fallback.
pub fn media_kind(hint: Option<&str>, name: &str) -> String {
    // Generic WhatsApp placeholder kinds say nothing about the actual
    // file; the extension knows better.
    const GENERIC: [&str; 3] = ["file", "media", "document"];
    if let Some(hint) = hint.filter(|h| !h.is_empty() && !GENERIC.contains(h)) {
        let normalized = match hint {
            "photo" => Some("image"),
            "video_file" | "video_message" => Some("video"),
            "voice_message" | "audio_file" => Some("audio"),
            "animation" => Some("gif"),
            _ => None,
        };
        if let Some(kind) = normalized {
            return kind.to_string();
        }
        return hint.to_string();
    }
    let ext = sanitize_extension(name);
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "tiff" => {
            "image".to_string()
        }
        "mp4" | "mov" | "3gp" | "webm" | "mkv" | "avi" => "video".to_string(),
        "opus" | "ogg" | "m4a" | "mp3" | "aac" | "amr" | "wav" | "flac" => "audio".to_string(),
        "webp_sticker" | "tgs" | "webm_sticker" => "sticker".to_string(),
        _ => "document".to_string(),
    }
}

/// Build the `raw_json` value of one missing entry.
fn missing_entry_value(name: &str, kind: &str, reason: MissingReason) -> Value {
    serde_json::json!({
        "name": name,
        "kind": kind,
        "missing": true,
        "reason": reason.as_str(),
    })
}

/// Append `entry` to a message's `raw_json` `media` array (creating the
/// array when absent). Leaves non-object `raw_json` alone.
fn push_media_entry(msg: &mut NewMessage, entry: Value) {
    let Ok(mut raw) = serde_json::from_str::<Value>(&msg.raw_json) else {
        return;
    };
    let Some(obj) = raw.as_object_mut() else {
        return;
    };
    let media = obj
        .entry("media".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(array) = media.as_array_mut() {
        array.push(entry);
        msg.raw_json = raw.to_string();
    }
}

/// Extract media for a Telegram export: the explicit file references a
/// message carries — `photo` and `file`, as path strings (the classic
/// shape) or as objects with a nested `file`/`photo` string (newer
/// exporters), with `file_name` naming the part when the export records
/// one — resolve against the export directory and are copied into the
/// store. A reference whose file is absent is recorded as a missing
/// entry, never dropped.
///
/// `export_root` is the directory containing `result.json`. Paths are
/// resolved and confined to it (`..` and symlink escapes count as
/// missing); the whole original message object stays in `raw_json` with
/// only the `media` array added. `consumed` collects the absolute paths
/// this pass stored, so the unlinked pass can tell export files that
/// belong to a message from files that belong to no message.
pub fn extract_telegram(
    messages: &mut [NewMessage],
    export_root: &Path,
    data_dir: &Path,
    summary: &mut MediaSummary,
    budget: &mut Capacity,
    consumed: &mut HashSet<PathBuf>,
) -> Result<()> {
    for msg in messages.iter_mut() {
        let mut raw: Value =
            serde_json::from_str(&msg.raw_json).unwrap_or_else(|_| Value::Object(Map::new()));
        let Some(obj) = raw.as_object_mut() else {
            continue;
        };
        let refs = telegram_refs(obj);
        if refs.is_empty() {
            continue;
        }
        summary.referenced += 1;
        let mut entries: Vec<Value> = Vec::new();
        for (rel, media_type, display) in refs {
            let name = display.unwrap_or_else(|| file_display_name(&rel));
            let kind = media_kind(media_type.as_deref(), &name);
            match safe_child(export_root, &rel) {
                Some(src) => match store(data_dir, &src, &name, &kind, budget) {
                    Ok((entry, written)) => {
                        if written {
                            summary.stored += 1;
                        } else {
                            summary.deduped += 1;
                        }
                        consumed.insert(src);
                        entries.push(serde_json::to_value(&entry)?);
                    }
                    // Unreadable file: keep importing, record why.
                    Err(e) => {
                        summary.missing += 1;
                        entries.push(missing_entry_value(&name, &kind, missing_reason(&e)));
                    }
                },
                None => {
                    summary.missing += 1;
                    entries.push(missing_entry_value(
                        &name,
                        &kind,
                        MissingReason::NotInExport,
                    ));
                }
            }
        }
        if !entries.is_empty() {
            obj.insert("media".to_string(), Value::Array(entries));
            msg.raw_json = raw.to_string();
        }
    }
    Ok(())
}

/// The `photo`/`file` references of one Telegram message object, in a
/// stable order: `(relative path, media_type hint, explicit display
/// name)`. The hint rides only on the `file` ref — `photo` is always the
/// JPEG thumbnail, so its kind comes from its own extension. Newer
/// exporters write these fields as objects carrying a nested `file`
/// string (plus `file_name`); both shapes resolve to the same explicit
/// reference.
fn telegram_refs(obj: &Map<String, Value>) -> Vec<(String, Option<String>, Option<String>)> {
    let media_type = obj
        .get("media_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let file_name = obj
        .get("file_name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    let mut refs = Vec::new();
    for field in ["photo", "file"] {
        match obj.get(field) {
            Some(Value::String(rel)) if !rel.is_empty() => {
                let hint = (field == "file").then(|| media_type.clone()).flatten();
                let display = (field == "file").then(|| file_name.clone()).flatten();
                refs.push((rel.clone(), hint, display));
            }
            Some(Value::Object(inner)) => {
                // Newer export shape: the field is an object whose
                // `file`/`photo` member is the path.
                for nested in ["file", "photo"] {
                    if let Some(Value::String(rel)) = inner.get(nested) {
                        if !rel.is_empty() {
                            let hint = (field == "file").then(|| media_type.clone()).flatten();
                            let display = (field == "file").then(|| file_name.clone()).flatten();
                            refs.push((rel.clone(), hint, display));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    refs
}

/// Every display name a stored Telegram media entry can carry for this
/// message object: the export's `file_name` (top-level or nested) and
/// the nested path basenames — the single rule both the writer
/// ([`extract_telegram`], via [`telegram_refs`]) and the reader
/// (`attachment_summaries`) must agree on. A stored entry's name is
/// always in this list, so the read side can suppress an unavailable
/// "phantom" row by checking this list against the entry names —
/// by construction, not by keeping a second copy of the rule in sync
/// (the M4.2 F2/R3F1 seam).
pub fn telegram_entry_names(obj: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let push = |names: &mut Vec<String>, name: &str| {
        // Empty names are never display names; duplicates add nothing.
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    };
    // Explicit export names first (a stored entry's preferred display).
    for field in ["file_name", "file_name_unique"] {
        if let Some(Value::String(name)) = obj.get(field) {
            push(&mut names, name);
        }
    }
    // The refs themselves: each display the writer would pick — the
    // explicit `file_name` for `file` refs, else the path's basename.
    for (rel, _hint, display) in telegram_refs(obj) {
        if let Some(name) = display {
            push(&mut names, &name);
        }
        push(&mut names, &file_display_name(&rel));
    }
    // Object-shaped refs may carry their own names — the reader's
    // fallback display for an unlinked reference.
    for field in ["photo", "file"] {
        if let Some(Value::Object(inner)) = obj.get(field) {
            for name_field in ["file_name", "file_name_unique"] {
                if let Some(Value::String(name)) = inner.get(name_field) {
                    push(&mut names, name);
                }
            }
        }
    }
    names
}

/// Extract media for a Messenger (DYI) export: the media reference
/// fields a message object carries — `photos`, `videos`, `audio_files`,
/// `files`, `gifs` (arrays of objects) and the single-object `sticker` —
/// each name a file by its `uri`, a path **relative to the DYI export
/// root** (`messages/inbox/<thread>/photos/x.jpg`). Uris resolve against
/// the root and are copied into the store; a reference whose file is
/// absent is recorded as a missing entry, never dropped.
///
/// `export_root` is the DYI root (the directory holding `messages/` —
/// guaranteed by the import wiring, which derives it from the pick via
/// [`crate::messenger::messenger_export_root`], whatever tree level was
/// picked). Paths are resolved and confined to it (`..` and symlink
/// escapes count as missing); the whole original message object stays in
/// `raw_json` with only the `media` array added. `consumed` collects the
/// absolute paths this pass stored, so the unlinked pass can tell export
/// files that belong to a message from files that belong to no message.
pub fn extract_messenger(
    messages: &mut [NewMessage],
    export_root: &Path,
    data_dir: &Path,
    summary: &mut MediaSummary,
    budget: &mut Capacity,
    consumed: &mut HashSet<PathBuf>,
) -> Result<()> {
    for msg in messages.iter_mut() {
        let mut raw: Value =
            serde_json::from_str(&msg.raw_json).unwrap_or_else(|_| Value::Object(Map::new()));
        let Some(obj) = raw.as_object_mut() else {
            continue;
        };
        let refs = messenger_refs(obj);
        if refs.is_empty() {
            continue;
        }
        summary.referenced += 1;
        let mut entries: Vec<Value> = Vec::new();
        for (rel, media_type, display) in refs {
            let name = display.unwrap_or_else(|| file_display_name(&rel));
            let kind = media_kind(media_type.as_deref(), &name);
            match safe_child(export_root, &rel) {
                Some(src) => match store(data_dir, &src, &name, &kind, budget) {
                    Ok((entry, written)) => {
                        if written {
                            summary.stored += 1;
                        } else {
                            summary.deduped += 1;
                        }
                        consumed.insert(src);
                        entries.push(serde_json::to_value(&entry)?);
                    }
                    // Unreadable file: keep importing, record why.
                    Err(e) => {
                        summary.missing += 1;
                        entries.push(missing_entry_value(&name, &kind, missing_reason(&e)));
                    }
                },
                None => {
                    summary.missing += 1;
                    entries.push(missing_entry_value(
                        &name,
                        &kind,
                        MissingReason::NotInExport,
                    ));
                }
            }
        }
        if !entries.is_empty() {
            obj.insert("media".to_string(), Value::Array(entries));
            msg.raw_json = raw.to_string();
        }
    }
    Ok(())
}

/// The media reference fields of one Messenger (DYI) message object, in
/// a stable order: `(uri, None, None)` — every DYI media field is an
/// array of objects (or a single object for `sticker`) whose `uri` is
/// the path, relative to the DYI export root. DYI exports carry no kind
/// hints and no display names, so both optional slots are `None` and
/// the kind comes from the uri's own extension.
fn messenger_refs(obj: &Map<String, Value>) -> Vec<(String, Option<String>, Option<String>)> {
    let mut refs = Vec::new();
    for field in ["photos", "videos", "audio_files", "files", "gifs"] {
        if let Some(Value::Array(items)) = obj.get(field) {
            for item in items {
                if let Some(uri) = item.get("uri").and_then(Value::as_str) {
                    if !uri.is_empty() {
                        refs.push((uri.to_string(), None, None));
                    }
                }
            }
        }
    }
    if let Some(uri) = obj
        .get("sticker")
        .and_then(Value::as_object)
        .and_then(|s| s.get("uri"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        refs.push((uri.to_string(), None, None));
    }
    refs
}

/// Every display name a stored Messenger (DYI) media entry can carry
/// for this message object: the refs' `uri` basenames — the single rule
/// both the writer ([`extract_messenger`], via [`messenger_refs`]) and
/// the reader (`attachment_summaries`) must agree on, the same M4.2
/// F2/R3F1 seam as [`telegram_entry_names`]. A stored entry's name is
/// always in this list, so the read side can suppress an unavailable
/// "phantom" row by checking this list against the entry names — by
/// construction, not by keeping a second copy of the rule in sync.
pub fn messenger_entry_names(obj: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (rel, _hint, _display) in messenger_refs(obj) {
        let name = file_display_name(&rel);
        // Empty names are never display names; duplicates add nothing.
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// File-name lookup maps for the named-attachment passes (WhatsApp,
/// Signal): one bounded walk (M4.1) under the shared
/// traversal/symlink/capacity fence, keeping every candidate file whose
/// lowercased name — then lowercased stem — is wanted. The walk only
/// runs when the export actually references named files, and is bounded
/// so a bare export file picked from a huge directory cannot scan the
/// world; a tree that crosses a bound is refused instead of quietly
/// missing media. The maps hold the first hit per key, and a `.bak`
/// twin never shadows because a disk file's stem is never compared
/// against a reference's full name (see [`lookup_attachment`]).
fn name_lookup_maps(
    export_root: &Path,
    wanted: &[String],
) -> Result<(HashMap<String, PathBuf>, HashMap<String, PathBuf>)> {
    let mut by_name: HashMap<String, PathBuf> = HashMap::new();
    let mut by_stem: HashMap<String, PathBuf> = HashMap::new();
    if wanted.is_empty() {
        return Ok((by_name, by_stem));
    }
    let mut lower_wanted: Vec<String> = wanted.iter().map(|w| w.to_lowercase()).collect();
    lower_wanted.sort();
    lower_wanted.dedup();
    let mut lower_wanted_stems: Vec<String> =
        wanted.iter().map(|w| stem_of(w).to_lowercase()).collect();
    lower_wanted_stems.sort();
    lower_wanted_stems.dedup();
    for file in walk_bounded(export_root, &ImportBounds::default())? {
        let Some(name) = file
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
        else {
            continue;
        };
        let lower = name.to_lowercase();
        if lower_wanted.binary_search(&lower).is_ok() {
            by_name.entry(lower).or_insert(file.path.clone());
        }
        let lower_stem = stem_of(&name).to_lowercase();
        if lower_wanted_stems.binary_search(&lower_stem).is_ok() {
            by_stem.entry(lower_stem).or_insert(file.path);
        }
    }
    Ok((by_name, by_stem))
}

/// Extract media for a Signal export: the attachment entries a
/// message's top-level `attachments` array carries are named files —
/// Signal Desktop's raw objects hold `fileName`/`contentType` with no
/// path, and the export tree holds the bytes somewhere under it (the
/// exporter tooling decides where) — so each name is matched against a
/// bounded walk of the tree by full name (ASCII-case-insensitively),
/// then by stem (the same two-step rule as WhatsApp's named
/// attachments, so a re-encoded `photo.jpeg` answers for a
/// `photo.jpg`). A reference whose file is absent is recorded as a
/// missing entry, never dropped. An entry without a `fileName` (an
/// unnamed voice note) names nothing a tree file could answer for and
/// is not a resolvable reference.
///
/// `export_root` is the export file's parent directory; a quote's
/// nested `attachments` array belongs to the quoted message and is
/// never read. The whole original message object stays in `raw_json`
/// with only the `media` array added. `consumed` collects the absolute
/// paths this pass stored, so the unlinked pass can tell export files
/// that belong to a message from files that belong to no message.
pub fn extract_signal(
    messages: &mut [NewMessage],
    export_root: &Path,
    data_dir: &Path,
    summary: &mut MediaSummary,
    budget: &mut Capacity,
    consumed: &mut HashSet<PathBuf>,
) -> Result<()> {
    let wanted: Vec<String> = messages
        .iter()
        .filter_map(|m| serde_json::from_str::<Value>(&m.raw_json).ok())
        .filter_map(|raw| raw.as_object().map(signal_entry_names))
        .flatten()
        .collect();
    let (by_name, by_stem) = name_lookup_maps(export_root, &wanted)?;

    for msg in messages.iter_mut() {
        let Ok(mut raw) = serde_json::from_str::<Value>(&msg.raw_json) else {
            continue;
        };
        let refs = raw.as_object().map(signal_refs).unwrap_or_default();
        if refs.is_empty() {
            continue;
        }
        summary.referenced += 1;
        let mut entries: Vec<Value> = Vec::new();
        for (name, content_type) in refs {
            let kind = signal_kind(content_type.as_deref(), &name);
            match lookup_attachment(&by_name, &by_stem, &name).cloned() {
                Some(src) => match store(data_dir, &src, &name, &kind, budget) {
                    Ok((entry, written)) => {
                        if written {
                            summary.stored += 1;
                        } else {
                            summary.deduped += 1;
                        }
                        consumed.insert(src);
                        entries.push(serde_json::to_value(&entry)?);
                    }
                    // Unreadable file: keep importing, record why.
                    Err(e) => {
                        summary.missing += 1;
                        entries.push(missing_entry_value(&name, &kind, missing_reason(&e)));
                    }
                },
                None => {
                    summary.missing += 1;
                    entries.push(missing_entry_value(
                        &name,
                        &kind,
                        MissingReason::NotInExport,
                    ));
                }
            }
        }
        if !entries.is_empty() {
            let Some(obj) = raw.as_object_mut() else {
                continue;
            };
            obj.insert("media".to_string(), Value::Array(entries));
            msg.raw_json = raw.to_string();
        }
    }
    Ok(())
}

/// Extract media for a Google Chat (Takeout) export: the attachment
/// references a transcript message records (its
/// `X-Google-Chat-Attachment` headers, carried into `raw_json` as
/// named `attachments` entries) name files that sit in the export
/// tree's conversation folders — the documented Takeout layout keeps
/// attachment bytes as files next to the transcript — so each name is
/// matched against a bounded walk of the tree by full name
/// (ASCII-case-insensitively), then by stem. A reference whose file
/// is absent is recorded as a missing entry, never dropped — the
/// missing entries the import receipt counts as `files_missing`.
///
/// The reference shape is the one [`crate::google_chat`] writes: the
/// named `attachments` array of Signal's raw objects, with no
/// embedded bytes. The resolution contract is therefore the same one
/// Signal's pass implements, and the shared machinery runs unchanged.
/// `export_root` is the export root the pick resolved to (the picked
/// tree, or the conversation folder a bare transcript file sits in).
pub fn extract_google_chat(
    messages: &mut [NewMessage],
    export_root: &Path,
    data_dir: &Path,
    summary: &mut MediaSummary,
    budget: &mut Capacity,
    consumed: &mut HashSet<PathBuf>,
) -> Result<()> {
    extract_signal(messages, export_root, data_dir, summary, budget, consumed)
}

/// The resolvable attachment entries of one Signal message object, in
/// array order: `(fileName, contentType)` of every top-level
/// `attachments` entry carrying a non-empty `fileName`. Name-less
/// entries (unnamed voice notes) match no file by construction, and a
/// quote's nested `attachments` array belongs to the quoted message —
/// neither is a reference this pass can resolve.
fn signal_refs(obj: &Map<String, Value>) -> Vec<(String, Option<String>)> {
    let Some(Value::Array(entries)) = obj.get("attachments") else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|entry| {
            entry
                .get("fileName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(|name| {
                    (
                        name.to_string(),
                        entry
                            .get("contentType")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    )
                })
        })
        .collect()
}

/// Every display name a stored Signal media entry can carry for this
/// message object: the attachment `fileName`s — the single rule both
/// the writer ([`extract_signal`], via [`signal_refs`]) and the reader
/// (`attachment_summaries`) must agree on, the same M4.2 F2/R3F1 seam
/// as [`telegram_entry_names`] and [`messenger_entry_names`]. A stored
/// entry's name is always in this list, so the read side can suppress
/// an unavailable "phantom" row by checking this list against the entry
/// names — by construction, not by keeping a second copy of the rule in
/// sync.
pub fn signal_entry_names(obj: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (name, _) in signal_refs(obj) {
        // Duplicates add nothing.
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The honest row of the first Signal attachment reference (used by the
/// read side when no stored `media` entry accounts for the array):
/// its display name and coarse kind.
pub fn signal_first_ref(obj: &Map<String, Value>) -> Option<(String, String)> {
    let (name, content_type) = signal_refs(obj).into_iter().next()?;
    Some((name.clone(), signal_kind(content_type.as_deref(), &name)))
}

/// Kind of one Signal attachment: the MIME type's first segment when it
/// is one of the known coarse kinds (`image/…`, `video/…`, `audio/…`),
/// deferring to the file name's extension otherwise (the shared
/// [`media_kind`] fallback).
fn signal_kind(content_type: Option<&str>, name: &str) -> String {
    let coarse = content_type
        .and_then(|ct| ct.split('/').next())
        .filter(|first| matches!(*first, "image" | "video" | "audio"));
    media_kind(coarse, name)
}

/// Extract media for a WhatsApp export: attachment names parsed from
/// `(file attached)` placeholders are matched against files next to the
/// export `.txt` (recursively, since some exports nest media folders).
///
/// The walk only runs when the export actually references named files,
/// and is bounded so a `.txt` picked from a huge directory cannot scan
/// the world: the M4.1 import bounds ([`crate::import_bounds`]) cap
/// files, total bytes, and depth, skip hidden directories and every
/// symlink, and refuse a tree that crosses a bound instead of quietly
/// missing media.
pub fn extract_whatsapp(
    messages: &mut [NewMessage],
    export_root: &Path,
    data_dir: &Path,
    summary: &mut MediaSummary,
    budget: &mut Capacity,
    consumed: &mut HashSet<PathBuf>,
) -> Result<()> {
    let wanted: Vec<String> = messages
        .iter()
        .filter_map(|m| {
            let raw: Value = serde_json::from_str(&m.raw_json).ok()?;
            raw.get("attachment")
                .and_then(|a| a.get("name"))
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .map(str::to_string)
        })
        .collect();
    let (by_name, by_stem) = name_lookup_maps(export_root, &wanted)?;

    for msg in messages.iter_mut() {
        let mut raw: Value = serde_json::from_str(&msg.raw_json)?;
        let Some(obj) = raw.as_object_mut() else {
            continue;
        };
        let Some(attachment) = obj.get("attachment").cloned() else {
            continue;
        };
        let Some(name) = attachment.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        summary.referenced += 1;
        let kind_hint = attachment.get("kind").and_then(Value::as_str);
        let kind = media_kind(kind_hint, name);
        let Some(src) = lookup_attachment(&by_name, &by_stem, name).cloned() else {
            // No file in the export answers for the name: the reference
            // is recorded as missing, not silently dropped (M4.2).
            summary.missing += 1;
            let entry = missing_entry_value(name, &kind, MissingReason::NotInExport);
            let media = obj
                .entry("media".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(array) = media.as_array_mut() {
                array.push(entry);
                msg.raw_json = raw.to_string();
            }
            continue;
        };
        match store(data_dir, &src, name, &kind, budget) {
            Ok((entry, written)) => {
                if written {
                    summary.stored += 1;
                } else {
                    summary.deduped += 1;
                }
                consumed.insert(src);
                obj.insert("media".to_string(), serde_json::to_value(&[entry])?);
                msg.raw_json = raw.to_string();
            }
            Err(e) => {
                summary.missing += 1;
                let entry = missing_entry_value(name, &kind, missing_reason(&e));
                let media = obj
                    .entry("media".to_string())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(array) = media.as_array_mut() {
                    array.push(entry);
                    msg.raw_json = raw.to_string();
                }
            }
        }
    }
    Ok(())
}

/// Find the on-disk file for an export attachment name: by full name
/// first (ASCII-case-insensitively), then by matching stem-of-disk-file
/// against stem-of-reference — the fallback for export flavors that
/// re-encode `IMG-1.jpg` as `IMG-1.jpeg`. A disk file's stem is never
/// compared against a reference's full name, so `plan.pdf.bak` cannot
/// answer for a missing `plan.pdf`.
fn lookup_attachment<'a>(
    by_name: &'a HashMap<String, PathBuf>,
    by_stem: &'a HashMap<String, PathBuf>,
    name: &str,
) -> Option<&'a PathBuf> {
    if let Some(hit) = by_name.get(&name.to_lowercase()) {
        return Some(hit);
    }
    by_stem.get(&stem_of(name).to_lowercase())
}

/// The stem of a file name: everything before the last dot; a name
/// without a dot is its own stem.
fn stem_of(name: &str) -> &str {
    name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name)
}

/// Display name for a Telegram relative path: the final component.
fn file_display_name(rel: &str) -> String {
    rel.rsplit(['/', '\\']).next().unwrap_or(rel).to_string()
}

/// Export-artifact files the unlinked pass never stores: the known
/// sidecar files the exporters themselves write — Telegram's JSON
/// result, its HTML export's index, contact list, and per-chat pages —
/// plus OS metadata junk. Unreferenced user files (whatever their
/// extension) are stored, not skipped.
fn is_export_artifact(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    lowered == "desktop.ini"
        || lowered == "thumbs.db"
        || lowered == "result.json"
        || lowered == "export_results.html"
        || lowered == "lists.html"
        || lowered == "users.html"
        || is_telegram_page(&lowered)
}

/// Telegram's HTML export names its conversation pages `messages.html`,
/// `messages1.html`, `messages2-part1.html`, … — page bodies embed the
/// messages, never user media.
fn is_telegram_page(lowered: &str) -> bool {
    let Some(stem) = lowered
        .strip_suffix(".html")
        .and_then(|s| s.strip_prefix("messages"))
    else {
        return false;
    };
    match stem.split_once('-') {
        None => stem.is_empty() || is_digits(stem),
        Some((num, part)) => is_digits(num) && part.strip_prefix("part").is_some_and(is_digits),
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Store the export tree's **unlinked** files (M4.2): everything under
/// `export_root` that no message referenced (`consumed` — the paths the
/// message passes stored) and that is neither the export file itself nor
/// an exporter artifact. The caller only enables this for imports that
/// picked the whole tree (a directory or a `.zip`): a bare export file's
/// parent directory is not asserted as export content, and copying it
/// into the vault would be a surprise, not an archive.
///
/// Returns the objects to register in the `media_objects` registry so
/// they are referenced (reconciliation-clean) and re-import-safe (the
/// registry upserts on the digest).
pub fn extract_unlinked(
    export_root: &Path,
    export_file: Option<&Path>,
    data_dir: &Path,
    consumed: &HashSet<PathBuf>,
    linked_digests: &HashSet<String>,
    summary: &mut MediaSummary,
    budget: &mut Capacity,
) -> Result<Vec<UnlinkedObject>> {
    let mut records = Vec::new();
    if !export_root.is_dir() {
        return Ok(records);
    }
    match walk_export_tree(export_root) {
        // The walk refused or failed: nothing past this point can be
        // examined, and the import must not fail over export litter —
        // but the summary must not pretend the tree was fully walked.
        WalkedExport::Failed => {
            summary.unlinked_walk_failed += 1;
            return Ok(records);
        }
        WalkedExport::Complete(files) => {
            for file in files {
                if file.path.is_dir() {
                    continue;
                }
                if Some(file.path.as_path()) == export_file {
                    continue;
                }
                if consumed.contains(&file.path) {
                    continue;
                }
                let Some(name) = file
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                else {
                    continue;
                };
                if is_export_artifact(&name) {
                    continue;
                }
                let kind = media_kind(None, &name);
                match store(data_dir, &file.path, &name, &kind, budget) {
                    Ok((entry, written)) => {
                        if linked_digests.contains(&entry.sha256) {
                            // The content is message-linked — already preserved
                            // and reachable from its message (this run's or an
                            // interrupted earlier run's batches). Not unlinked.
                            if written {
                                // First copy in the vault; it stays, but it is a
                                // linked object's bytes, not an unlinked one.
                                summary.stored += 1;
                            }
                            continue;
                        }
                        if written {
                            summary.unlinked += 1;
                        } else {
                            summary.unlinked_deduped += 1;
                        }
                        records.push(UnlinkedObject {
                            sha256: entry.sha256,
                            size: entry.size,
                            name: entry.name,
                            kind: entry.kind,
                        });
                    }
                    // An unreadable stray file is skipped: there is no message
                    // to record a missing entry on, and the import must not
                    // fail over export litter. A budget refusal is counted, not
                    // silent: the summary says the tree was not fully stored
                    // (the same `missing_reason` rule the message passes'
                    // Err arms apply — see its doc).
                    Err(e) => {
                        if matches!(missing_reason(&e), MissingReason::Budget) {
                            summary.unlinked_dropped += 1;
                        }
                        continue;
                    }
                }
            }
        }
    }
    Ok(records)
}

/// The unlinked pass's walk outcome, modeled as a type (the Group-1
/// lesson of the M4.2 review rounds): the export tree was either fully
/// enumerated within the import bounds, or the walk refused/failed and
/// nothing about the tree is known. The tri-state policy ("resilient but
/// honest": an import never fails over export litter, and a failed walk
/// is counted, never silent) is written once here and in
/// [`extract_unlinked`]'s match on it, and is testable in isolation.
enum WalkedExport {
    Complete(Vec<WalkedFile>),
    Failed,
}

/// Walk the export tree within the default import bounds: `Complete`
/// with every file under `root`, or `Failed` when the walk itself
/// refused (bounds) or errored (I/O).
fn walk_export_tree(root: &Path) -> WalkedExport {
    match walk_bounded(root, &ImportBounds::default()) {
        Ok(files) => WalkedExport::Complete(files),
        Err(_) => WalkedExport::Failed,
    }
}

/// The mail media pass handle: stores one parsed mail's attachment
/// bytes ([`crate::message::NewMessage::attachments`]) into the object
/// store and records the `media` entries in the message's `raw_json`.
/// Used by the bounded mail import (mbox) per batch and by the IMAP
/// sync right after parsing a fetched batch — on the calling thread,
/// never inside a storage transaction (the M4.1 lifecycle makes
/// promote-before-reference safe: a crash leaves a harmless orphan).
///
/// One [`Capacity`] budget should span a whole import or sync round;
/// dedup hits refund their charge, so re-fetches never eat into it.
pub struct MailMedia<'a> {
    pub data_dir: &'a Path,
    pub budget: &'a mut Capacity,
    /// Counters accumulated across all messages this pass stores.
    pub stored: u64,
    pub deduped: u64,
    /// References whose bytes could not be staged (budget, disk error):
    /// recorded as missing entries on the message, counted here.
    pub missing: u64,
}

impl<'a> MailMedia<'a> {
    pub fn new(data_dir: &'a Path, budget: &'a mut Capacity) -> Self {
        Self {
            data_dir,
            budget,
            stored: 0,
            deduped: 0,
            missing: 0,
        }
    }

    /// Store one message's attachments, then drop the transient bytes
    /// from the message (the persisted shape is the `raw_json` link).
    pub fn store_message(&mut self, msg: &mut NewMessage) {
        if msg.attachments.is_empty() {
            return;
        }
        let object_store = ObjectStore::new(self.data_dir);
        for attachment in std::mem::take(&mut msg.attachments) {
            let entry = store_bytes(
                &object_store,
                &attachment.bytes,
                &attachment.name,
                &attachment.kind,
                self.budget,
            );
            match entry {
                Ok((entry, written)) => {
                    if written {
                        self.stored += 1;
                    } else {
                        self.deduped += 1;
                    }
                    let _ = serde_json::to_value(&entry).map(|v| push_media_entry(msg, v));
                }
                Err(e) => {
                    self.missing += 1;
                    push_media_entry(
                        msg,
                        missing_entry_value(&attachment.name, &attachment.kind, missing_reason(&e)),
                    );
                }
            }
        }
    }
}

/// Stage in-memory bytes through the M4.1 lifecycle (used by the mail
/// attachment passes): stream into staging while hashing, promote
/// atomically, reuse existing identical content.
fn store_bytes(
    object_store: &ObjectStore,
    bytes: &[u8],
    display_name: &str,
    kind: &str,
    budget: &mut Capacity,
) -> Result<(MediaEntry, bool)> {
    let ext = crate::object_store::sanitize_ext(
        display_name.rsplit_once('.').map(|(_, e)| e).unwrap_or(""),
    );
    let mut reader = std::io::Cursor::new(bytes);
    let staged = object_store.stage_reader(&mut reader, &ext, budget)?;
    let object = object_store.promote(staged, budget)?;
    Ok((
        MediaEntry {
            sha256: object.sha256,
            path: object.path,
            name: display_name.to_string(),
            kind: kind.to_string(),
            size: object.size,
        },
        object.written,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mcv-media-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_is_content_addressed_and_idempotent() {
        let dir = tmpdir("store");
        let src = dir.join("photo.jpg");
        fs::write(&src, b"jpeg-bytes-here").unwrap();
        let data_root = dir.join("root");
        let (first, written) = store(
            &data_root,
            &src,
            "photo.jpg",
            "image",
            &mut Capacity::default(),
        )
        .unwrap();
        assert!(written, "first store writes the file");
        assert_eq!(first.name, "photo.jpg");
        assert_eq!(first.kind, "image");
        assert_eq!(first.size, 15);
        assert_eq!(first.sha256.len(), 64);
        assert_eq!(first.path.matches('.').count(), 1);
        assert!(first.path.starts_with("media/"));
        assert!(first.path.ends_with(".jpg"));
        // The file landed at the hashed path.
        assert!(data_root.join(&first.path).is_file());

        // Same content under a different name: same hash → deduped.
        let other = dir.join("renamed.jpg");
        fs::write(&other, b"jpeg-bytes-here").unwrap();
        let (second, written) = store(
            &data_root,
            &other,
            "renamed.jpg",
            "image",
            &mut Capacity::default(),
        )
        .unwrap();
        assert!(!written, "identical content is not rewritten");
        assert_eq!(second.sha256, first.sha256);
        assert_eq!(second.path, first.path);
        assert_eq!(second.name, "renamed.jpg");

        // Different content → different hash and a second file.
        fs::write(&other, b"other-bytes").unwrap();
        let (third, written) = store(
            &data_root,
            &other,
            "renamed.jpg",
            "image",
            &mut Capacity::default(),
        )
        .unwrap();
        assert!(written);
        assert_ne!(third.sha256, first.sha256);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_content_under_different_extension_is_deduped() {
        let dir = tmpdir("dedup-ext");
        let as_jpg = dir.join("photo.jpg");
        let as_jpeg = dir.join("photo.jpeg");
        fs::write(&as_jpg, b"same-jpeg-bytes").unwrap();
        fs::write(&as_jpeg, b"same-jpeg-bytes").unwrap();
        let data_root = dir.join("root");
        let (first, written) = store(
            &data_root,
            &as_jpg,
            "photo.jpg",
            "image",
            &mut Capacity::default(),
        )
        .unwrap();
        assert!(written);
        let (second, written) = store(
            &data_root,
            &as_jpeg,
            "photo.jpeg",
            "image",
            &mut Capacity::default(),
        )
        .unwrap();
        assert!(!written, "same content under another extension is deduped");
        assert_eq!(second.sha256, first.sha256);
        assert_eq!(second.path, first.path, "one store file serves both names");
        assert_eq!(second.name, "photo.jpeg");
        let store_files = fs::read_dir(data_root.join("media"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_type().unwrap().is_file()
                    && !e.file_name().to_string_lossy().starts_with(".tmp-")
            })
            .count();
        assert_eq!(store_files, 1, "exactly one physical file in the store");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extensions_are_sanitized() {
        assert_eq!(sanitize_extension("IMG-1.JPG"), "jpg");
        assert_eq!(sanitize_extension("noext"), "bin");
        assert_eq!(sanitize_extension("a.very/long"), "bin");
        assert_eq!(sanitize_extension("a.tar.gz"), "gz");
    }

    #[test]
    fn kinds_come_from_hint_then_extension() {
        assert_eq!(media_kind(Some("photo"), "x"), "image");
        assert_eq!(media_kind(Some("video_file"), "x"), "video");
        assert_eq!(media_kind(Some("voice_message"), "x"), "audio");
        assert_eq!(media_kind(Some("custom"), "x"), "custom");
        assert_eq!(media_kind(None, "pic.png"), "image");
        assert_eq!(media_kind(None, "clip.MP4"), "video");
        assert_eq!(media_kind(None, "note.opus"), "audio");
        assert_eq!(media_kind(None, "plan.pdf"), "document");
        assert_eq!(media_kind(None, "mystery.xyz"), "document");
        // An empty hint falls through to the extension.
        assert_eq!(media_kind(Some(""), "x.jpg"), "image");
        // Generic WhatsApp placeholder kinds defer to the extension.
        assert_eq!(media_kind(Some("file"), "IMG-1.jpg"), "image");
        assert_eq!(media_kind(Some("media"), "clip.mp4"), "video");
        assert_eq!(media_kind(Some("document"), "plan.pdf"), "document");
    }

    #[test]
    fn messenger_refs_read_arrays_and_the_sticker_object() {
        // The DYI shape: array-of-object fields in a stable order, the
        // single-object sticker last; empty uris and non-ref shapes are
        // not references.
        let obj = serde_json::json!({
            "photos": [{"uri": "messages/inbox/a_1/photos/x.jpg"}, {"uri": ""}],
            "videos": [{"uri": "messages/inbox/a_1/videos/v.mp4"}, {"creation_timestamp": 1}],
            "audio_files": [],
            "files": [{"uri": "messages/inbox/a_1/files/d.pdf"}],
            "gifs": "not an array",
            "sticker": {"uri": "messages/inbox/a_1/stickers/s.webp"}
        });
        let refs = messenger_refs(obj.as_object().unwrap());
        let uris: Vec<&str> = refs.iter().map(|(r, _, _)| r.as_str()).collect();
        assert_eq!(
            uris,
            [
                "messages/inbox/a_1/photos/x.jpg",
                "messages/inbox/a_1/videos/v.mp4",
                "messages/inbox/a_1/files/d.pdf",
                "messages/inbox/a_1/stickers/s.webp"
            ]
        );
        // DYI exports carry no kind hints and no display names.
        assert!(refs
            .iter()
            .all(|(_, hint, display)| hint.is_none() && display.is_none()));
    }

    #[test]
    fn messenger_entry_names_are_the_uri_basenames() {
        // The M4.2 F2/R3F1 seam: every name the writer can put on a
        // stored entry (the uri basenames), deduplicated — nothing else.
        let obj = serde_json::json!({
            "photos": [
                {"uri": "messages/inbox/a_1/photos/x.jpg"},
                {"uri": "messages/inbox/a_1/photos/nested/x.jpg"}
            ],
            "sticker": {"uri": "messages/inbox/a_1/stickers/s.webp"}
        });
        assert_eq!(
            messenger_entry_names(obj.as_object().unwrap()),
            ["x.jpg".to_string(), "s.webp".to_string()]
        );
        assert!(messenger_entry_names(&Map::new()).is_empty());
    }

    #[test]
    fn signal_refs_read_named_top_level_attachments_only() {
        // Signal Desktop's shape: a top-level `attachments` array of
        // camelCase entries. Name-less entries (voice notes) are not
        // resolvable, duplicates of the same name are separate
        // references, and a quote's nested `attachments` array belongs
        // to the quoted message — never read.
        let obj = serde_json::json!({
            "attachments": [
                {"fileName": "signal-2023-11-01-110050.jpg", "contentType": "image/jpeg"},
                {"contentType": "audio/ogg"},
                {"fileName": ""},
                {"fileName": "signal-2023-11-01-110050.jpg"},
                "not an object"
            ],
            "quote": {"attachments": [{"fileName": "quoted.jpg"}]}
        });
        let refs = signal_refs(obj.as_object().unwrap());
        assert_eq!(
            refs,
            [
                (
                    "signal-2023-11-01-110050.jpg".to_string(),
                    Some("image/jpeg".to_string())
                ),
                ("signal-2023-11-01-110050.jpg".to_string(), None)
            ]
        );
        assert_eq!(
            signal_entry_names(obj.as_object().unwrap()),
            ["signal-2023-11-01-110050.jpg".to_string()]
        );
        assert_eq!(
            signal_first_ref(obj.as_object().unwrap()),
            Some((
                "signal-2023-11-01-110050.jpg".to_string(),
                "image".to_string()
            ))
        );
        assert!(signal_refs(&Map::new()).is_empty());
    }

    #[test]
    fn signal_kinds_come_from_content_type_then_extension() {
        assert_eq!(signal_kind(Some("image/jpeg"), "photo.jpg"), "image");
        assert_eq!(signal_kind(Some("video/mp4"), "clip.mov"), "video");
        assert_eq!(signal_kind(Some("audio/ogg"), "note"), "audio");
        // Unknown MIME families defer to the file name's extension.
        assert_eq!(signal_kind(Some("application/pdf"), "plan.pdf"), "document");
        assert_eq!(signal_kind(None, "plan.pdf"), "document");
        assert_eq!(signal_kind(Some("text/plain"), "notes.txt"), "document");
    }
}
