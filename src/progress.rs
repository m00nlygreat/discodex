#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressLayout {
    /// Keep one Discord message for the full turn and edit it as commentary arrives.
    SingleMessage,
    /// Split commentary into ordered sentence parts for a future per-turn Discord thread.
    /// This controls outbox granularity only; the current bridge still uses its shared-message
    /// sink, so enabling this variant alone would not create a Discord thread.
    #[allow(dead_code)]
    ThreadMessages,
}

impl ProgressLayout {
    pub fn parts(self, commentary: &str) -> Vec<(i64, String)> {
        match self {
            Self::SingleMessage => vec![(0, commentary.to_owned())],
            Self::ThreadMessages => split_commentary_sentences(commentary)
                .into_iter()
                .enumerate()
                .map(|(index, sentence)| (index as i64, sentence))
                .collect(),
        }
    }
}

pub const CURRENT_PROGRESS_LAYOUT: ProgressLayout = ProgressLayout::SingleMessage;

pub fn sanitize_commentary(value: &str) -> Option<String> {
    let normalized = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let meaningful = normalized
        .chars()
        .filter(|character| character.is_alphanumeric())
        .count();
    if meaningful < 3 {
        return None;
    }
    let mut chars = normalized.chars();
    let text = chars.by_ref().take(500).collect::<String>();
    let text = if chars.next().is_some() {
        let boundary = text
            .rfind(['.', '!', '?', '。', '！', '？'])
            .filter(|index| *index > text.len() / 2)
            .map(|index| index + 1)
            .unwrap_or(text.len());
        format!("{}…", text[..boundary].trim_end())
    } else {
        text
    };
    (!text.is_empty()).then_some(text)
}

pub fn dedupe_key(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn split_commentary_sentences(value: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    let mut start = 0usize;
    for (index, character) in value.char_indices() {
        if !matches!(character, '.' | '!' | '?' | '。' | '！' | '？') {
            continue;
        }
        let end = index + character.len_utf8();
        let next = value[end..].chars().next();
        if next.is_some_and(|next| !next.is_whitespace()) {
            continue;
        }
        let sentence = value[start..end].trim();
        if !sentence.is_empty() {
            sentences.push(sentence.to_owned());
        }
        start = end;
        while let Some(next) = value[start..].chars().next() {
            if !next.is_whitespace() {
                break;
            }
            start += next.len_utf8();
        }
    }
    let remainder = value[start..].trim();
    if !remainder.is_empty() {
        sentences.push(remainder.to_owned());
    }
    sentences
}

#[cfg(test)]
mod tests {
    use super::{ProgressLayout, dedupe_key, sanitize_commentary, split_commentary_sentences};

    #[test]
    fn joins_streaming_fragments_into_a_short_readable_update() {
        let fragments = ["메시지 본문은 ", "작성됐지만 ", "아직 전송되지 않았습니다."];
        let commentary = fragments.concat();
        assert_eq!(
            sanitize_commentary(&commentary).as_deref(),
            Some("메시지 본문은 작성됐지만 아직 전송되지 않았습니다.")
        );
    }

    #[test]
    fn drops_empty_or_nonmeaningful_updates_and_deduplicates_case() {
        assert_eq!(sanitize_commentary(" … "), None);
        assert_eq!(
            dedupe_key("  Checking   the result. "),
            "checking the result."
        );
    }

    #[test]
    fn separates_complete_sentences_after_stream_fragments_are_joined() {
        assert_eq!(
            split_commentary_sentences("확인했습니다. 다음 전송을 검사합니다."),
            ["확인했습니다.", "다음 전송을 검사합니다."]
        );
    }

    #[test]
    fn current_layout_keeps_one_update_while_thread_layout_has_sentence_parts() {
        let commentary = "첫 결과를 확인했습니다. 다음 상태를 살펴봅니다.";
        assert_eq!(
            ProgressLayout::SingleMessage.parts(commentary),
            [(0, commentary.to_owned())]
        );
        assert_eq!(
            ProgressLayout::ThreadMessages.parts(commentary),
            [
                (0, "첫 결과를 확인했습니다.".to_owned()),
                (1, "다음 상태를 살펴봅니다.".to_owned())
            ]
        );
    }

    #[test]
    fn truncates_long_updates_at_a_sentence_boundary_when_available() {
        let text = format!(
            "{} 먼저 확인했습니다. {}",
            "확인".repeat(30),
            "다음 단계".repeat(120)
        );
        let result = sanitize_commentary(&text).expect("meaningful update");
        assert!(result.chars().count() <= 501);
        assert!(result.ends_with("…"));
    }
}
