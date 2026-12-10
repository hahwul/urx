//! Incremental output: emit URLs as providers report them, instead of holding
//! the whole run in memory and printing once at the end.
//!
//! The batch path exists because several features genuinely need the complete
//! result set — `--merge-endpoint` folds URLs together, the cache diffs against
//! a previous run, the testers re-request every URL. Streaming trades those away
//! for latency: `urx big-target.com --stream | grep admin` starts producing
//! matches as soon as the first provider answers, rather than after the slowest
//! one finishes.
//!
//! Every URL still passes the same filters as a batch run — [`StreamSink`] runs
//! the very same [`UrlFilter`], [`UrlTransformer`], and [`HostValidator`] the
//! batch path builds, through the [`ExtractedLinkFilter`] that gates extracted
//! links, so the two cannot drift apart. What differs is ordering:
//! streamed output arrives in provider-completion order and is therefore
//! unsorted, where batch output is sorted.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use super::{Format, UrlData};
use crate::filters::{ExtractedLinkFilter, HostValidator, UrlFilter};
use crate::providers::UrlRecord;
use crate::utils::UrlTransformer;

/// A sink that filters, deduplicates, and writes URLs as they arrive.
///
/// Cloneable state lives behind mutexes so the concurrent per-provider tasks in
/// [`crate::runner::process_domains`] can all emit into it.
pub struct StreamSink {
    links: ExtractedLinkFilter,
    /// URLs already written, in post-transform form — this is what makes the
    /// stream deduplicated despite never holding the full result set.
    seen: Mutex<HashSet<String>>,
    writer: Mutex<Box<dyn Write + Send>>,
    format: Format,
    emitted: AtomicUsize,
    /// Set once the destination stops accepting writes — `urx --stream | head`
    /// closes the pipe long before the providers are done. Later batches are
    /// then dropped instead of re-attempting a write that can only fail again.
    closed: AtomicBool,
    /// A write failure other than a closed pipe (disk full, `-o` on a dying
    /// mount). It closes the sink too, and is kept for [`StreamSink::finish`]
    /// so the run can still fail once it has wound down.
    failure: Mutex<Option<anyhow::Error>>,
}

impl StreamSink {
    /// Build a sink writing to `writer` in `format`.
    ///
    /// `format` must be one the streaming path supports — see
    /// [`format_supports_streaming`]; anything else is rejected by the CLI
    /// before we get here.
    pub fn new(
        filter: UrlFilter,
        transformer: UrlTransformer,
        host_validator: Option<HostValidator>,
        format: Format,
        writer: Box<dyn Write + Send>,
    ) -> Result<Self> {
        let sink = StreamSink {
            links: ExtractedLinkFilter::new(filter, transformer, host_validator),
            seen: Mutex::new(HashSet::new()),
            writer: Mutex::new(writer),
            format,
            emitted: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            failure: Mutex::new(None),
        };

        // CSV needs its header up front. A streamed run carries no status, no
        // sources and no capture metadata (all three require the batch path),
        // so the layout is fixed and can be written before the first row.
        if format == Format::Csv {
            let header = super::formatter::csv_header(&super::formatter::CsvLayout::default());
            let mut w = sink.lock_writer();
            let wrote = w
                .write_all(header.as_bytes())
                .and_then(|()| w.flush())
                .map(|()| true)
                .or_else(broken_pipe_is_ok);
            drop(w);
            if !wrote.context("Failed to write CSV header")? {
                sink.closed.store(true, Ordering::Relaxed);
            }
        }

        Ok(sink)
    }

