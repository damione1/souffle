//! Transcript blocks for a completed meeting's post-meeting view. Paragraph
//! boundaries come from `souffle_schema::paragraphs::group_into_paragraphs`,
//! the same grouper the Markdown export, the summary turns and the MCP
//! sidecar use, so this screen and an export of the same meeting show the
//! same paragraphs. This module adds what is specific to the screen:
//! session-break rows between recording sessions, the `mm:ss` timestamp
//! format, and the per-word clickable breakdown (`TranscriptBlock.words`,
//! SOU-223) a `FlexboxLayout` in `transcript_section.slint` renders.

use souffle_lib::engine::{Speaker, TranscriptionSegment};
use souffle_lib::transcript::MeetingRecordingSession;
use souffle_schema::paragraphs::{
    PAUSE_THRESHOLD_SECONDS, SegmentLike, group_into_paragraph_segments, group_into_paragraphs,
};

use crate::{SpeakerRole, TranscriptBlock, TranscriptWord};

/// `TranscriptBlock`'s `(has_speaker, speaker)` pair for a paragraph's lane,
/// shared by this post-meeting view and the live view (`live_transcript.rs`).
/// The display name is resolved in Slint (`SpeakerLabels.of`) so it follows
/// the UI locale; `None` (undiarized) carries no label, and its role is a
/// placeholder Slint never reads.
pub(crate) fn speaker_fields(speaker: Option<Speaker>) -> (bool, SpeakerRole) {
    match speaker {
        Some(Speaker::Me) => (true, SpeakerRole::Me),
        Some(Speaker::Them) => (true, SpeakerRole::Them),
        None => (false, SpeakerRole::Me),
    }
}

/// Port of `tokenizeTranscriptWords`/`isClickableTranscriptWord`
/// (`src/lib/utils/transcript-words.ts`) - milestone 8d. The Svelte
/// original uses a Unicode-property regex (`\p{L}\p{M}\p{N}'-`); this
/// treats `char::is_alphanumeric()` plus `'`/`-` as word characters, which
/// only differs for decomposed combining-mark sequences (`\p{M}` alone) -
/// not something ASR output produces (it's NFC-normalized), so not a real
/// gap in practice.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '\'' || c == '-'
}

/// At least 2 chars and contains a letter - excludes bare numbers and
/// single-character tokens (matches the Svelte reference exactly).
fn is_clickable_word(word: &str) -> bool {
    word.chars().count() >= 2 && word.chars().any(char::is_alphabetic)
}

/// Splits `text` into alternating runs of word-characters and everything
/// else (whitespace, punctuation), preserving order and never dropping
/// characters - `text` is exactly the concatenation of the returned pieces.
fn tokenize_words(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    let Some(&(_, first)) = chars.peek() else {
        return tokens;
    };
    let mut in_word = is_word_char(first);
    for (i, c) in chars {
        let word = is_word_char(c);
        if word != in_word {
            tokens.push(&text[start..i]);
            start = i;
            in_word = word;
        }
    }
    tokens.push(&text[start..]);
    tokens
}

/// Builds `TranscriptBlock.words` (see its doc comment). Each word-character
/// run owns the punctuation/whitespace after it so the separator cannot wrap
/// onto a new line by itself. The clickable `text` remains the exact source
/// word; only source-leading whitespace is omitted from display.
pub(crate) fn build_words(text: &str) -> Vec<TranscriptWord> {
    let mut words: Vec<TranscriptWord> = Vec::new();
    for token in tokenize_words(text) {
        if is_word_char(token.chars().next().unwrap_or(' ')) {
            words.push(TranscriptWord {
                clickable: is_clickable_word(token),
                text: token.into(),
                trailing_text: "".into(),
                provisional: false,
            });
        } else if let Some(previous) = words.last_mut() {
            previous.trailing_text = token.into();
        } else {
            let visible = token.trim_start_matches(char::is_whitespace);
            if !visible.is_empty() {
                words.push(TranscriptWord {
                    clickable: false,
                    text: visible.into(),
                    trailing_text: "".into(),
                    provisional: false,
                });
            }
        }
    }
    words
}

