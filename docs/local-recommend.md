# Local model recommender

`llm-hub local recommend` ranks the open-weight models from the [benchmark
sources](benchmark-sources.md) that fit this machine. It lists, ranks and plans. It downloads nothing.

```
llm-hub local recommend [--ram-gb N] [--vram-gb N] [--disk-gb N] [--cpus N] [--limit N]
                        [--all] [--json] [--dry-run] [--keep-list <path>]
```

| Flag | Meaning |
|---|---|
| `--ram-gb`, `--vram-gb`, `--cpus` | Override detection. RAM detection works on macOS, Linux and Windows. VRAM comes from `nvidia-smi`. Apple silicon counts as unified memory. |
| `--disk-gb` | Free disk for model files. Omitted means no limit. 10 GB stays free. |
| `--limit N` | Rows to show, default 10. |
| `--all` | Include too-slow models in the chat list (under 3 tokens per second). |
| `--json` | Machine and rows as JSON. |
| `--dry-run` | Print the pull plan and its total size. |
| `--keep-list <path>` | Append `local/<model>-<quant>` lines for [`local bench`](bench.md). |

How it works:

- Two ranked lists, `--limit` rows each. **Coding agent** ranks by the LMArena coding score and
  keeps only models at 8 tokens per second or more. When none qualifies, the output says why (disk,
  memory, speed or missing score). **Chat and simple tasks** ranks by the chat score, else the coding
  benchmark score.
- Candidates are leaderboard models whose name carries a size of 7B or more. Vision, guard and
  embedding variants are left out.
- The best quantization is the largest of Q8_0 to Q3_K_M that fits memory and disk and runs at 8
  tokens per second or more. Otherwise the smallest that fits.
- Memory: 90% of VRAM, plus 90% of RAM beyond a 6 GB system reserve. A model that spills past VRAM
  runs split between GPU and RAM.
- Speed is an estimate from memory bandwidth (GPU 300 GB/s, RAM 40 GB/s, 50% efficiency). A
  mixture-of-experts model counts only its active parameters. Classes: fast 25+, usable 8+, slow 3+,
  too-slow.
- Ranking: score first, then speed.

`GET /api/local/recommend` returns the same data as `coding_agent`, `coding_agent_note` and `models` (the chat list). Query: `ram_gb`, `vram_gb`, `disk_gb`, `cpus`, `limit`.

## Hardware of the hub's machine

`GET /api/local/hardware` returns RAM, VRAM, unified memory, CPU count, CPU and GPU names, the free
disk of the first local profile's Hugging Face cache (else the default cache), whether MLX is
supported, and the names of the `KIND=local` profiles. The hub detects the hardware once per process
and reads the free disk on every call. A name it cannot detect is `null`.
