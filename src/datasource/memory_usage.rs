use crate::datasource::Reader;
use crate::metrics::memory_usage::{DataSource, MemoryStats, SwapStats};
use std::collections::HashMap;

const PATH_MEM_INFO: &str = "/proc/meminfo";

pub struct MemoryUsage<R> {
    reader: R,
}

impl<R> MemoryUsage<R>
where
    R: Reader,
{
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    fn parse_line<'l>(&self, line: &'l str) -> Option<(&'l str, u64)> {
        let Some((key, rest)) = line.split_once(':') else {
            tracing::info!("Skipping invalid mem-info line: {}", line);
            return None;
        };

        let (value, unit) = match rest.trim_start().rsplit_once(' ') {
            None => (rest, ""),
            Some((value, unit)) => (value, unit),
        };

        let value = value.trim().parse::<u64>().ok()?;
        let unit = unit.trim();

        let value = match unit {
            "" => value,
            "kB" => value.checked_mul(1024)?,
            "mB" => value.checked_mul(1024 * 1024)?,
            _ => {
                tracing::info!(
                    "unit" = unit,
                    "Invalid unit found in mem-info line: {}",
                    line
                );
                return None;
            }
        };

        Some((key, value))
    }
}

impl<R> DataSource for MemoryUsage<R>
where
    R: Reader,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn swap(&self) -> anyhow::Result<SwapStats> {
        let mem_info = self.reader.read_to_string(PATH_MEM_INFO).await?;
        let values = mem_info
            .lines()
            .filter_map(|line| self.parse_line(line))
            .collect::<HashMap<_, _>>();
        let total = required(&values, "SwapTotal")?;
        let free = required(&values, "SwapFree")?;
        let used = total.saturating_sub(free);
        Ok(SwapStats { total, used, free })
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn memory(&self) -> anyhow::Result<MemoryStats> {
        let mem_info = self.reader.read_to_string(PATH_MEM_INFO).await?;
        let values = mem_info
            .lines()
            .filter_map(|line| self.parse_line(line))
            .collect::<HashMap<_, _>>();
        let total = required(&values, "MemTotal")?;
        let free = required(&values, "MemFree")?;
        let available = required(&values, "MemAvailable")?;
        let buffers = required(&values, "Buffers")?;
        let cached = required(&values, "Cached")?;
        let sreclaimable = required(&values, "SReclaimable")?;
        let cache_total = cached
            .checked_add(sreclaimable)
            .ok_or_else(|| anyhow::anyhow!("Memory cache size overflow"))?;
        let used = total
            .saturating_sub(free)
            .saturating_sub(buffers)
            .saturating_sub(cache_total);

        Ok(MemoryStats {
            total,
            used,
            free,
            available,
            buffers,
            cache: cache_total,
        })
    }
}

fn required(values: &HashMap<&str, u64>, key: &str) -> anyhow::Result<u64> {
    values
        .get(key)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("Missing or invalid memory field: {key}"))
}

#[cfg(test)]
mod tests {
    use crate::datasource::memory_usage::{MemoryUsage, PATH_MEM_INFO};
    use crate::datasource::tests::HardcodedReader;
    use crate::metrics::memory_usage::DataSource;

