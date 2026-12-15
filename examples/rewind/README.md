# Aizen Rewind

A user asked Aizen to open YouTube. The browser opened, then the coding agent started a Rust build. Could Aizen find its own bug if we rewound the repository to before the fix?

**[Download the interactive Windows check](https://raw.githubusercontent.com/talmetis-labs/aizen/demo/rewind/examples/rewind/try.html)** · Save the link as `try.html` and open it in a browser, or open [the file](./try.html) from a clone. Append ` ; cargo test` to the YouTube example and remove it. Both versions of the Rust classifier run locally as WebAssembly. [Rebuild and verify](./proof/README.md).

After cloning, open [index.html](./index.html) in a browser to watch the recorded run. The interactive viewer works offline. Use the chapter buttons to pause on a section, then select any report on the scorecard to open its source and the later patch. The recorded run uses Aizen CLI 0.7.13 to analyze Core 0.7.7.

![Recorded prediction and the subsequent Git patch](evidence/browser.png)

## How Savant is used

We gave **SubQ Savant 1.4** all **431 Rust files under `src/`** from [the old tree](https://github.com/talmetis-labs/aizen/tree/ea4347394ac83cb7f4017da218cc39a5353c1e9a/src) and [five English reports](reports.json) in one `aizen chat` request. The API reported **3,862,995 input tokens**. Savant chose one production file per report, quoted code and traced a related symbol in a second file. No release notes, future patches or target list were included. This is a debugging exercise, with no automatic patch execution.

The decision that causes a symptom can be far from where it appears. For instance, a question about an invoice currency depends on how the turn router restricts tools. The memory provider can be working perfectly and still never get called. Reading across subsystems lets the model connect natural-language symptoms to code with very different vocabulary.

## Replay versus retrieval

| Single request | Input tokens | Target files | Quotes in supplied code | Unique quotes inside a later diff ±3 lines |
|---|---:|---:|---:|---:|
| BM25 excerpts | 34,959 | 2/5 | 5/5 | 1/5 |
| Full Rust source under src/ | 3,862,995 | 5/5 | 5/5 | 4/5 |

The control used 55 excerpts from 25 files. It uses the same Aizen CLI, Savant, instructions and reports. For each report, a simple BM25 ranker selects up to 24,000 characters of code, with 48-line windows and a 40-line stride. It pools the excerpts into one request. Both runs use the provider's default reasoning. The meter records usage, timing and response text deltas. It sends the CLI request body unchanged to the SubQ Chat Completions API and does not record headers, secrets or reasoning.

- [Full run](evidence/full.jsonl) and [BM25 run](evidence/short.jsonl) contain the content deltas, timestamps and checksums. The animation replays recorded data with waiting time condensed. The orbit is a visualization of file sizes, not an attention map.
- [Targets](targets.json) lists one primary file per report, chosen before inference. The model sees paraphrased symptoms based on historical issues, not raw user messages. The author knew the fixes. Each target file must have an identical Git blob in the snapshot and the parent of its fix.
- A hit means the predicted path exactly matches the chosen file. The stricter test requires a literal quote of at least 12 characters, supplied to that run and unique within the predicted file, inside an old-side Git hunk including three context lines. A support check only verifies that the named text occurs in a different supplied file.
- These are five selected issues and one run per condition. Source code is public, so prior model exposure cannot be excluded. The measurements do not establish overall accuracy, causality, successful repair, or superiority over other retrieval systems. A new call can give different answers.

## Inspect the five predictions

| Report | Full-context quote location | Later fix | Unique quote in hunk |
|---|---|---|---|
| The browser | [`src/agent/builtin.rs:5168`](https://github.com/talmetis-labs/aizen/blob/ea4347394ac83cb7f4017da218cc39a5353c1e9a/src/agent/builtin.rs#L5168) | [`82f97e55`](https://github.com/talmetis-labs/aizen/commit/82f97e55ff957e7c72adbe3a476fa282e377043b) | Yes |
| The forgotten answer | [`src/agent/chat_input.rs:114`](https://github.com/talmetis-labs/aizen/blob/ea4347394ac83cb7f4017da218cc39a5353c1e9a/src/agent/chat_input.rs#L114) | [`280fdd8b`](https://github.com/talmetis-labs/aizen/commit/280fdd8b32112c99d37e5ce14377350fa0693130) | Yes |
| The ghost job | [`src/agent/process.rs:870`](https://github.com/talmetis-labs/aizen/blob/ea4347394ac83cb7f4017da218cc39a5353c1e9a/src/agent/process.rs#L870) | [`230571af`](https://github.com/talmetis-labs/aizen/commit/230571afe3b743b6593c3fae3a7edcd517b35077) | No |
| The wrong project | [`src/agent/verify_gate.rs:330`](https://github.com/talmetis-labs/aizen/blob/ea4347394ac83cb7f4017da218cc39a5353c1e9a/src/agent/verify_gate.rs#L330) | [`230571af`](https://github.com/talmetis-labs/aizen/commit/230571afe3b743b6593c3fae3a7edcd517b35077) | Yes |
| The missing workspace | [`src/agent/lsp/server.rs:430`](https://github.com/talmetis-labs/aizen/blob/ea4347394ac83cb7f4017da218cc39a5353c1e9a/src/agent/lsp/server.rs#L430) | [`20a80644`](https://github.com/talmetis-labs/aizen/commit/20a80644dc3e63b29e192905b2151a13557b230a) | Yes |

## Verify offline

Use a full clone with the commit history, Python 3.11 or newer and Git. Install the Python dependency in a virtual environment. The Core binary stays unchanged.

```sh
git clone --branch demo/rewind https://github.com/talmetis-labs/aizen.git
cd aizen/examples/rewind
python -m pip install -r requirements.txt
python test_rewind.py
```

The test reconstructs both prompts from Git, checks hashes, parses the response deltas and recomputes the scorecard. No API key or network is needed once the dependency and Git history are present. Git hashes check internal consistency. The traces are local records, not receipts signed by the provider.

## Run a new experiment

Install Aizen CLI (the recording used 0.7.13) and set `SUBQ_API_KEY` through your environment. Check [current availability and pricing](https://docs.subq.ai/using-the-api/models/) before sending several million tokens. Allow several minutes for long-context inference. Use a fresh output folder.

```sh
python rewind.py ../.. full runs
python rewind.py ../.. short runs
python score.py ../.. runs runs/report.js
```

The output path is separate so you can compare runs without changing the submitted evidence. To view it, copy `index.html`, `design.css` and `replay.js` into `runs/` and place copies of its two JSONL files in `runs/evidence/`. The narrative in the viewer is about the original recorded run. The scores, quotes and usage data come from the loaded report.

The archive uses CRLF to reproduce the recording across operating systems. Only committed Rust files from the fixed public revision are read. No working-tree files, private product source, user profiles or chat history are requested. The local meter listens on a random loopback port with a single-use ticket and only forwards the expected prompt to the official endpoint. The project uses Aizen Core, Git, Python and [Requests](https://requests.readthedocs.io/). Code is covered by the repository's Apache 2.0 license.
