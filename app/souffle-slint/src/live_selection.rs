//! Text for a character selection over the live transcript.
//!
//! Slint owns the selection as a start and end point in the on-screen word
//! model; this turns that into the exact characters the user highlighted.

use slint::Model;
use unicode_segmentation::UnicodeSegmentation;

use crate::TranscriptBlock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionPoint {
    pub(crate) block: usize,
    pub(crate) word: usize,
    pub(crate) character: usize,
}

fn ordered(a: SelectionPoint, b: SelectionPoint) -> (SelectionPoint, SelectionPoint) {
    let key = |p: SelectionPoint| (p.block, p.word, p.character);
    if key(a) <= key(b) { (a, b) } else { (b, a) }
}

/// The selected characters, paragraphs separated by a newline, outer
/// whitespace trimmed. `None` when the range is empty or does not resolve
/// against the current model (rows changed under the selection).
pub(crate) fn selection_text<M: Model<Data = TranscriptBlock>>(
    blocks: &M,
    a: SelectionPoint,
    b: SelectionPoint,
) -> Option<String> {
    let (start, end) = ordered(a, b);
    if start == end {
        return None;
    }
    let start_block = blocks.row_data(start.block)?;
    let end_block = blocks.row_data(end.block)?;
    if start.word >= start_block.words.row_count() || end.word >= end_block.words.row_count() {
        return None;
    }
    let mut text = String::new();
    for block_index in start.block..=end.block {
        let block = blocks.row_data(block_index)?;
        if block.is_session_break || block.words.row_count() == 0 {
            continue;
        }
        let first_word = if block_index == start.block {
            start.word
        } else {
            0
        };
        let last_word = if block_index == end.block {
            end.word
        } else {
            block.words.row_count() - 1
        };
        let mut paragraph = String::new();
        for word_index in first_word..=last_word.min(block.words.row_count() - 1) {
            let Some(word) = block.words.row_data(word_index) else {
                continue;
            };
            let run = format!("{}{}", word.text, word.trailing_text);
            let run_len = run.graphemes(true).count();
            let from = if block_index == start.block && word_index == start.word {
                start.character.min(run_len)
            } else {
                0
            };
            let to = if block_index == end.block && word_index == end.word {
                end.character.min(run_len)
            } else {
                run_len
            };
            paragraph.extend(run.graphemes(true).skip(from).take(to.saturating_sub(from)));
        }
        if !paragraph.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&paragraph);
        }
    }
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SpeakerRole, TranscriptWord};
    use slint::{ModelRc, VecModel};

    fn word(text: &str, trailing: &str) -> TranscriptWord {
        TranscriptWord {
            text: text.into(),
            trailing_text: trailing.into(),
            clickable: true,
            provisional: false,
        }
    }

    fn block(words: &[(&str, &str)]) -> TranscriptBlock {
        let words: Vec<TranscriptWord> = words
            .iter()
            .map(|(text, trailing)| word(text, trailing))
            .collect();
        TranscriptBlock {
            can_edit: true,
            is_session_break: false,
            has_speaker: false,
            speaker: SpeakerRole::Me,
            timestamp: "0:00".into(),
            text: words
                .iter()
                .map(|w| format!("{}{}", w.text, w.trailing_text))
                .collect::<String>()
                .into(),
            words: ModelRc::new(VecModel::from(words)),
            recording_session_index: -1,
            start_time: 0.,
            end_time: 0.,
            end_label: "".into(),
            start_label: "".into(),
        }
    }

    fn model(blocks: Vec<TranscriptBlock>) -> VecModel<TranscriptBlock> {
        VecModel::from(blocks)
    }

    fn point(block: usize, word: usize, character: usize) -> SelectionPoint {
        SelectionPoint {
            block,
            word,
            character,
        }
    }

    #[test]
    fn selects_characters_inside_one_word() {
        let blocks = model(vec![block(&[("Hello", " "), ("world", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 1), point(0, 0, 4)),
            Some("ell".to_string())
        );
    }

    #[test]
    fn selects_across_words_including_their_punctuation() {
        let blocks = model(vec![block(&[("Привет,", " "), ("мир", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 1), point(0, 1, 2)),
            Some("ривет, ми".to_string())
        );
    }

    #[test]
    fn selects_across_paragraphs_with_a_newline_between_them() {
        let blocks = model(vec![
            block(&[("First", " "), ("one", "")]),
            block(&[("Second", " "), ("one", "")]),
        ]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 0), point(1, 0, 2)),
            Some("First one\nSe".to_string())
        );
    }

    #[test]
    fn reversed_drag_gives_the_same_text() {
        let blocks = model(vec![block(&[("Alpha", " "), ("beta", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 1, 2), point(0, 0, 0)),
            selection_text(&blocks, point(0, 0, 0), point(0, 1, 2))
        );
    }

    #[test]
    fn empty_or_out_of_range_selections_copy_nothing() {
        let blocks = model(vec![block(&[("Alpha", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 2), point(0, 0, 2)),
            None
        );
        assert_eq!(
            selection_text(&blocks, point(0, 0, 0), point(4, 0, 0)),
            None
        );
    }

    #[test]
    fn character_offsets_are_clamped_to_each_run() {
        let blocks = model(vec![block(&[("Alpha", " "), ("beta", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 0), point(0, 1, 99)),
            Some("Alpha beta".to_string())
        );
    }

    #[test]
    fn outer_whitespace_is_trimmed() {
        let blocks = model(vec![block(&[("Alpha", " "), ("beta", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 0), point(0, 1, 4)),
            Some("Alpha beta".to_string())
        );
    }

    #[test]
    fn selection_starting_at_the_end_of_a_word_starts_with_the_next_one() {
        let blocks = model(vec![block(&[("Alpha", " "), ("beta", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 6), point(0, 1, 4)),
            Some("beta".to_string())
        );
    }

    #[test]
    fn a_decomposed_accent_copies_as_one_character() {
        let blocks = model(vec![block(&[("cafe\u{301}", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 0, 3), point(0, 0, 4)),
            Some("e\u{301}".to_string())
        );
    }

    #[test]
    fn a_word_index_past_the_last_word_copies_nothing() {
        let blocks = model(vec![block(&[("Alpha", "")]), block(&[("Beta", "")])]);
        assert_eq!(
            selection_text(&blocks, point(0, 3, 0), point(1, 0, 1)),
            None
        );
        assert_eq!(
            selection_text(&blocks, point(0, 0, 0), point(0, 1, 0)),
            None
        );
    }
}
