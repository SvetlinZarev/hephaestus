use crate::datasource::Reader;
use crate::metrics::zfs_dataset::{DataSource, DatasetIoStats, ZfsDatasetStats};

const KSTAT_ZFS: &str = "/proc/spl/kstat/zfs";

pub struct KstatZfsDatasetIo<R> {
    reader: R,
}

impl<R> KstatZfsDatasetIo<R>
where
    R: Reader,
{
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    fn parse_objset(&self, pool: &str, content: &str) -> Option<DatasetIoStats> {
        let mut ds_name = String::new();
        let (mut reads, mut writes, mut nread, mut nwritten) = (None, None, None, None);

        // ZFS kstats have 2 header lines
        for line in content.lines().skip(2) {
            let mut parts = line.split_whitespace();
            let Some(name) = parts.next() else { continue };
            parts.next(); // skip type field
            let value = parts.next();

            match name {
                "dataset_name" => ds_name = value?.to_string(),
                "reads" => reads = Some(value?.parse().ok()?),
                "writes" => writes = Some(value?.parse().ok()?),
                "nread" => nread = Some(value?.parse().ok()?),
                "nwritten" => nwritten = Some(value?.parse().ok()?),
                _ => {}
            }
        }

        // Filter out snapshots and empty entries
        if ds_name.is_empty() || ds_name.contains('@') {
            return None;
        }

        Some(DatasetIoStats {
            pool: pool.to_string(),
            dataset: ds_name,
            reads: reads?,
            writes: writes?,
            nread: nread?,
            nwritten: nwritten?,
        })
    }
}

