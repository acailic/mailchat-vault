//! A11 golden ingest — Google Chat (Takeout) through the shared
//! bounded flow.
//!
//! The fixture mirrors the synthetic Google Chat Takeout shape the
//! 2026-11-19 decision on issue #229 fixed (see
//! `docs/evidence/a11-fixture-intake-2026-11-17.md`): a `Google
//! Chat/Groups/` tree of conversation folders, one standard mbox
//! transcript per conversation, attachment bytes as separate files in
//! the conversation folder, invented senders/bodies/timestamps only.
//! The same tree is committed under `tests/e2e/fixtures/`
//! (`google-chat-takeout/`); the last test imports the committed tree
//! itself so the golden fixture and the tested behavior cannot drift
//! apart.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use vault_core::chat_export::{detect_chat_format, detect_chat_format_reader, import_bounded};
use vault_core::google_chat::{GoogleChatSource, GOOGLE_CHAT_SOURCE};
use vault_core::ingest::{ingest, IngestSummary, Source};
use vault_core::preview::preview_import;
use vault_core::search::build_match_query;
use vault_core::storage::Storage;

// The DM transcript: two text messages and one attachment message
// whose referenced file exists in the conversation folder.
const DM_MBOX: &str = r#"From ana@example.com Thu Nov 26 09:00:00 2026
Message-ID: <dm-12345-0001@chat.google.com>
From: Ana Kovac <ana@example.com>
To: Ana Kovac <DM_12345@chat.google.com>
Date: Thu, 26 Nov 2026 09:00:00 +0000
Content-Type: text/plain; charset=utf-8

Zdravo! Kako napreduje plan arhive?

From marko@example.com Thu Nov 26 09:01:30 2026
Message-ID: <dm-12345-0002@chat.google.com>
From: Marko Horvat <marko@example.com>
To: Ana Kovac <DM_12345@chat.google.com>
Date: Thu, 26 Nov 2026 09:01:30 +0000
Content-Type: text/plain; charset=utf-8

Dobro napreduje — preslikava je gotova.

From ana@example.com Thu Nov 26 09:02:15 2026
Message-ID: <dm-12345-0003@chat.google.com>
From: Ana Kovac <ana@example.com>
To: Ana Kovac <DM_12345@chat.google.com>
Date: Thu, 26 Nov 2026 09:02:15 +0000
X-Google-Chat-Attachment: basalt-sketch.png
Content-Type: text/plain; charset=utf-8

Šaljem ti skicu bazalta.
"#;

// The space transcript: one text message and one attachment message
// whose referenced file is absent from the export (the missing-media
// receipt case).
const SPACE_MBOX: &str = r#"From jelena@example.com Fri Nov 27 08:00:00 2026
Message-ID: <space-67890-0001@chat.google.com>
From: Jelena Novak <jelena@example.com>
To: Planiranje arhive <Space_67890@chat.google.com>
Date: Fri, 27 Nov 2026 08:00:00 +0000
Content-Type: text/plain; charset=utf-8

Sastanak u četvrtak u deset?

From marko@example.com Fri Nov 27 08:05:00 2026
Message-ID: <space-67890-0002@chat.google.com>
From: Marko Horvat <marko@example.com>
To: Planiranje arhive <Space_67890@chat.google.com>
Date: Fri, 27 Nov 2026 08:05:00 +0000
X-Google-Chat-Attachment: archive-notes.pdf
Content-Type: text/plain; charset=utf-8

Potvrđujem, bilješke su u prilogu.
"#;

/// A generic mail mbox: no chat conversation address, the shape a
/// direct `.mbox` pick must keep importing as mail.
const GENERIC_MBOX: &str = r#"From ana@example.com Thu Oct 30 10:00:00 2025
Message-ID: <e2e-m1@archive.local>
From: Ana Sender <ana@example.com>
To: team@example.com
Subject: Vault kickoff
Date: Thu, 30 Oct 2025 10:00:00 +0000
Content-Type: text/plain; charset=utf-8

The vault migration plan starts next week.
"#;

const PNG_BYTES: &[u8] = b"pngbytes: synthetic fixture content, not a real image (A11 issue #229)";

