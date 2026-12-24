use crate::utils::stderr_line;
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{BufRead, ErrorKind, Read};
use std::ops::ControlFlow;
use std::path::Path;

mod text_reader;
mod urlteam_reader;
mod warc_reader;

/// Maximum bytes buffered for a single input line. Real URL lines are far
/// shorter; the cap keeps a corrupt or malicious file (e.g. a gzip bomb that
/// decompresses to one enormous "line") from exhausting memory.
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// UTF-8 byte order mark, stripped from the first line of every input.
const BOM: &[u8] = b"\xef\xbb\xbf";

/// Call `f` for each line of `reader`, decoding lossily so binary content
/// (common inside WARC response bodies) doesn't abort the whole read the way
/// `BufRead::lines()` does on invalid UTF-8. The boolean says whether the line
/// ended with a newline. Overlong lines are skipped whole instead of exposing
/// a truncated prefix to URL extraction. Returning `Break` stops reading.
fn for_each_line_lossy<R: BufRead>(
    mut reader: R,
    mut f: impl FnMut(&str, bool) -> ControlFlow<()>,
) -> std::io::Result<bool> {
    let mut buf = Vec::with_capacity(8 * 1024);
    let mut first_line = true;
    let mut line_capped = false;
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let terminated = buf.last() == Some(&b'\n');
        if n > MAX_LINE_BYTES {
            first_line = false;
            line_capped = true;
            if !terminated {
                skip_to_newline(&mut reader)?;
            }
            continue;
        }
        let mut bytes = &buf[..];
        if first_line {
            first_line = false;
            // Strip a UTF-8 BOM before passing the first line to a URL reader.
            if let Some(rest) = bytes.strip_prefix(BOM) {
                bytes = rest;
            }
        }
        let line = String::from_utf8_lossy(bytes);
        if f(line.trim_end_matches(['\n', '\r']), terminated).is_break() {
            break;
        }
    }
    Ok(line_capped)
}

/// Discard input up to and including the next newline (or EOF).
fn skip_to_newline<R: BufRead>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let available = match reader.fill_buf() {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => result?,
        };
        if available.is_empty() {
            return Ok(());
        }
        match available.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                reader.consume(pos + 1);
                return Ok(());
            }
            None => {
                let len = available.len();
                reader.consume(len);
            }
        }
    }
}

/// Default cap on URLs collected from one input file.
///
/// Every reader needs one: `--files` accepts whatever the user points it at,
/// and a file that is mostly URL lines grows the result `Vec` in step with its
/// size. 1M URLs is far more than any real list.
pub(crate) const MAX_FILE_URLS: usize = 1_000_000;

