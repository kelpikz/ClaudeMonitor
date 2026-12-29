//! Slint's text layout works without the word lists for Thai, Khmer, Chinese and similar scripts.
//! Those lists are 3 MB, and `vendor/icu_segmenter_data` leaves them out.

use icu_segmenter::options::{LineBreakOptions, WordBreakInvariantOptions};
use icu_segmenter::{LineSegmenter, WordSegmenter};

/// Return the byte offsets where `text` may wrap.
fn line_breaks(text: &str) -> Vec<usize> {
    LineSegmenter::new_dictionary(LineBreakOptions::default())
        .segment_str(text)
        .collect()
}

#[test]
fn latin_text_wraps_at_spaces() {
    assert_eq!(line_breaks("open log folder"), vec![0, 5, 9, 15]);
}

#[test]
fn chinese_text_still_wraps_between_characters() {
    assert_eq!(line_breaks("项目名称"), vec![0, 3, 6, 9, 12]);
}

#[test]
fn a_thai_run_stays_in_one_piece() {
    let text = "ภาษาไทยภาษาไทย";
    assert_eq!(line_breaks(text), vec![0, text.len()]);
}

#[test]
fn word_selection_covers_mixed_text_to_its_end() {
    let text = "work 项目 ภาษาไทย";
    let breaks: Vec<usize> = WordSegmenter::new_dictionary(WordBreakInvariantOptions::default())
        .segment_str(text)
        .collect();
    assert_eq!(breaks.first(), Some(&0));
    assert_eq!(breaks.last(), Some(&text.len()));
}