/// The golden tree: Google Chat/Groups/{DM,Space}/… as documented in
/// the intake addendum, synthetic content only.
fn golden_tree(dir: &Path) -> PathBuf {
    let dm = dir.join("Google Chat/Groups/DM_12345");
    let space = dir.join("Google Chat/Groups/Space_67890");
    std::fs::create_dir_all(&dm).unwrap();
    std::fs::create_dir_all(&space).unwrap();
    std::fs::write(dm.join("messages.mbox"), DM_MBOX).unwrap();
    std::fs::write(dm.join("basalt-sketch.png"), PNG_BYTES).unwrap();
    std::fs::write(space.join("messages.mbox"), SPACE_MBOX).unwrap();
    dir.join("Google Chat")
}

#[test]
fn parses_fields_from_the_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let collected = GoogleChatSource::new(&root).collect().unwrap();
    assert_eq!(collected.messages.len(), 5);
    assert_eq!(collected.failed, 0);

    let first = &collected.messages[0];
    assert_eq!(first.source, GOOGLE_CHAT_SOURCE);
    assert_eq!(first.channel, "chat");
    // chat_id is the To: display name — the conversation's label.
    assert_eq!(first.chat_id, "Ana Kovac");
    // The conversation address namespaces the message id (the Signal
    // identity scheme): stable across re-imports and renames.
    assert_eq!(first.external_id, "DM_12345/dm-12345-0001@chat.google.com");
    assert_eq!(first.author, "Ana Kovac <ana@example.com>");
    assert_eq!(first.sent_at, "2026-11-26T09:00:00Z");
    assert_eq!(first.conversation_key, "google_chat:chat:DM_12345");
    assert_eq!(first.timezone, "+00:00");
    assert_eq!(first.time_confidence, "explicit_offset");
    assert_eq!(first.original_timestamp, "Thu, 26 Nov 2026 09:00:00 +0000");

    // The attachment reference survives in raw_json as a named entry.
    let attachment = &collected.messages[2];
    let raw: serde_json::Value = serde_json::from_str(&attachment.raw_json).unwrap();
    assert_eq!(raw["conversation"], "DM_12345");
    assert_eq!(raw["attachments"][0]["fileName"], "basalt-sketch.png");

    // The space conversation keys under its own address.
    let space = &collected.messages[3];
    assert_eq!(space.chat_id, "Planiranje arhive");
    assert_eq!(space.conversation_key, "google_chat:chat:Space_67890");
}

#[test]
fn detection_claims_only_chat_transcripts() {
    assert_eq!(
        detect_chat_format(DM_MBOX.as_bytes()),
        Some(vault_core::chat_export::ChatFormat::GoogleChat)
    );
    // A generic mail mbox stays undetected — it imports as mail.
    assert_eq!(detect_chat_format(GENERIC_MBOX.as_bytes()), None);

    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("messages.mbox");
    std::fs::write(&transcript, DM_MBOX).unwrap();
    assert_eq!(
        detect_chat_format_reader(&transcript).unwrap(),
        Some(vault_core::chat_export::ChatFormat::GoogleChat)
    );
    let generic = dir.path().join("chat.mbox");
    std::fs::write(&generic, GENERIC_MBOX).unwrap();
    assert_eq!(detect_chat_format_reader(&generic).unwrap(), None);
}

#[test]
fn resolves_every_pick_shape() {
    use vault_core::chat_export::resolve_stream_source;
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    for pick in [
        root.clone(),
        root.join("Groups"),
        root.join("Groups/DM_12345"),
    ] {
        let (format, file, source) = resolve_stream_source(&pick, None).unwrap();
        assert_eq!(format, vault_core::chat_export::ChatFormat::GoogleChat);
        assert_eq!(source.name(), GOOGLE_CHAT_SOURCE);
        assert!(file.is_dir(), "{}", pick.display());
    }
    // A transcript file picked through the chat path resolves too.
    let transcript = root.join("Groups/DM_12345/messages.mbox");
    let (format, file, source) = resolve_stream_source(&transcript, None).unwrap();
    assert_eq!(format, vault_core::chat_export::ChatFormat::GoogleChat);
    assert_eq!(source.name(), GOOGLE_CHAT_SOURCE);
    assert_eq!(file, transcript);
}

