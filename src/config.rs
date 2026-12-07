//! Optional ~/.config/gracetop/config.toml. gracetop never writes it.
//! Binding contract between modules: change only through the design doc.

use std::path::{Path, PathBuf};

use serde::Deserialize;

const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Refresh interval in milliseconds (100..=60000).
    pub interval_ms: u64,
    /// Memory turns red when PSI full avg10 exceeds this percent...
    pub mem_crit_psi_full_avg10: f64,
    /// ...or MemAvailable drops below this many bytes.
    pub mem_crit_available_bytes: u64,
    /// Memory turns yellow when PSI some avg10 exceeds this percent, swap-in > 0,
    pub mem_warn_psi_some_avg10: f64,
    /// ...or MemAvailable drops below this fraction of MemTotal.
    pub mem_warn_available_frac: f64,
    /// Throttle alert needs GPU util >= this percent and an active slowdown reason.
    pub throttle_min_util_pct: u32,
    /// Stuck-clock hint: util >= this percent...
    pub stuck_min_util_pct: u32,
    /// ...and SM clock < this fraction of max...
    pub stuck_clock_frac: f64,
    /// ...for this many seconds, with no reason reported.
    pub stuck_secs: u64,
    /// Loading double-copy hint: anon RSS > this fraction of the GPU allocation...
    pub double_copy_frac: f64,
    /// ...and anon RSS > this many bytes.
    pub double_copy_min_bytes: u64,
    /// Extra localhost ports to probe for inference engines.
    pub engine_ports: Vec<u16>,
    /// Per-probe timeout (ms).
    pub engine_probe_timeout_ms: u64,
    /// How often engines are re-probed (ms).
    pub engine_period_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            interval_ms: 1000,
            mem_crit_psi_full_avg10: 5.0,
            mem_crit_available_bytes: 4 * GIB,
            mem_warn_psi_some_avg10: 10.0,
            mem_warn_available_frac: 0.10,
            throttle_min_util_pct: 50,
            stuck_min_util_pct: 80,
            stuck_clock_frac: 0.40,
            stuck_secs: 30,
            double_copy_frac: 0.25,
            double_copy_min_bytes: 4 * GIB,
            engine_ports: Vec::new(),
            engine_probe_timeout_ms: 200,
            engine_period_ms: 5000,
        }
    }
}

/// Default engine ports: vLLM/TRT-LLM 8000, Ollama 11434, llama.cpp 8080, SGLang 30000, ComfyUI 8188.
pub const DEFAULT_ENGINE_PORTS: &[u16] = &[8000, 11434, 8080, 30000, 8188];

impl Config {
    /// `$XDG_CONFIG_HOME/gracetop/config.toml`, else `~/.config/gracetop/config.toml`.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("gracetop").join("config.toml"))
    }

    /// Explicit path: must exist and parse. Default path: missing file = defaults.
    pub fn load(explicit: Option<&Path>) -> Result<Config, String> {
        let (path, required) = match explicit {
            Some(p) => (p.to_path_buf(), true),
            None => match Self::default_path() {
                Some(p) => (p, false),
                None => return Ok(Config::default()),
            },
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Config::default());
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let cfg: Config = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if !(100..=60_000).contains(&cfg.interval_ms) {
            return Err(format!(
                "{}: interval_ms must be 100..=60000",
                path.display()
            ));
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_keeps_defaults_and_unknown_keys_fail() {
        let c: Config = toml::from_str("interval_ms = 500\nengine_ports = [9000]").unwrap();
        assert_eq!(c.interval_ms, 500);
        assert_eq!(c.engine_ports, vec![9000]);
        assert_eq!(c.stuck_secs, 30);
        assert!(toml::from_str::<Config>("bogus = 1").is_err());
    }

    #[test]
    fn explicit_missing_path_is_an_error() {
        assert!(Config::load(Some(Path::new("/nonexistent/gracetop.toml"))).is_err());
    }
}
