use crate::datasource::Reader;
use crate::metrics::cpu_frequency::{CoreFrequencyStats, CpuFrequencyStats, DataSource};

const CPU_DIR: &str = "/sys/devices/system/cpu";

pub struct CpuFrequency<R> {
    reader: R,
}

impl<R> CpuFrequency<R>
where
    R: Reader,
{
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R> DataSource for CpuFrequency<R>
where
    R: Reader,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn cpu_frequency(&self) -> anyhow::Result<CpuFrequencyStats> {
        let mut core_freq = Vec::new();

        for entry in self.reader.read_dir(CPU_DIR).await? {
            let Some(id) = entry.name.strip_prefix("cpu") else {
                continue;
            };

            if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }

            let Ok(core) = id.parse::<usize>() else {
                continue;
            };

            let path = entry.path.join("cpufreq/scaling_cur_freq");
            match self.reader.read_to_string(&path).await {
                Ok(content) => {
                    let frequency_hertz = content
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .and_then(|khz| khz.checked_mul(1000))
                        .filter(|hz| *hz <= i64::MAX as u64);

                    let Some(frequency_hertz) = frequency_hertz else {
                        tracing::debug!(core, raw=%content.trim(), "Skipping CPU frequency: invalid reading");
                        continue;
                    };

                    core_freq.push(CoreFrequencyStats {
                        core,
                        frequency_hertz,
                    });
                }

                Err(e) => {
                    tracing::debug!(core, error=%e, "Skipping CPU frequency: cannot read sensor");
                }
            }
        }

        if core_freq.is_empty() {
            return Err(anyhow::anyhow!("No CPU frequency sensors found"));
        }

        core_freq.sort_by_key(|core| core.core);
        Ok(CpuFrequencyStats { cores: core_freq })
    }
}

#[cfg(test)]
mod tests {
    use crate::datasource::cpu_frequency::CpuFrequency;
    use crate::datasource::tests::HardcodedReader;
    use crate::metrics::cpu_frequency::DataSource;

    #[tokio::test]
    async fn test_cpu_frequency() {
        let mut reader = HardcodedReader::new();
        reader.add_response(cpu_freq_path(0), format!("{}", 1100980));
        reader.add_response(cpu_freq_path(1), format!("{}", 883485));
        reader.add_response(cpu_freq_path(2), format!("{}", 4203950));
        reader.add_response(cpu_freq_path(3), format!("{}", 5100362));

        let ds = CpuFrequency::new(reader);
        let stats = ds.cpu_frequency().await.unwrap();

        assert_eq!(4, stats.cores.len());
        assert_eq!(1000 * 1100980, stats.cores[0].frequency_hertz);
        assert_eq!(1000 * 883485, stats.cores[1].frequency_hertz);
        assert_eq!(1000 * 4203950, stats.cores[2].frequency_hertz);
        assert_eq!(1000 * 5100362, stats.cores[3].frequency_hertz);
        assert_eq!(
            vec![0, 1, 2, 3],
            stats.cores.iter().map(|c| c.core).collect::<Vec<_>>()
        );
    }

    fn cpu_freq_path(cpu: usize) -> String {
        format!(
            "/sys/devices/system/cpu/cpu{}/cpufreq/scaling_cur_freq",
            cpu
        )
    }

    #[tokio::test]
    async fn test_cpu_frequency_sparse_ids_and_more_than_256_cpus() {
        let mut reader = HardcodedReader::new();
        // CPU 0 has no frequency sensor and CPU 1 is offline. Neither should
        // prevent discovery of later IDs, including IDs above the old cap.
        reader.add_response("/sys/devices/system/cpu/cpu0/online", "1");
        reader.add_response("/sys/devices/system/cpu/cpu1/online", "0");
        for core in [2, 10, 300, 1024] {
            reader.add_response(cpu_freq_path(core), "2000000");
        }
        reader.add_response("/sys/devices/system/cpu/cpufreq/scaling_cur_freq", "999");
        reader.add_response(
            "/sys/devices/system/cpu/cpu2junk/cpufreq/scaling_cur_freq",
            "999",
        );
        let stats = CpuFrequency::new(reader).cpu_frequency().await.unwrap();
        assert_eq!(
            vec![2, 10, 300, 1024],
            stats.cores.iter().map(|c| c.core).collect::<Vec<_>>()
        );
        assert!(
            stats
                .cores
                .iter()
                .all(|c| c.frequency_hertz == 2_000_000_000)
        );
    }

    #[tokio::test]
    async fn test_cpu_frequency_skips_invalid_and_overflowing_readings() {
        let mut reader = HardcodedReader::new();
        for (core, value) in [
            (0, "invalid"),
            (2, "18446744073709551615"),
            (3, "9223372036854776"),
            (7, "1000000"),
        ] {
            reader.add_response(cpu_freq_path(core), value);
        }
        let stats = CpuFrequency::new(reader).cpu_frequency().await.unwrap();
        assert_eq!(stats.cores.len(), 1);
        assert_eq!(stats.cores[0].core, 7);
        assert_eq!(stats.cores[0].frequency_hertz, 1_000_000_000);
    }

    #[tokio::test]
    async fn test_cpu_frequency_missing_directory_or_no_sensors() {
        assert!(
            CpuFrequency::new(HardcodedReader::new())
                .cpu_frequency()
                .await
                .is_err()
        );
        let mut reader = HardcodedReader::new();
        reader.add_response("/sys/devices/system/cpu/cpu2/online", "0");
        assert!(CpuFrequency::new(reader).cpu_frequency().await.is_err());
    }
}
