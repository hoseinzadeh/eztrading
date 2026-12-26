# ezt-agent — the AI strategy agent

`ezt-agent` turns plain-language ideas into SML strategies and keeps the model
honest by checking everything with the real compiler. It works with any AI
provider that has a mapping with a `chat` section (see
[AI connections](inference.md)). Nothing is built in: mappings and
connections are records you import or enter in Studio's Settings.
`examples/inference-providers/` has mappings for Anthropic, OpenAI-compatible
servers, Google Gemini and Ollama to start from. It is a single binary with no
SDK dependency.

```sh
cargo build -p agent -p compile        # builds target/debug/ezt-agent and target/debug/compile

# Either use an AI connection set up in Studio (kept in the workspace when Studio has no database) ...
ezt-agent generate "Buy when the price drops below 10" --connection my-ai
# ... or name a saved provider mapping and a model directly. The key comes from
# the mapping's environment variable (OPENAI_API_KEY here) or from --api-key-file.
export OPENAI_API_KEY=...
ezt-agent generate "Buy when the price drops below 10" --provider openai-chat --model <model-id>

ezt-agent generate "Buy when the price drops below 10, sell above 15" -o strategy.sm
ezt-agent fix broken.sm                # writes broken.fixed.sm   (or --in-place / -o FILE)
ezt-agent explain strategy.sm          # plain-language explanation and risks; read-only
ezt-agent check strategy.sm            # compiler + lints, no API key, exit code 1 on failure
```

Run it from the repository root, or point it at the library with `--stdlib`
(default `package/libs`) and at the compiler with `--compiler` (default: the
`compile` binary next to `ezt-agent`, then `PATH`).

## How it works

```
 your request ──► model ──► check_strategy(source) ──► compile + lint
                    ▲                                        │
                    └────────── errors with line/col ◄───────┘
                    │
                    └──► submit_strategy(source, summary) ──► accepted only if it passes
```

1. The system prompt contains the [SML language reference](sml-language.md), the
   real standard library (`package/libs/std.sm`) and an example, so the model
   only has to use names that exist.
2. The model has two tools. `check_strategy` compiles the source with the
   transpiler in a throw-away directory and runs lints; it returns `OK` or the
   errors. `submit_strategy` re-runs the same checks and **only accepts a
   strategy that passes**, so the file `ezt-agent` writes has always compiled.
3. On errors the model reads them, edits the strategy and checks again, up to
   `--max-turns` (default 12). If it gives up, or decides the request cannot be
   expressed in SML, no file is written and the exit code is 2.

`explain` sends no tools and never writes files.

## What is checked — and what is not

* **Compiler**: syntax, and the names the transpiler resolves.
* **Lints** (in `core/agent/src/compiler.rs`): a machine exists; every `goto`
  and `launch` names a declared `state`.
* **In Studio**, the assistant's check also runs Studio's analysis, which reports
  misspelt fields and methods. The command line does not: use
  `ezt-studio --check file.sm` for that.
* **Policy** (enforced by the harness, not left to the model): no inline C++
  (`{% ... %}`) unless `--allow-cpp`; source is at most `max_source_bytes`
  (64 KiB unless you change it).

The transpiler does **not** verify member access, call arguments or types, so a
strategy can pass every check and still misbehave (for example call a method
the library does not have). The agent is told to say so in its summary, but
**read the result and paper-trade it before risking money.** Nothing it
produces is financial advice.

## Choosing the provider and model

The agent finds its model in this order:

1. `--provider` (with `--model`): that saved mapping directly, for a quick run. The
   key comes from `--api-key-file`, or from the mapping's environment variable,
   which is only ever sent to the mapping's own server. `--base-url` points the
   same API at another server (a proxy, a local model, a compatible service);
   then the key must come from a file.
2. Otherwise a saved AI connection: `--connection`, then the default
   connection. Connections, their keys and their rate and cost limits are set
   up in Studio's Settings or imported from JSON (see
   [AI connections](inference.md)).

With `--db-url` (or `EZTRADING_DB_URL`), the command line uses the connections
and keys in the platform database, the same ones Studio's Settings and the job
servers use (keys need `EZTRADING_MASTER_KEY`, see [the database](database.md)).
Without it, it reads the workspace's files (`<workspace>/.config-store/` and
`<workspace>/.secrets/`), which is where Studio keeps them when it has no
database.

The assistant's settings are described once, in `core/agent/src/settings.rs`
(`schema()` and `Settings::from_json`). Studio registers that description as
the **Strategy assistant** part of the **AI** section of its Settings page and stores the values with its
other settings, in the database when it has one. On the command line, each
option below sets its value for one run; nothing names a provider or a model by
default.

