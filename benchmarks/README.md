# Files performance baseline

`jwm-files-benchmark` runs the existing production Rust profiling examples and
optional native GTK paint benchmark. It records individual samples and derives
nearest-rank P50, P95, and P99. With five samples P95 and P99 are both the maximum.
Use at least 20 samples for exploratory comparisons and retain the raw receipts.

```sh
benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite directory,preview --output artifacts/files-benchmark/core

benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite ui --ui-entries 100000 --output artifacts/files-benchmark/ui

benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite directory,ui,switches \
  --directory-entries 100,1000,10000,100000,1000000 \
  --ui-entries 100,1000,10000,100000,1000000 --scroll-frames 120 \
  --output artifacts/files-benchmark/full-local

benchmarks/jwm-files-benchmark --samples 20 --profile release \
  --suite ui,switches --ui-backend wayland --ui-entries 1000,10000,100000,1000000 \
  --scroll-frames 120 --output artifacts/files-benchmark/wayland
```

Choose the Rust toolchain with `--toolchain 1.92.0` or another installed supported
toolchain. Core profiling requires the dependencies described by
`crates/jwm_file_core/build.rs`. GTK profiling additionally needs GTK4 development
libraries, Xvfb, `xvfb-run`, and `dbus-run-session`. Each command builds with
`--locked` before collecting timings. Rust builds and filesystem fixture creation
are excluded from the reported product intervals. The whole-command durations
remain in the command receipts for troubleshooting.

Place the output directory on the storage device to measure. The runner sets
`TMPDIR` to a private fixture directory under that output directory. Core and GTK
examples create their own disposable subdirectories there. The runner requires
an empty output directory and removes its fixtures afterward. It preserves raw
stdout/stderr and the JSON report after failures. No desktop associations or
current session settings are changed.

The directory suite uses `directory_latency --staged` and preserves each eager
and staged sample at every `--directory-entries` size. By default it runs 100,
1,000, 10,000 and 100,000 entries. The example verifies that both complete
snapshots match and the provisional prefix matches the exact start of the
complete listing. These times cover local provider work. When GNU `time` is
available the command receipt also gives maximum process RSS, including fixture
creation and correctness checks. The opt-in million-entry case creates a
million native empty files and needs sufficient inodes, disk space and memory.

The preview suite uses `preview_profile` with alternating fit/original order and
a 640×480 viewport. Its default fixture is the repository's orientation JPEG.
Supply `--image /absolute/path/4k.jpg` to measure a larger PNG or JPEG. Each image
is identified by byte length and SHA-256. The reported RGBA byte count describes
the decoded image buffer. Use a process memory profiler to measure total resident
memory.

The UI suite starts an independent Xvfb and D-Bus session without service
autostart. X11 clients use Xvfb directly. `--ui-backend wayland` requires Sway
and runs GTK natively against a private Sway compositor with the Pixman renderer.
The runner gives GTK disposable XDG directories and uses
`bench_ui::fresh_window_benchmark` at each `--ui-entries` size. Raw per-child
receipts capture the first correct row paint, committed listing paint and
process peak RSS through the committed frame. The trace flag adds instrumentation
overhead. `--scroll-frames` optionally collects 60 to 400 consecutive intervals
between GTK after-paint callbacks that confirm viewport movement, using a 48 px
adjustment per tick in the first child at each size. Scroll work follows the
paint and memory measurements. Hardware presentation, display scanout, input
latency and ordinary application cold launch need separate measurements.

The `switches` suite times 1,000 confirmed directory changes in the main Files
window. Each switch checks the committed row count and native marker and waits
for that marker to paint inside the visible list. It also submits 1,000 rapid
requests in groups of ten and checks that each group commits its final request.
Model notifications check both provisional rows and committed rows for stale
results. The report preserves all sequential latencies, process peak RSS and
the exact switch and stale-event counts.

All supplied suites use warm filesystem caches. The runner never drops kernel
caches. Its metadata records CPU, total memory, kernel, filesystem and storage
inventory, GTK and Rust versions, git revision and dirty state, build profile,
fixture and renderer. An unavailable metadata probe retains its diagnostic
instead of inventing a value. When the storage source is virtual or layered,
record the host storage separately before comparing hardware.

`report.json` uses schema version 2 and contains `environment`, `configuration`,
`commands`, `measurements`, and `unmeasured`. Each measurement includes `samples`,
`sample_count`, `unit`, `percentile_method`, `p50`, `p95`, `p99`, `minimum`, `maximum`,
and scope metadata. The top-level `status` is `passed` only after every selected
suite completes, every expected raw receipt is present and the recorded sources
and checkout stay stable. Command receipts include raw output SHA-256 hashes.
Each subprocess has an adjustable `--timeout` and the runner terminates its
process group when it times out.

