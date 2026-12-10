//! Evaluates BroTypist's local grammar checking contract across the fixed
//! 9-language + edge-case corpus (`grammar_quality.json`).
//!
//! Supports local GGUF models as well as loopback Ollama and OpenAI-compatible
//! servers, reporting linguistic accuracy/abstention metrics separately from
//! cold-load and warm per-request timings.
use anyhow::{Context, Result, bail, ensure};
use brotypist::{config::Config, grammar, providers::create_provider};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::PathBuf, sync::atomic::AtomicBool, time::Instant};

#[derive(Deserialize)]
struct Corpus {
    schema: u32,
    cases: Vec<CorpusCase>,
}

#[derive(Deserialize)]
struct CorpusCase {
    id: String,
    language: String,
    category: String,
    expect_edit: bool,
    input: String,
    #[serde(default)]
    expected_any: Vec<String>,
    #[serde(default)]
    must_contain: Vec<String>,
    #[serde(default)]
    must_not_contain: Vec<String>,
    #[serde(default)]
    preserve: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Corrected,
    AbstainedClean,
    FalseNegative,
    FalsePositive,
    WrongOrOverEdit,
    InvalidResponse,
}

#[derive(Serialize)]
struct CaseReport {
    id: String,
    language: String,
    category: String,
    expect_edit: bool,
    verdict: Verdict,
    elapsed_ms: u64,
    input: String,
    output: Option<String>,
    raw_response: Option<String>,
    error: Option<String>,
}

#[derive(Default, Serialize)]
struct GroupSummary {
    total: usize,
    error_cases: usize,
    corrected: usize,
    false_negatives: usize,
    wrong_or_over_edits: usize,
    clean_controls: usize,
    abstained_clean: usize,
    false_positives: usize,
    invalid_responses: usize,
}

impl GroupSummary {
    fn record(&mut self, expect_edit: bool, verdict: Verdict) {
        self.total += 1;
        if expect_edit {
            self.error_cases += 1;
        } else {
            self.clean_controls += 1;
        }
        match verdict {
            Verdict::Corrected => self.corrected += 1,
            Verdict::AbstainedClean => self.abstained_clean += 1,
            Verdict::FalseNegative => self.false_negatives += 1,
            Verdict::FalsePositive => self.false_positives += 1,
            Verdict::WrongOrOverEdit => self.wrong_or_over_edits += 1,
            Verdict::InvalidResponse => self.invalid_responses += 1,
        }
    }
}

#[derive(Serialize)]
struct TimingSummary {
    cold_prepare_ms: u64,
    first_case_ms: Option<u64>,
    warm_count: usize,
    warm_median_ms: Option<u64>,
    warm_p95_ms: Option<u64>,
    warm_mean_ms: Option<u64>,
}

#[derive(Serialize)]
struct BenchmarkReport {
    schema: u32,
    backend: String,
    model: String,
    acceleration: String,
    overall: GroupSummary,
    by_language: BTreeMap<String, GroupSummary>,
    by_category: BTreeMap<String, GroupSummary>,
    timings: TimingSummary,
    cases: Vec<CaseReport>,
}

struct Args {
    backend: String,
    model_path: Option<PathBuf>,
    model_id: Option<String>,
    endpoint: Option<String>,
    server_model: Option<String>,
    acceleration: String,
    corpus: PathBuf,
    output: Option<PathBuf>,
    filter: Option<String>,
}

fn parse_args() -> Result<Args> {
    let mut backend = "gguf".to_owned();
    let mut model_path = None;
    let mut model_id = None;
    let mut endpoint = None;
    let mut server_model = None;
    let mut acceleration = "auto".to_owned();
    let mut corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("grammar_quality.json");
    let mut output = None;
    let mut filter = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--backend" => backend = args.next().context("Missing value for --backend")?,
            "--model-path" => {
                model_path = Some(PathBuf::from(
                    args.next().context("Missing value for --model-path")?,
                ));
            }
            "--model-id" => model_id = Some(args.next().context("Missing value for --model-id")?),
            "--endpoint" => endpoint = Some(args.next().context("Missing value for --endpoint")?),
            "--server-model" => {
                server_model = Some(args.next().context("Missing value for --server-model")?);
            }
            "--acceleration" => {
                acceleration = args.next().context("Missing value for --acceleration")?;
            }
            "--corpus" => {
                corpus = PathBuf::from(args.next().context("Missing value for --corpus")?);
            }
            "--output" => {
                output = Some(PathBuf::from(
                    args.next().context("Missing value for --output")?,
                ));
            }
            "--filter" => filter = Some(args.next().context("Missing value for --filter")?),
            "--help" | "-h" => {
                println!(
                    "Usage: benchmark_grammar [--backend gguf|ollama|openai] [--model-path PATH] [--model-id ID] [--endpoint URL] [--server-model NAME] [--acceleration auto|cpu|gpu] [--corpus PATH] [--filter LANG_OR_CATEGORY] [--output REPORT.json]"
                );
                std::process::exit(0);
            }
            other => bail!("Unknown argument: {other}"),
        }
    }

    Ok(Args {
        backend,
        model_path,
        model_id,
        endpoint,
        server_model,
        acceleration,
        corpus,
        output,
        filter,
    })
}

