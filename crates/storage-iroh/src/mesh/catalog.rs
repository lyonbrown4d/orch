//! Ordered, bounded frames for a single verified snapshot of the store.
//! A zero length followed by FIN is required to distinguish truncation.
use super::{MAX_BLOB, validate_hash};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) type Catalog = BTreeMap<String, Option<u64>>;
pub(super) const DEADLINE: Duration = Duration::from_secs(600);
const PAGE: usize = 1024;
const MAX_FRAME: usize = 96 * 1024;

pub(super) async fn write(tx: &mut (impl AsyncWrite + Unpin), items: Catalog) -> Result<()> {
    let mut iter = items.into_iter();
    while iter.len() != 0 {
        let page: Vec<_> = iter.by_ref().take(PAGE).collect();
        let bytes = serde_json::to_vec(&page)?;
        ensure!(bytes.len() <= MAX_FRAME, "oversized storage catalog frame");
        tx.write_u32(bytes.len() as u32).await?;
        tx.write_all(&bytes).await?;
    }
    tx.write_u32(0).await?;
    Ok(())
}

pub(super) async fn read(rx: &mut (impl AsyncRead + Unpin)) -> Result<Catalog> {
    let mut items = Catalog::new();
    loop {
        let len = rx.read_u32().await? as usize;
        if len == 0 {
            ensure!(
                rx.read(&mut [0]).await? == 0,
                "trailing storage catalog data"
            );
            return Ok(items);
        }
        ensure!(len <= MAX_FRAME, "oversized storage catalog frame");
        let mut bytes = vec![0; len];
        rx.read_exact(&mut bytes).await?;
        // Decode pairs rather than a map so repeated keys remain detectable.
        let page: Vec<(String, Option<u64>)> = serde_json::from_slice(&bytes)?;
        ensure!(
            (1..=PAGE).contains(&page.len()),
            "invalid storage catalog page"
        );
        for (hash, size) in page {
            validate_hash(&hash)?;
            ensure!(
                size.is_none_or(|n| n <= MAX_BLOB as u64),
                "invalid storage blob size"
            );
            ensure!(
                items.last_key_value().is_none_or(|(prev, _)| prev < &hash),
                "unordered or duplicate storage catalog entry"
            );
            items.insert(hash, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pages_keep_damaged_entries_and_require_a_complete_stream() -> Result<()> {
        let items: Catalog = (0..PAGE * 2 + 5)
            .map(|i| (format!("{i:064x}"), (i % 2 == 0).then_some(i as u64)))
            .collect();
        let mut wire = vec![];
        write(&mut wire, items.clone()).await?;
        assert_eq!(read(&mut wire.as_slice()).await?, items);
        assert!(read(&mut &wire[..wire.len() - 4]).await.is_err());
        assert!(read(&mut &wire[..wire.len() - 5]).await.is_err());
        wire.push(1);
        assert!(read(&mut wire.as_slice()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn malformed_duplicate_and_oversized_pages_are_rejected() -> Result<()> {
        let hash = "f".repeat(64);
        let entry = (hash.clone(), Some(1));
        let mut repeated = vec![];
        write(&mut repeated, Catalog::from([entry.clone()])).await?;
        repeated.truncate(repeated.len() - 4);
        write(&mut repeated, Catalog::from([entry.clone()])).await?;
        assert!(read(&mut repeated.as_slice()).await.is_err());
        for page in [
            serde_json::to_vec(&[entry.clone(), entry])?,
            serde_json::to_vec(&[(hash, MAX_BLOB + 1)])?,
            br#"[["invalid",null]]"#.to_vec(),
            b"[]".to_vec(),
            b"{".to_vec(),
            vec![0; MAX_FRAME + 1],
        ] {
            let mut wire = vec![];
            wire.write_u32(page.len() as u32).await?;
            wire.extend_from_slice(&page);
            wire.write_u32(0).await?;
            assert!(read(&mut wire.as_slice()).await.is_err());
        }
        Ok(())
    }
}