A successful run establishes the selected measurements. Cold-cache experiments,
transfer and search workloads, thumbnail memory, remote providers, physical
display measurements and sustained multi-task runs have separate acceptance
scopes. The JSON `unmeasured` list preserves the outstanding dimensions for the
selected run.

## Compare two staged provider builds

Build and retain the baseline and candidate `directory_latency` release binaries
using the same copy of the observer example and the same Rust toolchain. Record
the source revisions used for each build. Then run the comparison on an output
path on the device being measured.

```sh
benchmarks/jwm-files-scan-ab \
  --baseline /tmp/files-baseline/directory_latency --baseline-revision "$baseline_commit" \
  --candidate /tmp/files-candidate/directory_latency --candidate-revision "$candidate_commit" \
  --entries 100000,1000000 --samples 30 --output artifacts/files-benchmark/staged-ab
```

The observers open the same temporary directory and warm it independently.
Pairs alternate execution order, and each sample checks its complete snapshot
and any published prefix against the warmed eager reference. The driver records
both binaries' SHA-256, the common directory identity, raw samples, and paired
bootstrap intervals for the median and P95 differences. Use `--cpu` to pin both
observers to the same allowed logical CPU on a mixed-core host. Run `--trace`
separately to attribute time to enumeration, sorting, merging and metadata.

## Compare fresh GTK windows and the first grid switch

Build `jwm-files` test binaries with the same `bench_ui.rs` probe and toolchain.
Run the comparison in a private display session. For Wayland, place
`bash benchmarks/run-files-bench-wayland.sh` before the driver and select
`--backend wayland`.

```sh
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
  benchmarks/jwm-files-gtk-ab --backend x11 \
  --baseline /tmp/files-baseline/jwm-files-test --baseline-revision "$baseline_commit" \
  --candidate /tmp/files-candidate/jwm-files-test --candidate-revision "$candidate_commit" \
  --entries 100,1000,100000 --samples 30 --output artifacts/files-benchmark/gtk-ab
```

The driver starts each child with a disposable profile. It warms both binaries
on the same fixture and alternates their order. Each child confirms the first
correct list row, the committed list and the first painted grid after switching.
The first two timings include fresh client startup. The grid timing starts at
the view action. `--trace` adds phase logs for a separate diagnostic run.
Use `--grid-scroll-frames 120` for a separate run that collects grid client
after-paint intervals after the switch. It preserves the individual intervals
in stdout and compares one nearest-rank P95 per child across paired trials.

Replace `--entries` with `--thumbnail-images 1000,10000` to benchmark mixed
directories. Each fixture has the requested number of valid PNG and JPEG files,
the same number of ordinary text files and the first-row marker. The child
confirms visible thumbnails at both ends of the grid, then revisits the top
and verifies a cache reply. The report retains worker decode timing, cache
replies, queue and cache peaks, process RSS and the native paint receipts.
Keep the same diagnostic hooks in both builds for this comparison.

## Foreground durable copy

Build the opt-in release worker and use one binary for both arms. The
baseline calls the ordinary durable Copy service with proof off, and the
reversible arm records the same proof used by Files. Each trial receives a
fresh process, operation store, and destination in the selected filesystem.
The separate operation-store fixtures are under `/tmp` by default. Set
`--state-root` to measure with another trusted state filesystem.

```bash
cargo +1.92.0 build --manifest-path crates/jwm_file_ops/Cargo.toml --locked \
  --release --features copy-benchmark --example copy_throughput

benchmarks/jwm-files-copy-ab \
  --binary crates/jwm_file_ops/target/release/examples/copy_throughput \
  --fixture-root /path/on/test/filesystem --sizes-gb 1,10,100 --samples 20 \
  --cache-state warm --output artifacts/files-benchmark/copy-warm
```

Use `--cache-state cold` and a separate output directory for source-page
eviction via `POSIX_FADV_DONTNEED`. The driver checks sampled source pages
with `mincore` immediately before each process. Warm trials read the whole
source first. Device caches and destination page residency are uncontrolled.
The fixture is fully written and independently SHA-256 verified. The
largest requested file must fit alongside one output and a 256 MiB reserve.
`--fixture-bytes` gives a small smoke run with its own size unit.

