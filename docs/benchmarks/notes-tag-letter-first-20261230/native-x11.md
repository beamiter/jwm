# Paired tagged first-letter native X11 acceptance

Exact baseline `3ee82c1ad5adab43e70d7383d33ec304030d89f1` and
candidate `eb7ca4c2e36c6f8e40227efe6eed3cdc6bf1737e` are built in
separate worktrees using the identical Rust 1.92 release flags.
This new fixture leaves the original tagged case-free-literal fixture,
its query strings and all native deadlines unchanged.

Each private X11/D-Bus session creates 2048 long code-dense notes.
The four intended hits plus the code-only tag decoy contain exactly
one late ASCII uppercase V. All other notes end in fullwidth Ｖ,
not an ASCII casefold match. The letter x occurs only on the code-only
tag decoy, so every real-tag row misses x. The tag-only control has
2047 results including the visible literal-negative decoy; pasted
full tag-plus-v must show four exact actionable rows in order, and
tag-plus-x must show zero. Each uniquely completed warm index worker
record is required. The same original focused-editor byte verification
and explicit same-name replacement refusal remain mandatory.

Run four isolated sessions in ABBA order, three retained hit/miss
samples per session; summary rejects the old case-free mode and
missing new fold/decoy witnesses. Input-to-observed actionable row
or empty AT-SPI result group is separate from worker time, not
physical scanout or numeric UI generation proof. Local fixture,
receipt and mocked input contracts passed (75 Python tests);
the exact production backend is separately exercised on the generated
2048-note fixture. Actual native execution is only established by
the workflow's completed logs/receipts, not by these contracts.

Local generated fixture backend result (exact candidate source, reduced
locked Rust crate): tag-only 2047, tag-plus-v 4 (`a.txt`, `z.txt`,
`bulk-0000.txt`, `bulk-0001.txt` in that order), tag-plus-x 0;
all three reused 2048 documents, zero source-body reads. The test was
an isolated private harness, not an AT-SPI or native display result.
