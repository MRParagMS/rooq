# rooq-schema

[![crates.io](https://img.shields.io/crates/v/rooq-schema.svg)](https://crates.io/crates/rooq-schema)
[![docs.rs](https://docs.rs/rooq-schema/badge.svg)](https://docs.rs/rooq-schema)

Part of [Rooq](https://github.com/MRParagMS/rooq), entity-first PostgreSQL for Rust.

The schema model shared by both directions: the entity → model builder, the DDL renderer, the catalog introspector, the diff engine, database-first code generation and runtime schema verification.

**You probably want the [`rooq`](https://crates.io/crates/rooq) crate instead.** It re-exports
this crate together with the rest of Rooq. Depend on `rooq-schema` directly only if you build tools on
top of this layer.

```toml
[dependencies]
rooq = "0.0.1-dev.1"
```

See the [user guide](https://github.com/MRParagMS/rooq#user-guide) and the
[API documentation](https://docs.rs/rooq-schema).

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/MRParagMS/rooq/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/MRParagMS/rooq/blob/main/LICENSE-MIT) at your option.
