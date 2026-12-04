use std::collections::{HashMap, HashSet};

use rusqlite::types::Value as SqlValue;
use rusqlite::{Statement, params_from_iter};

use crate::{AppDatabase, Result};

/// Dynamic parameters accepted by the SQLite compatibility query surface.
///
/// Named keys retain their `$`, `:`, or `@` prefix, just as they do in the
/// TypeScript `AppDatabase` adapter. Unused named entries are ignored.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SqlParams {
    #[default]
    None,
    Named(HashMap<String, SqlValue>),
    Positional(Vec<SqlValue>),
}

impl From<()> for SqlParams {
    fn from((): ()) -> Self {
        Self::None
    }
}

impl From<HashMap<String, SqlValue>> for SqlParams {
    fn from(parameters: HashMap<String, SqlValue>) -> Self {
        Self::Named(parameters)
    }
}

impl From<Vec<SqlValue>> for SqlParams {
    fn from(parameters: Vec<SqlValue>) -> Self {
        Self::Positional(parameters)
    }
}

/// A dynamically typed SQLite row keyed by the statement's column names.
pub type SqlRow = HashMap<String, SqlValue>;

impl AppDatabase {
    /// Execute a statement with the same positional/named binding rules as `database.ts`.
    pub fn run(&self, sql: &str, parameters: impl Into<SqlParams>) -> Result<()> {
        let mut statement = self.connection().prepare(sql)?;
        match parameters.into() {
            SqlParams::None => {
                statement.execute([])?;
            }
            SqlParams::Positional(parameters) => {
                statement.execute(params_from_iter(parameters))?;
            }
            SqlParams::Named(parameters) => {
                let parameters = mentioned_parameters(sql, parameters);
                let bindings = named_bindings(&parameters);
                statement.execute(bindings.as_slice())?;
            }
        }
        Ok(())
    }

    /// Return every row, coercing SQLite values through rusqlite's owned value type.
    pub fn query_all(&self, sql: &str, parameters: impl Into<SqlParams>) -> Result<Vec<SqlRow>> {
        let mut statement = self.connection().prepare(sql)?;
        let column_names = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let parameters = parameters.into();
        let rows = match parameters {
            SqlParams::None => collect_rows(&mut statement, [], &column_names)?,
            SqlParams::Positional(parameters) => {
                collect_rows(&mut statement, params_from_iter(parameters), &column_names)?
            }
            SqlParams::Named(parameters) => {
                let parameters = mentioned_parameters(sql, parameters);
                let bindings = named_bindings(&parameters);
                collect_rows(&mut statement, bindings.as_slice(), &column_names)?
            }
        };
        Ok(rows)
    }

    /// Return the first row or `None`, matching the TypeScript `queryOne` null contract.
    pub fn query_one(&self, sql: &str, parameters: impl Into<SqlParams>) -> Result<Option<SqlRow>> {
        Ok(self.query_all(sql, parameters)?.into_iter().next())
    }
}

fn collect_rows<P>(
    statement: &mut Statement<'_>,
    parameters: P,
    column_names: &[String],
) -> Result<Vec<SqlRow>>
where
    P: rusqlite::Params,
{
    let rows = statement
        .query_map(parameters, |row| {
            let mut values = HashMap::with_capacity(column_names.len());
            for (index, name) in column_names.iter().enumerate() {
                values.insert(name.clone(), row.get::<_, SqlValue>(index)?);
            }
            Ok(values)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn named_bindings(parameters: &[(String, SqlValue)]) -> Vec<(&str, &dyn rusqlite::ToSql)> {
    parameters
        .iter()
        .map(|(name, value)| (name.as_str(), value as &dyn rusqlite::ToSql))
        .collect()
}

fn mentioned_parameters(
    sql: &str,
    parameters: HashMap<String, SqlValue>,
) -> Vec<(String, SqlValue)> {
    let mentioned = sql
        .match_indices(['$', ':', '@'])
        .filter_map(|(start, marker)| {
            let suffix = &sql[start + marker.len()..];
            let mut characters = suffix.char_indices();
            let (_, first) = characters.next()?;
            if !(first == '_' || first.is_ascii_alphabetic()) {
                return None;
            }
            let length = characters
                .find_map(|(index, character)| {
                    (!(character == '_' || character.is_ascii_alphanumeric())).then_some(index)
                })
                .unwrap_or(suffix.len());
            Some(sql[start..=start].to_owned() + &suffix[..length])
        })
        .collect::<HashSet<_>>();
    parameters
        .into_iter()
        .filter(|(name, _)| mentioned.contains(name))
        .collect()
}
