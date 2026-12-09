# Inference provider mappings

Each `*.json` file here describes how to talk to one kind of inference API, so
that strategies can call an AI model through any provider without code changes.
They are examples: nothing loads them by itself. Import the ones you want
into Strategy Studio (`POST /api/inference/import`, or the settings page), where
they are kept in the config store. See [docs/inference.md](../../docs/inference.md).

A mapping never contains a key. `{{key}}` is filled in from the connection's
key (entered in Settings, or an environment variable; see the docs).
