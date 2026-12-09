# Inference provider mappings

Each `*.json` file here describes how to talk to one kind of inference API, so
that strategies can call an AI model through any provider without code changes.
They are examples in the database's configuration file format, and nothing
loads them by itself. Import the ones you want with `ezt-db import FILE`, or
into Strategy Studio (`POST /api/inference/import`, or the settings page).
`../inference-connection.json` is an example connection that takes its key from
`ANTHROPIC_API_KEY` when imported with `ezt-db`. See
[docs/inference.md](../../docs/inference.md).

A mapping never contains a key. `{{key}}` is filled in from the connection's
key (entered in Settings, or an environment variable; see the docs).
