# AGENTS.md

## Architecture

Rust workspace with three crates under `src/` directories within `agent-loop/`, `cli/`, and `macros/`.

```
kiruklaw/
  agent-loop/    async agent loop library (kiruklaw-agent-loop)
  cli/           TUI binary (kiruklaw-cli, binary name: kiruklaw)
  macros/        proc-macro library (kiruklaw-macros)
  Cargo.toml     workspace root
```

### agent-loop (kiruklaw-agent-loop)

Core library. Sends chat completion requests to OpenAI-compatible endpoints, processes SSE streams, dispatches tool calls in a loop up to `max_steps`, and streams chunks back to the caller via `tokio::sync::mpsc::Sender<AgentMessageChunk>`.

Modules:
- `lib.rs` -- re-exports from `prompt.rs` and `types.rs`.
- `prompt.rs` -- `AgentLoop` struct with `run()` method (the multi-step loop). `AgentLoop.tools` is `HashMap<String, Toolset>` keyed by toolset name. `AgentLoop::with_toolsets()` accepts `impl Iterator<Item = Toolset>`. `run()` takes `ctx: ContextProvider<'_, C>`, `auth: &impl PromptAuth`, collects descriptors via `ts.tools()` from each toolset, dispatches tool calls by splitting `tc.name` on `--` to find the toolset, then calls `ts.handle(ctx, &tc.name, tc.arguments)`. Also contains `prompt()` which returns `Result<(ConversationMessage, AgentUsage), Error>`; tracks wall-clock duration via `std::time::Instant` and parses `usage` from SSE chunks. Requests send `stream_options: { include_usage: true }`. Auth is passed per call as `auth: &impl PromptAuth` (the `PromptAuth` trait lives in `prompt.rs`: `get_token()` returns the bearer token, `None` omits the `Authorization` header; `refresh()` — default impl returns `Err(Error::Unauthorized)` — is called once on an HTTP 401 response and the request re-sent with the refreshed token, on both native reqwest and wasm fetch transports). Implemented for `String` and `&str` (empty string → no token); callers can implement it to rotate session tokens mid-run. `AgentLoop::run()` accumulates `AgentUsage` across steps and includes it in `AgentLoopResponse`.
- `types.rs` -- `Conversation`, `ConversationMessage`, `AgentMessageChunk`, `FinishReason`, `AgentUsage` (token counts + wall-clock duration, implements `Default` and `AddAssign`), `AgentLoopResponse` (contains `steps: u8` and `usage: AgentUsage`), `ModelConfig` (serde-tagged enum, `#[serde(tag = "type", rename_all = "snake_case")]`, single variant `OpenAi { base_url, model }` — no API key, auth is supplied per call via `PromptAuth`, manual `Default` impl returning `OpenAi` with empty strings)
- `openai.rs` -- OpenAI wire types (requests, responses, chunks), including `OpenAiStreamOptions` (`include_usage: bool`), `OpenAiUsage` (prompt/completion/total tokens), and `OpenAiChatCompletionChunk` (optional `usage: Option<OpenAiUsage>` field)
- `tools.rs` -- `AgentToolset<C>` trait (`Send + Sync`, `name(&self) -> &'static str`, `tools(&self) -> Vec<AgentToolDescriptor>`, `handle<'a>(&'a self, ctx: C, tool_name: &'a str, args: String) -> Pin<Box<dyn Future<Output = String> + Send + 'a>> where C: 'a`), `AgentToolsetMut<C>` trait (same but `handle(&'a mut self, ...)`), `Toolset<C>` enum (`Immutable(Box<dyn AgentToolset<C>>) `| `Mutable(Box<dyn AgentToolsetMut<C>>)`) with unified `name()`, `tools()`, `handle<'a>(&'a mut self, ctx: C, ...)` methods (with `where C: 'a` bound), and `AgentToolDescriptor`
- `error.rs` -- error types, including `Message(String)` variant for unsupported model config types

### cli (kiruklaw-cli)

Terminal UI binary. Spawns the agent loop on a background std thread with its own single-threaded tokio runtime. Main thread runs a ratatui render loop polling crossterm events at ~60fps. Communication from agent thread to UI thread via `tokio::sync::mpsc` channels (buffer size 256 for stream, 1 for done).

Modules:
- `main.rs` -- terminal init/restore (raw mode, alternate screen)
- `app.rs` -- application state, agent loop lifecycle, event dispatch
- `commands.rs` -- `CommandDef`, `COMMANDS`, `CommandMatch`, `CommandResult`, `execute()` dispatch, three-tier completion matching (`is_subword_match`, `is_fuzzy_match`, `compute_completions`)
- `ui.rs` -- ratatui frame rendering (conversation view, status bar, input box, completion popup)
- `event.rs` -- crossterm event polling wrapper
- `models.rs` -- config file loading and `ModelConfigFile` to `kiruklaw_agent_loop::ModelConfig::OpenAi { ... }` conversion (no key in the converted config; `resolve_api_key()` is passed separately to `AgentLoop::run` as the `PromptAuth` token)

