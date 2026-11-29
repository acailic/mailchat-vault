//! Google Chat (Takeout) export source: parses the mbox-shaped
//! conversation transcripts of a Google Takeout Google Chat export.
//!
//! The transcript format is the one the 2026-11-19 decision on
//! [#229](https://github.com/acailic/mailchat-vault/issues/229) fixed
//! for this provider: a standard `.mbox` file per conversation
//! (synthetic fixtures now, real sanitized exports as optional
//! hardening later — see
//! [the intake record](../../docs/evidence/a11-fixture-intake-2026-11-17.md)).
//! The tree mirrors the documented Takeout Google Chat layout: a
//! `Google Chat/` folder holding `Groups/`, one conversation folder
//! per chat (`DM_<id>` direct messages, `Space_<id>` spaces), the
//! conversation's transcript as `messages.mbox`, and attachment bytes
//! as files in that same conversation folder.
//!
//! Every transcript message is one RFC 5322 mail parsed by the shared
//! mbox engine ([`crate::mbox::stream_mbox_with`] — this module adds
//! no mbox parsing of its own), mapped into the chat schema:
//! - `source` is `"google_chat"`; `external_id` is
//!   `<conversation>/<message id>` — the conversation address
//!   namespaces message ids the same way Signal's `conversationId`
//!   does, so ids stay unique across chats and a re-export after a
//!   file or folder rename dedups instead of duplicating. A message
//!   without a `Message-ID` keeps the mbox engine's content-hash
//!   fallback id; an occurrence counter keeps byte-identical repeats
//!   distinct while re-imports stay idempotent (the Signal formula).
//! - The conversation identity is the message's `To:` address
//!   `<conversation>@chat.google.com` (the local part mirrors the
//!   Takeout conversation folder name); its display name, when the
//!   header carries one, is the conversation's display label
//!   (`chat_id`). Messages whose `To:` carries no such address fall
//!   back to the transcript's first conversation, then the file name
//!   stem.
//! - Attachment references ride one `X-Google-Chat-Attachment` header
//!   per referenced file (the exporter writes attachment *bytes* as
//!   separate files in the conversation folder, so the message
//!   carries a name, never the bytes). They are recorded in
//!   `raw_json` as named `attachments` entries — the reference shape
//!   the media pass ([`crate::media::extract_google_chat`]) resolves
//!   by name against a bounded walk of the export tree, with
//!   referenced-but-absent files reported as missing entries.
//!
//! Detection follows content, never the `.mbox` extension: the byte
//! and reader probes require an mbox lead (`From ` separator line)
//! whose first message is addressed to a `<conversation>@chat.google.com`
//! address, and the directory probe walks for conversation folders
//! holding such transcripts. A generic `.mbox` picked directly keeps
//! routing to the mail import (the preview's mbox sniff), so this
//! adapter is reached through the chat path's picked-directory
//! resolution or a chat-path file pick.

use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use mailparse::{parse_mail, MailHeaderMap as _};
use serde_json::Value;

use crate::bounded::{ConsumerState, EntryOutcome, Flow, StreamItem, StreamSource};
use crate::ingest::{Collected, Source};
use crate::message::NewMessage;
use crate::util::fnv1a_fields;
use crate::{Error, Result};

/// Source name and dedup namespace for Google Chat imports.
pub const GOOGLE_CHAT_SOURCE: &str = "google_chat";

/// The conversation-address domain of a transcript's `To:` header:
/// every Google Chat transcript message is addressed to
/// `<conversation>@chat.google.com`, the address shape no mail
/// archive carries (a mail *to* that address posts into a space, it
/// is not an mbox transcript of one).
const CHAT_DOMAIN: &str = "chat.google.com";

/// The full address suffix ([`CHAT_DOMAIN`] with its `@`), so the
/// per-message match costs no allocation.
const CHAT_ADDRESS_SUFFIX: &str = "@chat.google.com";

/// One attachment reference per line: the name of a file the
/// conversation folder holds (or should hold) — the bytes are never
/// embedded in the transcript.
const ATTACHMENT_HEADER: &str = "X-Google-Chat-Attachment";

/// Bytes of one message's head the probes and the per-message header
/// pass read: enough to cover any sane header block, small enough
/// that probing a huge file stays bounded.
const HEADER_CAP_BYTES: usize = 64 * 1024;

/// Reads one Google Chat Takeout export — the picked `Google Chat/`
/// folder (or `Groups/`, or a single conversation folder), or one
/// transcript file picked directly — and yields its messages.
#[derive(Debug, Clone)]
pub struct GoogleChatSource {
    path: PathBuf,
}

impl GoogleChatSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl Source for GoogleChatSource {
    fn name(&self) -> &str {
        GOOGLE_CHAT_SOURCE
    }