impl<R> DataSource for KstatZfsDatasetIo<R>
where
    R: Reader,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn zfs_dataset(&self) -> anyhow::Result<ZfsDatasetStats> {
        let mut datasets = Vec::new();

        let pool_entries = self.reader.read_dir(KSTAT_ZFS).await?;
        for pool_entry in pool_entries {
            if !pool_entry.is_dir {
                continue;
            }

            let pool_name = &pool_entry.name;

            let objset_entries = match self.reader.read_dir(&pool_entry.path).await {
                Ok(entries) => entries,
                Err(e) => {
                    tracing::warn!(pool=%pool_name, error=%e, "Skipping ZFS pool: cannot list datasets");
                    continue;
                }
            };
            for obj_entry in objset_entries {
                if !obj_entry.name.starts_with("objset-") {
                    continue;
                }

                let content = match self.reader.read_to_string(&obj_entry.path).await {
                    Ok(content) => content,
                    Err(e) => {
                        tracing::warn!(pool=%pool_name, path=%obj_entry.path.display(), error=%e, "Skipping ZFS dataset: cannot read statistics");
                        continue;
                    }
                };
                if let Some(ds_stats) = self.parse_objset(pool_name, &content) {
                    datasets.push(ds_stats);
                }
            }
        }

        Ok(ZfsDatasetStats {
            timestamp: tokio::time::Instant::now(),
            datasets,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasource::tests::HardcodedReader;
    use std::io::ErrorKind;

    fn mock_objset_body(name: &str, reads: u64, writes: u64) -> String {
        format!(
            "250 1 0x01 1 1\n\
             name type value\n\
             dataset_name string {name}\n\
             reads u64 {reads}\n\
             writes u64 {writes}\n\
             nread u64 {nread}\n\
             nwritten u64 {nwritten}",
            nread = reads * 1024,
            nwritten = writes * 1024
        )
    }

    #[tokio::test]
    async fn test_parse_objset_logic() {
        let reader = HardcodedReader::new();
        let ds = KstatZfsDatasetIo::new(reader);

        // 1. Test valid filesystem
        let content = mock_objset_body("tank/home", 100, 50);
        let stats = ds.parse_objset("tank", &content).unwrap();
        assert_eq!(stats.dataset, "tank/home");
        assert_eq!(stats.reads, 100);
        assert_eq!(stats.writes, 50);

        // 2. Test snapshot filtering (should return None)
        let snap_content = mock_objset_body("tank/home@snap1", 10, 10);
        let stats = ds.parse_objset("tank", &snap_content);
        assert!(stats.is_none(), "Snapshots must be filtered out");

        // 3. Test malformed content (missing dataset_name)
        let malformed = "header\nheader\nreads u64 100";
        let stats = ds.parse_objset("tank", malformed);
        assert!(stats.is_none());
    }

    #[tokio::test]
    async fn test_dataset_io_sequential_updates() -> anyhow::Result<()> {
        let mut reader = HardcodedReader::new();
        let path = "/proc/spl/kstat/zfs/tank/objset-0x1";

        // Scenario: Dataset IO increases over two scrapes
        reader.add_response(path, mock_objset_body("tank/data", 100, 50));
        reader.add_response(path, mock_objset_body("tank/data", 110, 55));
        let ds = KstatZfsDatasetIo::new(reader);

        let content1 = ds.reader.read_to_string(path).await?;
        let stats1 = ds.parse_objset("tank", &content1).unwrap();
        assert_eq!(stats1.reads, 100);

        let content2 = ds.reader.read_to_string(path).await?;
        let stats2 = ds.parse_objset("tank", &content2).unwrap();
        assert_eq!(stats2.reads, 110);

        Ok(())
    }

    #[tokio::test]
    async fn test_dataset_io_not_found() {
        let reader = HardcodedReader::new(); // No paths added
        let ds = KstatZfsDatasetIo::new(reader);

        let result = ds.reader.read_to_string("/non/existent/path").await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn test_parsing_with_other_kstats_present() {
        let reader = HardcodedReader::new();
        let ds = KstatZfsDatasetIo::new(reader);

        // Ensure that extra kstat fields don't break the parser
        let content = format!(
            "{}\nrandom_stat u64 12345\nanother_one string hello",
            mock_objset_body("tank/test", 5, 5)
        );

        let stats = ds.parse_objset("tank", &content).unwrap();
        assert_eq!(stats.dataset, "tank/test");
        assert_eq!(stats.reads, 5);
    }

    #[test]
    fn test_missing_or_invalid_dataset_counters_are_omitted() {
        let ds = KstatZfsDatasetIo::new(HardcodedReader::new());
        for key in ["reads", "writes", "nread", "nwritten"] {
            let base = mock_objset_body("tank/data", 0, 0)
                .lines()
                .filter(|line| !line.starts_with(&format!("{key} ")))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(ds.parse_objset("tank", &base).is_none());
            assert!(
                ds.parse_objset("tank", &format!("{base}\n{key} u64 invalid"))
                    .is_none()
            );
        }
        let stats = ds
            .parse_objset("tank", &mock_objset_body("tank/data", 0, 0))
            .unwrap();
        assert_eq!(stats.reads, 0);
        assert_eq!(stats.nwritten, 0);
    }

    struct FaultReader {
        inner: HardcodedReader,
        unreadable_file: String,
        unreadable_dir: String,
    }
    impl Reader for FaultReader {
        async fn read_to_string(
            &self,
            path: impl AsRef<std::path::Path> + Send,
        ) -> std::io::Result<String> {
            if path.as_ref().to_string_lossy() == self.unreadable_file {
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "fixture read failure",
                ));
            }
            self.inner.read_to_string(path).await
        }
        async fn read_dir(
            &self,
            path: impl AsRef<std::path::Path> + Send,
        ) -> std::io::Result<Vec<crate::datasource::DirEntry>> {
            if path.as_ref().to_string_lossy() == self.unreadable_dir {
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "fixture directory failure",
                ));
            }
            self.inner.read_dir(path).await
        }
    }

    #[tokio::test]
    async fn test_unreadable_pool_and_dataset_do_not_hide_healthy_metrics() {
        use crate::domain::Metric;
        let mut inner = HardcodedReader::new();
        let good = format!("{KSTAT_ZFS}/tank/objset-good");
        let unreadable_file = format!("{KSTAT_ZFS}/tank/objset-unreadable");
        let unreadable_dir = format!("{KSTAT_ZFS}/badpool");
        inner.add_response(&good, mock_objset_body("tank/good", 0, 0));
        inner.add_response(&good, mock_objset_body("tank/good", 5, 7));
        inner.add_response(&unreadable_file, mock_objset_body("tank/unreadable", 1, 1));
        inner.add_response(
            format!("{unreadable_dir}/objset-one"),
            mock_objset_body("badpool/data", 1, 1),
        );
        inner.add_response(
            format!("{KSTAT_ZFS}/tank/objset-invalid"),
            "header\nheader\ndataset_name string tank/invalid\nreads u64 invalid",
        );
        let ds = KstatZfsDatasetIo::new(FaultReader {
            inner,
            unreadable_file,
            unreadable_dir,
        });
        let stats = ds.zfs_dataset().await.unwrap();
        assert_eq!(stats.datasets.len(), 1);
        assert_eq!(stats.datasets[0].dataset, "tank/good");
        assert_eq!(stats.datasets[0].reads, 0);

        let registry = prometheus::Registry::new();
        let collector = crate::metrics::zfs_dataset::ZfsDatasetIo::new(Default::default(), ds)
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        let families = registry.gather();
        assert_eq!(families.len(), 4);
        let text = prometheus::TextEncoder::new()
            .encode_to_string(&families)
            .unwrap();
        assert!(text.contains("dataset=\"tank/good\""));
        assert!(!text.contains("tank/unreadable"));
        assert!(!text.contains("tank/invalid"));
        assert!(!text.contains("badpool/data"));
    }

    #[tokio::test]
    async fn test_missing_zfs_root_remains_a_collection_error() {
        assert!(
            KstatZfsDatasetIo::new(HardcodedReader::new())
                .zfs_dataset()
                .await
                .is_err()
        );
    }
}
