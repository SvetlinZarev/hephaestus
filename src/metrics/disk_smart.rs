use crate::domain::{Collector, Metric};
use crate::metrics::no_operation::NoOpCollector;
use crate::metrics::util::{Measurement, into_labels, maybe_counter, maybe_gauge};
use prometheus::Registry;
use prometheus::core::Desc;
use prometheus::proto::{LabelPair, MetricFamily};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::time::Instant;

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
pub struct DiskSmartStats {
    pub timestamp: Instant,
    pub sata: Vec<SataDevice>,
    pub nvme: Vec<NvmeDevice>,
}

#[derive(Debug, Clone)]
pub struct SataDevice {
    pub device: Device,
    pub temperature: Option<f64>,
    pub temperature_min: Option<f64>,
    pub temperature_max: Option<f64>,
    pub start_stop_count: Option<u64>,
    pub power_on_hours: Option<u64>,
    pub power_cycle_count: Option<u64>,
    pub load_cycle_count: Option<u64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub uncorrectable_errors: Option<u64>,
    pub crc_errors: Option<u64>,
    pub wear_level: Option<f64>,
}

impl SataDevice {
    pub fn new(device: Device) -> Self {
        Self {
            device,
            temperature: None,
            temperature_min: None,
            temperature_max: None,
            start_stop_count: None,
            power_on_hours: None,
            power_cycle_count: None,
            load_cycle_count: None,
            reallocated_sectors: None,
            pending_sectors: None,
            uncorrectable_errors: None,
            crc_errors: None,
            wear_level: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NvmeDevice {
    pub device: Device,
    pub temperature: Option<f64>,
    pub available_spare: Option<f64>,
    pub percent_used: Option<f64>,
    pub data_units_read: Option<u64>,
    pub data_units_written: Option<u64>,
    pub host_reads: Option<u64>,
    pub host_writes: Option<u64>,
    pub power_on_hours: Option<u64>,
    pub unsafe_shutdowns: Option<u64>,
    pub media_errors: Option<u64>,
}

impl NvmeDevice {
    pub fn new(device: Device) -> Self {
        Self {
            device,
            temperature: None,
            available_spare: None,
            percent_used: None,
            data_units_read: None,
            data_units_written: None,
            host_reads: None,
            host_writes: None,
            power_on_hours: None,
            unsafe_shutdowns: None,
            media_errors: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Device {
    pub device: String,
    pub model: String,
    pub serial_number: String,
}

pub trait DataSource {
    fn disk_smart(&self) -> impl Future<Output = anyhow::Result<DiskSmartStats>> + Send;
}

#[derive(Clone)]
struct Metrics {
    state: Measurement<DiskSmartStats>,

    sata_temp: Desc,
    sata_temp_min: Desc,
    sata_temp_max: Desc,
    sata_start_stop: Desc,
    sata_power_on: Desc,
    sata_power_cycle: Desc,
    sata_load_cycle: Desc,
    sata_reallocated: Desc,
    sata_pending: Desc,
    sata_uncorrectable: Desc,
    sata_crc_errors: Desc,
    sata_wear_level: Desc,

    nvme_temp: Desc,
    nvme_available_spare: Desc,
    nvme_percent_used: Desc,
    nvme_data_read: Desc,
    nvme_data_written: Desc,
    nvme_host_reads: Desc,
    nvme_host_writes: Desc,
    nvme_power_on: Desc,
    nvme_unsafe_shutdowns: Desc,
    nvme_media_errors: Desc,
}

impl Metrics {
    fn new(state: Measurement<DiskSmartStats>) -> anyhow::Result<Self> {
        let labels = vec!["device".into(), "model".into(), "serial_number".into()];

        Ok(Self {
            state,

            // --- SATA Descriptors ---
            sata_temp: Desc::new(
                "system_smart_sata_temperature_celsius".into(),
                "Current SATA disk temperature".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_temp_min: Desc::new(
                "system_smart_sata_temperature_min_celsius".into(),
                "Minimum temperature recorded by the SATA device".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_temp_max: Desc::new(
                "system_smart_sata_temperature_max_celsius".into(),
                "Maximum temperature recorded by the SATA device".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_start_stop: Desc::new(
                "system_smart_sata_start_stop_count_total".into(),
                "Total SATA start/stop cycles".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_power_on: Desc::new(
                "system_smart_sata_power_on_hours_total".into(),
                "Total SATA power on hours".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_power_cycle: Desc::new(
                "system_smart_sata_power_cycle_count_total".into(),
                "Total SATA power cycles".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_load_cycle: Desc::new(
                "system_smart_sata_load_cycle_count_total".into(),
                "Total SATA load/unload cycles".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_reallocated: Desc::new(
                "system_smart_sata_reallocated_sectors_total".into(),
                "Total SATA reallocated sectors count".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_pending: Desc::new(
                "system_smart_sata_pending_sectors_total".into(),
                "Total SATA pending sectors count".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_uncorrectable: Desc::new(
                "system_smart_sata_uncorrectable_errors_total".into(),
                "Total SATA uncorrectable errors count".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_crc_errors: Desc::new(
                "system_smart_sata_crc_errors_total".into(),
                "Total SATA interface CRC errors (UDMA_CRC_Error_Count)".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            sata_wear_level: Desc::new(
                "system_smart_sata_wear_level_ratio".into(),
                "SATA SSD remaining rated life ratio (1.0 is new, 0.0 is exhausted)".into(),
                labels.clone(),
                HashMap::new(),
            )?,

            // --- NVMe Descriptors ---
            nvme_temp: Desc::new(
                "system_smart_nvme_temperature_celsius".into(),
                "Current NVMe disk temperature".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_available_spare: Desc::new(
                "system_smart_nvme_available_spare_ratio".into(),
                "NVMe remaining spare capacity ratio (0-1)".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_percent_used: Desc::new(
                "system_smart_nvme_percent_used_ratio".into(),
                "NVMe life used ratio (0-1, can exceed 1)".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_data_read: Desc::new(
                "system_smart_nvme_data_units_read_total".into(),
                "Total NVMe data units read (each unit is 512000 bytes)".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_data_written: Desc::new(
                "system_smart_nvme_data_units_written_total".into(),
                "Total NVMe data units written (each unit is 512000 bytes)".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_host_reads: Desc::new(
                "system_smart_nvme_host_reads_total".into(),
                "Total NVMe host read commands".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_host_writes: Desc::new(
                "system_smart_nvme_host_writes_total".into(),
                "Total NVMe host write commands".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_power_on: Desc::new(
                "system_smart_nvme_power_on_hours_total".into(),
                "Total NVMe power on hours".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_unsafe_shutdowns: Desc::new(
                "system_smart_nvme_unsafe_shutdowns_total".into(),
                "Total NVMe unsafe shutdowns".into(),
                labels.clone(),
                HashMap::new(),
            )?,
            nvme_media_errors: Desc::new(
                "system_smart_nvme_media_errors_total".into(),
                "Total NVMe media and data integrity errors".into(),
                labels.clone(),
                HashMap::new(),
            )?,
        })
    }

    fn make_labels(&self, device: &Device) -> Vec<LabelPair> {
        into_labels(&[
            ("device", &device.device),
            ("model", &device.model),
            ("serial_number", &device.serial_number),
        ])
    }
}

impl prometheus::core::Collector for Metrics {
    fn desc(&self) -> Vec<&Desc> {
        vec![
            &self.sata_temp,
            &self.sata_temp_min,
            &self.sata_temp_max,
            &self.sata_start_stop,
            &self.sata_power_on,
            &self.sata_power_cycle,
            &self.sata_load_cycle,
            &self.sata_reallocated,
            &self.sata_pending,
            &self.sata_uncorrectable,
            &self.sata_crc_errors,
            &self.sata_wear_level,
            &self.nvme_temp,
            &self.nvme_available_spare,
            &self.nvme_percent_used,
            &self.nvme_data_read,
            &self.nvme_data_written,
            &self.nvme_host_reads,
            &self.nvme_host_writes,
            &self.nvme_power_on,
            &self.nvme_unsafe_shutdowns,
            &self.nvme_media_errors,
        ]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        self.state
            .read(|stats| {
                let mut families = Vec::new();

                for n in &stats.nvme {
                    let l = self.make_labels(&n.device);
                    let f = &mut families;

                    maybe_gauge(f, &self.nvme_temp, &l, n.temperature);
                    maybe_gauge(f, &self.nvme_available_spare, &l, n.available_spare);
                    maybe_gauge(f, &self.nvme_percent_used, &l, n.percent_used);
                    maybe_counter(f, &self.nvme_data_read, &l, n.data_units_read);
                    maybe_counter(f, &self.nvme_data_written, &l, n.data_units_written);
                    maybe_counter(f, &self.nvme_host_reads, &l, n.host_reads);
                    maybe_counter(f, &self.nvme_host_writes, &l, n.host_writes);
                    maybe_counter(f, &self.nvme_power_on, &l, n.power_on_hours);
                    maybe_counter(f, &self.nvme_unsafe_shutdowns, &l, n.unsafe_shutdowns);
                    maybe_counter(f, &self.nvme_media_errors, &l, n.media_errors);
                }

                for s in &stats.sata {
                    let l = self.make_labels(&s.device);
                    let f = &mut families;

                    maybe_gauge(f, &self.sata_temp, &l, s.temperature);
                    maybe_gauge(f, &self.sata_temp_min, &l, s.temperature_min);
                    maybe_gauge(f, &self.sata_temp_max, &l, s.temperature_max);
                    maybe_gauge(f, &self.sata_pending, &l, s.pending_sectors);
                    maybe_gauge(f, &self.sata_reallocated, &l, s.reallocated_sectors);
                    maybe_gauge(f, &self.sata_wear_level, &l, s.wear_level);
                    maybe_counter(f, &self.sata_start_stop, &l, s.start_stop_count);
                    maybe_counter(f, &self.sata_power_on, &l, s.power_on_hours);
                    maybe_counter(f, &self.sata_power_cycle, &l, s.power_cycle_count);
                    maybe_counter(f, &self.sata_load_cycle, &l, s.load_cycle_count);
                    maybe_counter(f, &self.sata_uncorrectable, &l, s.uncorrectable_errors);
                    maybe_counter(f, &self.sata_crc_errors, &l, s.crc_errors);
                }

                families
            })
            .unwrap_or_default()
    }
}

pub struct Smart<T> {
    config: Config,
    data_source: T,
}

impl<T> Smart<T>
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

impl<T> Metric for Smart<T>
where
    T: DataSource + Send + Sync + 'static,
{
    fn register(self, registry: &Registry) -> anyhow::Result<Box<dyn Collector>> {
        if !self.config.enabled {
            return Ok(Box::new(NoOpCollector::new()));
        }

        let collector = DiskSmartCollector::new(self.data_source);
        registry.register(Box::new(collector.metrics()?))?;

        Ok(Box::new(collector))
    }
}

struct DiskSmartCollector<T> {
    measurement: Measurement<DiskSmartStats>,
    data_source: T,
}

impl<T> DiskSmartCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    fn new(data_source: T) -> Self {
        Self {
            data_source,
            measurement: Measurement::new(),
        }
    }

    fn metrics(&self) -> anyhow::Result<Metrics> {
        Metrics::new(self.measurement.clone())
    }
}

#[async_trait::async_trait]
impl<T> Collector for DiskSmartCollector<T>
where
    T: DataSource + Send + Sync + 'static,
{
    #[tracing::instrument(level = "debug", skip_all)]
    async fn collect(&self) -> anyhow::Result<()> {
        let stats = self
            .data_source
            .disk_smart()
            .await
            .inspect_err(|e| tracing::error!(error=?e, "Failed to collect disk SMART statistics"))
            .ok();

        self.measurement
            .update_if(stats, |old, new| old.timestamp < new.timestamp);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Source;
    fn device(path: &str) -> Device {
        Device {
            device: path.into(),
            model: "test".into(),
            serial_number: "123".into(),
        }
    }
    impl DataSource for Source {
        async fn disk_smart(&self) -> anyhow::Result<DiskSmartStats> {
            let mut sata = SataDevice::new(device("/dev/sda"));
            sata.wear_level = Some(0.8);
            let unknown = SataDevice::new(device("/dev/sdb"));
            let mut nvme = NvmeDevice::new(device("/dev/nvme0"));
            nvme.data_units_read = Some(2);
            nvme.data_units_written = Some(3);
            Ok(DiskSmartStats {
                timestamp: Instant::now(),
                sata: vec![sata, unknown],
                nvme: vec![nvme],
            })
        }
    }

    #[tokio::test]
    async fn test_smart_remaining_life_and_nvme_data_unit_semantics() {
        let registry = Registry::new();
        let collector = Smart::new(Config::default(), Source)
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        let families = registry.gather();
        let wear = families
            .iter()
            .find(|f| f.name() == "system_smart_sata_wear_level_ratio")
            .unwrap();
        assert_eq!(wear.get_metric().len(), 1);
        assert_eq!(wear.get_metric()[0].get_gauge().value(), 0.8);
        assert!(wear.help().contains("remaining rated life ratio"));
        for (name, value) in [
            ("system_smart_nvme_data_units_read_total", 2.0),
            ("system_smart_nvme_data_units_written_total", 3.0),
        ] {
            let family = families.iter().find(|f| f.name() == name).unwrap();
            assert!(family.help().contains("512000 bytes"));
            assert_eq!(family.get_metric()[0].get_counter().value(), value);
        }
    }
}