### macros (kiruklaw-macros)

Proc-macro crate providing the `#[tool]` and `#[toolset]` attributes used by `kiruklaw-agent-loop`.

Modules:
- `casing.rs` -- `Casing` enum (Camel, Kebab, Pascal, Snake) with `recase(&self, src: &str) -> String`. Uses `split_into_words()` which splits on both `_` boundaries and uppercase transitions (e.g., `HTTPRequest` -> `["HTTP", "Request"]`), correctly handling acronym boundaries where the next character is lowercase. Snake and Kebab variants explicitly lowercase the output. Implements `syn::parse::Parse` for use as a proc-macro attribute (`casing = "snake"`). Also provides `FromStr`.
- `tool.rs` -- `#[tool]` attribute proc macro. Generates `impl AgentToolset<()> for StructName` for the annotated item. `name()` returns the tool name as `&'static str`. `tools()` returns a single-element descriptor vec. `handle(_tool_name, args)` ignores tool_name, parses args, and calls the function.
- `toolset.rs` -- `#[toolset]` attribute proc macro. Applied to `impl` blocks. Readonly vs mutable is determined by the impl syntax:
  - `impl AgentToolset<CtxType> for StructName` → readonly mode.
  - `impl AgentToolsetMut<CtxType> for StructName` → mutable mode.
  - `impl StructName { ... }` (no trait, inherent impl) → mutable mode with `ctx` defaulting to `()`.
  Generic impl blocks are supported (e.g., `impl<'a> AgentToolset<AppCtx<'a>> for CtxTools`). For trait-impl syntax, user methods go into an inherent impl, and the macro generates the trait impl containing `name()`, `tools()`, and `handle()`, plus a `to_toolset()` on an inherent impl. Both modes also add `pub const ID: &'static str` to the inherent impl, holding the final (strip-adjusted) toolset name. `name()` returns the namespace (snake_case struct name). `tools()` returns a vec of descriptors for all methods, each named `"namespace--method_name"`. `handle(_ctx, tool_name, args)` uses an if-else chain to match `tool_name` against each method's full name, parses the corresponding args struct, and calls `self.method(...)` directly. `to_toolset()` returns `Toolset<#ctx>`. Accepted attributes are the optional `hidden` flag, the optional `casing = "snake|camel|kebab|pascal"` (defaults to snake) and the optional `strip_prefix = "word"` / `strip_suffix = "word"`, which strip the given word (recased via `casing`) plus its casing-implied separator (`_` for snake, `-` for kebab, none for camel/pascal) from the toolset name derived from the struct name; a mismatch is a compile error, and a strip that would leave an empty name is also an error (e.g. `struct MemoryModule` with `strip_suffix = "module"` yields toolset name `memory` and tools `memory--method`). `#[toolset(hidden)]` omits all tools from the generated `tools()` (which effectively returns an empty vector) while `handle()` keeps working, intended for deprecated toolsets that only still exist for backwards compatibility. The `readonly` and `ctx` attributes are no longer accepted; readonly and context type are inferred from the impl block's trait and generic parameters. No per-method wrapper structs are generated. Each tool's descriptor name uses the namespace format `struct_name--tool_name` (struct name in snake_case via `Casing::Snake.recase`, which handles PascalCase/acronym struct names, tool name following the optional casing attribute). Doc comments on methods become tool descriptions; `@arg_name` lines become arg descriptions. Methods may carry `#[tool(hidden)]`, which omits the tool from the generated `tools()` descriptors while keeping it callable via `handle()`; the `#[tool(...)]` attribute itself is stripped from the re-emitted impl block. Methods and their arguments may carry `#[tool(alias = "...")]` (repeatable, e.g. `#[tool(alias = "a", alias = "b")]`); aliases are never exposed via `tools()` and exist only for backward compatibility with old recorded tool calls — tool-level aliases become extra `handle()` match arms, and argument aliases remap the old JSON key to the current field name during deserialization (the current key wins if both are present). `#[tool(hidden)]` on an argument is a compile error. Reuses shared helpers from `tool.rs` (`extract_doc_lines`, `parse_arg_descriptions`, `parse_casing_attr`, `get_arg_type`).

  Context parameter detection: when a method's first argument (after `&self`/`&mut self`) is the toolset's ctx type by value (e.g., `ctx: AppCtx`), the macro detects it automatically. That parameter is excluded from the generated deserialized args struct and passed as `_ctx` directly in the generated call expression. If no such argument exists, the method works as before (no context forwarded). The generated `handle` method uses a named lifetime `'__kh` (to avoid clashing with impl generic lifetimes) for the receiver and return type, with a `where #ctx_path: '__kh` bound.

