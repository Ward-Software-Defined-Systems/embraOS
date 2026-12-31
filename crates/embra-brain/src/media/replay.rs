//! Session history → neutral IR, with the inline-image ceiling.
//!
//! Policy (William, 2026-08-20): operator attachments replay INLINE as
//! base64 on every request — no third-party file store, no horizon. The
//! ceiling is the safety rail on the provider's request cap (32 MB on
//! Anthropic, 20 MB on Gemini), not a policy of its own: newest-first, at
//! most [`MEDIA_HISTORY_MAX_IMAGES`] images and the provider's byte budget
//! (`super::history_image_bytes_for`) stay inline; anything
//! past it (or whose file is gone) degrades to a text placeholder that
//! names the path, so the model can `image_view` it on demand. Aging is
//! monotonic by turn distance, so each image crosses the boundary once —
//! one prompt-cache miss per aging event, never per turn.
//!
//! Text attachments replay the same way under their own ceiling,
//! [`TEXT_HISTORY_MAX_BYTES`], counting what goes inline (at most
//! [`TEXT_INLINE_MAX`] per file): a file inside it is rendered as on the
//! turn it arrived, from what that turn showed of it and saved
//! (`AttachmentRef::text`), and nothing is read at its path; one past it
//! becomes a placeholder that names `file_read`. For a turn saved without
//! its files' text, by an earlier release, the file is read where it
//! stands, through the read jail, and one that is gone or refused becomes
//! the placeholder. A document's ref replays as the block it rode in on,
//! rendered from the ref alone: no file is read and no reader runs, and the
//! block is outside the text ceiling (it holds none of the document's text).
//!
//! Assistant turns never get image blocks (the APIs reject them); their
//! refs are display/transcript state only.
//!
//! A turn that ran tools is read back as the messages its own requests
//! carried, model call by model call and answer by answer
//! (`sessions::steps`), not as its joined text: one stored message is then
//! several here.

use crate::brain::{AttachmentRef, Message};
use crate::provider::ir::{ApiMessage, Block, ImageData};
use crate::sessions::steps;

use super::store::{to_image_data, MediaStore};
use super::text::{self, FILE_ONLY_PLACEHOLDER, TEXT_HISTORY_MAX_BYTES, TEXT_INLINE_MAX, TextUpload};
use super::{MEDIA_HISTORY_MAX_IMAGES, MEDIA_INLINE_MAX};

/// Text a user turn gets when the operator sent images with no words.
/// Keeps every provider on the non-empty-text path (cache breakpoints,
/// enrichment gate, parts arrays all assume a text block exists).
pub const IMAGE_ONLY_PLACEHOLDER: &str = "(see attached image)";

/// Text-only history conversion — the pre-media shape, kept as the fast
/// path so sessions without attachments are untouched.
pub fn legacy_message_to_api(m: &Message) -> ApiMessage {
    let block = Block::Text(match (m.role.as_str(), &m.sent) {
        ("user", Some(sent)) => model_text(&sent.before, "", &sent.after),
        _ => m.content.clone(),
    });
    match m.role.as_str() {
        "user" => ApiMessage::User { content: vec![block] },
        _ => ApiMessage::Assistant { content: vec![block] },
    }
}

pub fn not_inlined_placeholder(r: &AttachmentRef) -> String {
    format!(
        "[image: {} ({}×{}) — not inlined; path {}; use image_view to see it]",
        r.name, r.width, r.height, r.path
    )
}

pub fn not_inlined_file_placeholder(r: &AttachmentRef) -> String {
    format!(
        "[file: {} ({} KB) — not inlined; path {}; use file_read to read it]",
        r.name,
        r.bytes / 1024,
        r.path
    )
}

/// The file a ref names, as its turn named it.
fn upload_of(r: &AttachmentRef) -> TextUpload {
    TextUpload { name: r.name.clone(), path: std::path::PathBuf::from(&r.path), bytes: r.bytes, media_type: r.media_type.clone() }
}

/// What an image ref costs inline: its size, capped at what a model gets of
/// one (`MediaStore::get_for_a_model`).
fn inline_image_cost(r: &AttachmentRef) -> u64 {
    r.bytes.min(MEDIA_INLINE_MAX as u64)
}

/// What a text ref costs inline: its size, capped at what a turn shows.
fn inline_text_cost(r: &AttachmentRef) -> u64 {
    r.bytes.min(TEXT_INLINE_MAX as u64)
}

