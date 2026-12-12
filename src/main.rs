mod agent;
mod commands;
mod json;
mod mcp;
mod skills;
mod sse;
mod tools;
mod tui;

use agent::{Chat, Config, Headless, parse_fallback_models};

const HELP: &str = "\
rcode — minimal terminal coding agent (OpenAI-compatible APIs)

USAGE:
  rcode                 start the TUI
  rcode -p \"prompt\"     one-shot, print the answer, exit
  rcode -p \"...\" -y     one-shot with tools auto-approved
  rcode --json          headless JSON mode: NDJSON commands on stdin,
                        NDJSON events on stdout, one session per process

OPTIONS:
  -p, --print <PROMPT>   non-interactive mode
      --json             headless JSON mode (see README for the protocol)
  -y, --yes              approve mutating tools without asking (one-shot/JSON)
      --model <MODEL>    default: $MODEL or gpt-4o-mini
      --fallback-models <A,B>  switch to these, in order, when the active
                           model hits a rate/quota limit or provider 5xx
                           (env FALLBACK_MODELS)
      --transient-retries <N>  in-place retries on transient overload
                           before falling back; default 4 (env
                           RCODE_TRANSIENT_RETRIES)
      --base-url <URL>   default: $OPENAI_BASE_URL or https://api.openai.com/v1
      --max-turns <N>    tool rounds per request, default 40 (min 1)
      --context-tokens <N>  auto-compact at 75% of this window; default off
                           (env RCODE_CONTEXT_TOKENS)
  -V, --version          print version
  -h, --help

ENV:
  OPENAI_API_KEY, OPENAI_BASE_URL, MODEL, FALLBACK_MODELS,
  RCODE_CONTEXT_TOKENS, RCODE_TRANSIENT_RETRIES

TUI:
  /help lists commands; PgUp/PgDn or the wheel scroll; Ctrl-C quits.

Works with any OpenAI-compatible endpoint (OpenAI, OpenRouter, Ollama, LM Studio, vLLM).
";

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let mut prompt: Option<String> = None;
    let mut json_mode = false;
    let mut yes = false;
    let mut model = std::env::var("MODEL").unwrap_or_else(|_| "gpt-4o-mini".into());
    let mut base_url = std::env::var("OPENAI_BASE_URL")
        .unwrap_or_else(|_| "https://api.openai.com/v1".into());
    let mut fallback_models = parse_fallback_models(
        &std::env::var("FALLBACK_MODELS").unwrap_or_default(),
    );
    let mut transient_retries: usize = std::env::var("RCODE_TRANSIENT_RETRIES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(4);
    let mut max_turns = 40usize;
    let mut context_tokens: u64 = std::env::var("RCODE_CONTEXT_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("rcode {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-y" | "--yes" => yes = true,
            "--json" => json_mode = true,
            "-p" | "--print" => {
                prompt = Some(args.next().ok_or_else(|| anyhow::anyhow!("-p needs a prompt"))?)
            }
            "--model" => model = args.next().ok_or_else(|| anyhow::anyhow!("--model needs a value"))?,
            "--fallback-models" => {
                fallback_models = parse_fallback_models(
                    &args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--fallback-models needs a value"))?,
                )
            }
            "--base-url" => {
                base_url = args.next().ok_or_else(|| anyhow::anyhow!("--base-url needs a value"))?
            }
            "--transient-retries" => {
                transient_retries = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--transient-retries needs a value"))?
                    .parse()?
            }
            "--max-turns" => {
                max_turns = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--max-turns needs a value"))?
                    .parse()?
            }
            "--context-tokens" => {
                context_tokens = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--context-tokens needs a value"))?
                    .parse()?
            }
            other => anyhow::bail!("unknown argument '{other}' (try --help)"),
        }
    }

    if max_turns == 0 {
        anyhow::bail!("--max-turns must be at least 1");
    }

    let cfg = Config {
        model,
        fallback_models,
        base_url,
        api_key: std::env::var("OPENAI_API_KEY").unwrap_or_default(),
        max_turns,
        context_tokens,
        transient_retries,
    };
    let root = std::env::current_dir()?;

    if json_mode && prompt.is_some() {
        anyhow::bail!("--json and -p cannot be combined");
    }

    match prompt {
        _ if json_mode => json::run(cfg, root, yes),
        Some(prompt) => {
            let mut ui = Headless { approve: yes };
            let mut chat = Chat::new(cfg, root);
            chat.set_auto_approve(yes);
            for note in chat.notes() {
                eprintln!("[mcp] {note}");
            }
            chat.send(&prompt, &mut ui)?;
            println!();
            Ok(())
        }
        None => tui::run(cfg),
    }
}
