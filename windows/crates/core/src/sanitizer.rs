use std::sync::LazyLock;

use regex::Regex;

static NON_SPEECH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\[[^\]]*\]|\([^)]*\)|<\|[^|]*\|>|\*[^*]*\*)").unwrap());
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

/// Removes non-speech annotations such as `[BLANK_AUDIO]`, `(music)`,
/// `<|en|>`, or `*laughs*`, and collapses whitespace.
pub fn sanitize(text: &str) -> String {
    let without = NON_SPEECH.replace_all(text, " ");
    WHITESPACE.replace_all(&without, " ").trim().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn strips_annotations() {
        assert_eq!(
            super::sanitize("  [BLANK_AUDIO] Hello (music)  world <|en|> *laughs* "),
            "Hello world"
        );
    }
}