#[test]
fn preview_reports_the_format_messages_and_media() {
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let preview = preview_import(&root).unwrap();
    assert_eq!(preview.kind, "google_chat");
    assert_eq!(preview.source, GOOGLE_CHAT_SOURCE);
    assert_eq!(preview.messages_seen, 5);
    assert_eq!(preview.parse_failures, 0);
    assert!(preview.scan_complete);
    // Both attachment-carrying messages count as referencing media;
    // absence is never claimed (name matching is fuzzy at import).
    assert_eq!(preview.media_referenced, 2);
    assert_eq!(preview.media_missing, 0);
    assert!(preview
        .samples
        .iter()
        .any(|s| s.author.contains("Ana Kovac")));
    assert!(!preview.fingerprint.is_empty());
}

/// Scratch database plus a raw connection for canonical-table
/// assertions (WAL allows the concurrent reader), like the
/// conversations suite.
fn scratch(name: &str) -> (Storage, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join(format!("{name}.db"));
    let storage = Storage::open(&db).unwrap();
    std::mem::forget(dir);
    let raw = Connection::open(&db).unwrap();
    (storage, raw)
}

fn run_import(
    storage: &mut Storage,
    picked: &Path,
    data_dir: Option<&Path>,
) -> vault_core::bounded::BoundedOutcome {
    import_bounded(
        storage,
        picked,
        data_dir.is_some(),
        data_dir,
        &|| false,
        &mut |_, _, _| {},
    )
    .unwrap()
}

