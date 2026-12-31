use crate::domain::{Collector, Metric};
use crate::metrics::no_operation::NoOpCollector;
use prometheus::{IntGaugeVec, Opts, Registry};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone)]
pub struct CpuFrequencyStats {
    pub cores: Vec<CoreFrequencyStats>,
}

#[derive(Debug, Clone)]
pub struct CoreFrequencyStats {
    pub core: usize,
    pub frequency_hertz: u64,
}

pub trait DataSource {
    fn cpu_frequency(&self) -> impl Future<Output = anyhow::Result<CpuFrequencyStats>> + Send;
}

#[derive(Clone)]
struct Metrics {
    core_freq: IntGaugeVec,
}

impl Metrics {
    fn register(registry: &Registry) -> anyhow::Result<Self> {
        let core_freq_opts = Opts::new(
            "system_cpu_core_frequency_hertz",
            "Current frequency of the CPU core in Hertz",
        );

        let core_freq = IntGaugeVec::new(core_freq_opts, &["core"])?;
        registry.register(Box::new(core_freq.clone()))?;

        Ok(Self { core_freq })
    }
}

pub struct CpuFrequency<T> {
    config: Config,
    data_source: T,
}

impl<T> CpuFrequency<T>
where
    T: DataSource,
{
    pub fn new(config: Config, data_source: T) -> Self {
        Self {
            config,
            data_source,
        }
    }
}

impl<T> Metric for CpuFrequency<T>
where
    T: DataSource + Send + Sync + 'static,
{
    fn register(self, registry: &Registry) -> anyhow::Result<Box<dyn Collector>> {
        if !self.config.enabled {
            return Ok(Box::new(NoOpCollector::new()));
        }

        let metrics = Metrics::register(registry)?;
        Ok(Box::new(CpuFrequencyCollector::new(
            metrics,
            self.data_source,
        )))
    }
}

struct CpuFrequencyCollector<T> {
    metrics: Metrics,
    data_source: T,
}

impl<T> CpuFrequencyCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    pub fn new(metrics: Metrics, data_source: T) -> Self {
        Self {
            metrics,
            data_source,
        }
    }
}

#[async_trait::async_trait]
impl<T> Collector for CpuFrequencyCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn collect(&self) -> anyhow::Result<()> {
        let stats = self.data_source.cpu_frequency().await;
        // Remove series for CPUs that went offline or lost their sensor.
        self.metrics.core_freq.reset();
        let stats = stats?;
        for core in stats.cores {
            self.metrics
                .core_freq
                .with_label_values(&[core.core.to_string()])
                .set(core.frequency_hertz as i64);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::TextEncoder;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source(AtomicUsize);
    impl DataSource for Source {
        async fn cpu_frequency(&self) -> anyhow::Result<CpuFrequencyStats> {
            let ids = match self.0.fetch_add(1, Ordering::SeqCst) {
                0 => vec![2, 300],
                1 => vec![300],
                2 => anyhow::bail!("No CPU frequency sensors found"),
                _ => vec![2, 300],
            };
            Ok(CpuFrequencyStats {
                cores: ids
                    .into_iter()
                    .map(|core| CoreFrequencyStats {
                        core,
                        frequency_hertz: 2_000_000_000,
                    })
                    .collect(),
            })
        }
    }

    #[tokio::test]
    async fn test_cpu_frequency_preserves_ids_and_removes_missing_series() {
        let registry = Registry::new();
        let collector = CpuFrequency::new(Config::default(), Source(AtomicUsize::new(0)))
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(text.contains("system_cpu_core_frequency_hertz{core=\"2\"} 2000000000\n"));
        assert!(text.contains("system_cpu_core_frequency_hertz{core=\"300\"} 2000000000\n"));
        assert!(!text.contains("core=\"0\""));
        collector.collect().await.unwrap();
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(!text.contains("core=\"2\""));
        assert!(text.contains("core=\"300\""));
        assert!(collector.collect().await.is_err());
        assert!(registry.gather().is_empty());
        collector.collect().await.unwrap();
        assert_eq!(registry.gather()[0].get_metric().len(), 2);
    }
}
