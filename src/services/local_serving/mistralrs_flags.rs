//! Maps the `extra_flags` of a `mistralrs` registry row to the flags of the external `mistralrs serve`.

use std::path::PathBuf;
use std::str::FromStr;

/// Options of one `mistralrs` row that `mistralrs serve` has a flag for.
///
/// Sampling defaults (`--temp`, `--top-p`, `--top-k`, `--min-p`) and `--reasoning` have no
/// server flag. They are accepted and dropped, so a request or the chat template decides.
#[derive(Debug, Clone, PartialEq)]
pub struct MistralrsOptions {
    /// Maximum sequence length: `--ctx-size` or `-c`, else the row's ctx column.
    pub ctx_size: u64,
    /// Multimodal projector file: `--mmproj`, needed by vision models such as gemma 4.
    pub mmproj: Option<PathBuf>,
    /// Hugging Face id of the tokenizer: `--tok-model-id`, needed by gemma 4.
    pub tok_model_id: Option<String>,
}

impl MistralrsOptions {
    fn with_defaults(ctx_size: u64) -> Self {
        Self {
            ctx_size,
            mmproj: None,
            tok_model_id: None,
        }
    }

    /// The `mistralrs serve` flags for these options: `--max-model-len`, `--mmproj`, `--tok-model-id`.
    pub fn cli_args(&self) -> Vec<String> {
        let mut args = vec!["--max-model-len".to_owned(), self.ctx_size.to_string()];
        if let Some(path) = &self.mmproj {
            args.push("--mmproj".to_owned());
            args.push(path.to_string_lossy().into_owned());
        }
        if let Some(id) = &self.tok_model_id {
            args.push("--tok-model-id".to_owned());
            args.push(id.clone());
        }
        args
    }
}

/// Maps `words` (the row's `extra_flags`, already split) onto the options.
///
/// Accepts `flag value` and `flag=value`. A flag outside the supported set is an error, so a
/// llama-only flag cannot be dropped silently.
///
/// # Errors
///
/// Returns a message naming the row and the flag when a flag is not supported, lacks its value,
/// or has a value that does not parse.
pub fn parse(row_id: &str, row_ctx: u64, words: &[String]) -> Result<MistralrsOptions, String> {
    let mut opts = MistralrsOptions::with_defaults(row_ctx);
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        let (flag, inline) = split_inline(word);
        let mut value = || match &inline {
            Some(value) => Ok(value.clone()),
            None => iter
                .next()
                .cloned()
                .ok_or_else(|| format!("model {row_id}: extra_flags {flag} needs a value")),
        };
        match flag {
            "--ctx-size" | "-c" => opts.ctx_size = number(row_id, flag, &value()?)?,
            "--temp" | "--top-p" | "--min-p" => {
                number::<f64>(row_id, flag, &value()?)?;
            }
            "--top-k" => {
                number::<u64>(row_id, flag, &value()?)?;
            }
            "--reasoning" => match value()?.as_str() {
                "on" | "off" => {}
                other => {
                    return Err(format!(
                        "model {row_id}: extra_flags --reasoning takes on or off: {other}"
                    ));
                }
            },
            "--mmproj" => opts.mmproj = Some(PathBuf::from(value()?)),
            "--tok-model-id" => opts.tok_model_id = Some(value()?),
            _ => {
                return Err(format!(
                    "model {row_id}: extra_flags {flag} is not supported by the mistralrs engine"
                ));
            }
        }
    }
    Ok(opts)
}

/// Splits `--flag=value` into its flag and value. A word without `=` returns no value.
fn split_inline(word: &str) -> (&str, Option<String>) {
    match word.split_once('=') {
        Some((flag, value)) if word.starts_with('-') => (flag, Some(value.to_owned())),
        _ => (word, None),
    }
}

fn number<T: FromStr>(row_id: &str, flag: &str, raw: &str) -> Result<T, String> {
    raw.parse::<T>()
        .map_err(|_| format!("model {row_id}: extra_flags {flag} value {raw:?} is not a number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn no_flags_give_the_row_ctx() {
        let opts = parse("m", 8192, &[]).unwrap();
        assert_eq!(opts, MistralrsOptions::with_defaults(8192));
    }

    #[test]
    fn ctx_flags_override_the_row_ctx_and_the_last_wins() {
        let opts = parse("m", 8192, &words("--ctx-size 4096 -c 2048")).unwrap();
        assert_eq!(opts.ctx_size, 2048);
        assert_eq!(parse("m", 1, &words("--ctx-size=64")).unwrap().ctx_size, 64);
    }

    #[test]
    fn sampling_and_reasoning_flags_are_checked_then_dropped() {
        let opts = parse(
            "m",
            8192,
            &words("--temp 0.6 --top-p=0.9 --top-k 20 --min-p 0.05 --reasoning off"),
        )
        .unwrap();
        assert_eq!(opts, MistralrsOptions::with_defaults(8192));
        assert!(parse("m", 1, &words("--reasoning=on")).is_ok());
    }

    #[test]
    fn reasoning_with_another_value_is_an_error() {
        let err = parse("m", 1, &words("--reasoning maybe")).unwrap_err();
        assert_eq!(
            err,
            "model m: extra_flags --reasoning takes on or off: maybe"
        );
    }

    #[test]
    fn vision_flags_are_kept_as_given() {
        let opts = parse(
            "gemma",
            1,
            &words("--mmproj /models/mmproj.gguf --tok-model-id google/gemma-4-E4B-it"),
        )
        .unwrap();
        assert_eq!(opts.mmproj, Some(PathBuf::from("/models/mmproj.gguf")));
        assert_eq!(opts.tok_model_id.as_deref(), Some("google/gemma-4-E4B-it"));
    }

    #[test]
    fn an_unsupported_flag_names_the_flag_and_the_row() {
        let err = parse("m", 1, &words("--spec-type ngram-cache")).unwrap_err();
        assert_eq!(
            err,
            "model m: extra_flags --spec-type is not supported by the mistralrs engine"
        );
        let err = parse("m", 1, &words("--jinja")).unwrap_err();
        assert!(err.contains("--jinja is not supported"), "{err}");
    }

    #[test]
    fn a_flag_without_a_value_is_an_error() {
        let err = parse("m", 1, &words("--temp")).unwrap_err();
        assert_eq!(err, "model m: extra_flags --temp needs a value");
    }

    #[test]
    fn a_non_numeric_value_is_an_error() {
        let err = parse("m", 1, &words("--top-k many")).unwrap_err();
        assert_eq!(
            err,
            "model m: extra_flags --top-k value \"many\" is not a number"
        );
    }

    #[test]
    fn cli_args_carry_every_option_and_skip_unset_ones() {
        let plain = parse("m", 4096, &[]).unwrap().cli_args();
        assert_eq!(plain, words("--max-model-len 4096"));
        let full = parse(
            "gemma",
            4096,
            &words("--mmproj /m.gguf --tok-model-id org/x"),
        )
        .unwrap()
        .cli_args();
        assert_eq!(
            full,
            words("--max-model-len 4096 --mmproj /m.gguf --tok-model-id org/x")
        );
    }
}
