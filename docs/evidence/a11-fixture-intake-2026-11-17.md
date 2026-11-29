# A11 fixture intake — 2026-11-17

Status: **prerequisite intake record; no application changes implemented by this document**.
The gate it recorded changed on 2026-11-19 — see the
[addendum](#addendum--2026-11-19-decision-and-the-google-chat-child-2026-11-29)
at the end.

The slice intended for this run: a Takeout Google Chat provider module and
content probes so a real Takeout Google Chat JSON export imports through the
existing bounded flow, with golden fixtures mirroring the real export's layout
and file names and synthetic content only, plus a focused golden ingest test
(preview, commit, stable identity keys, idempotent re-import, missing-media
receipt). Skype and Slack stay blocked scope records.

## Prerequisite intake result

The run's precondition was a user-attached **structure kit** before start:

1. a file listing of the exported Takeout **Mail** and **Google Chat** folders
   (names and sizes),
2. one **redacted Chat conversation JSON** (keys and nesting intact, values
   blanked),
3. the first lines of one **`.mbox` sample** with senders and bodies redacted.

The kit was searched for and **not found**:

| Where checked | Result |
| --- | --- |
| This task's SuperPlane artifacts | Only the run's `plan.md` spec; no attachment |
| Repository tree and full git history (`main`, all refs, stashes) | No Takeout/Google Chat fixture kit; grep for takeout/google chat/hangouts finds only the plan/evidence prose |
| Remote branches (`gh api …/branches`) | Branches exist for A0–A9 slices; none carries an A11 kit |
| GitHub issues and pull requests (`gh issue list --state all`, `gh pr list --state all`) | 68 issues, highest #189; no A11 issue, no kit attached anywhere |
| Runner filesystem (`/tmp`, `$HOME`, task scratch) | Automation files only; no export listing or redacted sample |

## Stop decision

The slice spec's own rule governs: derive the Chat JSON schema from the
attached sample, and when the real structure is not available, stop after
fixture intake and re-plan instead of guessing. This is the same constraint the
plan records at §10/§13 — adapters land only with representative fixtures
("add source only with representative fixtures and a tested preservation
path"), and the A11 ticket body says "no code until fixtures exist". Writing a
Google Chat parser from a schema reconstructed from memory would be exactly the
guess the block exists to prevent, and golden fixtures could not truthfully
claim to mirror an export layout nobody inspected.

Consequences for this run:

- **No adapter code, no fixtures committed.** No Skype, Slack, Mail, MBOX, EML,
  or ZIP behavior changed; the working tree differs from `main` only by this
  record.
- **The A11 tracker issue now exists** — [#229](https://github.com/acailic/mailchat-vault/issues/229) —
  and names the three provider children —
  Takeout, Skype, Slack — each with status, prerequisite, and done-when checks,
  so the follow-up starts from a recorded scope instead of a reopened
  investigation. Takeout is recorded as blocked on the same missing kit (the
  intended first-slice scope is preserved in its body for when the kit lands).

## What unblocks the Takeout child

Re-attach the structure kit exactly as specified — folder listing with names
and sizes, one redacted Chat conversation JSON with keys and nesting intact
(values blanked), and the first lines of one `.mbox` sample with senders and
bodies redacted. Raw export bytes are never needed or wanted in the repository;
fixtures will be synthetic (real layout and names, invented bodies) per
[CONTRIBUTING](../CONTRIBUTING.md). If the sample turns out to be an HTML-only
export or a shape the bounded JSON walkers cannot stream, the follow-up stops
after intake again and re-plans rather than guessing.

## Validation of this deliverable

Documentation-only change. Tier-A suites were run on this branch to confirm the
untouched baseline (`npm run check`, `npm test`, `cargo test -p vault-core`);
exact counts are recorded in the pull request's local-verification block. The
A11 issue body was verified with `gh issue view` after creation. No
application behavior, performance target, or provider integration was newly
proven by this record.

---

## Addendum — 2026-11-19 decision and the Google Chat child (2026-11-29)

**The gate changed.** The 2026-11-19 decision on
[#229](https://github.com/acailic/mailchat-vault/issues/229) replaces the
wait-for-a-real-export gate with **synthetic fixtures per format**: adapters
land now against invented fixtures that carry only a format's shape, and real
sanitized exports become optional hardening follow-ups instead of blockers.
The decision names the three shapes: Google Chat (Takeout) rides a standard
`.mbox`; the Skype and Slack JSON export shapes are publicly documented
(Slack: `messages` arrays with `ts`/`user`/`text` blocks; Skype: export
`.json` with conversation threads).

**What this slice landed** (the Google Chat child, one provider per ticket
per the issue's split rule):

- `crates/vault-core/src/google_chat.rs` — the provider module: a byte probe,
  a streamed-reader probe, the conversation-folder walk, and the
  `StreamSource`, following the `signal.rs`/`messenger.rs` per-provider
  pattern. Messages parse through the shared mbox engine (`mbox.rs`); the
  module adds no mbox parsing of its own.
- The synthetic format the fixture pins (invented, per the decision — it is
  **not** a claim about what Takeout actually writes): a `Google
  Chat/Groups/` tree of conversation folders (`DM_<id>`, `Space_<id>` —
  folder names mirroring the publicly documented Takeout Google Chat layout
  as processed by community tooling), one `messages.mbox` per conversation
  (standard mbox, one RFC 5322 message per chat message), each message
  addressed `To: <conversation>@chat.google.com` (the conversation identity
  the Signal-style dedup keys on), and attachment references as
  `X-Google-Chat-Attachment` headers naming files in the conversation
  folder.
- `ChatFormat::GoogleChat` wired through `detect_chat_format`,
  `detect_chat_format_reader`, `resolve_export_file` (the picked-directory
  case), `resolve_stream_source`, and the media pass in `chat_export.rs`;
  `MediaKind::GoogleChat` in `bounded.rs`/`media.rs`; preview support in
  `preview.rs`. A generic `.mbox` picked directly still routes to the mail
  importer — the preview's mbox sniff is unchanged, and no Mail/MBOX/EML/ZIP
  behavior changed.
- Golden fixture: `tests/e2e/fixtures/google-chat-takeout/Google
  Chat/Groups/{DM_12345,Space_67890}/…` — two threads, invented senders,
  bodies, timestamps; one present attachment and one referenced-but-absent
  attachment. Golden ingest test:
  `crates/vault-core/tests/google_chat_ingest.rs` (detection, preview,
  bounded commit with stable identity keys, idempotent re-import,
  renamed-re-export dedup, missing-media receipt, searchability, and an
  import of the committed fixture tree itself). All fixture content is
  synthetic per [CONTRIBUTING](../CONTRIBUTING.md).

**Representativeness limit.** Nothing here was verified against a real
Google Chat Takeout export — the structure kit this record stopped on is
still not attached. Real-export verification (including the real
`messages.json`/`group_info.json` layout community tooling documents, which
the mbox decision deliberately does not parse, and `Hangouts.json`) is a
follow-up, tracked with the Skype and Slack children in the #229 comment
below. Whole-Takeout-ZIP ingestion stays out of scope; users extract or
select the Chat export directly.

**What unblocks Skype and Slack** is unchanged: a real Skype export archive
already downloaded by the user (the export window has expired — no shutdown
urgency), and a Slack workspace export the role/plan permits plus
documentation of what it omits. Each gets its own ticket at split time.
