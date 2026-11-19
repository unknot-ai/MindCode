# Upstream provenance

- Repository: <https://github.com/warpdotdev/mermaid-to-svg>
- Revision: `8d3f789c2eb49335d7bf247a06bb649f59b6d4ed`
- Package: `mermaid_to_svg` 0.1.0
- License: [MIT](LICENSE)
- Derived code and additional licenses: [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)

All files tracked at this revision are retained unchanged, including the upstream
lockfile, CLI, tests, fixtures, documentation, and nested `crates/dagre_rust`
dependency. This file is the only addition to the upstream tree. No source comes
from Grok Build's modified copy.

`dagre_rust` 0.0.5 is bundled by upstream and retains its
[Apache-2.0 license](crates/dagre_rust/LICENCE). `graphlib_rust` and
`ordered_hashmap` are fetched from crates.io using the upstream lockfile.

## Integration status

The package builds independently and is excluded from the MindCode workspace.
It is not connected to the TUI renderer yet.

## Validation

Run from the MindCode repository root:

```sh
cargo build --manifest-path third_party/mermaid-to-svg/Cargo.toml --locked
cargo test --manifest-path third_party/mermaid-to-svg/Cargo.toml --locked -- --test-threads=1
cargo run --manifest-path third_party/mermaid-to-svg/Cargo.toml --locked \
  --bin render_mermaid -- \
  third_party/mermaid-to-svg/samples/flowchart/mermaid/01_basic_flowchart.mmd > /tmp/mermaid.svg
```

Use one test thread: the upstream layout engine uses an unsynchronized global
ID counter in `crates/dagre_rust/src/layout/util.rs`. Concurrent rendering needs
to be addressed before TUI integration.

Reference-geometry tests marked `#[ignore]` by upstream remain skipped by the
default test run. Passing tests does not establish visual parity with Mermaid.js.

## Updating

Replace the tracked upstream files from a new, explicitly selected commit,
preserving licenses and test fixtures. Update this revision and re-run standalone
validation. Keep MindCode-specific changes documented here.