    fn collect(&self) -> Result<Collected> {
        // The whole-archive convenience view of the same streaming
        // walk the bounded driver runs (one code path, so `collect`
        // and `stream` cannot drift apart — including on broken
        // transcripts).
        let mut messages = Vec::new();
        let mut failed = 0u64;
        let mut failure = None;
        {
            let mut state = ConsumerState {
                skip: 0,
                emit: &mut |item: StreamItem| {
                    match item {
                        StreamItem::Message(msg) => messages.push(msg),
                        StreamItem::Failed { .. } => failed += 1,
                    }
                    Ok(Flow::Continue)
                },
                stopped: false,
                failure: &mut failure,
            };
            stream_pick(&self.path, &mut state)?;
        }
        if let Some(e) = failure {
            return Err(e);
        }
        Ok(Collected { messages, failed })
    }
}

/// The bounded streaming path: every transcript is read by the shared
/// mbox engine, one message alive at a time; a directory pick runs the
/// conversation walk (conversations in path order, one conversation's
/// transcripts in name order) with a per-conversation occurrence
/// counter shared across its files. Peak memory is one message plus
/// the occurrence counter, whatever the tree's size. A transcript
/// file that cannot be read yields one `Failed` item naming the file
/// and the walk continues (the `.eml` folder's skip-and-record rule).
impl StreamSource for GoogleChatSource {
    fn name(&self) -> &str {
        GOOGLE_CHAT_SOURCE
    }

    fn stream(&self, skip: u64, emit: &mut dyn FnMut(StreamItem) -> Result<Flow>) -> Result<()> {
        let mut failure = None;
        let result = {
            let mut state = ConsumerState {
                skip,
                emit,
                stopped: false,
                failure: &mut failure,
            };
            stream_pick(&self.path, &mut state)
        };
        if let Some(e) = failure {
            return Err(e);
        }
        result
    }
}

/// Stream the picked path: one file is one transcript (its name stem
/// the fallback identity, like the mbox source's grouping); a
/// directory is the export tree, streamed conversation by
/// conversation.
fn stream_pick(path: &Path, state: &mut ConsumerState<'_>) -> Result<()> {
    if path.is_file() {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file = path.to_path_buf();
        return stream_transcripts(std::slice::from_ref(&file), &stem, state);
    }
    stream_tree(path, state)
}

/// The export root a Google Chat pick resolves media against: the pick
/// itself when it is a directory (attachment files live under it), the
/// transcript file's parent when it is a file (the conversation folder
/// the referenced files sit in).
pub fn google_chat_export_root(pick: &Path) -> PathBuf {
    if pick.is_dir() {
        return pick.to_path_buf();
    }
    pick.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// True when the bytes are a Google Chat transcript: an mbox (a
/// leading `From ` separator line) whose first message is addressed to
/// a `<conversation>@chat.google.com` address. A bare RFC 5322
/// message addressed to a chat space is a real mail, not a transcript,
/// so the mbox lead is required; a generic mail mbox never matches.
pub fn is_google_chat_export(bytes: &[u8]) -> bool {
    first_message_markers(bytes).conversation.is_some()
}

/// [`is_google_chat_export`] streamed from a reader: a bounded head
/// (the first message's headers) is read, then checked by the same
/// rule. Stops reading as soon as the mbox lead fails, so probing a
/// big non-mbox file costs one buffer, not a walk.
pub fn is_google_chat_export_reader<R: Read>(reader: R) -> bool {
    let head = match read_head(reader) {
        Some(head) => head,
        None => return false,
    };
    is_google_chat_export(&head)
}

/// Read up to [`HEADER_CAP_BYTES`] of a reader, stopping early when the
/// content cannot be an mbox (the lead check fails after the first
/// chunk). `None` on a read error.
fn read_head<R: Read>(mut reader: R) -> Option<Vec<u8>> {
    let mut head: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                head.extend_from_slice(&chunk[..n]);
                if !head.starts_with(b"From ") {
                    break;
                }
                if head.len() >= HEADER_CAP_BYTES {
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    Some(head)
}

/// True when the tree holds at least one Google Chat conversation
/// folder: a directory directly holding a transcript file (found by
/// content probing the tree's files — never by file extension), the
/// same depth-capped walk [`GoogleChatSource`] streams.
pub fn is_google_chat_export_dir(root: &Path) -> bool {
    let mut dirs = Vec::new();
    conversation_dirs(root, 6, &mut dirs).is_ok() && !dirs.is_empty()
}

/// Conversation folders under a Google Chat pick: every directory that
/// directly holds a transcript file, found by a depth-capped walk —
/// the pick may be the `Google Chat/` root, `Groups/`, or a single
/// conversation folder. A directory with its own transcript never
/// descends (conversation folders hold only their own files). Hidden
/// and macOS-junk entries never count (the shared fence rule).
fn conversation_dirs(root: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut has_own = false;
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| read_failed(root, e))? {
        let path = entry?.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') || name == "__MACOSX" || name.starts_with("._") {
            continue;
        }
        if path.is_dir() {
            subdirs.push(path);
        } else if is_transcript_file(&path) {
            has_own = true;
        }
    }
    if has_own {
        out.push(root.to_path_buf());
        return Ok(());
    }
    if depth == 0 {
        return Ok(());
    }
    subdirs.sort();
    for dir in subdirs {
        conversation_dirs(&dir, depth - 1, out)?;
    }
    Ok(())
}