/// Default cap on bytes consumed from one input file (after decompression).
///
/// The URL cap above bounds the *parsed output*; this bounds the *input*, so a
/// file made of non-URL lines — or a gzip bomb — can't keep the reader running
/// indefinitely. The URL cap fires first for any real URL-dense file.
pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// Read URL lines from `src`, bounding both the number of URLs collected and the
/// number of bytes consumed. `extract` turns one line into a URL, or `None` if
/// the line carries none.
///
/// Returns the URLs, cap flags, and whether an accepted URL came from an
/// unterminated final line. The last flag lets compressed readers discard that
/// one URL if decompression later reports that the stream was damaged.
///
/// The byte bound is enforced with `Read::take`, which caps the stream no matter
/// how a compressed source expands — that is the decompression-bomb guard. When
/// the limit is reached, one additional byte is probed only to distinguish an
/// exact-size input from a truncated one; that byte is never parsed.
pub(crate) fn collect_capped<R: Read>(
    mut src: R,
    max_urls: usize,
    max_bytes: u64,
    mut extract: impl FnMut(&str) -> Option<String>,
) -> std::io::Result<(Vec<String>, bool, bool, bool, bool)> {
    let mut urls = Vec::new();
    let mut collect_line = |line: &str| -> ControlFlow<(), bool> {
        let Some(url) = extract(line) else {
            return ControlFlow::Continue(false);
        };
        if urls.len() >= max_urls {
            // Mark truncation only after dropping an extracted URL.
            return ControlFlow::Break(());
        }
        urls.push(url);
        ControlFlow::Continue(true)
    };

    let (reached_byte_limit, final_fragment, line_capped, mut url_capped) = {
        let mut limited = src.by_ref().take(max_bytes);
        let mut final_fragment = None;
        let mut url_capped = false;
        let line_capped =
            for_each_line_lossy(std::io::BufReader::new(&mut limited), |line, terminated| {
                if terminated {
                    let outcome = collect_line(line);
                    url_capped = outcome.is_break();
                    outcome.map_continue(|_| ())
                } else {
                    // The last fragment may be a real final line without a newline,
                    // or merely the part of a line cut off at the byte cap. Decide
                    // after probing the source once beyond the cap.
                    final_fragment = Some(line.to_string());
                    ControlFlow::Continue(())
                }
            })?;
        (
            limited.limit() == 0,
            final_fragment,
            line_capped,
            url_capped,
        )
    };

    let byte_capped = if reached_byte_limit && !url_capped {
        let mut probe = [0u8; 1];
        loop {
            match src.read(&mut probe) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => break result? != 0,
            }
        }
    } else {
        false
    };
    let mut final_fragment_url = false;
    if !byte_capped {
        if let Some(line) = final_fragment {
            match collect_line(&line) {
                ControlFlow::Continue(accepted) => final_fragment_url = accepted,
                ControlFlow::Break(()) => url_capped = true,
            }
        }
    }

    Ok((
        urls,
        url_capped,
        byte_capped,
        final_fragment_url,
        line_capped,
    ))
}

/// [`collect_capped`] over `file`, through a gzip decoder when `magic` says it
/// is one, bounding the *decompressed* stream.
///
/// MultiGzDecoder, not GzDecoder: gzip members concatenate, and both
/// `.warc.gz` (one member per record) and any `cat a.gz b.gz` archive are made
/// that way. GzDecoder stops after the first member, so urx returned the first
/// record's URLs and silently dropped the rest. A stream that ends early keeps
/// the URLs decoded so far.
pub(crate) fn collect_maybe_gzip(
    file: impl Read,
    magic: &[u8],
    file_path: &Path,
    max_urls: usize,
    max_bytes: u64,
    extract: impl FnMut(&str) -> Option<String>,
) -> std::io::Result<(Vec<String>, bool, bool, bool, bool)> {
    if !magic.starts_with(GZIP_MAGIC) {
        return collect_capped(file, max_urls, max_bytes, extract);
    }
    let mut src = StopOnDecodeError::new(flate2::read::MultiGzDecoder::new(file));
    let (mut urls, url_capped, byte_capped, final_fragment_url, line_capped) =
        collect_capped(&mut src, max_urls, max_bytes, extract)?;
    if let Some(error) = src.error {
        stderr_line(&format!(
            "[urx] {}: gzip stream ended early ({error}); keeping the URLs decoded so far",
            file_path.display()
        ));
        // A URL without its terminating newline may be the partial record at
        // the damaged end of the compressed stream.
        if final_fragment_url {
            urls.pop();
        }
    }
    Ok((urls, url_capped, byte_capped, false, line_capped))
}

/// Turn a decompression error into EOF while retaining the error for a warning.
/// This keeps complete records decoded before a damaged gzip trailer.
pub(crate) struct StopOnDecodeError<R> {
    inner: R,
    error: Option<std::io::Error>,
}

impl<R: Read> StopOnDecodeError<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self { inner, error: None }
    }
}

impl<R: Read> Read for StopOnDecodeError<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.error.is_some() {
            return Ok(0);
        }
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Err(e),
            Err(e) => {
                self.error = Some(e);
                Ok(0)
            }
        }
    }
}

