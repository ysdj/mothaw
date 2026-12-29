# Native integrations

The gateway links these Rust modules directly. They do not run JavaScript,
load WebAssembly or listen on separate ports. The web UI has its own WASM build.

| Source | Code | Scope |
| --- | --- | --- |
| dsh-vision-router | `dsh_vision.rs` | Vision provider selection and local-only routing |
| dsh-connect-workbuddy | `workbuddy.rs` and `workbuddy/client.rs` | Regional API credentials, personal credits, catalog and chat |
| dsh-our-free-model | `our_free_model.rs` and `our_free_model/catalog.rs` | OpenCode and Kilo catalogs and inference |
| context-attachment-manager | `cam.rs` | Image selection, replay, MCP retrieval and ordered 16 MiB batches |
| modelprint | `probe/identity/modelprint.rs` | Quick identity checks with the bundled baseline subset |
| llm-fingerprint-detector | `probe/precision/` | Sampling and precision statistics |

Antigravity is maintained in this repository. Client settings and file ownership
live in `src/clients/antigravity*.rs`. The local native picker uses the existing
gateway listener and `src/gateway/antigravity_native.rs`. The Claude benchmark
is also local. LiteLLM model metadata is data rather than an executable plugin.

## Release checks

Run `cargo run --locked --manifest-path src/upstream/check/Cargo.toml --target-dir target/upstream-check` from the repository root.
The development loop, web and packaging scripts check on every invocation.
Direct Cargo builds check when the package is rebuilt. It reads
npm metadata, stable Git tags and the untagged detector's package version.
A changed release stops the build. Review upstream changes to the scope above,
port them to Rust, test them, and update the corresponding version in
`versions.json`. The script does not generate code or execute downloaded sources.
