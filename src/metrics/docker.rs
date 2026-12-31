use crate::domain::{Collector, Metric};
use crate::metrics::no_operation::NoOpCollector;
use crate::metrics::util::{Measurement, into_labels, maybe_counter, maybe_gauge};
use prometheus::Registry;
use prometheus::core::Desc;
use prometheus::proto::{LabelPair, MetricFamily};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct ContainerStats {
    pub name: String,
    // CPU usage in units of one logical CPU (1.0 means one fully busy CPU).
    pub cpu_usage: Option<f64>,
    pub mem_usage_bytes: Option<u64>,
    pub net_rx_bytes: Option<u64>,
    pub net_tx_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DockerStats {
    pub timestamp: Instant,
    pub containers: Vec<ContainerStats>,
}

pub trait DataSource {
    fn docker_stats(&self) -> impl Future<Output = anyhow::Result<DockerStats>> + Send;
}

#[derive(Clone)]
struct Metrics {
    state: Measurement<DockerStats>,
    cpu_usage: Desc,
    mem_usage: Desc,
    net_rx: Desc,
    net_tx: Desc,
}

impl Metrics {
    fn new(state: Measurement<DockerStats>) -> anyhow::Result<Self> {
        let labels = vec!["container".to_owned()];

        Ok(Self {
            state,
            cpu_usage: Desc::new(
                "docker_cpu_usage_ratio".into(),
                "CPU usage ratio (1.0 is one fully busy logical CPU; can exceed 1.0)".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            mem_usage: Desc::new(
                "docker_memory_usage_bytes".into(),
                "Memory usage in bytes".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            net_rx: Desc::new(
                "docker_network_receive_bytes_total".into(),
                "Total bytes received".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            net_tx: Desc::new(
                "docker_network_transmit_bytes_total".into(),
                "Total bytes transmitted".into(),
                labels,
                HashMap::new(),
            )?,
        })
    }

    fn make_labels(&self, container: &ContainerStats) -> Vec<LabelPair> {
        into_labels(&[("container", &container.name)])
    }
}

impl prometheus::core::Collector for Metrics {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.cpu_usage, &self.mem_usage, &self.net_rx, &self.net_tx]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        self.state
            .read(|stats| {
                let mut mf = Vec::with_capacity(stats.containers.len() * 4);
                for container in &stats.containers {
                    let l = self.make_labels(container);
                    maybe_gauge(&mut mf, &self.cpu_usage, &l, container.cpu_usage);
                    maybe_gauge(&mut mf, &self.mem_usage, &l, container.mem_usage_bytes);
                    maybe_counter(&mut mf, &self.net_rx, &l, container.net_rx_bytes);
                    maybe_counter(&mut mf, &self.net_tx, &l, container.net_tx_bytes);
                }
                mf
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true }
    }
}

pub struct Docker<T> {
    config: Config,
    data_source: T,
}

impl<T> Docker<T>
where
    T: DataSource + Send + Sync + 'static,
{
    pub fn new(config: Config, data_source: T) -> Self {
        Self {
            config,
            data_source,
        }
    }
}

impl<T> Metric for Docker<T>
where
    T: DataSource + Send + Sync + 'static,
{
    fn register(self, registry: &Registry) -> anyhow::Result<Box<dyn Collector>> {
        if !self.config.enabled {
            return Ok(Box::new(NoOpCollector::new()));
        }

        let collector = DockerCollector::new(self.data_source);
        registry.register(Box::new(collector.metrics()?))?;

        Ok(Box::new(collector))
    }
}

struct DockerCollector<T> {
    measurement: Measurement<DockerStats>,
    data_source: T,
}

impl<T> DockerCollector<T>
where
    T: DataSource,
{
    fn new(data_source: T) -> Self {
        Self {
            measurement: Measurement::new(),
            data_source,
        }
    }

    fn metrics(&self) -> anyhow::Result<Metrics> {
        Metrics::new(self.measurement.clone())
    }
}

#[async_trait::async_trait]
impl<T> Collector for DockerCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn collect(&self) -> anyhow::Result<()> {
        let stats = self
            .data_source
            .docker_stats()
            .await
            .inspect_err(|e| tracing::error!(error=?e, "Failed to collect docker statistics"))
            .ok();

        self.measurement
            .update_if(stats, |old, new| old.timestamp < new.timestamp);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::TextEncoder;

    struct Source;

    impl DataSource for Source {
        async fn docker_stats(&self) -> anyhow::Result<DockerStats> {
            Ok(DockerStats {
                timestamp: Instant::now(),
                containers: [
                    ("idle", Some(0.0)),
                    ("busy", Some(0.8)),
                    ("multicore", Some(2.0)),
                    ("unavailable", None),
                ]
                .into_iter()
                .map(|(name, cpu_usage)| ContainerStats {
                    name: name.into(),
                    cpu_usage,
                    mem_usage_bytes: None,
                    net_rx_bytes: None,
                    net_tx_bytes: None,
                })
                .collect(),
            })
        }
    }

    #[tokio::test]
    async fn test_cpu_usage_exposes_ratio_including_idle_and_multicore() {
        let registry = Registry::new();
        let collector = Docker::new(Config::default(), Source)
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();

        let families = registry.gather();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].name(), "docker_cpu_usage_ratio");
        assert_eq!(families[0].get_metric().len(), 3);
        let text = TextEncoder::new().encode_to_string(&families).unwrap();
        assert!(text.contains("docker_cpu_usage_ratio{container=\"idle\"} 0\n"));
        assert!(text.contains("docker_cpu_usage_ratio{container=\"busy\"} 0.8\n"));
        assert!(text.contains("docker_cpu_usage_ratio{container=\"multicore\"} 2\n"));
        assert!(!text.contains("docker_cpu_usage_percent"));
        assert!(!text.contains("container=\"unavailable\""));
    }
}