/// Tell the user on stderr when a read stopped early. Truncation is rare and
/// means the output is incomplete, so it must not pass in silence.
pub(crate) fn warn_if_truncated(
    file_path: &Path,
    url_capped: bool,
    byte_capped: bool,
    line_capped: bool,
    max_urls: usize,
    max_bytes: u64,
) {
    if url_capped {
        stderr_line(&format!(
            "[urx] {}: stopped at the {}-URL cap; results truncated",
            file_path.display(),
            max_urls
        ));
    }
    if byte_capped {
        stderr_line(&format!(
            "[urx] {}: stopped after {} bytes read (possible decompression bomb); results truncated",
            file_path.display(),
            max_bytes
        ));
    }
    if line_capped {
        stderr_line(&format!(
            "[urx] {}: skipped one or more lines longer than {} bytes; results may be incomplete",
            file_path.display(),
            MAX_LINE_BYTES
        ));
    }
}

const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];

/// An `http://` or `https://` URL, the scheme matched case-insensitively
/// (RFC 3986): `HTTPS://Example.com/` is as much a URL as its lower-case form.
fn is_http_url(s: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        s.get(..scheme.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
    })
}

/// `file` with its leading bytes peeked — not consumed, so the read that
/// follows still starts at byte 0 — after rejecting the compressed formats urx
/// has no decoder for.
///
/// One handle serves both the signature check and the read. Sniffing through a
/// second `open` works on a regular file, but a pipe (`--files <(…)`,
/// `/dev/stdin`) hands each byte out once: the six sniffed bytes are exactly
/// `https:`, so the list's first URL arrived as `//host/…` and was dropped.
fn peek(mut file: File, file_path: &Path) -> Result<(impl Read, [u8; 6])> {
    let mut head = [0; 6];
    let mut len = 0;
    // Pipes can return short reads. Retry until six bytes or EOF, including EINTR.
    while len < head.len() {
        let n = match file.read(&mut head[len..]) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => {
                result.with_context(|| format!("Failed to read file: {}", file_path.display()))?
            }
        };
        if n == 0 {
            break;
        }
        len += n;
    }
    // Read as text, these yield binary noise and no URLs: an empty result
    // that reads as "the file had nothing". URLTeam releases ship as zip
    // files of `.xz` dumps, so both are likely to be handed over as-is.
    for (signature, name) in [
        (&b"\xfd7zXZ\x00"[..], "xz"),
        (&b"PK\x03\x04"[..], "zip"),
        (&b"PK\x05\x06"[..], "zip"),
        (&b"PK\x07\x08"[..], "zip"),
        (&b"\x28\xb5\x2f\xfd"[..], "zstd"),
        (&b"BZh"[..], "bzip2"),
    ] {
        if head[..len].starts_with(signature) {
            anyhow::bail!(
                "{}: {name} input is not supported. Decompress it first and pass the result to --files.",
                file_path.display()
            );
        }
    }
    Ok((
        std::io::Cursor::new(head).take(len as u64).chain(file),
        head,
    ))
}

/// Enum representing different file formats
#[derive(Debug, Clone, PartialEq)]
pub enum FileFormat {
    Warc,
    UrlTeam,
    Text,
}

/// Auto-detect file format based on file extension and content
pub fn detect_file_format(file_path: &Path) -> FileFormat {
    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();

    // Explicit format extensions take precedence over filename clues.
    if let Some(extension) = file_path.extension() {
        let ext = extension.to_string_lossy().to_lowercase();

        match ext.as_str() {
            "warc" => return FileFormat::Warc,
            "gz" | "bz2" => {
                // Compression extensions do not identify the archive format.
                // Use the WARC filename clue before the URLTeam default.
                if filename.contains("warc") {
                    return FileFormat::Warc;
                }

                // Compressed files without a WARC clue default to URLTeam.
                return FileFormat::UrlTeam;
            }
            "txt" | "list" => return FileFormat::Text,
            _ => {}
        }
    }

    // For unknown or missing extensions, fall back to filename patterns.
    if filename.contains("warc") {
        return FileFormat::Warc;
    }

    if filename.contains("urlteam") || filename.contains("url_team") {
        return FileFormat::UrlTeam;
    }

    FileFormat::Text
}

