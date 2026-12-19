---
description: Rust workspace, crate architecture, dependency, and validation rules
applyTo: "**/*.rs,**/Cargo.toml,**/Cargo.lock,**/rust-toolchain.toml"
---

# Rust instructions

Follow the [execution mode](../../AGENTS.md#execution-mode) in the root guide.
Testing and validation commands apply to interactive development and managed
implementation or repair, not read-only stages. Stage 4 is static review only:
do not run local build or test scripts, including `./tools/check`.

## Toolchain and workspace

* Target Rust edition 2024 and the toolchain pinned in `rust-toolchain.toml`.
  Do not change the pinned version unless the task requires it.
* Keep Rust crates in the shared Cargo workspace. Inherit workspace package
  settings, lints (`[lints] workspace = true`), and dependency declarations
  rather than duplicating them.
* Do not use `unsafe` Rust code; preserve `[workspace.lints.rust]`
  `unsafe_code = "forbid"`.
* Add dependencies only when needed. Enable only the features the crate needs,
  following existing workspace conventions.
* Follow repository and subsystem guides and governing architecture decisions.

## Crate architecture

Every workspace crate must belong to exactly one of these four kinds.
The dependency column governs dependencies on other workspace crates.

| Kind           | Responsibility                                                | Allowed workspace dependencies  | Targets      |
| -------------- | ------------------------------------------------------------- | ------------------------------- | ------------ |
| Kit            | Reusable utility or runtime primitives                        | None                            | Library only |
| Contract       | Shared types, traits, errors, and pure domain calculations    | Contract, Kit                   | Library only |
| Implementation | Concrete services, adapters, and runtime components           | Contract, Kit                   | Library only |
| Binary         | Executable startup and composition wiring                     | Contract, Kit, Implementation   | Binary only  |

* Apply this matrix to normal, development, and build dependencies, including
  target-specific dependency tables.
* Do not introduce exceptions, allowlists, or temporary forbidden edges.
  Existing violations do not authorize new ones.
* When one implementation needs another implementation's behavior, define the
  boundary in a contract crate and inject the concrete provider from the binary
  composition root.
* Never depend on a binary crate. Binary crates must not expose library targets.
* Give each crate one cohesive, easily understood responsibility. Document it in
  a crate README and update the repository's crate index when one exists.
* Declare `kind = "kit"`, `"contract"`, `"implementation"`, or `"binary"` under
  `[package.metadata.fabrica]` in each member's `Cargo.toml`. `./tools/check`
  validates kinds, targets, and workspace dependencies even with `--skip-rust`.

### Kit

* Keep kits free of all workspace dependencies, including domain and application
  contracts.
* Third-party dependencies are permitted when needed for the kit's narrow
  responsibility.

### Contract

* Own shared interfaces, inbound and outbound port traits, DTOs, errors, and
  pure domain value types, invariants, and deterministic calculations.
* Keep domain types and their inherent implementations together to preserve
  private-field invariants and Rust's orphan-rule ergonomics.
* Keep domain calculations synchronous and I/O-free. Async trait signatures
  may describe service or adapter behavior without implementing that I/O.
* Do not perform network, database, filesystem, or environment I/O, spawn
  runtime tasks, or depend on transport or database drivers or Tokio runtime
  features.

### Implementation

* Own concrete application services, protocol handlers, database adapters,
  provider clients, background workers, and command libraries.
* Depend on contracts and kits, never on sibling implementations.
* Test implementation behavior against contract doubles rather than importing
  sibling implementations.

### Binary

* Limit production code to startup and composition: process arguments and
  environment configuration, diagnostics, runtime and signal setup, listener
  binding, construction and injection of concrete implementations, and startup
  or shutdown reporting.
* Configuration that constructs concrete adapter settings is composition wiring
  and may remain in the binary.
* Keep business rules, domain calculations, protocol handlers, storage queries,
  adapter decorators, and background polling loops in library crates.

## JSON and Serde boundary parsing

* When deferring or isolating typed deserialization of untrusted JSON, keep
  each item as `Box<serde_json::value::RawValue>` (`serde_json` feature
  `raw_value`) and parse it with `serde_json::from_str::<T>(item.get())`.
  This lets `T` reject duplicate fields. Parsing through `serde_json::Value`
  keeps only the last value for each key before `serde_json::from_value` runs.
  Test duplicate keys with raw JSON strings, not `serde_json::json!`, which
  also collapses duplicates.
* When OpenAPI requires an HTTP request envelope to be a JSON object, use
  `deserialize_map` with a map-only `serde::de::Visitor` instead of
  `#[derive(Deserialize)]`. Derived structs also accept arrays as positional
  fields. Test that inputs such as `[[]]` and `[[null]]` return
  `422 Unprocessable Entity` rather than matching an `{"events": [...]}` envelope.

## Testing

* Put unit and adapter tests with the implementation they exercise, using
  contract doubles where collaborators are needed. Write tests first, see
  they fail for the expected reasons, and then implement the necessary code
  to make them pass.
* Put tests composing multiple implementations in a binary crate's `tests/`
  directory. Do not bypass the dependency matrix with dev-dependencies.
* Use synthetic names, identifiers, and figures in tests and fixtures. Never
  commit real account details or credentials.

## Formatting and validation

* Use rustfmt defaults and keep code free of Clippy warnings.
* During iteration, run focused tests with `cargo test -p <crate>`.
* Before committing or reporting completion, run `./tools/check` from the
  repository root on the final contents (enforces `cargo fmt`, `cargo build`,
  `cargo clippy`, and `cargo test` with `--locked` across the workspace,
  alongside repository checks).
* Run any additional feature or target checks required by the change.
* Report failed or unavailable checks explicitly; do not claim validation passed
  or commit after a failed or incomplete required gate.
