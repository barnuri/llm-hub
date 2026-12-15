use std::process::Command;

/// What a machine offers a local model, in GB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Machine {
    pub ram_gb: f64,
    pub vram_gb: f64,
    /// Unified memory (Apple silicon): the GPU shares RAM, so VRAM counts as zero extra.
    pub unified: bool,
    /// Free disk for model files, or `None` when unknown (no disk limit).
    pub disk_gb: Option<f64>,
    pub cpus: usize,
}

impl Machine {
    const SYSTEM_RESERVE_GB: f64 = 6.0;
    const USABLE: f64 = 0.9;

    /// Memory a model can use on the GPU.
    #[must_use]
    pub fn usable_gpu_gb(&self) -> f64 {
        if self.unified {
            (self.ram_gb - Self::SYSTEM_RESERVE_GB).max(0.0) * Self::USABLE
        } else {
            self.vram_gb * Self::USABLE
        }
    }

    /// Memory a model can use in system RAM, beyond the GPU part.
    #[must_use]
    pub fn usable_ram_gb(&self) -> f64 {
        if self.unified {
            0.0
        } else {
            (self.ram_gb - Self::SYSTEM_RESERVE_GB).max(0.0) * Self::USABLE
        }
    }

    /// Detects this machine. Each value passed in overrides the detected one.
    ///
    /// # Errors
    /// Returns a message when RAM is neither passed nor detectable.
    pub fn detect(
        ram_gb: Option<f64>,
        vram_gb: Option<f64>,
        disk_gb: Option<f64>,
        cpus: Option<usize>,
    ) -> Result<Self, String> {
        let detected_ram =
            crate::services::local_serving::memory::total_ram_bytes().map(bytes_to_gb);
        let ram_gb = ram_gb
            .or(detected_ram)
            .ok_or_else(|| "cannot detect RAM on this OS, pass --ram-gb".to_owned())?;
        let unified = cfg!(all(target_os = "macos", target_arch = "aarch64")) && vram_gb.is_none();
        let vram_gb = vram_gb.or_else(detect_nvidia_vram_gb).unwrap_or(0.0);
        let cpus = cpus
            .or_else(|| std::thread::available_parallelism().ok().map(usize::from))
            .unwrap_or(1);
        Ok(Self {
            ram_gb,
            vram_gb,
            unified,
            disk_gb,
            cpus,
        })
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "RAM sizes are far below 2^53 bytes"
)]
fn bytes_to_gb(bytes: u64) -> f64 {
    bytes as f64 / 1_073_741_824.0
}

fn detect_nvidia_vram_gb() -> Option<f64> {
    // On Windows the tool is often missing from `PATH`: try its two install folders too.
    let mut programs = vec!["nvidia-smi".to_owned()];
    if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
        programs.push(format!(r"{root}\System32\nvidia-smi.exe"));
        programs.push(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvidia-smi.exe".to_owned());
    }
    programs.iter().find_map(|program| {
        let output = Command::new(program)
            .args(["--query-gpu=memory.total", "--format=csv,noheader,nounits"])
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        parse_nvidia_vram_gb(&String::from_utf8_lossy(&output.stdout))
    })
}

/// Sums the per-GPU `memory.total` lines (MiB) into GB.
pub(super) fn parse_nvidia_vram_gb(text: &str) -> Option<f64> {
    let total: f64 = text
        .lines()
        .filter_map(|line| line.trim().parse::<f64>().ok())
        .sum();
    (total > 0.0).then_some(total / 1024.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pc() -> Machine {
        Machine {
            ram_gb: 32.0,
            vram_gb: 8.0,
            unified: false,
            disk_gb: Some(70.0),
            cpus: 12,
        }
    }

    #[test]
    fn discrete_gpu_counts_vram_and_ram_separately() {
        assert!((pc().usable_gpu_gb() - 7.2).abs() < 1e-9);
        assert!((pc().usable_ram_gb() - 23.4).abs() < 1e-9);
    }

    #[test]
    fn unified_memory_counts_once() {
        let mac = Machine {
            unified: true,
            vram_gb: 0.0,
            ..pc()
        };
        assert!((mac.usable_gpu_gb() - 23.4).abs() < 1e-9);
        assert!(mac.usable_ram_gb().abs() < 1e-9);
    }

    #[test]
    fn tiny_ram_never_goes_negative() {
        let small = Machine {
            ram_gb: 4.0,
            vram_gb: 0.0,
            ..pc()
        };
        assert!(small.usable_ram_gb().abs() < 1e-9);
    }

    #[test]
    fn nvidia_output_sums_gpus() {
        assert!((parse_nvidia_vram_gb("8192\n8192\n").unwrap() - 16.0).abs() < 1e-9);
        assert_eq!(parse_nvidia_vram_gb("\n"), None);
        assert_eq!(parse_nvidia_vram_gb("n/a"), None);
    }

    #[test]
    fn passed_values_override_detection() {
        let machine = Machine::detect(Some(32.0), Some(8.0), Some(70.0), Some(12)).unwrap();
        assert_eq!(machine, pc());
    }

    #[test]
    fn bytes_convert_to_gb() {
        assert!((bytes_to_gb(1_073_741_824 * 4) - 4.0).abs() < 1e-9);
    }
}
