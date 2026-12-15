//! Rooq's `tracing` output against a real server: what each statement,
//! transaction and failure logs, and that no data reaches the log.
//!
//! Skipped unless `ROOQ_TEST_DATABASE_URL` names a server.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rooq::logging::{LogConfig, SqlLogging};
use rooq::prelude::*;
use rooq_doc_schema::*;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// One event or span, with its fields rendered as text.
#[derive(Debug, Clone)]
struct Entry {
    level: Level,
    target: String,
    name: String,
    fields: BTreeMap<String, String>,
}

/// A subscriber that keeps everything it is sent.
#[derive(Default)]
struct Capture {
    events: Mutex<Vec<Entry>>,
    spans: Mutex<BTreeMap<u64, Entry>>,
    next: AtomicU64,
}

struct Fields<'a>(&'a mut BTreeMap<String, String>);

impl Visit for Fields<'_> {
    fn record_debug(&mut self, f: &Field, v: &dyn Debug) {
        self.0.insert(f.name().to_string(), format!("{v:?}"));
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.0.insert(f.name().to_string(), v.to_string());
    }
}

impl Subscriber for &'static Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, a: &Attributes<'_>) -> Id {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut fields = BTreeMap::new();
        a.record(&mut Fields(&mut fields));
        let m = a.metadata();
        self.spans.lock().unwrap().insert(
            id,
            Entry { level: *m.level(), target: m.target().into(), name: m.name().into(), fields },
        );
        Id::from_u64(id)
    }
    fn record(&self, id: &Id, r: &Record<'_>) {
        if let Some(s) = self.spans.lock().unwrap().get_mut(&id.into_u64()) {
            r.record(&mut Fields(&mut s.fields));
        }
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, e: &Event<'_>) {
        let mut fields = BTreeMap::new();
        e.record(&mut Fields(&mut fields));
        let m = e.metadata();
        self.events.lock().unwrap().push(Entry {
            level: *m.level(),
            target: m.target().into(),
            name: m.name().into(),
            fields,
        });
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

impl Capture {
    fn events_named(&self, name: &str) -> Vec<Entry> {
        self.events.lock().unwrap().iter().filter(|e| e.name == name).cloned().collect()
    }

    /// Every field of every event and span, for leak checks.
    fn all_text(&self) -> String {
        let mut out = String::new();
        for e in self.events.lock().unwrap().iter() {
            out.push_str(&format!("{e:?}\n"));
        }
        for s in self.spans.lock().unwrap().values() {
            out.push_str(&format!("{s:?}\n"));
        }
        out
    }
}

#[test]
fn logs_statements_transactions_and_failures_without_data() {
    if std::env::var("ROOQ_TEST_DATABASE_URL").is_err() {
        eprintln!("skipped: set ROOQ_TEST_DATABASE_URL to run the database checks");
        return;
    }
    let capture: &'static Capture = Box::leak(Box::default());
    // A current-thread runtime, so the thread-local subscriber sees every task.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _guard = tracing::subscriber::set_default(capture);
    rt.block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = db.ctx.with_logging(LogConfig::new().sql(SqlLogging::Redacted));
        let secret = "ada.lovelace@example.com";

        // A successful insert: one query span, one DEBUG event.
        ctx.labeled("authors.create")
            .insert_new(NewAuthor { name: "Ada".into(), email: Some(secret.into()) })
            .await
            .unwrap();
        let finished = capture.events_named("rooq.query.finished");
        let insert = finished
            .iter()
            .find(|e| e.fields["db.operation.name"] == "INSERT")
            .expect("an INSERT event");
        assert_eq!(insert.level, Level::DEBUG);
        assert_eq!(insert.target, "rooq::query");
        assert_eq!(insert.fields["rooq.label"], "authors.create");
        assert_eq!(insert.fields["rooq.rows"], "1");
        assert!(insert.fields["rooq.src"].contains("logging.rs"), "{:?}", insert.fields);
        let spans = capture.spans.lock().unwrap().clone();
        let span = spans
            .values()
            .find(|s| s.name == "rooq.query" && s.fields.get("db.operation.name").map(String::as_str) == Some("INSERT"))
            .expect("an INSERT span");
        assert_eq!(span.level, Level::INFO);
        assert_eq!(span.fields["db.system.name"], "postgresql");
        assert_eq!(span.fields["otel.kind"], "client");
        assert_eq!(span.fields["otel.status_code"], "OK");
        assert_eq!(span.fields["otel.name"], "INSERT authors.create");

        // A unique violation: the server's DETAIL names the e-mail address.
        let dup = ctx
            .insert_new(NewAuthor { name: "Ada again".into(), email: Some(secret.into()) })
            .await
            .err()
            .expect("a unique violation");
        assert!(dup.detail().unwrap_or("").contains(secret), "the error itself keeps the detail");
        let failed = capture.events_named("rooq.query.failed");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].level, Level::INFO, "constraint violations are expected failures");
        assert_eq!(failed[0].fields["error.type"], "23505");
        assert!(failed[0].fields["error.message"].contains("duplicate key"));

        // Literals in raw SQL are redacted.
        ctx.execute(&format!("UPDATE authors SET name = 'Countess' WHERE email = '{secret}' AND id > 0"), &[])
            .await
            .unwrap();
        let update = capture
            .events_named("rooq.query.finished")
            .into_iter()
            .find(|e| e.fields["db.operation.name"] == "UPDATE")
            .unwrap();
        assert_eq!(
            update.fields["db.query.text"],
            "UPDATE authors SET name = ? WHERE email = ? AND id > ?"
        );

        // Transactions: committed, rolled back, savepoints.
        ctx.transaction(async |tx: DslContext| {
            tx.select(AUTHOR.name).from(AUTHOR).fetch().await?;
            tx.transaction(async |inner: DslContext| inner.select(AUTHOR.id).from(AUTHOR).fetch().await)
                .await?;
            Ok(())
        })
        .await
        .unwrap();
        let rolled = ctx
            .labeled("authors.bad")
            .transaction(async |tx: DslContext| {
                tx.execute("SELECT * FROM no_such_table", &[]).await?;
                Ok(())
            })
            .await;
        assert!(rolled.is_err());
        assert_eq!(capture.events_named("rooq.transaction.committed").len(), 1);
        assert_eq!(capture.events_named("rooq.savepoint.released").len(), 1);
        let rb = capture.events_named("rooq.transaction.rolled_back");
        assert_eq!(rb.len(), 1);
        assert_eq!(rb[0].fields["error.type"], "42P01");
        assert_eq!(rb[0].fields["rooq.label"], "authors.bad");
        let undefined = capture
            .events_named("rooq.query.failed")
            .into_iter()
            .find(|e| e.fields["error.type"] == "42P01")
            .unwrap();
        assert_eq!(undefined.level, Level::WARN);
        let tx_spans = capture
            .spans
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.name == "rooq.transaction")
            .map(|s| s.fields["rooq.outcome"].clone())
            .collect::<Vec<_>>();
        assert_eq!(tx_spans, ["committed", "rolled_back"]);

        // A data exception: the server's message quotes the bad value.
        let bad = ctx.query("SELECT 'card-4111-1111'::int", &[]).await.unwrap_err();
        assert!(format!("{bad:?}").contains("4111"), "the error itself keeps the message");
        let cast = capture
            .events_named("rooq.query.failed")
            .into_iter()
            .find(|e| e.fields["error.type"] == "22P02")
            .unwrap();
        assert_eq!(cast.fields["error.message"], "data exception (SQLSTATE 22P02)");

        // Every checkout is reported to rooq::pool.
        assert!(!capture.events_named("rooq.pool.checkout").is_empty());

        // Nothing anywhere names the e-mail address.
        let all = capture.all_text();
        assert!(!all.contains(secret), "leaked: {all}");
        assert!(!all.contains("lovelace"), "leaked: {all}");
        assert!(!all.contains("4111"), "leaked: {all}");

        db.drop().await.unwrap();
    });
}
