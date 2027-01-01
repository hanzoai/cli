# audit

Audits datasets, evaluation item sets and pass thresholds by measurement.
A library (`audit`), mounted by the CLI as
`hanzo dataset audit corpus|contamination|probes|thresholds`, and a binary
(`hanzo-audit`) that its tests drive.

No network, no model, no `unsafe`. Reports never repeat item text. Labels, case
names and `--name` values are published as given: do not pass item text as a
label.

## Commands

```
hanzo dataset audit corpus train.jsonl --name train
hanzo dataset audit contamination eval.jsonl --against train.jsonl --n 8 --n 13
hanzo dataset audit probes results.jsonl --dataset eval.jsonl
hanzo dataset audit thresholds gates.json
```

Each prints text. `--json` prints the report, `--digest` its SHA-256, `--detail`
every figure with item ids (for the person, not for publishing).

A column named with `--id --text --label --answer --ref-text --ref-answer` that
no row has is a usage error, as is one named for inputs that have no columns. Names of cases, suites, gates and labels must not
hold control characters. References are named by `--ref-name`, or by the first 12
hex digits of their content; their order on the command line does not matter.

Exit code: `0` clean; `1` a finding (contamination above `--max-rate` or
`--max-answer-rate`, both 0 by default, or a `BROKEN` grader); `2` something was
not measured, or bad input. A finding wins over an unmeasured part.

- `corpus`: rows, label balance, lengths, exact duplicates (normalised text,
  SHA-256), near duplicates (word 5-gram Jaccard, MinHash candidates confirmed
  exactly). Takes a JSON Lines file, or a directory of text files. Field names:
  `--id --text --label --answer`.
- `contamination`: per item and per `n`, the share of its runs of `n` words found
  in a reference. An item is hit at `n` if any run is found; an item shorter
  than `n` words is hit if the whole of it occurs as one run. `rows_hit` counts
  items hit at any `n`. The item set is held in memory; references are streamed.
  Without a reference the answer is "not measured", never "clean".
  Each expected answer counts in at most one of:
  `prompt_with_answer`, one reference row holds a run of the item's prompt (at
  any `n`) and the answer: the strong signal, a finding above
  `--max-answer-rate`; `answer_alone`, an answer of at least `--answer-words` (4)
  words or `--answer-chars` (24) characters occurs elsewhere: reported, and a
  finding only with `--count-answer-alone`; `short_answer_alone`, a shorter
  answer occurs elsewhere: expected by chance, never a finding. An answer longer
  than the largest `n` is present when all of its runs of that length are.
- `probes`: rows of `{"case","expected":"pass|fail|unclear","got":"pass|fail",
  "suite"?,"max_tokens"?,"needed_tokens"?}`. Both error rates per case and suite
  with Wilson intervals, token headroom, and a verdict: `BALANCED` (both rates at
  most `--tolerance`, 0.05), `LEANS_LENIENT`, `LEANS_STRICT`, `BROKEN` (both
  over, or either at `--broken`, 0.5), `UNMEASURED` (a side without probes).
- `thresholds`: a JSON spec. A gate is one of `n` with `k`, `parts`, `metrics`
  with `composite`, or `all` of earlier gates.

```json
{
  "good": [0.98], "mediocre": [0.7], "rho": [0.2],
  "gates": [
    {"name": "recall", "n": 100, "k": 90},
    {"name": "safety", "n": 300, "k": 300, "defect": true},
    {"name": "mixed", "parts": [{"n": 10, "min": 8}, {"n": 30}], "k": 34},
    {"name": "parity", "composite": "not_worse",
     "metrics": [{"name": "long", "n": 200, "tolerance": 1.0}, {"name": "short", "n": 40}]},
    {"name": "release", "all": ["recall", "safety", "parity"]}
  ],
  "points": [{"p": 0.98, "defect": 0.001}],
  "paired": [{"name": "swap", "n": 1000, "discordance": 0.08, "margin": 0.04,
              "net_loss": 20, "observed": {"candidate_only": 31, "control_only": 40}}],
  "samples": [{"p1": 0.9, "p0": 0.85}],
  "composites": [{"name": "blend", "metrics": [{"name": "long", "n": 200, "p": 0.9}]}]
}
```

## Matching

Text is compared after NFKC, case folding and removal of invisible characters
(default ignorable code points). A word is a run of letters and digits; in
scripts written without spaces (Han, kana, Thai, Lao, Khmer, Myanmar, Tibetan,
Yi, Bopomofo) each character is a word. Text holding invisible characters is
also read with them as word breaks (zero-width space in place of a space), and a
match under any reading counts.

## What this does not detect

- Look-alike letters from another script (a Cyrillic letter for a Latin one).
- Added or removed diacritics.
- Paraphrase, translation, or any rewording.
- A copy of a part of an item shorter than the smallest `n` (an item itself
  shorter than `n` is found when it occurs whole and contiguous).
- A long item edited every few words, so that no `n` words in a row survive.
- Control or combining characters put inside words.
- Words broken by punctuation or spaces inserted inside them.
- Invisible characters used both as spaces and inside words, when the one inside
  words is not the soft hyphen.
