# Demo script

The video is silent, with burned-in captions, and runs 2 minutes 27 seconds, below the three-minute limit.
Every command and its output were captured from a real run at the recorded commit and rendered without editing; only tab expansion, line wrapping, verdict colours and a highlight on the two test-count rows were added.
All reports shown are synthetic and labelled as such.
The test binaries were compiled before the capture, so compilation time is outside the video.
The video link is https://youtu.be/lc0CDytIBw4.
The video was recorded with the 95-test suite, before commit `0aa286a` added a test; the synthetic history report now states 96 and 97, so a re-run today shows those counts in the scenes at 0:22 and 0:57.

| Time | Screen | Caption in short |
| --- | --- | --- |
| 0:00 to 0:11 | Title card | A receipt check compares what a coding agent's final report says it did with what the repository and the test log actually show. |
| 0:11 to 0:22 | `cat examples/synthetic-history-report.md` | The synthetic report, written like an agent's final message, makes claims about this repository's real history. |
| 0:22 to 0:35 | A fresh `cargo test --locked --all-targets` capture and its summary lines | The log shows 12 plus 83, so 95 tests passed. |
| 0:35 to 0:57 | The README history command with base `670dafc` and the captured log | The commit is confirmed and the missing file is contradicted. |
| 0:57 to 1:11 | The same table with rows 7 and 8 highlighted | The count of 95 is confirmed and 96 is contradicted; a log proves only what its text says. |
| 1:11 to 1:22 | `git diff --name-status 670dafc HEAD -- src/logs.rs LICENSE` | The committed diff adds `src/logs.rs` and leaves LICENSE alone, matching lines 5 and 6. |
| 1:22 to 1:34 | The same check with `--json`, filtered with `jq` | Schema version, one statement with its evidence, the summary, and the exit code. |
| 1:34 to 1:52 | `sh examples/demo.sh` | A clean tree is confirmed, an untracked file contradicts it, and missing evidence exits 3. |
| 1:52 to 2:07 | `Not pushed` and `Pushed` without and with `--remote-ref` | Without a ref both stay not checkable; with the local ref, `Not pushed` is contradicted. |
| 2:07 to 2:27 | Closing card | What the tool checks, its exit codes, and what it cannot prove. |

The history report contains intentional contradictions, so exit 1 is expected.
If test counts change, update the synthetic report to match the captured run and keep one intentionally mismatched count.
The test `synthetic_history_report_has_one_matching_and_one_mismatching_test_count` fails until the report is updated, so a new test cannot silently break this scene.
To record again, capture each command above at the new commit, render the capture, and replace the video; never retype output.
