use serde::Serialize;

use super::smart_auto_benchmarks::SmartAutoBenchmarks;

pub mod cli;
pub mod machine;

use machine::Machine;

/// One quantization: its name and average bits per weight.
const QUANTS: [(&str, f64); 6] = [
    ("Q8_0", 8.5),
    ("Q6_K", 6.6),
    ("Q5_K_M", 5.7),
    ("Q4_K_M", 4.85),
    ("Q4_0", 4.5),
    ("Q3_K_M", 3.9),
];
const MIN_PARAMS_B: f64 = 7.0;
const OVERHEAD_GB: f64 = 1.0;
const DISK_RESERVE_GB: f64 = 10.0;
const USABLE_TPS: f64 = 8.0;
const CHAT_ONLY_PENALTY: f64 = 3.0;
const EXCLUDED: [&str; 6] = ["vl", "guard", "embed", "vision", "ocr", "tts"];

/// Memory bandwidth assumptions for the speed estimate, in GB/s.
#[derive(Debug, Clone, Copy)]
pub struct Bandwidth {
    pub gpu: f64,
    pub ram: f64,
    pub efficiency: f64,
}

impl Default for Bandwidth {
    fn default() -> Self {
        Self {
            gpu: 300.0,
            ram: 40.0,
            efficiency: 0.5,
        }
    }
}

/// Where a model runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Gpu,
    Split,
    Cpu,
}

/// Expected generation speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedClass {
    Fast,
    Usable,
    Slow,
    TooSlow,
}

impl SpeedClass {
    fn of(tokens_per_second: f64) -> Self {
        if tokens_per_second >= 25.0 {
            Self::Fast
        } else if tokens_per_second >= USABLE_TPS {
            Self::Usable
        } else if tokens_per_second >= 3.0 {
            Self::Slow
        } else {
            Self::TooSlow
        }
    }

    /// Label used in the table output.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Usable => "usable",
            Self::Slow => "slow",
            Self::TooSlow => "too-slow",
        }
    }
}

/// One ranked model with its best quantization for the machine.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recommendation {
    pub key: String,
    pub quant: &'static str,
    pub params_b: f64,
    pub size_gb: f64,
    pub quality: f64,
    pub chat_only: bool,
    pub score: f64,
    pub placement: Placement,
    pub tokens_per_second: f64,
    pub speed: SpeedClass,
}

/// Ranks local models that fit a machine.
#[derive(Debug)]
pub struct LocalRecommend;

