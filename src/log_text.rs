use std::error::Error;
use std::fmt::{self, Write as _};

use tracing::field::{Field, Visit};
use tracing_subscriber::field::{MakeVisitor, VisitFmt, VisitOutput};
use tracing_subscriber::fmt::format::{DefaultFields, DefaultVisitor, Writer};

/// The default field format, with every character in a value that could
/// start a new line or drive a terminal written as its Rust escape, so
/// one event is always one line. Every other character, a backslash
/// included, is written as it is.
#[derive(Default)]
pub struct SingleLineFields(DefaultFields);

impl<'writer> MakeVisitor<Writer<'writer>> for SingleLineFields {
    type Visitor = SingleLineVisitor<'writer>;

    fn make_visitor(&self, target: Writer<'writer>) -> Self::Visitor {
        SingleLineVisitor(self.0.make_visitor(target))
    }
}

pub struct SingleLineVisitor<'writer>(DefaultVisitor<'writer>);

impl Visit for SingleLineVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.record_debug(field, &format_args!("{value}"));
        } else {
            self.record_debug(field, &value);
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        self.0.record_error(field, &SingleLineError::new(value));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.record_debug(field, &SingleLine(value));
    }
}

impl VisitOutput<fmt::Result> for SingleLineVisitor<'_> {
    fn finish(self) -> fmt::Result {
        self.0.finish()
    }
}

impl VisitFmt for SingleLineVisitor<'_> {
    fn writer(&mut self) -> &mut dyn fmt::Write {
        self.0.writer()
    }
}

struct SingleLine<'a>(&'a dyn fmt::Debug);

impl fmt::Debug for SingleLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(EscapingWriter(f), "{:?}", self.0)
    }
}

#[derive(Debug)]
struct SingleLineError {
    text: String,
    source: Option<Box<SingleLineError>>,
}

impl SingleLineError {
    fn new(error: &(dyn Error + 'static)) -> Self {
        Self {
            text: format!("{:?}", SingleLine(&format_args!("{error}"))),
            source: error.source().map(|source| Box::new(Self::new(source))),
        }
    }
}

impl fmt::Display for SingleLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Error for SingleLineError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}

struct EscapingWriter<'a, 'f>(&'a mut fmt::Formatter<'f>);

impl fmt::Write for EscapingWriter<'_, '_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for piece in text.split_inclusive(alters_the_line) {
            match piece.char_indices().next_back() {
                Some((at, last)) if alters_the_line(last) => {
                    self.0.write_str(&piece[..at])?;
                    write!(self.0, "{}", last.escape_debug())?;
                }
                _ => self.0.write_str(piece)?,
            }
        }
        Ok(())
    }
}

fn alters_the_line(c: char) -> bool {
    let line_or_paragraph_separator = matches!(c, '\u{2028}' | '\u{2029}');
    let reorders_the_text = matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{206F}'
    );
    c.is_control() || line_or_paragraph_separator || reorders_the_text
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::fmt::format::FormatFields;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Captured {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    fn logged_with<F>(fields: F, log: impl FnOnce()) -> String
    where
        F: for<'writer> FormatFields<'writer> + Send + Sync + 'static,
    {
        let captured = Captured::default();
        let layer = tracing_subscriber::fmt::layer()
            .without_time()
            .with_writer(captured.clone())
            .fmt_fields(fields);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), log);
        let bytes = captured.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    fn logged(log: impl FnOnce()) -> String {
        logged_with(SingleLineFields::default(), log)
    }

    #[derive(Debug)]
    struct Failure(&'static str, Option<Box<Failure>>);

    impl fmt::Display for Failure {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl Error for Failure {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.1.as_deref().map(|source| source as _)
        }
    }

    #[test]
    fn a_value_cannot_start_a_line_or_drive_a_terminal() {
        for (raw, escaped) in [
            ("\n", r"\n"),
            ("\r", r"\r"),
            ("\t", r"\t"),
            ("\0", r"\0"),
            ("\u{b}", r"\u{b}"),
            ("\u{c}", r"\u{c}"),
            ("\u{1b}", r"\u{1b}"),
            ("\u{7f}", r"\u{7f}"),
            ("\u{85}", r"\u{85}"),
            ("\u{9b}", r"\u{9b}"),
            ("\u{61c}", r"\u{61c}"),
            ("\u{200e}", r"\u{200e}"),
            ("\u{200f}", r"\u{200f}"),
            ("\u{2028}", r"\u{2028}"),
            ("\u{2029}", r"\u{2029}"),
            ("\u{202e}", r"\u{202e}"),
            ("\u{2066}", r"\u{2066}"),
        ] {
            let value = format!("a{raw}{raw}b");
            let line = logged(|| tracing::info!(source = %value, "{value}"));
            assert_eq!(
                line,
                format!(
                    " INFO {}: a{escaped}{escaped}b source=a{escaped}{escaped}b\n",
                    module_path!()
                )
            );
        }
    }

    #[test]
    fn a_span_field_cannot_start_a_line() {
        let line = logged(|| {
            let span = tracing::info_span!("call", tool = %"a\nb");
            span.in_scope(|| tracing::info!("done"));
        });
        assert!(line.contains(r"call{tool=a\nb}"), "{line}");
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn an_error_and_its_sources_cannot_start_a_line() {
        let failure = Failure("outer\n1", Some(Box::new(Failure("inner\n2", None))));
        let line = logged(|| tracing::info!(cause = &failure as &dyn Error, "failed"));
        assert!(
            line.contains(r"failed cause=outer\n1 cause.sources=[inner\n2]"),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn ordinary_values_are_logged_as_by_the_default_format() {
        let failure = Failure("outer", Some(Box::new(Failure("inner", None))));
        let log = || {
            let span = tracing::info_span!("call", tool = %"検索", quoted = "a \"b\"");
            span.in_scope(|| {
                tracing::info!(
                    context = %"青嶺酒造 か\u{3099}",
                    source = %r"C:\notes\new 'x' [1].md",
                    emoji = %"👩\u{200d}🔬 ❤\u{fe0f}",
                    text = "日本語",
                    list = ?["a", "b"],
                    hits = 3,
                    score = 0.5,
                    cached = true,
                    cause = &failure as &dyn Error,
                    r#type = %"t",
                    "context '{}' renamed",
                    "青嶺"
                );
            });
            tracing::info!(context = %"no message");
        };
        assert_eq!(logged(log), logged_with(DefaultFields::new(), log));
    }
}
