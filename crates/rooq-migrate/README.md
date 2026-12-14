# rooq-migrate

[![crates.io](https://img.shields.io/crates/v/rooq-migrate.svg)](https://crates.io/crates/rooq-migrate)
[![docs.rs](https://docs.rs/rooq-migrate/badge.svg)](https://docs.rs/rooq-migrate)

Part of [Rooq](https://github.com/MRParagMS/rooq), entity-first PostgreSQL for Rust.

Migrations: SQL migration files, shadow databases, the diff pipeline that writes the next migration from your entities, safety lints and the runner.

**You probably want the [`rooq`](https://crates.io/crates/rooq) crate instead.** It re-exports
this crate together with the rest of Rooq. Depend on `rooq-migrate` directly only if you build tools on
top of this layer.

```toml
[dependencies]
rooq = "0.0.1-dev.2"
```

See the [user guide](https://github.com/MRParagMS/rooq#user-guide) and the
[API documentation](https://docs.rs/rooq-migrate).

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/MRParagMS/rooq/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/MRParagMS/rooq/blob/main/LICENSE-MIT) at your option.