/// A user message's text as the model is sent it: what stands before the
/// turn's attached files and the files, each on a line of its own where
/// it is there, then what stands after them, always. The turn that is sent
/// and every later reading of it (`history_to_api`) are joined here, so a
/// turn reads back as it was sent, files and all, while they are inlined.
pub fn model_text(before: &str, files_block: &str, after: &str) -> String {
    let mut parts: Vec<&str> = [before, files_block].into_iter().filter(|part| !part.is_empty()).collect();
    parts.push(after);
    parts.join("\n")
}

/// Put the reasoning a turn kept back in front of its answer, for a model
/// whose chat template writes the reasoning of earlier turns into its prompt
/// (`openai_compat::keeps_reasoning`; the caller asks that). `api` is
/// [`history_to_api`]'s list for `history`: one message for a stored one,
/// or as many as the turn has steps (`sessions::steps`), each model call
/// of which gets its own reasoning back, as the turn's requests carried
/// it. A turn that kept none is left as it is, and so is every operator's
/// turn.
pub fn put_back_reasoning(api: &mut [ApiMessage], history: &[Message]) {
    debug_assert_eq!(api.len(), history.iter().map(steps::messages_of).sum::<usize>(), "the list is the history's, message for message and step for step");
    let mut rest = api;
    for stored in history {
        let Some((own, later)) = std::mem::take(&mut rest).split_at_mut_checked(steps::messages_of(stored)) else { return };
        rest = later;
        if let Some(saved) = steps::read_as(stored) {
            for (message, step) in own.iter_mut().zip(saved) {
                if let (ApiMessage::Assistant { content }, Some(reasoning)) = (message, steps::reasoning_of_step(step)) {
                    content.insert(0, reasoning);
                }
            }
            continue;
        }
        let ([ApiMessage::Assistant { content }], Some(reasoning)) = (own, stored.reasoning.as_deref()) else { continue };
        if stored.role == "assistant" && !reasoning.trim().is_empty() {
            content.insert(0, crate::provider::openai_compat::conv::reasoning_block(reasoning));
        }
    }
}

/// A stored message as the model reads it: a turn that ran tools as the
/// messages its requests carried (`sessions::steps`), every other as one.
fn message_to_api(m: &Message) -> Vec<ApiMessage> {
    match steps::read_as(m) {
        Some(saved) => steps::to_api(saved),
        None => vec![legacy_message_to_api(m)],
    }
}

