# Run the Windows routing check

Open [try.html](../try.html) locally in a modern browser. Type a command and the two outputs update on each keystroke. Try appending ` ; cargo test` to the YouTube example, then remove it. No commands are executed. No account, API key, or network connection is needed.

This isolates the classification behind the unnecessary build. It doesn't launch a browser or run the full agent. Both revisions can open a URL. In the old code, the PowerShell command could also be treated as a potential project change and arm verification.

The test uses the public Core snapshots `ea43473` and `82f97e5`. The extractor copies the URL parser, the shell tool's workspace-effect decision, and the enum with its mutation check. It fixes the host OS input to Windows and wraps those functions with a minimal Rust interface. The two results come from WebAssembly in the page. The Savant response in the detail view is a recording from the experiment, and the comparison patch is the actual historical Git change. No generated patch is applied.

## Rebuild

From this directory in a full clone with history, with Python 3.11+, Git and Rust installed, run

```sh
python build.py
cargo test --locked --lib
rustup target add wasm32-unknown-unknown
cargo build --locked --release --target wasm32-unknown-unknown
python pack.py
```

The native test runs seven checks covering PowerShell, classic Windows launchers, a build and compound input. The standalone HTML embeds the compiled module and notices. Build output can differ across Rust versions. The original experiment and its controls are in the [parent directory](../README.md).
