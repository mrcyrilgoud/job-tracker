//! SQL projections for CLI reads. Only the field registry supplies SQL;
//! user values are always bound parameters.
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{Map, Value};

use super::project::{canonical_field_name, COMPACT_FIELDS, COMPACT_WATCH_FIELDS};
use crate::error::{AppError, AppResult};
use crate::jobs::service::{get_job_attachments, get_job_events, job_filter_sql, JobFilters};

pub(crate) struct ReadProjection {
    fields: Vec<&'static str>,
    compact_watch: bool,
}

impl ReadProjection {
    pub(crate) fn new(fields: &[String], watches: bool) -> AppResult<Self> {
        let mut names = Vec::new();
        if fields.is_empty() {
            names.extend_from_slice(COMPACT_FIELDS);
            if watches {
                names.extend_from_slice(COMPACT_WATCH_FIELDS);
            }
        } else {
            for raw in fields {
                let name = canonical_field_name(raw)
                    .ok_or_else(|| AppError::from(format!("Unknown field '{}'", raw.trim())))?;
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        Ok(Self {
            fields: names,
            compact_watch: watches && fields.is_empty(),
        })
    }

    pub(crate) fn sql(&self) -> String {
        self.fields
            .iter()
            .map(|name| match *name {
                "companyName" => "c.name".into(),
                "companyStability" => "c.company_stability".into(),
                "employmentStability" => "c.employment_stability".into(),
                "events" | "attached" => "NULL".into(),
                // postingDate is the discovery timestamp stored in created_at.
                "postingDate" => "j.created_at".into(),
                // Derived in `map` from the stored `{state}: {detail}` string
                // so the JSON payload is the status, not the full result.
                "lastCheckStatus" => "j.last_check_result".into(),
                name => {
                    // All other keys correspond to allowlisted Job columns.
                    let column = crate::jobs::service::JOB_COLUMNS
                        .iter()
                        .find(|column| canonical_field_name(column) == Some(name))
                        .expect("registered Job field must have a SQL column");
                    format!("j.{column}")
                }
            })
            .collect::<Vec<String>>()
            .join(", ")
    }

    pub(crate) fn map(&self, row: &Row<'_>) -> rusqlite::Result<Value> {
        let mut object = Map::new();
        for (index, name) in self.fields.iter().enumerate() {
            use rusqlite::types::ValueRef;
            let mut value = match row.get_ref(index)? {
                ValueRef::Null if self.compact_watch && *name == "watchDisposition" => {
                    Value::String(String::new())
                }
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) if matches!(*name, "isFavorite" | "isNewFromWatch") => {
                    Value::Bool(n != 0)
                }
                ValueRef::Integer(n) => n.into(),
                ValueRef::Real(n) => n.into(),
                ValueRef::Text(_) => Value::String(row.get(index)?),
                ValueRef::Blob(_) => {
                    return Err(rusqlite::Error::InvalidColumnType(
                        index,
                        name.to_string(),
                        rusqlite::types::Type::Blob,
                    ))
                }
            };
            if *name == "lastCheckStatus" {
                value = super::project::last_check_status(value.as_str())
                    .map(Value::String)
                    .unwrap_or(Value::Null);
            }
            object.insert((*name).into(), value);
        }
        Ok(Value::Object(object))
    }

    pub(crate) fn list(&self, conn: &Connection, filters: &JobFilters) -> AppResult<Value> {
        let (where_sql, mut values) = job_filter_sql(filters);
        let mut sql = format!("SELECT {} FROM jobs j JOIN companies c ON j.company_id = c.id{where_sql} ORDER BY j.updated_at DESC", self.sql());
        if let Some(limit) = filters.limit {
            sql.push_str(" LIMIT ?");
            values.push(Box::new(limit as i64));
        }
        let bound: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(bound.as_slice(), |row| self.map(row))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Value::Array(rows))
    }

    pub(crate) fn detail(&self, conn: &Connection, id: &str) -> AppResult<Value> {
        // Keep requested sections in the same SQLite read snapshot.
        let _snapshot = if conn.is_autocommit() {
            Some(conn.unchecked_transaction()?)
        } else {
            None
        };
        let sql = format!(
            "SELECT {} FROM jobs j JOIN companies c ON j.company_id = c.id WHERE j.id = ?1",
            self.sql()
        );
        let mut value = conn
            .query_row(&sql, params![id], |row| self.map(row))
            .optional()?
            .ok_or_else(|| AppError::from(format!("Job with ID {id} not found")))?;
        if self.fields.contains(&"events") {
            value["events"] = serde_json::to_value(get_job_events(conn, id)?)
                .map_err(|e| AppError::from(e.to_string()))?;
        }
        if self.fields.contains(&"attached") {
            value["attached"] = serde_json::to_value(get_job_attachments(conn, id)?)
                .map_err(|e| AppError::from(e.to_string()))?;
        }
        Ok(value)
    }
}
