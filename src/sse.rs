//! Minimal SSE reader + OpenAI-compatible delta accumulator.

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::BufRead;

/// Reads `data:` events until the stream ends or `on_event` returns false.
pub fn read_events<R: BufRead>(
    mut reader: R,
    mut on_event: impl FnMut(&str) -> bool,
) -> std::io::Result<()> {
    let mut line = String::new();
    let mut data = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !data.is_empty() {
                let keep_going = on_event(&data);
                data.clear();
                if !keep_going {
                    break;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("data:") {
            data.push_str(rest.trim_start());
            data.push('\n');
        }
    }
    if !data.is_empty() {
        on_event(&data);
    }
    Ok(())
}

#[derive(Default)]
pub struct PartialCall {
    pub id: String,
    pub name: String,
    pub args: String,
}

/// Token counts reported by the provider, when it reports them.
#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub prompt: u64,
    pub completion: u64,
}

#[derive(Default)]
pub struct StreamAcc {
    pub content: String,
    pub calls: BTreeMap<u64, PartialCall>,
    pub usage: Option<Usage>,
}

/// Folds one `choices[0].delta` chunk into the accumulator.
pub fn ingest(acc: &mut StreamAcc, chunk: &Value) {
    if let Some(usage) = chunk.get("usage") {
        acc.usage = Some(Usage {
            prompt: usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            completion: usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        });
    }
    let Some(delta) = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("delta"))
    else {
        return;
    };
    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        acc.content.push_str(text);
    }
    let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for call in calls {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
        let slot = acc.calls.entry(index).or_default();
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            slot.id = id.to_string();
        }
        if let Some(f) = call.get("function") {
            if let Some(name) = f.get("name").and_then(Value::as_str) {
                slot.name = name.to_string();
            }
            if let Some(args) = f.get("arguments").and_then(Value::as_str) {
                slot.args.push_str(args);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_multiline_data_and_stops_on_done() {
        let input = "event: x\ndata: {\"a\":1}\ndata: {\"b\":2}\n\n: keepalive\ndata: [DONE]\n\n";
        let mut seen = Vec::new();
        read_events(input.as_bytes(), |d| {
            seen.push(d.trim().to_string());
            d.trim() != "[DONE]"
        })
        .unwrap();
        assert_eq!(seen, vec!["{\"a\":1}\n{\"b\":2}", "[DONE]"]);
    }

    #[test]
    fn accumulates_split_tool_arguments() {
        let chunks: Vec<Value> = serde_json::from_str(
            r#"[
              {"choices":[{"delta":{"content":"Hi "}}]},
              {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":"{\"comm"}}]}}]},
              {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}
            ]"#,
        )
        .unwrap();
        let mut acc = StreamAcc::default();
        for c in &chunks {
            ingest(&mut acc, c);
        }
        assert_eq!(acc.content, "Hi ");
        let call = &acc.calls[&0];
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "bash");
        assert_eq!(call.args, r#"{"command":"ls"}"#);
        assert!(serde_json::from_str::<Value>(&call.args).is_ok());
    }

    #[test]
    fn reads_usage_when_reported() {
        let chunk: Value = serde_json::from_str(
            r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34}}"#,
        )
        .unwrap();
        let mut acc = StreamAcc::default();
        ingest(&mut acc, &chunk);
        let usage = acc.usage.expect("usage parsed");
        assert_eq!((usage.prompt, usage.completion), (12, 34));
    }
}