The worker times issued-key and journal preparation, staging with
checkpoints, publication through the synced journal receipt, optional proof
capture, and closing through the terminal record. The driver checks phase
totals, independent input and output hashes, and actual allocated bytes
outside that interval. The raw process receipts also record user and
system CPU time. `report.json` preserves both arms' P50, P95, P99 and
paired differences alongside the filesystem, fixture and binary hash.

For an implementation comparison, add `--reference-binary /path/to/previous-worker`
and `--reference-revision COMMIT`. Both workers run with proof enabled. The
report retains each binary's hash and associates every raw command with the
reference or candidate measurement.

## Compare Knowledge retrieval with Training Studio

The paired probe calls JWM's production `TextIndex` and Training Studio's native
Rust `Library::search_content` on the same disposable corpus. Supply a local
Training Studio checkout. Both implementations run in one release executable
with independent private profiles.

```sh
python3 benchmarks/knowledge-retrieval.py \
  --studio /path/to/training-studio --distractors 100 \
  --lockfile /tmp/knowledge-probe.Cargo.lock \
  --output artifacts/knowledge-retrieval-108.json

python3 benchmarks/knowledge-retrieval.py \
  --studio /path/to/training-studio --scenario engineering \
  --lockfile /tmp/knowledge-probe.Cargo.lock \
  --output artifacts/knowledge-retrieval-engineering.json

python3 -m unittest discover -s benchmarks -p test_knowledge_retrieval.py -v
```

The first command saves the resolved dependency lockfile. Subsequent commands
reuse it with `cargo build --locked`. Preserve that file alongside the results
when comparing machines or revisions. Schema 3 JSON includes its SHA-256, Rust
version, platform, checkout revisions and dirty state. Building and writing the
corpus are excluded from query timing. JWM's initial index build is timed
separately. Each endpoint receives one warm-up per query followed by seven
samples, alternating execution order. The first submission of each query is
timed separately with the same five-result limit. These first submissions run
after index/profile setup with warm filesystem caches and JWM executes first.
They measure first API submissions and do not measure machine cold-cache startup.
New receipts capture the checkout state immediately before and after compilation,
the executable SHA-256 and a separate state after measurement. The source state
includes a hash of tracked and untracked Rust, SQL, manifest and lock files under
the crates directory. These fields expose concurrent source changes during a
long measurement and identify the binary that actually ran.
The measured executable is copied into the private fixture before execution,
so another benchmark build cannot replace it while the run starts.

Use `--jwm-source-shards 3` for a native lexical attachment-partition check.
It retains every original document path and byte, orders paths by SHA-256 and
copies them into three uneven JWM attachments with weights 1, 2 and 3. The
receipt records source counts and an assignment hash. For Cranfield the counts
are 233, 467 and 700. Training Studio keeps the identical combined corpus.
Compare the resulting JWM ranks with a current single-attachment run using the
same qrels. Equal-score root/path tie ordering may change. This option is
restricted to native lexical measurements and does not request model inference.

The synthetic scenario checks four shared literal cases across English,
Chinese, Unicode and identifiers. Two cases exercise dispersed terms and title
ranking. Two cases exercise code and log coverage. Its aggregate weights these
eight information needs equally. The `by_scope` metrics preserve separate
shared-literal, shared-relevance and capability results. Newer incidental
mentions deliberately challenge relevance ranking. Increasing `--distractors`
past 1500 also exercises Studio's bounded scan.

The engineering scenario copies ten unmodified repository reports of 4–164 KB.
It includes twelve queries with independently specified source-grounded
judgments in `fixtures/knowledge-engineering-qrels.json`. These are agent-authored
judgments that require independent human review before supporting broader
quality claims. Ten literal queries cover real engineering details and two
queries use dispersed terms. Supporting passages include text beyond 64 KB.
Actual report modification times are preserved. Corpus paths, byte sizes and
SHA-256 values, the qrels hash, JWM's production body-index limit and relevant
passage offsets are retained for inspection.

Use an external corpus and its own judgments with the following command.
The qrels file explicitly lists every document to copy under the source directory.
Each query contains `id`, `query`, a list of `relevant` relative document paths,
and `category` set to `shared literal`, `shared relevance` or `capability`.
An optional `evidence` object maps relevant document paths to exact supporting
passages. The engineering qrels file demonstrates the format.

```sh
python3 benchmarks/knowledge-retrieval.py \
  --studio /path/to/training-studio \
  --corpus /path/to/reports --qrels /path/to/independent-qrels.json \
  --lockfile /tmp/knowledge-probe.Cargo.lock \
  --output artifacts/knowledge-retrieval-user-corpus.json
```