#[test]
fn golden_ingest_through_the_bounded_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let data = tempfile::tempdir().unwrap();
    let (mut storage, raw) = scratch("google-chat-golden");

    let outcome = run_import(&mut storage, &root, Some(data.path()));
    assert_eq!(
        outcome.summary,
        IngestSummary {
            source: GOOGLE_CHAT_SOURCE.into(),
            seen: 5,
            inserted: 5,
            skipped: 0,
            failed: 0
        }
    );

    // Both conversations resolve as verified provider-key rows.
    assert_eq!(
        raw.query_row("SELECT COUNT(*) FROM conversations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    let dm_label: String = raw
        .query_row(
            "SELECT label FROM conversations WHERE provider_key = 'google_chat:chat:DM_12345'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dm_label, "Ana Kovac");
    let space_label: String = raw
        .query_row(
            "SELECT label FROM conversations WHERE provider_key = 'google_chat:chat:Space_67890'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(space_label, "Planiranje arhive");

    // The media pass: one referenced file stored and linked, one
    // referenced-but-absent file recorded as missing; the whole-tree
    // pick's unlinked sweep stored the two transcripts (the png was
    // consumed by its message).
    let media = outcome.media.expect("media pass ran");
    assert_eq!(media.referenced, 2, "{media:?}");
    assert_eq!(media.stored, 1, "{media:?}");
    assert_eq!(media.missing, 1, "{media:?}");
    assert_eq!(media.linked, 2, "{media:?}");
    assert_eq!(media.unlinked, 2, "{media:?}");

    // The receipt (A2b): new records, the preserved attachment, and
    // the missing one reported as a file outcome.
    let receipt = outcome.receipt.expect("run completed with a receipt");
    assert_eq!(receipt.new_records, 5, "{receipt:?}");
    assert_eq!(receipt.present_records, 0, "{receipt:?}");
    assert_eq!(receipt.failed_records, 0, "{receipt:?}");
    assert_eq!(receipt.files_preserved, 1, "{receipt:?}");
    assert_eq!(receipt.files_missing, 1, "{receipt:?}");

    // The stored attachment links from raw_json; the absent one is an
    // explicit missing entry, never a silent drop.
    let stored = raw_json_by_body(&storage, "Šaljem ti skicu bazalta.");
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let entry = &stored["media"][0];
    assert_eq!(entry["name"], "basalt-sketch.png");
    assert!(entry["sha256"].as_str().is_some_and(|s| !s.is_empty()));
    let absent = raw_json_by_body(&storage, "Potvrđujem, bilješke su u prilogu.");
    let absent: serde_json::Value = serde_json::from_str(&absent).unwrap();
    let entry = &absent["media"][0];
    assert_eq!(entry["name"], "archive-notes.pdf");
    assert_eq!(entry["missing"], true);
    assert_eq!(entry["reason"], "not-in-export");
}

#[test]
fn reimport_adds_nothing_and_identity_keys_are_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let data = tempfile::tempdir().unwrap();
    let (mut storage, raw) = scratch("google-chat-reimport");

    let first = run_import(&mut storage, &root, Some(data.path()));
    assert_eq!(first.summary.inserted, 5);
    let keys_before: Vec<String> = external_ids(&raw);

    let second = run_import(&mut storage, &root, Some(data.path()));
    assert_eq!(second.summary.inserted, 0);
    assert_eq!(second.summary.skipped, 5);
    assert_eq!(second.summary.failed, 0);
    assert_eq!(
        raw.query_row("SELECT COUNT(*) FROM conversations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2,
        "no new conversation rows"
    );
    // Identity keys are exactly the ones the first run stored.
    assert_eq!(external_ids(&raw), keys_before);
    // The second run's receipt reports every record as present, and
    // the missing file again (the backfill keeps the marker honest).
    let receipt = second.receipt.expect("run completed with a receipt");
    assert_eq!(receipt.new_records, 0, "{receipt:?}");
    assert_eq!(receipt.present_records, 5, "{receipt:?}");
    assert_eq!(receipt.files_missing, 1, "{receipt:?}");
    // The re-run recognizes the stored bytes instead of recopying.
    let media = second.media.unwrap();
    assert_eq!(media.stored, 0, "{media:?}");
    assert_eq!(media.deduped, 1, "{media:?}");
    // Media links survive on the skipped rows.
    let stored = raw_json_by_body(&storage, "Šaljem ti skicu bazalta.");
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["media"][0]["name"], "basalt-sketch.png");
}

#[test]
fn renamed_reexport_dedups_instead_of_duplicating() {
    // The identity follows the conversation addresses inside the
    // transcripts, not the tree's folder names: importing the same
    // export under a renamed root stores nothing new.
    let tmp = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (mut storage, raw) = scratch("google-chat-renamed");
    for name in ["Google Chat", "Chat export (kopija)"] {
        let root = golden_tree(tmp.path().join(name).as_path());
        run_import(&mut storage, &root, Some(data.path()));
    }
    assert_eq!(
        raw.query_row("SELECT COUNT(*) FROM archive_messages", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        5
    );
}

#[test]
fn import_without_a_data_dir_keeps_references_in_raw_json() {
    // No media pass without a data dir: the references stay recorded,
    // nothing is missing-or-stored, and the run is still idempotent.
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let (mut storage, _raw) = scratch("google-chat-no-media");
    let outcome = run_import(&mut storage, &root, None);
    assert_eq!(outcome.summary.inserted, 5);
    assert!(outcome.media.is_none());
    let raw = raw_json_by_body(&storage, "Šaljem ti skicu bazalta.");
    let raw: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(raw["attachments"][0]["fileName"], "basalt-sketch.png");
    assert!(raw.get("media").is_none());
}

#[test]
fn direct_generic_mbox_pick_still_imports_as_mail() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("archive.mbox");
    std::fs::write(&path, GENERIC_MBOX).unwrap();

    // The preview's mbox sniff routes the file to the mail importer,
    // whatever the chat side would say about it.
    let preview = preview_import(&path).unwrap();
    assert_eq!(preview.kind, "mbox");
    assert_eq!(preview.source, "mbox");

    // And the mail import itself stores it under the mbox namespace.
    let data = tempfile::tempdir().unwrap();
    let (mut storage, _raw) = scratch("google-chat-mail-pin");
    let outcome = vault_core::mbox::import_pick_bounded(
        &mut storage,
        &path,
        data.path(),
        &|| false,
        &mut |_, _, _| {},
    )
    .unwrap();
    assert_eq!(outcome.summary.source, "mbox");
    assert_eq!(outcome.summary.inserted, 1);
}

#[test]
fn imported_chat_is_full_text_searchable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let (mut storage, _raw) = scratch("google-chat-search");
    run_import(&mut storage, &root, None);

    for term in ["arhive", "preslikava", "Sastanak", "bazalta"] {
        let hits = storage
            .search_filtered(&build_match_query(term), None, None, None, false, 10)
            .unwrap();
        assert!(!hits.is_empty(), "no hits for {term:?}");
    }
    // Chat messages carry no subject: the search vocabulary is the
    // bodies and authors only.
    assert!(storage
        .search_filtered(&build_match_query("Subject"), None, None, None, false, 10)
        .unwrap()
        .is_empty());
}

#[test]
fn streaming_matches_collect_and_resumes() {
    use vault_core::bounded::{Flow, StreamItem, StreamSource};
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let collected = GoogleChatSource::new(&root).collect().unwrap();
    let mut streamed = Vec::new();
    GoogleChatSource::new(&root)
        .stream(0, &mut |item| {
            streamed.push(item);
            Ok(Flow::Continue)
        })
        .unwrap();
    assert_eq!(streamed.len(), collected.messages.len());
    for (item, msg) in streamed.iter().zip(&collected.messages) {
        assert_eq!(item, &StreamItem::Message(msg.clone()));
    }
    // Resume past the DM conversation: the whole space remains.
    let mut resumed = Vec::new();
    GoogleChatSource::new(&root)
        .stream(3, &mut |item| {
            resumed.push(item);
            Ok(Flow::Continue)
        })
        .unwrap();
    assert_eq!(resumed.len(), 2);
    assert_eq!(
        resumed[0],
        StreamItem::Message(collected.messages[3].clone())
    );
    // A consumer stop ends the stream cleanly mid-tree.
    let mut seen = 0;
    GoogleChatSource::new(&root)
        .stream(0, &mut |_| {
            seen += 1;
            Ok(if seen == 2 {
                Flow::Stop
            } else {
                Flow::Continue
            })
        })
        .unwrap();
    assert_eq!(seen, 2);
}

#[test]
fn ingest_through_the_legacy_collector_is_idempotent() {
    // The `Source` view (collect) stores under the same namespace the
    // bounded flow uses: the two paths interleave without duplicating.
    let tmp = tempfile::tempdir().unwrap();
    let root = golden_tree(tmp.path());
    let storage = Storage::open_in_memory().unwrap();
    let summary = ingest(&storage, &GoogleChatSource::new(&root)).unwrap();
    assert_eq!(
        summary,
        IngestSummary {
            source: GOOGLE_CHAT_SOURCE.into(),
            seen: 5,
            inserted: 5,
            skipped: 0,
            failed: 0
        }
    );
    let again = ingest(&storage, &GoogleChatSource::new(&root)).unwrap();
    assert_eq!(again.inserted, 0);
    assert_eq!(again.skipped, 5);
}

#[test]
fn committed_fixture_tree_imports() {
    // The golden tree committed under tests/e2e/fixtures — the
    // artifact the e2e flows will drop — imports through the same
    // bounded flow with the same outcomes as the embedded one.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/e2e/fixtures/google-chat-takeout/Google Chat");
    assert!(fixture.is_dir(), "missing fixture: {}", fixture.display());
    let data = tempfile::tempdir().unwrap();
    let (mut storage, _raw) = scratch("google-chat-committed");

    let outcome = run_import(&mut storage, &fixture, Some(data.path()));
    assert_eq!(outcome.summary.inserted, 5);
    assert_eq!(outcome.summary.source, GOOGLE_CHAT_SOURCE);
    let media = outcome.media.expect("media pass ran");
    assert_eq!(media.stored, 1, "{media:?}");
    assert_eq!(media.missing, 1, "{media:?}");
    let receipt = outcome.receipt.expect("run completed with a receipt");
    assert_eq!(receipt.files_preserved, 1, "{receipt:?}");
    assert_eq!(receipt.files_missing, 1, "{receipt:?}");

    let again = run_import(&mut storage, &fixture, Some(data.path()));
    assert_eq!(again.summary.inserted, 0);
    assert_eq!(again.summary.skipped, 5);
}

/// The stored external ids of every google_chat row, in row order.
fn external_ids(raw: &Connection) -> Vec<String> {
    let mut stmt = raw
        .prepare(
            "SELECT m.external_id FROM archive_messages m
             JOIN source_instances si ON si.id = m.source_instance_id
             WHERE si.legacy_namespace = 'google_chat' ORDER BY m.id",
        )
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

/// Fetch a stored message's raw_json by its body text, browsing the
/// archive so attachment-only messages are included too.
fn raw_json_by_body(storage: &Storage, wanted: &str) -> String {
    use vault_core::query::SearchQuery;
    let page = storage
        .search_page(&SearchQuery {
            limit: 100,
            ..SearchQuery::default()
        })
        .unwrap();
    let hit = page
        .hits
        .iter()
        .find(|h| h.message.body == wanted)
        .unwrap_or_else(|| panic!("message with body {wanted:?} not stored"));
    hit.message.raw_json.clone()
}