/// The conversation folders of a directory pick, in path order;
/// refuses a pick with none (the Messenger spelling: InvalidInput,
/// naming the path).
fn conversation_pick(root: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    conversation_dirs(root, 6, &mut dirs)?;
    if dirs.is_empty() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("no Google Chat transcripts found under {}", root.display()),
        )));
    }
    Ok(dirs)
}

/// A regular file whose content probes as a Google Chat transcript.
fn is_transcript_file(path: &Path) -> bool {
    path.is_file()
        && fs::File::open(path)
            .map(is_google_chat_export_reader)
            .unwrap_or(false)
}

/// The transcript files of one conversation folder, in name order.
fn transcript_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| read_failed(dir, e))? {
        let path = entry?.path();
        if is_transcript_file(&path) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// An unreadable directory aborts the walk; the error names the path
/// so the bad pick can be found (the Messenger `read_failed`
/// spelling).
fn read_failed(path: &Path, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// Stream a directory pick: every conversation in path order, each
/// conversation's transcripts in name order, one shared occurrence
/// map per conversation (the single code path both `collect` and the
/// bounded driver run). A consumer stop or failure ends the whole
/// pick — the occurrence count must not resume mid-conversation on a
/// later transcript.
fn stream_tree(root: &Path, state: &mut ConsumerState<'_>) -> Result<()> {
    let conversations = conversation_pick(root)?;
    for conversation in &conversations {
        let files = transcript_files(conversation)?;
        let stem = conversation
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        stream_transcripts(&files, &stem, state)?;
        if state.stopped || state.failure.is_some() {
            break;
        }
    }
    Ok(())
}

/// Stream one conversation (a single picked file, or one conversation
/// folder's transcripts in name order) with the `.eml` folder's
/// skip-and-record rule: a transcript that cannot be read or parsed
/// through is one `Failed` item whose `external_ref` is the file path
/// and whose reason carries the underlying error; the walk continues
/// with the next file. Messages already emitted from a transcript that
/// fails mid-file stay emitted, before that file's failure item — the
/// same bytes always yield the same item sequence, so skip-based
/// resume replays identically.
///
/// Pass 1 reads only the first conversation marker (the first
/// message's `To:` chat address, bounded by [`HEADER_CAP_BYTES`]) so
/// marker-less messages of the same transcript still group under one
/// identity; pass 2 converts message by message through the shared
/// mbox engine.
fn stream_transcripts(
    files: &[PathBuf],
    folder_stem: &str,
    state: &mut ConsumerState<'_>,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    // Pass 1 (transcripts in name order until one yields a marker):
    // the fallback identity of the whole conversation.
    let mut ids: Option<ConversationIds> = None;
    for file in files {
        if let Some(markers) = read_file_markers(file) {
            ids = Some(ConversationIds::from_markers(
                markers.conversation,
                folder_stem,
            ));
            break;
        }
    }
    let ids = ids.unwrap_or_else(|| ConversationIds::from_markers(None, folder_stem));
    let mut occurrence: HashMap<u64, u32> = HashMap::new();
    for file in files {
        // Pass 2: the shared mbox engine streams the file's messages
        // (skip stays 0 here — the shared consumer state below does
        // all the skipping), each converted and offered as it parses.
        let opened = match fs::File::open(file) {
            Ok(opened) => opened,
            Err(e) => {
                if !state.offer(EntryOutcome::Failed {
                    external_ref: file.display().to_string(),
                    reason: format!("unreadable transcript: {e}"),
                }) {
                    if let Some(e) = state.failure.take() {
                        return Err(e);
                    }
                    return Ok(());
                }
                continue;
            }
        };
        let result = {
            let result = stream_transcript_file(opened, &ids, &mut occurrence, state);
            if let Some(e) = state.failure.take() {
                return Err(e);
            }
            result
        };
        if let Err(e) = result {
            // The transcript's own failure item, offered through the
            // shared state so a resumed run's skip counter replays
            // the same sequence.
            if !state.offer(EntryOutcome::Failed {
                external_ref: file.display().to_string(),
                reason: format!("unreadable or unparseable transcript: {e}"),
            }) {
                if let Some(e) = state.failure.take() {
                    return Err(e);
                }
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Run the shared mbox engine over one open transcript file, mapping
/// every parsed message into the chat schema. The engine carries each
/// message's raw RFC 5322 bytes (its original-retention seam) so the
/// per-message header pass can read the conversation and attachment
/// headers the mail parser does not surface.
fn stream_transcript_file(
    opened: fs::File,
    ids: &ConversationIds,
    occurrence: &mut HashMap<u64, u32>,
    state: &mut ConsumerState<'_>,
) -> Result<()> {
    let ids = ids.clone();
    let mut occurrence = occurrence;
    crate::mbox::stream_mbox_with(BufReader::new(opened), &ids.stem, 0, true, &mut |item| {
        let outcome = match item {
            StreamItem::Message(mut msg) => google_chat_entry(&mut msg, &ids, &mut occurrence),
            StreamItem::Failed {
                external_ref,
                reason,
            } => EntryOutcome::Failed {
                external_ref,
                reason,
            },
        };
        if state.offer(outcome) {
            Ok(Flow::Continue)
        } else {
            Ok(Flow::Stop)
        }
    })
}

/// The identity fields messages of one transcript share when their own
/// `To:` headers carry no conversation address.
#[derive(Debug, Clone)]
struct ConversationIds {
    /// The conversation id (fallback), from the transcript's first
    /// message when it carries one, else the file/folder name stem.
    conversation: String,
    /// The conversation's display label when the first message's `To:`
    /// carried one.
    display: Option<String>,
    /// The transcript's name stem (the last-resort grouping).
    stem: String,
}

impl ConversationIds {
    fn from_markers(markers: Option<(String, Option<String>)>, stem: &str) -> Self {
        match markers {
            Some((conversation, display)) => Self {
                conversation,
                display,
                stem: stem.to_string(),
            },
            None => Self {
                conversation: stem.to_string(),
                display: None,
                stem: stem.to_string(),
            },
        }
    }
}

/// Convert one parsed transcript message through the shared mapping
/// (used by the streaming pass; `collect` runs the same walk). The
/// mbox engine's parsed fields (author, date, body) are kept as
/// parsed; the raw bytes it carried are re-read for the chat headers
/// the mail parser drops: the `To:` conversation address and the
/// attachment references.
fn google_chat_entry(
    mail: &mut NewMessage,
    ids: &ConversationIds,
    occurrence: &mut HashMap<u64, u32>,
) -> EntryOutcome {
    let markers = mail
        .original_bytes
        .as_deref()
        .map(|raw| message_markers(raw))
        .unwrap_or_default();
    let (conversation, display) = markers
        .conversation
        .clone()
        .unwrap_or_else(|| (ids.conversation.clone(), ids.display.clone()));
    // The conversation's display label: the message's own `To:` name,
    // else the transcript's first, else the conversation id itself.
    let chat_id = display
        .or_else(|| ids.display.clone())
        .unwrap_or_else(|| conversation.clone());

    // Identity: the conversation namespaces the mbox engine's message
    // id (the `Message-ID` when present, else its content-hash
    // fallback); the occurrence counter keeps byte-identical
    // id-less repeats distinct while re-imports stay idempotent.
    let message_key = mail.external_id.clone();
    let base = fnv1a_fields(&[&conversation, &message_key]);
    let seen = occurrence.entry(base).or_insert(0);
    let external_id = if *seen == 0 {
        format!("{conversation}/{message_key}")
    } else {
        format!("{conversation}/{message_key}-{seen}")
    };
    *seen += 1;

    let mut msg = NewMessage::new(
        GOOGLE_CHAT_SOURCE,
        external_id,
        mail.author.clone(),
        mail.sent_at.clone(),
        mail.body.clone(),
    );
    msg.channel = "chat".to_string();
    msg.chat_id = chat_id;
    msg.conversation_key = format!("google_chat:chat:{conversation}");
    msg.timezone = mail.timezone.clone();
    msg.time_confidence = mail.time_confidence.clone();
    msg.original_timestamp = mail.original_timestamp.clone();
    // The transcript record: the mail parser's verbatim header fields
    // plus the conversation and the attachment references the media
    // pass resolves.
    msg.raw_json = compose_raw_json(&mail.raw_json, &conversation, &markers.attachments);
    EntryOutcome::Message(msg)
}

/// Build the stored `raw_json`: the mail parse's own record (message
/// id, headers, date) with the conversation id and the named
/// attachment references added. Attachment references use the named
/// `attachments` entry shape the media pass resolves.
fn compose_raw_json(mail_raw_json: &str, conversation: &str, attachments: &[String]) -> String {
    let mut raw: Value = serde_json::from_str(mail_raw_json).unwrap_or_else(|_| {
        serde_json::json!({
            "message_id": String::new(),
        })
    });
    let Some(obj) = raw.as_object_mut() else {
        return mail_raw_json.to_string();
    };
    obj.insert(
        "conversation".into(),
        Value::String(conversation.to_string()),
    );
    if !attachments.is_empty() {
        let entries: Vec<Value> = attachments
            .iter()
            .map(|name| serde_json::json!({ "fileName": name }))
            .collect();
        obj.insert("attachments".into(), Value::Array(entries));
    }
    raw.to_string()
}

/// The markers of one transcript message's header block: the
/// conversation its `To:` chat address names, and the attachment
/// reference names.
#[derive(Debug, Default)]
struct MessageMarkers {
    conversation: Option<(String, Option<String>)>,
    attachments: Vec<String>,
}

/// The first message's markers of a full transcript byte slice (the
/// probes' check): the header block after the mbox separator line.
fn first_message_markers(bytes: &[u8]) -> MessageMarkers {
    if !bytes.starts_with(b"From ") {
        return MessageMarkers::default();
    }
    let headers = header_block(bytes);
    parse_markers(headers)
}

/// One message's markers, from its raw RFC 5322 bytes (no mbox
/// separator line — the engine already stripped it).
fn message_markers(raw: &[u8]) -> MessageMarkers {
    let headers = header_block(raw);
    parse_markers(headers)
}

/// The markers of a bounded head read from a file, when the file
/// yields any.
fn read_file_markers(path: &Path) -> Option<MessageMarkers> {
    let file = fs::File::open(path).ok()?;
    let head = read_head(file)?;
    Some(first_message_markers(&head))
}

/// Parse a header block for the chat markers: the `To:` conversation
/// address and every `X-Google-Chat-Attachment` reference.
fn parse_markers(headers: &[u8]) -> MessageMarkers {
    let Ok(mail) = parse_mail(headers) else {
        return MessageMarkers::default();
    };
    let conversation = mail
        .headers
        .get_first_value("To")
        .and_then(|to| conversation_from_to(&to));
    let attachments = mail
        .headers
        .get_all_values(ATTACHMENT_HEADER)
        .into_iter()
        .map(|name| name.trim().trim_matches('"').to_string())
        .filter(|name| !name.is_empty())
        .collect();
    MessageMarkers {
        conversation,
        attachments,
    }
}

/// The header block of one RFC 5322 message within `bytes`: starting
/// after the mbox `From ` separator line when one leads (the probes
/// run on whole transcripts), up to the first blank line — the
/// header/body boundary — capped at [`HEADER_CAP_BYTES`].
fn header_block(bytes: &[u8]) -> &[u8] {
    let cap = bytes.len().min(HEADER_CAP_BYTES);
    let head = &bytes[..cap];
    let start = if head.starts_with(b"From ") {
        match head.iter().position(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None => return &head[..0],
        }
    } else {
        0
    };
    let mut end = head.len();
    let mut i = start;
    while i < head.len() {
        let line_end = match head[i..].iter().position(|&b| b == b'\n') {
            Some(pos) => i + pos,
            None => break,
        };
        let mut line = &head[i..line_end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            end = i;
            break;
        }
        i = line_end + 1;
    }
    &head[start..end]
}

/// The conversation a `To:` header value names: the address ending in
/// `@chat.google.com`, as `(conversation id, display name)`. The
/// local part mirrors the Takeout conversation folder name; the
/// display name before the address is the conversation's label.
/// `None` when the value addresses no chat conversation.
fn conversation_from_to(value: &str) -> Option<(String, Option<String>)> {
    let value = value.trim();
    let (address, display) = match value.rfind('<') {
        Some(open) => {
            let close = value.rfind('>')?;
            if close < open {
                return None;
            }
            let display = value[..open].trim().trim_matches('"').trim();
            (
                &value[open + 1..close],
                (!display.is_empty()).then(|| display.to_string()),
            )
        }
        None => (value.split(',').next().unwrap_or(value).trim(), None),
    };
    let address = address.trim();
    let lowered = address.to_ascii_lowercase();
    if !lowered.ends_with(CHAT_ADDRESS_SUFFIX) || address.len() <= CHAT_ADDRESS_SUFFIX.len() {
        return None;
    }
    let id = address[..address.len() - CHAT_ADDRESS_SUFFIX.len()]
        .trim()
        .to_string();
    if id.is_empty() {
        return None;
    }
    Some((id, display))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One transcript message as mbox bytes.
    fn message(id: &str, from: &str, to: &str, date: &str, body: &str) -> String {
        format!(
            "From sender@example.com Thu Nov 26 09:00:00 2026\nMessage-ID: <{id}>\nFrom: {from}\nTo: {to}\nDate: {date}\nContent-Type: text/plain; charset=utf-8\n\n{body}\n"
        )
    }

    fn dm_transcript() -> Vec<u8> {
        let mut bytes = message(
            "dm-12345-0001@chat.google.com",
            "Ana Kovac <ana@example.com>",
            "Ana Kovac <DM_12345@chat.google.com>",
            "Thu, 26 Nov 2026 09:00:00 +0000",
            "Zdravo! Kako napreduje arhiva?",
        )
        .into_bytes();
        bytes.extend_from_slice(
            message(
                "dm-12345-0002@chat.google.com",
                "Marko Horvat <marko@example.com>",
                "Ana Kovac <DM_12345@chat.google.com>",
                "Thu, 26 Nov 2026 09:01:00 +0000",
                "Dobro napreduje — preslikava gotova.",
            )
            .as_bytes(),
        );
        bytes
    }

    #[test]
    fn detects_transcript_bytes() {
        assert!(is_google_chat_export(&dm_transcript()));
        // A generic mail mbox: no chat conversation address.
        assert!(!is_google_chat_export(
            b"From ana@example.com Thu Nov 26 09:00:00 2026\nMessage-ID: <m1@x>\nFrom: Ana <ana@example.com>\nTo: team@example.com\nSubject: kickoff\n\nBody.\n"
        ));
        // A bare RFC 5322 message to a chat space is a mail, not a
        // transcript: the mbox lead is required.
        assert!(!is_google_chat_export(
            b"From: Ana <ana@example.com>\nTo: DM_1@chat.google.com\nMessage-ID: <m@x>\n\nhi\n"
        ));
        assert!(!is_google_chat_export(b""));
        assert!(!is_google_chat_export(b"From a@b.c\n"));
    }

    #[test]
    fn reader_probe_matches_the_bytes_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.mbox");
        std::fs::write(&path, dm_transcript()).unwrap();
        assert!(is_google_chat_export_reader(
            std::fs::File::open(&path).unwrap()
        ));
        let generic = dir.path().join("chat.txt");
        std::fs::write(
            &generic,
            b"From a@b.c\nMessage-ID: <g@x>\nTo: team@example.com\n\nBody.\n",
        )
        .unwrap();
        assert!(!is_google_chat_export_reader(
            std::fs::File::open(&generic).unwrap()
        ));
    }

    #[test]
    fn conversation_address_parsing() {
        // Bare address: the id, no display name.
        assert_eq!(
            conversation_from_to("DM_12345@chat.google.com"),
            Some(("DM_12345".into(), None))
        );
        // Display name: the conversation's label.
        assert_eq!(
            conversation_from_to("Ana Kovac <DM_12345@chat.google.com>"),
            Some(("DM_12345".into(), Some("Ana Kovac".into())))
        );
        // Other domains, junk, and emptiness never match.
        assert_eq!(conversation_from_to("team@example.com"), None);
        assert_eq!(conversation_from_to("<@chat.google.com>"), None);
        assert_eq!(conversation_from_to(""), None);
        // Case-insensitive domain.
        assert_eq!(
            conversation_from_to("SPACE_67890@CHAT.GOOGLE.COM"),
            Some(("SPACE_67890".into(), None))
        );
    }

    #[test]
    fn header_block_finds_the_first_messages_headers() {
        let bytes = dm_transcript();
        let block = String::from_utf8(header_block(&bytes).to_vec()).unwrap();
        assert!(block.contains("To: Ana Kovac <DM_12345@chat.google.com>"));
        assert!(!block.contains("Dobro napreduje"));
    }

    #[test]
    fn attachment_headers_are_collected_in_order() {
        let bytes = format!(
            "From a@b.c\nMessage-ID: <m@x>\nTo: DM_1@chat.google.com\nX-Google-Chat-Attachment: first.png\nX-Google-Chat-Attachment: \"second file.pdf\"\nX-Google-Chat-Attachment:  \n\nbody\n"
        );
        let markers = message_markers(bytes.as_bytes());
        assert_eq!(
            markers.attachments,
            ["first.png".to_string(), "second file.pdf".to_string()]
        );
        assert_eq!(markers.conversation, Some(("DM_1".to_string(), None)));
    }

    /// A two-conversation Takeout tree: Google Chat/Groups/DM and
    /// Space folders, one transcript plus one attachment file in the
    /// DM folder, a transcript referencing an absent file in the
    /// Space folder.
    fn takeout_tree(dir: &Path) -> PathBuf {
        let dm = dir.join("Google Chat/Groups/DM_12345");
        let space = dir.join("Google Chat/Groups/Space_67890");
        std::fs::create_dir_all(&dm).unwrap();
        std::fs::create_dir_all(&space).unwrap();
        std::fs::write(dm.join("messages.mbox"), dm_transcript()).unwrap();
        std::fs::write(
            dm.join("basalt-sketch.png"),
            b"\x89PNG synthetic fixture bytes\n",
        )
        .unwrap();
        std::fs::write(
            space.join("messages.mbox"),
            format!(
                "{}{}",
                message(
                    "space-67890-0001@chat.google.com",
                    "Jelena Novak <jelena@example.com>",
                    "Planiranje arhive <Space_67890@chat.google.com>",
                    "Fri, 27 Nov 2026 08:00:00 +0000",
                    "Sastanak u cetvrtak?",
                ),
                "From sender@example.com Fri Nov 27 08:05:00 2026\nMessage-ID: <space-67890-0002@chat.google.com>\nFrom: Marko Horvat <marko@example.com>\nTo: Planiranje arhive <Space_67890@chat.google.com>\nDate: Fri, 27 Nov 2026 08:05:00 +0000\nX-Google-Chat-Attachment: archive-notes.pdf\nContent-Type: text/plain; charset=utf-8\n\nPotvrdjujem, biljeske su u prilogu.\n"
            ),
        )
        .unwrap();
        dir.join("Google Chat")
    }

    #[test]
    fn conversation_walk_finds_folders_from_every_level() {
        let tmp = tempfile::tempdir().unwrap();
        let root = takeout_tree(tmp.path());
        assert!(is_google_chat_export_dir(&root));
        assert!(is_google_chat_export_dir(&root.join("Groups")));
        assert!(is_google_chat_export_dir(&root.join("Groups/DM_12345")));
        assert!(!is_google_chat_export_dir(&tmp.path().join("nowhere")));

        let mut dirs = Vec::new();
        conversation_dirs(&root, 6, &mut dirs).unwrap();
        assert_eq!(
            dirs,
            [
                root.join("Groups/DM_12345"),
                root.join("Groups/Space_67890")
            ]
        );
    }

    #[test]
    fn stream_yields_both_conversations_in_path_order() {
        let tmp = tempfile::tempdir().unwrap();
        let root = takeout_tree(tmp.path());
        let mut streamed = Vec::new();
        {
            let mut failure = None;
            let mut state = ConsumerState {
                skip: 0,
                emit: &mut |item| {
                    streamed.push(item);
                    Ok(Flow::Continue)
                },
                stopped: false,
                failure: &mut failure,
            };
            stream_pick(&root, &mut state).unwrap();
        }
        assert_eq!(streamed.len(), 4);
        let bodies: Vec<&str> = streamed
            .iter()
            .map(|item| match item {
                StreamItem::Message(m) => m.body.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            bodies,
            [
                "Zdravo! Kako napreduje arhiva?",
                "Dobro napreduje — preslikava gotova.",
                "Sastanak u cetvrtak?",
                "Potvrdjujem, biljeske su u prilogu."
            ]
        );
        // Both conversations carry their key and label.
        let dm = match &streamed[0] {
            StreamItem::Message(m) => m.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(dm.conversation_key, "google_chat:chat:DM_12345");
        assert_eq!(dm.chat_id, "Ana Kovac");
        let space = match &streamed[2] {
            StreamItem::Message(m) => m.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(space.conversation_key, "google_chat:chat:Space_67890");
        assert_eq!(space.chat_id, "Planiranje arhive");
    }

    #[test]
    fn collect_and_stream_agree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = takeout_tree(tmp.path());
        let collected = GoogleChatSource::new(&root).collect().unwrap();
        assert_eq!(collected.messages.len(), 4);
        assert_eq!(collected.failed, 0);
        let mut streamed = Vec::new();
        GoogleChatSource::new(&root)
            .stream(0, &mut |item| {
                streamed.push(item);
                Ok(Flow::Continue)
            })
            .unwrap();
        for (item, msg) in streamed.iter().zip(&collected.messages) {
            assert_eq!(item, &StreamItem::Message(msg.clone()));
        }
    }

    #[test]
    fn fields_map_into_the_chat_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let root = takeout_tree(tmp.path());
        let dm = GoogleChatSource::new(root.join("Groups/DM_12345"))
            .collect()
            .unwrap();
        let first = &dm.messages[0];
        assert_eq!(first.source, GOOGLE_CHAT_SOURCE);
        assert_eq!(first.channel, "chat");
        assert_eq!(first.chat_id, "Ana Kovac");
        assert_eq!(first.external_id, "DM_12345/dm-12345-0001@chat.google.com");
        assert_eq!(first.author, "Ana Kovac <ana@example.com>");
        assert_eq!(first.sent_at, "2026-11-26T09:00:00Z");
        assert_eq!(first.conversation_key, "google_chat:chat:DM_12345");
        assert_eq!(first.timezone, "+00:00");
        assert_eq!(first.time_confidence, "explicit_offset");
        assert_eq!(first.original_timestamp, "Thu, 26 Nov 2026 09:00:00 +0000");
        // The attachment reference survives in raw_json.
        let space = GoogleChatSource::new(root.join("Groups/Space_67890"))
            .collect()
            .unwrap();
        let raw: Value = serde_json::from_str(&space.messages[1].raw_json).unwrap();
        assert_eq!(raw["conversation"], "Space_67890");
        assert_eq!(raw["attachments"][0]["fileName"], "archive-notes.pdf");
    }

    #[test]
    fn messages_without_the_marker_fall_back_to_the_transcript_identity() {
        // A transcript whose messages carry no chat `To:` address
        // groups under the file stem, exactly like a renamed export.
        let transcript = b"From a@b.c\nMessage-ID: <m@x>\nFrom: Ana <ana@example.com>\nTo: team@example.com\nDate: Thu, 26 Nov 2026 09:00:00 +0000\n\nbody\n";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("renamed.mbox");
        std::fs::write(&path, transcript).unwrap();
        // Not detectable as a chat transcript (no marker) — but a
        // source constructed directly still maps it deterministically.
        assert!(!is_google_chat_export(transcript));
        let collected = GoogleChatSource::new(&path).collect().unwrap();
        assert_eq!(collected.messages.len(), 1);
        assert_eq!(collected.messages[0].chat_id, "renamed");
        assert_eq!(
            collected.messages[0].conversation_key,
            "google_chat:chat:renamed"
        );
        assert_eq!(collected.messages[0].external_id, "renamed/m@x");
    }

    #[test]
    fn id_less_repeats_get_distinct_ids_and_stay_deterministic() {
        // Two byte-identical messages without Message-IDs: the content
        // hash is equal, the occurrence counter keeps them distinct,
        // and a second parse of the same bytes replays the same ids.
        let transcript = format!(
            "From a@b.c\nFrom: Ana <ana@example.com>\nTo: DM_1@chat.google.com\nDate: Thu, 26 Nov 2026 09:00:00 +0000\n\nok\nFrom a@b.c\nFrom: Ana <ana@example.com>\nTo: DM_1@chat.google.com\nDate: Thu, 26 Nov 2026 09:00:00 +0000\n\nok\n"
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("messages.mbox");
        std::fs::write(&path, transcript).unwrap();
        let collected = GoogleChatSource::new(&path).collect().unwrap();
        assert_eq!(collected.messages.len(), 2);
        assert_ne!(
            collected.messages[0].external_id,
            collected.messages[1].external_id
        );
        let again = GoogleChatSource::new(&path).collect().unwrap();
        assert_eq!(collected.messages, again.messages);
    }

    #[test]
    fn unparseable_message_is_a_failed_item_next_to_the_rest() {
        // A transcript whose second message is a hostile deep
        // multipart (the mail parser refuses it): the first message
        // still imports, the second becomes one failed item, and the
        // sibling conversation still imports through a directory
        // pick.
        let mut deep = String::new();
        for d in 0..20_000usize {
            deep.push_str(&format!(
                "Content-Type: multipart/mixed; boundary=\"b{d}\"\n\n"
            ));
            deep.push_str(&format!("--b{d}\n"));
        }
        deep.push_str("Content-Type: text/plain\n\nhi\n");
        let tmp = tempfile::tempdir().unwrap();
        let root = takeout_tree(tmp.path());
        let dm = root.join("Groups/DM_12345/messages.mbox");
        let mut bytes = dm_transcript();
        bytes.extend_from_slice(
            format!("From sender@example.com Thu Nov 26 09:05:00 2026\n{deep}").as_bytes(),
        );
        std::fs::write(&dm, bytes).unwrap();
        let collected = GoogleChatSource::new(&root).collect().unwrap();
        assert_eq!(collected.messages.len(), 4, "both conversations import");
        assert_eq!(collected.failed, 1, "the hostile message is recorded");
    }

    #[test]
    fn export_root_follows_the_pick_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = takeout_tree(tmp.path());
        assert_eq!(google_chat_export_root(&root), root);
        let dm_file = root.join("Groups/DM_12345/messages.mbox");
        assert_eq!(
            google_chat_export_root(&dm_file),
            root.join("Groups/DM_12345")
        );
    }
}
