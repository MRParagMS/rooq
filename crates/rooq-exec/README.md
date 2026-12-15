# rooq-exec

[![crates.io](https://img.shields.io/crates/v/rooq-exec.svg)](https://crates.io/crates/rooq-exec)
[![docs.rs](https://docs.rs/rooq-exec/badge.svg)](https://docs.rs/rooq-exec)

Part of [Rooq](https://github.com/MRParagMS/rooq), entity-first PostgreSQL for Rust.

Execution: `DslContext`, `SELECT`/`UPDATE`/`DELETE` statements, upserts, updatable records, batched relationship loading, and operational features such as the outbox, queues, retention, partitions, replicas and observability.

**You probably want the [`rooq`](https://crates.io/crates/rooq) crate instead.** It re-exports
this crate together with the rest of Rooq. Depend on `rooq-exec` directly only if you build tools on
top of this layer.

```toml
[dependencies]
rooq = "0.0.1-dev.5"
```

See the [user guide](https://github.com/MRParagMS/rooq#user-guide) and the
[API documentation](https://docs.rs/rooq-exec).

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/MRParagMS/rooq/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/MRParagMS/rooq/blob/main/LICENSE-MIT) at your option.