/// Wraps `build_words` in the `ModelRc` the generated `TranscriptBlock.words`
/// field needs - a Slint struct field of array type is always a model, never
/// a plain `Vec`, regardless of nesting.
fn transcript_words(text: &str) -> slint::ModelRc<TranscriptWord> {
    slint::ModelRc::new(slint::VecModel::from(build_words(text)))
}

/// A block of the finished transcript, with the places in the meeting of the
/// segments it shows (none for a session break).
pub struct TranscriptRow {
    pub block: TranscriptBlock,
    pub segments: Vec<usize>,
}

struct Placed<'a> {
    position: usize,
    segment: &'a TranscriptionSegment,
}

impl SegmentLike for Placed<'_> {
    fn text(&self) -> &str {
        self.segment.text()
    }
    fn start_time(&self) -> f64 {
        self.segment.start_time()
    }
    fn end_time(&self) -> f64 {
        self.segment.end_time()
    }
    fn speaker(&self) -> Option<Speaker> {
        self.segment.speaker()
    }
}

/// Groups one contiguous run of segments (already known to belong to a
/// single recording session, or none, and starting at `first` in the meeting)
/// into paragraph blocks with the shared grouper. The timestamp is
/// re-formatted as `mm:ss` (the Slint display format) rather than the
/// paragraph's own `m:ss` export form.
fn paragraph_rows(
    segments: &[TranscriptionSegment],
    first: usize,
    session_index: Option<usize>,
) -> Vec<TranscriptRow> {
    let placed: Vec<Placed> = segments
        .iter()
        .enumerate()
        .map(|(offset, segment)| Placed {
            position: first + offset,
            segment,
        })
        .collect();
    let sources = group_into_paragraph_segments(&placed, PAUSE_THRESHOLD_SECONDS);
    let paragraphs = group_into_paragraphs(&placed, PAUSE_THRESHOLD_SECONDS);
    let run_end = segments.iter().map(|s| s.end_time).fold(0.0, f64::max);
    let ends: Vec<f64> = paragraphs
        .iter()
        .skip(1)
        .map(|p| p.start_time)
        .chain(std::iter::once(run_end))
        .collect();
    paragraphs
        .into_iter()
        .zip(ends)
        .zip(sources)
        .map(|((p, end_time), source)| {
            let (has_speaker, speaker) = speaker_fields(p.speaker);
            let block = TranscriptBlock {
                can_edit: false,
                is_session_break: false,
                has_speaker,
                speaker,
                timestamp: crate::timeline::format_duration(p.start_time).into(),
                words: transcript_words(&p.text),
                text: p.text.into(),
                recording_session_index: session_index.map(|i| i as i32).unwrap_or(-1),
                start_time: p.start_time as f32,
                end_time: end_time as f32,
                end_label: "".into(),
                start_label: "".into(),
            };
            TranscriptRow {
                block,
                segments: source.iter().map(|placed| placed.position).collect(),
            }
        })
        .collect()
}

fn session_break_block() -> TranscriptBlock {
    TranscriptBlock {
        can_edit: false,
        is_session_break: true,
        has_speaker: false,
        speaker: SpeakerRole::Me,
        timestamp: "".into(),
        text: "".into(),
        words: slint::ModelRc::new(slint::VecModel::from(Vec::<TranscriptWord>::new())),
        recording_session_index: -1,
        start_time: 0.0,
        end_time: 0.0,
        end_label: "Fin de l'enregistrement pr\u{e9}c\u{e9}dent".into(),
        start_label: "Nouvelle session d'enregistrement".into(),
    }
}

