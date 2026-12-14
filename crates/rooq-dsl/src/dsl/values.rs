//! `IntoExpr` for the PostgreSQL value types of `rooq-types`: `PgInterval`,
//! `PgBits`, `PgMoney`, `PgPoint`, `IpAddr`, `u32` (`oid`), `PgRange`,
//! `JsonText` and `PgArray` values can be compared with columns of their type.

use std::fmt;
use std::net::IpAddr;

use serde::{Serialize, de::DeserializeOwned};

use super::expr::bind;
use crate::pgtypes::{JsonText, PgArray, PgBits, PgInterval, PgMoney, PgPoint, PgRange, RangeSubtype};
use crate::types::ArrayElement;

crate::impl_value_expr!(PgInterval, PgBits, PgMoney, PgPoint, IpAddr, u32);

impl<T: RangeSubtype> crate::dsl::IntoExpr<PgRange<T>> for PgRange<T> {
    fn into_render(self) -> std::sync::Arc<dyn crate::dsl::Render> {
        bind(self)
    }
}
impl<T: RangeSubtype> crate::dsl::IntoExpr<Option<PgRange<T>>> for PgRange<T> {
    fn into_render(self) -> std::sync::Arc<dyn crate::dsl::Render> {
        bind(Some(self))
    }
}

impl<T> crate::dsl::IntoExpr<JsonText<T>> for JsonText<T>
where
    T: Serialize + DeserializeOwned + fmt::Debug + Send + Sync + 'static,
{
    fn into_render(self) -> std::sync::Arc<dyn crate::dsl::Render> {
        bind(self)
    }
}

impl<T: ArrayElement + Clone + fmt::Debug> crate::dsl::IntoExpr<PgArray<T>> for PgArray<T> {
    fn into_render(self) -> std::sync::Arc<dyn crate::dsl::Render> {
        bind(self)
    }
}
