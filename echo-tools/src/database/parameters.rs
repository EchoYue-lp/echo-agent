//! Explicit wire types; values are bound by the concrete driver, never interpolated.

use base64::Engine;
use echo_core::error::{Result, ToolError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(super) enum SqlParameter {
    Null,
    Bool(bool),
    Integer(i64),
    Real(f64),
    Text(String),
    Binary(String),
}

/// SQL NULL has no text type. PostgreSQL must infer its type from the prepared
/// statement (OID 0), otherwise `integer_column = $1` becomes bigint = text.
pub(super) struct SqlNull;

impl sqlx::Type<sqlx::Postgres> for SqlNull {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        sqlx::postgres::PgTypeInfo::with_oid(sqlx::postgres::types::Oid(0))
    }
}
impl sqlx::Encode<'_, sqlx::Postgres> for SqlNull {
    fn encode_by_ref(
        &self,
        _: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        Ok(sqlx::encode::IsNull::Yes)
    }
}
impl sqlx::Type<sqlx::MySql> for SqlNull {
    fn type_info() -> sqlx::mysql::MySqlTypeInfo {
        <String as sqlx::Type<sqlx::MySql>>::type_info()
    }
}
impl sqlx::Encode<'_, sqlx::MySql> for SqlNull {
    fn encode_by_ref(
        &self,
        _: &mut Vec<u8>,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        Ok(sqlx::encode::IsNull::Yes)
    }
}

impl SqlParameter {
    pub(super) fn binary(&self) -> Result<Vec<u8>> {
        match self {
            Self::Binary(value) => base64::engine::general_purpose::STANDARD
                .decode(value)
                .map_err(|_| invalid("Binary SQL parameter must be standard base64")),
            _ => Err(invalid("Expected a binary SQL parameter")),
        }
    }

    pub(super) fn sqlite(&self) -> Result<rusqlite::types::Value> {
        use rusqlite::types::Value as V;
        Ok(match self {
            Self::Null => V::Null,
            Self::Bool(value) => V::Integer(i64::from(*value)),
            Self::Integer(value) => V::Integer(*value),
            Self::Real(value) if value.is_finite() => V::Real(*value),
            Self::Real(_) => return Err(invalid("SQL real parameter must be finite")),
            Self::Text(value) => V::Text(value.clone()),
            Self::Binary(_) => V::Blob(self.binary()?),
        })
    }
}

pub(super) fn invalid(message: &str) -> echo_core::error::ReactError {
    ToolError::InvalidParameter {
        name: "parameters".into(),
        message: message.into(),
    }
    .into()
}

pub(super) fn parse(value: Option<&Value>) -> Result<Vec<SqlParameter>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let parameters: Vec<SqlParameter> = serde_json::from_value(value.clone()).map_err(|_| {
        invalid("Expected typed SQL parameters: null/bool/integer/real/text/binary")
    })?;
    if parameters.len() > 256 {
        return Err(invalid("At most 256 SQL parameters are supported"));
    }
    for parameter in &parameters {
        let _ = parameter.sqlite()?;
    }
    Ok(parameters)
}

pub(super) fn schema() -> Value {
    serde_json::json!({"type":"array","maxItems":256,"items":{
        "type":"object","properties":{
            "type":{"type":"string","enum":["null","bool","integer","real","text","binary"]},
            "value":{"description":"Typed value; binary is standard base64; null omits value"}
        },"required":["type"],"additionalProperties":false
    }})
}
