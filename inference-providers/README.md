# Inference provider mappings

Each `*.json` file here describes how to talk to one kind of inference API, so
that strategies can call an AI model through any provider without code changes.
They are built into Strategy Studio, and a file with the same name in the
workspace's `inference-providers/` folder replaces the built-in one (a new name
adds a provider). See [docs/inference.md](../docs/inference.md).

A mapping never contains a key. `{{key}}` is filled in from the connection's
key (entered in Settings, or an environment variable; see the docs).