fn grade_case(case: &CorpusCase, correction: Option<&str>) -> Verdict {
    match (case.expect_edit, correction) {
        (false, None) => Verdict::AbstainedClean,
        (false, Some(_)) => Verdict::FalsePositive,
        (true, None) => Verdict::FalseNegative,
        (true, Some(actual)) => {
            if !case.preserve.iter().all(|token| actual.contains(token)) {
                return Verdict::WrongOrOverEdit;
            }
            if !case.expected_any.is_empty() && case.expected_any.iter().any(|exp| exp == actual) {
                return Verdict::Corrected;
            }
            if !case.must_contain.is_empty()
                && case.must_contain.iter().all(|token| actual.contains(token))
                && case
                    .must_not_contain
                    .iter()
                    .all(|token| !actual.contains(token))
            {
                return Verdict::Corrected;
            }
            Verdict::WrongOrOverEdit
        }
    }
}

fn percentile(sorted: &[u64], num: usize, den: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) * num) / den;
    Some(sorted[idx])
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let corpus_raw = fs::read_to_string(&args.corpus)
        .with_context(|| format!("Reading corpus {}", args.corpus.display()))?;
    let corpus: Corpus = serde_json::from_str(&corpus_raw)?;
    ensure!(
        corpus.schema == 1,
        "Unsupported corpus schema {}",
        corpus.schema
    );

    let mut config = Config {
        backend: args.backend.clone(),
        acceleration: args.acceleration.clone(),
        ..Default::default()
    };
    let model_label = match args.backend.as_str() {
        "gguf" => {
            let path = args
                .model_path
                .context("--model-path is required when --backend gguf")?;
            ensure!(
                path.is_file(),
                "GGUF model file not found: {}",
                path.display()
            );
            config.model_path = path.to_string_lossy().into_owned();
            if let Some(id) = args.model_id {
                config.model_id = id;
            }
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| config.model_path.clone())
        }
        "ollama" | "openai" => {
            if let Some(url) = args.endpoint {
                config.endpoint = url;
            }
            if let Some(model) = args.server_model {
                config.model = model;
            }
            format!("{} @ {}", config.model, config.endpoint)
        }
        other => bail!("Unsupported backend: {other}"),
    };
    config.validate()?;

    let cases: Vec<&CorpusCase> = corpus
        .cases
        .iter()
        .filter(|case| {
            args.filter.as_ref().is_none_or(|f| {
                case.language.eq_ignore_ascii_case(f)
                    || case.category.eq_ignore_ascii_case(f)
                    || case.id.contains(f.as_str())
            })
        })
        .collect();
    ensure!(!cases.is_empty(), "No corpus cases matched filter.");

    let mut provider = create_provider(config)?;
    let cancel = AtomicBool::new(false);
    let cold_started = Instant::now();
    provider.prepare()?;
    let cold_prepare_ms = cold_started.elapsed().as_millis() as u64;

    let mut overall = GroupSummary::default();
    let mut by_language: BTreeMap<String, GroupSummary> = BTreeMap::new();
    let mut by_category: BTreeMap<String, GroupSummary> = BTreeMap::new();
    let mut reports = Vec::with_capacity(cases.len());
    let mut first_case_ms = None;
    let mut warm_ms = Vec::new();

    for (index, case) in cases.iter().enumerate() {
        let options = grammar::options(&case.input)?;
        let started = Instant::now();
        let mut raw = String::new();
        let stream_result = provider.stream("", "", &options, &cancel, &mut |piece| {
            raw.push_str(piece);
            Ok(())
        });
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if index == 0 {
            first_case_ms = Some(elapsed_ms);
        } else {
            warm_ms.push(elapsed_ms);
        }

        let (verdict, output, raw_response, error) = match stream_result {
            Ok(_) => match grammar::correction(&case.input, &raw) {
                Ok(correction) => {
                    let v = grade_case(case, correction.as_deref());
                    (v, correction, Some(raw), None)
                }
                Err(err) => (
                    Verdict::InvalidResponse,
                    None,
                    Some(raw),
                    Some(err.to_string()),
                ),
            },
            Err(err) => (Verdict::InvalidResponse, None, None, Some(err.to_string())),
        };

        overall.record(case.expect_edit, verdict);
        by_language
            .entry(case.language.clone())
            .or_default()
            .record(case.expect_edit, verdict);
        by_category
            .entry(case.category.clone())
            .or_default()
            .record(case.expect_edit, verdict);

        eprintln!(
            "[{:02}/{:02}] {:<24} {:<7} {:<16} {:>5}ms  {:?}",
            index + 1,
            cases.len(),
            case.id,
            case.language,
            case.category,
            elapsed_ms,
            verdict
        );
        if !matches!(verdict, Verdict::Corrected | Verdict::AbstainedClean) {
            eprintln!("        input:  {:?}", case.input);
            if let Some(out) = &output {
                eprintln!("        output: {out:?}");
            }
            if let Some(err) = &error {
                eprintln!("        error:  {err}");
            }
        }

        reports.push(CaseReport {
            id: case.id.clone(),
            language: case.language.clone(),
            category: case.category.clone(),
            expect_edit: case.expect_edit,
            verdict,
            elapsed_ms,
            input: case.input.clone(),
            output,
            raw_response,
            error,
        });
    }
    drop(provider);

    warm_ms.sort_unstable();
    let warm_mean_ms =
        (!warm_ms.is_empty()).then(|| warm_ms.iter().sum::<u64>() / warm_ms.len() as u64);
    let timings = TimingSummary {
        cold_prepare_ms,
        first_case_ms,
        warm_count: warm_ms.len(),
        warm_median_ms: percentile(&warm_ms, 1, 2),
        warm_p95_ms: percentile(&warm_ms, 95, 100),
        warm_mean_ms,
    };

    let report = BenchmarkReport {
        schema: 1,
        backend: args.backend,
        model: model_label,
        acceleration: args.acceleration,
        overall,
        by_language,
        by_category,
        timings,
        cases: reports,
    };

    println!();
    println!("=== Multilingual Grammar Evaluation Summary ===");
    println!(
        "Backend: {} | Model: {} | Accel: {}",
        report.backend, report.model, report.acceleration
    );
    println!(
        "Error cases:    {}/{} corrected, {} false negatives, {} wrong/over-edits, {} invalid",
        report.overall.corrected,
        report.overall.error_cases,
        report.overall.false_negatives,
        report.overall.wrong_or_over_edits,
        report.overall.invalid_responses
    );
    println!(
        "Clean controls: {}/{} abstained, {} false positives",
        report.overall.abstained_clean,
        report.overall.clean_controls,
        report.overall.false_positives
    );
    println!(
        "Timings (ms):   cold_prepare={} | first_case={:?} | warm_median={:?} | warm_p95={:?} | warm_mean={:?}",
        report.timings.cold_prepare_ms,
        report.timings.first_case_ms,
        report.timings.warm_median_ms,
        report.timings.warm_p95_ms,
        report.timings.warm_mean_ms
    );
    println!("Per-language:");
    for (lang, stats) in &report.by_language {
        println!(
            "  {:<8} errors={}/{} clean={}/{} wrong={} fn={} fp={} invalid={}",
            lang,
            stats.corrected,
            stats.error_cases,
            stats.abstained_clean,
            stats.clean_controls,
            stats.wrong_or_over_edits,
            stats.false_negatives,
            stats.false_positives,
            stats.invalid_responses
        );
    }

    if let Some(output) = args.output {
        if let Some(parent) = output.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(&output, serde_json::to_vec_pretty(&report)?)?;
        println!("Wrote report to {}", output.display());
    }
    Ok(())
}