/// Read URLs from a file using auto-detected format
pub fn read_urls_from_file(file_path: &Path) -> Result<Vec<String>> {
    match detect_file_format(file_path) {
        FileFormat::Warc => warc_reader::read_urls(file_path),
        FileFormat::UrlTeam => urlteam_reader::read_urls(file_path),
        FileFormat::Text => text_reader::read_urls(file_path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn signature_sniffing_replays_short_inputs_without_padding() -> Result<()> {
        for input in [b"".as_slice(), b"h", b"http:", b"https:", b"https://x/"] {
            let file = tempfile::NamedTempFile::new()?;
            std::fs::write(file.path(), input)?;
            let (mut reader, _) = peek(File::open(file.path())?, file.path())?;
            let mut replayed = Vec::new();
            reader.read_to_end(&mut replayed)?;
            assert_eq!(replayed, input);
        }
        Ok(())
    }

    #[test]
    fn test_xz_and_zip_input_is_an_error_not_an_empty_result() -> Result<()> {
        for (head, name) in [
            (&b"\xfd7zXZ\x00\x00"[..], "xz"),
            (b"PK\x03\x04\x14\x00", "zip"),
            (b"PK\x05\x06\x00\x00", "zip"),
            (b"PK\x07\x08\x00\x00", "zip"),
        ] {
            let file = tempfile::Builder::new().suffix(".txt").tempfile()?;
            std::fs::write(file.path(), head)?;
            let err = read_urls_from_file(file.path()).unwrap_err().to_string();
            assert!(err.contains(&format!("{name} input")), "{err}");
        }
        Ok(())
    }

    /// `--files <(…)` hands urx a `/dev/fd/N` pipe, which gives each byte out
    /// once: whatever a format sniff reads is gone for the real read.
    #[cfg(unix)]
    #[test]
    fn test_a_pipe_keeps_its_first_url() -> Result<()> {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let (rx, mut tx) = std::io::pipe()?;
        tx.write_all(b"https://example.com/first\nhttps://example.com/second\n")?;
        drop(tx);

        let urls = read_urls_from_file(Path::new(&format!("/dev/fd/{}", rx.as_raw_fd())))?;
        assert_eq!(
            urls,
            ["https://example.com/first", "https://example.com/second"]
        );
        Ok(())
    }

    #[test]
    fn test_gzip_is_read_whatever_the_file_is_called() -> Result<()> {
        use std::io::Write;

        let file = tempfile::Builder::new().suffix(".txt").tempfile()?;
        let mut gz = flate2::write::GzEncoder::new(
            File::create(file.path())?,
            flate2::Compression::default(),
        );
        gz.write_all(b"https://example.com/a\n")?;
        gz.finish()?;

        assert_eq!(read_urls_from_file(file.path())?, ["https://example.com/a"]);
        Ok(())
    }

    #[test]
    fn test_upper_case_schemes_are_read() -> Result<()> {
        let file = tempfile::Builder::new().suffix(".txt").tempfile()?;
        std::fs::write(
            file.path(),
            "HTTPS://Example.com/a\nHttp://example.com/b\nftp://x/\n",
        )?;
        assert_eq!(read_urls_from_file(file.path())?.len(), 2);
        let urlteam = tempfile::Builder::new().suffix(".gz").tempfile()?;
        std::fs::write(urlteam.path(), "abc|HTTP://example.com/u\n")?;
        assert_eq!(
            read_urls_from_file(urlteam.path())?,
            vec!["HTTP://example.com/u"]
        );
        Ok(())
    }

    #[test]
    fn test_detect_warc_format() {
        let path = PathBuf::from("test.warc");
        assert_eq!(detect_file_format(&path), FileFormat::Warc);

        let path = PathBuf::from("archive.warc");
        assert_eq!(detect_file_format(&path), FileFormat::Warc);

        let path = PathBuf::from("some_warc_file.dat");
        assert_eq!(detect_file_format(&path), FileFormat::Warc);

        let path = PathBuf::from("some_warc_file.gz");
        assert_eq!(detect_file_format(&path), FileFormat::Warc);

        let path = PathBuf::from("foo.warc.gz");
        assert_eq!(detect_file_format(&path), FileFormat::Warc);

        let path = PathBuf::from("crawl-warc.dat");
        assert_eq!(detect_file_format(&path), FileFormat::Warc);
    }

    #[test]
    fn test_detect_urlteam_format() {
        let path = PathBuf::from("urlteam_data.gz");
        assert_eq!(detect_file_format(&path), FileFormat::UrlTeam);

        let path = PathBuf::from("url_team_archive.bz2");
        assert_eq!(detect_file_format(&path), FileFormat::UrlTeam);

        let path = PathBuf::from("data.gz");
        assert_eq!(detect_file_format(&path), FileFormat::UrlTeam);
    }

    #[test]
    fn test_detect_text_format() {
        let path = PathBuf::from("urls.txt");
        assert_eq!(detect_file_format(&path), FileFormat::Text);

        let path = PathBuf::from("list.list");
        assert_eq!(detect_file_format(&path), FileFormat::Text);

        let path = PathBuf::from("warc-targets.txt");
        assert_eq!(detect_file_format(&path), FileFormat::Text);

        let path = PathBuf::from("my_warc_urls.list");
        assert_eq!(detect_file_format(&path), FileFormat::Text);

        let path = PathBuf::from("unknown_file");
        assert_eq!(detect_file_format(&path), FileFormat::Text);
    }

    #[test]
    fn test_for_each_line_lossy_handles_invalid_utf8() {
        // Binary content (e.g. inside a WARC response body) must not abort
        // the read; subsequent valid lines still come through.
        let data = b"https://example.com/a\n\xff\xfe\x00binary\nhttps://example.com/b\n";
        let mut lines = Vec::new();
        for_each_line_lossy(&data[..], |line, _| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "https://example.com/a");
        assert_eq!(lines[2], "https://example.com/b");
    }

    #[test]
    fn test_for_each_line_lossy_skips_overlong_lines() {
        // One enormous "line" is skipped whole instead of exposing a truncated
        // prefix to the URL extractor or buffering the rest in memory.
        let mut data = vec![b'x'; MAX_LINE_BYTES * 2];
        data.push(b'\n');
        data.extend_from_slice(b"https://example.com/after\n");
        let mut lines = Vec::new();
        let line_capped = for_each_line_lossy(&data[..], |line, _| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(lines, vec!["https://example.com/after"]);
        assert!(
            line_capped,
            "the skipped line should be reported to the caller"
        );
    }

    #[test]
    fn line_at_the_cap_is_kept_and_overlong_line_does_not_consume_next() -> Result<()> {
        let mut input = vec![b'x'; MAX_LINE_BYTES];
        let mut lengths = Vec::new();
        assert!(!for_each_line_lossy(&input[..], |line, _| {
            lengths.push(line.len());
            ControlFlow::Continue(())
        })?);
        assert_eq!(lengths, [MAX_LINE_BYTES]);

        input.extend_from_slice(b"\nnext\n");
        let mut lines = Vec::new();
        assert!(for_each_line_lossy(&input[..], |line, _| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })?);
        assert_eq!(lines, ["next"]);
        Ok(())
    }

    struct InterruptOnce {
        data: std::io::Cursor<&'static [u8]>,
        at: Option<u64>,
    }

    impl Read for InterruptOnce {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.at == Some(self.data.position()) {
                self.at = None;
                return Err(ErrorKind::Interrupted.into());
            }
            self.data.read(buf)
        }
    }

    #[test]
    fn byte_cap_probe_retries_an_interrupted_read() -> Result<()> {
        let source = InterruptOnce {
            data: std::io::Cursor::new(b"one"),
            at: Some(3),
        };
        let (urls, _, byte_capped, _, _) =
            collect_capped(source, 1, 3, |line| Some(line.to_string()))?;
        assert_eq!(urls, ["one"]);
        assert!(!byte_capped);
        Ok(())
    }

    #[test]
    fn skipping_an_overlong_line_retries_an_interrupted_read() -> Result<()> {
        let mut reader = std::io::BufReader::new(InterruptOnce {
            data: std::io::Cursor::new(b"ignored tail\nnext\n"),
            at: Some(0),
        });
        skip_to_newline(&mut reader)?;

        let mut next = String::new();
        reader.read_line(&mut next)?;
        assert_eq!(next, "next\n");
        Ok(())
    }

    #[test]
    fn test_for_each_line_lossy_strips_a_leading_utf8_bom() {
        // A leading UTF-8 BOM must not hide the first URL.
        let data = b"\xef\xbb\xbfhttps://example.com/a\nhttps://example.com/b\n";
        let mut lines = Vec::new();
        for_each_line_lossy(&data[..], |line, _| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(
            lines,
            vec!["https://example.com/a", "https://example.com/b"]
        );
    }

    #[test]
    fn test_for_each_line_lossy_only_strips_the_bom_at_the_start() {
        // A BOM-looking sequence later in the file is data, not a marker.
        let data = "a\n\u{feff}b\n".as_bytes();
        let mut lines = Vec::new();
        for_each_line_lossy(data, |line, _| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(lines, vec!["a", "\u{feff}b"]);
    }

    #[test]
    fn test_url_cap_flag_reflects_a_dropped_url_not_a_trailing_line() {
        // A trailing blank or comment line does not count toward the URL cap.
        let data = b"https://example.com/a\nhttps://example.com/b\n\n# done\n";
        let (urls, url_capped, _, _, _) = collect_capped(&data[..], 2, MAX_FILE_BYTES, |line| {
            let t = line.trim();
            (t.starts_with("http://") || t.starts_with("https://")).then(|| t.to_string())
        })
        .unwrap();
        assert_eq!(urls.len(), 2);
        assert!(!url_capped, "nothing was dropped, so nothing was truncated");

        // A third URL past the cap is a genuine truncation.
        let data = b"https://example.com/a\nhttps://example.com/b\nhttps://example.com/c\n";
        let (urls, url_capped, _, _, _) = collect_capped(&data[..], 2, MAX_FILE_BYTES, |line| {
            let t = line.trim();
            (t.starts_with("http://") || t.starts_with("https://")).then(|| t.to_string())
        })
        .unwrap();
        assert_eq!(urls.len(), 2);
        assert!(url_capped);
    }

    #[test]
    fn url_cap_stops_reading_after_the_first_dropped_record() -> std::io::Result<()> {
        let data = &b"https://example.com/kept\nhttps://example.com/dropped\n"[..];
        let remainder = &b"https://example.com/unread\n"[..];

        for byte_limit in [data.len() as u64, u64::MAX] {
            let mut tail = remainder;
            let (urls, url_capped, byte_capped, _, _) =
                collect_capped(data.chain(&mut tail), 1, byte_limit, |line| {
                    Some(line.to_string())
                })?;
            assert_eq!(urls, ["https://example.com/kept"]);
            assert!(url_capped);
            assert!(!byte_capped);
            assert_eq!(
                tail, remainder,
                "reading should stop before the next record"
            );
        }

        let unterminated = &data[..data.len() - 1];
        let (urls, url_capped, byte_capped, last_fragment, _) =
            collect_capped(unterminated, 1, unterminated.len() as u64, |line| {
                Some(line.to_string())
            })?;
        assert_eq!(urls, ["https://example.com/kept"]);
        assert!(url_capped);
        assert!(!byte_capped);
        assert!(!last_fragment);
        Ok(())
    }

    #[test]
    fn test_byte_cap_drops_an_unterminated_partial_url() {
        let complete = b"https://example.com/complete\n";
        let partial = b"https://example.net/partial\n";
        let mut data = complete.to_vec();
        data.extend_from_slice(partial);
        let max_bytes = (complete.len() + 12) as u64;

        let (urls, _, byte_capped, _, _) = collect_capped(&data[..], 10, max_bytes, |line| {
            let trimmed = line.trim();
            (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                .then(|| trimmed.to_string())
        })
        .unwrap();

        assert!(byte_capped);
        assert_eq!(urls, vec!["https://example.com/complete"]);
    }

    #[test]
    fn test_exact_byte_cap_keeps_an_unterminated_final_url() {
        let data = b"https://example.com/final";
        let (urls, url_capped, byte_capped, final_fragment_url, _) =
            collect_capped(&data[..], 10, data.len() as u64, |line| {
                let trimmed = line.trim();
                (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                    .then(|| trimmed.to_string())
            })
            .unwrap();

        assert_eq!(urls, vec!["https://example.com/final"]);
        assert!(!url_capped);
        assert!(!byte_capped);
        assert!(final_fragment_url);
    }

    #[test]
    fn test_compressed_warc_uses_warc_extraction_rules() -> Result<()> {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        let first_record = concat!(
            "WARC/1.0\n",
            "WARC-Type: response\n",
            "WARC-Target-URI: https://example.com/archive\n",
            "Content-Length: 80\n\n",
            "body text mentioning https://example.net/inline\n",
        );
        let second_record = concat!(
            "WARC/1.0\n",
            "WARC-Type: response\n",
            "WARC-Target-URI: https://example.org/second\n\n",
        );
        let warc = format!("{first_record}{second_record}");
        let plain = tempfile::Builder::new().suffix(".warc").tempfile()?;
        std::fs::write(plain.path(), &warc)?;
        let compressed = tempfile::Builder::new().suffix(".warc.gz").tempfile()?;
        let mut compressed_members = Vec::new();
        for record in [first_record, second_record] {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(record.as_bytes())?;
            compressed_members.extend_from_slice(&encoder.finish()?);
        }
        std::fs::write(compressed.path(), compressed_members)?;

        let plain_urls = read_urls_from_file(plain.path())?;
        let compressed_urls = read_urls_from_file(compressed.path())?;
        assert_eq!(compressed_urls, plain_urls);
        assert_eq!(
            plain_urls,
            vec!["https://example.com/archive", "https://example.org/second"]
        );
        Ok(())
    }

    #[test]
    fn test_compressed_warc_bzip2_is_reported_as_unsupported() -> Result<()> {
        let compressed = tempfile::Builder::new().suffix(".warc.bz2").tempfile()?;
        std::fs::write(compressed.path(), b"BZh91AY&SY\0\0\0\0")?;

        assert_eq!(detect_file_format(compressed.path()), FileFormat::Warc);
        let error = read_urls_from_file(compressed.path()).unwrap_err();
        assert!(error.to_string().contains("bzip2 input is not supported"));
        Ok(())
    }

    #[test]
    fn test_for_each_line_lossy_no_trailing_newline() {
        let data = b"https://example.com/a\nhttps://example.com/b";
        let mut lines = Vec::new();
        for_each_line_lossy(&data[..], |line, _| {
            lines.push(line.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(
            lines,
            vec!["https://example.com/a", "https://example.com/b"]
        );
    }
}