- Text split across two fields or two reference rows.
- Leaks inside files and directories whose names start with a dot: they are
  skipped by design and only counted.
- UTF-16 without a byte-order mark is not decoded: a file with NUL bytes is not
  measured, one without them may be read as other text.
- Text inside images or archives, or encoded (base64 and the like).

## What is read

A `.jsonl` or `.ndjson` file (any case) is JSON Lines. In a directory any other
file is read by content: rows if a line is a JSON object; if the file is one
array of objects, its elements are rows; otherwise plain text, one item. JSON of
another shape, a `.json` file that is neither, a file that begins with `{` or `[`
and does not parse, and files that are not UTF-8 or hold NUL bytes are invalid. A file given alone is JSON Lines, or an array.

## Unread data

Each input records `rows`, `invalid` rows (not a JSON object with the text field,
or not UTF-8), `skipped` directory entries (broken links, unreadable and special
files), `skipped_hidden` entries (names starting with a dot: never fatal),
`links_followed`, for a reference `same_as_dataset`, and for contamination `short` rows (fewer words than the
smallest `n`). A symbolic link to a file is read; one to a directory is walked
once, so links cannot loop, and a link to the directory itself or above it is
not followed. A reference file that is byte for byte the audited set is compared like
any other and counted in `same_as_dataset`; a count above 0 is a finding whatever
the limits. If more than `--tolerate` (0 by default, recorded in
the report) of an input was invalid, skipped or, for the audited set, without
words, the result is not measured: it is left out of the report, listed under
`not_measured`, and the exit code is 2.

## The report, `hanzo.audit/1`

`schema`, `tool{name,version}`, `params`, `inputs[{role,name,sha256,bytes,rows,
invalid?,skipped?,
skipped_hidden?,links_followed?,
same_as_dataset?,short?}]`, whichever of `corpus`, `contamination`, `grading`,
`thresholds` was computed, and `not_measured[{what,reason}]`. A quantity with no
denominator is absent, never zero.

- Canonical: compact, keys sorted, floats at ten significant digits and written
  as RFC 8785 writes them. The digest is SHA-256 of exactly the `--json` bytes.
- No time, host, user, path, item text or item id. It does carry the caller's own
  names: input labels, label values, suite, case and gate names. Do not put
  private words in them.
- Threshold curves are over per-item accuracy with no defects; a gate made only of
  zero-tolerance sets has none.
- A published dataset is one file and its digest is the file's own. A directory
  can be read but not published. A reference directory's digest covers file
  names and bytes, so the same contents under other names differ.
- Licences are not judged here.

## Limits

Beyond a limit the command refuses with exit 2.

| what | limit |
|---|---|
| line of a JSON Lines file, file of a directory | 16 MiB |
| items and words of the audited set | 10,000,000 and 200,000,000 |
| reference size | none (streamed) |
| label | 64 characters, 1,000 distinct: beyond, it is not a label column |
| n-gram sizes | 8 sizes of 1 to 64 words |
| distinct cases, suites | 100,000; the report keeps the worst 1,000 |
| report | 1 MiB |
| spec file | 1 MiB |
| gates; blocks or members of a gate; metrics | 200; 64; 16 |
| items of a `n`+`k` gate, a `parts` gate, a metric | 100,000; 7,000; 5,000 |
| `points`, `paired`, `composites`; `samples` | 1,000; 100 |
| items of a pairing | 5,000 |
| exact enumeration | a work estimate of about a minute: less room for large gates beside many others or many points |

Memory is linear in the audited set: about 400 MB per million items of 24 words
for `corpus` and 2 GB for `contamination` with n = 8 and 13. At the limits:
3.1 GB (`corpus`) and 5.3 GB (`contamination`) at ten million short items, and
17.2 GB at 200 million distinct words.

Tested on macOS (Apple silicon). Linux and Windows: not yet run.

## `compared`

For a caller that says PASS on an n-gram check.

- `Comparison` holds rows scanned, compared and too short, and reference n-grams.
  It is measured only with a reference n-gram and at least `min_coverage` (0.95)
  of the rows compared. A minimum below 0.5 is exploratory and publishes nothing.
- `Matcher` streams a corpus past a reference. Every string field of a JSON row
  is a text of its own. A text shorter than `n` words is looked for inside
  reference text from 8 words; below that it must be a whole reference text of at
  least 4 words or 24 characters; shorter ones are too short to compare. Canary
  text is matched only at full length.
- In the CLI, LICENSE, COPYING and NOTICE files in a corpus directory are
  searched but are not rows: they do not count towards coverage.
- Not covered: a copied run shorter than 8 words, or a short text under 4 words
  and 24 characters.
- Memory: the reference is held, up to 20,000,000 words (2.9 GB measured at 10
  million, so about 6 GB at the limit); beyond that the check is refused and the
  reference must be split. Compressed files (gzip, zstd, xz, zip, parquet) are
  reported as not measured, not opened.

## Tests

```
cargo test
cargo test --release --test scale -- --ignored
```

All data is generated by the tests.
