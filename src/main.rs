mod agent;
mod commands;
mod json;
mod mcp;
mod providers;
mod session;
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
  rcode provider        menu to add/use/remove saved providers
                        (also: provider list|add <name> <url> [model]|use|remove)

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
  -c, --continue         resume the newest session for this directory
      --resume <ID>      resume a session by id (see /sessions) or path
      --no-session       do not persist this session (env RCODE_NO_SESSION)
  -V, --version          print version
  -h, --help

ENV:
  OPENAI_API_KEY, OPENAI_BASE_URL, MODEL, FALLBACK_MODELS,
  RCODE_CONTEXT_TOKENS, RCODE_TRANSIENT_RETRIES, RCODE_SESSION_DIR,
  RCODE_NO_SESSION

Sessions persist as append-only JSONL under ~/.rcode/sessions/.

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
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("provider") {
        return providers::cli(&argv[1..]);
    }
    let mut prompt: Option<String> = None;
    let mut json_mode = false;
    let mut yes = false;
    let mut continue_session = false;
    let mut resume: Option<String> = None;
    let mut no_session = std::env::var_os("RCODE_NO_SESSION").is_some();
    let mut model = std::env::var("MODEL").unwrap_or_else(|_| "gpt-4o-mini".into());
    let mut model_set = std::env::var_os("MODEL").is_some();
    let mut base_url = std::env::var("OPENAI_BASE_URL")
        .unwrap_or_else(|_| "https://api.openai.com/v1".into());
    let mut base_set = std::env::var_os("OPENAI_BASE_URL").is_some();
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
            "-c" | "--continue" => continue_session = true,
            "--resume" => {
                resume = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("--resume needs a session id"))?,
                )
            }
            "--no-session" => no_session = true,
            "-p" | "--print" => {
                prompt = Some(args.next().ok_or_else(|| anyhow::anyhow!("-p needs a prompt"))?)
            }
            "--model" => {
                model = args.next().ok_or_else(|| anyhow::anyhow!("--model needs a value"))?;
                model_set = true;
            }
            "--fallback-models" => {
                fallback_models = parse_fallback_models(
                    &args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--fallback-models needs a value"))?,
                )
            }
            "--base-url" => {
                base_url = args.next().ok_or_else(|| anyhow::anyhow!("--base-url needs a value"))?;
                base_set = true;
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

    // Saved active provider fills whatever flags/env did not set.
    let mut provider_key = String::new();
    if let Some(p) = providers::Store::load().active_provider().cloned() {
        if !base_set {
            base_url = p.base_url.clone();
        }
        if !model_set {
            if let Some(m) = &p.model {
                model = m.clone();
            }
        }
        provider_key = p.api_key();
    }
    let env_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    let cfg = Config {
        model,
        fallback_models,
        base_url,
        api_key: if env_key.is_empty() { provider_key } else { env_key },
        max_turns,
        context_tokens,
        transient_retries,
    };
    let root = std::env::current_dir()?;

    if json_mode && prompt.is_some() {
        anyhow::bail!("--json and -p cannot be combined");
    }

    let session = open_session(
        &root,
        &cfg.model,
        continue_session,
        resume.as_deref(),
        no_session,
    )?;

    match prompt {
        _ if json_mode => json::run(cfg, root, yes, session),
        Some(prompt) => {
            let mut ui = Headless { approve: yes };
            let mut chat = Chat::new(cfg, root);
            if let Some((session, replayed)) = session {
                chat.attach_session(session, replayed);
            }
            chat.set_auto_approve(yes);
            for note in chat.notes() {
                eprintln!("[mcp] {note}");
            }
            chat.send(&prompt, &mut ui)?;
            println!();
            Ok(())
        }
        None => tui::run(cfg, session),
    }
}

/// Resolve --continue / --resume / fresh session. Persistence failures
/// degrade to no session with a warning, never a hard error — except an
/// explicitly named --resume that does not exist.
fn open_session(
    root: &std::path::Path,
    model: &str,
    continue_session: bool,
    resume: Option<&str>,
    no_session: bool,
) -> anyhow::Result<Option<(session::Session, Vec<agent::Msg>)>> {
    if no_session {
        return Ok(None);
    }
    if let Some(spec) = resume {
        let path = session::resolve(spec)?;
        let replayed = session::replay(&path)?;
        return Ok(Some((session::Session::open(&path)?, replayed)));
    }
    if continue_session && let Some(path) = session::latest_for(root) {
        let replayed = session::replay(&path)?;
        return Ok(Some((session::Session::open(&path)?, replayed)));
    }
    match session::Session::create(root, model) {
        Ok(session) => Ok(Some((session, Vec::new()))),
        Err(e) => {
            eprintln!("[session] persistence off: {e}");
            Ok(None)
        }
    }
}
