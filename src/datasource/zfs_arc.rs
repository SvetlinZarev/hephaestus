use crate::datasource::Reader;
use crate::metrics::zfs_arc::{DataSource, ZfsArcStats};
use std::collections::HashMap;
use tokio::time::Instant;

const PATH_ARCSTATS: &str = "/proc/spl/kstat/zfs/arcstats";

pub struct KstatZfs<R> {
    reader: R,
}

impl<R> KstatZfs<R>
where
    R: Reader,
{
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R> DataSource for KstatZfs<R>
where
    R: Reader,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn zfs_arc(&self) -> anyhow::Result<ZfsArcStats> {
        let content = self.reader.read_to_string(PATH_ARCSTATS).await?;
        let timestamp = Instant::now();
        let mut values = HashMap::new();

        // arcstats format:
        // line 0: header
        // line 1: header
        // line 2+: name type value
        for line in content.lines().skip(2) {
            let mut parts = line.split_whitespace();
            let Some(name) = parts.next() else { continue };
            if !matches!(name, "hits" | "misses" | "size" | "c" | "c_max") {
                continue;
            }

            parts.next(); // skip type
            let value = parts
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| anyhow::anyhow!("Missing or invalid ZFS ARC field: {name}"))?;
            values.insert(name, value);
        }

        let required = |name| {
            values
                .get(name)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("Missing ZFS ARC field: {name}"))
        };

        Ok(ZfsArcStats {
            timestamp,
            hits: required("hits")?,
            misses: required("misses")?,
            size: required("size")?,
            target_size: required("c")?,
            max_size: required("c_max")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::datasource::tests::HardcodedReader;
    use crate::datasource::zfs_arc::{KstatZfs, PATH_ARCSTATS};
    use crate::metrics::zfs_arc::DataSource;

    fn mock_arcstats_body(hits: u64, misses: u64, size: u64) -> String {
        format!(
            "250 1 0x01 1 1\n\
             name type value\n\
             hits 4 {hits}\n\
             misses 4 {misses}\n\
             size 4 {size}\n\
             c 4 2000\n\
             c_max 4 4000"
        )
    }

    #[tokio::test]
    async fn test_arc_stats_parsing_success() -> anyhow::Result<()> {
        let mut reader = HardcodedReader::new();
        let content = mock_arcstats_body(500, 100, 1024);
        reader.add_response(PATH_ARCSTATS, content);

        let data_source = KstatZfs::new(reader);
        let stats = data_source.zfs_arc().await?;

        assert_eq!(stats.hits, 500);
        assert_eq!(stats.misses, 100);
        assert_eq!(stats.size, 1024);
        assert_eq!(stats.target_size, 2000);
        assert_eq!(stats.max_size, 4000);

        Ok(())
    }

    #[tokio::test]
    async fn test_arc_stats_sequential_reads() -> anyhow::Result<()> {
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_ARCSTATS, mock_arcstats_body(10, 5, 100));
        reader.add_response(PATH_ARCSTATS, mock_arcstats_body(20, 10, 200));

        let data_source = KstatZfs::new(reader);

        let stats1 = data_source.zfs_arc().await?;
        assert_eq!(stats1.hits, 10);

        let stats2 = data_source.zfs_arc().await?;
        assert_eq!(stats2.hits, 20);

        Ok(())
    }

    #[tokio::test]
    async fn test_arc_stats_missing_file() {
        let reader = HardcodedReader::new(); // No response added
        let data_source = KstatZfs::new(reader);

        let result = data_source.zfs_arc().await;

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("File not found"));
    }

    #[tokio::test]
    async fn test_arc_stats_malformed_values() -> anyhow::Result<()> {
        let mut reader = HardcodedReader::new();
        let malformed = "header\nheader\nhits 4 NOT_A_NUMBER\nmisses 4 50";
        reader.add_response(PATH_ARCSTATS, malformed);

        let data_source = KstatZfs::new(reader);
        assert!(data_source.zfs_arc().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_arc_missing_fields_fail_and_real_zeroes_are_valid() {
        for key in ["hits", "misses", "size", "c", "c_max"] {
            let content = mock_arcstats_body(0, 0, 0)
                .lines()
                .filter(|line| !line.starts_with(&format!("{key} ")))
                .collect::<Vec<_>>()
                .join("\n");
            let mut reader = HardcodedReader::new();
            reader.add_response(PATH_ARCSTATS, content);
            assert!(KstatZfs::new(reader).zfs_arc().await.is_err());
        }
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_ARCSTATS, mock_arcstats_body(0, 0, 0));
        let stats = KstatZfs::new(reader).zfs_arc().await.unwrap();
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 0);
    }
}
