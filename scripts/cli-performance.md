The CLI changes start from `32bbedc46238a6e0a8e5a98aacdf9b07530d0684` on `main`.
The rounds below address local processing, allocation and output behavior.

| Round | Change |
| --- | --- |
| 1 | Prepare path filters only when configured |
| 2 | Borrow lowercase ASCII URLs for substring filters |
| 3 | Reject substring and regex exclusions before path parsing |
| 4 | Sort filtered unique URLs without a temporary merge buffer |
| 5 | Determine CSV columns without formatting values |
| 6 | Append escaped CSV fields directly into their row |
| 7 | Reuse the CSV row buffer throughout batch output |
| 8 | Borrow plain fields that contain no controls |
| 9 | Build plain metadata without allocating a String for each field or an intermediate Vec |
| 10 | Write plain source and metadata suffixes without format temporaries |
| 11 | Reuse the plain output row allocation |
| 12 | Serialize JSON and JSON Lines directly to the output writer |
| 13 | Buffer batch stdout while preserving final flush errors and closed pipes |
| 14 | Buffer streamed destinations and flush at the existing batch boundary |
| 15 | Keep streaming file output from changing global color settings |
| 16 | Normalize the batch vector in place and avoid stable-sort scratch space |
| 17 | Skip query-token allocation when the raw query is already sorted |
| 18 | Clone a normalized path only when its trailing slash needs removal |
| 19 | Reuse the parsed URL serialization when normalization finishes |
| 20 | Extract views for one URL without first copying the whole URL |
| 21 | Reuse the batch vector for host, path, and parameter views |
| 22 | Adopt the first input file vector instead of copying its entries |
| 23 | Sniff file signatures with a stack buffer while preserving pipe bytes |
| 24 | Avoid allocating a provider name already recorded for a URL |
| 25 | Avoid cloning content digests already present in aggregated metadata |
| 26 | Validate capture timestamps before allocating them |
| 27 | Parse help and artifact commands before creating Tokio worker threads |
| 28 | Borrow normalized lowercase hosts during target validation |
| 29 | Stop CSV layout inspection once all optional columns are present |
| 30 | Synchronize CDX cancellation regression tests on a completed first page |
| 31 | Measure retry backoff independently of lazy HTTP client construction |
| 32 | Use adaptive stable sorting for path views after measuring sorted runs |

The rounds were checked in groups with the existing filter, output, transformer,
reader, metadata and runner tests. Additional integration coverage checks raw
query tokens across normalization and the host, path and parameter views.
The signature test checks that short inputs keep their original bytes.

For an offline comparison, build the baseline and candidate with the same
Rust toolchain and release settings, then run the script from the repository root.

```sh
python3 scripts/benchmark_cli.py /path/to/baseline /path/to/candidate \
  --repeat 5 --output /path/to/results.json
```

Python 3.11+ and Linux are required. The default fixture contains 100,000
deterministic URLs on reserved example domains. Use `--rows` to change its size,
`--repeat` to set the number of timed runs, and repeated `--case` flags to select
cases. Each case has one excluded warm-up per binary. Execution order alternates,
output hashes must match, and
`wait4` records CPU time and peak RSS separately for every process.
Both executables receive `urx` as argv[0], keeping generated help comparable.
The JSON report retains all samples. Timing includes process startup and output writing. Memory values
include input collection and the run's metadata map, beyond the changed code.
Very small startup cases can include the launcher's memory footprint in peak RSS.

The file cases make no HTTP requests. They measure local processing and output
costs. Provider latency and throughput depend on the remote services and are
outside this benchmark.

The final comparison used 500,000 URLs and three timed runs for `plain_file`,
`plain_stdout`, `csv`, `normalize` and `path_view`. Startup commands used eleven
timed runs with `--rows 2`. The pull request records the measured medians.
Time samples varied, so the results describe these workloads and this environment.

Production checks use the repository's Cargo commands.

```sh
cargo build --locked
cargo build --release --locked
cargo test --locked
cargo test --locked --all-features
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo doc --workspace --all-features --no-deps --document-private-items
```

