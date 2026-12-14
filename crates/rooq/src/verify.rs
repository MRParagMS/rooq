//! Startup schema verification: `ctx.verify_schema::<AppSchema>(mode)`.

use rooq_exec::{DslContext, Error, Result};
use rooq_schema::{SchemaDef, VerifyMode, VerifyReport, introspect, verify};

/// Checks at startup that the live database matches the entities.
///
/// Implemented for [`DslContext`] and in the [`prelude`](crate::prelude). It
/// introspects the database's catalog and compares it with
/// [`SchemaDef::model`]: missing tables and columns, type and nullability
/// differences, constraints, indexes and sequences. [`VerifyMode`] decides
/// which differences are errors: [`VerifyMode::Compatible`] (the usual choice)
/// only those that break decoding or queries, [`VerifyMode::Strict`] every
/// difference, [`VerifyMode::Warn`] none (everything is a warning), and
/// [`VerifyMode::Off`] skips the check. It also warns about collations whose
/// recorded version differs from the library's (indexes using them may need a
/// `REINDEX`).
///
/// The same comparison is available from the command line as
/// `rooq schema verify`.
///
/// # Examples
///
/// ```no_run
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// # async fn example() -> rooq::Result<()> {
/// let ctx = DslContext::connect(&std::env::var("DATABASE_URL").unwrap())?;
/// // Refuse to start against a database the entities don't match.
/// ctx.verify_schema_or_fail::<AppSchema>(VerifyMode::Compatible).await?;
/// # Ok(())
/// # }
/// ```
pub trait VerifySchema {
    /// Compares the live database with the entities of `S` and returns the report.
    ///
    /// The returned report may contain errors: check [`VerifyReport::is_ok`],
    /// or use [`verify_schema_or_fail`](Self::verify_schema_or_fail).
    /// [`VerifyMode::Off`] returns an empty report without touching the
    /// database.
    ///
    /// # Errors
    ///
    /// Only connection and catalog query errors; schema differences are in the
    /// report.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let report = ctx.verify_schema::<AppSchema>(VerifyMode::Strict).await?;
    /// for warning in &report.warnings {
    ///     eprintln!("schema warning: {warning}");
    /// }
    /// if !report.is_ok() {
    ///     eprintln!("{report}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn verify_schema<S: SchemaDef>(
        &self,
        mode: VerifyMode,
    ) -> impl Future<Output = Result<VerifyReport>> + Send;

    /// Like [`verify_schema`](Self::verify_schema), but turns a report with errors into `Err`.
    ///
    /// A report with warnings only is returned as `Ok`.
    ///
    /// # Errors
    ///
    /// [`Error::SchemaMismatch`] with the rendered report when it has errors,
    /// plus the connection and catalog errors of `verify_schema`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// match ctx.verify_schema_or_fail::<AppSchema>(VerifyMode::Compatible).await {
    ///     Ok(_) => println!("schema OK"),
    ///     Err(rooq::Error::SchemaMismatch(report)) => panic!("run the migrations first:\n{report}"),
    ///     Err(e) => return Err(e),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn verify_schema_or_fail<S: SchemaDef>(
        &self,
        mode: VerifyMode,
    ) -> impl Future<Output = Result<VerifyReport>> + Send;
}

impl VerifySchema for DslContext {
    async fn verify_schema<S: SchemaDef>(&self, mode: VerifyMode) -> Result<VerifyReport> {
        if mode == VerifyMode::Off {
            return Ok(VerifyReport::default());
        }
        let model = S::model();
        let names: Vec<String> = model
            .collations
            .iter()
            .map(|c| format!("{}.{}", c.schema, c.name))
            .collect();
        let (live, stale) = self
            .with_connection(async |client| -> rooq_exec::Result<_> {
                let live = introspect(client).await?;
                // A collation whose recorded version differs from the
                // library's (ICU upgrade, PG19's Unicode update) may order
                // indexes differently than the server now compares.
                let stale: Vec<String> = client
                    .query(
                        "SELECT n.nspname || '.' || c.collname FROM pg_collation c
                         JOIN pg_namespace n ON n.oid = c.collnamespace
                         WHERE (n.nspname || '.' || c.collname) = ANY($1)
                           AND c.collversion IS DISTINCT FROM pg_collation_actual_version(c.oid)",
                        &[&names],
                    )
                    .await?
                    .iter()
                    .map(|r| r.get(0))
                    .collect();
                Ok((live, stale))
            })
            .await??;
        let mut report = verify(&live, &model, mode);
        for c in stale {
            report.warnings.push(format!(
                "collation {c}: recorded version differs from the library version; REINDEX the indexes using it, then ALTER COLLATION … REFRESH VERSION"
            ));
        }
        Ok(report)
    }

    async fn verify_schema_or_fail<S: SchemaDef>(&self, mode: VerifyMode) -> Result<VerifyReport> {
        let report = self.verify_schema::<S>(mode).await?;
        if report.is_ok() {
            Ok(report)
        } else {
            Err(Error::SchemaMismatch(report.to_string()))
        }
    }
}