/// Convert persisted history to IR, loading inline images from the store
/// under the ceiling: [`MEDIA_HISTORY_MAX_IMAGES`] images and
/// `image_bytes_max` raw bytes, the budget of the turn's provider.
pub async fn history_to_api(
    store: &MediaStore,
    history: &[Message],
    image_bytes_max: u64,
) -> Vec<ApiMessage> {
    if history.iter().all(|m| m.attachments.is_none()) {
        return history.iter().flat_map(message_to_api).collect();
    }
    // Budget pass: newest user turn first, refs in turn order. Images and
    // text files each have their own ceiling.
    let mut inline: Vec<Vec<bool>> = history
        .iter()
        .map(|m: &Message| vec![false; m.attachment_refs().len()])
        .collect();
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut text_bytes = 0u64;
    for (ti, m) in history.iter().enumerate().rev() {
        if m.role != "user" {
            continue;
        }
        for (ri, r) in m.attachment_refs().iter().enumerate() {
            if r.is_image() {
                if count < MEDIA_HISTORY_MAX_IMAGES && bytes + inline_image_cost(r) <= image_bytes_max {
                    inline[ti][ri] = true;
                    count += 1;
                    bytes += inline_image_cost(r);
                }
            } else if super::documents::is_document_media_type(&r.media_type) {
                inline[ti][ri] = true;
            } else if text_bytes + inline_text_cost(r) <= TEXT_HISTORY_MAX_BYTES {
                inline[ti][ri] = true;
                text_bytes += inline_text_cost(r);
            }
        }
    }

    let mut out = Vec::with_capacity(history.len());
    for (ti, m) in history.iter().enumerate() {
        if m.role != "user" || m.attachments.is_none() {
            out.extend(message_to_api(m));
            continue;
        }
        let mut images: Vec<ImageData> = Vec::new();
        let mut files: Vec<(TextUpload, String)> = Vec::new();
        let mut placeholders: Vec<String> = Vec::new();
        let mut has_image_ref = false;
        for (ri, r) in m.attachment_refs().iter().enumerate() {
            if !r.is_image() {
                if super::documents::is_document_media_type(&r.media_type) {
                    files.push((upload_of(r), String::new()));
                    continue;
                }
                if inline[ti][ri] {
                    if let Some(shown) = &r.text {
                        files.push((upload_of(r), shown.clone()));
                        continue;
                    }
                    match text::read_text_file(std::path::Path::new(&r.path)).await {
                        // By the name its turn gave it, with the size it has.
                        Ok((upload, text)) => files.push((TextUpload { bytes: upload.bytes, ..upload_of(r) }, text)),
                        Err(e) => {
                            tracing::warn!(target: "media", path = %r.path, error = %e, "history text file not loadable; placeholder");
                            placeholders.push(not_inlined_file_placeholder(r));
                        }
                    }
                } else {
                    placeholders.push(not_inlined_file_placeholder(r));
                }
                continue;
            }
            has_image_ref = true;
            if inline[ti][ri] {
                match store.get_for_a_model(&r.id).await {
                    Ok((meta, copy)) => images.push(to_image_data(&meta, &copy)),
                    Err(e) => {
                        tracing::warn!(target: "media", id = %r.id, error = %e, "history image not loadable; placeholder");
                        placeholders.push(not_inlined_placeholder(r));
                    }
                }
            } else {
                placeholders.push(not_inlined_placeholder(r));
            }
        }
        let files_block = text::render_attached_files(&files);
        let mut text = match &m.sent {
            // As it was sent: the files between the two parts, where they
            // stood, and what is no longer inlined named after them.
            Some(sent) => model_text(&sent.before, &files_block, &sent.after),
            None if !m.content.trim().is_empty() => m.content.clone(),
            None if has_image_ref => IMAGE_ONLY_PLACEHOLDER.to_string(),
            None => FILE_ONLY_PLACEHOLDER.to_string(),
        };
        for p in placeholders {
            text.push('\n');
            text.push_str(&p);
        }
        // A turn saved before the sent text: the files ahead of the words,
        // in the one text block.
        if m.sent.is_none() && !files_block.is_empty() {
            text = format!("{files_block}\n{text}");
        }
        out.push(if images.is_empty() {
            ApiMessage::user_text(text)
        } else {
            ApiMessage::user_with_images(images, text)
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ingest::{self, tests::png_fixture};
    use crate::media::store::{to_attachment_ref, MediaOrigin};
    use crate::media::{history_image_bytes_for, MEDIA_HISTORY_MAX_BYTES};
    use crate::provider::ProviderKind;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("embra-replay-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&p).unwrap();
            TempDir(std::fs::canonicalize(&p).unwrap())
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn stored(store: &MediaStore, w: u32) -> AttachmentRef {
        let n = ingest::normalize_blocking(png_fixture(w, 2)).unwrap();
        let meta = store.put(MediaOrigin::Attached, &format!("img{w}.png"), "s", n).await.unwrap();
        to_attachment_ref(&meta, store.dir())
    }

    fn count_images(msg: &ApiMessage) -> usize {
        msg.content().iter().filter(|b| matches!(b, Block::Image(_))).count()
    }

    /// A turn's kept reasoning stands in front of its answer, and nowhere
    /// else: no operator's turn gets one, a turn that kept none stays one
    /// text block, and the list is as long as it was. On the wire that is
    /// the assistant message's reasoning, which goes to a native model's
    /// server as `reasoning_content` (`native::messages`, guard
    /// `an_earlier_steps_reasoning_goes_back_under_the_name_the_server_reads`).
    #[tokio::test]
    async fn the_reasoning_a_turn_kept_goes_back_in_front_of_its_answer() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let mut odd = Message::user("and a user's turn with the field, which nothing writes");
        odd.reasoning = Some("never sent".into());
        let history = vec![
            Message::user("Choose a number."),
            Message::assistant("I have chosen one.").with_reasoning(Some("I pick 7391.".into())),
            Message::user("And again."),
            Message::assistant("Done."),
            odd,
        ];
        let plain = history_to_api(&store, &history, MEDIA_HISTORY_MAX_BYTES).await;
        let mut kept = plain.clone();
        put_back_reasoning(&mut kept, &history);
        assert_eq!(kept.len(), plain.len());
        let ApiMessage::Assistant { content } = &kept[1] else { panic!("an assistant turn") };
        assert_eq!(content.len(), 2, "{content:?}");
        assert_eq!(crate::provider::openai_compat::conv::reasoning_of(content).as_deref(), Some("I pick 7391."));
        assert!(matches!(&content[1], Block::Text(t) if t == "I have chosen one."), "the answer after it: {content:?}");
        for at in [0, 2, 3, 4] {
            assert_eq!(format!("{:?}", kept[at]), format!("{:?}", plain[at]), "message {at} is as it was");
        }
        let wire = serde_json::to_value(crate::provider::openai_compat::conv::ir_messages_to_wire(&kept).unwrap()).unwrap();
        assert_eq!(wire[1]["reasoning"], "I pick 7391.", "{wire}");
        assert_eq!(wire[1]["content"], "I have chosen one.");
        assert!(wire[3].get("reasoning").is_none() && wire[3].get("reasoning_content").is_none(), "{wire}");
    }

    /// A turn saved with its steps reads back as the messages they were,
    /// and each model call gets its own reasoning back, where it kept one.
    /// The turns around it read as before: an operator's message is one
    /// message, a turn that ran no tool is its text with its joined
    /// reasoning in front. With an attachment in the history, the same.
    #[tokio::test]
    async fn a_turn_with_steps_reads_back_as_them_with_each_calls_reasoning() {
        use crate::brain::{ModelStep, Part, Step, ToolAnswer};
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let steps = vec![
            Step::Model(ModelStep { reasoning: Some("Read first.".into()), parts: vec![Part::Text("Reading.".into()), Part::Call { id: "call_r1".into(), name: "file_read".into(), args: serde_json::json!({"path": "/embra/workspace/a"}) }] }),
            Step::Tools(vec![ToolAnswer { id: "call_r1".into(), content: "alpha".into(), is_error: false }]),
            Step::Model(ModelStep { reasoning: None, parts: vec![Part::Text("It says alpha.".into())] }),
        ];
        let history = vec![
            Message::user("what does a say?"),
            Message::assistant("Reading.\n\nIt says alpha.").with_steps(Some(steps)),
            Message::user("and twice?"),
            Message::assistant("alpha alpha").with_reasoning(Some("Twice the word.".into())),
        ];
        let shape = |api: &[ApiMessage]| -> Vec<String> {
            api.iter()
                .map(|message| {
                    let role = if matches!(message, ApiMessage::User { .. }) { "user" } else { "assistant" };
                    let blocks: Vec<&str> = message
                        .content()
                        .iter()
                        .map(|block| match block {
                            Block::Text(_) => "text",
                            Block::ToolCall { .. } => "call",
                            Block::ToolResult { .. } => "answer",
                            Block::ProviderOpaque(_) => "reasoning",
                            Block::Image(_) => "image",
                        })
                        .collect();
                    format!("{role}: {}", blocks.join(" "))
                })
                .collect()
        };
        let plain = history_to_api(&store, &history, MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(shape(&plain), ["user: text", "assistant: text call", "user: answer", "assistant: text", "user: text", "assistant: text"]);
        let mut kept = plain.clone();
        put_back_reasoning(&mut kept, &history);
        assert_eq!(shape(&kept), ["user: text", "assistant: reasoning text call", "user: answer", "assistant: text", "user: text", "assistant: reasoning text"]);
        let said = |message: &ApiMessage| crate::provider::openai_compat::conv::reasoning_of(message.content());
        assert_eq!(said(&kept[1]).as_deref(), Some("Read first."));
        assert_eq!(said(&kept[5]).as_deref(), Some("Twice the word."), "the turn after it gets its own, not a neighbour's");

        let mut with_a_file = history.clone();
        with_a_file[2] = Message::user_with_attachments("and twice?", vec![stored(&store, 4).await]);
        let slow = history_to_api(&store, &with_a_file, MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(shape(&slow), ["user: text", "assistant: text call", "user: answer", "assistant: text", "user: image text", "assistant: text"]);
    }

    #[tokio::test]
    async fn history_to_api_text_only_is_identical_to_legacy() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let history = vec![Message::user("hi"), Message::assistant("hello")];
        let out = history_to_api(&store, &history, MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], ApiMessage::User { content } if matches!(&content[0], Block::Text(t) if t == "hi")));
        assert!(matches!(&out[1], ApiMessage::Assistant { content } if matches!(&content[0], Block::Text(t) if t == "hello")));
    }

    #[tokio::test]
    async fn history_to_api_attaches_user_images_and_never_assistant_images() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let a = stored(&store, 3).await;
        let g = stored(&store, 4).await;
        let history = vec![
            Message::user_with_attachments("what is this", vec![a.clone()]),
            Message::assistant_with_attachments("a picture; I generated one too", vec![g]),
            Message::user(""),
        ];
        let out = history_to_api(&store, &history, MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(count_images(&out[0]), 1);
        assert!(matches!(&out[0].content()[0], Block::Image(img) if img.name == "img3.png"));
        assert!(matches!(&out[0].content()[1], Block::Text(t) if t == "what is this"));
        assert_eq!(count_images(&out[1]), 0, "assistant refs are display-only");
        assert_eq!(out[1].content().len(), 1);
    }

    #[tokio::test]
    async fn history_to_api_image_only_turn_gets_placeholder_text() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let a = stored(&store, 3).await;
        let out = history_to_api(&store, &[Message::user_with_attachments("", vec![a])], MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(count_images(&out[0]), 1);
        assert!(matches!(out[0].content().last(), Some(Block::Text(t)) if t == IMAGE_ONLY_PLACEHOLDER));
    }

    #[tokio::test]
    async fn history_to_api_missing_file_becomes_placeholder() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let mut a = stored(&store, 3).await;
        std::fs::remove_file(&a.path).unwrap();
        a.name = "gone.png".into();
        let out = history_to_api(&store, &[Message::user_with_attachments("look", vec![a])], MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(count_images(&out[0]), 0);
        let Block::Text(t) = &out[0].content()[0] else { panic!() };
        assert!(t.starts_with("look\n[image: gone.png (3×2) — not inlined; path "), "{t}");
        assert!(t.ends_with("use image_view to see it]"));
    }

    #[tokio::test]
    async fn history_to_api_over_budget_becomes_placeholder_newest_first() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        // Build MAX+2 single-image user turns; the two OLDEST must age out.
        let mut history = Vec::new();
        for i in 0..(MEDIA_HISTORY_MAX_IMAGES + 2) {
            let r = stored(&store, 3 + i as u32).await;
            history.push(Message::user_with_attachments(format!("turn {i}"), vec![r]));
            history.push(Message::assistant("ok"));
        }
        let out = history_to_api(&store, &history, MEDIA_HISTORY_MAX_BYTES).await;
        let user_msgs: Vec<&ApiMessage> = out.iter().step_by(2).collect();
        assert_eq!(count_images(user_msgs[0]), 0, "oldest aged out");
        assert_eq!(count_images(user_msgs[1]), 0, "second oldest aged out");
        for m in &user_msgs[2..] {
            assert_eq!(count_images(m), 1);
        }
        assert!(matches!(user_msgs[0].content().last(), Some(Block::Text(t)) if t.contains("not inlined")));
        // Byte ceiling: an image counts as what a model gets of it, which is
        // never more than the size of an inline one.
        let mut big = stored(&store, 3).await;
        big.bytes = MEDIA_HISTORY_MAX_BYTES + 1;
        for (budget, inlined) in [(MEDIA_INLINE_MAX as u64, 1), (MEDIA_INLINE_MAX as u64 - 1, 0)] {
            let out = history_to_api(&store, &[Message::user_with_attachments("x", vec![big.clone()])], budget).await;
            assert_eq!(count_images(&out[0]), inlined);
        }
    }

    /// Gemini's budget is lower (its 20 MB request cap): with every image
    /// as large as an inline image may be, it keeps eight of nine, newest
    /// first, where the others keep all nine.
    #[tokio::test]
    async fn gemini_replays_fewer_image_bytes_newest_first() {
        let dir = TempDir::new();
        let store = MediaStore::at(&dir.0);
        let mut history = Vec::new();
        for i in 0..9u32 {
            let mut r = stored(&store, 3 + i).await;
            r.bytes = MEDIA_INLINE_MAX as u64;
            history.push(Message::user_with_attachments(format!("turn {i}"), vec![r]));
            history.push(Message::assistant("ok"));
        }
        let images = |out: &[ApiMessage]| out.iter().map(count_images).sum::<usize>();
        let anthropic =
            history_to_api(&store, &history, history_image_bytes_for(ProviderKind::Anthropic)).await;
        assert_eq!(images(&anthropic), 9);
        let gemini =
            history_to_api(&store, &history, history_image_bytes_for(ProviderKind::Gemini)).await;
        assert_eq!(images(&gemini), 8);
        assert_eq!(count_images(&gemini[0]), 0, "the oldest ages out first");
    }

    #[tokio::test]
    async fn history_to_api_a_text_ref_never_becomes_an_image_block() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let text_ref = AttachmentRef {
            id: String::new(),
            name: "notes.md".into(),
            media_type: "text/markdown".into(),
            width: 0,
            height: 0,
            bytes: 12,
            path: "/embra/workspace/uploads/notes.md".into(),
            text: None,
        };
        let out = history_to_api(&store, &[Message::user_with_attachments("read it", vec![text_ref])], MEDIA_HISTORY_MAX_BYTES).await;
        assert_eq!(count_images(&out[0]), 0);
        let text = user_text(&out[0]);
        assert!(text.contains("read it"), "{text}");
        assert!(!text.contains("image_view"), "{text}");
    }

    fn user_text(m: &ApiMessage) -> String {
        match m {
            ApiMessage::User { content } => content
                .iter()
                .filter_map(|b| match b {
                    Block::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("|"),
            other => panic!("expected a user message, got {other:?}"),
        }
    }

    fn text_ref_at(dir: &std::path::Path, name: &str, text: &str, claimed_bytes: u64) -> AttachmentRef {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        AttachmentRef {
            id: String::new(),
            name: name.to_string(),
            media_type: "text/markdown".into(),
            width: 0,
            height: 0,
            bytes: claimed_bytes,
            path: path.display().to_string(),
            text: None,
        }
    }

    #[tokio::test]
    async fn history_to_api_inlines_text_attachments_newest_first_under_the_byte_budget() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        // Six files that each cost the per-file cap inline: five fit the
        // 256 KiB ceiling, the oldest does not.
        let claimed = (TEXT_INLINE_MAX as u64) * 2;
        let history: Vec<Message> = (0..6)
            .flat_map(|i| {
                let r = text_ref_at(&tmp.0, &format!("f{i}.md"), &format!("text {i}"), claimed);
                [
                    Message::user_with_attachments(format!("turn {i}"), vec![r]),
                    Message::assistant("ok"),
                ]
            })
            .collect();
        let out = history_to_api(&store, &history, MEDIA_HISTORY_MAX_BYTES).await;
        let oldest = user_text(&out[0]);
        assert!(oldest.contains("[file: f0.md (96 KB) — not inlined; path "), "{oldest}");
        assert!(oldest.contains("use file_read to read it]"), "{oldest}");
        assert!(!oldest.contains("<attached_file"), "{oldest}");
        assert!(oldest.contains("turn 0"), "{oldest}");
        for i in 1..6 {
            let t = user_text(&out[i * 2]);
            assert!(t.contains(&format!("<attached_file name=\"f{i}.md\"")), "{t}");
            assert!(t.contains(&format!(">\ntext {i}\n</attached_file>")), "{t}");
            assert!(t.ends_with(&format!("turn {i}")), "{t}");
            assert_eq!(count_images(&out[i * 2]), 0);
        }
        // Assistant turns stay as they were.
        assert_eq!(user_text_or_assistant(&out[1]), "ok");
    }

    fn user_text_or_assistant(m: &ApiMessage) -> String {
        match m {
            ApiMessage::Assistant { content } => content
                .iter()
                .filter_map(|b| match b {
                    Block::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("|"),
            other => user_text(other),
        }
    }

    /// A document's ref replays as the block it rode in on, from the ref
    /// alone: the file is not read (here it does not exist), no reader runs,
    /// and the block, which holds none of the document's text, is outside
    /// the text ceiling.
    #[tokio::test]
    async fn history_to_api_replays_a_document_as_its_block_without_reading_it() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let doc = AttachmentRef {
            id: String::new(),
            name: "paper.pdf".into(),
            media_type: crate::media::documents::Format::Pdf.media_type().into(),
            width: 0,
            height: 0,
            bytes: 900 * 1024 * 1024,
            path: tmp.0.join("not-there.pdf").display().to_string(),
            text: None,
        };
        let out = history_to_api(&store, &[Message::user_with_attachments("summarize", vec![doc.clone()])], MEDIA_HISTORY_MAX_BYTES).await;
        let t = user_text(&out[0]);
        let upload = TextUpload { name: doc.name.clone(), path: doc.path.clone().into(), bytes: doc.bytes, media_type: doc.media_type.clone() };
        let block = text::render_attached_files(&[(upload, String::new())]);
        assert_eq!(t, format!("{block}\nsummarize"), "the block, as on the turn it arrived, ahead of the words");
        assert!(!t.contains("not inlined"), "{t}");
    }

    #[tokio::test]
    async fn history_to_api_a_missing_text_file_becomes_a_file_read_placeholder() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let mut r = text_ref_at(&tmp.0, "gone.md", "was here", 8);
        std::fs::remove_file(&r.path).unwrap();
        r.bytes = 2048;
        let out = history_to_api(&store, &[Message::user_with_attachments("where", vec![r])], MEDIA_HISTORY_MAX_BYTES).await;
        let t = user_text(&out[0]);
        assert!(t.starts_with("where\n[file: gone.md (2 KB) — not inlined; path "), "{t}");
        assert!(t.ends_with("; use file_read to read it]"), "{t}");
        assert!(!t.contains("<attached_file"), "{t}");
    }

    /// A turn saved with what it was sent reads back as it was sent: the
    /// part before its files, the files as the turn showed them (named by
    /// their references, whatever the file on the disk is called; one that
    /// is read again with the size it has), and the part after them, joined
    /// as the turn joined them. Without files it is the two parts; a reply
    /// and a turn saved before it read as before. A file that is not there
    /// any more is named after it, as on every turn.
    #[tokio::test]
    async fn a_turn_reads_back_as_it_was_sent_with_its_files_where_they_stood() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let mut r = text_ref_at(&tmp.0, "stored-7f3a.md", "the map", 7);
        r.name = "map.md".into();
        let sent = crate::brain::Sent { before: "<events_since_last_turn>\nnone\n</events_since_last_turn>".into(), after: "<retrieved_context>x</retrieved_context>\n\nread it".into() };
        let turn = Message::user_with_attachments("read it", vec![r.clone()]).with_sent(Some(sent.clone()));
        let out = history_to_api(&store, &[turn.clone(), Message::assistant("Read.")], MEDIA_HISTORY_MAX_BYTES).await;
        let upload = TextUpload { name: "map.md".into(), path: std::path::PathBuf::from(&r.path), bytes: 7, media_type: "text/markdown".into() };
        let as_sent = model_text(&sent.before, &text::render_attached_files(&[(upload, "the map".to_string())]), &sent.after);
        assert_eq!(user_text(&out[0]), as_sent);
        assert!(as_sent.contains("<attached_file name=\"map.md\"") && as_sent.ends_with("read it"));
        assert!(matches!(&out[1], ApiMessage::Assistant { .. }));
        let words = Message::user("hello there").with_sent(Some(crate::brain::Sent { before: String::new(), after: "<retrieved_context>y</retrieved_context>\n\nhello there".into() }));
        assert_eq!(user_text(&history_to_api(&store, &[words], MEDIA_HISTORY_MAX_BYTES).await[0]), "<retrieved_context>y</retrieved_context>\n\nhello there");
        assert_eq!(user_text(&history_to_api(&store, &[Message::user("hello there")], MEDIA_HISTORY_MAX_BYTES).await[0]), "hello there");
        // A file that is gone is named, not shown: the turn's text is what it was otherwise.
        let mut gone = turn;
        gone.attachments.as_mut().unwrap()[0].bytes = 4 << 20;
        std::fs::remove_file(&r.path).unwrap();
        let t = user_text(&history_to_api(&store, &[gone], MEDIA_HISTORY_MAX_BYTES).await[0]);
        assert!(t.starts_with(&format!("{}\n{}\n[file: map.md (4096 KB) — not inlined", sent.before, sent.after)), "{t}");
    }

    /// What a turn showed of a text file is read from the turn: its block is
    /// the one it was sent with, to the byte, whatever stands at the file's
    /// path by then: other text, nothing, or a link to a file the model's
    /// readers do not reach. A file over the inline cap keeps its note with
    /// the size it had.
    #[tokio::test]
    async fn a_text_file_reads_back_from_its_turn_whatever_stands_at_its_path() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let long = "日本語".repeat(TEXT_INLINE_MAX / 9 + 100);
        for (name, content) in [("map.md", "the map"), ("long.md", long.as_str()), ("empty.md", "")] {
            let path = tmp.0.join(name);
            std::fs::write(&path, content).unwrap();
            let read = text::read_attached(&path).await.unwrap();
            let refs = text::refs_to_save(&[text::to_attachment_ref(&read.0)], std::slice::from_ref(&read));
            assert!(refs[0].text.as_deref().is_some_and(|kept| kept.len() <= TEXT_INLINE_MAX && content.starts_with(kept)), "{name}: what the turn shows, and no more of it");
            let sent = crate::brain::Sent { before: String::new(), after: "read it".into() };
            let as_sent = model_text("", &text::render_attached_files(std::slice::from_ref(&read)), &sent.after);
            let turn = Message::user_with_attachments("read it", refs).with_sent(Some(sent));
            // As the database gives it back.
            let turn: Message = serde_json::from_value(serde_json::to_value(&turn).unwrap()).unwrap();
            for by_then in ["other text", "nothing", "a link"] {
                let _ = std::fs::remove_file(&path);
                match by_then {
                    "other text" => std::fs::write(&path, "another map").unwrap(),
                    "a link" => std::os::unix::fs::symlink("/proc/self/status", &path).unwrap(),
                    _ => {}
                }
                let out = history_to_api(&store, std::slice::from_ref(&turn), MEDIA_HISTORY_MAX_BYTES).await;
                assert_eq!(user_text(&out[0]), as_sent, "{name}, {by_then}");
            }
        }
    }

    /// A turn saved without its file's text has the file read where it
    /// stands, under the name its reference has, and never from a place the
    /// model's readers do not reach: a link put there is named, not read.
    #[tokio::test]
    async fn an_older_turns_file_is_read_where_it_stands_and_a_link_to_a_refused_place_is_not() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let mut r = text_ref_at(&tmp.0, "stored-7f3a.md", "the map", 7);
        r.name = "map.md".into();
        let sent = crate::brain::Sent { before: String::new(), after: "read it".into() };
        for turn in [Message::user_with_attachments("read it", vec![r.clone()]), Message::user_with_attachments("read it", vec![r.clone()]).with_sent(Some(sent))] {
            std::fs::write(&r.path, "the map").unwrap();
            let t = user_text(&history_to_api(&store, std::slice::from_ref(&turn), MEDIA_HISTORY_MAX_BYTES).await[0]);
            assert!(t.contains("<attached_file name=\"map.md\"") && t.contains(">\nthe map\n</attached_file>"), "{t}");
            // It grew since: the block says the size it has, and shows it whole.
            std::fs::write(&r.path, "the map, drawn again").unwrap();
            let t = user_text(&history_to_api(&store, std::slice::from_ref(&turn), MEDIA_HISTORY_MAX_BYTES).await[0]);
            assert!(t.contains("bytes=20 ") && t.contains(">\nthe map, drawn again\n</attached_file>"), "{t}");
            std::fs::remove_file(&r.path).unwrap();
            std::os::unix::fs::symlink("/proc/self/status", &r.path).unwrap();
            let t = user_text(&history_to_api(&store, std::slice::from_ref(&turn), MEDIA_HISTORY_MAX_BYTES).await[0]);
            assert!(t.starts_with("read it\n[file: map.md (0 KB) — not inlined; path ") && !t.contains("Name:"), "{t}");
            std::fs::remove_file(&r.path).unwrap();
        }
    }

    /// The join: what stands before the files and the files each where they
    /// are there, then what stands after them, always.
    #[test]
    fn a_messages_parts_are_joined_as_the_turn_joined_them() {
        assert_eq!(model_text("", "", "words"), "words");
        assert_eq!(model_text("before", "", "words"), "before\nwords");
        assert_eq!(model_text("", "files", "words"), "files\nwords");
        assert_eq!(model_text("before", "files", ""), "before\nfiles\n");
    }

    #[tokio::test]
    async fn history_to_api_a_file_only_turn_gets_the_file_placeholder() {
        let tmp = TempDir::new();
        let store = MediaStore::at(&tmp.0);
        let r = text_ref_at(&tmp.0, "only.md", "just a file", 11);
        let out = history_to_api(&store, &[Message::user_with_attachments("", vec![r])], MEDIA_HISTORY_MAX_BYTES).await;
        let t = user_text(&out[0]);
        assert!(t.starts_with("The operator attached these files."), "{t}");
        assert!(t.contains("<attached_file name=\"only.md\""), "{t}");
        assert!(t.ends_with(FILE_ONLY_PLACEHOLDER), "{t}");
    }
}
