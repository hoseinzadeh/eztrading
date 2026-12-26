# For coding agents

**Writing or changing a strategy (`.sm`)?** Read [docs/sml-guide.md](docs/sml-guide.md)
first. It fits in one read and holds a complete strategy to copy, the four rules, a
cheat sheet and the usual mistakes. For anything it doesn't list, use
[docs/sml-language.md](docs/sml-language.md).

```sh
cargo build --workspace                          # once: builds the SML compiler too
cargo run -q -p agent -- check my_strategy.sm    # syntax and states, with the compiler
cargo run -q -p studio -- --check my_strategy.sm # misspelt fields and methods, unused states
```

Run both: the compiler alone accepts a misspelt name. Neither finds a strategy that
never trades, so run a test as well: the guide shows how.

**Changing the platform itself?** Start with [docs/architecture.md](docs/architecture.md)
and [CONTRIBUTING.md](CONTRIBUTING.md), and run `cargo test --workspace`. SML's grammar
is `core/transpiler/src/eztrading.pest`. If you change what a strategy can say, update
both SML pages.

Never put API keys in the repository. Strategies trade on the simulated account
unless a person chooses otherwise.
