# AI connections (inference)

Strategies can ask an AI model for a judgment with `AI.ask`, `AI.choose`,
`AI.yes`, `AI.score` and `AI.json` (see
[sml-language.md](sml-language.md#asking-ai-from-a-strategy)). The calls go
through **connections** that you set up in Strategy Studio. Nothing is built
in: each kind of API is described by a small JSON **provider mapping**, any
HTTP inference API can be added by writing one, and both mappings and
connections are records in Studio's config store. You add them by importing
JSON (a file, or pasted into the settings page) or by editing them in the
settings page. Until you do, there are no providers and no connections.

## Where the records live

Mappings and connections are configuration records in the platform database
(see [database.md](database.md#configuration-in-the-database)), of kinds
`inference_provider` and `inference_connection`, named after the mapping or
connection. They show up in `ezt-db list`, `export` and `import` like every
other configuration, and Studio registers both kinds so a bad record is
refused when it is saved. A connection's key is a database secret, encrypted
with the master key, named `inference/<connection>/api_key`; the record only
refers to it.

Studio uses the database given with `--db-url`. With no database set up, it
keeps the same records as files in `<workspace>/.config-store/` and keys in
`<workspace>/.secrets/`, and says so when it starts and in
`GET /api/inference/connections` (`storage`).

## Importing JSON

The files are the database's configuration files:

```json
{
  "format": "eztrading-config",
  "version": 1,
  "configs": [
    { "kind": "inference_provider", "name": "ollama", "body": { "name": "ollama", "...": "..." } },
    { "kind": "inference_connection", "name": "brain",
      "body": { "name": "brain", "provider": "anthropic", "model": "...",
                "api_key": { "$secret": "inference/brain/api_key" } } }
  ],
  "secrets": { "inference/brain/api_key": { "env": "ANTHROPIC_API_KEY" } }
}
```

`examples/inference-providers/` has one such file per example mapping
(Anthropic's API, any OpenAI-compatible server, Gemini, Ollama), and
`examples/inference-connection.json` is an example connection. Nothing loads
them by itself. Import them either way:

- `ezt-db import examples/inference-connection.json` puts them in the
  database, reading the key from the environment variable or file the file
  names.
- `POST /api/inference/import` (or the settings page) takes the same file,
  a single record, a list, or `{"providers": [...], "connections": [...]}` with
  bare bodies. Here a key can only be given as text: Studio does not read
  environment variables or files because a request asked it to.

Every record is checked before anything is saved, so a bad file changes
nothing. A record with the same name replaces the stored one.
`GET /api/inference/export` gives the records back in the same format, keys by
name only.

## Connections

A connection names a provider mapping and says which model to use, with what
instructions and within what limits. As JSON:

```json
{
  "name": "brain",
  "provider": "anthropic",
  "model": "the-provider's-model-id",
  "system": "You are a cautious equity analyst.",
  "max_tokens": 256,
  "temperature": 0,
  "timeout_secs": 20,
  "calls_per_minute": 10,
  "calls_per_day": 500,
  "max_prompt_chars": 8000,
  "input_cost_per_mtok": 3.0,
  "output_cost_per_mtok": 15.0,
  "max_cost_per_day": 5.0,
  "default": true
}
```

| Field | Default | Meaning |
| --- | --- | --- |
| `provider` | required | The name of a stored provider mapping. |
| `model` | required | The provider's id of the model. |
| `base_url` | the mapping's | Another server for the same API: a proxy, a self-hosted model, a regional endpoint. `https://`, or `http://` to this machine or a private network. |
| `system` | empty | Instructions sent with every call. |
| `max_tokens`, `temperature` | 256, 0 | Passed to the provider. |
| `timeout_secs` | 20 (at most 120) | A call that takes longer fails and the strategy gets its fallback. |
| `calls_per_minute`, `calls_per_day` | 10, 500 | Rate limits, counted per connection across backtests, tests and deployments. |
| `max_prompt_chars` | 8000 | Longest question (instructions included) that may be sent. |
| `input_cost_per_mtok`, `output_cost_per_mtok`, `max_cost_per_day` | none | With both prices set, calls stop for the day once the estimated spend reaches the cap. |
| `default` | false | The connection used when a strategy names none. With only one connection, it is the default. |

Usage counts are kept in memory: they start again from zero when Studio restarts.

## API keys

A key is a secret. It is **write-only**: you can set or clear it, never read it
back, and it never appears in a log, an error message or a response.

* A key is a database secret (encrypted with the master key), or, with no
  database, a file in `<workspace>/.secrets/` readable only by the owner
  (`0600`), in a folder that git ignores. Without a master key, keys can't be
  saved in the database; the rest still works.
* A key entered in Studio is bound to **the host it was entered for** (the
  record's `key_host`): if the connection's address later changes, the key is
  dropped rather than sent to the new host, and has to be entered again. A key
  imported without `key_host` is only sent to the mapping's own host.
* Without a saved key, the mapping's environment variable is used (for example
  `ANTHROPIC_API_KEY`), but only while the connection talks to the mapping's
  own host. A key from the environment is never sent to a custom `base_url`.
* Keys are never written into the repository, a connection record, a mapping or an import.

## Provider mappings

There are none until you add them. Import one of the examples in
`examples/inference-providers/`, or write your own. A
mapping gives the address, the headers and the request body with placeholders
(`{{model}}`, `{{system}}`, `{{prompt}}`, `{{max_tokens}}`, `{{temperature}}`,
and `{{key}}`, which is allowed only in headers), and the dotted paths of the
answer, token counts and error message in the reply.

In a reply path, a number picks one item of a list and `*` picks the first item
that has the rest of the path: `content.*.text` finds the answer also when a
model puts its thinking before it, where `content.0.text` would find nothing. A
token count may add paths up with `+`, for services that count thinking apart
from the answer
(`usageMetadata.candidatesTokenCount+usageMetadata.thoughtsTokenCount`).

### A mapping's own fields

A service may take settings that every connection should choose, such as
DeepSeek's thinking mode. A mapping declares them under `fields`, and
Studio's connection form shows them under the provider's name:

```json
"fields": [
  { "key": "thinking", "label": "Thinking", "kind": "select",
    "options": ["disabled", "enabled"], "default": "disabled",
    "help": "Slower and costs more." },
  { "key": "reasoning_effort", "label": "Reasoning effort", "kind": "select",
    "options": ["low", "high", "max"] }
],
"body": { "...": "...", "thinking": { "type": "{{thinking}}" }, "reasoning_effort": "{{reasoning_effort}}" }
```

| Field | Meaning |
| --- | --- |
| `key` | The placeholder's name: letters, digits and `_`, not one of the built-in placeholders. |
| `label`, `help` | What the form shows. |
| `kind` | `text` (default), `integer`, `number`, `bool` or `select`. There is no secret kind: the key is the one secret. |
| `options` | The choices of a `select`. |
| `default`, `required` | A value used when the connection gives none, and whether one must be given. |
| `min`, `max` | Limits of a number. |

A connection keeps its values under `params` (`"params": {"thinking":
"enabled"}`), and a value is checked against the mapping when the connection
is saved or imported. `{{<key>}}` may appear in the path, headers and body,
and in `chat.body`. A key whose value is a field with no value (optional, no
default, left empty) is left out of the request. Every field must be used
somewhere.

### Models that want their thinking back

Some models that think (Kimi, GLM and others) want the text of their thinking
back with the next request while they work with tools, and may fail or do worse
without it. In a mapping with `"format": "openai"`, `chat.send_back` names the fields of the
reply's message to return unchanged:

```json
"chat": { "format": "openai", "send_back": ["reasoning_content"] }
```

It is never shown as part of the answer. The other two formats return
everything already.

## The strategy-writing assistant

The assistant in Studio's Assistant tab and the `ezt-agent` command use the same
connections. They need a mapping with a `chat` section (all the example ones have
one), share the connection's key, address and rate and cost limits, and wait up
to `rate_wait_secs` for a free slot when the per-minute limit is reached. The
question-size limit (`max_prompt_chars`) does not apply to them, since their
requests carry the language reference; their own size limits are in the
assistant settings (Strategy assistant, in the AI section of Studio's Settings page). See [ezt-agent](agent.md#choosing-the-provider-and-model).

## The settings page

Studio's **Settings** page has one **AI** section. Each account has its own
connections, providers and keys, and sees no one else's. With a database
(`--db-url`), every account's are kept there, keys encrypted with the master
key: the owner's as the admin's (the ones the job servers use), anyone else's
under the database user the cluster also uses for that account. Records an
account kept as files before are moved in when it is opened (the files are
kept as `*.moved`), and removing an account removes its connections and keys.
The section lists:

* **Service buttons**: Claude, OpenAI, Gemini, Muse, DeepSeek and thirteen more. A press
  opens the connection form with that service's setup and short steps; nothing
  is saved until you press **Save**. See
  [One-click services](studio.md#one-click-services).
* **Connections**: provider, model, server, where the key comes from, whether
  it is ready, today's usage and the daily cost limit, with **Test**, **Edit**
  and **Remove**. **Add connection** opens a form built from the provider's
  fields. Under the key box the form says which host the key will be sent to.
  **Test** in the form asks one short question with the values in the form,
  before anything is saved.
* **Strategy assistant**: the assistant's own settings: which connection it
  uses (picked from the list; empty uses the default connection), a model
  override, reasoning effort, timeouts, turns per task and size limits, with
  **Save**.
* **Providers**: the mappings, with **Edit**, **Copy** and **Remove** (a
  mapping in use can't be removed) and **Add provider**, folded under
  *Advanced*. **Import a connection file…** is next to the connections. The
  provider form has the name, address, path, key environment variable and
  description, and the whole mapping as JSON under *Advanced*.

### DeepSeek

`examples/deepseek-connection.json` holds a `deepseek` provider and a
`DeepSeek` connection (model `deepseek-flash`, with daily limits and prices).
It has no key in it. The **DeepSeek** button in **Settings → AI** uses this same
file: press it, paste your key, press **Test**, then **Save**. To import the
file by hand:

1. In **Settings → AI**, press **Import a connection file…** and choose the file.
2. The `DeepSeek` connection shows *not ready*: press **Edit** on it, paste
   your DeepSeek API key, press **Test**, then **Save**. On a server, the
   `DEEPSEEK_API_KEY` environment variable works too.

The connection form also shows the provider's own fields: **Thinking**
(off by default) and **Reasoning effort**, used for strategy questions. The
strategy assistant always runs with thinking off, because it doesn't pass
DeepSeek's reasoning back between tool calls, which DeepSeek requires.
Importing the file again replaces both records and removes the
connection's saved key.

### Adding another OpenAI-compatible provider

1. Import `examples/inference-providers/openai-chat.json` if it isn't there.
2. Under Providers, press **Copy** on `openai-chat`. Give the copy a name, its
   server's address and path. The copy's key environment variable starts
   empty; leave it empty or give a new one.
3. Save. The connection form opens: give a model, paste the key, press
   **Test**, then **Save**.

### Rules that keep a key on its host

* An environment variable can feed only one host. Saving or importing a mapping
  that would send the same variable to a second host is refused; leave the
  variable empty in a copy, or name another.
* When a mapping's address changes, connections that use it with a saved key
  and no `key_host` keep that key bound to the old host, so it is not sent to
  the new one (enter it again for the new host).
* Every change and every test needs the same write access as the rest of the
  settings: loopback, or the `X-Settings-Token` header (see
  [Who can change settings](settings.md#who-can-change-settings)).

## Studio's API

| Endpoint | |
| --- | --- |
| `GET /api/inference/schema` | The settings section for AI connections, in the JSON form the Settings page registers (one connection type per provider mapping). |
| `GET /api/inference/providers` | The stored mappings, and any records that are not valid mappings. |
| `GET /api/inference/providers/{name}` | One mapping as it was saved, for editing. |
| `PUT /api/inference/providers/{name}` | Add or replace a mapping (its JSON is the body). |
| `DELETE /api/inference/providers/{name}` | Remove a mapping that no connection uses. |
| `POST /api/inference/import` | Add mappings and connections from JSON, as above. |
| `GET /api/inference/export` | The records as a configuration file, keys by name only. |
| `GET /api/inference/connections` | Each connection with where its key comes from (`saved`, `environment`, `none`), whether it is ready, and today's usage. Never the key. |
| `PUT /api/inference/connections/{name}` | Create or change a connection. `api_key` sets the key, `clear_key: true` removes it. |
| `DELETE /api/inference/connections/{name}` | Remove the connection and its key. |
| `POST /api/inference/connections/{name}/test` | Ask one short question (`{"prompt": "..."}`, optional). It counts toward the limits. |
| `POST /api/inference/test` | Try connection values before saving them: the connection fields plus optional `api_key` and `prompt`. Nothing is saved. |

Like the rest of Studio's API, these answer only on this machine's own address,
and changes are accepted only as `application/json`. Changes and tests need
settings write access (loopback, or `X-Settings-Token`).

## Backtests

A backtest request takes `"ai": {"mode": ..., "max_calls": 200}`:

| Mode | What AI calls get |
| --- | --- |
| `off` (default) | Their fallbacks. Repeatable, free, and free of look-ahead. |
| `cache` | Saved answers first: with a database (`--db-url`), the `ai_answers` table, which also holds every answer the cluster's bots got; otherwise `<workspace>/.inference/cache.jsonl` from earlier runs. A question not seen before is asked for real, within `max_calls`, and saved. With `max_calls: 0` it only replays. |
| `live` | Real answers every time, within `max_calls`. |

`max_calls` is at most 10,000. The result reports `ai_calls` and
`ai_fallbacks`.

**Look-ahead.** A model asked about a date in the past may already know what
happened afterwards, so a backtest that uses real answers can look better than
the strategy would have done. Treat such results with suspicion, and compare
them with a run with AI off.

## Live deployments

* Each AI answer (or failure) is written to the deployment's log. After a
  restart, the strategy is rebuilt from the log and gets the same answers;
  nothing is asked again. If the strategy no longer asks the same questions in
  the same order, the deployment stops with an error rather than guess.
* While the kill switch is on, no AI call is made; every call gets its
  fallback.
* An AI answer is only a value in the strategy. Orders that follow from it pass
  the same position limits, risk checks and kill switch as any other order.
* A call holds up the deployment's next bar until it is answered or times out,
  so keep `timeout_secs` well below the bar interval.

## The compiled engine

A compiled strategy asks its AI questions through one hook, so the engine never
knows which provider answers:

```c
void ezt_set_inference(int (*ask)(void *ctx, const char *conn, const char *system,
                                  const char *prompt, void *sink,
                                  void (*write)(void *sink, const char *s, size_t n)),
                       void *ctx);   // ask returns 0 answered, 1 failed (fallback), 2 fatal
void ezt_ai_set_stopped(int stopped); // the kill switch: no call is made while it is on
```

`ezt_inference::engine::EngineBridge` turns any `Inference` (live, recording,
replay, cache, scripted) into that hook, so the engine gets the same
connections, limits, recorded answers and kill switch as Studio. With no hook
installed (a backtest) every call gets its fallback. The connections themselves
come from the configuration store, never from the engine.

Those two calls are for the whole plugin library, so every bot of a plugin would
share them. A job server gives each bot its own instead: right before it
launches a machine it calls

```c
void ezt_next_machine(ask, ctx, int ai_stopped, double bar_seconds); // for the next machine built on this thread
void ezt_machine_ai_set_stopped(sml::machine *m, int stopped);       // one running bot's kill switch
```

and the machine keeps that hook, kill switch and bar size (0: the default) for
its whole life. A machine with no hook of its own uses the library's.

## Bots on the cluster

A job server uses the AI connections and keys in the platform database (the
same records Studio's Settings and `ezt-db import` write; keys need the master
key). Each bot gets its own chain: real calls within the connection's limits,
unless the bot's AI kill switch is on. Every answer or failure is saved in the
`ai_answers` table under `bot <id>`, so a backtest in `cache` mode (or a rerun)
replays it instead of asking again.

A job server does not replay a bot's answers after a restart: it doesn't replay
the bot's past bars either, so the bot carries on from the current price and asks
again when it needs to.

Each bot's AI can be stopped and allowed again while it runs, and it stays that
way after a restart: `ai-stop <bot>` and `ai-start <bot>` in the CLI, the **Stop
AI** button in Studio's Cluster tab, or `POST /api/cluster/bots/{id}/ai` with
`{"stopped": true}`. The bot keeps running; its AI calls use their fallbacks.
Plugins built before this existed have no `ezt_next_machine`: the job server
says so when it loads one, and that plugin's bots get their fallbacks until it is
rebuilt.

## Tests

In a `.test.json` case, `"ai_answers": [{"match": "text in the question",
"answer": "take"}]` answers the calls whose question contains the text. Every
other call gets its fallback. Tests never call a real provider.