fn push_range(
    rows: &mut Vec<TranscriptRow>,
    segments: &[TranscriptionSegment],
    start: usize,
    end: usize,
    session_index: Option<usize>,
    appended_any: &mut bool,
) {
    if end <= start {
        return;
    }
    if *appended_any {
        rows.push(TranscriptRow {
            block: session_break_block(),
            segments: Vec::new(),
        });
    }
    rows.extend(paragraph_rows(&segments[start..end], start, session_index));
    *appended_any = true;
}

#[cfg(test)]
pub fn build_transcript_blocks(
    segments: &[TranscriptionSegment],
    recording_sessions: &[MeetingRecordingSession],
) -> Vec<TranscriptBlock> {
    build_transcript_rows(segments, recording_sessions)
        .into_iter()
        .map(|row| row.block)
        .collect()
}

pub fn build_transcript_rows(
    segments: &[TranscriptionSegment],
    recording_sessions: &[MeetingRecordingSession],
) -> Vec<TranscriptRow> {
    if segments.is_empty() {
        return Vec::new();
    }

    let mut sessions: Vec<(usize, usize, usize)> = recording_sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (
                i,
                (s.start_segment_index as usize).min(segments.len()),
                (s.end_segment_index as usize).min(segments.len()),
            )
        })
        .filter(|(_, start, end)| end > start)
        .collect();
    sessions.sort_by_key(|(_, start, _)| *start);

    let mut rows = Vec::new();
    let mut consumed_until = 0usize;
    let mut appended_any = false;
    for (session_index, start, end) in sessions {
        let start = start.max(consumed_until);
        if start > consumed_until {
            push_range(
                &mut rows,
                segments,
                consumed_until,
                start,
                None,
                &mut appended_any,
            );
        }
        push_range(
            &mut rows,
            segments,
            start,
            end,
            Some(session_index),
            &mut appended_any,
        );
        consumed_until = consumed_until.max(end);
    }
    if consumed_until < segments.len() {
        push_range(
            &mut rows,
            segments,
            consumed_until,
            segments.len(),
            None,
            &mut appended_any,
        );
    }
    rows
}

const PREVIEW_MAX_CHARS: usize = 600;

/// The opening of the transcript as running text for the reading view, taken
/// from the full block list so it never depends on the mounted slice.
pub fn preview_text(blocks: &[TranscriptBlock]) -> String {
    let mut preview = String::new();
    for block in blocks.iter().filter(|b| !b.is_session_break) {
        if !preview.is_empty() {
            preview.push(' ');
        }
        preview.push_str(block.text.trim());
        if preview.chars().count() >= PREVIEW_MAX_CHARS {
            break;
        }
    }
    preview
}

/// The places in `blocks` of the paragraphs whose text contains `query`,
/// case-insensitively. Session breaks only separate paragraphs that follow
/// each other, so they are dropped while a query is active.
pub fn matching_blocks(blocks: &[TranscriptBlock], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| {
            query.is_empty()
                || !block.is_session_break && block.text.to_lowercase().contains(&query)
        })
        .map(|(index, _)| index)
        .collect()
}