## Concepts

**Conversation** is the central data structure, a serializable list of `ConversationMessage` variants (System, User, Assistant, Tool). The agent loop consumes and mutates this in-place.

**Streaming** uses `tokio::sync::mpsc` channels. The agent loop is async internally and communicates with the sync UI thread via `try_recv` calls in the render loop. Because tokio's `Receiver::try_recv()` requires `&mut self` (unlike `std::sync::mpsc`), `process_stream()` in `app.rs` uses a take/put-back pattern: receivers are moved out of app state via `.take()`, used mutably, then returned via replacement fields. The done channel sender uses `.await` in the async path and `.blocking_send()` in sync error paths. Error matching uses `mpsc::error::TryRecvError`.

**UI messages** (`UiMessage` in `app.rs`) are a simplified rendering-oriented view over `ConversationMessage`, with additional fields for collapsed reasoning state and pending streaming content.

**Toolsets** group related tools behind two traits: `AgentToolset` (readonly, `handle(&self, ...)`) and `AgentToolsetMut` (mutable, `handle(&mut self, ...)`). The `Toolset` enum wraps either as `Immutable` or `Mutable`, exposing a unified `handle(&mut self, ...)` interface. The `AgentLoop` stores toolsets as `HashMap<String, Toolset>` keyed by toolset name. Tool calls are dispatched by splitting the call name on `--` to locate the target toolset. The CLI passes an empty toolsets map.

**Command completion** activates when the input starts with `/`. `compute_completions()` matches against registered `COMMANDS` using three priority tiers (exact, subword at word boundaries, fuzzy subsequence) and returns up to 5 results. The popup is navigated with Up/Down, accepted with Tab/Enter, and dismissed with Esc or when a space is typed.

## Stack

- Language: Rust (edition 2024)
- Terminal UI: ratatui 0.30 + crossterm 0.29
- Async runtime: tokio (single-threaded in CLI background thread, multi-thread in agent-loop)
- HTTP: reqwest with SSE streaming
- Serialization: serde + serde_json

## Licensing

All source code files must include an SPDX license identifier comment at the very first line:

- `cli/` uses `GPL-3.0-or-later`: `// SPDX-License-Identifier: GPL-3.0-or-later`
- All other crates (`agent-loop/`, `macros/`) and workspace-level files use `MIT`: `// SPDX-License-Identifier: MIT`

## Conventions

- 2-space indentation (enforced by `.rustfmt.toml`)
- Workspace dependencies are declared in root `Cargo.toml` under `[workspace.dependencies]`
- Error handling: `anyhow::Result` in the CLI crate, custom `thiserror` types in agent-loop
- Config path: `~/.config/kiruklaw/config.json`, respecting `XDG_CONFIG_HOME`
- No tools are exposed to the agent from the CLI (security model)

## Testing

The agent-loop crate builds for native and `wasm32-unknown-unknown`; both cfg paths must compile and be tested.

- Native (runs everything, including TCP-backed tests):

  ```
  cargo test -p kiruklaw-agent-loop
  ```

- Wasm compile-check (no runner needed; verifies the wasm cfg paths build):

  ```
  rustup target add wasm32-unknown-unknown   # once
  cargo check -p kiruklaw-agent-loop --target wasm32-unknown-unknown
  cargo test -p kiruklaw-agent-loop --target wasm32-unknown-unknown --no-run
  ```

- Wasm run (requires `cargo install wasm-bindgen-cli`):

  ```
  wasm-bindgen-test-runner --node target/wasm32-unknown-unknown/debug/deps/kiruklaw_agent_loop-*.wasm
  ```

  Drop `--node` to run in a real browser instead; the browser run is the only one where the `fetch_stream` test reaches actual `fetch` (Node has no `window`, so it errors early and still passes).

Test gating in `prompt.rs`: target-independent SSE tests live in `tests` (defined once via the `cross_test!` macro, which expands to `#[tokio::test]` natively and `#[wasm_bindgen_test]` under wasm32); TCP-server tests in `network_tests` (`#[cfg(all(test, not(target_arch = "wasm32")))]`); browser-fetch tests in `wasm_tests` (`#[cfg(all(test, target_arch = "wasm32"))]`). Keep new tests in the right module so wasm builds stay compiling.
