use std::collections::BTreeSet;

use crate::model::{Alert, Level, PowerRail, Sensor, Thermal, Val};
use crate::source::Host;

use super::Ctx;

pub struct ThermalCollector;

impl ThermalCollector {
    pub fn new() -> Self {
        Self
    }

    pub fn sample(&mut self, host: &dyn Host, _ctx: &Ctx) -> (Thermal, Vec<Alert>) {
        let mut sensors = Vec::new();
        let mut fans_rpm = Vec::new();
        let mut power_rails = Vec::new();
        let mut critical: Option<f64> = None;
        for zone in host.list("/sys/class/thermal").unwrap_or_default() {
            if !zone.starts_with("thermal_zone") {
                continue;
            }
            let base = format!("/sys/class/thermal/{zone}");
            let name = host
                .read(&format!("{base}/device/path"))
                .ok()
                .and_then(|path| {
                    path.trim()
                        .rsplit('.')
                        .next()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| text(host, &format!("{base}/type")));
            if let (Some(name), Some(temp_c)) =
                (name, scaled(host, &format!("{base}/temp"), 1000.0))
            {
                sensors.push(Sensor { name, temp_c });
            }
            for file in host.list(&base).unwrap_or_default() {
                let Some(trip) = file
                    .strip_suffix("_type")
                    .filter(|s| s.starts_with("trip_point_"))
                else {
                    continue;
                };
                if text(host, &format!("{base}/{file}")).as_deref() == Some("critical")
                    && let Some(temp) = scaled(host, &format!("{base}/{trip}_temp"), 1000.0)
                {
                    critical = Some(critical.map_or(temp, |old| old.min(temp)));
                }
            }
        }
        for hwmon in host.list("/sys/class/hwmon").unwrap_or_default() {
            let base = format!("/sys/class/hwmon/{hwmon}");
            let Some(name) = text(host, &format!("{base}/name")) else {
                continue;
            };
            if name.starts_with("acpitz") {
                continue;
            }
            let mut powers = BTreeSet::new();
            for file in host.list(&base).unwrap_or_default() {
                if let Some(stem) = numbered(&file, "temp", "_input") {
                    if let Some(temp_c) = scaled(host, &format!("{base}/{file}"), 1000.0) {
                        let label = text(host, &format!("{base}/{stem}_label"));
                        sensors.push(Sensor {
                            name: label.map_or_else(
                                || name.clone(),
                                |l| format!("{name} {}", l.to_lowercase()),
                            ),
                            temp_c,
                        });
                    }
                } else if numbered(&file, "fan", "_input").is_some() {
                    if let Some(rpm) =
                        text(host, &format!("{base}/{file}")).and_then(|s| s.parse().ok())
                    {
                        fans_rpm.push(rpm);
                    }
                } else if let Some(stem) = numbered(&file, "power", "_input")
                    .or_else(|| numbered(&file, "power", "_average"))
                {
                    powers.insert(stem.to_owned());
                }
            }
            for stem in powers {
                if let Some(watts) = scaled(host, &format!("{base}/{stem}_input"), 1_000_000.0)
                    .or_else(|| scaled(host, &format!("{base}/{stem}_average"), 1_000_000.0))
                {
                    power_rails.push(PowerRail {
                        name: text(host, &format!("{base}/{stem}_label"))
                            .unwrap_or_else(|| format!("{name} {stem}")),
                        watts,
                    });
                }
            }
        }
        sensors.sort_by(|a, b| {
            b.temp_c
                .total_cmp(&a.temp_c)
                .then_with(|| a.name.cmp(&b.name))
        });
        let level = match (sensors.first(), critical) {
            (Some(sensor), Some(crit)) if sensor.temp_c >= crit - 5.0 => Level::Crit,
            (Some(sensor), Some(crit)) if sensor.temp_c >= crit - 15.0 => Level::Warn,
            _ => Level::Ok,
        };
        let mut alerts = Vec::new();
        if level != Level::Ok
            && let (Some(sensor), Some(crit)) = (sensors.first(), critical)
        {
            alerts.push(Alert {
                level,
                source: "thermal".into(),
                message: format!(
                    "{} at {:.0}°C (critical {crit:.0}°C)",
                    sensor.name, sensor.temp_c
                ),
            });
        }
        (
            Thermal {
                sensors,
                fans_rpm,
                power_rails,
                critical_c: critical
                    .map(Val::Ok)
                    .unwrap_or_else(|| Val::na("not supported")),
                level,
            },
            alerts,
        )
    }
}

impl Default for ThermalCollector {
    fn default() -> Self {
        Self::new()
    }
}

fn text(host: &dyn Host, path: &str) -> Option<String> {
    let text = host.read(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn scaled(host: &dyn Host, path: &str, divisor: f64) -> Option<f64> {
    Some(text(host, path)?.parse::<i64>().ok()? as f64 / divisor)
}

fn numbered<'a>(file: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let stem = file.strip_suffix(suffix)?;
    let digits = stem.strip_prefix(prefix)?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::source::fixture::{FixtureHost, FixtureMeta};
    use std::{fs, path::Path};

    fn put(root: &Path, path: &str, text: &str) {
        let path = root.join("root").join(path.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn named_sensors_ignore_acpi_hwmon_layout_and_report_rails() {
        for split_acpi in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let zone = "/sys/class/thermal/thermal_zone5";
            put(root, &format!("{zone}/device/path"), "\\_TZ_.TGPU\n");
            put(root, &format!("{zone}/type"), "acpitz");
            put(root, &format!("{zone}/temp"), "100000");
            put(root, &format!("{zone}/trip_point_0_type"), "critical");
            put(root, &format!("{zone}/trip_point_0_temp"), "104800");
            for i in 0..7 {
                let base = if split_acpi {
                    format!("/sys/class/hwmon/hwmon{i}")
                } else {
                    "/sys/class/hwmon/hwmon0".into()
                };
                put(
                    root,
                    &format!("{base}/name"),
                    &if split_acpi {
                        format!("acpitz_{i}")
                    } else {
                        "acpitz".into()
                    },
                );
                put(root, &format!("{base}/temp{}_input", i + 1), "150000");
            }
            let nvme = "/sys/class/hwmon/hwmon42";
            put(root, &format!("{nvme}/name"), "nvme");
            put(root, &format!("{nvme}/temp1_label"), "Composite");
            put(root, &format!("{nvme}/temp1_input"), "41000");
            let power = "/sys/class/hwmon/hwmon99";
            put(root, &format!("{power}/name"), "spark_hwmon");
            put(root, &format!("{power}/power1_input"), "12500000");
            put(root, &format!("{power}/power1_average"), "10000000");
            put(root, &format!("{power}/power1_label"), "CPU");
            put(root, &format!("{power}/fan1_input"), "2100");
            let host = FixtureHost::open(
                root,
                &FixtureMeta {
                    steps: 1,
                    dt_ms: 1000,
                    euid: 1000,
                    page_size: 4096,
                    clock_ticks: 100,
                    redacted: true,
                    step_dt_ms: Vec::new(),
                },
            )
            .unwrap();
            let cfg = Config::default();
            let ctx = Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            };
            let (thermal, alerts) = ThermalCollector::new().sample(&host, &ctx);
            assert_eq!(
                thermal.sensors,
                vec![
                    Sensor {
                        name: "TGPU".into(),
                        temp_c: 100.0
                    },
                    Sensor {
                        name: "nvme composite".into(),
                        temp_c: 41.0
                    },
                ]
            );
            assert_eq!(thermal.critical_c, Val::Ok(104.8));
            assert_eq!(thermal.level, Level::Crit);
            assert_eq!(alerts[0].message, "TGPU at 100°C (critical 105°C)");
            assert_eq!(thermal.fans_rpm, vec![2100]);
            assert_eq!(
                thermal.power_rails,
                vec![PowerRail {
                    name: "CPU".into(),
                    watts: 12.5
                }]
            );
        }
    }
}
