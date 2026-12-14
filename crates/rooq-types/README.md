# rooq-types

[![crates.io](https://img.shields.io/crates/v/rooq-types.svg)](https://crates.io/crates/rooq-types)
[![docs.rs](https://docs.rs/rooq-types/badge.svg)](https://docs.rs/rooq-types)

Part of [Rooq](https://github.com/MRParagMS/rooq), entity-first PostgreSQL for Rust.

Identifiers, errors and the mapping between Rust and PostgreSQL types: the `PgType` trait, PostgreSQL value types (ranges, intervals, network types, …), nullability markers and value converters.

**You probably want the [`rooq`](https://crates.io/crates/rooq) crate instead.** It re-exports
this crate together with the rest of Rooq. Depend on `rooq-types` directly only if you build tools on
top of this layer.

```toml
[dependencies]
rooq = "0.0.1-dev.1"
```

See the [user guide](https://github.com/MRParagMS/rooq#user-guide) and the
[API documentation](https://docs.rs/rooq-types).

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/MRParagMS/rooq/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/MRParagMS/rooq/blob/main/LICENSE-MIT) at your option.
