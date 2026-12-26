# Inference provider mappings

Each `*.json` file here describes how to talk to one kind of inference API, so
that strategies can call an AI model through any provider without code changes.
They are examples in the database's configuration file format, and nothing
loads them by itself. Import the ones you want with `ezt-db import FILE`, or
into Strategy Studio (`POST /api/inference/import`, or the settings page).
`../inference-connection.json` is an example connection that takes its key from
`ANTHROPIC_API_KEY` when imported with `ezt-db`. See
[docs/inference.md](../../docs/inference.md).

Reply paths (`response.text` and the token counts) are dotted: a number picks an
item of a list, `*` the first item that has the rest of the path, and `+` adds
two counts together.

A mapping never contains a key. `{{key}}` is filled in from the connection's
key (entered in Settings, or an environment variable; see the docs).

A mapping may also declare `fields` of its own (for example a thinking mode),
which Studio shows in the connection form and which the request uses as
`{{<key>}}`; see [A mapping's own fields](../../docs/inference.md#a-mappings-own-fields).
`../deepseek-connection.json` is an example, with a DeepSeek connection whose
key you enter in Settings.

## The `chat` section

Strategies send one question and read one answer, which the fields above
describe. The strategy-writing assistant holds a conversation with tool calls,
whose shape differs too much between services to write as placeholders. A
mapping that the assistant may use therefore names one of three conversation
formats, and may adjust it:

```json
"chat": {
  "format": "openai",
  "path": "/v1/chat/completions",
  "max_tokens": "max_completion_tokens",
  "temperature": "temperature",
  "effort": "reasoning_effort",
  "body": { "store": false }
}
```

| Field | Meaning |
| --- | --- |
| `format` | `anthropic` (Messages API), `openai` (Chat Completions, which most other services and local servers also accept) or `gemini` (generateContent). Required. |
| `path` | Where conversations are posted, if not the mapping's own `path`. Only `{{model}}` may appear in it. |
| `max_tokens` | Dotted path for the answer-size limit, if the service names it differently (default `max_tokens`, or `generationConfig.maxOutputTokens` for `gemini`). |
| `temperature` | Dotted path for the temperature, sent only when the assistant settings give one. |
| `effort` | Dotted path for a reasoning-effort setting. Without it, an effort in the assistant settings is refused rather than silently ignored. |
| `body` | Extra fields merged into every request, such as a caching or privacy flag. Only the mapping's own fields may be used as placeholders here, so no key can end up in a body. |

The address, headers and key are the mapping's own, so a connection's
`base_url`, saved key and limits apply to the assistant as well. All four
example mappings have a `chat` section.