    /// A poisoned mutex here means another emitter panicked mid-write. The
    /// already-written output is still valid, so recover the guard and keep
    /// going rather than taking the whole run down.
    fn lock_writer(&self) -> std::sync::MutexGuard<'_, Box<dyn Write + Send>> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_seen(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Filter, transform, dedup and write a batch of freshly fetched records.
    /// Returns how many were newly written.
    ///
    /// Capture metadata is deliberately dropped here. Streaming prints a URL on
    /// first sighting, before the providers that would widen its
    /// `first_seen`/`last_seen` range have answered, so any metadata written
    /// now could be contradicted by a later batch — the same reason
    /// `--show-sources` is rejected in streaming mode.
    ///
    /// Output is flushed before returning: when stdout is a pipe it is block
    /// buffered, so without an explicit flush a downstream `grep` would see
    /// nothing until the buffer filled — which would defeat the whole point.
    ///
    /// A failed write closes the sink (see [`StreamSink::is_closed`]); one that
    /// is not a closed pipe is held for [`StreamSink::finish`].
    pub fn emit(&self, records: &[UrlRecord]) -> Result<usize> {
        if self.closed.load(Ordering::Relaxed) {
            return Ok(0);
        }

        let mut batch: Vec<UrlData> = Vec::new();

        {
            let mut seen = self.lock_seen();
            for transformed in records.iter().filter_map(|r| self.links.accept(&r.url)) {
                if seen.insert(transformed.clone()) {
                    batch.push(UrlData::new(transformed));
                }
            }
        }

        if batch.is_empty() {
            return Ok(0);
        }

        let mut w = self.lock_writer();
        // An emitter can have closed the destination while we waited for it.
        if self.closed.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let written = (|| -> std::io::Result<bool> {
            for entry in &batch {
                let formatted = self.format.format(entry, false);
                w.write_all(formatted.as_bytes())?;
            }
            w.flush()?;
            Ok(true)
        })()
        .or_else(broken_pipe_is_ok);

        match written.context("Failed to write streamed output") {
            Ok(true) => {}
            // `urx --stream | head -1`: the consumer has what it wanted. Stop
            // emitting quietly instead of failing the whole run.
            Ok(false) => {
                self.closed.store(true, Ordering::Relaxed);
                return Ok(0);
            }
            Err(e) => {
                self.closed.store(true, Ordering::Relaxed);
                self.failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(e);
                return Ok(0);
            }
        }

        self.emitted.fetch_add(batch.len(), Ordering::Relaxed);
        Ok(batch.len())
    }

    /// Total URLs written so far.
    pub fn emitted(&self) -> usize {
        self.emitted.load(Ordering::Relaxed)
    }

    /// Whether the destination stopped accepting writes. The runner stops the
    /// providers on this: nothing they fetch from here on can be delivered.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// The write failure that closed the sink, if any. A closed pipe is not one.
    pub fn finish(&self) -> Result<()> {
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        failure.map_or(Ok(()), Err)
    }
}

/// Map a closed destination onto `Ok(false)` and leave every other I/O error
/// alone. A downstream `head`/`grep -q` closing the pipe is how a streaming CLI
/// is normally stopped, not a failure to report.
fn broken_pipe_is_ok(e: std::io::Error) -> std::io::Result<bool> {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        Ok(false)
    } else {
        Err(e)
    }
}

/// Whether `format` can be produced incrementally.
///
/// `json` cannot: it wraps entries in one array and separates them with commas,
/// so the writer must know which entry is last. `jsonl` is the streaming
/// equivalent and is what the CLI points users to.
pub fn format_supports_streaming(format: Format) -> bool {
    matches!(format, Format::Plain | Format::Jsonl | Format::Csv)
}

