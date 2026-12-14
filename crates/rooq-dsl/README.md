# rooq-dsl

[![crates.io](https://img.shields.io/crates/v/rooq-dsl.svg)](https://crates.io/crates/rooq-dsl)
[![docs.rs](https://docs.rs/rooq-dsl/badge.svg)](https://docs.rs/rooq-dsl)

Part of [Rooq](https://github.com/MRParagMS/rooq), entity-first PostgreSQL for Rust.

The typed expression language: columns and fields, operators and conditions, the SQL function catalog, select lists and aliases, array and JSON expressions, and the `Multiset` type. Pure query building; it does no I/O.

**You probably want the [`rooq`](https://crates.io/crates/rooq) crate instead.** It re-exports
this crate together with the rest of Rooq. Depend on `rooq-dsl` directly only if you build tools on
top of this layer.

```toml
[dependencies]
rooq = "0.0.1-dev.2"
```

See the [user guide](https://github.com/MRParagMS/rooq#user-guide) and the
[API documentation](https://docs.rs/rooq-dsl).

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/MRParagMS/rooq/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/MRParagMS/rooq/blob/main/LICENSE-MIT) at your option.
