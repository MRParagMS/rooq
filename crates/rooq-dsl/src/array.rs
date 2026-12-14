//! Owned array parameters and raw column values, used by relation loading and
//! link writes (`unnest($1::bigint[]) WITH ORDINALITY`).
//!
//! Loading a relation for many parents sends all parent keys as one array
//! parameter, so the statement text doesn't depend on the number of parents.
//! [`BindArray`] builds that parameter from already-typed binds;
//! [`RawValue`] compares key values without knowing their Rust type.
//!
//! This module is not re-exported by the `rooq` facade; reach it as
//! `rooq_dsl::array`.
//!
//! # Examples
//!
//! ```
//! use std::sync::Arc;
//! use rooq_dsl::array::BindArray;
//!
//! // `WHERE books.author_id = ANY($1::bigint[])` with three parent keys.
//! let keys = BindArray(vec![Arc::new(1_i64), Arc::new(2_i64), Arc::new(3_i64)]);
//! assert_eq!(keys.0.len(), 3);
//! ```

use std::error::Error as StdError;

use bytes::{BufMut, BytesMut};
use postgres_types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};

use crate::dsl::Bind;

/// A one-dimensional array parameter built from already-typed binds. The
/// element type comes from the statement (`$1::bigint[]`), so any `ToSql`
/// value works, enums and `NULL`s included.
///
/// Binding it to a non-array parameter type fails when the statement is
/// sent.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use rooq::dsl::Bind;
/// use rooq_dsl::array::BindArray;
///
/// let ids: Vec<Bind> = vec![Arc::new(Some(7_i64)), Arc::new(None::<i64>)];
/// let param = BindArray(ids); // bound to `$1::bigint[]`: '{7,NULL}'
/// # let _ = param;
/// ```
#[derive(Debug, Clone, Default)]
pub struct BindArray(pub Vec<Bind>);

impl ToSql for BindArray {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        let elem = match ty.kind() {
            Kind::Array(e) => e,
            _ => return Err(format!("BindArray bound to non-array type {ty}").into()),
        };
        out.put_i32(1); // dimensions
        let null_flag = out.len();
        out.put_i32(0);
        out.put_u32(elem.oid());
        out.put_i32(i32::try_from(self.0.len())?);
        out.put_i32(1); // lower bound
        let mut has_null = false;
        for v in &self.0 {
            let len_at = out.len();
            out.put_i32(0);
            match v.to_sql_checked(elem, out)? {
                IsNull::Yes => {
                    has_null = true;
                    out[len_at..len_at + 4].copy_from_slice(&(-1i32).to_be_bytes());
                }
                IsNull::No => {
                    let len = i32::try_from(out.len() - len_at - 4)?;
                    out[len_at..len_at + 4].copy_from_slice(&len.to_be_bytes());
                }
            }
        }
        if has_null {
            out[null_flag..null_flag + 4].copy_from_slice(&1i32.to_be_bytes());
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Array(_))
    }

    to_sql_checked!();
}

/// The undecoded bytes of any column (`None` for `NULL`). Two values of the
/// same column type compare equal exactly when the server encoded them alike.
///
/// Decodes from a column of any type, so generic code can match rows by key
/// (for example parent and child keys in relation loading) without knowing
/// the key's Rust type.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// use rooq_dsl::array::RawValue;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let rows = ctx.query("SELECT 42::bigint, 42::bigint, NULL::bigint", &[]).await?;
/// let (a, b, c): (RawValue, RawValue, RawValue) = (rows[0].get(0), rows[0].get(1), rows[0].get(2));
/// assert_eq!(a, b);
/// assert_eq!(c, RawValue(None));
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RawValue(pub Option<Vec<u8>>);

impl<'a> FromSql<'a> for RawValue {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(RawValue(Some(raw.to_vec())))
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(RawValue(None))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}
