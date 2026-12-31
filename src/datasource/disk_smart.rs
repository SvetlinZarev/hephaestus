use crate::metrics::disk_smart::{DataSource, Device, DiskSmartStats, NvmeDevice, SataDevice};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::Value;
use std::process::Output;
use tokio::process::Command;
use tokio::time::Instant;

enum DeviceReport {
    Sata(SataDevice),
    Nvme(NvmeDevice),
}

pub struct SmartCtl {
    //
}

impl SmartCtl {
    pub fn new() -> Self {
        Self {}
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn scan_devices(&self) -> anyhow::Result<Vec<String>> {
        let output = Command::new("smartctl")
            .args(["--scan", "--json"])
            .output()
            .await?;

        let json = smartctl_json(&output)?;
        check_smartctl_status(&output)?;
        let mut paths = Vec::new();

        if let Some(devices) = json["devices"].as_array() {
            for dev in devices {
                if let Some(name) = dev["name"].as_str() {
                    paths.push(name.to_string());
                }
            }
        }

        Ok(paths)
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn query_device(&self, path: &str) -> anyhow::Result<Option<DeviceReport>> {
        let output = Command::new("smartctl")
            .args(["-a", "--json", "--nocheck", "standby", path])
            .output()
            .await?;

        self.parse_device_output(path, &output)
    }

    fn parse_device_output(
        &self,
        path: &str,
        output: &Output,
    ) -> anyhow::Result<Option<DeviceReport>> {
        let json = smartctl_json(output)?;
        // Status 2 alone also means open/identify failure. Only consider it
        // standby when smartctl explicitly reports a low-power mode in JSON.
        if output.status.code() == Some(2)
            && matches!(
                json["power_mode"]["name"].as_str(),
                Some("STANDBY" | "STANDBY_Y" | "SLEEP")
            )
        {
            return Ok(None);
        }
        check_smartctl_status(output)?;
        let info = Device {
            device: path.to_string(),
            model: json["model_name"].as_str().unwrap_or("Unknown").to_string(),
            serial_number: json["serial_number"]
                .as_str()
                .unwrap_or("Unknown")
                .to_string(),
        };

        let dev_type = json["device"]["type"].as_str().unwrap_or("");

        let report = if dev_type == "nvme" {
            DeviceReport::Nvme(self.parse_nvme(info, &json))
        } else {
            DeviceReport::Sata(self.parse_sata(info, &json))
        };

        Ok(Some(report))
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn parse_nvme(&self, info: Device, json: &Value) -> NvmeDevice {
        let health = &json["nvme_smart_health_information_log"];

        NvmeDevice {
            device: info,
            temperature: health["temperature"].as_f64(),
            available_spare: health["available_spare"].as_f64().map(|x| x / 100.0),
            percent_used: health["percentage_used"].as_f64().map(|x| x / 100.0),
            data_units_read: health["data_units_read"].as_u64(),
            data_units_written: health["data_units_written"].as_u64(),
            host_reads: health["host_reads"].as_u64(),
            host_writes: health["host_writes"].as_u64(),
            power_on_hours: health["power_on_hours"].as_u64(),
            unsafe_shutdowns: health["unsafe_shutdowns"].as_u64(),
            media_errors: health["media_errors"].as_u64(),
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn parse_sata(&self, info: Device, json: &Value) -> SataDevice {
        let mut device = SataDevice::new(info);

        if let Some(table) = json["ata_smart_attributes"]["table"].as_array() {
            for attr in table {
                if let Some(id) = attr["id"].as_u64() {
                    let raw_val = attr["raw"]["value"].as_u64();
                    match id {
                        // Temperature Attributes (194: Temperature_Celsius, 190: Airflow_Temperature)
                        194 | 190 => {
                            let Some(raw_val) = raw_val else { continue };
                            // Bits 0-7: Current Temperature
                            device.temperature = Some((raw_val & 0xFF) as f64);

                            // Seagate/WD often pack Min/Max in higher bytes
                            // Byte 2 (bits 16-23) is Min, Byte 4 (bits 32-39) is Max
                            if raw_val > 0xFFFF {
                                device.temperature_min = Some(((raw_val >> 16) & 0xFF) as f64);
                                device.temperature_max = Some(((raw_val >> 32) & 0xFF) as f64);
                            }
                        }

                        4 => device.start_stop_count = raw_val,
                        5 => device.reallocated_sectors = raw_val,
                        9 => device.power_on_hours = raw_val,
                        12 => device.power_cycle_count = raw_val,
                        193 => device.load_cycle_count = raw_val,
                        197 => device.pending_sectors = raw_val,
                        198 => device.uncorrectable_errors = raw_val,
                        199 => device.crc_errors = raw_val,

                        231 | 233 | 202 => {
                            if let Some(remaining) = sata_life_remaining(attr) {
                                // Prefer the most conservative remaining-life
                                // estimate, independent of attribute order.
                                device.wear_level = Some(
                                    device
                                        .wear_level
                                        .map_or(remaining, |old| old.min(remaining)),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        device
    }
}

fn smartctl_json(output: &Output) -> anyhow::Result<Value> {
    anyhow::ensure!(
        output.status.code().is_some(),
        "smartctl terminated without an exit code"
    );
    let json: Value = serde_json::from_slice(&output.stdout)?;
    anyhow::ensure!(json.is_object(), "Invalid smartctl JSON response");
    Ok(json)
}

fn check_smartctl_status(output: &Output) -> anyhow::Result<()> {
    let status = output
        .status
        .code()
        .ok_or_else(|| anyhow::anyhow!("smartctl terminated without an exit code"))?;
    // Bits 0/1 indicate argument or open/identify errors. Bit 2 can indicate
    // a failed optional command or checksum; bits 3-7 describe disk health or
    // recorded errors. Their valid, possibly partial data must remain usable.
    anyhow::ensure!(
        status & 0b11 == 0,
        "smartctl failed with status {status}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    if status != 0 {
        tracing::debug!(
            status,
            "smartctl reported health or partial-command errors; using available data"
        );
    }
    Ok(())
}

// These IDs are vendor-specific: the raw value can represent erase cycles or
// other counters rather than a percentage. Require a known attribute name and
// use its normalized remaining-life value, except for explicit lifetime used.
fn sata_life_remaining(attr: &Value) -> Option<f64> {
    let percent = match (attr["id"].as_u64()?, attr["name"].as_str()?) {
        (231, "SSD_Life_Left")
        | (233, "Media_Wearout_Indicator")
        | (
            202,
            "Percent_Lifetime_Remain" | "Percent_Lifetime_Remaining" | "Remaining_Lifetime_Perc",
        ) => attr["value"].as_u64()?,
        (202, "Percent_Lifetime_Used" | "Percentage_Lifetime_Used") => {
            100u64.checked_sub(attr["raw"]["value"].as_u64()?)?
        }
        _ => return None,
    };
    (percent <= 100).then_some(percent as f64 / 100.0)
}

impl DataSource for SmartCtl {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn disk_smart(&self) -> anyhow::Result<DiskSmartStats> {
        let device_paths = self.scan_devices().await?;

        let mut tasks = FuturesUnordered::new();
        for path in device_paths {
            tasks.push(async move { self.query_device(&path).await.map_err(|e| (path, e)) });
        }

        let mut sata = Vec::new();
        let mut nvme = Vec::new();

        while let Some(result) = tasks.next().await {
            match result {
                Ok(Some(DeviceReport::Sata(s))) => sata.push(s),
                Ok(Some(DeviceReport::Nvme(n))) => nvme.push(n),
                Ok(None) => {
                    tracing::debug!("Skipping device, because it's in low-power state");
                }
                Err((path, e)) => {
                    tracing::warn!(device = %path, error = %e, "Failed to query device SMART data");
                }
            }
        }

        Ok(DiskSmartStats {
            timestamp: Instant::now(),
            sata,
            nvme,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::disk_smart::Device;
    use serde_json::json;

    fn test_device() -> Device {
        Device {
            device: "/dev/test".to_string(),
            model: "TestModel".to_string(),
            serial_number: "SN123".to_string(),
        }
    }

    fn output(status: i32, json: Value) -> Output {
        use std::os::unix::process::ExitStatusExt;
        Output {
            status: std::process::ExitStatus::from_raw(status << 8),
            stdout: serde_json::to_vec(&json).unwrap(),
            stderr: b"fixture error".to_vec(),
        }
    }

    #[test]
    fn test_smartctl_health_and_partial_command_bits_preserve_data() {
        let smart = SmartCtl::new();
        for status in [0, 4, 8, 16, 32, 64, 128, 248, 252] {
            let response = output(
                status,
                json!({"device": {"type": "nvme"}, "nvme_smart_health_information_log": {"temperature": 42, "media_errors": 1}}),
            );
            let Some(DeviceReport::Nvme(device)) =
                smart.parse_device_output("/dev/test", &response).unwrap()
            else {
                panic!("NVMe report discarded")
            };
            assert_eq!(device.temperature, Some(42.0));
            assert_eq!(device.media_errors, Some(1));
        }
    }

    #[test]
    fn test_smartctl_standby_is_distinct_from_access_failure() {
        let smart = SmartCtl::new();
        for mode in ["STANDBY", "STANDBY_Y", "SLEEP"] {
            assert!(
                smart
                    .parse_device_output(
                        "/dev/test",
                        &output(2, json!({"power_mode": {"name": mode}}))
                    )
                    .unwrap()
                    .is_none()
            );
        }
        for status in [1, 2, 3, 9, 10] {
            assert!(
                smart
                    .parse_device_output(
                        "/dev/test",
                        &output(status, json!({"device": {"type": "nvme"}}))
                    )
                    .is_err()
            );
        }
        assert!(
            smart
                .parse_device_output(
                    "/dev/test",
                    &output(2, json!({"power_mode": {"name": "ACTIVE or IDLE"}}))
                )
                .is_err()
        );
    }

    #[test]
    fn test_smartctl_invalid_json_and_signals_are_errors() {
        use std::os::unix::process::ExitStatusExt;
        let smart = SmartCtl::new();
        assert!(
            smart
                .parse_device_output("/dev/test", &output(0, json!([])))
                .is_err()
        );
        let mut response = output(0, json!({}));
        response.stdout = b"invalid".to_vec();
        assert!(smart.parse_device_output("/dev/test", &response).is_err());
        response = output(0, json!({}));
        response.status = std::process::ExitStatus::from_raw(9);
        assert!(smart.parse_device_output("/dev/test", &response).is_err());
        assert!(check_smartctl_status(&output(2, json!({}))).is_err());
    }

    #[test]
    fn test_sata_missing_or_invalid_raw_values_are_not_zero() {
        let smart = SmartCtl::new();
        for raw in [Value::Null, json!("invalid"), json!(-1)] {
            let attributes = [4, 5, 9, 12, 193, 197, 198, 199, 194]
                .map(|id| json!({"id": id, "raw": {"value": raw}}));
            let device = smart.parse_sata(
                test_device(),
                &json!({"ata_smart_attributes": {"table": attributes}}),
            );
            assert!(device.temperature.is_none());
            assert!(
                [
                    device.start_stop_count,
                    device.reallocated_sectors,
                    device.power_on_hours,
                    device.power_cycle_count,
                    device.load_cycle_count,
                    device.pending_sectors,
                    device.uncorrectable_errors,
                    device.crc_errors
                ]
                .iter()
                .all(Option::is_none)
            );
        }
        let device = smart.parse_sata(
            test_device(),
            &json!({"ata_smart_attributes": {"table": [{"id": 5, "raw": {"value": 0}}]}}),
        );
        assert_eq!(device.reallocated_sectors, Some(0));
    }

    #[test]
    fn test_parse_nvme_full() {
        let smart = SmartCtl::new();
        let json = json!({
            "nvme_smart_health_information_log": {
                "temperature": 35,
                "available_spare": 95,
                "percentage_used": 5,
                "data_units_read": 1_000_000,
                "data_units_written": 500_000,
                "host_reads": 2_000_000,
                "host_writes": 1_500_000,
                "power_on_hours": 1000,
                "unsafe_shutdowns": 2,
                "media_errors": 0
            }
        });

        let result = smart.parse_nvme(test_device(), &json);
        assert_eq!(result.temperature, Some(35.0));
        assert!((result.available_spare.unwrap() - 0.95).abs() < f64::EPSILON);
        assert!((result.percent_used.unwrap() - 0.05).abs() < f64::EPSILON);
        assert_eq!(result.data_units_read, Some(1_000_000));
        assert_eq!(result.data_units_written, Some(500_000));
        assert_eq!(result.host_reads, Some(2_000_000));
        assert_eq!(result.host_writes, Some(1_500_000));
        assert_eq!(result.power_on_hours, Some(1000));
        assert_eq!(result.unsafe_shutdowns, Some(2));
        assert_eq!(result.media_errors, Some(0));
    }

    #[test]
    fn test_parse_nvme_missing_health_log() {
        let smart = SmartCtl::new();
        let json = json!({});

        let result = smart.parse_nvme(test_device(), &json);
        assert!(result.temperature.is_none());
        assert!(result.available_spare.is_none());
        assert!(result.percent_used.is_none());
        assert!(result.data_units_read.is_none());
        assert!(result.data_units_written.is_none());
        assert!(result.host_reads.is_none());
        assert!(result.host_writes.is_none());
        assert!(result.power_on_hours.is_none());
        assert!(result.unsafe_shutdowns.is_none());
        assert!(result.media_errors.is_none());
    }

    #[test]
    fn test_parse_sata_all_attributes() {
        let smart = SmartCtl::new();
        let json = json!({
            "ata_smart_attributes": {
                "table": [
                    {"id": 4, "raw": {"value": 100}},
                    {"id": 5, "raw": {"value": 2}},
                    {"id": 9, "raw": {"value": 5000}},
                    {"id": 12, "raw": {"value": 50}},
                    {"id": 193, "raw": {"value": 300}},
                    {"id": 197, "raw": {"value": 1}},
                    {"id": 198, "raw": {"value": 3}},
                    {"id": 199, "raw": {"value": 7}},
                    {"id": 231, "name": "SSD_Life_Left", "value": 95, "raw": {"value": 1234}},
                ]
            }
        });

        let result = smart.parse_sata(test_device(), &json);
        assert_eq!(result.start_stop_count, Some(100));
        assert_eq!(result.reallocated_sectors, Some(2));
        assert_eq!(result.power_on_hours, Some(5000));
        assert_eq!(result.power_cycle_count, Some(50));
        assert_eq!(result.load_cycle_count, Some(300));
        assert_eq!(result.pending_sectors, Some(1));
        assert_eq!(result.uncorrectable_errors, Some(3));
        assert_eq!(result.crc_errors, Some(7));
        assert_eq!(result.wear_level, Some(0.95));
    }

    #[test]
    fn test_parse_sata_temperature_simple() {
        let smart = SmartCtl::new();
        // raw_val <= 0xFFFF: only current temperature, no min/max
        let json = json!({
            "ata_smart_attributes": {
                "table": [
                    {"id": 194, "raw": {"value": 42}}
                ]
            }
        });

        let result = smart.parse_sata(test_device(), &json);
        assert_eq!(result.temperature, Some(42.0));
        assert!(result.temperature_min.is_none());
        assert!(result.temperature_max.is_none());
    }

    #[test]
    fn test_parse_sata_temperature_packed_min_max() {
        let smart = SmartCtl::new();
        // Packed format: current=35 (bits 0-7), min=20 (bits 16-23), max=55 (bits 32-39)
        let raw: u64 = 35 | (20 << 16) | (55u64 << 32);
        let json = json!({
            "ata_smart_attributes": {
                "table": [
                    {"id": 194, "raw": {"value": raw}}
                ]
            }
        });

        let result = smart.parse_sata(test_device(), &json);
        assert_eq!(result.temperature, Some(35.0));
        assert_eq!(result.temperature_min, Some(20.0));
        assert_eq!(result.temperature_max, Some(55.0));
    }

    #[test]
    fn test_parse_sata_empty_attributes() {
        let smart = SmartCtl::new();
        let json = json!({});

        let result = smart.parse_sata(test_device(), &json);
        assert!(result.temperature.is_none());
        assert!(result.start_stop_count.is_none());
        assert!(result.power_on_hours.is_none());
        assert!(result.wear_level.is_none());
    }

    #[test]
    fn test_parse_sata_wear_level_multiple_ids() {
        let smart = SmartCtl::new();
        // All recognized attributes represent remaining life. Choose the
        // lowest estimate, not whichever attribute happened to appear last.
        let json = json!({
            "ata_smart_attributes": {
                "table": [
                    {"id": 202, "name": "Percent_Lifetime_Remain", "value": 80, "raw": {"value": 20}},
                    {"id": 233, "name": "Media_Wearout_Indicator", "value": 90, "raw": {"value": 999}},
                ]
            }
        });

        let result = smart.parse_sata(test_device(), &json);
        assert_eq!(result.wear_level, Some(0.8));
        let mut reversed = json.clone();
        reversed["ata_smart_attributes"]["table"]
            .as_array_mut()
            .unwrap()
            .reverse();
        assert_eq!(
            smart.parse_sata(test_device(), &reversed).wear_level,
            Some(0.8)
        );
    }

    #[test]
    fn test_parse_sata_remaining_life_uses_normalized_value() {
        let smart = SmartCtl::new();
        for (id, name) in [
            (231, "SSD_Life_Left"),
            (233, "Media_Wearout_Indicator"),
            (202, "Percent_Lifetime_Remain"),
        ] {
            for percent in [0, 80, 100] {
                let json = json!({"ata_smart_attributes": {"table": [
                    {"id": id, "name": name, "value": percent, "raw": {"value": 987654}}
                ]}});
                assert_eq!(
                    smart.parse_sata(test_device(), &json).wear_level,
                    Some(percent as f64 / 100.0)
                );
            }
        }
    }

    #[test]
    fn test_parse_sata_lifetime_used_is_inverted() {
        let smart = SmartCtl::new();
        for (used, remaining) in [(0, 1.0), (20, 0.8), (100, 0.0)] {
            let json = json!({"ata_smart_attributes": {"table": [
                {"id": 202, "name": "Percent_Lifetime_Used", "raw": {"value": used}}
            ]}});
            assert_eq!(
                smart.parse_sata(test_device(), &json).wear_level,
                Some(remaining)
            );
        }
    }

    #[test]
    fn test_parse_sata_unknown_or_invalid_life_is_omitted() {
        let smart = SmartCtl::new();
        for attr in [
            json!({"id": 231, "raw": {"value": 95}}),
            json!({"id": 231, "name": "Unknown_Attribute", "value": 95}),
            json!({"id": 233, "name": "Media_Wearout_Indicator", "raw": {"value": 95}}),
            json!({"id": 231, "name": "SSD_Life_Left", "value": 101}),
            json!({"id": 231, "name": "SSD_Life_Left", "value": -1}),
            json!({"id": 231, "name": "SSD_Life_Left", "value": "invalid"}),
            json!({"id": 202, "name": "Percent_Lifetime_Used", "raw": {"value": 101}}),
            json!({"id": 202, "name": "Percent_Lifetime_Used"}),
        ] {
            let json = json!({"ata_smart_attributes": {"table": [attr]}});
            assert!(smart.parse_sata(test_device(), &json).wear_level.is_none());
        }
    }

    #[test]
    fn test_parse_sata_attr_190_also_sets_temperature() {
        let smart = SmartCtl::new();
        let json = json!({
            "ata_smart_attributes": {
                "table": [
                    {"id": 190, "raw": {"value": 38}}
                ]
            }
        });

        let result = smart.parse_sata(test_device(), &json);
        assert_eq!(result.temperature, Some(38.0));
    }
}