The driver validates query coverage, echoed judgments, seven complete samples,
finite durations and returned corpus paths before scoring. Raw results preserve
each sample's returned paths, duration, and Studio's final scan/truncation status.
Metrics report Hit@5, MRR@5, Recall@5, binary nDCG@5, query duration and any query with varying
returned paths. Repeated document rows are deduplicated for document ranking
and recall. The original five result slots remain the retrieval cutoff. Every
query sample receives equal weight.

These measurements cover offline lexical retrieval through native library APIs.
UI rendering, source browsing, remote access, PDF extraction, semantic models
and representative user judgments require additional evidence. The synthetic
ranking case treats the matching report title as more relevant than incidental
body mentions. Studio scans its sources per request and JWM reads its prebuilt
catalog. A successful document hit does not prove passage localization or
opening behavior. The relevant evidence offset makes that distinction inspectable.

For independent public relevance judgments, use the original
[Cranfield 1400 collection](https://ir.dcs.gla.ac.uk/resources/test_collections/cran/).
It has 1,400 aerodynamics abstracts, 225 original questions and expert relevance
judgments. Download the original `cran.tar.gz` from that page, then convert it
locally. The converter checks the reviewed archive SHA-256 and reads only named
members. Generated source files and relevance data stay in the chosen output
directory. The repository includes the converter and excludes collection contents.

```sh
python3 benchmarks/prepare-cranfield.py /path/to/cran.tar.gz /tmp/knowledge-cranfield
python3 benchmarks/knowledge-retrieval.py \
  --studio /path/to/training-studio \
  --corpus /tmp/knowledge-cranfield/corpus \
  --qrels /tmp/knowledge-cranfield/qrels.json \
  --lockfile /tmp/knowledge-probe.Cargo.lock --bm25-reference \
  --output artifacts/knowledge-retrieval-cranfield.json
```

All 1,400 abstracts are available to both production implementations, below
Studio's 1,500-file scan cap. Original titles and abstract text become Markdown
for both engines. Original question wording, punctuation and stop words remain.
Only whitespace is folded. Three questions exceed the shared 256-byte API limit,
so the result records their full text and exclusion reason while evaluating
all 222 eligible questions. The original sparse `.I` topic numbers differ from
the sequential question numbers used by the qrels. The converter follows the
ordinal mapping used by [ir_datasets](https://ir-datasets.com/cranfield.html).
Positive original judgment scores are relevant for binary metrics, and `-1`
judgments are excluded. No relevance labels are authored by this benchmark.

`--bm25-reference` adds an independent SQLite FTS5 BM25 reference on the identical
documents and questions. Its declared configuration uses Porter stemming,
Unicode tokenization, disjunction of all question words, and five results.
It records its implementation, SQLite version, indexing time, all result paths
and the same quality metrics. This reference helps reveal a retrieval limitation
that a comparison of two similarly constrained implementations can hide.
Each engine's individual query duration excludes reference execution.
Cranfield is a small historical English collection. Performance on it does not
establish quality on contemporary multilingual research libraries or external
SOTA benchmarks.

To evaluate the optional production hybrid search, run a separate loopback
Ollama service with cloud disabled and the installed
`qwen3-embedding:0.6b` model. The provider requires the exact model digest
`ac6da0dfba84a81fdbfbaf330198c33cd77c4cdfc53e8bc50eb581914a15621d`.
An isolated service can use an existing downloaded model directory through
`OLLAMA_MODELS`. Start it in a separate terminal and stop that owned process
after the measurement.

```sh
OLLAMA_HOST=127.0.0.1:11465 OLLAMA_NO_CLOUD=1 \
  OLLAMA_MODELS=/path/to/isolated/model-cache ollama serve

python3 benchmarks/knowledge-retrieval.py \
  --studio /path/to/training-studio \
  --corpus /tmp/knowledge-cranfield/corpus \
  --qrels /tmp/knowledge-cranfield/qrels.json \
  --lockfile /tmp/knowledge-semantic-probe.Cargo.lock \
  --bm25-reference --semantic-port 11465 \
  --output artifacts/knowledge-retrieval-cranfield-hybrid.json
```

Use a separate lockfile for the optional semantic feature. The probe calls
`SemanticIndex::rebuild` and `SemanticIndex::search` directly, requires a ready
semantic publication, and records the digest, complete document/chunk coverage,
index time, successful model batch calls, passage inputs, and exact result order.
Queries with malformed quotation marks use the production literal fallback.
The receipt identifies those queries and checks their paths against the lexical
run. Other unexpected fallbacks invalidate the measurement.
Each original question receives one first
and one warm hybrid call. Source evidence returned by the warm call is reread
and verified outside the query timing. Native lexical endpoints still receive
seven warm samples each. Hybrid metrics include their own actual sample count
and share the unchanged public relevance judgments.
For a prespecified first-call quality run, add `--semantic-query-calls 1`.
This retains every requested question and verifies its returned passages using
one production call per question. The receipt labels the measured sample as
`first`, records the actual request count and leaves first-to-warm variation
unmeasured. The default remains two calls and measures the warm repeat.

For independent Chinese questions, use DeepMind's
[XQuAD collection](https://github.com/google-deepmind/xquad), distributed under
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).
XQuAD supplies professional translations of 240 paragraphs and 1,190 original
questions with exact answer offsets. Download `xquad.zh.json` from the official
repository and convert it locally. The converter verifies the reviewed SHA-256
and every original answer offset before generating the corpus.

```sh
python3 benchmarks/prepare-xquad.py /path/to/xquad.zh.json /tmp/knowledge-xquad-zh
python3 benchmarks/knowledge-retrieval.py \
  --studio /path/to/training-studio \
  --corpus /tmp/knowledge-xquad-zh/corpus \
  --qrels /tmp/knowledge-xquad-zh/qrels.json \
  --lockfile /tmp/knowledge-probe.Cargo.lock \
  --bm25-reference --bm25-tokenizer cjk-bigram \
  --output artifacts/knowledge-retrieval-xquad-zh.json
```

All 240 Chinese paragraphs and all 1,190 questions participate. The documents
contain only original contexts followed by one newline. Article titles are
omitted, original question text is retained exactly, and every file has the same
fixed modification time. The generated attribution notice records the authors,
license and conversion. Generated collection contents remain outside the repo.
The optional `--language en` converter setting accepts the official parallel
English source using its own reviewed checksum.

The positive paragraph comes from the original QA alignment. Other paragraphs
that could answer the question remain unjudged. This conversion measures
paragraph retrieval and does not reproduce XQuAD's official answer-extraction
metric. It supplies an independent Chinese evaluation, while its small,
translated Wikipedia corpus limits claims about contemporary research files.
Public model pretraining may have included XQuAD, so this measurement cannot
establish an uncontaminated model evaluation.

The `cjk-bigram` reference splits CJK spans into overlapping character pairs
and preserves ordinary Unicode words. It uses SQLite FTS5 BM25 with an OR query,
all question tokens and no stopword removal. Its tokenization is declared in
the receipt and applies to both the reference documents and questions. The
production JWM and Training Studio calls still receive the original text.
Add `--semantic-port` with a separate semantic dependency lockfile to evaluate
the pinned production hybrid model on the same corpus and alignments.

### Grounded answer evaluation

Use the answer pipeline's real-model test to measure supported answers,
abstention, conflicting evidence and instructions found inside source passages.
Start an isolated, cloud-disabled Ollama instance with a local generating
model, then supply its exact tag and digest.

```sh
JWM_ANSWER_OLLAMA_PORT=11463 \
JWM_ANSWER_OLLAMA_MODEL='<model tag>' \
JWM_ANSWER_OLLAMA_DIGEST='<model digest>' \
JWM_ANSWER_EVAL_OUTPUT=artifacts/knowledge-answer-eval.json \
cargo test --manifest-path crates/jwm_knowledge/Cargo.toml --all-features --lib \
  answer::tests::local_ollama_grounded_qa_support_abstention_conflicts_and_instructions \
  -- --ignored --exact --nocapture
```

Set `JWM_ANSWER_EVAL_CASES` to a separate case file, such as
`crates/jwm_knowledge/src/answer/qa_heldout.json`, to evaluate other judgments.
These cases supply source passages directly. The test rereads citations,
records the case and provider hashes, and distinguishes unsupported answers
from abstentions or invalid output. A failed case produces a failing test and
stays in the JSON report.

The end-to-end QA probe follows actual retrieval with `PreparedSources`, the
configured local generator and a fresh read of every returned citation. Supply
the full English and Chinese directories produced by `prepare-xquad.py`.

```sh
python3 benchmarks/knowledge-qa.py \
  --english /tmp/knowledge-xquad-en --chinese /tmp/knowledge-xquad-zh \
  --studio /path/to/training-studio --port 11463 --embedding-port 11465 \
  --samples-per-language 32 --lockfile /tmp/knowledge-qa.Cargo.lock \
  --output artifacts/knowledge-grounded-e2e.json
```

The default generator is the digest-pinned `qwen3:4b-instruct-2507-q4_K_M`
identified in the receipt. Both loopback services must report cloud disabled.
A separate embedding port avoids swapping models when an Ollama service has
only one loaded-model slot. `--source-root` can identify a frozen copy of the
JWM source tree for a stable before/after comparison.

All 240 original paragraphs per language are indexed. Questions are selected
by the lowest SHA-256 of a fixed seed, language and original question ID before
outcomes are observed. The receipt records the exact selected questions,
original answer alignments, source/probe/lock hashes, retrieved paths, prepared
passages, raw generator outputs, final claims and citation verification.
Expected answers never select retrieval results or enter the generator input.

Public-case success requires a verified citation enclosing an original annotated
answer occurrence in its correct paragraph. This measures cited answer-span
coverage through the full pipeline. Alternative valid occurrences remain
unjudged, and the measure differs from official XQuAD exact-match/F1 scoring.
Retrieval misses, prepared-passage omissions, abstentions with answer evidence,
format/provider errors, quote drift and unmatched verified quotations are
reported separately. Optional `--adversarial` accepts prespecified authored
cases containing `question`, `sources`, `assessment` and `contains` fields,
with unsupported-answer and silently resolved conflict counts in a separate group.

The `studio-retrieval` mode calls Studio's actual content-search API and passes
its returned source paths to the same verified JWM reader and generator when
hits exist. This isolates the consequences of that retrieval path. Training
Studio supplies document retrieval in this comparison, while answer generation
belongs to the shared evaluation pipeline. Generation latency is descriptive
when other requests share the local GPU.

Add `--generation-trace artifacts/qa-generation.jsonl` with a new path to record
the byte-identical loopback requests and responses for every generation call,
including internal provider review steps. The observer forwards to the selected
local generation service, records body hashes and Base64 payloads, and closes
its private forwarding port when the run finishes. The selected questions and
model inputs remain those of the declared pipeline. A targeted
`--languages en --question-id ID --modes hybrid` run is explicitly marked as a
diagnostic and is kept separate from the fixed sampled comparison.

### Complete-paper PDF/table diagnostic

`knowledge-pdf-qasper.py` retains all 17 original QASPER development questions
in the four staged official papers (1712.00991v1, 1911.10049v2,
2003.08385v2, 1912.10011v1). Each question has its own supplied-paper scope,
implemented as a genuine isolated root containing only that complete PDF.
Derived layout/bounding-box text files never enter the index. The alternative
`--caption-corpus` arm supplies all original parsed prose and captions for the
same paper, preserving the difference in source content. Expert answers and
all annotator disagreements are retained and never enter retrieval or packing.

```sh
python3 benchmarks/knowledge-pdf-qasper.py \
  --source-root /tmp/FROZEN_SDK --modes lexical hybrid studio-retrieval studio-keyword \
  --output artifacts/knowledge-qasper-pdf-gate.json
python3 benchmarks/knowledge-pdf-qasper.py \
  --source-root /tmp/FROZEN_SDK --caption-corpus \
  --modes lexical lexical-keyword studio-retrieval studio-keyword \
  --output artifacts/knowledge-qasper-caption-gate.json
python3 benchmarks/score-knowledge-pdf-qasper.py \
  artifacts/knowledge-qasper-pdf-gate.json --output artifacts/knowledge-qasper-pdf-audit.json
```

The runner records the full frozen SDK source manifest, original PDF hashes,
input, Cargo lock, actual probe, raw ranking/prepared typed parts and original
expert references. `--generate --question-id ID` enables the unchanged pinned
local model on a declared diagnostic subset. Every accepted citation is reread
through the actual typed source API. No citation validity metric establishes
semantic correctness, arithmetic correctness, answer completeness or a safe
false-support rate. No generation is attributed to Studio. Its native retrieval
supports the shared readable prose/caption arm; an unsupported PDF format is
reported as missing capability, separately from same-format ranking quality.

Canonical text from the genuine old PDF reader and the first table-enabled
reader is byte-identical on all 50 physical pages. A causal canonical-only
ablation therefore disables only the private table-selection entry point in a
frozen copy, preserving the same reader, tokenizer and ranker. This is an
evaluation ablation, not a historical product binary. Independently downloaded
PDF versions require content validation against expert annotations. In
particular, QASPER's Estonian NER answer says five percentage points and Table4;
1911.10049v2 physical p6 is Table5 with Estonian .79/.89/.91. This question stays
in the fixed retrieval/preparation denominator but its old numeric reference
cannot grade v2 answer correctness. Original free-form annotations and separate
manually adjudicated table-coordinate questions must never be pooled into a
single official accuracy claim.

### Frozen deterministic table lookups

`fixtures/pdf-tables/official-v1.json` freezes 31 assistant-authored visually adjudicated physical
PDF diagnostics and two unchanged original QASPER transfer questions before
new native lookup outputs were observed. Its inputs-only sibling contains no
answers, coordinates, expected rows or columns. Use only the inputs file for
production calls. Four fictional contradictory-source controls and a separately
version-matched QASPER/revision diagnosis have independent fixture files.
Their cohorts and denominators must stay separate.

```sh
python3 benchmarks/knowledge-pdf-qasper.py \
  --source-root /tmp/FROZEN_SDK \
  --cases benchmarks/fixtures/pdf-tables/official-v1.inputs.json \
  --native-answer --modes lexical \
  --output artifacts/knowledge-table-fixed33-native.json
python3 benchmarks/score-knowledge-table-fixtures.py \
  --labels benchmarks/fixtures/pdf-tables/official-v1.json \
  --receipt artifacts/knowledge-table-fixed33-native.json \
  --output artifacts/knowledge-table-fixed33-score.json
```

`--native-answer` actually invokes `PreparedSources::answer` with generator
`None`; it does not synthesize `Generation::NoModel` or contact any model.
Current structured claims expose original row and column labels. The grader
requires the exact selected value, row, qualified column, physical page, source
identity and independently reread typed citation. A whole-table quotation
containing the right digits is insufficient. Missing-column safe abstention,
unsupported native grammar (`NoModel`), source/readback errors, false rejection
and wrongly bound accepted answers are reported separately. The baseline SDK
before deterministic lookup returns `NoModel` for all 33 original fixed cases.

For the fair shared-readable retrieval arm, add
`--readable-pages artifacts/knowledge-qasper-pdf-baseline/canonical.json` and
`--modes lexical lexical-keyword studio-retrieval studio-keyword`. This supplies
all canonical pages of each declared PDF to both engines, preserving complete
paper scope and the identical source bytes. It does not provide Studio with a
new answer generator. The recorded fixed33 same-format keyword baseline has
33/33 hits in each engine; full-question literal Studio search has none.

### Frozen table arithmetic and grouped headers

`fixtures/pdf-tables/operators-v1.freeze.json` pins the questions and labels.
The suite reports the 22 visual PDF diagnostics, 23 fictional controls, and
3 unchanged QASPER questions separately. Keep the complete PDFs named in the
labels file, including both versions of `1911.10049`. Generate the fictional
PDFs with `prepare-table-operator-sources.py` and `prepare-table-conflict-controls.py`.
Check the file hashes against the frozen labels before running.

```sh
python3 benchmarks/knowledge-pdf-qasper.py \
  --source-root /tmp/FROZEN_SDK --pdfs /path/to/operator-pdfs \
  --cases benchmarks/fixtures/pdf-tables/operators-v1.inputs.json \
  --native-answer --modes lexical \
  --output artifacts/knowledge-table-operators-native.json
python3 benchmarks/score-knowledge-table-operators.py \
  --labels benchmarks/fixtures/pdf-tables/operators-v1.json \
  --receipt artifacts/knowledge-table-operators-native.json \
  --output artifacts/knowledge-table-operators-score.json
```

The grader checks the operation, exact decimal result, unit, order, source
version, and both typed value citations. The runner rereads the citations and
the grader checks their cell offsets, including when different rows repeat a value.
The authored cases measure specific behaviors under controlled inputs. Use the
three expert questions to examine transfer to the original QASPER wording.

### Frozen maximum and minimum selection

Use `fixtures/pdf-tables/selection-v1.inputs.json` with the same native runner.
The freeze records 12 visually adjudicated PDF examples and 21 fictional
controls. `prepare-table-selection-sources.py` reproduces the fictional PDFs.
Keep the corresponding official PDF versions and verify their hashes against
`selection-v1.json`.

```sh
python3 benchmarks/knowledge-pdf-qasper.py \
  --source-root /tmp/FROZEN_SDK --pdfs /path/to/selection-pdfs \
  --cases benchmarks/fixtures/pdf-tables/selection-v1.inputs.json \
  --native-answer --modes lexical \
  --output artifacts/knowledge-table-selection-native.json
python3 benchmarks/score-knowledge-table-selection.py \
  --labels benchmarks/fixtures/pdf-tables/selection-v1.json \
  --receipt artifacts/knowledge-table-selection-native.json \
  --output artifacts/knowledge-table-selection-score.json
```

The selection grader checks the operation, the candidate scope and count, the
complete set of tied winners, and each winner's original cell and source range.

### Same-generator comparison with frozen PDF evidence

`knowledge-pdf-compare-generation.py` uses one frozen JWM SDK to replay the
captured M3, R3, and BM25 passages. It checks all contexts against their source
byte ranges before making any model requests. Each question uses its original
PDF and the same digest-pinned, cloud-disabled Ollama model. Native dispatch and
forced generation are recorded separately so the generator comparison uses the
same answer path in every arm. The journal retains each completed row and model
request trace before aggregation.

Supply the frozen `selection.json`, the matching PDF directory, and the receipt
for the private model server. Use the original Cargo lock file for repeated runs.

```sh
python3 benchmarks/knowledge-pdf-compare-generation.py \
  --source-root /tmp/FROZEN_SDK --target-dir /tmp/generation-build \
  --selection /path/to/selection.json --pdfs /path/to/pdfs \
  --owner /path/to/local-server-receipt.json \
  --output artifacts/knowledge-qasper-causal-generation.json
python3 benchmarks/score-qasper-grounded-generation.py \
  --selection /path/to/selection.json \
  --input artifacts/knowledge-qasper-causal-generation.json \
  --output artifacts/knowledge-qasper-causal-generation-score.json
```

Use `--context ARM PREPARATION_RECEIPT` to replay a specific captured context
under another frozen provider. The scorer tracks reference span coverage, short
exact matches, and refusals of consensus-unanswerable questions separately.

Use `--shared-corpus` with `--cases` to search all declared source PDFs together
for each question. The expected source stays out of the probe input.
`score-qasper-shared-corpus.py` reports the annotated source's rank and checks
reference coverage in passages and verified citations from that source. Use
`--readable-pages` for a separate comparison on identical extracted text.

For a passage reranking experiment, run `prepare-qasper-local-rerank.py` on
the shared native-PDF receipt and its canonical pages. The runner uses a
local ONNX cross-encoder and tokenizer. It records their hashes and selects
exact original page ranges under the same six-passage and 4,800-byte limits.
Replay the baseline and candidate using
`knowledge-pdf-compare-generation.py --shared-corpus`, with one
`--context ARM RECEIPT` per arm. The replay byte-checks each excerpt in the
common indexed corpus. To score the paired answers, supply those same
`--context` values to `score-qasper-shared-corpus.py`.

Score optional answer excerpts with `score-qasper-answer-focus.py`. The scorer
reports the full quotation and the displayed excerpt from the same generated
row. It checks the excerpt's byte range and PDF location against the verified
parent citation. Review changes in meaning separately, since exact source
bytes alone cannot establish that a shorter excerpt answers the question.

```sh
python3 benchmarks/score-qasper-answer-focus.py \
  --selection /path/to/selection.json \
  --input /path/to/baseline.json /path/to/excerpt-candidate.json \
  --arm-labels BASELINE CANDIDATE \
  --output artifacts/knowledge-qasper-focus-score.json
```

### Frozen cross-page table selections

`fixtures/pdf-tables/multipart-v1.inputs.json` contains 20 authored diagnostics.
The freeze pins the source PDFs and records the required selection, refusal,
source conflict, and characterization cases. The grader also checks the row
count for each part, the winner's physical page, and the cited end and total.

The fictional variants come from `prepare-table-multipart-sources.py`. Its
80-row reference is the repository PDF `crates/jwm_pdf/tests/fixtures/table-multipart.pdf`.
Place a copy at `/tmp/jwm-table-selection-sources-v1/selection-long-v1.pdf` before
running the source generator, then verify the hashes in `multipart-v1.json`.

```sh
python3 benchmarks/knowledge-pdf-qasper.py \
  --source-root /tmp/FROZEN_SDK --pdfs /path/to/multipart-pdfs \
  --cases benchmarks/fixtures/pdf-tables/multipart-v1.inputs.json \
  --native-answer --modes lexical \
  --output artifacts/knowledge-table-multipart-native.json
python3 benchmarks/score-knowledge-table-multipart.py \
  --labels benchmarks/fixtures/pdf-tables/multipart-v1.json \
  --receipt artifacts/knowledge-table-multipart-native.json \
  --output artifacts/knowledge-table-multipart-score.json
```