impl LocalRecommend {
    /// The parameter count in billions that a model key names (`qwen3-32b` is 32, a
    /// mixture-of-experts `qwen3-30b-a3b` is 30), or `None`.
    #[must_use]
    pub fn parameters(key: &str) -> Option<f64> {
        if key.split('-').any(|part| EXCLUDED.contains(&part)) {
            return None;
        }
        key.split('-').find_map(|part| {
            let number = part.strip_suffix('b')?;
            (!number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
                .then(|| number.parse::<f64>().ok())
                .flatten()
        })
    }

    /// The active parameters of a mixture-of-experts key (`a3b` is 3), else all of them.
    fn active_parameters(key: &str, total: f64) -> f64 {
        key.split('-')
            .find_map(|part| {
                let number = part.strip_prefix('a')?.strip_suffix('b')?;
                number.parse::<f64>().ok()
            })
            .unwrap_or(total)
    }

    /// Where a model of `size_gb` runs on `machine`, or `None` when it does not fit.
    #[must_use]
    pub fn place(size_gb: f64, machine: &Machine) -> Option<Placement> {
        let need = size_gb + OVERHEAD_GB;
        if need <= machine.usable_gpu_gb() {
            Some(Placement::Gpu)
        } else if need <= machine.usable_gpu_gb() + machine.usable_ram_gb() {
            Some(if machine.usable_gpu_gb() > 2.0 {
                Placement::Split
            } else {
                Placement::Cpu
            })
        } else {
            None
        }
    }

    fn speed(
        size_gb: f64,
        active_fraction: f64,
        placement: Placement,
        machine: &Machine,
        bandwidth: Bandwidth,
    ) -> f64 {
        let gpu_bytes = match placement {
            Placement::Gpu => size_gb,
            Placement::Split => machine.usable_gpu_gb().min(size_gb),
            Placement::Cpu => 0.0,
        };
        let ram_bytes = size_gb - gpu_bytes;
        let seconds = (gpu_bytes / bandwidth.gpu + ram_bytes / bandwidth.ram) * active_fraction;
        if seconds <= 0.0 {
            return 0.0;
        }
        bandwidth.efficiency / seconds
    }

    /// Every fitting model, best first: highest quality, then fastest. The best quantization
    /// of a model is the largest one that fits memory and disk and runs at 8 tokens per second or more, else the smallest that fits.
    #[must_use]
    pub fn rank(machine: &Machine, bandwidth: Bandwidth) -> Vec<Recommendation> {
        let mut out = Vec::new();
        for (key, coding, chat) in SmartAutoBenchmarks::entries() {
            let Some(params) = Self::parameters(key).filter(|p| *p >= MIN_PARAMS_B) else {
                continue;
            };
            let Some((quality, chat_only)) = coding
                .map(|q| (q, false))
                .or_else(|| chat.map(|q| (q, true)))
            else {
                continue;
            };
            let active = Self::active_parameters(key, params) / params;
            let fits: Vec<_> = QUANTS
                .iter()
                .filter_map(|(quant, bits)| {
                    let size_gb = params * bits / 8.0;
                    if machine
                        .disk_gb
                        .is_some_and(|disk| size_gb > disk - DISK_RESERVE_GB)
                    {
                        return None;
                    }
                    let placement = Self::place(size_gb, machine)?;
                    let tps = Self::speed(size_gb, active, placement, machine, bandwidth);
                    Some((*quant, size_gb, placement, tps))
                })
                .collect();
            let pick = fits
                .iter()
                .find(|row| row.3 >= USABLE_TPS)
                .or_else(|| fits.last())
                .copied();
            let Some((quant, size_gb, placement, tokens_per_second)) = pick else {
                continue;
            };
            let score = if chat_only {
                quality - CHAT_ONLY_PENALTY
            } else {
                quality
            };
            out.push(Recommendation {
                key: key.to_owned(),
                quant,
                params_b: params,
                size_gb,
                quality,
                chat_only,
                score,
                placement,
                tokens_per_second,
                speed: SpeedClass::of(tokens_per_second),
            });
        }
        out.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(b.tokens_per_second.total_cmp(&a.tokens_per_second))
                .then(a.key.cmp(&b.key))
        });
        out
    }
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
    fn parameters_read_the_size_from_the_key() {
        assert_eq!(LocalRecommend::parameters("qwen3-32b"), Some(32.0));
        assert_eq!(LocalRecommend::parameters("qwen3-30b-a3b"), Some(30.0));
        assert_eq!(LocalRecommend::parameters("gpt-oss-120b"), Some(120.0));
        assert_eq!(LocalRecommend::parameters("claude-opus-5-5"), None);
        assert_eq!(LocalRecommend::parameters("qwen3-vl-32b"), None);
        assert_eq!(LocalRecommend::parameters("b"), None);
    }

    #[test]
    fn active_parameters_use_the_moe_tag() {
        assert!((LocalRecommend::active_parameters("qwen3-30b-a3b", 30.0) - 3.0).abs() < 1e-9);
        assert!((LocalRecommend::active_parameters("qwen3-32b", 32.0) - 32.0).abs() < 1e-9);
    }

    #[test]
    fn placement_follows_memory() {
        let machine = pc();
        assert_eq!(LocalRecommend::place(5.0, &machine), Some(Placement::Gpu));
        assert_eq!(
            LocalRecommend::place(15.0, &machine),
            Some(Placement::Split)
        );
        assert_eq!(LocalRecommend::place(40.0, &machine), None);
        let cpu_only = Machine {
            vram_gb: 0.0,
            ..machine
        };
        assert_eq!(LocalRecommend::place(15.0, &cpu_only), Some(Placement::Cpu));
    }

    #[test]
    fn speed_classes_have_thresholds() {
        assert_eq!(SpeedClass::of(30.0), SpeedClass::Fast);
        assert_eq!(SpeedClass::of(10.0), SpeedClass::Usable);
        assert_eq!(SpeedClass::of(4.0), SpeedClass::Slow);
        assert_eq!(SpeedClass::of(1.0), SpeedClass::TooSlow);
        assert_eq!(SpeedClass::Fast.label(), "fast");
        assert_eq!(SpeedClass::Usable.label(), "usable");
        assert_eq!(SpeedClass::Slow.label(), "slow");
        assert_eq!(SpeedClass::TooSlow.label(), "too-slow");
    }

    #[test]
    fn gpu_is_faster_than_cpu() {
        let machine = pc();
        let bw = Bandwidth::default();
        let gpu = LocalRecommend::speed(5.0, 1.0, Placement::Gpu, &machine, bw);
        let cpu = LocalRecommend::speed(5.0, 1.0, Placement::Cpu, &machine, bw);
        assert!(gpu > cpu);
        assert!(LocalRecommend::speed(0.0, 1.0, Placement::Gpu, &machine, bw).abs() < 1e-9);
    }

    #[test]
    fn rank_only_returns_fitting_models_best_first() {
        let ranked = LocalRecommend::rank(&pc(), Bandwidth::default());
        assert!(!ranked.is_empty());
        for pair in ranked.windows(2) {
            assert!(pair[0].score >= pair[1].score);
        }
        for row in &ranked {
            assert!(row.params_b >= MIN_PARAMS_B);
            assert!(row.size_gb <= 70.0 - DISK_RESERVE_GB);
        }
    }

    #[test]
    fn a_small_disk_removes_big_models() {
        let tight = Machine {
            disk_gb: Some(12.0),
            ..pc()
        };
        let ranked = LocalRecommend::rank(&tight, Bandwidth::default());
        assert!(ranked.iter().all(|row| row.size_gb <= 2.0));
    }

    #[test]
    fn a_bigger_machine_fits_more() {
        let big = Machine {
            ram_gb: 128.0,
            vram_gb: 48.0,
            disk_gb: None,
            ..pc()
        };
        let small = LocalRecommend::rank(&pc(), Bandwidth::default());
        assert!(LocalRecommend::rank(&big, Bandwidth::default()).len() > small.len());
    }
}
