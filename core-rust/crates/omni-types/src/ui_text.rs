//! A text the core makes for people to read, kept as a template and its values rather than as
//! finished words, so the shell shows it in the language chosen now — also for lines stored long
//! ago (docs/decisions/languages.md, «Тексты ядра»).
//!
//! The template is the Russian text with `{0}`, `{1}` for the values: the shell's translation
//! tables are keyed by Russian text, the core's templates go into the same tables. A value is shown
//! as is (a name, a file name), unless it is itself a [`ui_text`] — then it is translated too.
//!
//! Encoding: [`MARK`] followed by a JSON array `[template, value, …]`, in a plain string, so the
//! storage columns and DTO fields that held finished text hold it unchanged. A string without the
//! mark is finished text (a member's message, a line stored before this).

/// The first character of an encoded text: a private-use code point, never typed by people.
pub const MARK: char = '\u{E000}';

/// `template` with `values` in `{0}`, `{1}`, …, encoded for the shell.
pub fn ui_text(template: &'static str, values: &[&str]) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(values.len() + 1);
    parts.push(template);
    parts.extend_from_slice(values);
    let mut out = String::new();
    out.push(MARK);
    out.push_str(&serde_json::to_string(&parts).expect("strings always encode"));
    out
}

/// The text in Russian, with the values put in: for traces and for readers without the shell
/// (an agent's tool, a test). A string without the mark comes back as it is.
pub fn ui_text_russian(text: &str) -> String {
    let Some(parts) = decode(text) else {
        return text.to_string();
    };
    let Some((template, values)) = parts.split_first() else {
        return String::new();
    };
    // One pass: a value that holds «{1}» stays as it is.
    let mut out = String::new();
    let mut rest = template.as_str();
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}').and_then(|close| Some((close, after[..close].parse::<usize>().ok()?))) {
            Some((close, index)) if index < values.len() => {
                out.push_str(&ui_text_russian(&values[index]));
                rest = &after[close + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode(text: &str) -> Option<Vec<String>> {
    serde_json::from_str(text.strip_prefix(MARK)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_keeps_its_template_and_values_and_reads_back_in_russian() {
        let line = ui_text("{0} в группе", &["Алиса"]);
        assert!(line.starts_with(MARK));
        assert_eq!(ui_text_russian(&line), "Алиса в группе");
        let nested = ui_text("Вы: {0}", &[&ui_text("Фото", &[])]);
        assert_eq!(ui_text_russian(&nested), "Вы: Фото");
        assert_eq!(ui_text_russian("просто текст"), "просто текст");
        assert_eq!(ui_text_russian(&ui_text("{0} и {1}", &["{1}", "Б"])), "{1} и Б");
    }
}
