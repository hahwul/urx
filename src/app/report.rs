//! Everything urx draws for the operator rather than for a downstream pipe.
//!
//! The split matters: URL results go to stdout so they can be piped, while the
//! run header and the stats table go to stderr (or to the transient progress
//! region) so they never contaminate that stream.

use anyhow::Context;
use std::collections::BTreeMap;
use std::path::Path;

use crate::cli::Args;
use crate::output::{self, UrlData};
use crate::runner::ProviderStats;

/// Force-disable colour when `--no-color` or the `NO_COLOR` env var is set, on
/// both stdout (the URL output) and stderr (the progress UI). With neither set,
/// each keeps `console`'s TTY auto-detection. `NO_COLOR` disables on mere
/// presence (any value, including empty), matching how `console` itself
/// detects it (`env::var("NO_COLOR").is_ok()`).
pub fn configure_colors(args: &Args) {
    if args.no_color || std::env::var_os("NO_COLOR").is_some() {
        console::set_colors_enabled(false);
        console::set_colors_enabled_stderr(false);
    }
}

/// Build the standalone run header drawn above the live progress region: a bold
/// teal `urx` wordmark riding the bars' 2-space gutter, the scan context in the
/// section-label tone, then a dimmed teal rule trailing out to a fixed width. No
/// box corners — it reads as a rule, never an unclosed frame (the header is
/// transient and cleared when the scan ends). Padding is measured from the plain
/// text so colour codes never enter the width math; `console` strips the hues
/// automatically when colour is off.
pub fn render_header(n_domains: usize, n_providers: usize) -> String {
    use console::style;
    const RAIL_W: usize = 58;
    let dword = if n_domains == 1 { "domain" } else { "domains" };
    let pword = if n_providers == 1 {
        "provider"
    } else {
        "providers"
    };
    let rest = format!(" · scanning {n_domains} {dword} · {n_providers} {pword} ");
    // Visible cells before the rule (plain): "  "(2) + "urx"(3) + rest.
    let used = 2 + 3 + rest.chars().count();
    let pad = RAIL_W.saturating_sub(used).max(3);
    format!(
        "{}{}{}{}",
        "  ",
        style("urx").true_color(0x5a, 0xd1, 0xcd).bold(),
        style(rest).true_color(0xa7, 0xb6, 0xc2),
        style("─".repeat(pad)).true_color(0x5a, 0xd1, 0xcd).dim(),
    )
}

/// Render the per-provider summary table to stderr (so it doesn't pollute
/// stdout when callers pipe URL results into other tools).
pub fn print_provider_stats(stats: &[ProviderStats]) {
    if stats.is_empty() {
        return;
    }
    eprintln!("{}", render_provider_stats(stats));
}

/// The per-provider summary table, as text.
fn render_provider_stats(stats: &[ProviderStats]) -> String {
    // The name column grows to the longest label rather than staying fixed:
    // "Robots.txt (archived)" overflowed the old 18-column slot and pushed
    // its numbers out of line with every other row.
    let width = stats
        .iter()
        .map(|s| s.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(18);
    let mut out = String::from("\nProvider stats:\n");
    out.push_str(&format!(
        "  {:<width$}  {:>8}  {:>8}  {:>7}  {:>10}\n",
        "provider", "urls", "partial", "errors", "elapsed"
    ));
    out.push_str(&format!(
        "  {:<width$}  {:>8}  {:>8}  {:>7}  {:>10}\n",
        "-".repeat(width),
        "--------",
        "--------",
        "-------",
        "----------"
    ));
    for s in stats {
        // A provider cut off by --max-time / Ctrl-C is called out: every count
        // on its row is a floor, not a total, and without the marker a run that
        // was stopped mid-fetch reads exactly like one that finished.
        out.push_str(&format!(
            "  {:<width$}  {:>8}  {:>8}  {:>7}  {:>10}{}\n",
            s.name,
            s.url_count,
            s.partial_count,
            s.error_count,
            format_elapsed(s.elapsed),
            if s.aborted { "  (aborted)" } else { "" }
        ));
    }
    out
}

/// Sub-second durations read better in milliseconds; anything longer in
/// seconds.
fn format_elapsed(elapsed: std::time::Duration) -> String {
    let ms = elapsed.as_millis();
    if ms >= 1000 {
        format!("{:.2}s", elapsed.as_secs_f64())
    } else {
        format!("{ms}ms")
    }
}

/// Filename extension matching `--format`; plain and wordlist are `.txt`.
pub fn output_dir_extension(format: output::Format) -> &'static str {
    match format {
        output::Format::Json => "json",
        output::Format::Jsonl => "jsonl",
        output::Format::Csv => "csv",
        output::Format::Plain | output::Format::Wordlist => "txt",
    }
}