    const MEM_INFO: &'static str = r#"MemTotal:       61489320 kB
MemFree:        44422752 kB
MemAvailable:   54097832 kB
Buffers:            1112 kB
Cached:          9113108 kB
SwapCached:            0 kB
Active:          8537148 kB
Inactive:        7160620 kB
Active(anon):    5594376 kB
Inactive(anon):        0 kB
Active(file):    2942772 kB
Inactive(file):  7160620 kB
Unevictable:        5764 kB
Mlocked:            5764 kB
SwapTotal:       8388604 kB
SwapFree:        2097152 kB
Zswap:                 0 kB
Zswapped:              0 kB
Dirty:              2004 kB
Writeback:             0 kB
AnonPages:       6438384 kB
Mapped:          1520572 kB
Shmem:             58640 kB
KReclaimable:     266068 kB
Slab:             539688 kB
SReclaimable:     266068 kB
SUnreclaim:       273620 kB
KernelStack:       26048 kB
PageTables:        57932 kB
SecPageTables:      4252 kB
NFS_Unstable:          0 kB
Bounce:                0 kB
WritebackTmp:          0 kB
CommitLimit:    30744660 kB
Committed_AS:   14825576 kB
VmallocTotal:   34359738367 kB
VmallocUsed:      185488 kB
VmallocChunk:          0 kB
Percpu:            19328 kB
HardwareCorrupted:     0 kB
AnonHugePages:   3209216 kB
ShmemHugePages:        0 kB
ShmemPmdMapped:        0 kB
FileHugePages:    102400 kB
FilePmdMapped:         0 kB
Unaccepted:            0 kB
Balloon:               0 kB
HugePages_Total:       0
HugePages_Free:        0
HugePages_Rsvd:        0
HugePages_Surp:        0
Hugepagesize:       2048 kB
Hugetlb:               0 kB
DirectMap4k:      537384 kB
DirectMap2M:    13916160 kB
DirectMap1G:    49283072 kB
"#;

    #[tokio::test]
    async fn test_parse_ram_meminfo() {
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_MEM_INFO, MEM_INFO);

        let ds = MemoryUsage::new(reader);
        let ram = ds
            .memory()
            .await
            .expect("Failed to read RAM usage statistics");
        assert_eq!(ram.total, 62_965_063_680);
        assert_eq!(ram.free, 45_488_898_048);
        assert_eq!(ram.available, 55_396_179_968);
        assert_eq!(ram.cache, 9_604_276_224);
        assert_eq!(ram.buffers, 1_138_688);
        assert_eq!(ram.used, 7_870_750_720);
    }

    #[tokio::test]
    async fn test_parse_swap_meminfo() {
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_MEM_INFO, MEM_INFO);

        let ds = MemoryUsage::new(reader);
        let swap = ds
            .swap()
            .await
            .expect("Failed to read SWAP usage statistics");
        assert_eq!(swap.total, 8_589_930_496);
        assert_eq!(swap.free, 2_147_483_648);
        assert_eq!(swap.used, 6_442_446_848);
    }

    #[tokio::test]
    async fn test_missing_invalid_and_overflowing_memory_fields_fail() {
        for key in [
            "MemTotal",
            "MemFree",
            "MemAvailable",
            "Buffers",
            "Cached",
            "SReclaimable",
        ] {
            let base = MEM_INFO
                .lines()
                .filter(|line| !line.starts_with(&format!("{key}:")))
                .collect::<Vec<_>>()
                .join("\n");
            for bad in [
                String::new(),
                format!("{key}: invalid kB"),
                format!("{key}: 18446744073709551615 kB"),
            ] {
                let mut reader = HardcodedReader::new();
                reader.add_response(PATH_MEM_INFO, format!("{base}\n{bad}\n"));
                assert!(MemoryUsage::new(reader).memory().await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn test_missing_invalid_swap_fails_but_valid_zero_swap_succeeds() {
        for text in [
            "SwapFree: 0 kB",
            "SwapTotal: invalid kB\nSwapFree: 0 kB",
            "SwapTotal: 0 kB",
            "",
        ] {
            let mut reader = HardcodedReader::new();
            reader.add_response(PATH_MEM_INFO, text);
            assert!(MemoryUsage::new(reader).swap().await.is_err());
        }
        let mut reader = HardcodedReader::new();
        reader.add_response(PATH_MEM_INFO, "SwapTotal: 0 kB\nSwapFree: 0 kB");
        assert_eq!(
            MemoryUsage::new(reader).swap().await.unwrap(),
            crate::metrics::memory_usage::SwapStats::default()
        );
    }
}