| Option | Environment | Default | Meaning |
| --- | --- | --- | --- |
| `--workspace` | `EZT_WORKSPACE` | `strategies` | Whose AI connections and keys to use (without `--db-url`). |
| `--db-url` | `EZTRADING_DB_URL` | | Use the AI connections and keys in the platform database. |
| `--connection` | `EZT_AGENT_CONNECTION` | saved, then the default connection | The AI connection to use. |
| `--provider` | `EZT_AGENT_PROVIDER` | | Use a provider mapping directly instead of a connection. |
| `--base-url` | `EZT_AGENT_BASE_URL` | the mapping's | With `--provider`: another server for the same API. |
| `--api-key-file` | `EZT_AGENT_API_KEY_FILE` | | With `--provider`: a file holding the key. |
| `--model` | `EZT_AGENT_MODEL` | the connection's | The provider's model id. Required with `--provider`. |
| `--effort` | `EZT_AGENT_EFFORT` | model default | Reasoning effort (for example `low`, `medium`, `high`), for mappings that name an effort setting. |
| `--temperature` | `EZT_AGENT_TEMPERATURE` | model default | Sampling temperature. |
| `--max-tokens` | `EZT_AGENT_MAX_TOKENS` | `16000` | Longest answer per turn. |
| `--timeout-secs` | `EZT_AGENT_TIMEOUT_SECS` | `600` | Timeout of one request. |
| `--max-turns` | `EZT_AGENT_MAX_TURNS` | `12` | Model calls before giving up. Bounds the cost of a run. |
| `--max-source-bytes` | `EZT_AGENT_MAX_SOURCE_BYTES` | `65536` | The largest strategy the agent may accept. |
| `--prompts` | `EZT_AGENT_PROMPTS` | built in | A folder of prompt files that replace the built-in ones (below). |
| `--allow-cpp` | | off | Permit inline C++ in the result. Review such output as code. |
| `-v`, `--verbose` | | off | Print the model in use and each tool call. |
| `--compiler` | `EZT_COMPILER` | sibling `compile`, then `PATH` | SML compiler binary. |
| `--stdlib` | `EZT_STDLIB` | `package/libs` | Directory containing `std.sm`. |

The settings also hold `retries` (after a rate-limit or server error,
default 3), `rate_wait_secs` (how long to wait for the connection's per-minute
limit, default 60), `max_request_chars` (longest description, default 8000)
and `max_reply_bytes` (largest provider reply, default 4 MiB). Unknown keys are
refused, so a typo does not go unnoticed.

Each run makes up to `max_turns` calls, counted against the connection's
calls-per-day and cost-per-day limits; the token totals are printed to stderr
when it finishes.

## Prompts

Everything the model is told lives in `core/agent/prompts/`: `system.md`,
`generate.md`, `fix.md`, `explain.md`, `cpp_allowed.md`, `cpp_forbidden.md` and
the tool definitions in `tools.json`. Point `--prompts` (or the `prompts_dir`
setting) at a folder with any of these files to replace them; files you leave
out keep the built-in text. Placeholders are written `{{name}}`:
`{{language_reference}}`, `{{stdlib}}` and `{{example}}` in the system prompt,
`{{request}}`, `{{source}}`, `{{diagnostics}}` and `{{cpp_rule}}` (the text of
`cpp_allowed.md` or `cpp_forbidden.md`) in the task prompts. `tools.json` must keep the two tool names, `check_strategy` and
`submit_strategy`, since the harness implements them.

## Adding a provider

A provider is a JSON mapping, imported into the configuration store or entered
in Studio's Settings. For the assistant it needs a `chat` section naming one of
the conversation formats the agent speaks, `anthropic`, `openai` or `gemini`,
which between them cover most services. Most OpenAI-compatible servers need
only a new mapping with `"chat": {"format": "openai"}` and their own base URL.
See [examples/inference-providers/README.md](../examples/inference-providers/README.md).

## Safety notes

* Your request and any file given to `fix`/`explain` are passed to the model as
  data inside tagged blocks, and the system prompt tells it to ignore
  instructions found there. That reduces, but does not eliminate, prompt
  injection risk: do not run `fix` on untrusted files with `--allow-cpp`.
* The compiler is only run on the *translation* step (SML → C++ text). Nothing
  the model writes is built or executed by `ezt-agent`.
* Keys come from the connection's saved secret (encrypted in the database, or
  `<workspace>/.secrets/`, readable only by you), the mapping's environment
  variable or `--api-key-file`. They are never written to logs, and an environment key is
  only sent to the mapping's own server, never to a `--base-url`.

## Strategy Studio

The same agent powers the Assistant tab of [Strategy Studio](studio.md), where the result
appears next to the editor, the diagram, the backtest and the tests.

## Development

```sh
cargo test -p agent
```

The agent loop is tested with a scripted model and a fake validator
(`core/agent/src/agent.rs`), the lints and compiler wrapper in
`core/agent/src/compiler.rs`, and the whole path through a saved connection
against local stand-ins for the Anthropic, OpenAI and Gemini formats in
`core/agent/tests/any_provider.rs` (no keys, no network). The conversation
formats themselves are tested in `core/inference/src/chat.rs`.

Ideas that would make it better: an evaluation set of strategy requests with
expected behaviors, a backtesting tool the agent can call to test its own
output, deeper semantic checks in the compiler, and streaming output.