fn output_file_identity(path: &Path) -> Option<same_file::Handle> {
    if !path.is_file() {
        return None;
    }
    // Use the same access as output so write-only files can be compared too.
    let file = std::fs::OpenOptions::new().write(true).open(path).ok()?;
    same_file::Handle::from_file(file).ok()
}

/// Group URLs by their host and write one file per domain into `dir`.
/// URLs that fail to parse a host (rare after filtering) land in
/// `_unknown.<ext>` so nothing is silently dropped.
pub fn write_per_domain_output(
    urls: &[UrlData],
    dir: &Path,
    aggregate_path: Option<&Path>,
    format: output::Format,
    silent: bool,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create output directory: {}", dir.display()))?;

    let mut grouped: BTreeMap<String, Vec<&UrlData>> = BTreeMap::new();
    for entry in urls {
        let host = url::Url::parse(&entry.url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "_unknown".to_string());
        grouped.entry(host).or_default().push(entry);
    }

    let ext = output_dir_extension(format);
    let aggregate = aggregate_path.and_then(|path| std::fs::canonicalize(path).ok());
    let aggregate_file = aggregate.as_deref().and_then(output_file_identity);

    let mut errors = Vec::new();
    for (host, entries) in &grouped {
        let path = dir.join(format!("{host}.{ext}"));
        let same_output = aggregate.as_ref().is_some_and(|aggregate| {
            std::fs::canonicalize(&path).is_ok_and(|resolved| {
                &resolved == aggregate
                    || aggregate_file.as_ref().is_some_and(|handle| {
                        output_file_identity(&resolved).as_ref() == Some(handle)
                    })
            })
        });
        if same_output {
            errors.push(format!("{} would overwrite --output", path.display()));
        } else if let Err(error) = format.output(entries, Some(path.clone()), silent) {
            errors.push(format!("{}: {error:#}", path.display()));
        }
    }

    anyhow::ensure!(errors.is_empty(), "{}", errors.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::plain;
    use std::time::Duration;

    #[test]
    fn empty_output_still_rejects_a_file_as_the_output_directory() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let error = write_per_domain_output(&[], file.path(), None, output::Format::Plain, true)
            .expect_err("the output directory is a regular file");
        assert!(error
            .to_string()
            .contains("Failed to create output directory"));
        Ok(())
    }

    #[test]
    fn a_failed_host_output_reports_its_path_and_other_hosts_are_written() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let invalid_destination = dir.path().join("example.com.txt");
        std::fs::create_dir(&invalid_destination)?;
        let urls = [
            UrlData::new("https://example.com/a".into()),
            UrlData::new("https://other.test/b".into()),
        ];

        let error = write_per_domain_output(
            &urls,
            dir.path(),
            Some(dir.path()),
            output::Format::Plain,
            true,
        )
        .expect_err("a directory cannot be written as a file");
        assert!(error.to_string().contains("example.com.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.test.txt"))?,
            "https://other.test/b\n"
        );
        Ok(())
    }

    #[test]
    fn test_render_header_line() {
        let p = plain(&render_header(3, 5));
        // Standalone rule header: 2-space gutter, bold `urx` wordmark, scan
        // context, then a trailing rule out to a fixed 58 columns. No box.
        assert!(p.starts_with("  urx · scanning 3 domains · 5 providers "));
        assert!(p.ends_with('─'));
        assert!(!p.starts_with('╭') && !p.ends_with('╮'));
        assert_eq!(p.chars().count(), 58);
        let one = plain(&render_header(1, 1));
        assert!(one.contains("scanning 1 domain · 1 provider "));
    }

    #[test]
    fn test_render_header_keeps_a_minimum_rule_when_context_is_long() {
        // A huge count would otherwise push the rule to zero width and make the
        // header read as truncated.
        let p = plain(&render_header(usize::MAX, usize::MAX));
        assert!(p.ends_with("───"), "{p}");
    }

    #[test]
    fn test_format_elapsed_switches_unit_at_one_second() {
        assert_eq!(format_elapsed(Duration::from_millis(0)), "0ms");
        assert_eq!(format_elapsed(Duration::from_millis(999)), "999ms");
        assert_eq!(format_elapsed(Duration::from_millis(1000)), "1.00s");
        assert_eq!(format_elapsed(Duration::from_millis(1500)), "1.50s");
    }

    #[test]
    fn test_stats_table_flags_a_provider_that_was_cut_off() {
        // Regression: a provider aborted by --max-time was rendered exactly
        // like one that finished — same columns, no marker — so a truncated run
        // read as a complete one.
        let rows = [
            ProviderStats {
                name: "Wayback Machine".to_string(),
                url_count: 1_200,
                partial_count: 1,
                error_count: 0,
                elapsed: Duration::from_secs(90),
                aborted: true,
            },
            ProviderStats {
                name: "OTX".to_string(),
                url_count: 3,
                partial_count: 0,
                error_count: 0,
                elapsed: Duration::from_millis(120),
                aborted: false,
            },
        ];

        let table = render_provider_stats(&rows);
        let wayback = table
            .lines()
            .find(|l| l.contains("Wayback Machine"))
            .unwrap();
        assert!(wayback.contains("90.00s"), "{wayback}");
        assert!(wayback.ends_with("(aborted)"), "{wayback}");

        let otx = table.lines().find(|l| l.contains("OTX")).unwrap();
        assert!(!otx.contains("aborted"), "{otx}");
    }

    #[test]
    fn test_output_dir_extension() {
        use output::Format;
        assert_eq!(output_dir_extension(Format::Json), "json");
        assert_eq!(output_dir_extension(Format::Jsonl), "jsonl");
        assert_eq!(output_dir_extension(Format::Csv), "csv");
        assert_eq!(output_dir_extension(Format::Plain), "txt");
        assert_eq!(output_dir_extension(Format::Wordlist), "txt");
    }

    #[test]
    fn test_write_per_domain_output_groups_by_host() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let urls = vec![
            UrlData::new("https://example.com/a".to_string()),
            UrlData::new("https://example.com/b".to_string()),
            UrlData::new("https://other.test/x".to_string()),
            UrlData::new("not-a-url".to_string()),
        ];

        write_per_domain_output(&urls, dir.path(), None, output::Format::Plain, true)?;

        let example = std::fs::read_to_string(dir.path().join("example.com.txt"))?;
        assert!(example.contains("https://example.com/a"));
        assert!(example.contains("https://example.com/b"));

        let other = std::fs::read_to_string(dir.path().join("other.test.txt"))?;
        assert!(other.contains("https://other.test/x"));

        // Unparseable URLs land in _unknown.txt instead of being dropped.
        let unknown = std::fs::read_to_string(dir.path().join("_unknown.txt"))?;
        assert!(unknown.contains("not-a-url"));
        Ok(())
    }

    #[test]
    fn per_host_csv_preserves_row_order_and_uses_each_hosts_columns() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let urls = [
            UrlData::new("https://example.com/z".into()),
            UrlData::new("https://other.test/x".into()),
            UrlData::with_status("https://example.com/a".into(), "200 OK".into())
                .with_sources(vec!["cc".into(), "otx".into()]),
        ];

        write_per_domain_output(&urls, dir.path(), None, output::Format::Csv, true)?;

        assert_eq!(
            std::fs::read_to_string(dir.path().join("example.com.csv"))?,
            "url,status,sources\nhttps://example.com/z,,\nhttps://example.com/a,200 OK,cc|otx\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.test.csv"))?,
            "url\nhttps://other.test/x\n"
        );
        Ok(())
    }

    #[test]
    fn test_write_per_domain_output_creates_missing_dir() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let nested = base.path().join("nested/output/dir");
        let urls = vec![UrlData::new("https://example.com/a".to_string())];

        write_per_domain_output(&urls, &nested, None, output::Format::Json, true)?;

        assert!(nested.is_dir());
        let example = std::fs::read_to_string(nested.join("example.com.json"))?;
        assert!(example.starts_with('['));
        assert!(example.contains("https://example.com/a"));
        Ok(())
    }
}
