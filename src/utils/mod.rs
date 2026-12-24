pub mod url;
use crate::cli::Args;
use std::io::{self, Write};
pub use url::{ParamView, UrlTransformer};

/// Write one line to stdout. A closed pipe (`| head -1`) is ignored rather than
/// panicking the way `println!` does.
pub fn stdout_line(msg: &str) {
    let _ = writeln!(io::stdout(), "{msg}");
}

/// Write one line to stderr. Like [`stdout_line`], a closed stream is ignored.
pub fn stderr_line(msg: &str) {
    let _ = writeln!(io::stderr(), "{msg}");
}

/// Print verbose diagnostics without interrupting the result stream on stdout.
pub fn verbose_print(args: &Args, message: impl AsRef<str>) {
    if args.verbose && !args.silent {
        stderr_line(message.as_ref());
    }
}

/// Split a comma-separated list, trimming each entry and dropping blanks, so
/// every source agrees on what `"k1, k2,"` means.
pub fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Borrow already lower-case ASCII text, preserving Unicode case folding otherwise.
pub(crate) fn lowercase(value: &str) -> std::borrow::Cow<'_, str> {
    if value.is_ascii() && !value.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Borrowed(value)
    } else {
        std::borrow::Cow::Owned(value.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_folding_preserves_unicode_and_ascii_semantics() {
        for value in [
            "https://example.com/x",
            "HTTPS://EXAMPLE.COM",
            "İΣÉ",
            "é",
            "",
        ] {
            assert_eq!(lowercase(value), value.to_lowercase());
        }
        assert!(matches!(
            lowercase("https://example.com"),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}