/// Why `format` cannot be produced incrementally, phrased as the error the CLI
/// shows. Lives next to [`format_supports_streaming`] so the list of formats and
/// the reason each one is out of it stay in one place.
pub fn streaming_format_error(format: Format) -> String {
    let reason = match format {
        Format::Wordlist => {
            "it emits each term once across the whole run, so no term can be \
             known to be new until every URL has arrived"
        }
        _ => {
            "it wraps every entry in one array, so the writer must know which entry is \
             last. Use --format jsonl for line-delimited JSON"
        }
    };
    let name = clap::ValueEnum::to_possible_value(&format).expect("no skipped variants");
    format!(
        "--stream cannot produce --format {}: {reason}.",
        name.get_name()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_wordlist_cannot_be_streamed_and_says_why() {
        assert!(!format_supports_streaming(Format::Wordlist));
        let err = streaming_format_error(Format::Wordlist);
        assert!(err.contains("--format wordlist"), "{err}");
        assert!(err.contains("every URL has arrived"), "{err}");
        // The json reason is about the array wrapper, not about term dedup.
        let json = streaming_format_error(Format::Json);
        assert!(json.contains("one array"), "{json}");
        assert!(json.contains("--format jsonl"), "{json}");
    }

    /// The streaming path reads only the URL of each record, so tests feed it
    /// bare ones.
    fn records(urls: &[&str]) -> Vec<UrlRecord> {
        urls.iter()
            .map(|u| UrlRecord::bare((*u).to_string()))
            .collect()
    }

    /// A writer that keeps everything in memory so tests can assert on bytes.
    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn sink_with(format: Format, buf: SharedBuf) -> StreamSink {
        StreamSink::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            None,
            format,
            Box::new(buf),
        )
        .unwrap()
    }

    #[test]
    fn test_emits_urls_immediately() {
        let buf = SharedBuf::default();
        let sink = sink_with(Format::Plain, buf.clone());

        assert_eq!(sink.emit(&records(&["https://a.com/1"])).unwrap(), 1);
        // Written before any later batch arrives — that is the whole point.
        assert_eq!(buf.contents(), "https://a.com/1\n");

        assert_eq!(sink.emit(&records(&["https://a.com/2"])).unwrap(), 1);
        assert_eq!(buf.contents(), "https://a.com/1\nhttps://a.com/2\n");
        assert_eq!(sink.emitted(), 2);
    }

    #[test]
    fn test_dedupes_across_batches() {
        // Two providers reporting the same URL must not print it twice.
        let buf = SharedBuf::default();
        let sink = sink_with(Format::Plain, buf.clone());

        sink.emit(&records(&["https://a.com/x"])).unwrap();
        let second = sink.emit(&records(&["https://a.com/x"])).unwrap();

        assert_eq!(second, 0);
        assert_eq!(buf.contents(), "https://a.com/x\n");
        assert_eq!(sink.emitted(), 1);
    }

    #[test]
    fn test_applies_the_same_filters_as_batch_mode() {
        let buf = SharedBuf::default();
        let mut filter = UrlFilter::new();
        filter.with_extensions(vec!["js".to_string()]);
        let sink = StreamSink::new(
            filter,
            UrlTransformer::default(),
            None,
            Format::Plain,
            Box::new(buf.clone()),
        )
        .unwrap();

        sink.emit(&records(&[
            "https://a.com/app.js",
            "https://a.com/index.html",
        ]))
        .unwrap();

        assert_eq!(buf.contents(), "https://a.com/app.js\n");
    }

    #[test]
    fn test_dedupes_on_the_transformed_url() {
        // With --normalize-url these two collapse to one; the stream must not
        // print both just because the raw strings differ.
        let buf = SharedBuf::default();
        let transformer = UrlTransformer {
            normalize_url: true,
            ..Default::default()
        };
        let sink = StreamSink::new(
            UrlFilter::new(),
            transformer,
            None,
            Format::Plain,
            Box::new(buf.clone()),
        )
        .unwrap();

        sink.emit(&records(&["https://a.com/p?b=2&a=1"])).unwrap();
        let again = sink.emit(&records(&["https://a.com/p/?a=1&b=2"])).unwrap();

        assert_eq!(again, 0);
        assert_eq!(buf.contents(), "https://a.com/p?a=1&b=2\n");
    }

    #[test]
    fn test_host_validation_is_enforced() {
        let buf = SharedBuf::default();
        let sink = StreamSink::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            Some(HostValidator::new(&["a.com".to_string()], false)),
            Format::Plain,
            Box::new(buf.clone()),
        )
        .unwrap();

        sink.emit(&records(&["https://a.com/keep", "https://evil.com/drop"]))
            .unwrap();

        assert_eq!(buf.contents(), "https://a.com/keep\n");
    }

    #[test]
    fn test_jsonl_emits_one_standalone_object_per_line() {
        let buf = SharedBuf::default();
        let sink = sink_with(Format::Jsonl, buf.clone());

        sink.emit(&records(&["https://a.com/1", "https://a.com/2"]))
            .unwrap();

        let out = buf.contents();
        // No array wrapper, no trailing commas: each line parses on its own.
        for line in out.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(v.get("url").is_some(), "{line}");
        }
        assert_eq!(out.lines().count(), 2);
    }

    #[test]
    fn test_csv_header_written_once_before_rows() {
        let buf = SharedBuf::default();
        let sink = sink_with(Format::Csv, buf.clone());

        sink.emit(&records(&["https://a.com/1"])).unwrap();
        sink.emit(&records(&["https://a.com/2"])).unwrap();

        let out = buf.contents();
        assert_eq!(out.lines().next().unwrap(), "url");
        assert_eq!(out.matches("url\n").count(), 1, "{out}");
        assert_eq!(out.lines().count(), 3);
    }

    /// A writer that fails with `kind`, either on the write itself or only when
    /// it flushes. Both shapes are real: an unbuffered pipe rejects the write,
    /// while a buffered one accepts it and only fails at the flush.
    struct FailingWriter {
        kind: std::io::ErrorKind,
        only_on_flush: bool,
    }

    impl FailingWriter {
        fn on_write(kind: std::io::ErrorKind) -> Self {
            Self {
                kind,
                only_on_flush: false,
            }
        }

        fn on_flush(kind: std::io::ErrorKind) -> Self {
            Self {
                kind,
                only_on_flush: true,
            }
        }

        fn error(&self) -> std::io::Error {
            std::io::Error::new(self.kind, "synthetic failure")
        }
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.only_on_flush {
                Ok(buf.len())
            } else {
                Err(self.error())
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(self.error())
        }
    }

    #[test]
    fn test_closed_pipe_stops_the_stream_instead_of_failing_the_run() {
        // `urx target --stream | head -1`: the consumer stops reading long
        // before the providers finish. That used to bubble up as
        // "Failed to write streamed URL: Broken pipe" and fail the whole run.
        let sink = StreamSink::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            None,
            Format::Plain,
            Box::new(FailingWriter::on_write(std::io::ErrorKind::BrokenPipe)),
        )
        .unwrap();

        assert_eq!(sink.emit(&records(&["https://a.com/1"])).unwrap(), 0);
        // Later batches are dropped without retrying a write that cannot work.
        assert_eq!(sink.emit(&records(&["https://a.com/2"])).unwrap(), 0);
        assert_eq!(sink.emitted(), 0);
        // Closed, so the runner stops fetching — but not a failure.
        assert!(sink.is_closed());
        assert!(sink.finish().is_ok());
    }

    #[test]
    fn an_emitter_waiting_for_the_writer_stops_when_the_sink_closes() {
        use std::time::{Duration, Instant};

        let buf = SharedBuf::default();
        let sink = sink_with(Format::Plain, buf.clone());
        let url = "https://example.com/waiting";

        std::thread::scope(|scope| {
            let writer = sink.lock_writer();
            let emitter = scope.spawn(|| sink.emit(&records(&[url])));
            let deadline = Instant::now() + Duration::from_secs(5);
            // Once deduplication has seen this URL, the emitter has passed
            // the first closed check but still cannot acquire the writer.
            let queued = loop {
                if sink.lock_seen().contains(url) {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            sink.closed.store(true, Ordering::Relaxed);
            drop(writer);

            assert!(queued, "emitter did not reach the writer lock");
            assert_eq!(emitter.join().unwrap().unwrap(), 0);
        });
        assert!(buf.contents().is_empty());
    }

    #[test]
    fn test_a_pipe_that_closes_at_flush_time_also_stops_the_stream() {
        // The sink flushes after every batch (that is what makes streaming
        // useful downstream), so on a buffered destination the closed pipe
        // surfaces there rather than on the write.
        let sink = StreamSink::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            None,
            Format::Plain,
            Box::new(FailingWriter::on_flush(std::io::ErrorKind::BrokenPipe)),
        )
        .unwrap();

        assert_eq!(sink.emit(&records(&["https://a.com/1"])).unwrap(), 0);
        assert_eq!(sink.emit(&records(&["https://a.com/2"])).unwrap(), 0);
        assert_eq!(sink.emitted(), 0);
    }

    #[test]
    fn test_a_real_write_failure_is_still_reported() {
        let sink = StreamSink::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            None,
            Format::Plain,
            Box::new(FailingWriter::on_write(std::io::ErrorKind::StorageFull)),
        )
        .unwrap();

        assert_eq!(sink.emit(&records(&["https://a.com/1"])).unwrap(), 0);
        // The sink closes so the run stops, and the failure is kept — cause
        // included — for the exit code, which used to stay 0.
        assert!(sink.is_closed());
        let err = sink.finish().unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Failed to write streamed output"), "{msg}");
        assert!(msg.contains("synthetic failure"), "{msg}");
    }

    #[test]
    fn test_csv_header_on_a_closed_pipe_does_not_fail_construction() {
        // The CSV header is written from the constructor, so it needs the same
        // treatment: `urx target --stream -f csv | head -0` must not error.
        let sink = StreamSink::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            None,
            Format::Csv,
            Box::new(FailingWriter::on_write(std::io::ErrorKind::BrokenPipe)),
        )
        .unwrap();
        assert_eq!(sink.emit(&records(&["https://a.com/1"])).unwrap(), 0);
    }

    #[test]
    fn test_format_supports_streaming() {
        assert!(format_supports_streaming(Format::Plain));
        assert!(format_supports_streaming(Format::Jsonl));
        assert!(format_supports_streaming(Format::Csv));
        // json needs to know the last entry to close its array.
        assert!(!format_supports_streaming(Format::Json));
    }
}