pub fn filter_blocks(blocks: &[TranscriptBlock], query: &str) -> Vec<TranscriptBlock> {
    matching_blocks(blocks, query)
        .into_iter()
        .map(|index| blocks[index].clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str, start: f64, end: f64, speaker: Option<Speaker>) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.into(),
            start_time: start,
            end_time: end,
            is_final: true,
            language: None,
            confidence: None,
            speaker,
        }
    }

    #[test]
    fn empty_segments_produce_no_blocks() {
        assert!(build_transcript_blocks(&[], &[]).is_empty());
    }

    #[test]
    fn groups_close_segments_into_one_paragraph() {
        let segments = vec![
            seg("Bonjour", 0.0, 1.0, None),
            seg("comment ça va", 1.2, 2.0, None),
        ];
        let blocks = build_transcript_blocks(&segments, &[]);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text.as_str(), "Bonjour comment ça va");
        assert!(!blocks[0].is_session_break);
    }

    #[test]
    fn splits_on_pause_and_on_speaker_change() {
        let segments = vec![
            seg("Un", 0.0, 1.0, Some(Speaker::Me)),
            seg("Deux", 5.0, 6.0, Some(Speaker::Me)), // pause > 1.5s
            seg("Trois", 6.1, 7.0, Some(Speaker::Them)), // speaker change
        ];
        let blocks = build_transcript_blocks(&segments, &[]);
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            (blocks[0].has_speaker, blocks[0].speaker),
            (true, SpeakerRole::Me)
        );
        assert_eq!(
            (blocks[2].has_speaker, blocks[2].speaker),
            (true, SpeakerRole::Them)
        );
    }

    /// The post-meeting view runs the same grouper as the export, proven on
    /// the shared fixture's diarized cases: block texts and speaker labels
    /// must match the pinned paragraphs (through `TranscriptionSegment`'s
    /// `SegmentLike` impl and this module's label mapping).
    #[test]
    fn diarized_blocks_match_the_shared_paragraph_fixture() {
        use serde_json::Value;

        fn speaker_of(value: &Value) -> Option<Speaker> {
            value["speaker"].as_str().and_then(Speaker::parse)
        }

        let raw = include_str!("../../souffle-schema/tests/fixtures/paragraph_grouping.json");
        let fixture: Value = serde_json::from_str(raw).expect("valid fixture JSON");
        let cases = fixture["cases"].as_array().expect("cases array");
        let wanted = [
            "diarized_crosstalk_word_level",
            "diarized_monologue_interjection",
        ];
        for name in wanted {
            let case = cases
                .iter()
                .find(|c| c["name"] == name)
                .unwrap_or_else(|| panic!("fixture case '{name}' missing"));
            let segments: Vec<TranscriptionSegment> = case["segments"]
                .as_array()
                .expect("segments array")
                .iter()
                .map(|s| {
                    seg(
                        s["text"].as_str().expect("text"),
                        s["start_time"].as_f64().expect("start_time"),
                        s["end_time"].as_f64().expect("end_time"),
                        speaker_of(s),
                    )
                })
                .collect();

            let blocks = build_transcript_blocks(&segments, &[]);
            let actual: Vec<((bool, SpeakerRole), String)> = blocks
                .iter()
                .map(|b| ((b.has_speaker, b.speaker), b.text.to_string()))
                .collect();
            let expected: Vec<((bool, SpeakerRole), String)> = case["expected"]
                .as_array()
                .expect("expected array")
                .iter()
                .map(|p| {
                    (
                        speaker_fields(speaker_of(p)),
                        p["text"].as_str().expect("text").to_string(),
                    )
                })
                .collect();
            assert_eq!(actual, expected, "case '{name}'");
        }
    }

    #[test]
    fn inserts_session_break_between_recording_sessions() {
        use chrono::Utc;
        let segments = vec![
            seg("Premi\u{e8}re session", 0.0, 1.0, None),
            seg("Deuxi\u{e8}me session", 10.0, 11.0, None),
        ];
        let now = Utc::now();
        let sessions = vec![
            MeetingRecordingSession::completed(
                "s0".into(),
                now,
                now,
                0,
                1, /* end_segment_index */
            ),
            MeetingRecordingSession::completed("s1".into(), now, now, 1, 2),
        ];
        let blocks = build_transcript_blocks(&segments, &sessions);
        assert_eq!(blocks.len(), 3, "paragraph, session-break, paragraph");
        assert!(!blocks[0].is_session_break);
        assert!(blocks[1].is_session_break);
        assert!(!blocks[2].is_session_break);
        assert_eq!(blocks[2].recording_session_index, 1);
    }

    #[test]
    fn a_row_knows_the_places_of_its_segments_in_the_meeting() {
        let now = chrono::Utc::now();
        // Each session counts its time from zero, and "" is a segment that a
        // correction emptied. The lanes of the second session interleave.
        let segments = vec![
            seg("Un", 0.0, 1.0, Some(Speaker::Me)),
            seg("", 1.0, 1.2, Some(Speaker::Me)),
            seg("deux", 1.3, 2.0, Some(Speaker::Me)),
            seg("Trois", 0.0, 1.0, Some(Speaker::Me)),
            seg("Quatre", 0.5, 2.0, Some(Speaker::Them)),
            seg("cinq", 1.1, 1.9, Some(Speaker::Me)),
        ];
        let sessions = [(0, 3), (3, 6)].map(|(start, end)| {
            MeetingRecordingSession::completed(format!("s{start}"), now, now, start, end)
        });
        let rows: Vec<_> = build_transcript_rows(&segments, &sessions)
            .into_iter()
            .map(|row| (row.block.text.to_string(), row.segments))
            .collect();
        assert_eq!(
            rows,
            [
                ("Un deux".to_string(), vec![0, 2]),
                (String::new(), vec![]),
                ("Trois cinq".to_string(), vec![3, 5]),
                ("Quatre".to_string(), vec![4]),
            ]
        );
    }

    /// SOU-354.
    #[test]
    fn a_paragraph_stays_one_row_when_a_correction_removes_words() {
        use souffle_lib::paragraph_correction::{CorrectedText, ParagraphSnapshot, SegmentText};

        for (me, them) in [(None, None), (Some(Speaker::Me), Some(Speaker::Them))] {
            let mut segments: Vec<_> = "euh donc euh on va on va euh commencer par le budget"
                .split(' ')
                .enumerate()
                .map(|(place, word)| {
                    let start = place as f64 * 0.6;
                    seg(word, start, start + 0.5, me)
                })
                .collect();
            segments.push(seg("D'accord.", 20.0, 21.0, them));
            let rows = build_transcript_rows(&segments, &[]);
            assert_eq!(rows.len(), 2);
            let paragraph = ParagraphSnapshot {
                meeting_id: "meeting".into(),
                ended_at: chrono::Utc::now(),
                segments: rows[0]
                    .segments
                    .iter()
                    .map(|&position| SegmentText {
                        position,
                        text: segments[position].text.clone(),
                    })
                    .collect(),
            };
            let typed = CorrectedText::parse("On va commencer par le budget").unwrap();
            for change in paragraph.corrected(&typed).changes {
                segments[change.position].text = change.after;
            }

            let shown: Vec<_> = build_transcript_rows(&segments, &[])
                .into_iter()
                .map(|row| (row.block.text.to_string(), row.block.start_time))
                .collect();
            assert_eq!(
                shown,
                [
                    ("On va commencer par le budget".to_string(), 0.0),
                    ("D'accord.".to_string(), 20.0),
                ]
            );
        }
    }

    fn plain_block(text: &str) -> TranscriptBlock {
        TranscriptBlock {
            can_edit: false,
            is_session_break: false,
            has_speaker: true,
            speaker: SpeakerRole::Me,
            timestamp: "00:00".into(),
            words: transcript_words(text),
            text: text.into(),
            recording_session_index: -1,
            start_time: 0.0,
            end_time: 0.0,
            end_label: "".into(),
            start_label: "".into(),
        }
    }

    #[test]
    fn filter_blocks_matches_case_insensitively_and_drops_session_breaks() {
        let blocks = vec![
            plain_block("Le planning est valid\u{e9}"),
            session_break_block(),
            plain_block("Autre sujet"),
        ];
        let hits = filter_blocks(&blocks, "  PLANNING ");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "Le planning est valid\u{e9}");
        assert_eq!(filter_blocks(&blocks, "").len(), 3);
        assert!(filter_blocks(&blocks, "absent").is_empty());
    }

    #[test]
    fn preview_text_joins_the_opening_paragraphs_and_skips_breaks() {
        let blocks = vec![
            plain_block("Bonjour"),
            session_break_block(),
            plain_block("tout le monde"),
        ];
        assert_eq!(preview_text(&blocks), "Bonjour tout le monde");
        assert_eq!(preview_text(&[]), "");
    }

    #[test]
    fn paragraph_blocks_end_where_the_next_paragraph_starts() {
        let segments = vec![
            seg("Premier", 0.0, 2.0, None),
            seg("Second", 60.0, 63.0, None),
        ];
        let blocks = build_transcript_blocks(&segments, &[]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].end_time, 60.0);
        assert_eq!(blocks[1].end_time, 63.0);
    }

    #[test]
    fn tokenize_words_never_loses_characters() {
        let text = "Bonjour, comment ça va - super bien !";
        let tokens = tokenize_words(text);
        assert_eq!(tokens.concat(), text);
    }

    #[test]
    fn is_clickable_word_excludes_short_and_numeric_tokens() {
        assert!(is_clickable_word("bonjour"));
        assert!(is_clickable_word("ça"));
        assert!(!is_clickable_word("a"));
        assert!(!is_clickable_word("42"));
        assert!(!is_clickable_word(""));
    }

    fn word(text: &str, trailing_text: &str, clickable: bool) -> TranscriptWord {
        TranscriptWord {
            text: text.into(),
            trailing_text: trailing_text.into(),
            clickable,
            provisional: false,
        }
    }

    #[test]
    fn build_words_marks_clickable_words_only() {
        // "42" is numeric-only (not clickable), "ans" is a real word.
        let words = build_words("Bonjour, 42 ans.");
        assert_eq!(
            words,
            vec![
                word("Bonjour", ", ", true),
                word("42", " ", false),
                word("ans", ".", true),
            ]
        );
    }

    #[test]
    fn build_words_never_alters_token_text() {
        // No Markdown escaping needed anymore - a word's text round-trips
        // through `build_words` unchanged, including characters that used
        // to need escaping in the old Markdown-link render.
        let words = build_words("valeur * 2 <ok>");
        assert_eq!(
            words,
            vec![
                word("valeur", " * ", true),
                // "2" is its own word-char run (digits count as word chars
                // for tokenization, just not for clickability).
                word("2", " <", false),
                word("ok", ">", true),
            ]
        );
    }

    #[test]
    fn build_words_round_trips_through_the_real_click_target() {
        // What `TouchArea.clicked` hands back to Rust (`word.text`) must
        // match the original word exactly, apostrophe included.
        let words = build_words("aujourd'hui");
        assert_eq!(words, vec![word("aujourd'hui", "", true)]);
    }

    /// SOU-223 "Couvrir les occurrences répétées": `build_words` decides per
    /// token via `is_clickable_word`, with no "already saw this word" state,
    /// so every repeated clickable occurrence is independently marked, and a
    /// repeated non-admissible token (here, a bare digit) stays non-clickable
    /// every time.
    #[test]
    fn build_words_marks_every_repeated_occurrence() {
        let words = build_words("3 3 bien bien.");
        assert_eq!(
            words,
            vec![
                word("3", " ", false),
                word("3", " ", false),
                word("bien", " ", true),
                word("bien", ".", true),
            ]
        );
    }

    #[test]
    fn build_words_concatenation_never_loses_non_leading_characters() {
        let text = "Bonjour, comment \u{e7}a va - super bien !";
        let words = build_words(text);
        let rebuilt: String = words
            .iter()
            .flat_map(|word| [word.text.as_str(), word.trailing_text.as_str()])
            .collect();
        assert_eq!(rebuilt, text);
    }

    #[test]
    fn build_words_never_creates_a_leading_whitespace_item() {
        let words = build_words("  Bonjour, données utiles");
        assert!(
            words
                .iter()
                .all(|word| !word.text.starts_with(char::is_whitespace)),
            "a flex item still starts with whitespace: {words:?}"
        );
        assert_eq!(
            words
                .iter()
                .flat_map(|word| [word.text.as_str(), word.trailing_text.as_str()])
                .collect::<String>(),
            "Bonjour, données utiles"
        );
    }
}
