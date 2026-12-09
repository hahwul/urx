use futures::stream::{self, StreamExt};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::cli::Args;
use crate::filters::ExtractedLinkFilter;
use crate::network::{NetConfig, NetworkScope, NetworkSettings, RateLimiter};
use crate::output;
use crate::progress::ProgressManager;
use crate::testers::Tester;
use crate::utils::verbose_print;

/// Helper function to apply network settings to a tester
pub fn apply_network_settings_to_tester(tester: &mut dyn Tester, settings: &NetworkSettings) {
    if settings.scope == NetworkScope::Providers {
        return;
    }

    tester.with_network(NetConfig {
        // Testers request the target, so the user's headers go along; the
        // archive replayer strips them again.
        http: settings.http_config(settings.headers.clone()),
        retries: settings.retries,
        rate_limit: settings.rate_limit.and_then(RateLimiter::new),
    });
}

/// Process URLs with tester components (status checker, link extractor, etc.)
pub async fn process_urls_with_testers(
    transformed_urls: Vec<String>,
    args: &Args,
    progress_manager: &ProgressManager,
    testers: Vec<Box<dyn Tester>>,
    should_check_status: bool,
    link_filter: Option<Arc<ExtractedLinkFilter>>,
) -> Vec<output::UrlData> {
    verbose_print(args, "Applying testing options...");

    let test_bar = progress_manager.create_test_bar(transformed_urls.len());
    test_bar.set_message("Preparing URL testing...");

    // Keep at most `--parallel` chunks in flight and advance progress as
    // each URL finishes.
    let parallel = args.parallel.max(1) as usize;
    let total = transformed_urls.len() as u64;
    let completed = Arc::new(AtomicU64::new(0));

    let verbose = args.verbose;
    let check_status = should_check_status;
    // All of these discover URLs inside fetched bodies; any subset may be in
    // the tester list after the status checker.
    let extract_links =
        args.extract_links || args.extract_js_endpoints || args.archive_body || args.expand_specs;
    let silent = args.silent;
    // An unresolved status fails an allowlist. It passes a denylist and
    // is reported as a failed check.
    let drop_unresolved = !args.include_status.is_empty();

    let url_chunks: Vec<Vec<String>> = transformed_urls
        .chunks(10)
        .map(|chunk| chunk.to_vec())
        .collect();

    // Per-URL diagnostics belong on stderr, above the live region — stdout is
    // the URL list a caller pipes onward.
    let notifier = progress_manager.notifier();

    let chunk_results: Vec<(Vec<output::UrlData>, Vec<String>)> =
        stream::iter(url_chunks.into_iter().map(|url_vec| {
            let testers_clone: Vec<_> = testers.iter().map(|t| t.clone_box()).collect();
            let test_bar = test_bar.clone();
            let completed = Arc::clone(&completed);
            let link_filter = link_filter.clone();
            let notifier = notifier.clone();

            async move {
                let mut result_urls = Vec::new();
                // Primary URLs the status filter turned away. A page linking
                // to one must not bring it back unchecked.
                let mut rejected = Vec::new();

                for url in url_vec {
                    let mut status_result = None;
                    let mut links_result: Option<Vec<output::UrlData>> = None;

                    for (i, tester) in testers_clone.iter().enumerate() {
                        match tester.test_url(&url).await {
                            Ok(results) => {
                                if i == 0 && check_status {
                                    status_result = Some(results);
                                } else if extract_links {
                                    links_result.get_or_insert_with(Vec::new).extend(results);
                                }
                            }
                            Err(e) => {
                                if verbose && !silent {
                                    notifier.note(format!("Error testing URL {url}: {e}"));
                                }
                            }
                        }
                    }

                    if let Some(status_urls) = status_result {
                        if status_urls.is_empty() {
                            rejected.push(url.clone());
                        }
                        result_urls.extend(status_urls);
                    } else {
                        if check_status {
                            if drop_unresolved {
                                rejected.push(url.clone());
                            } else {
                                let url_data = output::UrlData::with_status(
                                    url.clone(),
                                    "Status check failed".to_string(),
                                );
                                result_urls.push(url_data);
                            }
                        } else {
                            let url_data = output::UrlData::new(url.clone());
                            result_urls.push(url_data);
                        }
                    }

                    // Apply the same filters and views to discovered and input URLs.
                    if let Some(link_urls) = links_result {
                        for link in link_urls {
                            match &link_filter {
                                Some(f) => {
                                    if let Some(kept) = f.accept(&link.url) {
                                        result_urls.push(output::UrlData::new(kept));
                                    }
                                }
                                None => result_urls.push(link),
                            }
                        }
                    }

                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    test_bar.set_position(done.min(total));
                }

                (result_urls, rejected)
            }
        }))
        .buffer_unordered(parallel)
        .collect()
        .await;

    let mut new_urls = Vec::new();
    let mut rejected = HashSet::new();
    for (urls, turned_away) in chunk_results {
        new_urls.extend(urls);
        rejected.extend(turned_away);
    }
    new_urls.retain(|u| !rejected.contains(&u.url));

    // Deduplicate here because testers can discover the same URL on multiple pages.
    new_urls.sort_by(|a, b| a.url.cmp(&b.url));
    new_urls.dedup_by(|dropped, kept| {
        if dropped.url != kept.url {
            return false;
        }
        // Keep the checked record so deduplication preserves its response metadata.
        if kept.status.is_none() && dropped.status.is_some() {
            std::mem::swap(kept, dropped);
        }
        true
    });

    test_bar.finish_with_message(format!("Testing complete, found {} URLs", new_urls.len()));

    if args.verbose && !args.silent {
        progress_manager.note(format!(
            "Testing complete, final URL count: {}",
            new_urls.len()
        ));
    }

    new_urls
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{HostValidator, UrlFilter};
    use crate::output::UrlData;
    use crate::testers::urls;
    use crate::utils::UrlTransformer;
    use anyhow::Result;

    /// Records the network settings it was handed.
    #[derive(Clone, Default)]
    struct MockTester {
        net: Option<NetConfig>,
    }

    #[async_trait::async_trait]
    impl Tester for MockTester {
        fn clone_box(&self) -> Box<dyn Tester> {
            Box::new(self.clone())
        }

        async fn test_url(&self, _url: &str) -> Result<Vec<UrlData>> {
            Ok(Vec::new())
        }

        fn with_network(&mut self, net: NetConfig) {
            self.net = Some(net);
        }
    }

    /// A tester whose every request fails, standing in for an unreachable host.
    #[derive(Clone, Default)]
    struct FailingTester;

    #[async_trait::async_trait]
    impl Tester for FailingTester {
        fn clone_box(&self) -> Box<dyn Tester> {
            Box::new(self.clone())
        }

        async fn test_url(&self, url: &str) -> Result<Vec<UrlData>> {
            Err(anyhow::anyhow!("connection refused for {url}"))
        }
    }

    async fn run_failing_status_check(argv: &[&str]) -> Vec<output::UrlData> {
        use clap::Parser;
        let args = Args::parse_from(argv);
        let progress = ProgressManager::new(true);
        process_urls_with_testers(
            vec!["https://example.com/a".to_string()],
            &args,
            &progress,
            vec![Box::new(FailingTester)],
            true,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn test_include_status_drops_urls_whose_status_never_resolved() {
        let out =
            run_failing_status_check(&["urx", "--is", "200", "--silent", "example.com"]).await;
        assert!(out.is_empty(), "{out:?}");
    }

    #[tokio::test]
    async fn test_plain_check_status_still_reports_the_failure() {
        let out =
            run_failing_status_check(&["urx", "--check-status", "--silent", "example.com"]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status.as_deref(), Some("Status check failed"));
    }

    #[tokio::test]
    async fn test_exclude_status_keeps_urls_whose_status_never_resolved() {
        let out =
            run_failing_status_check(&["urx", "--es", "404", "--silent", "example.com"]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status.as_deref(), Some("Status check failed"));
    }

    /// A tester that returns a fixed set of "extracted links" for any URL.
    #[derive(Clone)]
    struct FixedLinkTester(Vec<String>);

    #[async_trait::async_trait]
    impl Tester for FixedLinkTester {
        fn clone_box(&self) -> Box<dyn Tester> {
            Box::new(self.clone())
        }

        async fn test_url(&self, _url: &str) -> Result<Vec<UrlData>> {
            Ok(self.0.iter().cloned().map(UrlData::new).collect())
        }
    }

    async fn run_extract_links(
        argv: &[&str],
        discovered: &[&str],
        link_filter: Option<Arc<ExtractedLinkFilter>>,
    ) -> Vec<String> {
        use clap::Parser;
        let args = Args::parse_from(argv);
        let progress = ProgressManager::new(true);
        let tester = FixedLinkTester(discovered.iter().map(|s| s.to_string()).collect());
        process_urls_with_testers(
            vec!["https://example.com/seed".to_string()],
            &args,
            &progress,
            vec![Box::new(tester)],
            false,
            link_filter,
        )
        .await
        .into_iter()
        .map(|d| d.url)
        .collect()
    }

    #[tokio::test]
    async fn test_extracted_links_obey_the_extension_filter() {
        let mut filter = UrlFilter::new();
        filter.with_extensions(vec!["js".to_string()]);
        let link_filter = Some(Arc::new(ExtractedLinkFilter::new(
            filter,
            UrlTransformer::default(),
            None,
        )));

        let out = run_extract_links(
            &[
                "urx",
                "--extract-links",
                "-e",
                "js",
                "--silent",
                "example.com",
            ],
            &[
                "https://example.com/app.js",
                "https://example.com/index.html",
            ],
            link_filter,
        )
        .await;

        assert!(
            out.contains(&"https://example.com/app.js".to_string()),
            "{out:?}"
        );
        assert!(
            !out.contains(&"https://example.com/index.html".to_string()),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn test_extracted_links_obey_host_validation() {
        let link_filter = Some(Arc::new(ExtractedLinkFilter::new(
            UrlFilter::new(),
            UrlTransformer::default(),
            Some(HostValidator::new(&["example.com".to_string()], false)),
        )));

        let out = run_extract_links(
            &["urx", "--extract-links", "--silent", "example.com"],
            &[
                "https://example.com/kept",
                "https://ads.tracker.net/beacon",
                "https://cdn.other.org/lib.js",
            ],
            link_filter,
        )
        .await;

        assert!(
            out.contains(&"https://example.com/kept".to_string()),
            "{out:?}"
        );
        assert!(
            !out.iter()
                .any(|u| u.contains("tracker.net") || u.contains("other.org")),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn test_extracted_links_are_transformed_like_the_rest() {
        let transformer = UrlTransformer {
            show_only_path: true,
            ..Default::default()
        };
        let link_filter = Some(Arc::new(ExtractedLinkFilter::new(
            UrlFilter::new(),
            transformer,
            None,
        )));

        let out = run_extract_links(
            &[
                "urx",
                "--extract-links",
                "--show-only-path",
                "--silent",
                "example.com",
            ],
            &["https://example.com/a/b?q=1"],
            link_filter,
        )
        .await;

        assert!(out.contains(&"/a/b".to_string()), "{out:?}");
    }

    #[tokio::test]
    async fn test_link_and_js_extractor_results_are_both_kept() {
        use clap::Parser;
        let args = Args::parse_from([
            "urx",
            "--extract-links",
            "--extract-js-endpoints",
            "--silent",
            "example.com",
        ]);
        let progress = ProgressManager::new(true);
        let links = FixedLinkTester(vec!["https://example.com/from-html".to_string()]);
        let endpoints = FixedLinkTester(vec!["https://example.com/api/from-js".to_string()]);
        let out: Vec<String> = process_urls_with_testers(
            vec!["https://example.com/seed".to_string()],
            &args,
            &progress,
            vec![Box::new(links), Box::new(endpoints)],
            false,
            None,
        )
        .await
        .into_iter()
        .map(|d| d.url)
        .collect();

        assert!(
            out.contains(&"https://example.com/from-html".to_string()),
            "{out:?}"
        );
        assert!(
            out.contains(&"https://example.com/api/from-js".to_string()),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn test_no_link_filter_keeps_links_verbatim() {
        // Without --extract-links no filter is built, so nothing changes for
        // callers that pass None.
        let out = run_extract_links(
            &["urx", "--extract-links", "--silent", "example.com"],
            &["https://elsewhere.test/x"],
            None,
        )
        .await;
        assert!(
            out.contains(&"https://elsewhere.test/x".to_string()),
            "{out:?}"
        );
    }

    #[test]
    fn test_apply_network_settings_to_tester_honours_scope() {
        for (scope, applied) in [
            (NetworkScope::All, true),
            (NetworkScope::Testers, true),
            (NetworkScope::Providers, false),
        ] {
            let mut tester = MockTester::default();
            let settings = NetworkSettings {
                timeout: 60,
                retries: 5,
                insecure: true,
                proxy: Some("http://proxy:8080".to_string()),
                proxy_auth: Some("user:pass".to_string()),
                rate_limit: Some(2.0),
                scope,
                ..Default::default()
            };

            apply_network_settings_to_tester(&mut tester, &settings);

            let Some(net) = tester.net else {
                assert!(!applied, "{scope:?}");
                continue;
            };
            assert!(applied, "{scope:?}");
            assert_eq!(net.http.timeout, 60);
            assert_eq!(net.retries, 5);
            assert!(net.http.insecure);
            assert_eq!(net.http.proxy.as_deref(), Some("http://proxy:8080"));
            assert_eq!(net.http.proxy_auth.as_deref(), Some("user:pass"));
            assert!(net.rate_limit.is_some());
        }
    }

    #[tokio::test]
    async fn test_extracted_links_are_deduplicated() {
        use clap::Parser;
        let args = Args::parse_from(["urx", "--extract-links", "--silent", "example.com"]);
        let progress = ProgressManager::new(true);
        let tester = FixedLinkTester(vec![
            "https://example.com/contact".to_string(),
            "https://example.com/about".to_string(),
        ]);

        // Three seed pages, each yielding the same two links.
        let out = process_urls_with_testers(
            vec![
                "https://example.com/p1".to_string(),
                "https://example.com/p2".to_string(),
                "https://example.com/p3".to_string(),
            ],
            &args,
            &progress,
            vec![Box::new(tester)],
            false,
            None,
        )
        .await;

        let urls: Vec<String> = out.into_iter().map(|d| d.url).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/about".to_string(),
                "https://example.com/contact".to_string(),
                "https://example.com/p1".to_string(),
                "https://example.com/p2".to_string(),
                "https://example.com/p3".to_string(),
            ],
            "{urls:?}"
        );
    }

    /// A status checker that always reports 200 for whatever it is given.
    #[derive(Clone)]
    struct OkStatusTester;

    #[async_trait::async_trait]
    impl Tester for OkStatusTester {
        fn clone_box(&self) -> Box<dyn Tester> {
            Box::new(self.clone())
        }
        async fn test_url(&self, url: &str) -> Result<Vec<UrlData>> {
            Ok(vec![UrlData {
                title: Some("Title".to_string()),
                ..UrlData::with_status(url.to_string(), "200 OK".to_string())
            }])
        }
    }

    #[tokio::test]
    async fn test_dedup_keeps_the_entry_carrying_the_status() {
        // A URL that was status-checked and then rediscovered by the extractor
        // appeared twice — once with its status, once bare. Collapsing the two
        // must not throw the status away.
        use clap::Parser;
        let args = Args::parse_from([
            "urx",
            "--check-status",
            "--extract-links",
            "--silent",
            "example.com",
        ]);
        let progress = ProgressManager::new(true);

        let out = process_urls_with_testers(
            vec![
                "https://example.com/a".to_string(),
                "https://example.com/b".to_string(),
            ],
            &args,
            &progress,
            vec![
                Box::new(OkStatusTester),
                // Every page links to /b, so a bare /b sorts beside the
                // checked one — on either side of it.
                Box::new(FixedLinkTester(vec!["https://example.com/b".to_string()])),
            ],
            true,
            None,
        )
        .await;

        assert_eq!(out.len(), 2, "{out:?}");
        for entry in &out {
            assert_eq!(entry.status.as_deref(), Some("200 OK"), "{entry:?}");
            assert_eq!(entry.title.as_deref(), Some("Title"), "{entry:?}");
        }
    }

    /// A status checker that filters out `/old`, as `--exclude-status 404`
    /// would, and passes everything else with 200.
    #[derive(Clone)]
    struct RejectOldTester;

    #[async_trait::async_trait]
    impl Tester for RejectOldTester {
        fn clone_box(&self) -> Box<dyn Tester> {
            Box::new(self.clone())
        }
        async fn test_url(&self, url: &str) -> Result<Vec<UrlData>> {
            Ok(if url.ends_with("/old") {
                Vec::new()
            } else {
                vec![UrlData::with_status(url.to_string(), "200 OK".to_string())]
            })
        }
    }

    #[tokio::test]
    async fn test_status_filtered_url_is_not_brought_back_by_a_link() {
        use clap::Parser;
        let args = Args::parse_from([
            "urx",
            "--exclude-status",
            "404",
            "--extract-links",
            "--silent",
            "example.com",
        ]);
        let progress = ProgressManager::new(true);

        let out = process_urls_with_testers(
            vec![
                "https://example.com/".to_string(),
                "https://example.com/old".to_string(),
            ],
            &args,
            &progress,
            vec![
                Box::new(RejectOldTester),
                Box::new(FixedLinkTester(vec!["https://example.com/old".to_string()])),
            ],
            true,
            None,
        )
        .await;

        let urls: Vec<&str> = out.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, vec!["https://example.com/"], "{out:?}");
    }

    #[tokio::test]
    async fn test_input_urls_pass_through_when_statuses_are_not_consumed() {
        // With should_check_status false, a tester still runs (it may be the
        // link extractor) but its output must not replace the input list.
        use crate::test_support::{build_test_args, MockStatusChecker};

        let testers: Vec<Box<dyn Tester>> = vec![Box::new(MockStatusChecker::new(vec![
            "https://example.com/result1".to_string(),
            "https://example.com/result2".to_string(),
        ]))];

        let input_urls = vec![
            "https://example.com/page1".to_string(),
            "https://example.com/page2".to_string(),
        ];

        let result = process_urls_with_testers(
            input_urls,
            &build_test_args(),
            &ProgressManager::new(true),
            testers,
            false,
            None,
        )
        .await;

        let urls: Vec<String> = result.iter().map(|d| d.url.clone()).collect();
        assert_eq!(urls.len(), 2);
        assert!(urls.contains(&"https://example.com/page1".to_string()));
        assert!(urls.contains(&"https://example.com/page2".to_string()));
    }

    #[tokio::test]
    async fn custom_headers_reach_the_target_but_never_the_archive() {
        use crate::network::CustomHeaders;
        use crate::testers::{ArchiveBodyExtractor, ArchiveCapture, LinkExtractor};

        let settings = NetworkSettings {
            headers: CustomHeaders::parse(
                &["X-Trace: urx".to_string()],
                Some("session=secret"),
                Some("urx-test/1"),
            )
            .unwrap(),
            ..Default::default()
        };

        // The link extractor requests URLs from the target, so it must send
        // them...
        let mut server = mockito::Server::new_async().await;
        let target = server
            .mock("GET", "/page")
            .match_header("x-trace", "urx")
            .match_header("cookie", "session=secret")
            .match_header("user-agent", "urx-test/1")
            .with_status(200)
            .with_header("content-type", "text/html")
            .with_body(r#"<a href="/found">x</a>"#)
            .expect(1)
            .create_async()
            .await;

        let mut extractor = LinkExtractor::new();
        apply_network_settings_to_tester(&mut extractor, &settings);
        let links = extractor
            .test_url(&format!("{}/page", server.url()))
            .await
            .map(urls)
            .unwrap();
        assert_eq!(links, vec![format!("{}/found", server.url())]);
        // Mockito answers 501 when no mock matches, so a missed header would
        // have produced no links at all. `assert` pins the reason.
        target.assert();

        // ...and the archive replayer must not: its requests go to the Wayback
        // Machine, and `session=secret` is the *target's* credential.
        let mut archive = mockito::Server::new_async().await;
        let replay = archive
            .mock("GET", mockito::Matcher::Any)
            .match_header("cookie", mockito::Matcher::Missing)
            .match_header("x-trace", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "text/html")
            .with_body(r#"<a href="/archived">x</a>"#)
            .expect(1)
            .create_async()
            .await;

        let mut replayer = ArchiveBodyExtractor::new(
            [(
                "https://example.com/gone".to_string(),
                ArchiveCapture {
                    timestamp: "20200101000000".to_string(),
                    digest: Some("D1".to_string()),
                },
            )]
            .into_iter()
            .collect(),
            10,
        );
        apply_network_settings_to_tester(&mut replayer, &settings);
        replayer.with_origin(archive.url());
        let found = replayer
            .test_url("https://example.com/gone")
            .await
            .map(urls)
            .unwrap();
        assert_eq!(found, vec!["https://example.com/archived".to_string()]);
        replay.assert();
    }
}
