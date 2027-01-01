//! Access the state-machine table through redb transactions. All comparisons
//! precede the first write so a rejected command has no partial side effects.
use super::{DATA, DbResult, ErrorVerb, Store};
use crate::transaction::{CompareExchange, digest};
use redb::{ReadableTable, Table};
use std::ops::Bound::{Excluded, Included, Unbounded};

pub(super) fn apply(
    values: &mut Table<'_, &'static str, &'static str>,
    cmd: CompareExchange,
) -> DbResult<bool> {
    let (checks, writes) = match cmd {
        CompareExchange::Batch { checks, writes } => (checks, writes),
        CompareExchange::Single {
            key,
            expected,
            value,
        } => (vec![(key.clone(), expected)], vec![(key, Some(value))]),
    };
    for (key, expected) in checks {
        let current = values.get(key.as_str())?.map(|v| digest(v.value()));
        if current != expected {
            return Ok(false);
        }
    }
    for (key, value) in writes {
        match value {
            Some(value) => {
                values.insert(key.as_str(), value.as_str())?;
            }
            None => {
                values.remove(key.as_str())?;
            }
        }
    }
    Ok(true)
}

impl Store {
    pub(crate) async fn value(&self, key: String) -> Result<Option<String>, String> {
        self.run(ErrorVerb::Read, move |db| {
            let values = db.begin_read()?.open_table(DATA)?;
            Ok(values.get(key.as_str())?.map(|v| v.value().to_owned()))
        })
        .await
        .map_err(|err| err.to_string())
    }

    pub(crate) async fn scan(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        self.run(ErrorVerb::Read, move |db| {
            let values = db.begin_read()?.open_table(DATA)?;
            let lower = match after.as_deref() {
                Some(key) if key >= prefix.as_str() => Excluded(key),
                _ => Included(prefix.as_str()),
            };
            let mut page = Vec::new();
            // Seek straight to the cursor. Avoid building a successor for the
            // prefix, which need not exist as a valid UTF-8 string.
            for row in values.range::<&str>((lower, Unbounded))?.take(limit) {
                let (key, value) = row?;
                if !key.value().starts_with(&prefix) {
                    break;
                }
                page.push((key.value().to_owned(), value.value().to_owned()));
            }
            Ok(page)
        })
        .await
        .map_err(|err| err.to_string())
    }
}
